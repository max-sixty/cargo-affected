//! Portability tripwire: `cargo affected collect` must produce at least one
//! `test_regions` row that is not a crate-root sentinel.
//!
//! Sentinel rows (`line_end == coverage::CRATE_ROOT_SENTINEL_END`, i.e.
//! `i64::MAX`) are the structural-edit backstop — they cover a target's crate
//! roots and overlap every hunk in *those* files by construction. If the real
//! function ranges ever silently vanished — a path-form mismatch on a new
//! platform making `Path::strip_prefix(canonical_root)` discard every
//! function, or a symbol-name form the profile-to-map join doesn't recognise —
//! the DB would hold *only* sentinels, and nothing about that looks like an
//! error: collect exits 0 and the row count is plausible. But a sentinel
//! covers a crate root and nothing else, so every edit elsewhere would select
//! no test at all — silent *under*-selection, the one failure this tool can't
//! detect downstream.
//!
//! `write_function_maps` (on an empty `build_function_map` result) and
//! `hit_ranges` each refuse their own half of that at runtime; this scenario
//! is the end-to-end check that real ranges come out the far end.

use crate::{
    cargo_affected, function_range_rows, init_git_with_initial_commit, write_two_module_project,
};

#[test]
fn collect_writes_non_sentinel_function_ranges() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_two_module_project(dir, "sample_db_has_function_ranges");
    init_git_with_initial_commit(dir);

    let collect = cargo_affected(dir, &["affected", "collect"]);
    assert!(
        collect.status.success(),
        "collect failed: {}\nstdout: {}",
        String::from_utf8_lossy(&collect.stderr),
        String::from_utf8_lossy(&collect.stdout)
    );

    assert!(
        function_range_rows(dir, "") > 0,
        "expected at least one test_regions row with line_end != \
         CRATE_ROOT_SENTINEL_END (i64::MAX); a sentinel-only DB means the \
         function ranges were lost between llvm-cov and the DB — likely a \
         path-form mismatch in Path::strip_prefix(canonical_root), or a \
         profile-to-map join that matched nothing"
    );
}
