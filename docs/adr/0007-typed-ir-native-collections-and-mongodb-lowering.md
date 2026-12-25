# ADR 0007: Typed expression nodes, standard collections as sources, and MongoDB lowering

> [Current API](../QUICKSHEET.md) · Bind a saved sequence with `plan.on(&rows)` and a saved question with `rows.ask(&question)?`.
>
> The decision below retains its original terminology.

## Status

Accepted.

## Context

Three pressures met in the same code.

A driver has to know the type of an expression: whether a sort key is an enum that must be
ranked by declaration position, and whether a comparison operand can be null. With an untyped
node list each compiler would derive that by inspecting the subtree, and a third compiler would
make a third copy of the rule.

In-memory execution cloned the whole input and every surviving row, and accepted only slices and
`Vec`. That is the wrong cost model for the place most queries run, and it kept non-`Clone` data
out.

MongoDB is the first engine whose native semantics disagree with the contract in several places
at once: `$sort` takes paths only and is not stable, `$expr` orders null below every number,
strings are reinterpreted as paths, and integer operators change type.

## Decision

1. **Typed nodes.** `PlanArena` and `PhysicalTemplate` store `TypedNode { ty, op }`. `ValueType`
   is a kind (`Bool`, `I64`, `U64`, `Str`, `Enum(EnumMeta)`, `List`, `Null`) and a nullability
   flag, computed once at interning from the schema, the parameter kinds and the operand types.
   Drivers read `PhysicalTemplate::ty(id)`; no compiler inspects a subtree.

2. **A sound fast path for sort keys and projections.** A closure is run once per static state
   as before, but when every run makes no comparison and returns identical column expressions the
   decision diagram is skipped. A single run was rejected: `|p| if p.featured { p.price } else {
   p.id }` returns a column handle on both branches and records nothing, so one run cannot tell
   it from `|p| p.price`. The remaining cost is removed elsewhere: column handles come from a
   table indexed by field instead of the hash map, the arena is moved into the probe driver
   instead of cloned, and results are compared without allocating.

3. **Collections are sources; borrowing is the default.** A borrowed collection yields `&T`
   items and an owned one (`.into_source()`) yields `T`. One interpreter, `eval_unfused_items`,
   filters, sorts and windows either by move. Destinations decide the rest: `Vec<&T>` and its
   relatives take the references, `Vec<T>` from a borrowed source copies each surviving row once,
   `Vec<T>` from an owned source moves. `.into_source()` is a named method because `vec.query(..)`
   already means "by reference" and must leave the collection usable. Each source declares the
   `OrderState` of its iteration order. `.apply(&plan)` runs a detached `Plan<T>` on any source.

4. **MongoDB lowering laws.**
   - Sort keys that are plain non-enum columns are sorted directly; enum and computed keys go
     through `$addFields`, `$sort`, `$unset`.
   - Every `$sort` ends with the established order and `_id`; an unsorted window sorts by `_id`.
   - Predicates prefer query operators. Inside `$expr`, each nullable comparison operand is
     guarded with `{$gt: [x, null]}`, and parameters and constants are wrapped in `$literal`.
   - A prefix is bound as an anchored, escaped regular expression at bind time, so the cached
     artifact holds no value.
   - Values BSON cannot carry (`u64` above `i64::MAX`, a NUL in a regular expression) are
     `DataDomainError`s at bind or at `to_document`.

5. **Two tiers of MongoDB tests.** Compiler tests need no server. Live tests find one through
   `LINQR_TEST_MONGODB_URI` or `127.0.0.1:27017`, print `SKIPPED` and pass without one, and an
   ignored test fails without one so that CI can require it.

## Consequences

- Evidence, types: `every_expression_node_carries_its_type` in
  `core/linqr/tests/collections.rs`; `LexicalEnumSortDriver` now sabotages node types and is
  still caught on all three providers.
- Evidence, fast path: `the_sort_fast_path_does_not_change_what_a_branching_closure_means`.
  Capture of a three-key `order_by` closure: about 6 µs before, 1.05 to 1.4 µs after across
  six runs. A literal single run measured 1.4 µs before the per-run costs were removed, so
  the 0.8 µs once measured for one run is not reached; the remaining cost is one proxy build
  and call per static state (twelve for the fixture entity).
- Evidence, collections: `core/linqr/tests/collections.rs`. Borrowed outputs point into the
  source; an owned source hands back the original heap buffers; no entity `Clone` impl is ever
  called (see [ADR 0008](0008-one-derive-entity-declaration.md)).
- Evidence, MongoDB: `adapters/linqr-mongodb/tests/compiler.rs` (12 offline tests) and
  `adapters/linqr-mongodb/tests/live.rs` against `mongod` 9.0.2: all 13 capabilities verified, all
  five mutants caught, scope isolation, and one test that pins each raw server behaviour the
  laws depend on. Both property tests include the live server as an oracle.
- Cost: `FromRow` and `ColumnType` are `'static`, which moving a row out of an owned source
  requires.
- Cost: in-memory queries run their stages when the iterator is created; only projection and
  cloning are lazy.
- Cost: the MongoDB handles block the calling thread (roadmap item 1).
- Gap: MongoDB does not report integer overflow, and only one server version and topology has
  been tested. See the roadmap's verification gaps.
