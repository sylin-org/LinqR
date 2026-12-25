# ADR 0047 — One checked binding per source

> [Current API](../QUICKSHEET.md) · Use `source.ask(&question)?` for a synchronous answer and `source.ask(&question).await?` for an asynchronous one. See the [console example](../wiki/Build-a-query-language.md) for wire requests.
>
> The decision below retains its original terminology.

Accepted. Refines [ADR 0046](0046-question-binding-run.md).

## Context

Stacked checked sources needed separate walks to forward row scopes and collect
presentation rules. A borrowed guard could deny a query while remaining invisible
to JSON serialization. A narrowed permit could also repeat inherited checks.

## Decision

A checked boundary source (`Restricted<'g, S>`) carries one scoped handle,
the identities of its applied predicates and one flat set of column rules.
Attaching `.permit(&permit)` or `.guarded(&guard, &ctx)`
is available only on base single-entity sources (`ScopeExt`) and on `Restricted`
itself. Each predicate and each column guard retains its own identity through permit
cloning and narrowing. Independently created grants remain independent. A row-only
scope (`Scoped`) keeps the native source error and composes freely across joins and
semi-joins.

Attaching a permit to a base source seals its row predicate through
`ScopeExt::scoped_filter`. Each additional distinct predicate narrows that
handle through `NarrowScope` at binding. A pending filter on the caller's plan
would make source totals and observed input counts depend on attachment order.
The source owns those facts and all mandatory predicates. The binding checks
the original question and forwards it unchanged.

A compiled wire selection narrows its implicit projection at binding. The bound
selection owns both the actual output columns and their presenters, and supports
ordinary `.await` (`IntoFuture`) alongside `.run()`. Explicit projections are never
silently narrowed. A formatter signals replacement explicitly, so a numeric zero
masked as text stays text.

## Consequences

Borrowed guards require a `Sync` context. Cloneable checked handles support
borrowed execution. Layering grants leaves one authorization error boundary at
the base single-entity source, while core query combinators and `linqr-store`
remain free of column-governance hooks.
