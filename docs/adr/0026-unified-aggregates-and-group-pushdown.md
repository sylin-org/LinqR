# ADR 0026: Unified aggregates and server-side group pushdown

> [Current API](../QUICKSHEET.md) · Use `rows.aggregate(|r| (r.count(), r.points.sum()))?` for a summary or `rows.group_by(|r| r.team).select(|g| (g.key(), g.points.sum())).all()?` for totals by team.
>
> The decision below retains its original terminology.

## Status

Accepted.

## Context

[ADR 0010](0010-groups-as-values.md) defined grouping and aggregate semantics over in-memory
collections (`MemSource`), while [ADR 0016](0016-checked-sum-execution.md) and Epic 03 introduced
two separate execution contracts — `SumSource` (`TerminalDemand::Sum`) and `SummarySource`
(`TerminalDemand::Summary`) — for single-measure checked sums and fixed `(count, sum)` pairs on
databases and streams.

Under our pre-1.0 reductive architecture ([VISION.md](../../VISION.md#principles)), keeping
`SumSource`, `SummarySource`, in-memory `min` / `max` / `avg`, and `MemSource`-only `Grouped<S, K>`
as parallel mechanisms leaves unnecessary seams:

1. Whole-query `sum`, `min`, `max`, `avg`, and multi-measure `aggregate` are all keyless
   (`keys = []`) instances of the same aggregate fold.
2. `group_by(keys).select(|g| ..)` over portable aggregate slots (`g.key()`, `g.count()`, `g.points.sum()`,
   `g.points.min()`, `g.points.max()`, `g.points.avg()`) is a stage transition in the query pipeline: pre-group
   stages filter and window the input entity `T`, the group fold partitions surviving rows by `keys`
   into projected aggregate rows `Out`, and post-group stages (`.query(..)` / `HAVING`,
   `.order_by(..)`, `.skip(..)`, `.take(..)`, `.select(..)`) and terminals (`.await`, `.count()`,
   `.exists()`, `.watch()`, `.paging()`) operate on those grouped rows.
3. Only member-retaining projections (`g.rows()`, or collecting directly into `Groups<K, &T>` /
   `HashMap<K, Vec<&T>>`) require in-memory item ownership or borrowing (`MemSource`).

## Decision

1. **Ablate `SumSource` and `SummarySource` into `AggregateSource`.**
   - Define `AggregateOp` (`Count`, `Sum { expr, total }`, `Min { expr }`, `Max { expr }`,
     `Avg { expr }`) and `GroupSlot` (`Key(usize)` or `Aggregate(AggregateOp)`) in `linqr::ir`.
   - Replace `SumSource` and `SummarySource` (and `TerminalDemand::Sum` / `TerminalDemand::Summary`)
     with a single `AggregateSource` trait (`TerminalDemand::Aggregate(Vec<AggregateOp>)`)
     supporting `.sum(..)`, `.min(..)`, `.max(..)`, `.avg(..)`, and arbitrary tuple
     `.aggregate(|g| ..)` across `Vec`, slices, `Scoped<S>`, `Feed`, `AsyncSqliteDb`,
     `MongoCollection`, `AsyncMongoCollection`, and `JsonDocStore`, while preserving `MemSource`'s
     direct register-level `SumRead` fast path for single-field sums.

2. **Promote portable `group_by(..).select(..)` into `LogicalPlan` and `PhysicalTemplate`.**
   - Add `LogicalStage::Group(GroupSpec)` and `ExprNode::GroupSlot(u16, ValueType)` in `linqr::ir`.
   - When `.group_by(key_fn).select(|g| ..)` uses only portable slots (`Key`, `Count`, `Sum`,
     `Min`, `Max`, `Avg`, including nested tuples through recursive tuple `FromRow`), it produces
     an ordinary `Plan<T, Out, Projected>` (from `Plan<T>`) or `Query<S, Out, (), Projected>` (from
     any `S: LinqSource`).
   - Subsequent `.query(..)`, `.order_by(..)`, `.skip(..)`, `.take(..)`, `.select(..)`, `.then(..)`,
     and terminals substitute `Out` field references onto `ExprNode::GroupSlot` via the existing
     `import_mapped` mechanism — requiring no new source trait for grouped queries.
   - Member-keeping shapes (`g.rows()` and `Groups<K, I>` container conversions) remain statically
     available on `S: MemSource` via type-level `PortableKind` vs `RowsKind` dispatch, and are
     absent on remote handles at compile time.

3. **Honest costs and semantic parity across all engines.**
   - No database adapter silently pulls ungrouped rows to the client to group in memory.
   - `Feed` streams whole-query `count`, `sum`, `min`, `max`, `avg`, and multi-measure `aggregate`
     in $O(1)$ memory, and refuses buffering `group_by` with `FeedError::UnsupportedGroup` before
     polling upstream (matching `UnsupportedSort`).
   - Group order follows `OrderState`: grouping an ordered in-memory `TotalOrder` sequence keeps
     first-appearance order; grouping an `UnorderedBag` table or collection produces
     `OrderState::UnorderedBag` until an explicit post-group `.order_by(..)` orders the result.
   - Nulls are skipped by `sum`, `min`, `max`, and `avg`; `None` is a valid group key equal to
     `None`; empty or all-null populations yield `0` for `count` / `sum` and `None` for
     `min` / `max` / `avg`.
   - Unit-enum `min` and `max` compare by declaration position (using rank expressions in SQL and
     MongoDB, never stored variant names). Byte-string `min` and `max` compare byte-wise (refused
     on MongoDB where BSON Binary compares length first).
   - `linqr-guard` treats `GroupSpec::keys` as `ColumnUsage::Sort` (preventing equivalence-class
     partitioning on restricted columns without sort clearance) and output slots as
     `ColumnUsage::Project` when rows are demanded.

## Consequences

- `SumSource`, `SummarySource`, `TerminalDemand::Sum`, and `TerminalDemand::Summary` are removed
  in favor of `AggregateSource` and `TerminalDemand::Aggregate`.
- Grouped projections can be saved as detached `Plan<T, Out, Projected>` values, inspected with
  `describe()`, checked by `Guard<Ctx>`, compiled to SQLite and PostgreSQL SQL via
  `linqr-relational` / `linqr-sqlx`, and executed server-side on SQLite and MongoDB.
- `linqr-conformance` certifies both whole-query extremes/averages and multi-stage `GROUP BY`
  pipelines (with post-group filtering, sorting, and windows) against sabotage mutants.
