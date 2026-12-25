# ADR 0021: Satellite substrates over the public plan IR

> [Current API](../QUICKSHEET.md) · Use `candidate.implies(&guardrail)` for containment and `router.route(&event)?` for subscriptions.
>
> The decision below retains its original terminology.

## Status

Partly implemented. Static verification and standing-query routing are the `verify` and `router`
features of `linqr`. `linqr-wire` accepts JSON queries at a boundary. The columnar adapters remain a
[further direction](../ROADMAP.md#8-horizon).

## Context

Once business intent is captured as a small, dependency-free, value-separated `Plan<T>` ([ADR 0013](0013-an-agnostic-core.md), [ADR 0019](0019-composable-business-rules-and-domain-vocabulary.md)), several non-database problems operate on the exact same predicate and projection algebra:

- proving statically in tests that a refactored policy neither contradicts another rule nor widens a compliance boundary;
- matching one incoming event against thousands of standing user or domain subscriptions ($M$ rules $\times$ 1 event, the inverse of $1$ query $\times$ $N$ rows);
- backtesting a production rule over historical columnar datasets (Apache Arrow / Parquet / DuckDB) without rewriting it in Python or SQL;
- shipping a client- or agent-authored query from a WebAssembly frontend, CLI, or tool boundary to a server that enforces column access, window bounds, and tenant scoping.

Adding solvers, inverted indexes, columnar dependencies, or wire formats to `linqr` would violate its zero-dependency invariant.

## Decision

Keep `core/linqr` restricted to intent, canonical IR, and standard-collection execution. Layer specialized capabilities as independent crates over `LogicalPlan<T>`, `Schema`, and `linqr-conformance`:

1. **Static policy verification (`linqr-verify`).** Consume `LogicalPlan<T>` arenas to decide satisfiability, disjointness, and subsumption (`candidate.is_subset_of(&guardrail)`) over finite boolean/enum domains and integer/value intervals, producing a concrete counterexample `T` (or field assignment) when a check fails.

2. **Inverted standing-query routing (`linqr-router`).** Index registered filter-only `Plan<T>` subscriptions by `LogicalPlan::mentions` bitmasks, equality hashes, and ordered intervals so `router.matching(&event)` identifies every triggered rule in sub-linear time while keeping each subscription executable as a standard historical query on database adapters.

3. **Columnar and analytical adapters (`linqr-arrow`, `linqr-duckdb`).** Implement the storage and conformance contracts over Arrow `RecordBatch` / Parquet and DuckDB so rules used in online request validation and OLTP queries run with certified semantic parity over analytical datasets.

4. **Safe cross-boundary query shipping (`linqr-wire`).** Because `core/linqr` is pure `std` Rust and compiles to `wasm32-unknown-unknown`, serialize a versioned representation of `LogicalPlan<T>` (value-free structure plus typed `Scalar` parameters) in a dedicated codec crate. On receipt, a server validates schema compatibility, runs `linqr-guard` contributor checks against referenced columns ([ADR 0022](0022-contributor-driven-data-guard.md)), bounds `Take` windows, rejects nondeterministic windows where required, and executes through a sealed `Scoped*` handle.

## Consequences

- `cargo tree -p linqr` stays unchanged (`linqr-macros` only), preserving fast builds and `wasm32-unknown-unknown` compatibility.
- Analytical adapters inherit `linqr-conformance` mutant certification and multi-oracle property tests alongside OLTP adapters.
- `linqr-wire` and cryptographic permits remain gated on stabilizing the `ExprNode` and `Scalar` wire schema, so internal IR refinements in `0.1.x` stay cheap until that format is frozen.
