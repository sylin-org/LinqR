# ADR 0044 — What a saved question owns

> [Current API](../QUICKSHEET.md) · Ask a saved question with `tickets.ask(&count)?` or `table.ask(&count).await?`. [ADR 0046](0046-question-binding-run.md) describes which state belongs to the run.
>
> The decision below retains its original terminology.

Accepted

## Context

A page of results makes the boundaries easy to see. The order, cursor and
page size determine a query. A caller can save it and execute it twice, with
different permissions, different data and a different number of matching rows.
When each combination of source and terminal prepares that page independently,
inspection, authorization and execution can disagree about which keys it reads.

## Decision

Assign each decision to the earliest owner that has all the facts it needs.

1. **Logical intent belongs to the question.** Core prepares the seek predicate,
   complete order, projected keys and lookahead window once. The terminal keeps
   only the layout needed to decode the result, or a deferred preparation error.
   It takes no connection and performs no reads. A different cursor identifies
   a different question.
2. **A source binding belongs to `Exec`.** It pairs the question with the source
   and optional observer. Each guarded invocation checks the actual prepared
   columns and applies its mandatory scope ahead of user stages. A join source
   explicitly implements `PermittedJoinSource` to carry this capability through
   its inputs. Wire compilation that accepts a permit produces a question scoped
   to that permit.
3. **Physical work belongs to storage and the adapter.** A table, relationship
   or join supplies its own lowering. `Dataset` prepares the request once with
   bounds, arguments, relation names and the request for an exact total.
   Only a value-free template is a cache key. An adapter chooses how to execute it.
4. **Observed facts belong to the run.** A reader owns its position, observed
   total, cancellation and pending work. On SQLite the connection owns the
   worker. A waiting request owns its payload until admitted. Dropping a
   waiting reader can release that payload while the worker serves another reader.

## Consequences

A synchronous terminal can run on both ready families through `QuestionSync`.
The shared future calls it on the first poll. Only a source with genuinely
asynchronous work needs a separate implementation.

Guarded seek failures use the ordinary `GuardedError<SeekError<E>>` wrapper.
A wire request with `page: true` or a cursor compiles under `permit.answers(limits)`.
The source answers the question with `WireResponse::Page`. Cursor keys are omitted from
the visible JSON rows. Cursor tokens encode key values, so those values must
be suitable for disclosure to the recipient.

The [local checks](../VERIFICATION.md#local-checks-for-reusable-questions)
exercise these decisions through a synchronous test terminal, a saved question
under different permits, wire paging, and a stalled SQLite reader.
