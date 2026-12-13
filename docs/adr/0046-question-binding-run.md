# ADR 0046 — Questions, bindings and runs

Accepted. Refines ADR 0044 and supersedes the interrupted-pull decision in ADR 0018.

## Context

An audit could explain a scan while executing a filtered search. A second guard
could interpret a mandatory filter as caller input. A cancelled wait could discard
a traversal and appear to reach its end. Each case lost information across an
ownership boundary.

## Decision

1. A question owns its complete source-independent meaning. An audit appends the
   violation filter once. A seek retains its prepared shape or preparation failure.
   Inspection refuses the same invalid request. Guards inspect the caller's fields
   and any keys established before preparation failed.
2. A binding owns restrictions. Authorize each caller operation against the
   applicable grants before merging mandatory filters into execution. Preserve
   distinct grants, apply a repeated grant once and retain all presentation
   constraints. A compiled wire operation carries its permit through binding.
3. A run starts on synchronous execution or first poll. The traversal owns opening,
   the cursor and undelivered items. A pending wait borrows that state. Dropping
   the traversal cancels it. Only clean exhaustion can yield an empty result.

## Consequences

Adapters retain pending cursor work, including late errors. A cancelled batch
can hold up to its requested size until delivery or drop. Row and page consumers
share one typed error contract. A pending asynchronous open requires an asynchronous
resume. SQLite reports each evaluation failure once, even on the first row of a
refill. Exact totals confer no additional isolation guarantees.
