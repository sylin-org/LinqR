# ADR 0038 - Row demand and completion

Accepted

## Context

A finite query and a feed can ask the same question. The first match settles existence
even when the source cannot report how many rows remain. Requiring all earlier filters
to finish made existence depend on a later division by zero. On a scoped collection
the outcome could even change at the end of a 64-row batch.

This decision supersedes the requirement in ADR 0037 to finish checking an entire
filter population before observing the next filter. The capture and binding decisions stand.

## Decision

Keep intent on the reusable plan. Give each execution its own position, window counters,
accumulators and observations. Capture needs no source rows. Decide when to stop from
the question and the rows consumed so far. Cardinality metadata is optional.

* Between materialization boundaries, apply predicates in order on the current row.
  The first error reached on a demanded row ends the run. An already decisive answer
  cannot be invalidated by work on later rows. An unordered source supplies no tie breaker.
* `exists` and `first` need one qualifying row. `at_least(n)` needs at most `n` and
  `is_unique` needs at most two. A negative existence decision requires exhaustion.
  A zero-sized selection requests no rows from its current segment. Capture errors
  still surface before reading the source.
* A sort consumes its input to order it. A group consumes its members before making
  the group available. A bound after a barrier applies to its output. A bound before
  it limits its input. A predicate that fails on a demanded row cannot be discarded
  because a later predicate would have rejected that row.
* A running answer reflects arrivals so far. A final sum needs completion, which can
  be a closed source or a filled window. Silence, a batch boundary and an unknown
  count establish none of those facts.
* `on_start` receives an opening snapshot. A cursor can publish an exact selected
  total later without extra I/O. Observers and pagers use the existing position.
  A batch size, an estimate and the number delivered so far cannot supply this total.

## Consequences

One row selector advances windows for native blocks, arrivals, group rows and
interpreted document predicates. Infallible native tests can compute masks ahead of
the consumer. A fallible predicate or a source that checks rows while yielding them
must let the consumer stop first. The database compiler preserves short-circuit
order and limits at the server. Full-input fences belong at materialization boundaries.

The unfused reference evaluates individual rows independently. The short sequence
suite computes existence from a one-row demand, separately from the expected full
result. Conformance reverses an ordered pair to place the same fault on opposite
sides of a decisive match.
