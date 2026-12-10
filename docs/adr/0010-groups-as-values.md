# ADR 0010: A group is a value

## Status

Accepted. Implemented for in-memory sources; the plan-level stage and adapter support are on the
roadmap.

## Context

The vision names four things a query says: which rows, in what order, how many, which fields.
Grouping, aggregates and joins were neither included nor excluded.

The first design drafted for them restricted grouping to aggregate rows, on the ground that a
database cannot return groups of rows. That reasoning put an adapter's limits into the core,
which [ADR 0009](0009-core-and-adapters.md) rules out, and it was also wrong on the facts: a
document engine returns grouped documents natively, and a relational adapter can fetch rows
ordered by key and shape them without reading anything the result does not contain. The core's
job is to give an intent one meaning. Whether an engine can carry it out is for the adapter to
translate or refuse.

.NET LINQ was reviewed as prior art. Its operator vocabulary is kept. Three of its behaviors are
not: a provider discovering at run time that it cannot translate a grouping; `Sum` of nothing
being 0 while `Max` of nothing throws; and building every group in full when only a count is
wanted, which later versions patched with separate operators (`CountBy`, `AggregateBy`).

## Decision

1. **Grouping, aggregates and joins are in scope.** They are set intent. Object graphs with
   identity, lazy loading or back-references remain out of scope: a nested result is a value.

2. **A group is a key and its members.** Everything built from a group is a fold over its
   members. `count`, `sum`, `min` and `max` are folds; keeping the members is one more. There is
   no rule that a grouping must be followed by an aggregate.

3. **The shape asked for decides what is built.** A destination that holds members receives
   them. A projection that asks only for aggregates never builds a member list. This is a
   property of the plan's shape, not a separate operator.

4. **Order is defined.** Groups appear in the order their key first appears in the stream.
   Members keep the stream's order. Stages written before the grouping run before it.

5. **Keys are compared by the engine's rules.** A key is one column value or a tuple; `None` is a
   key like any other; an enum compares by declaration position. A key type needs no `Eq`,
   `Hash` or `Ord` unless the chosen destination container requires one.

6. **Aggregates have one meaning for empties and nulls.** Null values are skipped. `sum` of
   nothing is 0. `min` and `max` of nothing are `None`. Overflow is an error.

7. **Deferred, then whole.** Nothing runs until a result is asked for. Grouping then reads its
   entire input, as a sort does.

8. **Grouped results are read-only.** `Groups` exposes keys and members and no way to change
   them; from a borrowed source the members are shared references. A standard container the
   caller asks for is the caller's own value.

9. **Navigation uses what Rust already has.** A group's members are a slice. A key with no group
   yields an empty slice. Members that are references are a query source, so a group is queried
   like any collection.

10. **Capability is declared, not discovered.** An adapter that cannot run a grouping does not
    offer it. Today that is every adapter, enforced at compile time.

## Consequences

- Evidence: `core/linqr/tests/grouping.rs` (order, navigation, destinations, bare enum and
  `Option` and tuple and computed keys, aggregates over nulls and empties, members with and
  without aggregates, both frontends, overflow) and the README's grouping example, which is a
  doctest. `adapters/linqr-sqlite/tests/ui/group_by_is_in_memory_only.rs` records that a provider
  handle has no `group_by`.
- A grouped query is not yet a `Plan` stage. It cannot be detached, compared or applied to
  another source, and it has no conformance capability or property-test coverage. Until it does,
  the "verified three ways" rule is not met and grouping is an in-memory feature only.
- No stage can follow a group projection, a projection cannot query a group's members, and
  `g.rows()` may appear once in a projection.
- The closure given to a grouped `.select` is builder code that runs once. It is the same in
  both frontends; the key and the aggregate expressions inside it take either.
- From a borrowed source, members are references. Owned members require an owned source
  (`.into_source()`).
- Cost: a key is evaluated to scalars for every row and hashed in that form.
- Joins are decided in principle only. Their semantics need their own record before they are
  built. [ADR 0015](0015-deferred-inner-joins.md) records the inner-join decision.
