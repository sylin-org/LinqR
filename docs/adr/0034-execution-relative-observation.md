# 0034. Complete questions and execution-relative observation

**Status** Accepted

## Context

A saved pipeline identifies a population. A terminal specifies what to ask of it. A row
fetch, existence check and checked sum over that population can have different costs,
results and observable errors. Inspecting a fetch cannot explain an aggregate.

Filesystem subscriptions had a separate initial-delivery switch. But an observation
always starts with zero previously delivered results. An existing match enters the
observed set in exactly the same way as a later match.

## Decision

1. A plan composes. A question closes a plan with a typed terminal. Execution and
   inspection consume the same question. Core owns the logical meaning, the storage
   rings choose a physical demand, and an adapter owns its engine's bindings and I/O.
   A detached question holds no source, cursor, previous answer or subscriber.
2. Keep three delivery forms. Immediate results, asynchronous results and successive
   arrivals feed the same observer. A cursor can be asynchronous and a stream can end.
   Preserve native Rust result and future types and the unobserved fast paths.
3. Every run starts with zero deliveries. A source supplies only the facts it knows
   at open. The observer owns counts, callbacks, progress and successful completion.
   No total is inferred from a silent source. A pushed-down scalar is one result.
   A failed or cancelled execution never reports successful completion.
4. A change is relative to that subscription. Keyed results start with an empty
   inventory. Initial matches are additions, a departure carries its last match and
   an unchanged row is silent. Subscribe before walking the filesystem. Reconcile
   through the same transition function after invalidations and recovery. This
   supersedes the initial delivery option in [ADR 0029](0029-canonical-predicates-and-filesystem-changes.md).
5. Scalar observation starts with no answer. The first successful answer, including
   zero, false or an absent value, is observable. Suppress consecutive equal answers.
   Distinguish a stream of rows from a stream of complete answers. Re-execution observes
   successive snapshots and can miss intermediate states. A source owns the trigger,
   ordering and continuity it offers. Stop reading when the consumer drops the stream.
6. Keep HTTP, SSE, rendering, business meaning, retry and client resumption outside
   the query engine. The application can render the first delivery and forward later
   deliveries from the same observation. No second initial read is necessary.

## Consequences

An empty collection finishes with no row deliveries. An idle feed waits. Neither
requires an initialization mode. A fresh subscriber gets its own first result.
There is no implicit guarantee of database change capture or cross-run consistency.
A progress observer sees every delivered row. Suppression applies only to a request
for changes. Provider compilation, parameter binding and scoped execution remain on
the ordinary terminal path.
