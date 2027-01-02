# Contributing to LinqR

Thank you for contributing to LinqR. Read [Architecture](docs/ARCHITECTURE.md) and [AGENTS.md](AGENTS.md) for tier boundaries, invariants, and coding standards before opening a pull request.

## Build artifacts

Run Cargo from the repository root. The [Cargo configuration](.cargo/config.toml) shares one ignored `target/` directory across the workspace and standalone examples, and development/test builds omit debug symbols by default (set `CARGO_PROFILE_DEV_DEBUG=2` or `CARGO_PROFILE_TEST_DEBUG=2` when using a debugger).

Keep logs, probes, and disposable datasets inside a dedicated subdirectory of `target/` or `.tmp/`. For an isolated build, point `CARGO_TARGET_DIR` at a fresh subdirectory of `target/` and remove it when the run finishes (including on failure). To reclaim the shared cache, stop active builds and run `cargo clean` from the repository root.

## Running verification locally

Start with the regression tests for your change, formatting and linting for
affected crates, and any relevant adapter tests. The commands below reproduce
the full verification matrix. CI runs it on pull requests and pushes to `main`.
New pull request commits cancel outdated checks for that pull request.
Use **Run workflow** on LinqR for an optional check of another branch.

Run the checks from the repository root. For live tests, set `LINQR_TEST_POSTGRES_URI`,
`LINQR_TEST_MONGODB_URI`, `LINQR_TEST_PGVECTOR_URI` and `LINQR_TEST_QDRANT_URI`
to disposable services. The pgvector database must allow the `vector` extension.
The final block requires all four endpoints. An ordinary workspace run can skip unavailable servers.

```sh
cargo tree -p linqr -e normal
cargo tree -p linqr-store -e normal --all-features
cargo tree -p linqr-sqlx -e normal
cargo tree -p linqr-mongodb -e normal
cargo check --locked -p linqr --no-default-features
cargo check --locked -p linqr-store --no-default-features
cargo check --locked -p linqr-store --all-features
cargo check --locked -p linqr-sqlx --no-default-features --features postgres
cargo check --locked -p linqr-sqlx --no-default-features --features sqlite
cargo check --locked -p linqr-mongodb --no-default-features
cargo check --locked -p linqr-qdrant --no-default-features

cargo test --locked --workspace
cargo test --locked -p linqr --all-features --tests
cargo test --locked -p linqr-store --no-default-features --lib --test native_input
cargo test --locked --doc -p linqr
cargo test --locked -p linqr-doc-tests
cargo test --locked -p linqr-doc-tests --doc
RUSTFLAGS=-Dwarnings cargo build --locked --workspace --all-targets
cargo clippy --locked --workspace --all-targets -- -D warnings
RUSTDOCFLAGS=-Dwarnings cargo doc --locked --workspace --no-deps
RUSTDOCFLAGS=-Dwarnings cargo doc --locked -p linqr -p linqr-store --all-features --no-deps
python -B .github/check_guidance.py
python -B .github/check_rust_versions.py
python -B .github/render_wiki.py target/wiki
python -B .github/check_packages.py --allow-dirty
cargo audit
cargo audit --file examples/tickets/Cargo.lock
cargo audit --file examples/eligibility/Cargo.lock
cargo audit --file examples/review_queue/Cargo.lock
cargo audit --file examples/artifact_watch/Cargo.lock
cargo audit --file examples/disk_monitor/Cargo.lock

for example in tickets eligibility review_queue artifact_watch disk_monitor; do
    manifest="examples/$example/Cargo.toml"
    RUSTFLAGS=-Dwarnings cargo check --locked --manifest-path "$manifest" --all-targets
    cargo clippy --locked --manifest-path "$manifest" --all-targets -- -D warnings
done
RUSTFLAGS=-Dwarnings cargo check --locked --manifest-path examples/tickets/Cargo.toml --all-targets --all-features
cargo clippy --locked --manifest-path examples/tickets/Cargo.toml --all-targets --all-features -- -D warnings
cargo run --locked --manifest-path examples/tickets/Cargo.toml
cargo run --locked --manifest-path examples/tickets/Cargo.toml --features sqlite
cargo run --locked --manifest-path examples/tickets/Cargo.toml --example rule_change --features rule-change
cargo test --locked --manifest-path examples/review_queue/Cargo.toml
cargo run --locked --manifest-path examples/review_queue/Cargo.toml
cargo run --locked --manifest-path examples/review_queue/Cargo.toml --example follow
cargo test --locked --manifest-path examples/artifact_watch/Cargo.toml
cargo run --locked --manifest-path examples/disk_monitor/Cargo.toml
cargo run --locked -p linqr-integration --example live_total
cargo bench --locked -p linqr-integration --bench keyed_subscriptions -- --validate

export LINQR_REQUIRE_PGVECTOR=1 LINQR_REQUIRE_QDRANT=1
LINQR_REQUIRE_LIVE_DATABASES=1 PROPTEST_CASES=20000 cargo test --release --locked -p linqr-integration --test algebra
cargo test --locked -p linqr-mongodb --test live -- --include-ignored
cargo test --locked -p linqr-sqlx --tests -- --include-ignored
cargo test --locked -p linqr-qdrant --tests -- --include-ignored
cargo run --locked --release --manifest-path examples/eligibility/Cargo.toml
```

Run `python -B scripts/check-upgrade.py` for the [downstream upgrade](docs/COMPATIBILITY.md#upgrading)
and `python -B scripts/check-shards.py` for the [two-shard fixture](docs/VERIFICATION.md#live-topologies)
with Docker. Use the [streaming benchmark](docs/VERIFICATION.md#streaming-resource-measurements)
to check how much input a reader consumes before its first result.

## Documentation, wiki, and skill sync

- Rustdoc and doctests: `RUSTDOCFLAGS=-Dwarnings cargo doc --locked --workspace --no-deps` builds the API docs, and `cargo test --locked --doc --workspace` runs crate README and module doctests.
- Guide examples: `cargo test --locked -p linqr-doc-tests` runs every `<!-- example: name -->` Rust block in `README.md`, `docs/*.md`, and `docs/wiki/*.md` via `docs/tests/cases.rs`, checks printed figures and tables, and verifies quoted diagnostics in [Read a compiler error](docs/DIAGNOSTICS.md).
- For a tour drawn from one runnable program, add `<!-- source: relative/path/to/main.rs -->` once, relative to the page. The guide tests check every Rust block against the program, ignoring indentation. CI runs the [disk monitor](examples/disk_monitor/README.md) on Windows and Linux.
- Agent skill playbooks: edit playbooks in [`skills/linqr/`](skills/linqr/SKILL.md) and copy `SKILL.md` and `references/` verbatim into `core/linqr/` so the packaged crate stays identical. Register new playbooks in [`docs/tests/src/lib.rs`](docs/tests/src/lib.rs) and run `cargo test --locked -p linqr-doc-tests --doc`.

### Publishing the tour

Edit the pages and sidebar in [`docs/wiki/`](docs/wiki/Home.md).
Run `cargo test --locked -p linqr-doc-tests --test guides wiki::` to check
the examples and `python -B .github/render_wiki.py target/wiki` to preview
the links as readers will see them.

After the checks pass on `main`, the [wiki job](.github/workflows/ci.yml)
mirrors the top-level Markdown files to the [public wiki](https://github.com/sylin-org/LinqR/wiki).
Rename or remove pages in the repository. Direct edits to those pages on
GitHub will be overwritten. The job skips superseded revisions, commits
only changed pages and checks the published copy against the source.
To compare a local wiki clone, run
`python -B .github/render_wiki.py --check <wiki-checkout>`.

### Provider requirements

The [provider table](docs/PROVIDERS.md#choose-an-adapter) lists each adapter's
minimum Rust version. Run `python -B .github/check_guidance.py` to compare
the table with Cargo metadata.

## Release verification

Push the release commit to `main` and tag that same commit `v<workspace version>`.
The [publication workflow](.github/workflows/publish.yml) checks for both the
tag and a successful LinqR push run on `main` at that exact commit. Either can
arrive first. The wiki and crates share the same verification run. A standalone
`dev` push or tag does not start another test matrix.

For changes to the release checks, run `python -B .github/test_release_gate.py`.

Run `python -B .github/check_packages.py` from a clean checkout (or with `--allow-dirty` locally). It verifies direct runtime dependencies of `linqr` and `linqr-store`, runs `cargo publish --dry-run` in a temporary directory under `target/`, compares both license files in every crate archive against the repository root, verifies that the packaged `linqr` skill matches [`skills/linqr/`](skills/linqr/SKILL.md) byte-for-byte, and cleans up its temporary build directory on exit.

## Security and licensing

All contributions are dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE). Do not open public issues for suspected security vulnerabilities; follow [SECURITY.md](SECURITY.md).
