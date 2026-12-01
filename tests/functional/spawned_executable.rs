//! A test that runs a Cargo-built executable through `CARGO_BIN_EXE_*` depends
//! on the code that executable runs, though none of it is in the test's own
//! binary. The child inherits the shim's `LLVM_PROFILE_FILE`, so its profile
//! lands beside the test's; `collect` has to resolve the functions in it
//! against the executable's map rather than drop them (issue #179).
//!
//! The project has three executables: `child`, which a test spawns; `deep`,
//! which `child` either spawns or (on Unix) `exec`s into; and `other`, which
//! nothing runs but which links the same library function `child` does.

use std::path::Path;

use crate::{
    assert_no_staging_dirs, cargo_affected, combined_output, init_git_with_initial_commit,
    replace_in_file,
};

fn write_project(dir: &Path) {
    std::fs::write(
        dir.join("Cargo.toml"),
        r#"[package]
name = "sample_spawned_executable"
version = "0.1.0"
edition = "2021"

[[bin]]
name = "child"
path = "src/main.rs"
test = false

[[bin]]
name = "deep"
path = "src/bin/deep.rs"
test = false

[[bin]]
name = "other"
path = "src/bin/other.rs"
test = false
"#,
    )
    .unwrap();
    std::fs::write(dir.join(".gitignore"), "/target\n/Cargo.lock\n").unwrap();
    let src = dir.join("src");
    std::fs::create_dir_all(src.join("bin")).unwrap();
    std::fs::write(src.join("lib.rs"), "pub fn shared() -> u32 {\n    7\n}\n").unwrap();
    std::fs::write(
        src.join("logic.rs"),
        "pub fn answer() -> u32 {\n    40 + 2\n}\n",
    )
    .unwrap();
    std::fs::write(
        src.join("main.rs"),
        r#"mod logic;

fn main() {
    assert_eq!(logic::answer(), 42);
    assert_eq!(sample_spawned_executable::shared(), 7);
    let deep = std::env::current_exe()
        .unwrap()
        .with_file_name(format!("deep{}", std::env::consts::EXE_SUFFIX));
    match std::env::args().nth(1).as_deref() {
        Some("spawn") => {
            assert!(std::process::Command::new(&deep).status().unwrap().success());
        }
        #[cfg(unix)]
        Some("exec") => {
            use std::os::unix::process::CommandExt;
            panic!("exec failed: {}", std::process::Command::new(&deep).exec());
        }
        _ => {}
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        src.join("bin/deep.rs"),
        "fn depth() -> u32 {\n    2\n}\n\nfn main() {\n    assert_eq!(depth(), 2);\n}\n",
    )
    .unwrap();
    std::fs::write(
        src.join("bin/other.rs"),
        "fn main() {\n    assert_eq!(sample_spawned_executable::shared(), 7);\n}\n",
    )
    .unwrap();
    let tests = dir.join("tests");
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(
        tests.join("commands.rs"),
        r#"fn child(arg: &str) -> bool {
    std::process::Command::new(env!("CARGO_BIN_EXE_child"))
        .arg(arg)
        .status()
        .unwrap()
        .success()
}

#[test]
fn launches_child() {
    assert!(child("none"));
}

#[test]
fn launches_grandchild() {
    assert!(child("spawn"));
}

#[cfg(unix)]
#[test]
fn launches_exec() {
    assert!(child("exec"));
}

#[test]
fn calls_shared_directly() {
    assert_eq!(sample_spawned_executable::shared(), 7);
}

#[test]
fn unrelated() {
    assert_eq!(2 + 2, 4);
}
"#,
    )
    .unwrap();
}

/// The `(file, line_start, line_end)` rows stored for one test.
fn rows(dir: &Path, test: &str) -> Vec<(String, i64, i64)> {
    let conn = rusqlite::Connection::open(dir.join("target/affected/coverage.db")).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT source_file, line_start, line_end FROM test_regions \
             WHERE test_name = ?1 ORDER BY source_file, line_start",
        )
        .unwrap();
    stmt.query_map([test], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

fn has_function_row(rows: &[(String, i64, i64)], file: &str) -> bool {
    rows.iter().any(|(f, _, end)| f == file && *end != i64::MAX)
}

fn has_sentinel(rows: &[(String, i64, i64)], file: &str) -> bool {
    rows.iter().any(|(f, _, end)| f == file && *end == i64::MAX)
}

#[test]
fn spawned_executable_coverage_selects_its_test() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_project(dir);
    init_git_with_initial_commit(dir);

    let collect = cargo_affected(dir, &["affected", "collect"]);
    assert!(
        collect.status.success(),
        "collect failed: {}",
        combined_output(&collect)
    );
    assert_no_staging_dirs(dir, "collect");

    let child = rows(dir, "launches_child");
    assert!(
        has_function_row(&child, "src/logic.rs"),
        "the child's `answer` should be filed under the test that spawned it: {child:?}"
    );
    assert!(
        has_sentinel(&child, "src/main.rs"),
        "running the child should attach its crate root: {child:?}"
    );
    assert!(
        !child.iter().any(|(f, _, _)| f == "src/bin/other.rs"),
        "`other` shares a library function with `child` but never ran: {child:?}"
    );

    let grandchild = rows(dir, "launches_grandchild");
    assert!(
        has_function_row(&grandchild, "src/bin/deep.rs"),
        "a grandchild's coverage should reach the test too: {grandchild:?}"
    );
    if cfg!(unix) {
        // Only `deep` is asserted: `child` replaces itself before exiting, so
        // its profile is never written and `src/logic.rs` gets no row here.
        let exec = rows(dir, "launches_exec");
        assert!(
            has_function_row(&exec, "src/bin/deep.rs"),
            "a process `exec`ed by the child should reach the test: {exec:?}"
        );
    }

    let direct = rows(dir, "calls_shared_directly");
    assert!(
        has_function_row(&direct, "src/lib.rs"),
        "a direct library call is the test binary's own coverage: {direct:?}"
    );
    assert!(
        !has_sentinel(&direct, "src/main.rs") && !has_sentinel(&direct, "src/bin/other.rs"),
        "a test that ran no executable gets no executable's crate root: {direct:?}"
    );

    replace_in_file(&dir.join("src/logic.rs"), "40 + 2", "41 + 1");
    let status = cargo_affected(dir, &["affected", "status", "-v"]);
    assert!(
        status.status.success(),
        "status failed: {}",
        combined_output(&status)
    );
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        stdout.contains("launches_child"),
        "an edit to code only the child runs should select its test:\n{stdout}"
    );
    assert!(
        !stdout.contains("unrelated") && !stdout.contains("calls_shared_directly"),
        "tests that never ran the child should stay unselected:\n{stdout}"
    );
}
