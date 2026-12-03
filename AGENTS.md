# cargo-affected

Like pytest-testmon for Rust: LLVM coverage maps each test to the source-line
ranges it touches, and `cargo affected run` reruns only the tests whose ranges
overlap the git diff. `README.md` is the user-facing description.

## Build and test

```sh
cargo clippy --all-targets   # lint
cargo test                   # unit + functional integration tests
cargo bench --bench collect  # wall-clock benchmark for `collect`
pre-commit run --all-files   # fmt, clippy, typos, a `dbg!` check, whitespace/YAML fixers
```

The functional suite needs `rustup component add llvm-tools` and
`cargo-nextest`. Its conventions are in `tests/AGENTS.md`; why the benchmark's
fixture is so wide is in the module docs of `benches/collect.rs`.

## Principles

- **Under-selection is the failure that matters.** Over-selecting costs a test
  run; skipping the test that would have caught a regression is silent, and
  nothing downstream detects it. Where a choice trades one for the other, take
  the superset.
- **Fail loudly.** This is an early-stage project. Don't add fallback paths
  ("try tool X, else tool Y") — they mask missing dependencies and double the
  surface to reason about. If a required tool is missing, error out with an
  install hint.
- **`pub(crate)`, never `pub`.** Nothing here is a library, so `pub` would
  claim an external contract that doesn't exist.
- **Design notes live with the code.** Each module opens with `//!` docs on
  its role, invariants and trade-offs; read them before changing the module,
  and update them rather than this file.

## Layout

- `main.rs` — CLI (`collect [--diff]`, `run`, `status`, `clean`) and the hidden
  `runner-shim` dispatch.
- `collect.rs` — the coverage pipeline, start to finish; `shim.rs` is its
  per-test half, which runs inside nextest.
- `coverage.rs` — parses LLVM output into per-test line ranges.
- `db.rs` — SQLite storage at `target/affected/coverage.db`.
- `fingerprint.rs` — which build inputs invalidate stored coverage.
- `project.rs` — workspace root detection and git queries.
- `config.rs` — `[workspace.metadata.affected]` rules for non-Rust inputs.
- `selection.rs`, `plan.rs` — choosing tests from a diff; `plan` is the one
  decision `run` and `status` share.
- `run.rs`, `status.rs`, `report.rs` — rendering and executing that decision;
  the `--report-json` schema is in `docs/report-json.md`.

## Manual testing

```sh
cd /tmp && mkdir affected-sample && cd affected-sample
cargo init --lib
# add some modules with tests
git init && git add . && git commit -m init
cargo affected collect
# modify a file
cargo affected status
cargo affected run
# commit the change, edit a function, then update only the affected rows
git add . && git commit -m edit
cargo affected collect --diff
```

## Releasing

1. Bump `version` in `Cargo.toml`; `cargo update -p cargo-affected --offline`
   carries it into `Cargo.lock`.
2. Open a PR titled `chore: release X.Y.Z`, whose body covers the user-visible
   changes since the last tag.
3. Once it merges, tag the squash commit `vX.Y.Z` and push the tag.

The tag triggers `release.yaml`, which publishes to crates.io via Trusted
Publishing (GitHub OIDC, `release` environment; no stored token) and creates a
GitHub Release.
