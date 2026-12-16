//! Functional tests for cargo-affected.
//!
//! Each scenario file sets up a temp project, runs cargo-affected, and asserts
//! on outputs. The full suite runs in ~10s on a cold build and ~5s warm, so
//! it runs as part of the default `cargo test` lane. Scenarios require
//! `llvm-tools` and `cargo-nextest`; see the note above `cargo_affected` in
//! this file for the failure mode when those are missing.
//!
//! ## Layout
//!
//! Modeled on cargo-insta's `tests/functional/`. Cargo auto-discovers
//! `tests/functional/main.rs` as a single integration-test binary; the scenario
//! files are picked up via `mod` declarations below. Shared helpers live here.
//!
//! ## Package names
//!
//! Each scenario uses a *distinct* package name in its sample crate. cargo's
//! incremental cache is keyed on `(workspace_root, package_name)` and gets
//! confused when same-named packages live in different temporary roots —
//! cargo-insta's `functional/main.rs` calls out the same trap. Even though
//! we're not yet sharing a `target/` across scenarios, keeping names unique
//! avoids the foot-gun preemptively.

mod cache_miss;
mod clean;
mod config_rule;
mod config_rustflags;
mod db_has_function_ranges;
mod diff_collect;
mod dirty;
mod drift;
mod duplicate_target_names;
mod encoded_rustflags;
mod fingerprint;
mod lib_bin_collision;
mod narrowing;
mod nested_git_root;
mod new_test;
mod no_profraw_leak;
mod partition;
mod remapped_paths;
mod report_json;
mod run;
mod spawned_executable;
mod structural;
mod workspace;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

// llvm-tools is a hard requirement — every scenario invokes `cargo affected
// collect`, which calls `llvm-profdata` and `llvm-cov` directly. We let the
// binary's own missing-tool error path surface: `collect` bails with
// `Install \`llvm-tools\` via \`rustup component add llvm-tools\``, which
// propagates as a failed scenario assertion. Running `cargo test` on a host
// without the component fails loudly with that exact message.

/// Run the cargo-affected binary built by this crate, with `args` in `dir`.
///
/// `args` should start with `"affected"` because the binary's clap setup
/// expects the redundant `affected` subcommand even when invoked directly
/// (it's normally invoked as `cargo affected …`, where cargo passes the verb
/// as argv[1]).
pub(crate) fn cargo_affected(dir: &Path, args: &[&str]) -> Output {
    cargo_affected_with_env(dir, args, &[])
}

/// [`cargo_affected`] with extra environment variables — for scenarios that
/// need to influence the build cargo-affected runs, e.g. via `RUSTFLAGS`.
///
/// The variables that pick the build's rustflags or target are cleared from
/// the inherited environment first (see [`is_build_flag_var`]), so a scenario
/// gets exactly the flags it sets. Cargo reads only the first rustflags source
/// present, so an exported `RUSTFLAGS=-Dwarnings` would otherwise hide every
/// scenario's `.cargo/config.toml` rustflags, and an exported
/// `CARGO_ENCODED_RUSTFLAGS` would hide the `RUSTFLAGS` a scenario passes here.
pub(crate) fn cargo_affected_with_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let bin = env!("CARGO_BIN_EXE_cargo-affected");
    let mut cmd = Command::new(bin);
    cmd.args(args).current_dir(dir);
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(is_build_flag_var) {
            cmd.env_remove(&key);
        }
    }
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.output()
        .unwrap_or_else(|e| panic!("failed to run cargo-affected: {e}"))
}

/// Whether `name` is an environment variable cargo reads to choose a build's
/// rustflags or target: `CARGO_ENCODED_RUSTFLAGS`, `RUSTFLAGS`,
/// `CARGO_BUILD_RUSTFLAGS`, `CARGO_BUILD_TARGET`, or a
/// `CARGO_TARGET_<triple>_RUSTFLAGS` (the env form of `target.<triple>.rustflags`).
fn is_build_flag_var(name: &str) -> bool {
    matches!(
        name,
        "CARGO_ENCODED_RUSTFLAGS" | "RUSTFLAGS" | "CARGO_BUILD_RUSTFLAGS" | "CARGO_BUILD_TARGET"
    ) || (name.starts_with("CARGO_TARGET_") && name.ends_with("_RUSTFLAGS"))
}

/// Run a git command in `dir`, panicking on failure.
pub(crate) fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("failed to run git {}: {e}", args.join(" ")));
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Concatenate a process output's stderr and stdout (in that order) into a
/// single `String` for substring assertions. Stderr first matches every
/// existing call site — selection summaries and notices land there (`run`'s
/// and `collect`'s), and so do nextest's own PASS/FAIL lines, because nextest
/// writes its whole human-readable run to stderr. `status` splits the other
/// way: only its `cargo-affected: cache=…` summary, `checking for new
/// tests...` and the `warning:` lines go to stderr; everything else it prints
/// goes to stdout. Tests grep both.
pub(crate) fn combined_output(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    )
}

/// Read and parse the `--report-json` artifact a run just wrote, panicking
/// with the path if it is missing or not valid JSON.
pub(crate) fn read_report(path: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("expected a report at {}: {e}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("report at {} is not valid JSON: {e}", path.display()))
}

/// Assert that a `cargo affected` invocation exited 0, panicking with its exit
/// status and its whole `combined_output` otherwise. `context` names the step,
/// e.g. `"collect failed"`. Stderr alone hides most of what diagnoses a
/// failure — `status` prints its inventory and plan to stdout — so every
/// success check goes through here rather than formatting a stream itself.
#[track_caller]
pub(crate) fn assert_success(out: &Output, context: &str) {
    assert!(
        out.status.success(),
        "{context} ({}):\n{}",
        out.status,
        combined_output(out)
    );
}

/// Assert no per-PID staging dir — `profraw-*/`, `results-*/`,
/// `function-maps-*/` — survives under `<root>/target/affected/`. Every
/// success path of `collect` owes this sweep, and the dirs are PID-suffixed,
/// so a missed one strands a fresh set on every invocation rather than
/// overwriting the last. `what` names the command that was supposed to sweep.
///
/// An unreadable `target/affected/` panics rather than reading as an empty
/// directory: every `collect` creates it and nothing removes it (`clean` takes
/// the staging dirs and clears the DB via SQL, never the parent), so the only
/// way to arrive here with it missing is a caller passing something other than
/// the scratch-repo root — which would otherwise make this assertion pass
/// vacuously.
pub(crate) fn assert_no_staging_dirs(root: &Path, what: &str) {
    let affected = root.join("target").join("affected");
    let leftovers: Vec<PathBuf> = std::fs::read_dir(&affected)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                        n.starts_with("profraw-")
                            || n.starts_with("results-")
                            || n.starts_with("function-maps-")
                    })
                })
                .collect()
        })
        .unwrap_or_else(|e| panic!("{} unreadable after {what}: {e}", affected.display()));
    assert!(
        leftovers.is_empty(),
        "expected no staging dirs under target/affected after {what}, found:\n  {}",
        leftovers
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("\n  "),
    );
}

/// Capture `git rev-parse HEAD` in `dir` as a 40-char sha.
pub(crate) fn git_head(dir: &Path) -> String {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .expect("failed to run git rev-parse");
    assert!(output.status.success(), "git rev-parse HEAD failed");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Commit a new `src/extra.rs` module on top of HEAD and return the new sha.
///
/// The scenarios that need a collect_sha off HEAD's lineage collect at this
/// commit, then reset back to its parent: the reset leaves it a sibling, and
/// [`reset_and_prune`] makes it missing.
pub(crate) fn commit_extra_module(dir: &Path) -> String {
    std::fs::write(dir.join("src/extra.rs"), "pub fn extra() -> i32 { 1 }\n").unwrap();
    let lib_path = dir.join("src/lib.rs");
    let lib = std::fs::read_to_string(&lib_path).unwrap();
    std::fs::write(&lib_path, format!("{lib}pub mod extra;\n")).unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "add extra module"]);
    git_head(dir)
}

/// Reset HEAD to `to`, then delete `pruned`'s commit object from the repo.
///
/// The reset alone only orphans `pruned`: the reflog still holds it, so it
/// stays reachable (the sibling case). Expiring the reflog and pruning is what
/// deletes it — the "rebased and garbage-collected" shape of a missing
/// collect_sha. Panics if the commit survives, since the scenario would then
/// exercise the sibling path instead of the missing one.
pub(crate) fn reset_and_prune(dir: &Path, to: &str, pruned: &str) {
    git(dir, &["reset", "--hard", "-q", to]);
    git(dir, &["reflog", "expire", "--expire=now", "--all"]);
    git(dir, &["gc", "--prune=now", "--quiet"]);
    // `.output()` rather than `.status()`: the probe is expected to fail, and
    // this keeps git's "Not a valid object name" off the test log.
    let probe = Command::new("git")
        .args(["cat-file", "-e", &format!("{pruned}^{{commit}}")])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        !probe.status.success(),
        "{pruned} survived the prune, so this scenario would exercise the \
         sibling path instead of the missing one"
    );
}

/// `line_end` of a crate-root sentinel row: `CRATE_ROOT_SENTINEL_END` in
/// `src/coverage.rs`, hard-coded because that constant is `pub(crate)` in a
/// bin-only crate.
pub(crate) const CRATE_ROOT_SENTINEL_END: i64 = i64::MAX;

/// Count the `test_regions` rows that are real function ranges rather than
/// crate-root sentinels, for tests whose name contains `test` (`""` counts
/// every test).
///
/// A sentinel covers a crate root whether or not the test executed anything,
/// so only a non-sentinel row shows that instrumented code actually ran.
pub(crate) fn function_range_rows(dir: &Path, test: &str) -> i64 {
    let conn = rusqlite::Connection::open(dir.join("target/affected/coverage.db")).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM test_regions \
         WHERE test_name LIKE ?1 AND line_end != ?2",
        rusqlite::params![format!("%{test}%"), CRATE_ROOT_SENTINEL_END],
        |r| r.get(0),
    )
    .unwrap()
}

/// Distinct values of `column` across the stored `test_regions` rows, sorted —
/// restricted to the rows of the test named exactly `test`, if given. Answers
/// "which tests / collect_shas / binary_ids does the database hold?".
pub(crate) fn distinct_stored(dir: &Path, column: &str, test: Option<&str>) -> Vec<String> {
    let conn = rusqlite::Connection::open(dir.join("target/affected/coverage.db")).unwrap();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT DISTINCT {column} FROM test_regions \
             WHERE ?1 IS NULL OR test_name = ?1 ORDER BY {column}"
        ))
        .unwrap();
    stmt.query_map([test], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Replace exactly `from` with `to` in a file. Panics if `from` is absent so
/// a sample-project rename can't silently no-op.
pub(crate) fn replace_in_file(path: &Path, from: &str, to: &str) {
    let content = std::fs::read_to_string(path).unwrap();
    assert!(
        content.contains(from),
        "expected to find {from:?} in {} so the edit lands on the right line",
        path.display()
    );
    std::fs::write(path, content.replace(from, to)).unwrap();
}

/// Initialize a fresh git repo in `dir`, set local user identity (so commits
/// don't depend on the host's global config), stage everything, and commit.
///
/// Disables `core.autocrlf` so line endings round-trip verbatim — Windows git
/// defaults to `true`, which would silently rewrite `\n` to `\r\n` on
/// checkout and quietly mismatch the byte-exact content tests then patch in
/// via `replace_in_file`. Disables `commit.gpgsign` for the same reason: a
/// host that signs by default fails every commit here, because the signing key
/// belongs to the developer, not to the `test@example.com` identity we just
/// set.
pub(crate) fn init_git_with_initial_commit(dir: &Path) {
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test"]);
    git(dir, &["config", "core.autocrlf", "false"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "initial"]);
}

/// Write a single-crate sample project with two independently-tested modules.
///
/// `math.rs` has two functions (`add`, `multiply`) tested separately so
/// scenarios can verify function-level narrowing — editing `add`'s body must
/// not select `test_multiply`. `strings.rs` is the third-party check: tests in
/// it should never be selected by `math.rs` edits.
///
/// `crate_name` should be unique per scenario (see header note on package
/// names).
pub(crate) fn write_two_module_project(dir: &Path, crate_name: &str) {
    std::fs::write(
        dir.join("Cargo.toml"),
        format!(
            r#"[package]
name = "{crate_name}"
version = "0.1.0"
edition = "2021"
"#
        ),
    )
    .unwrap();

    // /target — cargo-affected writes profraw dirs under target/; without it
    // those dirs leak into `git status` as "changed files".
    // /Cargo.lock — `cargo nextest list` (run by collect) generates Cargo.lock,
    // which would otherwise appear as a brand-new file in every post-collect
    // diff and produce a phantom "1 changed files" report. Ignoring it matches
    // the typical lib-crate convention; fingerprint::compute still hashes the
    // file's contents.
    std::fs::write(dir.join(".gitignore"), "/target\n/Cargo.lock\n").unwrap();

    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();

    std::fs::write(src.join("lib.rs"), "pub mod math;\npub mod strings;\n").unwrap();

    // Lines kept stable (no top comment) so range assertions can reason about
    // line numbers if needed. The struct between `add` and `multiply` is the
    // structural-edit zone exercised by the structural scenario.
    std::fs::write(
        src.join("math.rs"),
        r#"pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

pub struct Counter {
    pub n: i32,
}

pub fn multiply(a: i32, b: i32) -> i32 {
    a * b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_add() {
        assert_eq!(add(2, 3), 5);
    }

    #[test]
    fn test_multiply() {
        assert_eq!(multiply(3, 4), 12);
    }
}
"#,
    )
    .unwrap();

    std::fs::write(
        src.join("strings.rs"),
        r#"pub fn greet(name: &str) -> String {
    format!("hello, {name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_greet() {
        assert_eq!(greet("world"), "hello, world");
    }
}
"#,
    )
    .unwrap();
}
