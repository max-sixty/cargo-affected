//! Coverage collection pipeline.
//!
//! Delegates build and test execution to `cargo nextest run`. We insert a
//! small runner shim (`cargo-affected runner-shim`) via
//! `--config target.<triple>.runner=[…]` that points `LLVM_PROFILE_FILE` at a
//! per-test subdirectory, then spawns and waits for the real test binary and
//! turns its profile into line ranges on the spot — merging profraws, joining
//! them against the binary's function map, and writing a small per-test result
//! file — before exiting. Each binary's function map — the expensive,
//! test-invariant half of that translation — is exported once, before the run.
//! After nextest finishes we read those per-test result files back and write
//! per-(test, file) line ranges to SQLite. See the Approach section below and
//! [`crate::shim`] for the in-shim extraction details.
//!
//! We use the `--config` array form rather than the
//! `CARGO_TARGET_<TRIPLE>_RUNNER` env var because cargo only
//! whitespace-splits the env-var form — a path like
//! `C:\Users\Joe Smith\…\cargo-affected.exe` (Windows) or
//! `/Users/joe/Library/Application Support/…` (macOS) would be
//! mis-tokenised. The TOML array preserves the path as one argv slot.
//!
//! Approach, in the order `collect` runs it:
//! 1. Capture HEAD sha (anchor for future diffs) up front, so a missing HEAD
//!    (e.g. an empty repo) errors before we spend time on builds.
//! 2. Read crate roots from `cargo metadata`, scoped per nextest target
//!    (`binary_id`): each test's sentinel set covers its own crate root,
//!    its package's lib (for non-lib targets), and lib roots of workspace
//!    packages this target transitively depends on. Stored as sentinel-range
//!    rows via [`HitRange::sentinel`] (line 1 through
//!    `CRATE_ROOT_SENTINEL_END`) so any hunk in one of those files
//!    overlaps and re-selects the test.
//! 3. `cargo nextest list --message-format json`, with `-C instrument-coverage`
//!    appended to the rustflags cargo would otherwise use — environment or
//!    `.cargo/config.toml`, see [`resolve_user_build`] — and passed through
//!    an environment variable cargo reads first (see [`coverage_rustflags`]),
//!    to enumerate every binary and every testcase. This builds the
//!    instrumented binaries, so the `run` below is a cache hit.
//! 4. Export each participating binary's coverage map **once**, with
//!    `llvm-cov export` against an empty profile, and leave it under
//!    `CARGO_AFFECTED_FUNCTION_MAPS_DIR`. This is the expensive half of extraction
//!    and it doesn't vary per test — see [`write_function_maps`].
//! 5. `cargo nextest run` with the same rustflags and the runner wired in via
//!    `--config`. nextest handles parallelism and progress. Each test
//!    invocation gets its `binary_id` straight from `NEXTEST_BINARY_ID` — the
//!    runner shim doesn't need to map paths.
//! 6. **Inside the runner shim**: each test's shim (`cargo-affected
//!    runner-shim`) spawns the test binary, waits for it, then merges its
//!    profraw to text with `llvm-profdata`, joins the functions it names
//!    against the binary's map, writes a small per-test result file under
//!    `CARGO_AFFECTED_RESULTS_DIR`, and **deletes the per-test profraw dir
//!    before exiting**. Extraction runs in the process that ran the test, so
//!    peak disk usage is bounded by nextest's own concurrency
//!    (O(test-threads × per-test bundle) instead of O(whole-suite)) with no
//!    external watcher or completion heuristic — the completion signal is the
//!    test process exiting. See [`crate::shim`].
//! 7. After nextest exits, read the per-test result files and store mappings
//!    and collect_sha in the DB keyed by (binary_id, test_name). Functions a
//!    test reached through a Cargo-built executable it spawned come back as
//!    `unattributed`; they are resolved here against maps of nextest's
//!    `non-test-binaries`, exported only when some test spawned something
//!    (see [`executable_maps`] and [`crate::coverage::ExecutableMaps`]).
//!
//! This module also owns the test-selection plumbing `run` shares:
//! [`nextest_filter_expr`] builds the filterset, and [`write_nextest_config`]
//! hands it to nextest as a `default-filter` in a generated config file, so an
//! arbitrarily large selection never overflows the OS command-line limit.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{bail, Context, Result};

use crate::coverage::{self, HitRange};
use crate::db::{affected_dir, Db, TestId, FINGERPRINT_KEEP};
use crate::fingerprint;
use crate::project::{
    canonicalize_no_verbatim, find_project_root, git_head_sha, git_prefix, git_working_tree_dirty,
};
use crate::selection;
use crate::shim::{self, TestOutcome, TestResult};

/// Entry point for `cargo affected collect`. Returns nextest's exit code.
///
/// `diff = true` runs an incremental collect: only tests affected by changes
/// since one of the stored `collect_sha`s (or new tests added to the project)
/// are rerun under instrumentation, and their rows are re-anchored at the
/// new HEAD. Other tests' rows stay put. Errors out if there's no prior
/// collect for the current environment, or if every stored sha is missing
/// from the repo; tests anchored at a missing sha are rerun.
pub(crate) fn collect(
    diff: bool,
    verbose: bool,
    allow_dirty: bool,
    nextest_args: &[String],
) -> Result<i32> {
    let total_start = Instant::now();
    let project = find_project_root()?;
    let project_root = &project.workspace_root;
    if verbose {
        eprintln!("project root: {}", project_root.display());
    }
    let canonical_root = canonicalize_no_verbatim(project_root)?;
    let git_prefix = git_prefix(project_root)?;

    // Refuse to collect on a dirty tree by default: ranges would be filed
    // under HEAD but reflect working-tree line numbers, knocking the DB out
    // of phase with every later `git diff <collect_sha>` query.
    if git_working_tree_dirty(project_root)? {
        if allow_dirty {
            eprintln!(
                "warning: collecting on a dirty working tree (--allow-dirty); \
                 stored ranges may not align with future `affected run` queries"
            );
        } else {
            bail!(
                "working tree has uncommitted changes; commit or stash them \
                 before `cargo affected collect`, or pass --allow-dirty for a \
                 throwaway run (selection will be unreliable)"
            );
        }
    }

    require_nextest(project_root)?;
    let self_path = std::env::current_exe().context("failed to resolve current executable")?;

    let llvm_profdata = find_llvm_tool("llvm-profdata")?;
    let llvm_cov = find_llvm_tool("llvm-cov")?;
    if verbose {
        eprintln!(
            "llvm-profdata: {}\nllvm-cov: {}",
            llvm_profdata.display(),
            llvm_cov.display()
        );
    }

    // Anchor for future `run`/`status` diffs. Captured up front so a missing
    // HEAD (e.g., empty repo) errors before we spend time on builds.
    let collect_sha = git_head_sha(project_root)?;
    eprintln!("collect sha: {collect_sha}");

    // Build artifacts live under target/affected/build/ rather than the
    // project's default target/. Without isolation, cargo's main build phase
    // compiles every workspace package — including helper binaries pulled in
    // by `default-members` — into target/debug/ with the
    // `-C instrument-coverage` we set below. Those instrumented binaries
    // then linger after `collect` exits, and any later non-coverage
    // `cargo test` that spawns them writes `default_*.profraw` files to its
    // CWD. Routing the build into target/affected/build/ keeps the
    // instrumented copies out of target/debug/, where downstream tooling
    // (cargo-dist, IDEs, plain `cargo run`) expects clean artifacts.
    //
    // The matching `cargo affected run` flow leaves --target-dir unset so
    // it reuses target/debug/ — the user's normal cache — since `run`
    // doesn't enable instrumentation.
    let build_dir = affected_dir(project_root).join("build");
    std::fs::create_dir_all(&build_dir).context("failed to create build dir")?;
    // Sweep stale build-script profraws from prior collects; they accumulate
    // every time a build.rs reruns under instrumentation and aren't useful
    // between collects (build scripts don't show up in the test coverage we
    // care about — they ran during compile, not under the runner shim).
    for entry in std::fs::read_dir(&build_dir).context("scanning build dir")? {
        let entry = entry?;
        if entry.path().extension().is_some_and(|e| e == "profraw") {
            let _ = std::fs::remove_file(entry.path());
        }
    }

    // Profraw bundles, the per-binary function maps and the per-test result
    // files the shim writes all live under target/affected/ alongside the DB,
    // each PID-suffixed so concurrent `collect` invocations don't wipe each
    // other's staging.
    let pid = std::process::id();
    let profraw_dir = affected_dir(project_root).join(format!("{PROFRAW_DIR_PREFIX}{pid}"));
    let results_dir = affected_dir(project_root).join(format!("{RESULTS_DIR_PREFIX}{pid}"));
    let function_maps_dir =
        affected_dir(project_root).join(format!("{FUNCTION_MAPS_DIR_PREFIX}{pid}"));
    for dir in [&profraw_dir, &results_dir, &function_maps_dir] {
        if dir.exists() {
            std::fs::remove_dir_all(dir)
                .with_context(|| format!("failed to clean {}", dir.display()))?;
        }
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;
    }

    let roots = project.crate_roots(&git_prefix);
    if verbose {
        for (binary_id, paths) in &roots.tests {
            eprintln!(
                "crate-root sentinels for {binary_id}: {}",
                paths
                    .iter()
                    .map(|p| p.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }

    let user_build = resolve_user_build(project_root, nextest_args)?;
    let rustflags = coverage_rustflags(
        user_build.rustflags,
        std::env::var_os("CARGO_ENCODED_RUSTFLAGS").is_some(),
    )?;

    // List first. Gives us the stable (package, target, kind) → binary_id map
    // we'll use to disambiguate same-basename binaries (e.g. two crates with
    // their own `tests/builds.rs`). The list step builds with the same
    // RUSTFLAGS and build flags as the run below, so the subsequent run is a
    // cache hit. Fingerprint is taken now so Cargo.lock is in its final
    // state — status/run will compare against that same state.
    eprintln!("listing tests with cargo nextest list...");
    let listing = nextest_list(
        project_root,
        Some(&rustflags),
        Some(&build_dir),
        &args_for_listing(nextest_args),
        None,
    )?;
    eprintln!(
        "found {} test{} across {}",
        listing.tests.len(),
        plural_s(listing.tests.len()),
        binaries_phrase(listing.binaries.len())
    );
    let fingerprint = fingerprint::compute(&project)?;
    let env_fingerprint = &fingerprint.hex;

    // Open the DB once and thread it through. Eager open lets a busy/locked
    // database error out before we spend time on extraction.
    let mut db = Db::open(project_root)?;

    // Diff mode: validate prior collect, run selection, build the
    // nextest filter expression for the rerun set. Done after the listing
    // step so we use the same fingerprint for read and write — the list
    // step can update Cargo.lock, which would otherwise leave us reading
    // under one fingerprint and writing under another.
    //
    // The planner is read-only against the DB; any prune or row replacement
    // happens later in this function so the DB write surface stays in one
    // place.
    let diff_plan = if diff {
        match plan_diff_collect(project_root, &db, env_fingerprint, &listing)? {
            DiffOutcome::Plan(plan) => Some(plan),
            DiffOutcome::NothingToRecollect { listed } => {
                prune_and_report(&mut db, env_fingerprint, &listed)?;
                eprintln!(
                    "done. nothing to recollect — no affected tests and no new tests \
                     ({:.1}s total)",
                    total_start.elapsed().as_secs_f64(),
                );
                // This is a success path like the two below, so it owes the
                // same sweep: the staging dirs were created before we knew
                // there was nothing to rerun, and the PID suffix means each
                // no-op `--diff` would otherwise strand a fresh empty triple
                // under target/affected/ until the next `clean`.
                remove_staging_dirs(&[&profraw_dir, &results_dir, &function_maps_dir])?;
                return Ok(0);
            }
        }
    } else {
        None
    };

    // Resolve the binary half of extraction before any test runs. Only the
    // binaries this run will actually touch need a map — a `--diff` collect
    // rerunning three tests shouldn't pay to export a whole workspace.
    let mapped = binaries_for_run(&listing, diff_plan.as_ref());
    eprintln!(
        "exporting coverage maps for {}...",
        binaries_phrase(mapped.len())
    );
    write_function_maps(
        &function_maps_dir,
        &mapped,
        &llvm_profdata,
        &llvm_cov,
        &coverage::DbKeys {
            root: &canonical_root,
            git_prefix: &git_prefix,
        },
    )?;

    // Build (or cache-hit) and run, with the runner shim wired up so each
    // test writes to its own per-test profraw directory.
    //
    // `--target-dir` routes build artifacts into target/affected/build/. The
    // build-script LLVM_PROFILE_FILE pattern lives at the target-dir root
    // so consumers can recover the target-dir via dirname(LLVM_PROFILE_FILE)
    // — same convention cargo-llvm-cov uses, which lets nextest setup-scripts
    // that build helper binaries match the runner's target-dir without
    // having to know cargo-affected's specific layout.
    let mut cmd = Command::new("cargo");
    cmd.arg("nextest")
        .arg("run")
        .args(runner_config_args(&user_build.triples, &self_path))
        .arg("--target-dir")
        .arg(&build_dir)
        // `--no-tests=warn` so a filter that matches nothing real (every
        // selected test absent from the listing — common in `--diff` after
        // renames/deletions) doesn't make nextest exit non-zero. We
        // discriminate the legitimate "all phantoms" case from a build
        // failure in `handle_no_results` using the diff plan's live-vs-phantom
        // split, not nextest's exit code.
        .arg("--no-tests=warn")
        .env(rustflags.var, &rustflags.value)
        // The runner shim extracts each test's coverage in-process and writes
        // a result file; it needs the staging locations, llvm-profdata, and
        // the function maps exported above. Names are shared constants so the
        // setter here can't drift from the reader.
        .env(shim::ENV_PROFRAW_BASE, &profraw_dir)
        .env(shim::ENV_RESULTS_DIR, &results_dir)
        .env(shim::ENV_LLVM_PROFDATA, &llvm_profdata)
        .env(shim::ENV_FUNCTION_MAPS_DIR, &function_maps_dir)
        // Catches build-script profraw before the runner shim kicks in for tests.
        .env("LLVM_PROFILE_FILE", build_dir.join("build-%p-%m.profraw"))
        .current_dir(project_root);
    let filter_config = match &diff_plan {
        Some(plan) => {
            let config = write_nextest_config(project_root, &plan.filter_expr())?;
            cmd.arg("--config-file").arg(&config);
            Some(config)
        }
        None => None,
    };
    for a in nextest_args {
        cmd.arg(a);
    }
    eprintln!("running tests (each extracts its own coverage as it finishes)...");
    let status = cmd.status().context("failed to run cargo nextest run")?;
    let nextest_exit = status.code().unwrap_or(1);

    if let Some(config) = &filter_config {
        // Best-effort cleanup; a stale file in gitignored target/ is harmless.
        let _ = std::fs::remove_file(config);
    }

    // The shim already merged/exported/parsed each test's profraw and deleted
    // the bundle; here we just read back the small result files it left.
    let results = read_results(&results_dir)?;
    if results.is_empty() {
        let exit = handle_no_results(
            &mut db,
            env_fingerprint,
            diff_plan.as_ref(),
            nextest_exit,
            &results_dir,
        )?;
        remove_staging_dirs(&[&profraw_dir, &results_dir, &function_maps_dir])?;
        return Ok(exit);
    }

    // Fold each test's crate-root sentinels into its ranges. An unknown
    // binary_id means `cargo metadata` and the nextest listing diverged — a
    // real invariant break — so surface it rather than dropping coverage.
    //
    // Tests that spawned an instrumented process first resolve what that
    // process ran against the maps of the Cargo-built executables.
    let spawned = results.iter().any(|r| {
        matches!(&r.outcome, TestOutcome::Collected { unattributed, .. } if !unattributed.is_empty())
    });
    let executables = if spawned && !listing.executables.is_empty() {
        eprintln!(
            "exporting coverage maps for {} executable{} (tests spawned instrumented processes)...",
            listing.executables.len(),
            plural_s(listing.executables.len()),
        );
        Some(executable_maps(
            &listing.executables,
            &roots.executables,
            &function_maps_dir,
            &llvm_profdata,
            &llvm_cov,
            &coverage::DbKeys {
                root: &canonical_root,
                git_prefix: &git_prefix,
            },
        )?)
    } else {
        None
    };
    let mut mappings: Vec<(TestId, BTreeSet<HitRange>)> = Vec::new();
    let mut unknown_binaries: BTreeSet<String> = BTreeSet::new();
    let mut skipped = 0usize;
    for result in results {
        match result.outcome {
            TestOutcome::Collected {
                mut ranges,
                unattributed,
            } => {
                if let Some(executables) = &executables {
                    ranges.extend(executables.join(&unattributed));
                }
                let test_id = TestId::new(result.binary_id, result.test_name);
                let Some(paths) = roots.tests.get(&test_id.binary_id) else {
                    unknown_binaries.insert(test_id.binary_id);
                    continue;
                };
                ranges.extend(paths.iter().cloned().map(HitRange::sentinel));
                mappings.push((test_id, ranges));
            }
            TestOutcome::Skipped { reason } => {
                skipped += 1;
                eprintln!(
                    "  skipped {}::{}: {reason}",
                    result.binary_id, result.test_name
                );
            }
        }
    }
    if !unknown_binaries.is_empty() {
        bail!(
            "coverage results reference binary_ids absent from the workspace \
             (metadata/listing divergence): {}",
            unknown_binaries.into_iter().collect::<Vec<_>>().join(", ")
        );
    }
    if skipped > 0 {
        let s = plural_s(skipped);
        eprintln!("{skipped} test{s} produced no coverage");
    }
    // Every test that ran produced no usable coverage. A real test always
    // covers at least its own crate-root sentinels, so an empty mapping here
    // means extraction failed across the board — instrumentation never engaged
    // (no profraw), or the llvm tools failed on every binary — rather than a
    // legitimately empty suite, which `handle_no_results` already handled
    // above. Bail instead of storing nothing, which for a full collect would
    // `DELETE` and wipe the prior coverage.
    if mappings.is_empty() {
        bail!(
            "nextest ran but coverage extraction yielded no ranges for any of \
             the {skipped} completed test{} (see the skip reasons above) — \
             refusing to overwrite stored coverage",
            plural_s(skipped),
        );
    }

    let total_elapsed = total_start.elapsed();
    let region_count: usize = mappings.iter().map(|(_, r)| r.len()).sum();

    if let Some(plan) = diff_plan {
        eprintln!(
            "updating coverage for {} test{} ({region_count} range{})...",
            mappings.len(),
            plural_s(mappings.len()),
            plural_s(region_count),
        );
        db.update_coverage_for_tests(
            env_fingerprint,
            &fingerprint.components,
            &collect_sha,
            &mappings,
        )?;
        prune_and_report(&mut db, env_fingerprint, &plan.listed)?;
    } else {
        eprintln!(
            "storing coverage for {} test{} ({region_count} range{})...",
            mappings.len(),
            plural_s(mappings.len()),
            plural_s(region_count),
        );
        db.store_coverage(
            env_fingerprint,
            &fingerprint.components,
            &collect_sha,
            &mappings,
        )?;
    }

    let evicted = db.gc(env_fingerprint, FINGERPRINT_KEEP)?;
    if evicted > 0 {
        let kept = db.fingerprint_count()?;
        let s = plural_s(evicted);
        eprintln!("evicted {evicted} stale fingerprint{s} (kept {kept} of {FINGERPRINT_KEEP})");
    }

    eprintln!(
        "done. {} test{}, {} range{} stored in target/affected/coverage.db ({:.1}s total)",
        mappings.len(),
        plural_s(mappings.len()),
        region_count,
        plural_s(region_count),
        total_elapsed.as_secs_f64(),
    );
    remove_staging_dirs(&[&profraw_dir, &results_dir, &function_maps_dir])?;
    Ok(nextest_exit)
}

/// Per-collect staging-dir name prefixes under `target/affected/`, each
/// suffixed with the collect's PID. Shared between the create site, the
/// success-path teardown, and the `clean` sweep so the three can't drift.
const PROFRAW_DIR_PREFIX: &str = "profraw-";
const RESULTS_DIR_PREFIX: &str = "results-";
const FUNCTION_MAPS_DIR_PREFIX: &str = "function-maps-";

/// All of them, for the sweeps that don't care which is which. Adding a
/// staging dir means adding it here, or `clean` silently stops reclaiming it.
const STAGING_DIR_PREFIXES: &[&str] = &[
    PROFRAW_DIR_PREFIX,
    RESULTS_DIR_PREFIX,
    FUNCTION_MAPS_DIR_PREFIX,
];

/// "1 binary" / "2 binaries". The plural splits mid-word, so the noun is
/// selected whole rather than suffixed the way [`plural_s`] does — suffixing
/// it is what produced "1 binaryy" in the map-export line.
fn binaries_phrase(n: usize) -> String {
    format!("{n} {}", if n == 1 { "binary" } else { "binaries" })
}

/// The `s` in `{n} test{s}` — empty at one, `"s"` otherwise. Only correct for
/// nouns that pluralize by suffix; anything splitting mid-word (binary,
/// binaries) needs its own phrase function.
pub(crate) fn plural_s(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// The binaries whose tests this run will execute, and so the ones needing a
/// coverage map.
///
/// Both branches key off testcases rather than binaries, which also excludes
/// the testless ones nextest lists anyway — a lib target holding only
/// constants compiles to a test binary with no instrumented code at all, and
/// `llvm-cov export` rejects a binary with no coverage map.
///
/// A full collect runs every listed test. A `--diff` collect runs only the
/// selected ones, whose selection can include "phantoms" (tests still in the
/// DB but gone from the listing) with no binary left to export.
///
/// A user filter in the post-`--` passthrough can narrow the run further, and
/// isn't accounted for here — nextest owns filterset evaluation. The cost of
/// over-answering is one export per unused binary, bounded by the binary count
/// rather than the test count.
fn binaries_for_run<'a>(
    listing: &'a Listing,
    diff_plan: Option<&DiffPlan>,
) -> Vec<&'a BinaryEntry> {
    let wanted: BTreeSet<&str> = match diff_plan {
        Some(plan) => plan
            .selected
            .iter()
            .filter(|test| plan.listed.contains(test))
            .map(|test| test.binary_id.as_str())
            .collect(),
        None => listing.tests.iter().map(|t| t.binary_id.as_str()).collect(),
    };
    listing
        .binaries
        .iter()
        .filter(|b| wanted.contains(b.binary_id.as_str()))
        .collect()
}

/// Export each binary's function map into `function_maps_dir`, where the
/// runner shim reads it back (see [`shim::map_path`] for the naming).
///
/// The export is run against a deliberately empty profile: `llvm-cov export`
/// needs one, but every count it produces is discarded here. What survives is
/// the part of its output that the profile can't change — which functions the
/// binary contains and which source lines each occupies. That is the expensive
/// part (34 MB of JSON for a 63,000-function test binary, most of it
/// dependencies) and the part that is identical for every test in the binary,
/// which is the whole reason it's hoisted out of the per-test path.
///
/// Each map is stamped with the binary it came from, so the shim can tell a
/// map apart from one built for an earlier build of the same file — cargo's
/// hash suffix can't, being metadata-derived. See [`coverage::BinaryStamp`].
///
/// Failures bail rather than degrade, including a map that comes back empty:
/// a binary running tests always has instrumented project code, so no
/// functions under the project root means the paths didn't line up
/// (`--remap-path-prefix`, a root that isn't a prefix of the sources) and
/// every test in that binary would silently collect nothing but crate-root
/// sentinels. Better to say so before running the suite than after.
fn write_function_maps(
    function_maps_dir: &Path,
    binaries: &[&BinaryEntry],
    llvm_profdata: &Path,
    llvm_cov: &Path,
    keys: &coverage::DbKeys,
) -> Result<()> {
    let profdata = empty_profile(function_maps_dir, llvm_profdata)?;
    for binary in binaries {
        let functions = export_function_map(
            llvm_cov,
            &profdata,
            &binary.binary_path,
            &binary.binary_id,
            keys,
        )?;
        let map = coverage::BinaryFunctionMap {
            binary: coverage::BinaryStamp::of(&binary.binary_path)?,
            functions,
        };
        let path = shim::map_path(function_maps_dir, &binary.binary_path).with_context(|| {
            format!(
                "{} has no file name to key its map by",
                binary.binary_path.display(),
            )
        })?;
        std::fs::write(&path, serde_json::to_vec(&map)?)
            .with_context(|| format!("failed to write {}", path.display()))?;
    }

    // Leave the directory holding nothing but maps, so anything that later
    // walks it doesn't have to know about the scaffolding.
    std::fs::remove_file(&profdata)
        .with_context(|| format!("failed to remove {}", profdata.display()))?;
    Ok(())
}

/// Write an empty indexed profile into `dir` and return its path.
/// `llvm-cov export` needs a profile; an empty text profile merges into a
/// valid one containing no records, which is exactly what "report every
/// function as unexecuted" needs.
fn empty_profile(dir: &Path, llvm_profdata: &Path) -> Result<PathBuf> {
    let proftext = dir.join("empty.proftext");
    let profdata = dir.join("empty.profdata");
    std::fs::write(&proftext, "").context("failed to write the empty profile")?;
    let merge = Command::new(llvm_profdata)
        .arg("merge")
        .arg(&proftext)
        .arg("-o")
        .arg(&profdata)
        .output()
        .context("failed to run llvm-profdata merge")?;
    std::fs::remove_file(&proftext)
        .with_context(|| format!("failed to remove {}", proftext.display()))?;
    if !merge.status.success() {
        bail!(
            "llvm-profdata merge failed to build an empty profile: {}",
            String::from_utf8_lossy(&merge.stderr).trim(),
        );
    }
    Ok(profdata)
}

/// Export one binary's [`coverage::FunctionMap`] with `llvm-cov export`
/// against the empty profile at `profdata`. `label` names the binary in
/// errors.
///
/// A map with no functions under the project root is an error: any binary
/// built from the project has instrumented project code, so an empty map
/// means the paths didn't line up.
fn export_function_map(
    llvm_cov: &Path,
    profdata: &Path,
    binary_path: &Path,
    label: &str,
    keys: &coverage::DbKeys,
) -> Result<coverage::FunctionMap> {
    // POSIX ERE — no negative lookahead, so the regex enumerates prefixes
    // to drop. It shrinks `files[]` but leaves `functions[]` (the bulk of
    // the JSON) intact; `coverage::build_function_map` filters
    // authoritatively by giving each path a key (`coverage::DbKeys`).
    let export = Command::new(llvm_cov)
        .arg("export")
        .arg("--format=text")
        .arg(format!("--instr-profile={}", profdata.display()))
        .arg("--ignore-filename-regex=/rustc/|/\\.cargo/|/target/")
        .arg(binary_path)
        .output()
        .with_context(|| format!("failed to run llvm-cov export for {label}"))?;
    if !export.status.success() {
        bail!(
            "llvm-cov export failed for {label}: {}",
            String::from_utf8_lossy(&export.stderr).trim(),
        );
    }
    let json = String::from_utf8_lossy(&export.stdout);
    let functions = coverage::build_function_map(&json, keys)
        .with_context(|| format!("failed to read the coverage map of {label}"))?;
    if functions.is_empty() {
        bail!(
            "{label} has no instrumented functions under {} — every test in it \
             would collect nothing. Check that the project root is a \
             prefix of the paths the compiler recorded (a \
             --remap-path-prefix in RUSTFLAGS is the usual cause).",
            keys.root.display(),
        );
    }
    Ok(functions)
}

/// Export the maps of the Cargo-built executables in `listing`, for resolving
/// the functions tests reached through the executables they spawned.
///
/// Runs after the tests, and only when some test produced a profile besides
/// its own — the common suite spawns nothing and pays nothing. An executable
/// the build didn't produce has no map to export and is left out: no test ran
/// it.
fn executable_maps(
    executables: &[ExecutableEntry],
    bin_crate_roots: &BTreeMap<(String, String), camino::Utf8PathBuf>,
    scratch_dir: &Path,
    llvm_profdata: &Path,
    llvm_cov: &Path,
    keys: &coverage::DbKeys,
) -> Result<coverage::ExecutableMaps> {
    let profdata = empty_profile(scratch_dir, llvm_profdata)?;
    let mut maps = Vec::new();
    for exe in executables {
        if !exe.path.exists() {
            continue;
        }
        let label = format!("executable {}", exe.name);
        let functions = export_function_map(llvm_cov, &profdata, &exe.path, &label, keys)?;
        let crate_root = bin_crate_roots
            .get(&(exe.package_id.clone(), exe.name.clone()))
            .cloned();
        maps.push((functions, crate_root));
    }
    std::fs::remove_file(&profdata)
        .with_context(|| format!("failed to remove {}", profdata.display()))?;
    Ok(coverage::ExecutableMaps::new(maps))
}

/// Drop this collect's staging directories. The shim has already removed each
/// per-test profraw bundle as it finished; what remains here is the
/// bookkeeping shell — empty per-binary parent dirs, the small result files we
/// just consumed, and the function maps. Only called from the success paths —
/// failed collects keep whatever's still on disk for debugging.
fn remove_staging_dirs(dirs: &[&Path]) -> Result<()> {
    for dir in dirs {
        if dir.exists() {
            std::fs::remove_dir_all(dir)
                .with_context(|| format!("failed to remove {}", dir.display()))?;
        }
    }
    Ok(())
}

/// Remove every leftover staging dir under `target/affected/`. A successful
/// `collect` removes its own, but a crashed or cancelled run — or a shim
/// SIGKILL'd mid-extraction before its own cleanup — can orphan bundles
/// (potentially the multi-GB profraw set this design exists to bound).
/// `clean` reclaims them. Returns the count removed.
///
/// Only invoked from `clean` (an explicit, destructive user command), never at
/// collect startup: the PID suffix lets concurrent collects coexist, and a
/// blind sweep would delete a sibling collect's live staging.
pub(crate) fn clean_staging_dirs(project_root: &Path) -> Result<usize> {
    let dir = affected_dir(project_root);
    if !dir.exists() {
        return Ok(0);
    }
    let mut removed = 0;
    for entry in std::fs::read_dir(&dir).context("scanning target/affected")? {
        let path = entry?.path();
        let is_staging = path.is_dir()
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| STAGING_DIR_PREFIXES.iter().any(|p| n.starts_with(p)));
        if is_staging {
            std::fs::remove_dir_all(&path)
                .with_context(|| format!("failed to remove {}", path.display()))?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Read every per-test [`TestResult`] the shim wrote under `results_dir`. The
/// layout mirrors the profraw tree — one directory per binary, one `.json` per
/// test, both named by the shim's SHA-256 `storage_key` of the ID rather than
/// the ID itself — so two levels of walking find them all. The real IDs come
/// from each file's contents. Sorted by `(binary_id, test_name)` so the
/// skip log and stored rows come out in a stable order.
///
/// An unreadable or unparsable result file is skipped with a warning, not a
/// hard error: the shim writes atomically (`.tmp` + rename), so a torn file
/// shouldn't occur, but if one does (e.g. the shim was SIGKILL'd at just the
/// wrong moment, or the disk filled), losing one test's coverage — it
/// re-selects next `--diff` — beats discarding every other test's.
fn read_results(results_dir: &Path) -> Result<Vec<TestResult>> {
    let mut results = Vec::new();
    if !results_dir.exists() {
        return Ok(results);
    }
    for binary_entry in std::fs::read_dir(results_dir).context("scanning results dir")? {
        let binary_path = binary_entry?.path();
        if !binary_path.is_dir() {
            continue;
        }
        for file_entry in std::fs::read_dir(&binary_path)? {
            let path = file_entry?.path();
            if path.extension().is_some_and(|e| e == "json") {
                match std::fs::read_to_string(&path)
                    .map_err(anyhow::Error::from)
                    .and_then(|raw| Ok(serde_json::from_str::<TestResult>(&raw)?))
                {
                    Ok(result) => results.push(result),
                    Err(e) => eprintln!(
                        "warning: ignoring unreadable coverage result {}: {e:#}",
                        path.display()
                    ),
                }
            }
        }
    }
    results.sort_by(|a, b| (&a.binary_id, &a.test_name).cmp(&(&b.binary_id, &b.test_name)));
    Ok(results)
}

/// Plan for the rerun side of `collect --diff`: which tests to invoke
/// nextest with, and the full listing so a post-run prune can drop tests
/// that disappeared since the last collect.
struct DiffPlan {
    /// Tests selected for rerun — affected + new. Includes "phantoms":
    /// tests in the DB whose stored ranges overlap diff hunks but that no
    /// longer appear in the current nextest listing (renamed/deleted
    /// between collects). nextest filters those out at runtime; the
    /// no-results recovery path uses the live/phantom split to tell
    /// "filter matched nothing real" apart from "runner shim failed".
    selected: BTreeSet<TestId>,
    /// Every test currently in `nextest list`. Drives prune (rows for
    /// renamed/deleted tests) and the live-vs-phantom check above.
    listed: BTreeSet<TestId>,
}

impl DiffPlan {
    /// Nextest filterset expression matching every selected test, including
    /// phantoms — nextest will silently match nothing for those.
    fn filter_expr(&self) -> String {
        let v: Vec<TestId> = self.selected.iter().cloned().collect();
        nextest_filter_expr(&v)
    }

    /// Selected tests that nextest can actually run (those present in the
    /// current listing). Used to distinguish the all-phantoms case from a
    /// runner-shim failure when extraction yields no results.
    fn live_selected_count(&self) -> usize {
        self.selected
            .iter()
            .filter(|t| self.listed.contains(t))
            .count()
    }
}

/// Result of the `collect --diff` preflight. The variant tells `collect`
/// whether to invoke nextest or short-circuit, and either way the listing
/// (carried as `listed`) drives the post-step prune.
enum DiffOutcome {
    /// Selection picked at least one test — invoke nextest with `Plan.filter_expr`,
    /// then write rows and prune.
    Plan(DiffPlan),
    /// Nothing to recollect — no affected tests, no new tests. Caller still
    /// runs prune so renamed/deleted tests' rows go away.
    NothingToRecollect { listed: BTreeSet<TestId> },
}

/// Run the diff-mode preflight + selection. Read-only against `db` — any
/// row replacement or prune happens at the `collect` call site so the DB
/// write surface stays in one place. Bails out on fingerprint mismatch
/// (no stored coverage) or every-sha-missing (nothing reachable to query).
fn plan_diff_collect(
    project_root: &Path,
    db: &Db,
    env_fingerprint: &str,
    listing: &Listing,
) -> Result<DiffOutcome> {
    let prior_shas = db.collect_shas(env_fingerprint)?;
    if prior_shas.is_empty() {
        bail!(
            "--diff requires a prior `cargo affected collect` for the \
             current environment (Cargo.lock / rustc / build flags); \
             no stored coverage matches"
        );
    }
    let reach = selection::check_shas_reachable(project_root, &prior_shas)?;
    if reach.reachable.is_empty() {
        bail!(
            "no reachable collect_sha for the current environment (every \
             stored sha is missing from the repo, e.g. rebased away and \
             garbage-collected); run `cargo affected collect` to re-anchor"
        );
    }
    // Below the bail, not above it: the notice promises a rerun and a
    // re-anchor, and on that path neither happens.
    if !reach.missing.is_empty() {
        eprintln!(
            "{}",
            selection::missing_shas_notice(
                &reach.missing,
                "will be rerun and re-anchored at the new HEAD",
            ),
        );
    }
    if reach.max_commits_ahead > 0 {
        eprintln!(
            "note: {} commit(s) since prior collect — \
             re-anchoring affected tests at the new HEAD",
            reach.max_commits_ahead,
        );
    }

    let sel = selection::select_with_reach(
        project_root,
        db,
        env_fingerprint,
        listing,
        &reach,
        selection::DiagnosticDetail::Summary,
    )?;
    let selected = sel.selected();
    if selected.is_empty() {
        return Ok(DiffOutcome::NothingToRecollect { listed: sel.listed });
    }

    eprintln!(
        "\n{}\n",
        selection::format_summary(&sel, "to recollect", false)
    );
    Ok(DiffOutcome::Plan(DiffPlan {
        selected,
        listed: sel.listed,
    }))
}

/// Recovery for the case where nextest run produced no per-test coverage
/// results. Discriminates three buckets so the user gets an actionable
/// message instead of a generic "no results" line:
///
/// - **Build or test failure** (nextest exited non-zero) — bail and let
///   nextest's own output explain. We pass `--no-tests=warn` to nextest so
///   "filter matched nothing" doesn't fall in here.
/// - **All-phantom selection** (`--diff` mode, every selected test absent
///   from the current listing) — expected when tests were renamed/deleted
///   between collects. Prune the stale rows and exit 0.
/// - **Runner shim didn't fire** (live tests should have run but no results
///   appeared) — bail with a diagnostic pointing at the shim. This is the
///   case where nextest claims success but our instrumentation never engaged.
fn handle_no_results(
    db: &mut Db,
    env_fingerprint: &str,
    diff_plan: Option<&DiffPlan>,
    nextest_exit: i32,
    results_dir: &Path,
) -> Result<i32> {
    if nextest_exit != 0 {
        bail!(
            "nextest exited with code {nextest_exit} and produced no coverage \
             results under {} — build or test failure (see nextest output \
             above)",
            results_dir.display(),
        );
    }

    if let Some(plan) = diff_plan {
        let live = plan.live_selected_count();
        if live > 0 {
            // nextest exited 0 with live tests in the filter, but none wrote a
            // result — each should have. The runner shim must have failed to
            // fire.
            bail!(
                "nextest exited 0 but {live} of {} selected tests should have \
                 been instrumented — no coverage results appeared under {}; \
                 the runner shim may have failed to fire",
                plan.selected.len(),
                results_dir.display(),
            );
        }
        eprintln!(
            "no tests rerun: every selected test is absent from the current \
             nextest listing (renamed or deleted between collects)"
        );
        prune_and_report(db, env_fingerprint, &plan.listed)?;
        return Ok(0);
    }

    // Full collect with no results and no diff plan: either the project has no
    // tests at all (nextest's `--no-tests=warn` lets us distinguish this from
    // a hard failure) or the shim never fired. We can't tell apart from here
    // without re-listing, so default to the more likely explanation in this
    // codepath — empty suite — and surface a hint.
    eprintln!(
        "no coverage results under {} — project may have no tests, or the \
         runner shim may have failed to fire",
        results_dir.display(),
    );
    Ok(0)
}

/// Build a single nextest filterset expression matching exactly the given
/// tests, grouped by `binary_id`. The result has the form
/// `(binary_id(=X) & (test(=a) | test(=b))) | (binary_id(=Y) & (test(=c)))`.
/// Empty input yields `none()` — a valid filterset that matches nothing.
///
/// `binary_id()` (not `binary()`) is the right predicate: the latter matches
/// the short binary name (e.g. `builds`) and so doesn't disambiguate
/// same-named binaries across workspace crates.
///
/// The expression can be arbitrarily long — it reaches nextest as a
/// `default-filter` in a config file (see [`write_nextest_config`]), never as
/// an inline command-line argument, so no OS argv-length limit applies.
pub(crate) fn nextest_filter_expr(tests: &[TestId]) -> String {
    if tests.is_empty() {
        return "none()".to_string();
    }
    let mut by_binary: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for t in tests {
        by_binary
            .entry(t.binary_id.as_str())
            .or_default()
            .push(t.test_name.as_str());
    }
    by_binary
        .into_iter()
        .map(|(binary_id, names)| {
            let inner = names
                .iter()
                .map(|n| format!("test(={n})"))
                .collect::<Vec<_>>()
                .join(" | ");
            format!("(binary_id(={binary_id}) & ({inner}))")
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Write the nextest config file that pins the run to `filter_expr`, and
/// return its absolute path for passing to nextest via `--config-file`.
///
/// The affected-test selection reaches nextest as a `default-filter` inside a
/// config file rather than as inline `-E` arguments. A large affected set
/// built an `-E` argument list megabytes long, which overflowed Windows'
/// ~32 KB `CreateProcess` command-line limit (`os error 206`). A config file
/// has no such limit: the command line stays a fixed `--config-file <path>`
/// no matter how many tests are selected.
///
/// `--config-file` replaces nextest's repo-config slot
/// (`<workspace>/.config/nextest.toml`), so the project's own config — if any
/// — is merged in: every key it sets is preserved and only `default-filter`
/// keys are touched, keeping the project's
/// profiles, setup-scripts, timeouts and JUnit settings intact. When the
/// project already sets `default-filter`, the selection is intersected with
/// it so the effective set matches the old inline-`-E` behavior (`-E` was
/// likewise intersected with the default filter). The same goes for every
/// other profile that sets its own `default-filter`: it replaces the default
/// profile's rather than inheriting it, so without the intersection a
/// forwarded `--profile` naming it would run that filter's whole set.
pub(crate) fn write_nextest_config(project_root: &Path, filter_expr: &str) -> Result<PathBuf> {
    let project_config = project_root.join(".config").join("nextest.toml");
    let existing = match std::fs::read_to_string(&project_config) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(e).with_context(|| format!("failed to read {}", project_config.display()))
        }
    };
    let mut doc: toml_edit::DocumentMut = existing
        .parse()
        .with_context(|| format!("failed to parse {}", project_config.display()))?;

    let intersect = |existing: Option<&str>| match existing {
        Some(existing) => format!("({filter_expr}) & ({existing})"),
        None => filter_expr.to_string(),
    };
    let default_filter = intersect(
        doc.get("profile")
            .and_then(|p| p.get("default"))
            .and_then(|d| d.get("default-filter"))
            .and_then(|v| v.as_str()),
    );
    doc["profile"]["default"]["default-filter"] = toml_edit::value(default_filter);
    // Any other profile's own `default-filter` replaces the default one, so
    // selecting that profile (`-- --profile ci`) would drop the selection.
    // Profiles without one inherit `default`'s, set just above.
    if let Some(profiles) = doc["profile"].as_table_like_mut() {
        for (name, profile) in profiles.iter_mut() {
            if name == "default" {
                continue;
            }
            let Some(profile) = profile.as_table_like_mut() else {
                continue;
            };
            let Some(existing) = profile.get("default-filter").and_then(|v| v.as_str()) else {
                continue;
            };
            let filter = intersect(Some(existing));
            profile.insert("default-filter", toml_edit::value(filter));
        }
    }

    let dir = affected_dir(project_root);
    std::fs::create_dir_all(&dir).context("failed to create target/affected dir")?;
    // PID-suffixed so two concurrent `cargo affected` runs can't overwrite
    // each other's selection between writing the file and nextest reading it
    // — the same reasoning as the `profraw-<pid>` staging dir. The caller
    // removes it once nextest exits.
    let path = dir.join(format!("nextest-config-{}.toml", std::process::id()));
    std::fs::write(&path, doc.to_string())
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(path)
}

/// Long `cargo nextest run`-only flags with no value token. Dropped from the
/// listing args; `list` would reject every one of them.
const RUN_ONLY_BARE: &[&str] = &[
    "--fail-fast",
    "--ff",
    "--no-fail-fast",
    "--nff",
    "--no-run",
    "--no-capture",
    "--nocapture",
    "--no-input-handler",
    "--no-output-indent",
    "--hide-progress-bar",
];

/// Long `cargo nextest run`-only flags that consume a value. The value may
/// follow as a separate token (`--flag value`) or be joined (`--flag=value`).
///
/// Two entries are not run-only — `list` accepts them too, but forwarding
/// them would corrupt the listing: `--message-format` appears on both with
/// disjoint value sets (`nextest_list` always passes its own
/// `--message-format json`, so the user's would duplicate or break it), and
/// `--partition` must be applied exactly once, at run time (see its comment
/// below).
const RUN_ONLY_VALUED: &[&str] = &[
    "--retries",
    "--max-fail",
    "--no-tests",
    "--status-level",
    "--final-status-level",
    "--failure-output",
    "--success-output",
    "--message-format",
    "--message-format-version",
    "--max-progress-running",
    "--show-progress",
    "--stress-count",
    "--stress-duration",
    "--debugger",
    "--tracer",
    "--flaky-result",
    "--test-threads",
    "--jobs",
    // The one run-only *filter* option: `-R`/`--rerun <RUN_ID_OR_RECORDING>`
    // re-runs the tests a previous recorded run failed. Every other filter is
    // shared with `list`, which is why a filter-forwarding denylist has to
    // name this one explicitly — `cargo nextest list` rejects it.
    "--rerun",
    // `list` shares `--partition`, but it has to be applied *once*, to the
    // selection, at run time. Forwarded, it applies twice: the listing tags
    // the tests outside the shard's bucket `filter-match: { status:
    // "mismatch", reason: "partition" }`, so they land in `Listing::excluded`
    // and drop out of the selection, and `nextest run --partition` then
    // splits that already-split set again. With `count:`/`slice:` the buckets
    // are positional, so the second split lands on different tests than the
    // first: on a 4-test crate where every test is affected, `count:1/2` and
    // `count:2/2` together run two of the four and exit 0 on both — affected
    // tests silently skipped, which is the one failure mode this tool cannot
    // detect downstream. (`hash:` happens to be idempotent, but the flag is
    // one value space and is denylisted whole.)
    "--partition",
];

/// Short `cargo nextest run`-only flags that consume a value: `-j`
/// (`--test-threads`) and `-R` (`--rerun`).
const RUN_ONLY_SHORT_VALUED: &[&str] = &["-j", "-R"];

/// Drop `cargo nextest run`-only flags from the post-`--` passthrough so the
/// `cargo nextest list` used for new-test detection enumerates the same test
/// set as the eventual `cargo nextest run`. Everything else — cargo build
/// flags, positional substring filters, `-E`/`--filterset` expressions,
/// `--exact`/`--skip`/`--run-ignored` libtest-compatible options — is shared
/// between `list` and `run` and passes through unchanged. Two filter options
/// are exceptions and sit in the denylist with the execution flags:
/// `-R`/`--rerun`, which `run` alone accepts, and `--partition`, which both
/// accept but which must be applied only once, to the run's selection.
///
/// Run-only flags govern execution: failure handling (`--retries`,
/// `--no-fail-fast`, `--max-fail`), test parallelism (`-j`/`--test-threads`),
/// output formatting (`--status-level`, `--message-format`), and progress
/// (`--show-progress`, `--hide-progress-bar`). `list` rejects every one of
/// them. Build flags and filters affect *which* test cases exist and which
/// match — `list` needs them to enumerate the right set with the right
/// `filter-match` tagging.
///
/// The denylist must stay complete against nextest's CLI. A future
/// `cargo nextest run`-only flag not added here would be forwarded to
/// `cargo nextest list`, which would reject the unknown argument and exit
/// non-zero, surfacing the omission as a hard error during the listing
/// step. That matches this repo's prefer-loud-over-silent stance: the
/// previous build-flag *allowlist* dropped any unknown flag, so a future
/// build flag silently produced a listing that did not match the run.
///
/// The `--message-format`/`--partition` class is the one that fails quietly,
/// since `list` accepts both: a shared flag that means something different to
/// a listing than to a run has to be recognised as such and denylisted by
/// hand. Adding a shared *filter* flag is the case to watch — ask whether
/// applying it to the listing and again to the run yields the same test set.
pub(crate) fn args_for_listing(nextest_args: &[String]) -> Vec<String> {
    drop_flags(
        nextest_args,
        RUN_ONLY_BARE,
        RUN_ONLY_VALUED,
        RUN_ONLY_SHORT_VALUED,
    )
}

/// Long spellings of nextest's filterset flag: `--filterset` plus the
/// `--filter-expr` alias 0.9.132 still accepts without listing in `--help`.
/// The short `-E` is handled alongside.
const FILTERSET_VALUED: &[&str] = &["--filterset", "--filter-expr"];

/// Drop the caller's `-E`/`--filterset` expressions from listing args so a
/// filterset the *tool* supplies is the only one in play.
///
/// `cargo nextest list` unions repeated `-E` flags, so resolving a
/// `[*.metadata.affected]` rule against a listing that still carried the
/// user's expression would report every test the *user's* expression matches
/// as a hit for that rule. Positional substring filters need no such
/// treatment: nextest intersects test-name filters with filtersets (verified
/// against 0.9.132 — `-E test(=a) b` matches nothing), so a retained
/// positional can only narrow a rule's set to the tests `nextest run` would
/// actually admit.
pub(crate) fn args_without_filtersets(list_args: &[String]) -> Vec<String> {
    drop_flags(list_args, &[], FILTERSET_VALUED, &["-E"])
}

/// Remove `bare` flags, `valued` long flags (with their value, whether a
/// separate token or `=`-joined), and `short_valued` short flags (separate,
/// `=`-joined, or joined as `-jN`) from `args`. Everything else passes
/// through in order.
fn drop_flags(
    args: &[String],
    bare: &[&str],
    valued: &[&str],
    short_valued: &[&str],
) -> Vec<String> {
    let mut out = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let name = arg.split('=').next().unwrap_or(arg);
        if bare.contains(&name) {
            continue;
        }
        if valued.contains(&name) {
            // Drop the flag, and (when the value rides as a separate token)
            // the value too.
            if !arg.contains('=') {
                iter.next();
            }
            continue;
        }
        if short_valued.contains(&arg.as_str()) {
            iter.next();
            continue;
        }
        // Joined short form `-j4`. `-j=4` is unusual but the prefix check
        // catches it; the name-then-`=` split above already routed `-j=4`
        // away from the bare/valued long-flag arms.
        if short_valued.iter().any(|s| arg.starts_with(*s)) && arg.len() > 2 {
            continue;
        }
        out.push(arg.clone());
    }
    out
}

/// Splice a tool-supplied `-E <expr>` into the caller's listing args, ahead of
/// any `--` separator rather than after the whole vector.
///
/// Everything past a `--` in the passthrough is a *test binary* argument — the
/// only position `cargo nextest list` accepts the libtest-compat spellings
/// [`args_for_listing`] forwards (`--exact`, `--skip`). nextest rejects one of
/// its own flags there outright — "failed to parse test binary arguments
/// `-E`: arguments are unsupported" — so appending blindly turned
/// `cargo affected run -- -- --skip foo` on a project with a matching
/// `[*.metadata.affected]` rule into a hard listing failure — reported against
/// a filterset that was never at fault.
fn splice_filter_expr(list_args: &[String], filter_expr: Option<&str>) -> Vec<String> {
    let Some(expr) = filter_expr else {
        return list_args.to_vec();
    };
    let split = list_args
        .iter()
        .position(|a| a == "--")
        .unwrap_or(list_args.len());
    let mut out = list_args[..split].to_vec();
    out.push("-E".to_string());
    out.push(expr.to_string());
    out.extend_from_slice(&list_args[split..]);
    out
}

/// Result of `cargo nextest list`: every testcase as a (binary_id, test_name)
/// pair, the subset nextest's filter excludes, plus per-binary metadata.
pub(crate) struct Listing {
    /// Every testcase nextest enumerated, filter-matched or not. The
    /// complete set — `collect --diff` prunes DB rows against it, so a test
    /// merely excluded by the current filter must stay in here or its rows
    /// would be dropped.
    pub(crate) tests: Vec<TestId>,
    /// Subset of `tests` that nextest reports with `filter-match: { status:
    /// "mismatch" }`. `cargo nextest run` skips every test in here, so
    /// new-test detection must exclude them or each surfaces as `(new)`
    /// every run, and the affected loop must exclude them or stale coverage
    /// rows that overlap a hunk would pull a now-skipped test back in.
    /// Unifies all four filter sources nextest knows about: `#[ignore]`d
    /// tests (`reason: "ignored"`), positional substring filters
    /// (`reason: "string"`), `-E`/`--filterset` expressions
    /// (`reason: "expression"`), and the project's own `default-filter`.
    pub(crate) excluded: BTreeSet<TestId>,
    pub(crate) binaries: Vec<BinaryEntry>,
    /// The Cargo-built executables (`[[bin]]` targets) the build produced,
    /// from nextest's `non-test-binaries`. A test that runs one through
    /// `CARGO_BIN_EXE_*` leaves that executable's profile beside its own.
    pub(crate) executables: Vec<ExecutableEntry>,
}

/// One `[[bin]]` executable in nextest's listing, named the way `cargo
/// metadata` names its target.
#[derive(Debug, Clone)]
pub(crate) struct ExecutableEntry {
    pub(crate) package_id: String,
    pub(crate) name: String,
    pub(crate) path: PathBuf,
}

/// One binary in nextest's listing. `binary_path` is where its coverage map
/// comes from and what names the map file; the runner shim sources binary_id
/// directly from `NEXTEST_BINARY_ID` at test time.
#[derive(Debug, Clone)]
pub(crate) struct BinaryEntry {
    pub(crate) binary_id: String,
    pub(crate) binary_path: PathBuf,
}

/// A rustflags environment variable to set on a cargo child: which one, and
/// its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RustFlags {
    pub(crate) var: &'static str,
    pub(crate) value: String,
}

/// The targets cargo builds the test binaries for, and the rustflags it
/// builds them with.
pub(crate) struct UserBuild {
    /// Target triples, as cargo keys `target.<triple>` config tables. The
    /// runner shim is registered under each one.
    pub(crate) triples: Vec<String>,
    /// The rustflags every one of those targets resolves to.
    pub(crate) rustflags: Vec<String>,
}

/// The targets cargo would build the test binaries for, and the rustflags it
/// would build them with, from every source cargo reads them from.
///
/// Cargo's sources are mutually exclusive — `CARGO_ENCODED_RUSTFLAGS`, then
/// `RUSTFLAGS`, then `target.<triple>` / `target.<cfg>.rustflags`, then
/// `build.rustflags` — and only the first one present is used. Collect has to
/// set one of the environment variables to add `-C instrument-coverage`, which
/// would silently shadow any flags from `.cargo/config.toml`; resolving them
/// here and carrying them along keeps the instrumented build compiling the
/// same code `run` and `status` see (#184).
///
/// Config discovery starts at `project_root`, the directory every cargo child
/// runs in. The target is the one cargo would build for: `--target` in the
/// passthrough, else `build.target` / `CARGO_BUILD_TARGET`, else the host —
/// which is also what `target.<cfg>` tables are matched against. Several
/// targets with different flags can't share one environment variable, so that
/// case errors rather than instrumenting some of them with the wrong flags.
///
/// Cargo merges `CARGO_BUILD_RUSTFLAGS` with the config files'
/// `build.rustflags` (file values first, as for every array config value),
/// where cargo-config2 replaces the file value; [`BuildRustflagsMerge`]
/// restores cargo's merge.
///
/// cargo-config2 doesn't follow cargo's config `include`, so a setting that
/// reaches cargo only through an included file is rejected up front by
/// [`reject_included_build_settings`] rather than silently dropped — unless
/// `CARGO_ENCODED_RUSTFLAGS` or `RUSTFLAGS` is set. Cargo then ignores every
/// config-file rustflags source, included or not, and cargo-config2 resolves
/// the environment variable the same way, so there is nothing to drop.
pub(crate) fn resolve_user_build(
    project_root: &Path,
    nextest_args: &[String],
) -> Result<UserBuild> {
    let env_overrides_config = std::env::var_os("CARGO_ENCODED_RUSTFLAGS").is_some()
        || std::env::var_os("RUSTFLAGS").is_some();
    let cli_targets = cli_targets(nextest_args);
    let config = cargo_config2::Config::load_with_cwd(project_root)
        .context("failed to load cargo configuration")?;
    let targets = config
        .build_target_for_config(cli_targets.iter().map(String::as_str))
        .context("failed to resolve the build target")?;
    let triples: Vec<String> = targets.iter().map(|t| t.triple().to_string()).collect();
    if !env_overrides_config {
        let target_fixed =
            !cli_targets.is_empty() || std::env::var_os("CARGO_BUILD_TARGET").is_some();
        let probe = load_build_tier_probe(project_root)?;
        let mut build_tier_used = false;
        for target in &targets {
            build_tier_used |= uses_build_tier(&probe, target)
                .with_context(|| format!("failed to resolve rustflags for {}", target.triple()))?;
        }
        reject_included_build_settings(
            project_root,
            &IncludeGuard {
                target_fixed,
                triples: &triples,
                build_tier_used,
            },
        )?;
    }
    let build_merge = BuildRustflagsMerge::load(project_root, env_overrides_config)?;
    let mut resolved: Option<Vec<String>> = None;
    for target in targets {
        let flags = match &build_merge {
            Some(merge) => merge.rustflags(&target),
            None => config
                .rustflags(&target)
                .map(|f| f.map(|f| f.flags).unwrap_or_default())
                .map_err(anyhow::Error::from),
        }
        .with_context(|| format!("failed to resolve rustflags for {}", target.triple()))?;
        match &resolved {
            None => resolved = Some(flags),
            Some(prev) if *prev == flags => {}
            Some(prev) => bail!(
                "the build targets resolve to different rustflags ({prev:?} vs {flags:?}); \
                 collect passes one set to every target, so run it once per target"
            ),
        }
    }
    Ok(UserBuild {
        triples,
        rustflags: resolved.unwrap_or_default(),
    })
}

/// Restores cargo's merge of `CARGO_BUILD_RUSTFLAGS` into the build tier.
///
/// cargo-config2 0.1.45 lets the variable replace the config files'
/// `build.rustflags`; cargo appends the variable's flags to the file value
/// instead. The merge only matters when the build tier is the one cargo uses —
/// any `target.<triple>` / `target.<cfg>` rustflags win outright and leave
/// both build-level sources unread. So `probe` resolves with the variable
/// replaced by [`BUILD_TIER_PROBE`]: a target whose flags come back as exactly
/// that marker uses the build tier, and gets `file` followed by `env`.
struct BuildRustflagsMerge {
    probe: cargo_config2::Config,
    file: Vec<String>,
    env: Vec<String>,
}

/// A rustflag no config writes, standing in for `CARGO_BUILD_RUSTFLAGS` so
/// [`BuildRustflagsMerge`] can tell which tier cargo-config2 picked.
const BUILD_TIER_PROBE: &str = "--cfg=cargo_affected_build_tier_probe";

impl BuildRustflagsMerge {
    /// `None` unless `CARGO_BUILD_RUSTFLAGS` is set and read: with `RUSTFLAGS`
    /// or `CARGO_ENCODED_RUSTFLAGS` set (`env_overrides_config`), cargo reads
    /// neither build-level source.
    fn load(project_root: &Path, env_overrides_config: bool) -> Result<Option<Self>> {
        let env = match std::env::var_os("CARGO_BUILD_RUSTFLAGS") {
            Some(flags) if !env_overrides_config => flags
                .into_string()
                .map_err(|_| anyhow::anyhow!("CARGO_BUILD_RUSTFLAGS is not valid UTF-8"))?,
            _ => return Ok(None),
        };
        let env_without =
            || std::env::vars_os().filter(|(k, _)| k.as_os_str() != "CARGO_BUILD_RUSTFLAGS");
        let load = |options| {
            cargo_config2::Config::load_with_options(project_root, options)
                .context("failed to load cargo configuration")
        };
        let file = load(cargo_config2::ResolveOptions::default().env(env_without()))?
            .build
            .rustflags
            .map(|f| f.flags)
            .unwrap_or_default();
        Ok(Some(Self {
            probe: load_build_tier_probe(project_root)?,
            file,
            env: env.split_whitespace().map(str::to_string).collect(),
        }))
    }

    fn rustflags(&self, target: &cargo_config2::TargetTripleRef<'_>) -> Result<Vec<String>> {
        let flags = self
            .probe
            .rustflags(target)?
            .map(|f| f.flags)
            .unwrap_or_default();
        Ok(merge_build_tier(flags, &self.file, &self.env))
    }
}

/// The cargo config with [`BUILD_TIER_PROBE`] in place of
/// `CARGO_BUILD_RUSTFLAGS`, so a target whose resolved flags are exactly the
/// probe is one cargo builds with the build tier (see [`uses_build_tier`]).
fn load_build_tier_probe(project_root: &Path) -> Result<cargo_config2::Config> {
    let env = std::env::vars_os()
        .filter(|(k, _)| k.as_os_str() != "CARGO_BUILD_RUSTFLAGS")
        .chain([("CARGO_BUILD_RUSTFLAGS".into(), BUILD_TIER_PROBE.into())]);
    cargo_config2::Config::load_with_options(
        project_root,
        cargo_config2::ResolveOptions::default().env(env),
    )
    .context("failed to load cargo configuration")
}

/// Whether cargo builds `target` with the build tier (`build.rustflags` /
/// `CARGO_BUILD_RUSTFLAGS`) rather than a `target.<triple>` / `target.<cfg>`
/// tier, judged from the config [`load_build_tier_probe`] returns. Only
/// meaningful when neither `RUSTFLAGS` nor `CARGO_ENCODED_RUSTFLAGS` is set.
fn uses_build_tier(
    probe: &cargo_config2::Config,
    target: &cargo_config2::TargetTripleRef<'_>,
) -> Result<bool> {
    let flags = probe
        .rustflags(target)?
        .map(|f| f.flags)
        .unwrap_or_default();
    Ok(flags == [BUILD_TIER_PROBE])
}

/// `resolved` — one target's flags with [`BUILD_TIER_PROBE`] standing in for
/// `CARGO_BUILD_RUSTFLAGS` — as cargo would build with: the build tier's
/// `file` and `env` flags when `resolved` is just the probe, else `resolved`
/// unchanged, since a target tier took precedence.
fn merge_build_tier(resolved: Vec<String>, file: &[String], env: &[String]) -> Vec<String> {
    if resolved == [BUILD_TIER_PROBE] {
        file.iter().chain(env).cloned().collect()
    } else {
        resolved
    }
}

/// What decides whether an included config setting can reach the build; see
/// [`reject_included_build_settings`].
struct IncludeGuard<'a> {
    /// `--target` in the passthrough or `CARGO_BUILD_TARGET` decides the
    /// target, so an included `build.target` can't change it.
    target_fixed: bool,
    /// The resolved build targets.
    triples: &'a [String],
    /// Some build target uses the build tier — no `target.*` rustflags from
    /// the conventional config files match it — so an included
    /// `build.rustflags` would reach rustc.
    build_tier_used: bool,
}

/// Errors if a cargo config file `include`s — directly or transitively — a
/// file that sets anything [`resolve_user_build`] reads: `build.rustflags`
/// when some target uses the build tier, `build.target`, or
/// `target.<cfg>.rustflags` / `target.<triple>.rustflags` for one of the
/// resolved build `triples`.
///
/// Cargo (1.94+) merges `include = ["flags.toml"]` /
/// `include = [{ path = "…", optional = true }]` into the including file, but
/// cargo-config2 only loads the conventional config files. Without this check
/// such flags would be missing from the resolved set, and the environment
/// variable collect sets would then mask them from cargo too — the #184 bug
/// again, one indirection further. Includes that set unrelated keys (aliases,
/// `[env]`, …) are fine, and so is an included `build.target` when
/// `target_fixed` — `--target` in the passthrough or `CARGO_BUILD_TARGET`
/// already decides the target, so the file can't change it. So is a
/// `target.<triple>` table for a triple this build doesn't target: cargo never
/// reads it. Nor is an included `build.rustflags` when a `target.*` tier from
/// the conventional files wins for every build target: cargo reads only the
/// first rustflags source present, so it never reads the build tier. An
/// included `target.*` table that would win instead is rejected on its own.
/// `target.<cfg>` tables are always rejected, since telling whether
/// one matches would mean evaluating the cfg. If the target itself comes from
/// an included `build.target`, that file is rejected on its own, so the
/// `triples` resolved without it never let a mismatch through. A missing
/// include is skipped: cargo reports it itself, or ignores it when it's
/// optional.
fn reject_included_build_settings(project_root: &Path, guard: &IncludeGuard<'_>) -> Result<()> {
    for config_path in cargo_config2::Walk::new(project_root) {
        let mut stack = vec![config_path.clone()];
        let mut seen = BTreeSet::new();
        while let Some(path) = stack.pop() {
            if !seen.insert(path.clone()) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let doc: toml_edit::DocumentMut = text
                .parse()
                .with_context(|| format!("failed to parse {}", path.display()))?;
            if path != config_path {
                if let Some(key) = build_setting_key(&doc, guard) {
                    bail!(
                        "{} sets `{key}` and reaches cargo through `include` in {}; \
                         collect can't resolve rustflags from included config files, so it \
                         would build with different flags than cargo. Move the setting into {}",
                        path.display(),
                        config_path.display(),
                        config_path.display(),
                    );
                }
            }
            let dir = path.parent().unwrap_or(Path::new("."));
            stack.extend(config_includes(&doc).into_iter().map(|p| dir.join(p)));
        }
    }
    Ok(())
}

/// The first key in `doc` that feeds rustflags resolution, if any.
/// `build.rustflags` counts only when some target uses the build tier;
/// `build.target` only when nothing outranking it has fixed the target;
/// a `target.<triple>` table only when the build targets hold its triple.
fn build_setting_key(
    doc: &toml_edit::DocumentMut,
    guard: &IncludeGuard<'_>,
) -> Option<&'static str> {
    let build = doc.get("build");
    if guard.build_tier_used && build.and_then(|b| b.get("rustflags")).is_some() {
        Some("build.rustflags")
    } else if !guard.target_fixed && build.and_then(|b| b.get("target")).is_some() {
        Some("build.target")
    } else if doc
        .get("target")
        .and_then(|t| t.as_table_like())
        .is_some_and(|t| {
            t.iter().any(|(key, v)| {
                v.get("rustflags").is_some()
                    && (key.starts_with("cfg(") || guard.triples.iter().any(|t| t == key))
            })
        })
    {
        Some("target.<triple>.rustflags")
    } else {
        None
    }
}

/// Paths named by a config file's top-level `include`: strings, or tables
/// with a `path` key. Relative paths resolve against the including file's
/// directory.
fn config_includes(doc: &toml_edit::DocumentMut) -> Vec<String> {
    let Some(include) = doc.get("include") else {
        return Vec::new();
    };
    let entry_path = |v: &toml_edit::Value| match v {
        toml_edit::Value::String(s) => Some(s.value().clone()),
        toml_edit::Value::InlineTable(t) => t.get("path")?.as_str().map(str::to_string),
        _ => None,
    };
    if let Some(array) = include.as_array() {
        array.iter().filter_map(entry_path).collect()
    } else if let Some(tables) = include.as_array_of_tables() {
        tables
            .iter()
            .filter_map(|t| t.get("path")?.as_str().map(str::to_string))
            .collect()
    } else {
        Vec::new()
    }
}

/// Values of `--target` in the passthrough, before any `--` (past it, arguments
/// belong to the test binaries).
fn cli_targets(nextest_args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut iter = nextest_args.iter().take_while(|a| a.as_str() != "--");
    while let Some(arg) = iter.next() {
        if let Some(value) = arg.strip_prefix("--target=") {
            out.push(value.to_string());
        } else if arg == "--target" {
            if let Some(value) = iter.next() {
                out.push(value.clone());
            }
        }
    }
    out
}

/// `user` — the flags [`resolve_user_build`] found — with
/// `-C instrument-coverage` appended, in an environment variable cargo reads
/// ahead of every config-file source.
///
/// Both variables outrank the config file, so either carries the full set.
/// `RUSTFLAGS` is the default, matching what a test that spawns its own cargo
/// would inherit and override outside collect. It splits on whitespace, so it
/// can't hold an argument containing a space (`--cfg probe="a b"`); the
/// encoded variable — arguments separated by the ASCII unit separator,
/// `\x1f` — is used for those, and whenever the user set
/// `CARGO_ENCODED_RUSTFLAGS` themselves, since cargo would otherwise ignore a
/// `RUSTFLAGS` set alongside it.
///
/// `encoded_set` is whether `CARGO_ENCODED_RUSTFLAGS` is in the environment
/// (set but empty counts), passed in so the choice is testable without
/// mutating the process environment.
pub(crate) fn coverage_rustflags(user: Vec<String>, encoded_set: bool) -> Result<RustFlags> {
    let mut flags = cargo_config2::Flags::from(user);
    flags.push("-C");
    flags.push("instrument-coverage");
    if encoded_set || flags.flags.iter().any(|f| f.contains(char::is_whitespace)) {
        let value = flags
            .encode()
            .context("a rustflag contains the \\x1f separator CARGO_ENCODED_RUSTFLAGS uses")?;
        return Ok(RustFlags {
            var: "CARGO_ENCODED_RUSTFLAGS",
            value,
        });
    }
    Ok(RustFlags {
        var: "RUSTFLAGS",
        value: flags.flags.join(" "),
    })
}

/// Enumerate all tests via `cargo nextest list --message-format json`.
///
/// `rustflags_override` sets the rustflags variable cargo will read in the
/// child env (collect passes the user's flags plus `-C instrument-coverage`,
/// see [`coverage_rustflags`]; run/status leave it `None` to inherit the
/// user's environment). `build_dir`, when set, routes build artifacts into that
/// directory (via `--target-dir`) and points LLVM_PROFILE_FILE at the same
/// directory so build-script profraws land alongside cargo's debug/ tree
/// rather than in the project root. Only collect passes this — run/status
/// reuse the user's default target/.
///
/// `list_args` are the cargo build flags and nextest filters (`--features`,
/// `-p`, positional substrings, `-E` expressions, `--exact`, …) extracted
/// from the post-`--` passthrough by [`args_for_listing`]. They must match
/// the build config of the subsequent `cargo nextest run`, or the listing
/// enumerates a different test set than the run builds and new-test
/// detection ("listed minus DB") becomes unsound. The filter args additionally
/// tag each testcase with `filter-match.status` so the selection layer can
/// honor positional/`-E` filters the same way nextest run will.
///
/// `filter_expr`, when set, passes `-E <expr>` so each testcase is tagged
/// against a nextest filterset — used to resolve `[workspace.metadata.affected]`
/// rules to concrete tests. It restricts nothing about *which* testcases the
/// JSON reports (see [`Listing::excluded`]); it is spliced ahead of any `--`
/// in `list_args` by [`splice_filter_expr`]. Leave `None` for a full listing.
pub(crate) fn nextest_list(
    project_root: &Path,
    rustflags_override: Option<&RustFlags>,
    build_dir: Option<&Path>,
    list_args: &[String],
    filter_expr: Option<&str>,
) -> Result<Listing> {
    let mut cmd = Command::new("cargo");
    cmd.arg("nextest")
        .arg("list")
        .arg("--message-format")
        .arg("json")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .current_dir(project_root);
    if let Some(rf) = rustflags_override {
        cmd.env(rf.var, &rf.value);
    }
    if let Some(dir) = build_dir {
        cmd.arg("--target-dir").arg(dir);
        cmd.env("LLVM_PROFILE_FILE", dir.join("build-%p-%m.profraw"));
    }
    for a in splice_filter_expr(list_args, filter_expr) {
        cmd.arg(a);
    }
    let output = cmd
        .spawn()
        .context("failed to spawn cargo nextest list")?
        .wait_with_output()
        .context("failed to wait for cargo nextest list")?;
    if !output.status.success() {
        bail!(
            "cargo nextest list failed (exit {:?})",
            output.status.code()
        );
    }

    let stdout = std::str::from_utf8(&output.stdout)
        .context("cargo nextest list stdout was not valid UTF-8")?;
    let json: serde_json::Value =
        serde_json::from_str(stdout).context("failed to parse nextest list JSON")?;

    let mut tests = BTreeSet::new();
    let mut excluded = BTreeSet::new();
    let mut binaries = Vec::new();
    if let Some(suites) = json.get("rust-suites").and_then(|v| v.as_object()) {
        for suite in suites.values() {
            let binary_id = suite
                .get("binary-id")
                .and_then(|v| v.as_str())
                .context("nextest list entry missing binary-id")?
                .to_string();
            let binary_path = suite
                .get("binary-path")
                .and_then(|v| v.as_str())
                .context("nextest list entry missing binary-path")?;
            binaries.push(BinaryEntry {
                binary_id: binary_id.clone(),
                binary_path: PathBuf::from(binary_path),
            });
            let Some(cases) = suite.get("testcases").and_then(|v| v.as_object()) else {
                continue;
            };
            for (name, case) in cases {
                let test_id = TestId::new(binary_id.clone(), name.clone());
                let filter_match = case
                    .get("filter-match")
                    .context("nextest list testcase missing `filter-match`")?;
                let status = filter_match
                    .get("status")
                    .and_then(|v| v.as_str())
                    .context("nextest list testcase missing `filter-match.status`")?;
                if status != "matches" {
                    excluded.insert(test_id.clone());
                }
                tests.insert(test_id);
            }
        }
    }
    Ok(Listing {
        tests: tests.into_iter().collect(),
        excluded,
        binaries,
        executables: non_test_executables(&json)?,
    })
}

/// The `bin-exe` entries of nextest's `rust-build-meta.non-test-binaries`,
/// with their paths (which nextest gives relative to the target directory)
/// made absolute. Other kinds — dylibs and the like — are loaded into a
/// process rather than spawned as one, and aren't covered here.
fn non_test_executables(json: &serde_json::Value) -> Result<Vec<ExecutableEntry>> {
    let Some(meta) = json.get("rust-build-meta") else {
        return Ok(Vec::new());
    };
    let Some(by_package) = meta.get("non-test-binaries").and_then(|v| v.as_object()) else {
        return Ok(Vec::new());
    };
    let target_dir = meta
        .get("target-directory")
        .and_then(|v| v.as_str())
        .context("nextest list `rust-build-meta` missing `target-directory`")?;
    let mut out = Vec::new();
    for (package_id, entries) in by_package {
        for entry in entries.as_array().into_iter().flatten() {
            if entry.get("kind").and_then(|v| v.as_str()) != Some("bin-exe") {
                continue;
            }
            let name = entry
                .get("name")
                .and_then(|v| v.as_str())
                .context("nextest non-test binary missing `name`")?;
            let path = entry
                .get("path")
                .and_then(|v| v.as_str())
                .context("nextest non-test binary missing `path`")?;
            out.push(ExecutableEntry {
                package_id: package_id.clone(),
                name: name.to_string(),
                path: Path::new(target_dir).join(path),
            });
        }
    }
    Ok(out)
}

/// Ensure `cargo nextest` is available and recent enough that it sets
/// `NEXTEST_BINARY_ID` per test invocation (the runner shim relies on it
/// to attribute coverage). Fails with an install hint otherwise.
pub(crate) fn require_nextest(project_root: &Path) -> Result<()> {
    let output = Command::new("cargo")
        .arg("nextest")
        .arg("--version")
        .current_dir(project_root)
        .stderr(std::process::Stdio::null())
        .output();
    let stdout = match output {
        Ok(o) if o.status.success() => o.stdout,
        _ => bail!(
            "cargo-affected requires cargo-nextest >= {MIN_NEXTEST_VERSION}. \
             Install it with `cargo install cargo-nextest --locked`."
        ),
    };
    // `cargo nextest --version` prints `cargo-nextest 0.9.132 (...)`. Pull
    // out the second whitespace-separated field on the first line.
    let line = std::str::from_utf8(&stdout)
        .unwrap_or_default()
        .lines()
        .next()
        .unwrap_or("");
    let version = line.split_whitespace().nth(1).unwrap_or("");
    if !nextest_version_at_least(version, MIN_NEXTEST_VERSION) {
        bail!(
            "cargo-affected requires cargo-nextest >= {MIN_NEXTEST_VERSION} \
             (NEXTEST_BINARY_ID env support); found {:?}. \
             Upgrade with `cargo install cargo-nextest --locked`.",
            version,
        );
    }
    Ok(())
}

/// First nextest release that sets `NEXTEST_BINARY_ID` (and `NEXTEST_TEST_NAME`).
const MIN_NEXTEST_VERSION: &str = "0.9.116";

/// Compare `actual` >= `required` using semver-ish dotted-number ordering.
/// Trailing pre-release/build metadata after `-` or `+` is ignored.
/// Conservative: any unparsable version is treated as too old.
fn nextest_version_at_least(actual: &str, required: &str) -> bool {
    fn parts(v: &str) -> Option<Vec<u64>> {
        v.split(['-', '+'])
            .next()?
            .split('.')
            .map(|p| p.parse().ok())
            .collect()
    }
    match (parts(actual), parts(required)) {
        (Some(a), Some(r)) => a >= r,
        _ => false,
    }
}

/// Drop rows for tests that have vanished from the nextest listing, and say
/// how many went.
///
/// Three paths reach this same point from different directions — a `--diff`
/// with nothing to recollect, a `--diff` after its run, and the no-results
/// handler — and they are all reporting one fact, so they report it one way.
fn prune_and_report(db: &mut Db, env_fingerprint: &str, listed: &BTreeSet<TestId>) -> Result<()> {
    let pruned = db.prune_missing_tests(env_fingerprint, listed)?;
    if pruned > 0 {
        let s = plural_s(pruned);
        eprintln!("pruned {pruned} test{s} no longer present in nextest list");
    }
    Ok(())
}

/// Find an LLVM tool by name.
fn find_llvm_tool(name: &str) -> Result<PathBuf> {
    // `EXE_SUFFIX` is `.exe` on Windows and empty elsewhere — `llvm-tools`
    // ships as `llvm-cov.exe` / `llvm-profdata.exe` on `*-windows-msvc`, so
    // probing the bare name finds nothing without it.
    let exe_name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    if let Ok(output) = Command::new("rustc").arg("--print").arg("sysroot").output() {
        if output.status.success() {
            let sysroot = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let tool_path = PathBuf::from(&sysroot)
                .join("lib")
                .join("rustlib")
                .join(current_target())
                .join("bin")
                .join(&exe_name);
            if tool_path.exists() {
                return Ok(tool_path);
            }
        }
    }

    #[cfg(target_os = "macos")]
    if let Ok(output) = Command::new("xcrun").arg("--find").arg(name).output() {
        if output.status.success() {
            let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !path.is_empty() {
                return Ok(PathBuf::from(path));
            }
        }
    }

    // PATH lookup. `which` on unix, `where` on Windows — both print the
    // resolved path on stdout. `where` may print multiple matches one per
    // line; take the first.
    let which_cmd = if cfg!(windows) { "where" } else { "which" };
    if let Ok(output) = Command::new(which_cmd).arg(&exe_name).output() {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let path = stdout.lines().next().unwrap_or("").trim().to_string();
            if !path.is_empty() {
                return Ok(PathBuf::from(path));
            }
        }
    }

    bail!(
        "could not find {name}. Install `llvm-tools` via `rustup component add llvm-tools` \
         or ensure {name} is on PATH"
    )
}

/// `--config` arguments registering the runner shim for every build target.
/// Cargo looks the runner up under the triple it builds for, so a host-only
/// entry would leave a `--target` or `build.target` build running its tests
/// without the shim — and the collect with no coverage.
fn runner_config_args(triples: &[String], self_path: &Path) -> Vec<String> {
    triples
        .iter()
        .flat_map(|triple| {
            [
                "--config".to_string(),
                format_runner_config(triple, self_path),
            ]
        })
        .collect()
}

/// Build the value for `--config target.<triple>.runner=…` as a TOML
/// array literal. The array form is required because cargo only
/// whitespace-splits the legacy env-var form (`CARGO_TARGET_<TRIPLE>_RUNNER`),
/// which silently breaks any binary path containing a space — common on
/// Windows (`C:\Users\Joe Smith\…`) and macOS
/// (`~/Library/Application Support/…`). Inside the array each element is a
/// TOML basic string, so `\` and `"` need escaping; nothing else realistic
/// in a filesystem path does.
fn format_runner_config(target_triple: &str, self_path: &Path) -> String {
    let escaped = self_path
        .to_string_lossy()
        .replace('\\', r"\\")
        .replace('"', "\\\"");
    format!(r#"target.{target_triple}.runner=["{escaped}", "runner-shim"]"#)
}

/// Get the current rustc target triple.
fn current_target() -> String {
    Command::new("rustc")
        .arg("-vV")
        .output()
        .ok()
        .and_then(|o| {
            let stdout = String::from_utf8_lossy(&o.stdout).to_string();
            stdout
                .lines()
                .find(|l| l.starts_with("host:"))
                .map(|l| l.trim_start_matches("host:").trim().to_string())
        })
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn coverage_rustflags_appends_to_rustflags_by_default() {
        let rf = coverage_rustflags(vec!["-C".into(), "opt-level=3".into()], false).unwrap();
        assert_eq!(rf.var, "RUSTFLAGS");
        assert_eq!(rf.value, "-C opt-level=3 -C instrument-coverage");
    }

    #[test]
    fn coverage_rustflags_with_no_user_flags() {
        let rf = coverage_rustflags(Vec::new(), false).unwrap();
        assert_eq!(rf.var, "RUSTFLAGS");
        assert_eq!(rf.value, "-C instrument-coverage");
    }

    #[test]
    fn coverage_rustflags_keeps_encoded_when_user_set_it() {
        // Cargo reads a set-but-empty CARGO_ENCODED_RUSTFLAGS as "no flags"
        // and ignores RUSTFLAGS, so the coverage flags must go there.
        let rf = coverage_rustflags(Vec::new(), true).unwrap();
        assert_eq!(rf.var, "CARGO_ENCODED_RUSTFLAGS");
        assert_eq!(rf.value, "-C\x1finstrument-coverage");
    }

    #[test]
    fn coverage_rustflags_encodes_an_argument_with_a_space() {
        // A config-file flag can hold a space; RUSTFLAGS would split it.
        let rf = coverage_rustflags(vec!["--cfg".into(), "probe=\"a b\"".into()], false).unwrap();
        assert_eq!(rf.var, "CARGO_ENCODED_RUSTFLAGS");
        assert_eq!(
            rf.value.split('\x1f').collect::<Vec<_>>(),
            ["--cfg", "probe=\"a b\"", "-C", "instrument-coverage"]
        );
    }

    #[test]
    fn cli_targets_reads_both_spellings_before_separator() {
        let args: Vec<String> = [
            "--target",
            "a-b-c",
            "--target-dir",
            "x",
            "--target=d-e-f",
            "--",
            "--target",
            "ignored",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(cli_targets(&args), ["a-b-c", "d-e-f"]);
    }

    use super::*;

    /// `non-test-binaries` paths are relative to the target directory, and
    /// only `bin-exe` entries are executables a test can spawn.
    #[test]
    fn non_test_executables_reads_bin_exes() {
        let json = serde_json::json!({
            "rust-build-meta": {
                "target-directory": "/w/target",
                "non-test-binaries": {
                    "path+file:///w#pkg@0.1.0": [
                        {"name": "child", "kind": "bin-exe", "path": "debug/child"},
                        {"name": "plugin", "kind": "dylib", "path": "debug/libplugin.so"}
                    ]
                }
            }
        });
        let exes = non_test_executables(&json).unwrap();
        assert_eq!(exes.len(), 1);
        assert_eq!(exes[0].package_id, "path+file:///w#pkg@0.1.0");
        assert_eq!(exes[0].name, "child");
        assert_eq!(exes[0].path, Path::new("/w/target").join("debug/child"));
    }

    #[test]
    fn binaries_phrase_selects_the_whole_noun() {
        assert_eq!(binaries_phrase(0), "0 binaries");
        assert_eq!(binaries_phrase(1), "1 binary");
        assert_eq!(binaries_phrase(2), "2 binaries");
    }

    fn listing(binaries: &[(&str, &str)], tests: &[(&str, &str)]) -> Listing {
        Listing {
            tests: tests.iter().map(|(b, t)| TestId::new(*b, *t)).collect(),
            excluded: BTreeSet::new(),
            binaries: binaries
                .iter()
                .map(|(id, path)| BinaryEntry {
                    binary_id: id.to_string(),
                    binary_path: PathBuf::from(path),
                })
                .collect(),
            executables: Vec::new(),
        }
    }

    /// A full collect maps every binary that has a test to run — and only
    /// those. A lib target holding no tests compiles to a binary with no
    /// coverage map at all, which `llvm-cov export` rejects outright.
    #[test]
    fn binaries_for_run_skips_testless_binaries() {
        let listing = listing(
            &[
                ("sample", "deps/sample-1"),
                ("sample::golden", "deps/golden-2"),
            ],
            &[("sample::golden", "golden_matches")],
        );
        let mapped: Vec<&str> = binaries_for_run(&listing, None)
            .iter()
            .map(|b| b.binary_id.as_str())
            .collect();
        assert_eq!(mapped, ["sample::golden"]);
    }

    /// A `--diff` collect maps only the binaries its selection will reach —
    /// the point of doing this per run rather than per workspace. Phantoms
    /// (selected but no longer listed) contribute no binary.
    #[test]
    fn binaries_for_run_narrows_to_the_diff_selection() {
        let listing = listing(
            &[
                ("crate-a", "deps/crate_a-1"),
                ("crate-b", "deps/crate_b-2"),
                ("crate-c", "deps/crate_c-3"),
            ],
            &[
                ("crate-a", "test_one"),
                ("crate-b", "test_two"),
                ("crate-c", "test_three"),
            ],
        );
        let plan = DiffPlan {
            selected: [
                TestId::new("crate-a", "test_one"),
                // Phantom: in the DB, gone from the listing.
                TestId::new("crate-c", "test_renamed_away"),
            ]
            .into_iter()
            .collect(),
            listed: listing.tests.iter().cloned().collect(),
        };
        let mapped: Vec<&str> = binaries_for_run(&listing, Some(&plan))
            .iter()
            .map(|b| b.binary_id.as_str())
            .collect();
        assert_eq!(mapped, ["crate-a"]);
    }

    #[test]
    fn filter_expr_empty_matches_nothing() {
        assert_eq!(nextest_filter_expr(&[]), "none()");
    }

    #[test]
    fn filter_expr_groups_by_binary() {
        let tests = vec![
            TestId::new("mock-stub::builds", "builds"),
            TestId::new("wt-perf::builds", "builds"),
            TestId::new("worktrunk", "utils::tests::test_x"),
            TestId::new("worktrunk", "utils::tests::test_y"),
        ];
        assert_eq!(
            nextest_filter_expr(&tests),
            "(binary_id(=mock-stub::builds) & (test(=builds))) | \
             (binary_id(=worktrunk) & (test(=utils::tests::test_x) | test(=utils::tests::test_y))) | \
             (binary_id(=wt-perf::builds) & (test(=builds)))",
        );
    }

    #[test]
    fn args_for_listing_drops_run_only_flags() {
        let args: Vec<String> = [
            "--features",
            "shell-integration-tests",
            "--no-fail-fast",
            "--retries",
            "2",
            "--release",
            "--no-tests=warn",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        // Build flags survive; bare `--no-fail-fast`, valued `--retries 2`
        // (with its separate value token), and joined `--no-tests=warn` are
        // dropped because `cargo nextest list` rejects every one of them.
        assert_eq!(
            args_for_listing(&args),
            vec!["--features", "shell-integration-tests", "--release"],
        );
    }

    #[test]
    fn args_for_listing_forwards_positional_and_filterset() {
        let args: Vec<String> = [
            "--features=a,b",
            "-p",
            "mycrate",
            "-r",
            "--max-fail=3",
            "-E",
            "test(slow)",
            "some_test_filter",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        // Build flags, `-E` filtersets, and positional substring filters all
        // pass through — `cargo nextest list` accepts all of them and tags
        // each testcase with `filter-match.status` accordingly. Only the
        // run-only `--max-fail=3` is dropped.
        assert_eq!(
            args_for_listing(&args),
            vec![
                "--features=a,b",
                "-p",
                "mycrate",
                "-r",
                "-E",
                "test(slow)",
                "some_test_filter",
            ],
        );
    }

    #[test]
    fn args_for_listing_drops_short_and_joined_test_threads() {
        // `-j N`, `-j4` (joined), `--jobs N`, and `--test-threads=N` are all
        // the same run-only option.
        let args: Vec<String> = [
            "-j",
            "4",
            "--keep1",
            "-j8",
            "--test-threads=2",
            "--jobs",
            "1",
            "--keep2",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(args_for_listing(&args), vec!["--keep1", "--keep2"],);
    }

    #[test]
    fn args_for_listing_drops_run_only_aliases() {
        // nextest accepts `--nocapture` (alias of `--no-capture`), `--ff`
        // (`--fail-fast`), and `--nff` (`--no-fail-fast`) for libtest muscle
        // memory; `cargo nextest list` rejects each the same as its canonical
        // form, so all three must be dropped.
        let args: Vec<String> = ["--nocapture", "--ff", "--keep", "--nff"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(args_for_listing(&args), vec!["--keep"]);
    }

    #[test]
    fn args_for_listing_drops_rerun() {
        // `-R`/`--rerun <RUN_ID_OR_RECORDING>` is the one run-only *filter*
        // option. `cargo nextest list` rejects it ("unexpected argument
        // '--rerun' found"), so every spelling has to go: separate value,
        // `=`-joined, short separate, short joined.
        for args in [
            vec!["--rerun", "latest", "--keep"],
            vec!["--rerun=latest", "--keep"],
            vec!["-R", "latest", "--keep"],
            vec!["-Rlatest", "--keep"],
        ] {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            assert_eq!(args_for_listing(&args), vec!["--keep"], "for {args:?}");
        }
    }

    #[test]
    fn args_for_listing_drops_partition() {
        // `--partition` is shared with `cargo nextest list`, which is exactly
        // the problem: forwarded, the listing buckets the tests and the run
        // buckets what's left, so `count:`/`slice:` shards together skip
        // affected tests. Both spellings have to go.
        for args in [
            vec!["--partition", "count:1/2", "--keep"],
            vec!["--partition=slice:1/3", "--keep"],
        ] {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            assert_eq!(args_for_listing(&args), vec!["--keep"], "for {args:?}");
        }
    }

    #[test]
    fn args_for_listing_empty() {
        assert!(args_for_listing(&[]).is_empty());
    }

    #[test]
    fn args_without_filtersets_drops_every_filterset_spelling() {
        for args in [
            vec!["--keep", "-E", "test(slow)"],
            vec!["--keep", "-E=test(slow)"],
            vec!["--keep", "-Etest(slow)"],
            vec!["--keep", "--filterset", "test(slow)"],
            vec!["--keep", "--filterset=test(slow)"],
            vec!["--keep", "--filter-expr", "test(slow)"],
            vec!["--keep", "--filter-expr=test(slow)"],
        ] {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            assert_eq!(
                args_without_filtersets(&args),
                vec!["--keep"],
                "for {args:?}"
            );
        }
    }

    #[test]
    fn args_without_filtersets_keeps_build_flags_and_positionals() {
        // Only the caller's filtersets go; build flags stay (the rule listing
        // must build the same test set) and so do positional substring
        // filters, which nextest intersects with the rule's own filterset.
        let args: Vec<String> = [
            "--features=a,b",
            "-p",
            "mycrate",
            "-E",
            "test(slow)",
            "some_test_filter",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            args_without_filtersets(&args),
            vec!["--features=a,b", "-p", "mycrate", "some_test_filter"],
        );
    }

    /// A rule's `-E` must land ahead of the caller's libtest separator.
    ///
    /// `args_for_listing` forwards a post-`--` passthrough verbatim, including
    /// a second `--` and the `--exact`/`--skip` spellings that only work
    /// there. Appending the rule's filterset after that vector put `-E` in
    /// test-binary-argument position, where nextest fails the listing outright
    /// — so `cargo affected run -- -- --skip foo` errored on any project whose
    /// `[*.metadata.affected]` rule matched a changed path.
    #[test]
    fn splice_filter_expr_lands_before_a_libtest_separator() {
        let args: Vec<String> = ["-p", "mycrate", "--", "--skip", "slow"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            splice_filter_expr(&args, Some("test(=a)")),
            vec!["-p", "mycrate", "-E", "test(=a)", "--", "--skip", "slow"],
        );
    }

    #[test]
    fn splice_filter_expr_appends_without_a_separator() {
        let args: Vec<String> = ["-p", "mycrate", "positional"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            splice_filter_expr(&args, Some("test(=a)")),
            vec!["-p", "mycrate", "positional", "-E", "test(=a)"],
        );
    }

    #[test]
    fn splice_filter_expr_passes_through_without_an_expression() {
        let args: Vec<String> = ["-p", "mycrate", "--", "--skip", "slow"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(splice_filter_expr(&args, None), args);
    }

    /// Regression for the Windows command-line overflow: a large affected set
    /// produced an `-E` argument list that blew past Windows' ~32 KB
    /// `CreateProcess` limit (`os error 206`). The selection now travels in a
    /// config file, so the filterset can be arbitrarily large while the
    /// command line stays a fixed `--config-file <path>`.
    #[test]
    fn large_selection_travels_in_config_file_not_argv() {
        let names: Vec<String> = (0..3000)
            .map(|i| format!("really_long_test_name_for_overflow_check_{i}"))
            .collect();
        let tests: Vec<TestId> = names.iter().map(|n| TestId::new("worktrunk", n)).collect();
        let expr = nextest_filter_expr(&tests);
        // The filterset itself dwarfs Windows' 32 KB command-line limit...
        assert!(
            expr.len() > 32 * 1024,
            "expected a large filterset, got {} bytes",
            expr.len()
        );
        // ...but it reaches nextest through a config file. The only thing
        // that lands on the command line is `--config-file <path>`, whose
        // length is bounded by the path, not the test count.
        let dir = tempfile::tempdir().unwrap();
        let config = write_nextest_config(dir.path(), &expr).unwrap();
        assert!(config.starts_with(dir.path()));
        let written = std::fs::read_to_string(&config).unwrap();
        for n in &names {
            assert!(written.contains(&format!("test(={n})")), "missing {n}");
        }
    }

    /// `write_nextest_config` touches only `default-filter`; every other
    /// setting in the project's own `.config/nextest.toml` is carried through
    /// so its profiles, setup-scripts and timeouts still apply. The fixture
    /// mirrors the shape of a real consumer's config — top-level
    /// `experimental`, setup scripts, and an array-of-tables script binding —
    /// since `--config-file` replacing the repo config slot would otherwise
    /// silently drop all of it.
    #[test]
    fn write_nextest_config_preserves_project_settings() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("nextest.toml"),
            "experimental = [\"setup-scripts\"]\n\
             \n\
             [profile.default]\n\
             slow-timeout = \"60s\"\n\
             \n\
             [profile.ci]\n\
             retries = 2\n\
             \n\
             [scripts.setup.build-bins]\n\
             command = [\"bash\", \"-c\", \"true\"]\n\
             \n\
             [[profile.default.scripts]]\n\
             filter = \"binary(integration)\"\n\
             setup = \"build-bins\"\n",
        )
        .unwrap();
        let config = write_nextest_config(dir.path(), "binary_id(=x) & test(=y)").unwrap();
        let doc: toml_edit::DocumentMut =
            std::fs::read_to_string(&config).unwrap().parse().unwrap();
        // Our selection landed under [profile.default].
        assert_eq!(
            doc["profile"]["default"]["default-filter"]
                .as_str()
                .unwrap(),
            "binary_id(=x) & test(=y)",
        );
        // The project's own settings survived untouched.
        assert_eq!(doc["experimental"].as_array().unwrap().len(), 1);
        assert_eq!(
            doc["profile"]["default"]["slow-timeout"].as_str().unwrap(),
            "60s",
        );
        assert_eq!(doc["profile"]["ci"]["retries"].as_integer().unwrap(), 2);
        assert!(doc["scripts"]["setup"]["build-bins"]["command"].is_array());
        assert_eq!(
            doc["profile"]["default"]["scripts"]
                .as_array_of_tables()
                .unwrap()
                .len(),
            1,
        );
    }

    /// A project that already sets `default-filter` keeps it: the selection
    /// is intersected with it, matching the old inline-`-E` behavior (`-E`
    /// was intersected with the default filter).
    #[test]
    fn write_nextest_config_intersects_existing_default_filter() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("nextest.toml"),
            "[profile.default]\ndefault-filter = \"not test(slow)\"\n",
        )
        .unwrap();
        let config = write_nextest_config(dir.path(), "test(=y)").unwrap();
        let doc: toml_edit::DocumentMut =
            std::fs::read_to_string(&config).unwrap().parse().unwrap();
        assert_eq!(
            doc["profile"]["default"]["default-filter"]
                .as_str()
                .unwrap(),
            "(test(=y)) & (not test(slow))",
        );
    }

    /// A custom profile that sets its own `default-filter` replaces the
    /// default profile's, so `run -- --profile ci` would drop the selection and
    /// run every test the `ci` filter admits. Each such profile carries the
    /// intersection too; one without its own inherits it from `default`.
    #[test]
    fn write_nextest_config_intersects_every_profile_default_filter() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("nextest.toml"),
            "[profile.ci]\n\
             default-filter = \"not test(flaky)\"\n\
             \n\
             [profile.quick]\n\
             retries = 0\n",
        )
        .unwrap();
        let config = write_nextest_config(dir.path(), "test(=y)").unwrap();
        let doc: toml_edit::DocumentMut =
            std::fs::read_to_string(&config).unwrap().parse().unwrap();
        assert_eq!(
            doc["profile"]["default"]["default-filter"]
                .as_str()
                .unwrap(),
            "test(=y)",
        );
        assert_eq!(
            doc["profile"]["ci"]["default-filter"].as_str().unwrap(),
            "(test(=y)) & (not test(flaky))",
        );
        // Inherits from `default`, so it needs no filter of its own.
        assert!(doc["profile"]["quick"].get("default-filter").is_none());
    }

    /// With no project config, a fresh one is generated carrying just the
    /// selection. The filename carries the process id so concurrent
    /// invocations write to distinct files.
    #[test]
    fn write_nextest_config_without_project_config() {
        let dir = tempfile::tempdir().unwrap();
        let config = write_nextest_config(dir.path(), "test(=solo)").unwrap();
        assert!(config
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .contains(&std::process::id().to_string()));
        let doc: toml_edit::DocumentMut =
            std::fs::read_to_string(&config).unwrap().parse().unwrap();
        assert_eq!(
            doc["profile"]["default"]["default-filter"]
                .as_str()
                .unwrap(),
            "test(=solo)",
        );
    }

    #[test]
    fn runner_config_uses_toml_array_form() {
        let path = PathBuf::from("/usr/local/bin/cargo-affected");
        assert_eq!(
            format_runner_config("aarch64-apple-darwin", &path),
            r#"target.aarch64-apple-darwin.runner=["/usr/local/bin/cargo-affected", "runner-shim"]"#,
        );
    }

    /// Spaces in the binary path are why we use the array form — cargo's
    /// `CARGO_TARGET_<TRIPLE>_RUNNER` env var only whitespace-splits, so a
    /// path containing a space would be mis-tokenised.
    #[test]
    fn runner_config_preserves_spaces_in_path() {
        let path = PathBuf::from("/Users/Joe Smith/.cargo/bin/cargo-affected");
        assert_eq!(
            format_runner_config("aarch64-apple-darwin", &path),
            r#"target.aarch64-apple-darwin.runner=["/Users/Joe Smith/.cargo/bin/cargo-affected", "runner-shim"]"#,
        );
    }

    /// Windows paths bring backslashes and (in pathological cases)
    /// double-quotes; both need TOML basic-string escaping inside the array.
    #[test]
    fn runner_config_escapes_backslashes_and_quotes() {
        let path = PathBuf::from(r#"C:\Users\Joe "Q" Smith\cargo-affected.exe"#);
        assert_eq!(
            format_runner_config("x86_64-pc-windows-msvc", &path),
            r#"target.x86_64-pc-windows-msvc.runner=["C:\\Users\\Joe \"Q\" Smith\\cargo-affected.exe", "runner-shim"]"#,
        );
    }

    #[test]
    fn nextest_version_compares_dotted_numbers() {
        assert!(nextest_version_at_least("0.9.116", "0.9.116"));
        assert!(nextest_version_at_least("0.9.132", "0.9.116"));
        assert!(nextest_version_at_least("0.10.0", "0.9.116"));
        assert!(nextest_version_at_least("1.0.0", "0.9.116"));
        assert!(!nextest_version_at_least("0.9.115", "0.9.116"));
        assert!(!nextest_version_at_least("0.9.99", "0.9.116"));
        assert!(!nextest_version_at_least("0.8.999", "0.9.116"));
        // Pre-release / build metadata after `-`/`+` is ignored.
        assert!(nextest_version_at_least("0.9.132-dev", "0.9.116"));
        assert!(nextest_version_at_least("0.9.116+sha.abc", "0.9.116"));
        // Unparsable: conservative — treat as too old.
        assert!(!nextest_version_at_least("garbage", "0.9.116"));
        assert!(!nextest_version_at_least("", "0.9.116"));
    }

    /// A torn/garbage result file is skipped, not fatal: one bad file must not
    /// discard the coverage of every other test in the run. `.tmp` siblings
    /// (an interrupted atomic write) are ignored entirely.
    #[test]
    fn read_results_skips_unreadable_files() {
        let tmp = tempfile::tempdir().unwrap();
        let results = tmp.path();
        let dir = results.join("crate-a");
        std::fs::create_dir_all(&dir).unwrap();

        let good = TestResult {
            binary_id: "crate-a".into(),
            test_name: "t_ok".into(),
            outcome: TestOutcome::Skipped { reason: "x".into() },
        };
        std::fs::write(dir.join("t_ok.json"), serde_json::to_vec(&good).unwrap()).unwrap();
        std::fs::write(dir.join("t_torn.json"), b"{ not valid json").unwrap();
        std::fs::write(dir.join("t_partial.json.tmp"), b"{").unwrap();

        let got = read_results(results).unwrap();
        assert_eq!(got.len(), 1, "only the parseable result survives");
        assert_eq!(got[0].test_name, "t_ok");
    }

    /// `clean` removes every leftover staging dir but leaves everything else
    /// under target/affected/ (the DB, the build dir) alone.
    #[test]
    fn clean_staging_dirs_removes_only_staging() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let affected = root.join("target").join("affected");
        std::fs::create_dir_all(affected.join("profraw-123")).unwrap();
        std::fs::create_dir_all(affected.join("results-456")).unwrap();
        std::fs::create_dir_all(affected.join("function-maps-789")).unwrap();
        std::fs::create_dir_all(affected.join("build")).unwrap();
        std::fs::write(affected.join("coverage.db"), b"db").unwrap();

        let removed = clean_staging_dirs(root).unwrap();
        assert_eq!(removed, 3);
        assert!(!affected.join("profraw-123").exists());
        assert!(!affected.join("results-456").exists());
        assert!(!affected.join("function-maps-789").exists());
        assert!(affected.join("build").exists(), "build dir preserved");
        assert!(affected.join("coverage.db").exists(), "DB preserved");
    }

    /// The shim is registered under the triple cargo builds for, not the
    /// host's: with `build.target` naming another target, a host-only runner
    /// entry never fires and collect stores no coverage.
    #[test]
    fn runner_is_registered_for_the_configured_build_target() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".cargo")).unwrap();
        std::fs::write(
            tmp.path().join(".cargo/config.toml"),
            "[build]\ntarget = \"aarch64-unknown-linux-gnu\"\n",
        )
        .unwrap();
        let build = resolve_user_build(tmp.path(), &[]).unwrap();
        assert_eq!(build.triples, ["aarch64-unknown-linux-gnu"]);

        let cli = ["--target".to_string(), "aarch64-apple-darwin".to_string()];
        let build = resolve_user_build(tmp.path(), &cli).unwrap();
        let path = PathBuf::from("/bin/cargo-affected");
        assert_eq!(
            runner_config_args(&build.triples, &path),
            [
                "--config",
                r#"target.aarch64-apple-darwin.runner=["/bin/cargo-affected", "runner-shim"]"#,
            ],
        );
    }

    /// Both include forms cargo accepts — strings and `{ path, optional }`
    /// tables — yield their paths; a config without `include` yields none.
    #[test]
    fn config_includes_reads_strings_and_tables() {
        let doc: toml_edit::DocumentMut =
            r#"include = ["a.toml", { path = "b.toml", optional = true }]"#
                .parse()
                .unwrap();
        assert_eq!(config_includes(&doc), ["a.toml", "b.toml"]);
        let doc: toml_edit::DocumentMut = "[alias]\nx = \"test\"\n".parse().unwrap();
        assert!(config_includes(&doc).is_empty());
    }

    /// Only settings that feed rustflags resolution are flagged, so an
    /// included file of aliases or `[env]` doesn't block collect.
    #[test]
    fn build_setting_key_flags_only_rustflags_inputs() {
        let host = ["x86_64-unknown-linux-gnu".to_string()];
        let guard = |target_fixed, build_tier_used| IncludeGuard {
            target_fixed,
            triples: &host,
            build_tier_used,
        };
        let key = |src: &str| build_setting_key(&src.parse().unwrap(), &guard(false, true));
        assert_eq!(key("[build]\nrustflags = []\n"), Some("build.rustflags"));
        assert_eq!(key("[build]\ntarget = \"x\"\n"), Some("build.target"));
        // Once `--target` or `CARGO_BUILD_TARGET` fixes the target, an included
        // `build.target` can't change it; included rustflags still matter.
        let fixed = |src: &str| build_setting_key(&src.parse().unwrap(), &guard(true, true));
        assert_eq!(fixed("[build]\ntarget = \"x\"\n"), None);
        assert_eq!(
            fixed("[build]\ntarget = \"x\"\nrustflags = []\n"),
            Some("build.rustflags")
        );
        assert_eq!(
            key("[target.'cfg(all())']\nrustflags = []\n"),
            Some("target.<triple>.rustflags")
        );
        assert_eq!(
            key("[target.x86_64-unknown-linux-gnu]\nrustflags = []\n"),
            Some("target.<triple>.rustflags")
        );
        // Cargo never reads rustflags for a triple the build doesn't target.
        assert_eq!(
            key("[target.wasm32-unknown-unknown]\nrustflags = []\n"),
            None
        );
        // A linker or runner doesn't feed rustflags, so it's no reason to stop.
        assert_eq!(
            key("[target.x86_64-unknown-linux-gnu]\nlinker = \"clang\"\n"),
            None
        );
        assert_eq!(key("[build]\njobs = 2\n[env]\nA = \"b\"\n"), None);
        // When a `target.*` tier wins for every build target, cargo never
        // reads `build.rustflags`; an included target tier still matters.
        let target_tier =
            |src: &str| build_setting_key(&src.parse().unwrap(), &guard(false, false));
        assert_eq!(target_tier("[build]\nrustflags = []\n"), None);
        assert_eq!(
            target_tier("[build]\nrustflags = []\n[target.'cfg(all())']\nrustflags = []\n"),
            Some("target.<triple>.rustflags")
        );
    }

    /// End to end over a real config walk: the included flags file is
    /// rejected, an included alias file isn't.
    #[test]
    fn reject_included_build_settings_names_the_file() {
        let guard = IncludeGuard {
            target_fixed: false,
            triples: &[],
            build_tier_used: true,
        };
        let tmp = tempfile::tempdir().unwrap();
        let cargo_dir = tmp.path().join(".cargo");
        std::fs::create_dir_all(&cargo_dir).unwrap();
        std::fs::write(
            cargo_dir.join("config.toml"),
            "include = [\"aliases.toml\", { path = \"missing.toml\", optional = true }]\n",
        )
        .unwrap();
        std::fs::write(cargo_dir.join("aliases.toml"), "[alias]\nx = \"test\"\n").unwrap();
        reject_included_build_settings(tmp.path(), &guard).unwrap();

        std::fs::write(
            cargo_dir.join("aliases.toml"),
            "include = [\"flags.toml\"]\n",
        )
        .unwrap();
        std::fs::write(cargo_dir.join("flags.toml"), "[build]\nrustflags = []\n").unwrap();
        let err = reject_included_build_settings(tmp.path(), &guard)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("flags.toml") && err.contains("build.rustflags"),
            "{err}"
        );
    }

    /// Cargo appends `CARGO_BUILD_RUSTFLAGS` to the files' `build.rustflags`
    /// when the build tier is used, and ignores both when a target tier wins.
    #[test]
    fn merge_build_tier_only_merges_when_the_build_tier_is_used() {
        let v = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let file = v(&["--remap-path-prefix=/old path=/src"]);
        let env = v(&["--cfg", "env_probe"]);
        assert_eq!(
            merge_build_tier(v(&[BUILD_TIER_PROBE]), &file, &env),
            v(&["--remap-path-prefix=/old path=/src", "--cfg", "env_probe"])
        );
        assert_eq!(
            merge_build_tier(v(&["--cfg", "target_probe"]), &file, &env),
            v(&["--cfg", "target_probe"])
        );
    }
}
