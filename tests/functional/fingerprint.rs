//! Fingerprint invalidation.
//!
//! Coverage rows are scoped by `env_fingerprint` (a hash of Cargo.lock,
//! workspace Cargo.toml files minus their `[*.metadata]` tables, rustc
//! version, and build-flag env vars). Changing any of those inputs flips the
//! fingerprint, so queries scoped to the new fingerprint naturally read as "no
//! data" — a structural cache miss with no invalidation pass.
//!
//! After mutating Cargo.toml in a way that changes the fingerprint, status
//! must report there's no usable coverage and point the user at `collect`.

use crate::{
    cargo_affected, combined_output, init_git_with_initial_commit, write_two_module_project,
};

#[test]
fn cargo_toml_change_invalidates_fingerprint() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write_two_module_project(dir, "sample_fingerprint");
    init_git_with_initial_commit(dir);

    let collect = cargo_affected(dir, &["affected", "collect"]);
    assert!(
        collect.status.success(),
        "collect failed:\n{}",
        combined_output(&collect)
    );

    // Mutate the package's Cargo.toml. Any tracked field works — bumping the
    // version is the cheapest change that touches the fingerprint without
    // requiring network access for a new dep. fingerprint::compute hashes
    // every manifest byte outside `[*.metadata]` tables, so this is enough.
    let cargo_toml = dir.join("Cargo.toml");
    let original = std::fs::read_to_string(&cargo_toml).unwrap();
    let modified = original.replace("0.1.0", "0.2.0");
    assert_ne!(original, modified, "version bump should change Cargo.toml");
    std::fs::write(&cargo_toml, modified).unwrap();

    let status = cargo_affected(dir, &["affected", "status"]);
    let out = combined_output(&status);
    assert!(status.status.success(), "status failed:\n{out}");

    // status.rs prints this phrase when the fingerprints table is non-empty
    // but no rows match the current fingerprint, and names which components
    // differ from the closest stored snapshot.
    assert!(
        out.contains("no coverage data for the current environment"),
        "expected fingerprint-mismatch message, got:\n{out}"
    );
    // Bumping the package version mutates the package's Cargo.toml, which is
    // hashed under the `manifest:` label. The closest-stored diff should
    // surface that label so the user knows what changed.
    assert!(
        out.contains("differs from closest stored fingerprint in:") && out.contains("manifest:"),
        "expected components-diff explanation naming the manifest label, got:\n{out}"
    );
    assert!(
        out.contains("cargo affected collect"),
        "should suggest re-running collect, got:\n{out}"
    );
}
