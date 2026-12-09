# LinqR — Language Integrated Query for Rust

*One query. Any provider.*

**Scope: initial feasibility · Research phase · No implementation or compatibility claims.**

LinqR explores a standalone, Rust-native implementation of the capabilities and semantics of Microsoft's Language Integrated Query (LINQ), with idiomatic Rust ergonomics and broad functional parity as the long-term ambition.

The central idea is that a query is a first-class, strongly typed value representing intent, independent of how or when it is executed. A query should be composable, inspectable, and executable by interchangeable providers: native Rust collections, relational databases, document stores, and other suitable sources.

The motivating use case is a future Rust-native [Koan Framework](https://github.com/sylin-org/koan-framework), but LinqR must be independently useful. It is not intended to be another ORM or a collection of iterator aliases.

## Desired experience (unimplemented)

```rust
// Illustrative syntax, not a working API.
let query = source
    .filter(|t| !t.done && t.priority >= min)
    .order_by_descending(|t| t.priority)
    .take(25);

let results = query.to_list().await?;
```

A downstream entity framework could aspire to:

```rust
let todos = Todo::query(|t| !t.done).await?;
```

Rust does not expose ordinary closure bodies as expression trees. How to achieve this ergonomics safely is a central research question, not a solved feature.

## Leading research baseline

The December 9, 2026 **v2 baseline ideation kit** is the leading research candidate. It advances LinqR from ergonomic query syntax toward a typed, portable set-intent algebra with three independently valuable layers: semantic compression, destination-directed demand, and a universal PlanIR. Its principal candidate is **concolic multi-probe proxy execution + canonical PlanIR**, paired with destination-directed demand and explicit native execution boundaries.

```rust
// Candidate syntax, not a released API.
let items: Vec<Product> = db.products.query(|p| p.available).await?;
let count: usize = db.products.query(|p| p.available).await?;
let exists: bool = db.products.query(|p| p.available).await?;
let local: Vec<Product> = catalog.query(|p| p.available).into();
```

See [baseline architecture and verification mandate](docs/architecture/baseline-ideation.md) for the imported kit's provenance, proposed scope, evidence limits and next experiments. The initial feasibility phase remains in force.

V2 introduces a [draft semantic contract](docs/architecture/semantic-contract.md) for bags, nullability, ordering, canonicalization, provider conformance and strict-by-default pushdown. Its [vision](VISION.md) describes the long-term ecosystem ambition. The concolic Determinism Canary is a heuristic, not proof of purity; compile-time proxy typing is not proof of translatability. None of the prototypes has yet been independently executed here.

Preserved research snapshots: [v1](research/baselines/2026-12-09-ideation-kit/) and [v2](research/baselines/2026-12-09-ideation-kit-v2/). Both retain the original files. The active documents in the repository root and docs/ govern feasibility; the archived mandates are historical.

## Start here

- [Initial feasibility charter](docs/initial-feasibility.md): goals, hypotheses, candidate architectures, experiments, and exit criteria.
- [Design specification: hyper-terse, hyper-semantic](docs/design/semantic-density.md): source-directed execution, destination-directed materialization, native interoperability, and explicit effects.
- [Agent instructions](AGENTS.md): mandate for independent exploration, evidence, and engineering judgment.

The current milestone is to establish what is feasible, identify the limits, and produce a defensible architecture recommendation. The next phase requires a separate decision. No API, crate topology, runtime, provider, or implementation strategy is frozen.

No package is published and no production readiness, performance advantage, or LINQ parity is asserted. Licensing is to be confirmed before incorporating third-party code or publishing a release.
