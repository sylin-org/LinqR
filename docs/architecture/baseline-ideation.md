# December 9 baseline ideation kit — architecture and verification mandate

Status: initial feasibility. This document records v1 provenance and the common verification mandate; v2 is the leading candidate. Neither is an approved production architecture.

## Provenance and snapshot

The supplied archive is linqr-baseline-ideation-kit.zip, SHA-256:

`8befa754534ee6a1bb457b976b02790360d54f156192dd5393a4b39b4056b306`

Preserve its 11 original files byte-for-byte in `research/baselines/2026-12-09-ideation-kit/`. The [full original snapshot](../../research/baselines/2026-12-09-ideation-kit/) was committed in [daf15d0](https://github.com/sylin-org/LinqR/commit/daf15d0e16ca0b008d1cc09b1683ecc9545978ce). All 11 Git blob hashes match the archive. Do not confuse this synthesis with the original archive. The canonical root README, AGENTS and feasibility/design documents remain authoritative. Treat the snapshot's own AGENTS as historical proposal text, not instructions overriding the root mandate.

| Original archive path | Git blob SHA-1 |
| --- | --- |
| AGENTS.md | 50e737af980196ac1ce06c5384fa50692c589da1 |
| README.md | 3650cf1231fb59f8f9e01ed58c91d82d38c96452 |
| docs/INDEX.md | 3f17bb5b4ac5dbb234365b077dbb0d4440bbffae |
| docs/architecture/concolic-engine-and-ir.md | 3230b2ebb6fe9e918019a56bd089e858bfd7c2aa |
| docs/architecture/derive-and-macro-expansion.md | 7c1084425c59dcb874815c54ed628f7c8423bcd2 |
| docs/architecture/wire-codecs-and-security.md | 2542ff4935a3d5b8541decfff08d7fc4a077e726 |
| docs/design/operator-semantics.md | 06fd780df85bcd7a501f9bf5fe121b1f3b839095 |
| docs/design/semantic-density.md | cfcc6496cc4ec8587917fe83a9c52d3b483c67cd |
| docs/initial-feasibility.md | a13e4e8a93407e5acff7d280caf3356af6c8ecc1 |
| docs/strategy/emergent-capabilities.md | 8dafb8a0ed7882caf5b3362e23bc08bf91272846 |
| examples/linqr_spike.rs | 905c5f3a2b2e8b5d1adfdf1d92c9ed038b028903 |

## V2 — leading baseline

Archive: linqr-baseline-ideation-kit-v2.zip, SHA-256 `2af9da0b23e06ecd070b71dfdc776a79fdf29f651a919e7a7d8653037752c3d7`. The [full v2 snapshot](../../research/baselines/2026-12-09-ideation-kit-v2/) was committed in [a59a657](https://github.com/sylin-org/LinqR/commit/a59a657d280d91c5d2f7d4b27687a40c2165ba46); all 13 original blobs (182,503 bytes) were verified against the archive. V1 remains intact. V2's [master index](../../research/baselines/2026-12-09-ideation-kit-v2/docs/INDEX.md) links to its complete source and proposals.

New active guidance: [Vision](../../VISION.md), [semantic contract](semantic-contract.md), and [v2 verification notes](v2-verification.md). The v1 architecture and E1–E6 mapping below remain useful history and context; apply the v2 verification notes where the proposals differ. The v2 prototype is still an isolated, unexecuted research spike, not production code.

## Architectural candidate

The kit proposes a universal set-intent algebra rather than a literal LINQ transliteration. Its architecture deserves priority investigation:

- Generated Proxy, NullableProxy, PatchProxy and SCHEMA via Queryable, QueryableEnum and Projection derives; associated-type projection through LinqField rather than guessing types in the proc macro.
- Concolic multi-probe execution: native bool and enum proxy fields, scalar Val<T> handles, recorded comparison outcomes and multi-valued decision diagram (MDD) reduction. Nested ProbeFrames, deterministic probe budgets, call-site caches and active-field discovery are proposals. No arbitrary closure reflection.
- Typed, inspectable PlanIR with a flat index-addressed arena, deterministic FieldId ordering, usage/projection masks, mentions(), rewrite() and provider capability negotiation. Evaluate no_std + alloc boundaries and avoid premature commitment to specific arena capacities or crate topology.
- BoundQuery destination inference via From/Into and IntoFuture; Demand hints for all, keyed collection, first, exact-one, count, exists, cursor and continuous queries. Keep ordinary native collection/iterator conversions and explicit effect boundaries.
- Broad operator vocabulary including conditional filters, composite sorting, projections, aggregations, joins, subqueries and windows. Set-oriented writes are a separate high-risk future capability and require explicit mutation semantics and authorization.
- Portable plan codecs (JSON/BSON/querystring/binary), RawPlan -> QueryPolicy -> SchemaBinder, required server scope, and signed attenuable permits. Treat every untrusted plan as data; bound all decoding, validation and execution. Require an independently reviewed protocol and threat model before cryptographic permits are implemented or relied upon.
- Longer-term strategic experiments: contradiction/subsumption reasoning, inverse fixture synthesis, plan observers for CI and index suggestions, differential LiveSet, Arrow/Parquet, edge/no_std, MCP structured queries. These are horizons, not Phase-1 deliverables.

## E1–E6 research mapping

| Kit spike | Immediate decision/evidence | Existing charter |
| --- | --- | --- |
| E1 concolic MDD + Val | Reproduce supported expressions, falsify unsound capture, compare with explicit capture | F02 |
| E2 semantic surface/destinations | Stable Rust type inference, From/IntoFuture, demand semantics, native interoperability | F02/F03/F05 |
| E3 derives/LinqField | Associated-type resolution, nested types, nullable/readonly/internal boundaries, compile-fail diagnostics | F02 |
| E4 joins/subqueries/windows | Logical semantics, correlated scopes, null-safe joins, real-store conformance | F03/F04 |
| E5 arena/rewrite/capabilities | Canonical forms, exact masks, validation, safe partial pushdown and residual budgets | F03/F04 |
| E6 wire/permits | Bounded untrusted decode, schema binding, mandatory policy scope, threat model; advanced permits exploratory | F04 |

Preserve F01 upstream LINQ inventory/prior-art comparison and F05 ergonomic evaluation. Sequence small runnable counterexamples before crate construction. E4–E6 can be deferred if E1/E2 expose fundamental blockers.

## Source inspection and verification boundaries

The original 1,786-line standalone std Rust spike contains a hand-built Product proxy, expression arena, probe engine, SQL rendering, local evaluator, destination-specific materialization, projections, aggregates, plan rewrite and a set mutation demonstration. Its run_demo includes assertions for filtering/sorting, scalar destinations, CASE-style projection, aggregation and updates. The AsyncDb uses a slice and ReadyFuture, not a database. The spike was inspected, not compiled or executed in the review environment (rustc unavailable). It is not a proof of production derive generation, provider portability, no_std, or wire/permit security.

First reproduce with stable rustc after import:

```sh
rustc --edition 2021 research/baselines/2026-12-09-ideation-kit/examples/linqr_spike.rs -o linqr-spike
./linqr-spike
```

Record actual results, compiler version and platform. Never run an unreviewed spike against real data. Use throwaway local fixtures, and separate experiments from the untouched snapshot.

## Critical falsification tests

1. **Capture soundness:** Fn is not pure. Cell/RefCell, atomics, mutexes, globals, clocks, randomness, external functions and I/O can affect outcomes or cause repeated effects. Native bool reads are not intercepted merely by placing bool in a proxy. Validate active-field discovery and all supported truth tables, including irrelevant fields, short circuiting, enum matches, nested branches and captured values. Finite probes cannot certify arbitrary Rust functions; define a defensible supported subset and fail closed or use explicit capture when soundness cannot be established.
2. **Cache correctness:** track_caller location alone does not identify captured values, generic instantiations, closure behavior, schema revisions or probe results. Separate reusable shape from parameter binding. Test changed captured thresholds and branch conditions, multiple calls at one site, concurrent/reentrant capture, and bounded invalidation. Treat ~2 ns and other latency figures as unmeasured goals. Benchmark cold/warm capture, execution and memory independently.
3. **Destination demand:** the spike sets take = Some(1) for Option and bool, which can override an existing take(0). Preserve limits and offsets, exact counts after cardinality-changing operators, empty results, ordering, duplicate keys and explicit exact-one errors. Validate generated commands as well as local results. Count/exists shortcuts must be equivalent, not merely fast.
4. **Plan integrity:** prove deterministic canonicalization within a defined algebra; preserve evaluation/type semantics, safe field IDs, arena bounds, reentrancy, null behavior and scope. Field usage masks and projections must be recomputed or validated after rewrite and deserialization. No security filter may become residual; enforce mandatory scope separately.
5. **Real provider:** prove parameter binding and typed result decoding against a real SQLite store (or justified alternative), no I/O before explicit execution, no silent unbounded fallback, cancellation, and local/remote differential tests. Rendered SQL alone is not execution evidence.
6. **Adoption and Rust contracts:** prove owned/borrowed/single-pass/non-Clone collection bridges, method resolution, inference of destination types without premature commitment, async/fallible separation, and no hidden copying or buffering. Compare against standard collect() and explicit expression macro alternatives.

The kit's use of native Rust language constructs is exciting. It is precisely the sort of new approach the initial charter was intended to discover. Advance it by evidence rather than freezing its assumptions.
