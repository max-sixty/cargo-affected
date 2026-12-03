//! `CARGO_ENCODED_RUSTFLAGS` (#180).
//!
//! Cargo reads `CARGO_ENCODED_RUSTFLAGS` in preference to `RUSTFLAGS`: when
//! the encoded variable is set, `RUSTFLAGS` is ignored entirely. `collect` has
//! to append `-C instrument-coverage` to whichever variable cargo will
//! actually read, or the test build comes out uninstrumented. The encoded form
//! separates arguments with the ASCII unit separator (`\x1f`), so a single
//! argument may contain spaces; the appended flags must extend that list
//! without re-splitting it on whitespace.
//!
//! The probe flag here is `--cfg affected_probe="a b"`: the only test in the
//! sample is gated on that cfg, so it exists only if the user's encoded flags
//! reached rustc intact — whitespace-splitting would hand rustc a malformed
//! `--cfg` — and its coverage rows exist only if instrumentation reached the
//! same build.

use crate::{cargo_affected_with_env, combined_output, init_git_with_initial_commit};

const SENTINEL_END: i64 = i64::MAX;

fn encoded(args: &[&str]) -> String {
    args.join("\x1f")
}

fn write_project(dir: &std::path::Path) {
    std::fs::write(
        dir.join("Cargo.toml"),
        r#"[package]
name = "sample_encoded_rustflags"
version = "0.1.0"
edition = "2021"

[lints.rust]
unexpected_cfgs = { level = "allow" }
"#,
    )
    .unwrap();
    std::fs::write(dir.join(".gitignore"), "/target\n/Cargo.lock\n").unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("src/lib.rs"),
        r#"pub fn answer() -> u32 {
    42
}

#[cfg(all(test, affected_probe = "a b"))]
mod tests {
    #[test]
    fn answer_is_42() {
        assert_eq!(super::answer(), 42);
    }
}
"#,
    )
    .unwrap();
}

#[test]
fn encoded_rustflags_are_honored_and_fingerprinted() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_project(dir);
    init_git_with_initial_commit(dir);

    let first = encoded(&["--cfg", "affected_probe=\"a b\"", "-C", "debuginfo=1"]);
    let env = [("CARGO_ENCODED_RUSTFLAGS", first.as_str())];

    let collect = cargo_affected_with_env(dir, &["affected", "collect"], &env);
    assert!(
        collect.status.success(),
        "collect with CARGO_ENCODED_RUSTFLAGS failed:\n{}",
        combined_output(&collect)
    );

    // The gated test ran under instrumentation: a real function range for it.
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

    // Same encoded flags: the collected baseline is a hit.
    let status = cargo_affected_with_env(dir, &["affected", "status"], &env);
    let out = combined_output(&status);
    assert!(status.status.success(), "status failed:\n{out}");
    assert!(
        out.contains("cache=hit"),
        "expected a cache hit under unchanged encoded flags:\n{out}"
    );

    // Changed encoded flags: the fingerprint misses and names the variable.
    let second = encoded(&["--cfg", "affected_probe=\"a b\"", "-C", "debuginfo=2"]);
    let status = cargo_affected_with_env(
        dir,
        &["affected", "status"],
        &[("CARGO_ENCODED_RUSTFLAGS", second.as_str())],
    );
    let out = combined_output(&status);
    assert!(status.status.success(), "status failed:\n{out}");
    assert!(
        out.contains("cache=miss-fingerprint") && out.contains("CARGO_ENCODED_RUSTFLAGS"),
        "expected a fingerprint miss naming CARGO_ENCODED_RUSTFLAGS:\n{out}"
    );
}
