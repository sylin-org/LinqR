# ADR 0017: Observe query execution with source-reported cardinalities

## Status

Accepted for watched rows from collections, SQLite, native asynchronous MongoDB cursors and live feeds.

## Context

A known input length does not predict how many rows a filter will return. A database cursor
can expose the size of a fetched batch while the full result count is unknown. A live source
can count the rows arriving during an execution even if its sender stays open indefinitely.

## Decision

Keep observation out of the plan. A source opens a run with its own `RunFacts`, emits results
in query order, and finishes with `Progress`. The shared dispatcher owns `on_start`, `on_each`
and `on_percent`. Run-local input and output counts have distinct meanings. An exact output
total takes precedence for percentages. Otherwise an observable input count and an exact input
total can supply a percentage. Unknown totals leave percentage callbacks dormant.

Keep scheduling in the source or caller. A collection watch runs synchronously and can yield
borrowed rows. Async sources return futures. Feed polling and native MongoDB cursors belong
in their adapters. Dropping a pending watch releases its upstream resource.

SQLite uses a dedicated reader on a blocking worker and a bounded channel to the awaiting task.
Its optional total comes from the same SQL statement as the cursor. The adapter adjusts the
window count for the final limit and offset before announcing it.

## Consequences

Reusing a plan opens a fresh run and rebinds its facts and callbacks. Callbacks already
invoked remain visible if a later row fails. Reaching 100 percent of the measured input can
precede the final projection, and an early window can finish before the input is exhausted.
A known empty run emits 0 at startup and 100 on successful completion.

The MongoDB exact-total option requires the server to process the result set before delivering
its first row. It uses one aggregation with a full-window count and an explicit restoring sort.
By default the cursor can start yielding its batches without that work. A feed keeps state
proportional to the plan, stops when its window is exhausted, and refuses sorts at execution
startup, including sorts in a detached plan.
