# 0033. Thin capture adapters and checked output placement

**Status** Accepted

## Context

A plain comparison of two absent fields excluded the row. The equivalent `q!`
comparison included it. Each provider could pass a cross-provider check while
executing the same incorrect plan. The direct and scoped capture paths also
constructed comparisons independently.

Ordering exposed a second failure. With values `[i64::MAX, -1]`, ascending
order, `take(1)` and a final projection of `n + 1`, a database could evaluate
the addition on a discarded row. The result depended on the optimizer's choice
of scan. [ADR 0032](0032-semantic-authority.md) assigns each rule an owner.
This decision applies that division to construction and execution.

## Decision

- **Capture supplies operands.** Plain closures discover control flow by probing.
  `q!` resolves syntax and types. `#[queries]` can resolve direct fields or fall
  back to the closure. All use the typed operations in
  [`expression`](../../core/linqr/src/expression.rs). A literal uses
  `ColumnType::to_scalar`. We removed the parallel `EqSem` protocol and the
  per-type implementations that repeated scalar encoding.
- **Core chooses meaning.** `PlanArena::compare` derives equality from the
  operands' nullability and handles a null literal on either side. Its Boolean
  constructors preserve reachable errors. Arithmetic keeps operand order.
  Direct integer filters can run without an arena and use the shared comparison
  constructor when composed into a larger tree.
- **The relational compiler places checked output.** It renders the input block
  with its order and window before computing a fallible final projection. The
  exact total is measured on the input side. Fetch evaluates delivered rows,
  count checks every selected row, and existence checks the first selected row.
  A prior checked stage retains its own evaluation requirements. The same block
  renderer serves rows and scalars.
- **Physical representation belongs to the engine.** PostgreSQL chooses a
  `BIGINT` operator before computing a logical `i64` result on narrow fields.
  Managed SQLite transports floats in membership lists as integer bit patterns
  and decodes them before comparison. Caller-owned SQLite has no guaranteed
  decoder and refuses the operation. Managed fixture creation quotes columns
  and refuses nullable keys that could acquire generated IDs.
- **The reader owns its worker from creation.** The SQLx reader holds the
  PostgreSQL task through startup and shutdown. Dropping a pending operation
  invokes the same cancellation path as dropping an open reader.

## Consequences

A new scalar uses its column encoding for equality. Ordering and arithmetic
require the corresponding type capability. An alternate Rust literal can supply
an `Operand` conversion. There is no provider-specific comparison hook in core.
The hidden extension traits live in `linqr::expression`.

[Reference cases](../../integration/tests/algebra/observable.rs) derive expected
values and failures from Rust. [Certification](../../storage/linqr-conformance/src/lib.rs)
also runs a deliberately broken adapter that evaluates a discarded projection.
Live tests cover planner choices, exact totals and cancellation while the only
pool connection is held. The [adapter guide](../ADAPTERS.md#acceptance-conditions-for-a-capability)
defines the evidence expected from other engines.
