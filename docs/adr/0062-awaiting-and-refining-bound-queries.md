# ADR 0062 — Awaiting and refining bound queries

Accepted. Refines [ADR 0046](0046-question-binding-run.md) and
[ADR 0061](0061-reusing-bound-selections.md).

## Context

A host lets an author choose a source configuration before or after composing
a query. Rebuilding a query from its parts loses the delivery policy and
cannot reach a source inside a restricted handle. A separate wrapper for
collection would also have to forward each query operator.

## Decision

Materialization requires an explicit terminal or a direct await on a bound
query whose `all()` answer implements `IntoFuture`. The latter delegates to
`self.all().into_future()` and preserves its output and future types, including
reports and errors. Synchronous answers remain synchronous. Detached plans,
rules and questions have no source and cannot be awaited.

On `Query<S, Out, Mode, S, D>`, expose the stored handle by shared reference.
A source can implement `Refine<C>` to accept a choice and return the same
handle type. The source must preserve every existing restriction. Refinement
consumes the handle, leaves stages and delivery intact and performs no I/O.
Owned and one-shot guarded handles forward the choice to the inner source
while retaining the permit and column checks.

## Consequences

The existing execution boundary controls first poll, cancellation, decoding
and observation. Direct await can collect an entire answer. Use `rows()` for
incremental consumption. Cloning and refinement confer no shared snapshot.

Only the source implementation interprets a choice. An arbitrary replacement
callback could ignore a sealed input, even when returning the same type.
Borrowed reusable handles cannot move the inner handle out of a shared
reference. Configure them before borrowing. A deferred input graph has no
single handle to refine.
