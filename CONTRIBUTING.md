# Contributing to LinqR

Thank you for contributing to LinqR. Read [Architecture](docs/ARCHITECTURE.md) and [AGENTS.md](AGENTS.md) for tier boundaries, invariants, and coding standards before opening a pull request.

## Build artifacts

Run Cargo from the repository root. The [Cargo configuration](.cargo/config.toml) shares one ignored `target/` directory across the workspace and standalone examples, and development/test builds omit debug symbols by default (set `CARGO_PROFILE_DEV_DEBUG=2` or `CARGO_PROFILE_TEST_DEBUG=2` when using a debugger).

Keep logs, probes, and disposable datasets inside a dedicated subdirectory of `target/` or `.tmp/`. For an isolated build, point `CARGO_TARGET_DIR` at a fresh subdirectory of `target/` and remove it when the run finishes (including on failure). To reclaim the shared cache, stop active builds and run `cargo clean` from the repository root.

## Running verification locally

Run these checks from the repository root (point `LINQR_TEST_POSTGRES_URI` and `LINQR_TEST_MONGODB_URI` at disposable test instances for the live database suites):

```sh
cargo tree -p linqr -e normal
cargo tree -p linqr-store -e normal --all-features
cargo check --locked -p linqr --no-default-features
cargo check --locked -p linqr-store --no-default-features
cargo check --locked -p linqr-store --all-features
cargo test --locked --workspace
cargo test --locked -p linqr --all-features --tests
LINQR_REQUIRE_LIVE_DATABASES=1 PROPTEST_CASES=20000 cargo test --locked --release -p linqr-integration --test algebra
cargo build --locked --workspace --all-targets
cargo clippy --locked --workspace --all-targets -- -D clippy::suspicious
RUSTDOCFLAGS=-Dwarnings cargo doc --locked --workspace --no-deps
RUSTDOCFLAGS=-Dwarnings cargo doc --locked -p linqr -p linqr-store --all-features --no-deps
cargo test --locked -p linqr-mongodb --test live -- --include-ignored
cargo test --locked -p linqr-sqlx --tests -- --include-ignored
cargo audit
cargo audit --file examples/tickets/Cargo.lock
cargo audit --file examples/eligibility/Cargo.lock
cargo audit --file examples/review_queue/Cargo.lock
cargo audit --file examples/artifact_watch/Cargo.lock
python -B .github/check_rust_versions.py
cargo run --locked --manifest-path examples/tickets/Cargo.toml --features sqlite
cargo run --locked --manifest-path examples/tickets/Cargo.toml --example rule_change --features rule-change
cargo run --locked --manifest-path examples/review_queue/Cargo.toml
cargo test --locked --manifest-path examples/artifact_watch/Cargo.toml
cargo run --locked --release --manifest-path examples/eligibility/Cargo.toml
```

See [Verification and performance](docs/VERIFICATION.md) for what each test suite covers and how to run benchmarks.

## Documentation, wiki, and skill sync

- Rustdoc and doctests: `RUSTDOCFLAGS=-Dwarnings cargo doc --locked --workspace --no-deps` builds the API docs, and `cargo test --locked --doc --workspace` runs crate README and module doctests.
- Guide examples: `cargo test --locked -p linqr-doc-tests` runs every `<!-- example: name -->` Rust block in `README.md`, `docs/*.md`, and `docs/wiki/*.md` via `docs/tests/cases.rs`, checks printed figures and tables, and verifies quoted diagnostics in [Read a compiler error](docs/DIAGNOSTICS.md).
- Agent skill playbooks: edit playbooks in [`skills/linqr/`](skills/linqr/SKILL.md) and copy `SKILL.md` and `references/` verbatim into `core/linqr/` so the packaged crate stays identical. Register new playbooks in [`docs/tests/src/lib.rs`](docs/tests/src/lib.rs) and run `cargo test --locked -p linqr-doc-tests --doc`.
- GitHub wiki: edit tour pages in `docs/wiki/` and run `cargo test --locked -p linqr-doc-tests --test guides wiki::`. Render wiki pages with `python -B .github/render_wiki.py --out target/wiki` (or `--check <wiki checkout>` to diff against a wiki clone), then copy the rendered pages and `_Sidebar.md` into the wiki checkout.

## Release verification

Run `python -B .github/check_packages.py` from a clean checkout (or with `--allow-dirty` locally). It verifies direct runtime dependencies of `linqr` and `linqr-store`, runs `cargo publish --dry-run` in a temporary directory under `target/`, compares both license files in every crate archive against the repository root, verifies that the packaged `linqr` skill matches [`skills/linqr/`](skills/linqr/SKILL.md) byte-for-byte, and cleans up its temporary build directory on exit.

## Security and licensing

All contributions are dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE). Do not open public issues for suspected security vulnerabilities; follow [SECURITY.md](SECURITY.md).
