use crate::{
    assert_no_staging_dirs, cargo_affected, cargo_affected_with_env, combined_output, git,
    init_git_with_initial_commit, replace_in_file, write_two_module_project,
};

#[test]
fn collect_predicts_before_overwriting_baseline_and_runs_every_test() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_two_module_project(dir, "sample_collect_shadow");
    init_git_with_initial_commit(dir);
    let path = dir.join("target/selection.json");
    let args = [
        "affected",
        "collect",
        "--report-json",
        path.to_str().unwrap(),
        "--report-detail",
        "full",
        "--",
        "--no-fail-fast",
        "--message-format",
        "libtest-json-plus",
    ];
    let run = || cargo_affected_with_env(dir, &args, &[("NEXTEST_EXPERIMENTAL_LIBTEST_JSON", "1")]);
    let first = run();
    assert!(first.status.success(), "{}", combined_output(&first));
    let report =
        || serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(report()["cache"]["status"], "miss-no-coverage");

    replace_in_file(&dir.join("src/math.rs"), "a + b", "a.wrapping_add(b)");
    git(dir, &["add", "src/math.rs"]);
    git(dir, &["commit", "-m", "change add"]);
    let second = run();
    assert!(second.status.success(), "{}", combined_output(&second));
    let predicted = report();
    assert_eq!(predicted["cache"]["status"], "hit-with-divergence");
    let selected = predicted["selection"]["selected_tests"].as_array().unwrap();
    assert!(selected
        .iter()
        .any(|t| t["test_name"].as_str().unwrap().contains("add")));
    assert!(!selected
        .iter()
        .any(|t| t["test_name"].as_str().unwrap().contains("multiply")));
    // The prediction was advisory: multiply still ran, and the baseline
    // was refreshed using the same instrumented execution.
    let events = String::from_utf8(second.stdout).unwrap();
    assert!(events
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .any(|e| e["event"] == "ok"
            && e["name"]
                .as_str()
                .is_some_and(|name| name.contains("multiply"))));
    assert_no_staging_dirs(dir, "shadow collect");
}

#[test]
fn failed_collect_does_not_leave_a_previous_report() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_two_module_project(dir, "sample_stale_shadow");
    init_git_with_initial_commit(dir);
    let path = dir.join("target/selection.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "stale report").unwrap();
    // A dirty checkout fails before nextest is invoked.
    replace_in_file(&dir.join("src/math.rs"), "a + b", "a.wrapping_add(b)");
    let result = cargo_affected(
        dir,
        &[
            "affected",
            "collect",
            "--report-json",
            path.to_str().unwrap(),
        ],
    );
    assert!(!result.status.success(), "{}", combined_output(&result));
    assert!(!path.exists());
}
