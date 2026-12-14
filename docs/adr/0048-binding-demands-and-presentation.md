# ADR 0048 — Boundary governance, demand retention and presentation

Accepted. Refines [ADR 0047](0047-flat-bindings.md).

## Context

Threading column governance through intermediate query combinators, joins, and
physical storage lowering scattered provenance tracking across core and storage
tiers while leaving projection remapping and post-relationship pipelines split
across representations. Row visibility is a relational algebra concern; column
usage rules and scalar veiling are external boundary concerns.

## Decision

1. `ScopeExt` identifies a base source. Each implementation supplies one way
   to seal a row predicate, `scoped_filter`. Its scoped handle implements
   `NarrowScope` for additional predicates. A failed capture remains a failed
   filter, even if no stage was emitted. Joins and semi-joins compose these
   scoped sources independently. Only the base source can create a checked
   binding. Execution family alone cannot establish that a source is a base.
2. `linqr::guard` supplies `PermitSourceExt`. Its `scoped_permit` method applies
   only the row scope for trusted relational composition. Its `permit` method
   creates a single-entity binding with the row scope and column rules.
   All applicable grants validate distinct column uses before any `on_access`
   callback fires. A denial takes precedence over a cursor decoding error.
3. A logical cursor window retains its effective ordering expressions as
   required keys. The field mask includes them independently of sort stages.
   Composition imports completed stages, cursor keys and projections before
   transferring a later capture error. This preserves column checks on the
   captured prefix without allowing execution of a refused plan.
   The terminal supplies the final projection, so a count checks cursor keys
   without requiring every field of the entity.
4. `BoundSelection` owns execution through `.run()` and `.await` and applies
   `Columns::projected()` when encoding JSON. `ColumnUsage::Explain` controls
   diagnostic rendering.
5. Terminals describe their inspection demand in core. An audit uses `Fetch::All`
   on the violation plan. Storage inspects the same demand as other row reads.
   Index advice consumes a filter directly.

## Consequences

Disabling `feature = "guard"` removes all column-governance types and checks
from `linqr`, while `linqr-store` never depends on `linqr::guard`. Multi-relation
joins compose row scopes per input occurrence without cross-input column leakage.
A compiled wire selection can bind to different base or restricted sources
without decoupling execution from presentation.
