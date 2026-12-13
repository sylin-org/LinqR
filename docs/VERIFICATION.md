# Verification and performance

[Provider conformance](PROVIDERS.md#conformance-matrix) · [Test coverage](#test-coverage) · [Capture](#measured-cost-of-capture) · [Open tickets](#the-open-tickets-benchmark)

## Release verification

Run `cargo publish --workspace --locked --registry crates-io --dry-run` from a
clean checkout to build the public archives without uploading them. Only
packages that opt in to crates.io are distributed. Tests that use the private
fixtures and conformance kit run from the repository.

## Test coverage

Three checks cover different failure modes. The collection executor must
agree with ordinary Rust. Translating a plan must preserve its results and
observable errors. A database adapter must match that behavior for every
[capability it claims](PROVIDERS.md#conformance-matrix).

Run these commands from the repository root. Point `LINQR_TEST_POSTGRES_URI`
and `LINQR_TEST_MONGODB_URI` at isolated test instances.

```sh
cargo tree -p linqr -e normal
cargo tree -p linqr-store -e normal --all-features
cargo test --locked --workspace
cargo test --locked -p linqr --all-features --tests
LINQR_REQUIRE_LIVE_DATABASES=1 PROPTEST_CASES=20000 cargo test --locked --release -p linqr-integration --test algebra
cargo build --workspace --all-targets
cargo test --locked -p linqr-mongodb --test live -- --include-ignored
cargo test --locked -p linqr-sqlx --test live_pg -- --include-ignored
```

| Coverage | Tests |
| --- | --- |
| Capture, >128-column proxies, canonical form, replay drift and compile diagnostics | `core/linqr/tests/capture.rs`, `core/linqr/tests/ui` |
| Unified `Exec`, pull-based `Rows`/`Pages`, `Monitor` lifecycle hooks and cancellation | `core/linqr/tests/exec_and_monitor.rs`, `integration/tests/minimal.rs` |
| `#[rules]` (`#[must]` / `#[should]`), `Policy<T>`, `Guard`, `Permit<T>`, `verify` v2 and `Router<T>` | `core/linqr/src/{policy.rs, guard.rs, verify.rs, router.rs}`, `integration/tests/epic04_*.rs` |
| Dynamic `ScalarRow`, backward column pruning, `seek_after`, composite & `left_join`, `Rel<A, B>` | `core/linqr/tests/join_api.rs`, `storage/linqr-store/tests/*`, `adapters/linqr-wire/tests/wire.rs` |
| 41 conformance capabilities and 20 sabotage mutants across SQLite, PostgreSQL 17, JsonDoc and MongoDB 8.0+ | `storage/linqr-conformance/tests/kit.rs`, adapter test suites |
| All 6,174 sequences of one to three stages from 18 operations across Vec, SQLite and JsonDoc | `integration/tests/algebra/stage_sequences.rs` |
| Independent Rust expectations and multi-oracle property tests across Vec, SQLite, JsonDoc, PostgreSQL and MongoDB | `integration/tests/algebra.rs`, `integration/tests/algebra/observable.rs`, `integration/tests/algebra/composed.rs` |
| File selection, live membership and startup | `adapters/linqr-fs/tests/files.rs` |

### Documentation tests

`cargo doc --locked --workspace --no-deps` builds the public API reference.
`cargo test --locked --doc -p linqr` runs the core crate's Rustdoc examples.
Run `cargo test --locked -p linqr-doc-tests` to execute every published Rust example
in `README.md` and `docs/*.md` via `docs/tests/cases.rs`.

## Measured cost of capture

Run `cargo bench --locked -p linqr-integration --bench frontends` and
`cargo bench --locked -p linqr-integration --bench capture_allocations` to measure
plain-closure and `q!` capture latency and heap allocation counts per plan shape.

## The open-tickets benchmark

Run `cargo bench --locked -p linqr-integration --bench open_tickets -- --plan-reuse`
(and `-- --hit-positions`, `-- --questions`, or `-- --mongo`) to compare 64-row bitmask
scans, first-hit prefix seeking, saved plans, and checked server-side aggregations against
native Rust iterators and handwritten database queries.
