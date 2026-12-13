# ADR 0047 — One checked binding per source

Accepted. Refines [ADR 0046](0046-question-binding-run.md).

## Context

Stacked checked sources needed separate walks to forward row scopes and collect
presentation rules. A borrowed guard could deny a query while remaining invisible
to JSON serialization. A narrowed permit could also repeat inherited checks.

## Decision

A checked source carries one base handle, prior column uses and one set of grants.
Binding a checked source extends that set. Each predicate and each column guard
retains its own identity through permit cloning and narrowing. Independently created
grants remain independent. A row-only scope keeps the native source error.

A dataset seals the first permit's predicates on the relation. Subsequent predicates
remain pending until the binding prepares a question or supplies a join leaf.
Joined shapes retain predicates on the shape they describe.

A compiled wire selection can narrow its implicit projection at binding. The bound
view owns both the actual output columns and their presenters. Explicit projections
are never silently narrowed. A formatter signals replacement explicitly, so a
numeric zero masked as text stays text.

## Consequences

Borrowed guards require a shareable context. Cloneable checked handles support
borrowed execution. Layering grants leaves one authorization error boundary.
Raw scalar rows still carry typed values. JSON callers use the view returned by
the same binding to apply presentation rules.
