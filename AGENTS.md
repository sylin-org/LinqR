# AGENTS.md

Rules for contributors and coding agents. Read [README.md](README.md) and
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) first; the reasons behind these rules are in
[docs/adr/](docs/adr/).

## Three tiers

`core/` is LinqR: `linqr`, `linqr-macros`, and `linqr-fixture` for tests. `storage/` translates
intent for engines: `linqr-store` (`linqr-store-macros`) and `linqr-conformance`. `adapters/`
holds one crate per database, live source, or boundary bridge (`linqr-sqlite`, `linqr-sqlx`,
`linqr-jsondoc`, `linqr-mongodb`, `linqr-stream`, `linqr-fs`, `linqr-cedar`, `linqr-garde`,
`linqr-wire`, `linqr-parquet`, `linqr-redb`, `linqr-qdrant`, `linqr-codec`, `linqr-tracing`).
Database adapters depend on `linqr-store` and `linqr`. A stream source or wire
bridge can use `linqr` directly. The core is what the project is measured by.

- **The core speaks only LinqR.** It describes what is asked for and what that means, verifies
  predicates, enforces policies and column/row guards, routes standing queries, and runs plans
  over Rust collections. Nothing in `core/` exists for the sake of an engine: no physical plan,
  no driver contract, no storage error, no stored form of a value, no table, collection or
  column name, no engine term. Its tests depend on nothing outside `core/`.
  Guards: `cargo tree -p linqr`, `core/linqr/tests/ui/storage_name_on_entity.rs`.
- **Execution contracts carry logical intent.** Keep source timing out of query
  construction. A terminal on a synchronous source returns its result directly.
  An async source starts work on first poll. A detached terminal builds a question.
  Materialize through an explicit terminal or by directly awaiting an asynchronously
  answerable bound query. `query.await` is exactly `query.all().await`. A detached
  `Plan`, `Rule` or `Question` cannot be awaited. Keep thread and runtime choices at the
  endpoint. `.stream()` and `.chunks(n)` open a single pull traversal.
  `.page(n)` builds a stateless request. Run it with `.run()` on synchronous sources or
  `.await` on asynchronous sources. Count the pre-window population only on `.with_total()`. `Monitor` / `Observe` observe execution lifecycle facts,
  items, percentages and timings outside the logical plan. `Executor` / `AsyncExecutor`
  (rows, counts and aggregate measures), `JoinSource` / `JoinBackend`, and `RowSource` carry
  logical plans and let sources choose their error types. Engine names, binding rules and translation belong to adapters.
- **The storage tier owns shared compilation.** `linqr-store` holds lowering, the compile contract,
  `ArtifactCache`, `StorageError` and its four kinds, universal `Db<'a, D>` / `Dataset<'a, D, T>`
  driver shells, SQL compilation and index advice (`feature = "sql"`), and document pipeline
  compilation (`feature = "doc"`), with no runtime dependency outside this workspace.
- **An adapter owns its engine.** Its stored forms, its decoding, its names, and its reasons for
  refusing are defined in the adapter, and reach the caller inside a `StorageError` as its source.
  Do not add an engine's limit to a shared enum, and do not teach `ColumnType::try_from_scalar` a
  stored form.
- **A concern is declared by whoever handles it.** Something written beside an entity for an
  adapter uses that adapter family's own attribute (`#[relational(..)]` in `linqr-store`), which
  reaches the schema as a `Note` the core carries and never reads.
- A core change is justified by the core, never by an adapter's convenience.
- What an adapter teaches about the semantics becomes a conformance capability or a recorded
  gap, so the next adapter inherits it.
- `integration/` is the only place that spans all tiers.

## Invariants

1. **`linqr` and `linqr-store` stay dependency-light.** `linqr`'s only normal dependency is
   `linqr-macros` (unless optional external type bridges `uuid`, `chrono`, `time`, `jiff`, or
   `rust_decimal` are enabled). `linqr-store` depends only on `linqr` and optional
   `linqr-store-macros`. No storage engine, no C library, no `serde`, no `serde_json`, no async
   runtime. Checks: `cargo tree -p linqr -e normal` and
   `cargo tree -p linqr-store -e normal --all-features`.

2. **Frontend polymorphism lives on the closure's return type.** `.query`, `.order_by` and
   `.select` are bounded as `F: Fn(&T::Proxy) -> R` with `R: IntoFilter<T>` (or `IntoOrder`,
   `IntoSelect`). Do not move the trait onto the argument: an untyped `|p|` then loses its
   parameter type and fails with `E0282`. Guard:
   `core/linqr/tests/ui/naive_arg_trait_loses_closure_inference.rs`.
   Use `source.query(&ready)` for a condition named with `T::value`. Use
   `rule.test()` for a frozen predicate under the same closure bound. Share its
   plan at the source. Let expression import handle field offsets and parameter
   rebinding in a larger expression.

3. **`PhysicalTemplate` holds no runtime value** (`linqr-store`). It carries the schema,
   expression nodes, parameter kinds, blocks and demand. Parameter values travel beside it as
   `&[Scalar]` and relation names as `&[String]`. Artifact caches are keyed on the template, so
   a value or table name inside it would be retained and reused.

4. **A mandatory scope stays sealed.** `Scoped` and `Restricted` handles keep their mandatory
   row scope private and prepend it ahead of stage 0 across every terminal. No public API returns,
   replaces or combines it with user stages. A security predicate is never evaluated after a
   window and never on the client.

5. **Canonicalization allocates nothing.** `PlanArena` orders and deduplicates operands by
   structural comparison of interned nodes. Do not introduce string keys or formatted
   fingerprints on that path.

6. **Every operator and every adapter is verified three ways.** A new expression node, stage or
   adapter needs: a conformance capability with a case that a sabotaged adapter fails; coverage in
   the multi-oracle property tests (`integration/tests/algebra.rs`); and agreement of both
   frontends. Certify each adapter with `linqr_conformance::certify` or `certify_async`.

## Semantics that must not drift

- Predicates are two-valued. `None == None` and `None != Some(x)` are true. Ordered comparisons with a null operand are false.
- `.order_by(a).order_by(b)` is a stable sort by `b` of a stream ordered by `a`.
- Stages apply in the order written. A filter after `take` or `skip` is not moved before it.
- Enums order by declaration position, never by stored name.
- `len()` is UTF-8 bytes; `chars().count()` is Unicode scalar values.
- Per-row integer, `Decimal` and float arithmetic are checked across reference evaluators and
  certified providers. Integer `.sum()` accumulates associatively in `i128` / `u128` and
  range-checks at completion (`[i64::MAX, 1, -1]` sums to `i64::MAX`), while `Decimal` and
  `f64` `.sum()` retain step-by-step domain and finiteness checks.
- A value an engine cannot represent is refused (`StorageError::Value`, with the adapter's own
  reason), never truncated or coerced.
- Floats order by numeric value and `-0.0` equals `0.0`. NaN and the infinities are not column
  values: reading one is an error in the reference evaluators and in every adapter.
- A `Timestamp` is microseconds, UTC. An adapter whose engine keeps less refuses the finer value.
- Byte strings and UUIDs order byte-wise. An adapter whose engine orders them otherwise refuses
  the sort.
- A new column type gets a conformance capability, and its storage in each adapter is recorded in
  the [provider matrix](docs/PROVIDERS.md#conformance-matrix).

## Working rules

- **Keep all disposable output inside a Git-ignored directory in this checkout.**
  Share the root `target/` for Cargo builds, tests, examples and benchmarks.
  Put one-off probes, logs, scratch projects and generated data in a fresh
  subdirectory of `target/` or `.tmp/`. Clean up only that run's files on success
  and failure. Keep any `CARGO_TARGET_DIR` override inside the ignored `target/`.
  Run Python helpers with `-B`. See
  [build artifacts](CONTRIBUTING.md#build-artifacts).
- **Keep the [public API](docs/QUICKSHEET.md) steady.** During
  [LinqR:Prelude](VISION.md#prelude), use the current syntax as the baseline.
  Prefer internal simplification. Change a public call when a concrete use case
  exposes a problem with meaning, correctness or cost. Remove the old path and
  any duplicate representations. Update affected tiers, examples, tests and
  documentation together. Record the before and after in the roadmap, including
  any change in meaning. Avoid compatibility aliases.
- **Start with the business requirement.** The simplest expression of that
  requirement should be the most natural way to write it in LinqR. Each new
  concept must earn its place through a new requirement. Write the everyday
  call and its expected result before inspecting the implementation. Read
  it aloud. Could a new reader reconstruct the request, its scope and when
  it runs? Start with one source and one answer. Introduce a saved rule for
  reuse, a saved question for repeated reads, and observation when the
  answer must stay current. Keep limits, authority and costs visible.
  Test a case that exposes a wrong reading. Delete the competing path
  or discard the experiment. See [the vision](VISION.md#principles).
- **Share the mechanics. Give each semantic decision a single owner.**
  Before adding a path, name the decision, the tier that has the facts to make it,
  and which existing mechanism can do the work. Try removing a duplicate path first.
  When two paths promise the same behavior, test them against the same answers
  and errors. Keep a separate fast path only when measurements justify its cost.
  Where meanings differ, test an input that distinguishes them. A whole-row router
  can report a modification while a keyed watch advances its revision silently
  because the permitted projection stayed equal. The watch owns visible equality.
  In `Rows` paging, the source supplies the exact selected total when known, the
  monitor counts delivered rows, and `Rows::pull` and `Chunks` control batch size.
  See the [mechanism reuse principle](VISION.md#principles).
- **One intent, one plan.** Express a convenience method through the canonical predicate at
  the caller's stage. Test plan structure and bound values, then test execution. Keep shorthand
  out of the evaluator and the provider. See [ADR 0029](docs/adr/0029-canonical-predicates-and-filesystem-changes.md).
- `linqr-conformance` uses only the public API of `linqr` and `linqr-store`, and judges an
  adapter's error by its kind, never by its reason.
- **Reuse database fixtures in every adapter.** Create each table, collection or equivalent
  once per schema and independent input in the suite. Reuse the driver and replace only the
  rows between sequential cases, including retries, shrinking and conformance mutants.
  Give concurrent writers and self-join inputs separate fixtures. Clean up at suite teardown.
  Verify stable object identity or a bounded creation count on the live engine. Reserve
  per-case DDL for tests specifically exercising schema or lifecycle changes.
- Claims match evidence. A compile pass is not runtime evidence; an in-process engine is not a
  database; a passing SQLite test is not support for another engine. Record unsupported cases.
- Unadorned closures and `q!` stay interchangeable. A position one frontend gains, the other gains
  in the same change, or the gap is documented in the [frontend table](docs/QUERY.md#differences-between-the-frontends).
- Diagnostics are part of the API. A change to a trait bound or macro expansion that alters a
  recorded `.stderr` is reviewed like any other behavior change.
- For the core, an entity is declared with `#[derive(Queryable)]` and nothing else. Do not add a
  supertrait to `Queryable` or `QueryableEnum`, or a required attribute, and every adapter runs
  an entity that has only the derive. An adapter's own optional attribute is not part of this.
  Guards: `an_entity_needs_no_trait_but_queryable`, `integration/tests/minimal.rs`.
- Never assert that an arbitrary Rust closure can be inspected. Capture is defined for pure
  closures over the proxy, and the replay check is a detector, not a proof of purity.
- Documentation describes the code as it is. No history, no plans outside
  [docs/ROADMAP.md](docs/ROADMAP.md).

## Before you finish

Run focused regression tests for the change. Check formatting and lint the affected
Rust crates. Include the relevant adapter tests for provider changes. For workflow
changes, check the affected scripts and lint the workflow files.

Use the full command list below when requested or when reproducing the complete
CI run locally. Otherwise let CI cover the matrix on pull requests and `main`.
Reuse results for the same commit when releasing.

### Full verification reference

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

See the [workflow](.github/workflows/ci.yml) for the CI jobs and service setup.

Keep `integration/tests/algebra.proptest-regressions` under version control and never edit it by
hand. After an intentional diagnostic change, re-record with `TRYBUILD=overwrite` and read the
diff.

Do not publish crates, change licensing, or tag releases without the maintainer's instruction.
