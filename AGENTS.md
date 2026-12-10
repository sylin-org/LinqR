# AGENTS.md

Rules for contributors and coding agents. Read [README.md](README.md) and
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) first; the reasons behind these rules are in
[docs/adr/](docs/adr/).

## Two tiers

`core/` is LinqR: `linqr`, `linqr-macros`, `linqr-conformance`. `adapters/` holds the engine
adapters. Adapters are an addition to the project and the way the core is tested against real
engines; the core is what the project is measured by.

- Nothing in `core/` depends on anything in `adapters/`.
- An adapter uses only the public driver contract (`linqr::driver`). If it needs more, extend the
  contract for every adapter, deliberately; do not add an engine-specific item to the core.
- A core change is justified by the core or by the contract, never by one adapter's convenience.
- What an adapter teaches about the semantics becomes a conformance capability or a recorded
  gap, so the next adapter inherits it.
- `integration/` is the only place that spans both tiers.

## Invariants

1. **`linqr` stays dependency-light.** Its only dependency is `linqr-macros`. No storage engine,
   no C library, no `serde`, no `serde_json`, no async runtime. Anything that needs one belongs in
   an adapter crate. Check: `cargo tree -p linqr -e normal`.

2. **Frontend polymorphism lives on the closure's return type.** `.query`, `.order_by` and
   `.select` are bounded as `F: Fn(&T::Proxy) -> R` with `R: IntoFilter<T>` (or `IntoOrder`,
   `IntoSelect`). Do not move the trait onto the argument: an untyped `|p|` then loses its
   parameter type and fails with `E0282`. Guard:
   `core/linqr/tests/ui/naive_arg_trait_loses_closure_inference.rs`.

3. **`PhysicalTemplate` holds no runtime value.** It carries the schema, expression nodes,
   parameter kinds, blocks and demand. Parameter values travel beside it as `&[Scalar]`. Artifact
   caches are keyed on the template, so a value inside it would be retained and reused.

4. **A mandatory scope stays sealed.** `Scoped*` handles keep `mandatory_scope` private and pass
   it to `lower_to_physical`, which applies it ahead of stage 0. No public API returns, replaces
   or combines it with user stages. A security predicate is never evaluated after a window and
   never on the client.

5. **Canonicalization allocates nothing.** `PlanArena` orders and deduplicates operands by
   structural comparison of interned nodes. Do not introduce string keys or formatted
   fingerprints on that path.

6. **Every operator and every provider is verified three ways.** A new expression node, stage or
   provider needs: a conformance capability with a case that a sabotaged driver fails; coverage in
   the multi-oracle property tests (`integration/tests/algebra.rs`); and agreement of both
   frontends. A provider is certified with `linqr_conformance::certify` in its own tests.

## Semantics that must not drift

- Predicates are two-valued. `None != Some(x)` is true; a comparison with a null operand is false.
- `.order_by(a).order_by(b)` is a stable sort by `b` of a stream ordered by `a`.
- Stages apply in the order written. A filter after `take` or `skip` is not moved before it.
- Enums order by declaration position, never by stored name.
- `len()` is UTF-8 bytes; `chars().count()` is Unicode scalar values.
- Integer arithmetic is checked in the reference evaluators and the document provider: overflow
  and division by zero are errors. SQLite arithmetic is not yet verified at those limits, and
  MongoDB does not report overflow (see the roadmap); do not claim parity there.
- A value an engine cannot represent is a `DataDomainError`, never a truncated or coerced value.
- Floats order by numeric value and `-0.0` equals `0.0`. NaN and the infinities are not column
  values: reading one is an error in the reference evaluators and in every adapter.
- A `Timestamp` is microseconds, UTC. An adapter whose engine keeps less refuses the finer value.
- Byte strings and UUIDs order byte-wise. An adapter whose engine orders them otherwise refuses
  the sort.
- A new column type gets a conformance capability, and its storage in each adapter is recorded in
  the README's matrix.

## Working rules

- `linqr-conformance` uses only public `linqr` API. If the kit needs something private, the
  driver contract is missing a piece: make it public deliberately, in `linqr::driver`.
- Claims match evidence. A compile pass is not runtime evidence; an in-process engine is not a
  database; a passing SQLite test is not support for another engine. Record unsupported cases.
- Unadorned closures and `q!` stay interchangeable. A position one frontend gains, the other gains
  in the same change, or the gap is documented in the README's frontend table.
- Diagnostics are part of the API. A change to a trait bound or macro expansion that alters a
  recorded `.stderr` is reviewed like any other behavior change.
- An entity is declared with `#[derive(Queryable)]` and nothing else. Do not add a supertrait to
  `Queryable` or `QueryableEnum`, a required attribute, or a provider that needs another derive.
  Guards: `an_entity_needs_no_trait_but_queryable`, `integration/tests/minimal.rs`.
- Never assert that an arbitrary Rust closure can be inspected. Capture is defined for pure
  closures over the proxy, and the replay check is a detector, not a proof of purity.
- Documentation describes the code as it is. No history, no plans outside
  [docs/ROADMAP.md](docs/ROADMAP.md).

## Before you finish

```sh
cargo test --workspace
PROPTEST_CASES=20000 cargo test -p linqr-integration --test algebra proptest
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
