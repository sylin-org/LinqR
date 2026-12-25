# ADR 0018 Pull pages from one execution

> [Current API](../QUICKSHEET.md) · Start a traversal with `let mut cursor = table.rows();` and read a batch with `cursor.pull(n).await?`. [ADR 0046](0046-question-binding-run.md) covers cancellation.
>
> The decision below retains its original terminology.

## Status

Accepted for standard collections and the asynchronous SQLite and MongoDB handles.

## Context

Applications choose how many rows to display or process at a time. A driver may already
have retrieved several batches, and a query may impose its own result limit. Position and
percentage need consistent meanings across those cases.

## Decision

`.paging()` owns one traversal of a bound query. Each `.pull(n)` delivers up to the
requested number of remaining results, with `None` at exhaustion. The query's windows
apply to the entire traversal. A zero-sized request returns an error before opening or
advancing the source.

Reuse the startup facts and delivery counters from [ADR 0017](0017-observing-query-execution.md).
The pager increments delivered rows only when returning a page. Its percentage uses the
exact output total when available. An unknown total stays unknown at exhaustion. Dropping
an in-flight pull releases the reader and closes the traversal. The prior delivered count
remains available.

## Consequences

Collections resume the prepared scan and buffer at most a block of selected input between
pulls, in addition to buffers needed by sort stages. SQLite and MongoDB share their reader
implementations with watched execution. Driver prefetch has no effect on the pager's position.

Explicit total ordering makes page boundaries repeatable over equivalent data. Consistency
under concurrent database writes follows the source's cursor and read settings.
