//! Rustflags from `.cargo/config.toml` (#184).
//!
//! Cargo's rustflags sources are mutually exclusive: `CARGO_ENCODED_RUSTFLAGS`,
//! then `RUSTFLAGS`, then `target.<triple>`/`target.<cfg>.rustflags`, then
//! `build.rustflags` — only the first one present is used. `collect` passes
//! `-C instrument-coverage` through an environment variable, so it has to
//! carry the config-file flags along with it; otherwise setting the variable
//! silently drops them and the instrumented build compiles different code
//! than `run` and `status` see.
//!
//! The sample's only test is gated on a cfg the config file sets. It exists in
//! the instrumented build only if collect kept the config flags, and it has
//! coverage rows only if instrumentation reached the same build. The two
//! scenarios cover both config tables cargo reads rustflags from.
//!
//! Cargo also merges files named by a config `include`, which the resolver
//! doesn't follow. Flags that arrive that way make collect fail before it
//! builds anything, since instrumenting without them would recreate the bug —
//! unless `RUSTFLAGS` is set, which overrides every config-file source, so
//! the include is irrelevant and collect proceeds with the environment flags.
//! An included `build.target` is likewise harmless once `CARGO_BUILD_TARGET`
//! picks the target, and an included `build.rustflags` once a `target.*` tier
//! in the conventional files wins, since cargo then never reads the build tier.
//!
//! `CARGO_BUILD_RUSTFLAGS` is the one environment source cargo merges with
//! the config file instead of replacing it, so collect must keep both sets.

use crate::{
    cargo_affected, cargo_affected_with_env, combined_output, init_git_with_initial_commit,
};

const SENTINEL_END: i64 = i64::MAX;

fn write_project(dir: &std::path::Path, package: &str, cargo_config: &str) {
    std::fs::write(
        dir.join("Cargo.toml"),
        format!(
            r#"[package]
name = "{package}"
version = "0.1.0"
edition = "2021"

[lints.rust]
unexpected_cfgs = {{ level = "allow" }}
"#
        ),
    )
    .unwrap();
    std::fs::write(dir.join(".gitignore"), "/target\n/Cargo.lock\n").unwrap();
    std::fs::create_dir_all(dir.join(".cargo")).unwrap();
    std::fs::write(dir.join(".cargo/config.toml"), cargo_config).unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("src/lib.rs"),
        r#"pub fn answer() -> u32 {
    42
}

#[cfg(affected_included)]
compile_error!("rustflags from an included config file reached the build");

#[cfg(all(test, affected_probe))]
mod tests {
    #[test]
    fn answer_is_42() {
        assert_eq!(super::answer(), 42);
    }
}

#[cfg(all(test, affected_env))]
mod env_tests {
    #[test]
    fn answer_from_env_cfg() {
        assert_eq!(super::answer(), 42);
    }
}
"#,
    )
    .unwrap();
}

fn assert_config_flags_reach_collect(package: &str, cargo_config: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_project(dir, package, cargo_config);
    init_git_with_initial_commit(dir);

    let collect = cargo_affected(dir, &["affected", "collect"]);
    assert!(
        collect.status.success(),
        "collect failed:\n{}",
        combined_output(&collect)
    );

    let conn = rusqlite::Connection::open(dir.join("target/affected/coverage.db")).unwrap();
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM test_regions \
             WHERE test_name LIKE '%answer_is_42%' AND line_end != ?1",
            [SENTINEL_END],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        rows > 0,
        "expected per-test coverage rows for answer_is_42; collect output:\n{}",
        combined_output(&collect)
    );

    // `status` builds with the config flags too, so the collected test is
    // known rather than "new" on an unchanged tree.
    let status = cargo_affected(dir, &["affected", "status"]);
    let out = combined_output(&status);
    assert!(status.status.success(), "status failed:\n{out}");
    assert!(out.contains("cache=hit"), "expected a cache hit:\n{out}");
    assert!(
        !out.contains("(new)"),
        "answer_is_42 should not be reported as new after collect:\n{out}"
    );
}

#[test]
fn build_rustflags_from_config_reach_collect() {
    assert_config_flags_reach_collect(
        "sample_config_build_rustflags",
        "[build]\nrustflags = [\"--cfg\", \"affected_probe\"]\n",
    );
}

#[test]
fn target_cfg_rustflags_from_config_reach_collect() {
    assert_config_flags_reach_collect(
        "sample_config_target_rustflags",
        "[target.'cfg(all())']\nrustflags = [\"--cfg\", \"affected_probe\"]\n",
    );
}

#[test]
fn included_rustflags_fail_collect_before_instrumenting() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_project(
        dir,
        "sample_config_included_rustflags",
        "include = [\"flags.toml\"]\n",
    );
    std::fs::write(
        dir.join(".cargo/flags.toml"),
        "[build]\nrustflags = [\"--cfg\", \"affected_probe\"]\n",
    )
    .unwrap();
    init_git_with_initial_commit(dir);

    let collect = cargo_affected(dir, &["affected", "collect"]);
    let out = combined_output(&collect);
    assert!(!collect.status.success(), "collect should fail:\n{out}");
    assert!(
        out.contains("flags.toml") && out.contains("build.rustflags") && out.contains("include"),
        "expected an error naming the included file and setting:\n{out}"
    );
    assert!(
        !dir.join("target/affected/coverage.db").exists(),
        "collect must stop before writing coverage"
    );
}

#[test]
fn env_rustflags_override_included_config_rustflags() {
    // Cargo reads `RUSTFLAGS` ahead of every config-file source, so the
    // included `affected_included` cfg never reaches the build (it would trip
    // the sample's `compile_error!`) and `affected_probe` comes from the
    // environment. Collect must build with those flags rather than reject the
    // include it would never have needed to resolve.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_project(
        dir,
        "sample_config_env_over_include",
        "include = [\"flags.toml\"]\n",
    );
    std::fs::write(
        dir.join(".cargo/flags.toml"),
        "[build]\nrustflags = [\"--cfg\", \"affected_included\"]\n",
    )
    .unwrap();
    init_git_with_initial_commit(dir);
    let env = [("RUSTFLAGS", "--cfg affected_probe")];

    let collect = cargo_affected_with_env(dir, &["affected", "collect"], &env);
    let out = combined_output(&collect);
    assert!(collect.status.success(), "collect failed:\n{out}");

    let conn = rusqlite::Connection::open(dir.join("target/affected/coverage.db")).unwrap();
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM test_regions \
             WHERE test_name LIKE '%answer_is_42%' AND line_end != ?1",
            [SENTINEL_END],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        rows > 0,
        "expected per-test coverage rows for answer_is_42:\n{out}"
    );

    let status = cargo_affected_with_env(dir, &["affected", "status"], &env);
    let out = combined_output(&status);
    assert!(status.status.success(), "status failed:\n{out}");
    assert!(out.contains("cache=hit"), "expected a cache hit:\n{out}");
    assert!(
        !out.contains("(new)"),
        "answer_is_42 should not be reported as new after collect:\n{out}"
    );
}

fn coverage_rows(dir: &std::path::Path, test: &str) -> i64 {
    let conn = rusqlite::Connection::open(dir.join("target/affected/coverage.db")).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM test_regions \
         WHERE test_name LIKE ?1 AND line_end != ?2",
        rusqlite::params![format!("%{test}%"), SENTINEL_END],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn build_rustflags_env_merges_with_config_rustflags() {
    // Cargo appends `CARGO_BUILD_RUSTFLAGS` to `build.rustflags` from the
    // config file, so both cfg-gated tests exist in a plain cargo build.
    // Collect has to instrument the same merged set, or one of them is never
    // collected and `status` keeps listing it as new.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_project(
        dir,
        "sample_config_build_env_merge",
        "[build]\nrustflags = [\"--cfg\", \"affected_probe\"]\n",
    );
    init_git_with_initial_commit(dir);
    let env = [("CARGO_BUILD_RUSTFLAGS", "--cfg affected_env")];

    let collect = cargo_affected_with_env(dir, &["affected", "collect"], &env);
    let out = combined_output(&collect);
    assert!(collect.status.success(), "collect failed:\n{out}");
    for test in ["answer_is_42", "answer_from_env_cfg"] {
        assert!(
            coverage_rows(dir, test) > 0,
            "expected per-test coverage rows for {test}:\n{out}"
        );
    }

    let status = cargo_affected_with_env(dir, &["affected", "status"], &env);
    let out = combined_output(&status);
    assert!(status.status.success(), "status failed:\n{out}");
    assert!(out.contains("cache=hit"), "expected a cache hit:\n{out}");
    assert!(
        !out.contains("(new)"),
        "no test should be reported as new after collect:\n{out}"
    );
}

#[test]
fn included_build_target_is_fine_when_env_sets_the_target() {
    // `CARGO_BUILD_TARGET` outranks every config file's `build.target`, so an
    // included one can't change which target collect builds for.
    let host = std::process::Command::new("rustc")
        .arg("-vV")
        .output()
        .unwrap();
    let host = String::from_utf8(host.stdout)
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("host: ").map(str::to_string))
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_project(
        dir,
        "sample_config_included_target",
        "include = [\"target.toml\"]\n[build]\nrustflags = [\"--cfg\", \"affected_probe\"]\n",
    );
    std::fs::write(
        dir.join(".cargo/target.toml"),
        format!("[build]\ntarget = \"{host}\"\n"),
    )
    .unwrap();
    init_git_with_initial_commit(dir);
    let env = [("CARGO_BUILD_TARGET", host.as_str())];

    let collect = cargo_affected_with_env(dir, &["affected", "collect"], &env);
    let out = combined_output(&collect);
    assert!(collect.status.success(), "collect failed:\n{out}");
    assert!(
        coverage_rows(dir, "answer_is_42") > 0,
        "expected per-test coverage rows for answer_is_42:\n{out}"
    );
}

#[test]
fn target_tier_rustflags_win_over_merged_build_rustflags() {
    // Any `target.*` rustflags outrank the whole build tier, so cargo passes
    // only `--cfg affected_probe` here: neither the file's `build.rustflags`
    // (whose space couldn't travel through `CARGO_BUILD_RUSTFLAGS`) nor the
    // variable reaches rustc. Collect must pick the tier before merging.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_project(
        dir,
        "sample_config_target_over_build_merge",
        "[target.'cfg(all())']\nrustflags = [\"--cfg\", \"affected_probe\"]\n\
         [build]\nrustflags = [\"--remap-path-prefix=/old path=/src\"]\n",
    );
    init_git_with_initial_commit(dir);
    let env = [("CARGO_BUILD_RUSTFLAGS", "--cfg affected_env")];

    let collect = cargo_affected_with_env(dir, &["affected", "collect"], &env);
    let out = combined_output(&collect);
    assert!(collect.status.success(), "collect failed:\n{out}");
    assert!(
        coverage_rows(dir, "answer_is_42") > 0,
        "expected per-test coverage rows for answer_is_42:\n{out}"
    );
    assert_eq!(
        coverage_rows(dir, "answer_from_env_cfg"),
        0,
        "CARGO_BUILD_RUSTFLAGS must not reach a build the target tier decides:\n{out}"
    );

    let status = cargo_affected_with_env(dir, &["affected", "status"], &env);
    let out = combined_output(&status);
    assert!(status.status.success(), "status failed:\n{out}");
    assert!(out.contains("cache=hit"), "expected a cache hit:\n{out}");
    assert!(
        !out.contains("(new)"),
        "no test should be reported as new after collect:\n{out}"
    );
}

#[test]
fn included_rustflags_for_an_unused_target_dont_block_native_collect() {
    // The included file only configures `wasm32-unknown-unknown`, which this
    // native build never targets, so cargo ignores those flags (they would trip
    // the sample's `compile_error!`) and builds with the file's own
    // `affected_probe`. Collect must not reject an include that can't reach
    // the build.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_project(
        dir,
        "sample_config_included_foreign_target",
        "include = [\"foreign.toml\"]\n[build]\nrustflags = [\"--cfg\", \"affected_probe\"]\n",
    );
    std::fs::write(
        dir.join(".cargo/foreign.toml"),
        "[target.wasm32-unknown-unknown]\nrustflags = [\"--cfg\", \"affected_included\"]\n",
    )
    .unwrap();
    init_git_with_initial_commit(dir);

    let collect = cargo_affected(dir, &["affected", "collect"]);
    let out = combined_output(&collect);
    assert!(collect.status.success(), "collect failed:\n{out}");
    assert!(
        coverage_rows(dir, "answer_is_42") > 0,
        "expected per-test coverage rows for answer_is_42:\n{out}"
    );
}

#[test]
fn included_build_rustflags_dont_block_collect_when_a_target_tier_wins() {
    // The config's own `target.'cfg(all())'` rustflags outrank the whole build
    // tier, so cargo never reads the included `build.rustflags` (they would
    // trip the sample's `compile_error!`) and builds with `affected_probe`
    // alone. Collect must not reject an include cargo doesn't read.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_project(
        dir,
        "sample_config_included_build_under_target",
        "include = [\"flags.toml\"]\n\
         [target.'cfg(all())']\nrustflags = [\"--cfg\", \"affected_probe\"]\n",
    );
    std::fs::write(
        dir.join(".cargo/flags.toml"),
        "[build]\nrustflags = [\"--cfg\", \"affected_included\"]\n",
    )
    .unwrap();
    init_git_with_initial_commit(dir);

    let collect = cargo_affected(dir, &["affected", "collect"]);
    let out = combined_output(&collect);
    assert!(collect.status.success(), "collect failed:\n{out}");
    assert!(
        coverage_rows(dir, "answer_is_42") > 0,
        "expected per-test coverage rows for answer_is_42:\n{out}"
    );

    let status = cargo_affected(dir, &["affected", "status"]);
    let out = combined_output(&status);
    assert!(status.status.success(), "status failed:\n{out}");
    assert!(out.contains("cache=hit"), "expected a cache hit:\n{out}");
    assert!(
        !out.contains("(new)"),
        "answer_is_42 should not be reported as new after collect:\n{out}"
    );
}
