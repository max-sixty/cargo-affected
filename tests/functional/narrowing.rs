//! Function-level narrowing: editing `add`'s body must select `test_add` and
//! nothing else.
//!
//! This is the headline guarantee — without it, cargo-affected is no better
//! than a file-level cache.

use crate::{
    cargo_affected, combined_output, distinct_stored, init_git_with_initial_commit,
    replace_in_file, write_two_module_project,
};

#[test]
fn function_body_edit_selects_only_that_test() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_two_module_project(dir, "sample_narrowing");
    init_git_with_initial_commit(dir);

    let collect = cargo_affected(dir, &["affected", "collect"]);
    assert!(
        collect.status.success(),
        "collect failed:\n{}",
        combined_output(&collect)
    );

    // Sanity-check that the DB picked up all three tests and anchored their
    // rows to a real collect_sha. The DB is a black box for the rest of the
    // suite — this scenario doubles as smoke for `collect` so other scenarios
    // can rely on it without each re-checking the schema.
    assert!(
        dir.join("target/affected/coverage.db").exists(),
        "target/affected/coverage.db should exist after collect"
    );
    let tests = distinct_stored(dir, "test_name", None);
    assert_eq!(tests.len(), 3, "expected 3 tests in DB, got {tests:?}");
    let stored_shas = distinct_stored(dir, "collect_sha", None);
    assert_eq!(
        stored_shas.len(),
        1,
        "fresh full collect should anchor every row at a single sha, got {stored_shas:?}",
    );
    assert_eq!(
        stored_shas[0].len(),
        40,
        "stored sha should be a full hex sha",
    );

    // Edit only inside `add`'s body. `test_multiply`'s stored range doesn't
    // overlap, so it must not be selected. `test_greet` lives in strings.rs
    // entirely.
    replace_in_file(&dir.join("src/math.rs"), "a + b", "a + b /* edited */");

    let status = cargo_affected(dir, &["affected", "status", "-v"]);
    let out = combined_output(&status);
    assert!(status.status.success(), "status failed:\n{out}");

    assert!(
        out.contains("test_add"),
        "status should list test_add (its function body changed), got:\n{out}"
    );
    assert!(
        !out.contains("test_multiply"),
        "status should NOT list test_multiply (multiply unchanged) — \
         function-level narrowing failed:\n{out}"
    );
    assert!(
        !out.contains("test_greet"),
        "status should NOT list test_greet (strings.rs unchanged):\n{out}"
    );
}

#[test]
fn collect_keeps_tests_whose_names_sanitize_identically() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_two_module_project(dir, "sample_name_collisions");
    std::fs::write(
        dir.join("src/lib.rs"),
        "mod math;\nmod strings;\n#[cfg(test)] mod a { #[test] fn b() {} }\n#[test] fn a__b() {}\n#[test] fn café() {}\n#[test] fn cafè() {}\n",
    )
    .unwrap();
    init_git_with_initial_commit(dir);

    // Serial execution makes result overwrites deterministic, independently
    // of the additional profraw-directory race under parallel execution.
    let collect = cargo_affected(dir, &["affected", "collect", "--", "--test-threads=1"]);
    assert!(
        collect.status.success(),
        "collect failed:\n{}",
        combined_output(&collect)
    );
    let names = distinct_stored(dir, "test_name", None);
    for name in ["a::b", "a__b", "café", "cafè"] {
        assert!(
            names.iter().any(|stored| stored == name),
            "missing {name}: {names:?}"
        );
    }
}
