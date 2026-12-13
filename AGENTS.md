# AGENTS.md

Rules for contributors and coding agents. Read [README.md](README.md) and
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) first; the reasons behind these rules are in
[docs/adr/](docs/adr/).

## Three tiers

`core/` is LinqR: `linqr`, `linqr-macros`, and `linqr-fixture` for tests. `storage/` translates
intent for engines: `linqr-storage`, `linqr-conformance`, `linqr-relational`. `adapters/` holds
one crate per database or live source. Database adapters depend on storage and core. A stream
source can use core directly. The core is what the project is measured by.

- **The core speaks only LinqR.** It describes what is asked for and what that means, and runs
  it over Rust collections. Nothing in `core/` exists for the sake of an engine: no physical
  plan, no driver contract, no storage error, no stored form of a value, no table, collection or
  column name, no engine term. Its tests depend on nothing outside `core/`.
  Guards: `cargo tree -p linqr`, `core/linqr/tests/ui/storage_name_on_entity.rs`.
- **Execution contracts carry logical intent.** `Executor` handles single-source rows,
  count and existence. `AggregateSource` handles single-source aggregates and summaries. `JoinSource` and
  `JoinBackend` carry deferred inputs and joined sums. `WatchSource` opens a run with the facts
  the source can observe and dispatches its rows. Sources choose their error types.
  Engine names, binding rules and translation belong to adapters.
- **The storage tier names no engine.** It holds what every adapter needs (lowering, the
  compile contract, the artifact cache, `StorageError` and its four kinds, the kit). What only
  engines of one paradigm share goes in a topology ring crate for that paradigm (`linqr-relational`,
  and sibling topology shapers such as `linqr-document` or `linqr-vector`), which collaborates with
  `ArtifactCache`; database adapters consume `linqr-storage` and their topology ring crate rather
  than lowering `core` plans or join trees directly.
- **An adapter owns its engine.** Its stored forms, its decoding, its names, and its reasons for
  refusing are defined in the adapter, and reach the caller inside a `StorageError` as its source. Do not add an engine's limit to a shared enum, and do
  not teach `ColumnType::from_scalar` a stored form.
- **A concern is declared by whoever handles it.** Something written beside an entity for an
  adapter uses that adapter family's own attribute (`#[relational(..)]`), which reaches the
  schema as a `Note` the core carries and never reads.
- A core change is justified by the core, never by an adapter's convenience.
- What an adapter teaches about the semantics becomes a conformance capability or a recorded
  gap, so the next adapter inherits it.
- `integration/` is the only place that spans all tiers.

## Invariants

1. **`linqr` stays dependency-light.** Its only dependency is `linqr-macros`. No storage engine,
   no C library, no `serde`, no `serde_json`, no async runtime. Anything that needs one belongs in
   an adapter crate. `linqr-storage` depends on `linqr` only. Check: `cargo tree -p linqr -e normal`.

2. **Frontend polymorphism lives on the closure's return type.** `.query`, `.order_by` and
   `.select` are bounded as `F: Fn(&T::Proxy) -> R` with `R: IntoFilter<T>` (or `IntoOrder`,
   `IntoSelect`). Do not move the trait onto the argument: an untyped `|p|` then loses its
   parameter type and fails with `E0282`. Guard:
   `core/linqr/tests/ui/naive_arg_trait_loses_closure_inference.rs`.

3. **`PhysicalTemplate` holds no runtime value** (`linqr-storage`). It carries the schema, expression nodes,
   parameter kinds, blocks and demand. Parameter values travel beside it as `&[Scalar]`. Artifact
   caches are keyed on the template, so a value inside it would be retained and reused.

4. **A mandatory scope stays sealed.** `Scoped*` handles keep `mandatory_scope` private and pass
   it to `lower_to_physical`, which applies it ahead of stage 0. No public API returns, replaces
   or combines it with user stages. A security predicate is never evaluated after a window and
   never on the client.

5. **Canonicalization allocates nothing.** `PlanArena` orders and deduplicates operands by
   structural comparison of interned nodes. Do not introduce string keys or formatted
   fingerprints on that path.

6. **Every operator and every adapter is verified three ways.** A new expression node, stage or
   adapter needs: a conformance capability with a case that a sabotaged adapter fails; coverage in
   the multi-oracle property tests (`integration/tests/algebra.rs`); and agreement of both
   frontends. An adapter is certified with `linqr_conformance::certify` in its own tests.

## Semantics that must not drift

- Predicates are two-valued. `None != Some(x)` is true; a comparison with a null operand is false.
- `.order_by(a).order_by(b)` is a stable sort by `b` of a stream ordered by `a`.
- Stages apply in the order written. A filter after `take` or `skip` is not moved before it.
- Enums order by declaration position, never by stored name.
- `len()` is UTF-8 bytes; `chars().count()` is Unicode scalar values.
- Integer arithmetic is checked in the reference evaluators, the document adapter, managed SQLite
  stores, and MongoDB sum pipelines. Headless SQL emission and ordinary MongoDB filter and
  projection arithmetic have separate verification boundaries in the roadmap.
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

- **Break and rebuild during pre-release.** Apply the [design principle](VISION.md#principles)
  to public and internal changes alike. Give backward compatibility no weight. Remove obsolete
  APIs, duplicate representations and compatibility shims. Update all affected tiers, examples,
  tests and documentation in the same change.
- Apply the [mechanism reuse principle](VISION.md#principles) when designing a feature.
  In the [paging design](docs/ROADMAP.md#pulling-pages-from-one-execution), the source supplies
  the exact selected total when known, the run observer counts delivered rows, and the pager
  controls how many rows the caller receives per pull. Its position reads the observer's count.
- **One intent, one plan.** Express a convenience method through the canonical predicate at
  the caller's stage. Test plan structure and bound values, then test execution. Keep shorthand
  out of the evaluator and the provider. See [ADR 0029](docs/adr/0029-canonical-predicates-and-filesystem-changes.md).
- `linqr-conformance` uses only the public API of `linqr` and `linqr-storage`, and judges an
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

```sh
cargo test --workspace
cargo test --locked -p linqr --all-features --tests
LINQR_REQUIRE_LIVE_DATABASES=1 PROPTEST_CASES=20000 cargo test --release --locked -p linqr-integration --test algebra
cargo build --workspace --all-targets      # zero warnings
cargo test -p linqr-mongodb --test live -- --include-ignored   # fails without a MongoDB server
```

The live MongoDB tests look for a server at `LINQR_TEST_MONGODB_URI`, then at `127.0.0.1:27017`.
Without one they print `SKIPPED` and pass, so a plain `cargo test --workspace` is not evidence
about MongoDB; the last command above is.

Keep `integration/tests/algebra.proptest-regressions` under version control and never edit it by
hand. After an intentional diagnostic change, re-record with `TRYBUILD=overwrite` and read the
diff.

Do not publish crates, change licensing, or tag releases without the maintainer's instruction.
