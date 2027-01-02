# ADR 0064 — Pull traversal and resumable pages

Accepted during Prelude. Refines [ADR 0062](0062-awaiting-and-refining-bound-queries.md).

## Context

A feed needs backpressure and cancellation across reads. A list UI needs to close
the connection between requests. Using “page” for both obscured the cost of a
read and whether it could resume. KoR and other consumers need the same decisions
for collections, database handles and permitted queries.

## Decision

Use `stream()` for single items or variable pulls and `chunks(n)?` for fixed
batches. Both retain a traversal with the existing cancellation and monitoring
rules. Neither adds an executor or a stream dependency. Direct source chunking
is opt-in by execution family to avoid shadowing native slice methods.
Group membership `g.rows()` and analytic frame bounds keep their meanings.

`page(size)` on a plan or rule saves a question. The complete plan, including
any prefix, supplies the unique order. On a bound query use `run()` or await
the request. A request has one position. Bound calls enforce this in the
type and detached questions report conflicting positions during preparation.
Typed optional tokens permit direct handoff from `page.next`. Bare `None`
cannot infer a token type, so omit `after` for the first request.

Both cursor and numbered positions use the same completed sort, guard checks
and one extra row. A one-based jump checks the offset and lookahead before
reading. It can be expensive for deep pages but yields an ordinary continuation
token. Prior windows remain invalid. An implicitly appended entity key still
requires access even if the output projection hides it. A grouped result
must establish uniqueness in its own domain.

`with_total()` changes the result type and preserves the input before the
cursor or offset. In memory, both passes share the same rows. SQL and document
adapters use their existing count and row operations sequentially. A cloneable
async handle can issue both. Only a source that pins a common snapshot can
promise atomicity. A single window aggregate alone would lose the total on
an empty page. No implicit transaction is opened. The extra row alone decides
whether the caller can resume.

## Consequences

Remove the old traversal names together during Prelude. Keep the wire field
and token encoding stable. The [migration table](../ROADMAP.md#prelude-migration-for-043)
records each source change. A host may choose transaction isolation and token
transport without implementing another paging algorithm.
