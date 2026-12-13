# ADR 0039 — Composition and observation

Accepted

## Context

An exact cursor count was computed before the final offset and limit. Both SQL
adapters adjusted it afterwards. This produced the expected integer on valid
inputs, but forced a checked predicate to inspect every candidate before a
bounded query could deliver its first row. A second class of failures appeared
when a projected measure became text before a downstream numeric operation or
a compound predicate lost its grouping inside a comparison.

## Decision

Preserve the value, the order of observable operations and the demand established
by [ADR 0038](0038-demand-and-completion.md) at every transformation.

* The input to a count for progress is the result of the query, including its
  windows. Relational compilation applies an outer count when the last block
  has a window. A driver reads that total directly. An empty cursor supplies
  zero when counting was requested. Pull size and batch size affect delivery.
* A sealed scope and a page share one row selector. Predicates on the last
  joined row enter the same stage sequence as other predicates. A literal
  `take(0)` cancels demand back to the previous sort or group, even across
  several physical blocks. Skipping a nonempty prefix still consumes it.
* Explicit capture observes operand order. An immutable local can carry the
  source witness of its initializer. Plain closure replay observes the truth
  table of native flags. If substitution makes their unknown order consequential,
  binding returns `AmbiguousFlagOrder`. The caller can express either order with
  `q!`. An independent output slot does not acquire a sibling's branch.
* SQL rendering groups compound Boolean operands. Document aggregates keep
  unsigned totals numeric through downstream expressions. SQLite represents
  unsigned totals above its integer range with fixed-width ordered digits and
  decodes them at the next numeric operation.
* A checked document selection feeding a fallible aggregate uses one ordered
  reduction over the referenced fields. Its window counters and accumulators
  advance on the same row. A completed window prevents later checks. Safe
  prefixes and ordinary field aggregates retain their native pipeline stages.

## Consequences

Computing an exact total can delay delivery. A progress observer cannot expand
the logical input or change the first error. Document reductions buffer candidate
fields on the server and are subject to the engine's aggregation memory limits.
A database may still read ahead physically.

[Core checks](../../core/linqr/tests/semantic_order.rs) cover local extraction,
slot independence and scoped paging. [Provider checks](../../integration/tests/algebra/composed.rs)
exercise the same saved plans with real driver bindings, using Rust truth tables
and known group totals as independent expectations.
