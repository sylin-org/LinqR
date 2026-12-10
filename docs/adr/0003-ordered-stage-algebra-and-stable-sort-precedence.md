# ADR 0003: Ordered stage algebra and stable sort precedence

## Status

Accepted.

## Context

A SQL-shaped query struct has one `WHERE`, one `ORDER BY`, one `LIMIT`. A builder over it has to
decide what `take(2)` followed by a filter means, and the usual answer is to merge the filter into
`WHERE`, which silently changes the result. Iterator-style APIs have the opposite expectation:
each call transforms the stream produced by the previous one.

Ordering has the same problem. If a second `order_by` replaces the first, composing two query
fragments loses information; if it appends, the reading order contradicts the stream model, and a
separate `then_by` is needed.

## Decision

1. **A plan is an ordered list of `LogicalStage`s** (`Filter`, `Sort`, `Skip`, `Take`), applied in
   call order. The meaning is the stage-by-stage evaluator `eval_unfused_rows`.

2. **Lowering fuses stages into `QueryBlock`s without changing the meaning.** A filter joins the
   current block unless that block already has a window or a fallible sort key; a sort after a
   window opens a new block. `take(k).query(f)` is therefore two blocks, and a SQL provider
   renders the inner one as a derived table.

3. **`order_by` is a stable sort of the incoming stream.** `.order_by(a).order_by(b)` orders by
   `b` and breaks ties by `a`. Inside one block the new keys are placed before the existing ones.
   There is no `then_by`; a tuple lists keys primary first.

4. **Inherited order is made explicit.** Every windowed block, and the last block, carries its own
   keys followed by the keys of the blocks inside it. Engines need neither a stable sort nor an
   order-preserving subquery.

5. **Keys that cannot matter are dropped**: a repeated expression, and anything after the unique
   key. Fallible keys are kept so that an evaluation error is never optimized away.

## Consequences and evidence

- `skip(0)` is an identity and `take` / `skip` compose arithmetically inside a block
  (`fuses_take_then_skip_and_preserves_take_zero_cardinality` in `integration/tests/algebra.rs`).
- `take(2).query(f)` and `query(f).take(2)` return different rows and every engine agrees on
  both (`distinguishes_take_then_filter_from_filter_then_take_across_all_three_oracles`; the
  `MultiBlockStageBarrier` conformance capability).
- A fallible expression is not moved ahead of the filter that guards it
  (`checked_arithmetic_does_not_reorder_fallible_expression_ahead_of_guard`).
- The order law is checked on in-memory slices, SQLite and documents in
  `integration/tests/unified.rs`, and on random pipelines by both property tests.
- `Sort(a) -> Take(k) -> Sort(b)` lowers to an inner `ORDER BY a LIMIT k` and an outer
  `ORDER BY b, a`. The document provider maps blocks to pipeline stages one to one; the full
  ordering is redundant there but harmless.
- Cost: a pipeline with interleaved windows and filters becomes nested derived tables in SQL.
  That is the stated query, not an inefficiency LinqR introduced; nothing is re-ordered to hide it.
- Cost: sort tuples are limited to three keys today.
