# Roadmap

Engineering items for the next phase, in two tracks. Each one comes from a measurement or a
workaround in the current code. Nothing here is implemented.

The core track is the project's progress. The adapter track is optional breadth, and a source of
findings for the core.

## Core

### 1. Column types

Integer widths, floats, `char`, byte strings, instants, calendar days and UUIDs exist
([ADR 0011](adr/0011-column-types.md)). Remaining:

- **A way for a conversion to fail.** `ColumnType::to_scalar` cannot refuse a value. A type whose
  values do not all have an exact stored form needs that first: `std::time::Duration` and
  `SystemTime` (nanoseconds, a wider range), and the date-time types of `chrono` and `time`.
- **Crate features.** Optional, off by default: `uuid`, `chrono`, `time`, mapping those crates'
  types onto the kinds the core already defines. A separate crate cannot do this, because of
  the orphan rule.
- **Decimals**, through a feature only: they need real arithmetic.
- **List fields** (`Vec<T>`, sets) with `len`, `contains`, `any` and `all`.
- **Float arithmetic**, and arithmetic on integers other than `i64`.
- **Decoding errors.** A stored value out of range for its Rust type panics in `from_scalar`; it
  should be an error.
- **Property tests** over the newer types.

Done when: each new type has a capability with a mutant that fails it.

### 2. An asynchronous execution seam

`Executor` is synchronous and the futures a handle returns are already complete. A networked
adapter therefore blocks the calling thread for the round trip. Give the contract an
asynchronous `fetch`.

Done when: an adapter can await its engine without blocking a runtime thread, and existing
handles are unchanged for callers.

### 3. Grouping, aggregates and joins

In scope ([ADR 0010](adr/0010-groups-as-values.md)). Grouping exists for in-memory sources.
Remaining, in order:

- Grouping as a `Plan` stage with a physical template, so a grouped plan is a detached value and
  adapters can translate or refuse it through conformance capabilities.
- Stages after a group projection: a filter on aggregate rows, ordering, windows.
- Queries over a group's members inside a projection (`g.rows().order_by(..).take(3)`).
- Whole-query aggregates as terminals (`.sum(..)`, `.min(..)`, `.max(..)`, `.avg(..)`).
- `distinct`.
- `any` / `all` against another source, then `join`, `left_join` and a group join returning
  `(A, Vec<B>)`, each with a mandatory scope applied to both sides before the join.

### 4. Expressions

- Text: `contains`, `ends_with`, case-insensitive comparison.
- Ordered comparison on `Option` columns in the frontends. The template already defines it (a
  null operand makes it false); only hand-built templates reach it today.
- Quantifiers over nested collections: `.any(..)` and `.all(..)`.
- `len()` and `chars().count()` in `q!`.

### 5. Cheaper capture for unadorned predicates

A filter closure costs 6 to 40 µs to capture, against 0.3 to 2.6 µs for `q!`, because every
static state builds a decision diagram. Sort keys and projections that do not branch already skip
the diagram. States that record identical comparison sequences could share one sub-diagram.

Done when: the `filter` rows of the benchmark improve and the property tests pass.

### 6. Declaration and frontend polish

- Enum proxy fields usable by value in an unadorned closure without `Copy` on the enum, and
  `==` without `PartialEq`. Both work in `q!` today.
- A field-level rename for stored column and document names.
- `Option<Nested>`: null-propagating paths for an optional nested struct.
- Sort tuples wider than three keys.
- `const` static schema slices in place of the schema built on first use.
- A sealed `#[diagnostic::on_unimplemented]` message for an invalid `.select()` slot in an
  unadorned closure, which is reported today against `QueryableEnum`.

### 7. Collections

- **Fallible in-memory execution.** An in-memory query that fails (integer overflow in a
  predicate or a `sum`, a non-finite float, division by zero) panics, because `.into()` cannot
  return an error. Adapters already return `Result`. In-memory queries need a destination that
  does the same, for filters, projections and groups alike.
- Owned sources for sets and maps, and `retain_query` for `BTreeSet` and the map types.
- Lazy filtering for in-memory queries without a sort: stages run when the iterator is created.

### 8. Horizon

- Wire codecs for plans.
- Cryptographic query permits.

Both depend on a stable plan format and are not scheduled.

## Adapters

- **PostgreSQL** (`tokio-postgres`), including `pgvector` operators. The first adapter that
  needs the asynchronous contract (core item 2).
- **MongoDB**: replica sets and sharded clusters, a native async client once the contract allows
  it, and overflow detection inside predicates.
- **SQLite**: on-disk databases, and arithmetic verified at the integer limits.

An adapter is certified with `linqr-conformance` and added to the property tests before it is
listed in the README.

## Known verification gaps

Recorded so they are not mistaken for verified behavior.

Core:

- **Unique combinations.** Sort normalization knows the single-column key only.

Adapters:

- **`linqr-relational` holds naming only.** SQL rendering is still inside `linqr-sqlite`; it
  moves when a second relational adapter shows which parts are dialect. The document adapters
  share path handling in the same way and have no common crate yet.
- **Names per store.** A relational name is fixed on the type by `#[relational(..)]`. One type
  stored under two names needs a mapping given when a store is opened.
- **Arithmetic limits in SQLite.** The reference evaluators and the document interpreter use
  checked `i64` arithmetic. `linqr-sqlite` emits plain SQL operators; overflow and division by
  zero have not been compared with the reference. Generated test values stay far from the limits.
- **Arithmetic overflow in MongoDB.** The server continues in floating point when a 64-bit
  integer overflows. A projected overflow is refused when the row is decoded; one inside a
  predicate is not detected, where the reference reports an error. Division by zero is an error
  on the server. A quotient above 2^53 loses precision, because `$divide` yields a double.
- **MongoDB deployments.** The live suite has run against one standalone `mongod` 9.0.2. Replica
  sets, sharded clusters (where `$sort` and `$match` order guarantees differ), collations other
  than the default, and earlier server versions are untested.
- **MongoDB index use.** Predicates lowered to `$expr`, and enum sort keys ranked through
  `$addFields`, are not measured against an index.
- **MongoDB source order.** A window with no `order_by` sorts by `_id`. That is insertion order
  for `insert_ordered` and only approximately so for driver-generated `ObjectId`s.
- **SQLite index use.** The `CASE` rank used to order enums is not measured against an index.
