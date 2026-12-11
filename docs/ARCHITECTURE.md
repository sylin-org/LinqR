# Architecture

LinqR has three tiers with one-way dependencies between them:

```text
 core: intent                    storage: translation                 adapter: one engine
 ------------                    --------------------                 -------------------
 #[derive(Queryable)]            lower_to_physical(scope, plan, ..)   PlanCompiler::compile(&template)
 |p| ..     (probed)             PhysicalTemplate + &[Scalar]         artifact in the engine's own form
 q!(|p| ..) (one run)            PlanCompiler, ArtifactCache          bind, execute, decode
 Plan<T>, its meaning            StorageError                         its own reasons, its own names
 execution over collections      conformance kit
```

The core speaks only LinqR: what is asked for, and what that means. It contains no physical
plan, no driver contract, no storage error and no stored form of any value. The storage tier
holds what every engine needs in order to run a plan and names no engine. An adapter decides
everything about its own engine ([ADR 0013](adr/0013-an-agnostic-core.md)).

## Workspace

Database adapters depend on the storage layer, which depends on core. The stream adapter
depends directly on core for plan evaluation and watcher dispatch.

| Path | Tier | Contents |
| --- | --- | --- |
| `core/linqr-macros` | core | `#[derive(Queryable)]` (structs and unit enums), `#[derive(Projection)]`, `q!`, `#[linqr::queries]` |
| `core/linqr` | core | entity contract, capture, logical plans, query and join execution contracts, in-memory execution, grouping, plan descriptions |
| `core/linqr-fixture` | core | sample entities for the workspace's tests |
| `rules/linqr-rules` | rules | single-pass `#[rules]` (in `linqr-rules-macros`), shared-arena `Policy<T>` (`merge`), `PolicyExt`, `Validate<T>`, `triage`, `audit_slice` / `audit_async`, `explain` / `explain_with`, `compliant_filter` / `violating_filter` |
| `guard/linqr-guard` | guard | `#[guard(..)]` (in `linqr-guard-macros`), `Guard<Ctx>`, `GuardDemand`, `Guarded<S, Ctx>`, `GuardContributor<Ctx>`, plan access checks, value veiling `ScalarPresenter` |
| `storage/linqr-storage` | storage | `lower_to_physical` (with `GroupSegment` lowering and demand-driven dead-sort and projection pruning), `PhysicalTemplate`, `QueryBlock`, `PlanCompiler`, `ArtifactCache`, `StorageError`, `eval_fused_rows` / `eval_fused_projected` / `eval_fused_aggregate` |
| `storage/linqr-conformance` | storage | 29 capability cases, comparison by order state, 7 mutant adapters, `certify`, schema-driven row generation |
| `storage/linqr-relational` | storage | `table_name`, `column_name`, `#[relational(..)]` (in `linqr-relational-macros`), dialect-aware `SqlChunk` compilation (`SqliteHeadless`, `SqliteChecked`, `Postgres`) including `GROUP BY` and aggregate demands, `BindRecipe` parameter binding |
| `adapters/linqr-sqlite` | adapter | `SqliteCompiler` (checked `i64` arithmetic, `GROUP BY`, and `AggregateSource`), headless SQL / `WHERE` compilation, `SqliteStore`, `AsyncSqliteDb`, `ScopedSqliteDb`, `SqliteRefusal` |
| `adapters/linqr-mongodb` | adapter | `MongoCompiler`, `MongoArtifact` (pipelines, `$group`, and `$expr` validators), `MongoDatabase`, sync and native async collection handles, `AggregateSource` and join pipelines |
| `adapters/linqr-stream` | stream source | `Feed<S>` drives a caller-supplied asynchronous stream in arrival order across container, count/exists/cardinality, single-pass `AggregateSource` (`sum`, `min`, `max`, `avg`, `summarize`), watched, and micro-batch `paging` terminals |
| `adapters/linqr-jsondoc` | adapter | `JsonDocCompiler`, pipeline interpreter, `JsonDocStore`, `AsyncJsonDocDb`, `ScopedJsonDocDb`; a reference engine for tests |
| `adapters/linqr-sqlx` | bridge | compiles and pushes typed SQLite and PostgreSQL statements and `WHERE` predicates directly from `linqr-relational` chunks into `sqlx::QueryBuilder<Sqlite>` or `sqlx::QueryBuilder<Postgres>` |
| `adapters/linqr-garde` | bridge | `validate_garde(&Policy<T>)` adapter mapping structural `&ColumnDef` clause metadata onto `garde` field paths (Rust 1.87+) |
| `adapters/linqr-cedar` | bridge | structured Cedar `when` emission and inbound `Filter<T>` lifting from Cedar partial-evaluation residuals across booleans, signed/unsigned ints, strings, unit enums, `InSet`, and `has`-guarded `Option<T>` (Rust 1.89+) |
| `integration` | all | cross-adapter tests, property tests, benchmarks, the README doctest |

`linqr` depends on `linqr-macros` and nothing else, and its tests depend on nothing outside
`core/`. An adapter depends on `linqr-storage`, which re-exports the intermediate representation,
and on its engine. `linqr-conformance` is a dev-dependency of each adapter.

`Executor` and `AsyncExecutor` run single-source plans (including grouped projections) for rows,
count or existence. `AggregateSource` folds one or more `AggregateOp`s (`Count`, `Sum`, `Min`,
`Max`, `Avg`) over a single source for `.sum(..)`, `.min(..)`, `.max(..)`, `.avg(..)`, and
`.summarize(..)`. `JoinSource` supplies a deferred input to a `JoinBackend`, which
runs the joined sum. These contracts pass logical intent and let each source choose its
error type. The core supplies container conversion and exposes the same query expressions
to collection and provider callers.

Modules of `linqr`:

| Module | Contents |
| --- | --- |
| `entity` | `Queryable`, `ConcolicEntity`, `QueryableEnum`, `Field`, `ColumnType`, `FromRow`, `DecodeError`, `Schema`, `ColumnDef`, `ProxyOf` |
| `capture` | the unadorned-closure frontend: `Val<T>`, the probe driver, the decision diagram and its reducer |
| `explicit` | runtime support for `q!`: `Ex<T>`, `Q<_>`, `Pred`, operator functions |
| `ir` | `Scalar`, `PlanArena`, `ExprNode`, `Plan`, `LogicalStage`, the reference evaluator, `EvalError` |
| `query` | `Query`, `LinqSource`, the `IntoFilter` / `IntoOrder` / `IntoSelect` frontend traits, slice execution, `Executor`, `Collect`, `Terminals` |
| `group` | `AggregateSource`, `Aggregates`, `PortableGroupShape`, `SummaryShape`, `GroupShape`, `Groups`, in-memory and plan-lowered `group_by` |
| `join` | relationship descriptors, flat binding scopes, the deferred join tree, and collection join execution |

## 1. Entities and schema

`#[derive(Queryable)]` generates, for `struct Ticket`:

- a `Schema`: the type's name, one `ColumnDef` per leaf column, and the optional unique key;
- `TicketProxy`, the value a query closure receives, and `TicketFields`, typed column accessors
  used by `q!`;
- `FromRow`, the conversions between a row and its `Scalar`s, and `duplicate`, which builds an
  equal row column by column.

`Queryable` is the only trait an entity needs. It has no `Clone`, `Copy`, `Eq` or `serde`
supertrait: where the engine must copy a row it calls `duplicate`, and providers read and write
rows through the schema. The key defaults to the field `id`; `#[linqr(key)]` and
`#[linqr(val)]` override the defaults.

The schema describes the type, not its storage: a type name, and for each leaf a path, a value
kind and nullability. It has no table, collection or column name. An adapter derives those
or is given them when it is opened ([ADR 0012](adr/0012-storage-names-belong-to-adapters.md)).

A schema and each of its columns also carry **notes** (`Note { owner, key, value }`). The core
stores them and never reads them. A note is written by its owner's attribute: `#[relational(table
= "people")]`, an attribute macro in `linqr-relational`, validates the name and rewrites itself
into `#[linqr(note("relational", "table", "people"))]`, which the derive copies into the schema.
`linqr_relational::table_name` and `column_name` read those notes and otherwise apply the
default rule; `linqr-sqlite` names everything through them.

A `FieldId` is a leaf index. `#[derive(Queryable)]` emits uniform `<FieldType as Field>::...`
projections for every struct field rather than matching Rust type names as strings in the macro
([ADR 0023](adr/0023-unified-column-protocol-and-single-pass-rule-lowering.md)). The trait system
decides whether a field is a primitive column, an `Option<T>`, a unit enum (one column, one native
proxy value), a nested `#[derive(Queryable)]` struct (its leaves inlined, its proxy nested), a
type alias, a user-defined `ColumnType`, or an optional feature-gated ecosystem type (`uuid`,
`chrono`, `time`). `ConcolicBudgetCheck` computes the static branch product as an associated `const`
so `ConcolicEntity` is a single blanket impl checked only at concolic probe entry. A `ColumnDef`
carries a path such as `["meta", "priority"]`. A relational adapter flattens it to `meta_priority`,
and a document adapter addresses the nested field. Expressions refer to the column by `FieldId`
and use the same tree on every executor.

On a unit enum, `#[derive(Queryable)]` implements `QueryableEnum`: a variant table in
declaration order, with conversion to and from a variant index. A value is a
`Scalar::Sym { ord, variants }` and compares by `ord`. In an unadorned closure the proxy field is
the enum itself, so Rust's own rules apply to it there: `match` and `matches!` work on any enum,
`==` needs `PartialEq`, and using the field by value as a sort key or projection needs `Copy`.
`q!` goes through typed accessors and needs none of them.

### Column types

A column type implements `ColumnType`: a storage class (`ColType`), and conversions to and from
`Scalar`. Several Rust types share a class where the stored form is the same and only the Rust
type differs:

| `ColType` | `Scalar` | Rust types |
| --- | --- | --- |
| `Bool` | `Bool` | `bool` |
| `I64` | `I64` | `i64`, and `i8` `i16` `i32` `u8` `u16` `u32` (range-checked when decoded) |
| `U64` | `U64` | `u64` |
| `F64` | `F64(Real)` | `f64`, `f32` (widened exactly) |
| `Text` | `Str` | `String`, `char` |
| `Bytes` | `Bytes` | `Vec<u8>` |
| `Timestamp` | `Timestamp(i64)` | `linqr::Timestamp`, microseconds since the Unix epoch |
| `Date` | `Date(i32)` | `linqr::Date`, days since 1970-01-01 |
| `Uuid` | `Uuid(u128)` | `linqr::Uuid`, the big-endian value of its bytes |
| `Sym` | `Sym` | a `#[derive(Queryable)]` enum |

`Scalar` is totally ordered, and that order is the meaning of a sort and of a group key. `Real`
orders floats by value with `-0.0` equal to `0.0`. NaN and the infinities are not column values:
`eval_expr` returns `EvalError::NonFiniteFloat` when it reads one from a row or a parameter, and
adapters refuse with a reason of their own.

Every column type implements `Field` and `ColumnType` (including `try_to_scalar`, which captures
out-of-domain runtime values such as sub-microsecond instants as `Scalar::Invalid(EncodeError)` so
evaluation and parameter binding report a deterministic error instead of panicking or truncating).

An adapter that reads values back without their column type relies on `from_scalar` accepting
the stored form: an integer for a timestamp, 16 bytes or canonical text for a UUID, a midnight
instant for a date.

## 2. Capture

Both frontends go through the same three methods. Each is bounded on the closure's return type:

```text
fn query<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(self, f: F) -> Self
```

`bool` selects the probing frontend, `Q<Ex<bool>>` selects `q!`. `IntoOrder` and `IntoSelect`
follow the same pattern for sort keys and projections. The bound must be an `Fn` bound so that
rustc can infer the type of an untyped `|p|`.

### Unadorned closures: probing

In the proxy, `bool` and enum fields are native Rust values; every other field is a `Val<T>`
handle that records operations into the plan arena.

1. The closure is run once for every combination of the entity's native fields (the static
   states). The derive rejects an entity with more than 64 such combinations at compile time;
   `#[linqr(val)]` turns a cold flag into a `Val<bool>` to keep it out of the product.
2. A comparison on `Val`s yields a real `bool`. Each such result is a dynamic decision: the driver
   records it and re-runs the closure with the other outcome until every reachable path is seen.
3. The outcomes form a multi-valued decision diagram: `Binary` nodes for comparisons, `Multi`
   nodes for enum fields. The reducer turns it into one canonical expression. For sort keys and
   projections each slot is reduced separately, and a computed value becomes a `CaseWhen`.
4. Sort keys and projections take a shortcut when they do not branch. The closure is still run
   for every static state, because a branch on a native `bool` leaves no trace in the result
   (`|p| if p.featured { p.price } else { p.id }` returns a column handle either way). If every
   run makes no comparison and returns the same column expressions, those are the answer and no
   decision diagram is built. A run costs a proxy build and a call: column handles come from a
   per-arena table indexed by field, and each run's result is compared in place.

During replay, the driver keeps the forced decisions in one thread-local stack and checks
each decision against the current closure. A probe remembers the first decision past that
stack so the next replay can explore its other outcome. A predicate returns one diagram
root by value. Sorts and projections return a root per output slot. Diagrams of up to eight
nodes find duplicate nodes by scanning their existing vector. Larger diagrams build a hash
index over the same node IDs. A diagram with at most one decision level already has a
canonical variable order. Each new query captures its own parameter values.

Safeguards: a captured value that differs between two runs of the same path panics
(`Nondeterministic inline closure drift detected`); decisions are capped per probe (64) and in
total (2,048); the arena is capped at 1,024 nodes. The replay check detects impurity it happens
to observe. It is not a proof that a closure is pure.

### `q!`: rewriting

`q!(|p| body)` expands to a closure that returns `Q<_>`. Field access becomes a typed accessor
call, operators become functions over `Ex<T>` handles, and `if` / `match` become `CaseWhen`
nodes. The closure runs once. Type errors are ordinary trait errors on the user's expression
(`OrdSem` for ordered comparison, `ExShape` for projections). `q!(Entity => |p| ..)` writes the
parameter type, so the result can be bound to a `let` and reused.

For a direct field or a comparison of an integer field with a bound value, the capture
can produce a field ID and an operand without allocating an arena. More complex expressions
lower to the usual tree. The `#[linqr::queries]` attribute can also select this path inside
ordinary closure syntax when it can establish the receiver, row and operation. An opaque
receiver keeps its original method and closure. Field implementations with custom proxy
semantics control whether they support direct access.

## 3. `Plan<T>` and `Filter<T>`

`Plan<T, Out, Mode>` records the source entity, output type, and compile-time plan mode
(`Predicate`, `WholeRow`, or `Projected`). `Filter<T>` is the type alias `Plan<T, T, Predicate>`:
a statically guaranteed filter-only predicate whose `.not()` and `.or_plan(&other)` operations are
infallible and which widens automatically to `WholeRow` on `.order_by`, `.skip`, or `.take`
(`StagedMode`) and to `Projected` on `.select` ([ADR 0024](adr/0024-typed-predicates-demand-pruning-and-flow-execution.md)).
`Scoped<S>` in `core` wraps any `LinqSource` behind a private `Filter<S::Entity>` prepended ahead
of stage 0 across every terminal. An identity plan defaults to
`Plan<T>`. Executors receive the read-only `LogicalPlan<T>` containing the expression arena,
ordered stages and final projection. After a projection, capture uses the output schema and
substitutes the projected field expressions back into the source arena. Detached plan composition
uses the same substitution and rebinds captured parameters. A projected field can therefore feed
a later filter, sort or projection on any executor.

A saved plan owns a snapshot of its bound values. Applying the same plan to another source
shares its expression tree. Adding an operator to one copy detaches it on mutation. A
syntax-visible field predicate can instead carry just its field ID, comparison and current
value. The collection executor can read that representation directly. When a provider or a
later operator needs the expression tree, the plan builds it using the same typed nodes as
the general frontend. A captured threshold belongs to that query invocation. Two calls at
the same source location can bind different values or produce different expressions.

- `PlanArena` interns `ExprNode`s (hash-consed, `u16` ids) and stores each as a `TypedNode`
  whose `ValueType` (kind and nullability; for an enum, its variant table) is computed once, when
  the node is interned, from the schema, the parameter kinds and the operand types. `And` / `Or` operands are flattened,
  deduplicated and sorted by structural comparison of interned nodes, without allocating keys.
  Commuted conjunctions, De Morgan forms and mirrored comparisons intern to the same node.
- Values never appear in nodes. A captured value becomes `ExprNode::Param(ParamId)`; equal values
  share one parameter.
- `LogicalStage` is `Filter`, `Sort`, `Skip`, `Take` or `Group(GroupSpec)`, kept in call order.
- `Debug` for a plan redacts parameter values.

`ExprNode` covers column `Field`s, post-group `GroupSlot { generation, slot, ty }` references,
boolean connectives, comparisons, checked integer arithmetic, null tests, two-valued nullable
equality, `Coalesce`, `Trim`, `ByteLen`, `CharCount`, `StartsWith`, `InSet` and `CaseWhen`.

### Plan algebra and inspection

Use `try_not()` and `try_or_plan()` when a composed plan may contain sorting,
windows or a projection. Filter complements keep rows with absent values when the
original ordered comparison was false. `mentions()` indexes field references in
64-bit words and checks filter, sort and projection expressions. The common case uses
the first word without allocating storage for additional words.

`Display` names stages, fields and parameter slots. The default display redacts bound
values. `ScalarPresenter` provides a shared presentation contract for tools that display
the typed plan or evaluate similar diagnostics.

### Rules and guards

`linqr-rules` keeps named rule plans separate until a caller requests a combined plan.
Validation and triage reuse collection selection masks, then inspect evaluated clauses
for failing rows. The `#[rules]` macro supplies domain and proxy methods from the same
method body. `linqr-guard` reads classification notes through the public schema,
visits plan expressions by usage, and delegates permissions, presentation, and audit
events to caller-owned contributors. Both crates depend on the core independently.

## 4. Lowering: stage fusion

`lower_to_physical(mandatory_scope, plan, demand)` returns `(PhysicalTemplate, Vec<Scalar>)`.

1. The mandatory scope's filters are placed first, ahead of every user stage.
2. User stages follow in call order. `TerminalDemand::First` appends `Take(1)`.
3. Stages are fused into `QueryBlock { filter, ordering, window }` values, innermost first:
   - a `Filter` joins the current block, unless the block already has a window or a fallible
     sort key; then it opens a new block (`take(k).query(f)` is two blocks);
   - a `Sort` after a window opens a new block; otherwise its keys are placed before the block's
     existing keys, which is what makes the latest `order_by` primary;
   - `Skip` and `Take` compose arithmetically inside one block; `skip(0)` is dropped.
4. Sort keys are normalized: a repeated key and anything after the unique key are dropped.
5. Demand-driven pruning strips work the terminal cannot observe ([ADR 0024](adr/0024-typed-predicates-demand-pruning-and-flow-execution.md)):
   `Count`, `Exists`, and `BoundedCount` drop non-fallible projections and prune any unwindowed
   infallible `Sort` stage (`!arena.can_error(key)`). Any windowed block, fallible sort block, or
   order-sensitive row demand receives its full effective ordering: its own keys followed by the
   keys inherited from inner blocks. An engine therefore needs neither a stable sort nor an
   order-preserving subquery to produce the defined result.

`PhysicalTemplate` holds the schema, the nodes, the parameter kinds, any `GroupSegment`s
(`blocks` before each `GroupSpec` barrier), the trailing `blocks`, and the demand
(`Rows`, `First`, `Count`, `Exists`, `Aggregate(Vec<AggregateOp>)`). Post-group sort normalization
recognizes when all projected group keys of the active `GroupSpec` are covered (`UniqueDomain::Group`).
The template is `Eq + Hash` and contains no parameter value.

`Plan::order_state` classifies a result as `UnorderedBag`, `PartialOrder` or `TotalOrder` (a sort
that includes the unique key). The classification decides how results are compared in tests.

### Inner joins

`JoinTree` carries a left input, a deferred right input and a captured relationship.
Both input plans apply their filters and windows before matching. Each side has a
separate range of field IDs, including in a self-join. Successive joins extend the range
and public closures receive row bindings in introduction order. The expected descriptor
type supplies the relationship closure's signature. [ADR 0015](adr/0015-deferred-inner-joins.md)

The Vec executor indexes non-fallible equality keys on the right and visits each matching
bucket in source order. It reads fields from the original items and sends each match directly
to the checked sum. The MongoDB adapter lowers each input using its own sealed scope,
then emits a correlated lookup. The checked fold uses the left and right document identities
as its ordering key so that multiple items for the same order retain their order.
[ADR 0016](adr/0016-checked-sum-execution.md)

## 5. Reference evaluators

`linqr` contains two independent in-memory evaluators:

- `eval_unfused_rows` applies the logical stages one at a time. It defines the meaning.
  `eval_unfused_items` is the same interpreter over items that are or borrow the entity (`&T` or
  `T`): rows are filtered, sorted and windowed by move and none is copied. It provides an
  independent reference for the collection executor.
- `eval_fused_rows` interprets a `PhysicalTemplate`. Agreement between the two checks the fuser.

### In-memory sources

`linqr::collections` implements `MemSource` for borrowed collections (`Item = &T`) and for
`Owned<Vec<T>>` / `Owned<VecDeque<T>>` (`Item = T`, built with `.into_source()`). Each source
declares the `OrderState` of its iteration order: `TotalOrder` for sequences and ordered
collections, `UnorderedBag` for hash-based ones. Iterating a whole-row query yields the source's own
items. Iterating a projected query constructs output values on demand. `Vec<&T>` is a source
over the original rows and requerying it preserves their lifetimes. The function attribute
`#[linqr::queries]` translates a vector binding into a terminal at that statement. An inferred
element type uses the default item, and a concrete element type uses the corresponding conversion.
`retain_query` evaluates the filter stages of a one-stage plan per element.

The collection executor scans blocks of up to 64 rows. A bit in a 64-bit mask identifies a
selected row in the current block. Boolean fields and integer comparisons have native mask
functions. The derive memoizes the function per entity field. Scalar and tuple rows use the
same primitives. Query preparation binds current parameters and composes masks for conjunction,
disjunction and negation. Filters and windows consume masks in declaration order. A stable
sort buffers its input, then scanning resumes over the ordered rows.

A saved expression tree prepares its local filter operations once. Every execution gets its
own window counters, stop state and errors, reads its current source, and starts each sort
with a fresh buffer. On the compact predicate path a single operation fits inline in the
scan. Both representations use the same field reader and checked accumulator.
[ADR 0014](adr/0014-prepared-collection-queries.md)

Scalar terminals tell the shared scan whether they need the first match or all matches.
On a vector or slice longer than 64 rows, a first-match request can seek through a leading
boolean field or integer comparison. The scan reads the typed field until the first hit, then
passes that row once to the remaining stages. If a later stage excludes it, the ordinary
block loop resumes at the next row. A preceding window or fallible predicate keeps its place
in the block loop. All-match requests compile directly to the block loop. Both requests
use the same typed reader and integer comparison. The prefix search groups 16 rows at a time
and tests them in order. This group size is a tuning choice for the measured machine.
Custom columns can use scalar access for their masks.

Counts use the number of set bits. Existence can finish when the scan delivers its first match.
Measures resolve a direct selector once, visit the selected rows in order and update the
accumulator. Computed selectors use the expression evaluator on the same selected rows.
Group builders and materializers consume the original items so owned rows move and borrowed
rows keep their lifetime. A vector or slice lends its storage directly to scalar terminals.
Other collections can supply bounded batches. Both frontends enter through the logical plan.

A filter without a native mask evaluates its expression in row order on the active rows.
When a terminal stops or fails, earlier potentially failing filters continue to run. An error
in an earlier stage takes precedence even if the row occurs in a later block. A window may
stop reading once its last row is known and its preceding filters are infallible. Database
adapters continue to translate the same logical plan into operations on their engine.

#### Related execution designs

.NET 10's `Any(predicate)` scans a span when the source exposes one. A filtered list also
implements `TryGetFirst`, so `Where(predicate).Any()` can stop at the first qualifying row.
Its selector-based `Sum` enumerates qualifying values and checks each addition. These are
useful controls for the two terminal demands in the Vec benchmark.
[LINQ Any](https://github.com/dotnet/runtime/blob/v10.0.12/src/libraries/System.Linq/src/System/Linq/AnyAll.cs#L10-L78),
[filtered lists](https://github.com/dotnet/runtime/blob/v10.0.12/src/libraries/System.Linq/src/System/Linq/Where.SpeedOpt.cs#L289-L310),
[selector-based Sum](https://github.com/dotnet/runtime/blob/v10.0.12/src/libraries/System.Linq/src/System/Linq/Sum.cs#L212-L232).

Rust's `Filter::try_fold` composes the predicate with the reducer. DuckDB's vectorized
filter records qualifying row indexes and forwards a reference to the input chunk when all
rows qualify. LinqR's bit mask serves the same purpose over a block of Rust structs. The
choice of loop needs an end-to-end control. Kersten et al. measured an 8.4x SIMD speedup
for a dense cached integer selection and 1.4x on the complete TPC-H Q6 query.
[Rust Filter](https://doc.rust-lang.org/src/core/iter/adapters/filter.rs.html#150-165),
[DuckDB filter](https://github.com/duckdb/duckdb/blob/v1.4.0/src/execution/operator/filter/physical_filter.cpp#L39-L49),
[compiled and vectorized execution study](https://www.vldb.org/pvldb/vol11/p2209-kersten.pdf).

Arrow's Rust filter can prepare an existing boolean mask once for reuse across several
columns. Its documentation notes that a single consumer often cannot recover the preparation
cost. LinqR can reuse a field reader across queries, while the row positions in a mask belong
to the data and parameter values of one execution.
[Arrow FilterBuilder](https://arrow.apache.org/rust/arrow/compute/struct.FilterBuilder.html#method.optimize).

PostgreSQL also passes a one-row retrieval target into the planner for an `EXISTS` subquery.
It can optimize for the cost of reaching that row. This is the same demand a local collection
can express without exposing an execution option to its caller.
[PostgreSQL subquery planner](https://github.com/postgres/postgres/blob/REL_18_STABLE/src/backend/optimizer/plan/subselect.c#L183-L223).

LinqR checks integer addition in source order. A sequence of `i64::MAX, 1, -1` must fail at
the second value. Microsoft documents how reordered additions changed observable overflow
for some vectorized `Sum` overloads. This is a constraint on parallelizing LinqR's reducer.
[.NET overflow compatibility note](https://learn.microsoft.com/en-us/dotnet/core/compatibility/core-libraries/8.0/enumerable-sum).

### Grouping and unified aggregates

`linqr::group` splits grouping at compile time by `SlotKind` ([ADR 0026](adr/0026-unified-aggregates-and-group-pushdown.md)):

- **Portable shapes (`PortableKind` / `PortableGroupShape`):** projections composed of `g.key`,
  `g.count()`, `g.sum(..)`, `g.min(..)`, `g.max(..)`, and `g.avg(..)` (as a single measure, a tuple
  of up to six slots, or a `#[derive(Projection)]` struct) lower into `LogicalStage::Group(GroupSpec)`
  and `ExprNode::GroupSlot { generation, slot, ty }` inside `Plan<T, Out, Projected>` and
  `Query<S, Out, NextDest, Projected>`. Any `LinqSource` can build and chain post-group `.query`,
  `.order_by`, `.skip`, `.take`, `.select`, and `.then` stages (with `PlanArena::import_mapped_shifted`
  preventing generation collisions across composed grouped plans). Database and document adapters
  compile `GroupSegment`s server-side, while `linqr-stream::Feed` refuses `LogicalStage::Group`
  upfront with `FeedError::UnsupportedGroup` before polling the stream.
- **Member-retaining shapes (`RowsKind` / `GroupShape`):** `g.rows()` and direct collection into
  `Groups<K, _>`, `HashMap<K, Vec<_>>`, or `BTreeMap<K, Vec<_>>` remain compile-time restricted to
  `S: MemSource`, preserving borrowed `&T` lifetimes and zero-copy member slices.

Whole-query `.sum(..)`, `.min(..)`, `.max(..)`, `.avg(..)`, and multi-measure `.summarize(|g| ..)`
route through `AggregateSource` (`Vec<AggregateOp>`). On `Vec<T>` and `&[T]`, single-field `.sum`
retains its `SumRead` register fast path; general single-pass folds use `AggregateAcc` (with
Welford's overflow-safe running mean for `Avg` and declaration-order comparison for enum extremes).

## 6. Storage and adapters

### Watched execution

`WatchSource` supplies output items and startup metadata to a common `RunObserver`. The
observer belongs to one execution and invokes the registered callbacks inline. Logical plans
retain their existing value semantics. Both the callbacks and the counters live outside them.

Vec reads its length before the prepared scan and counts original input rows once across sort
barriers. A native MongoDB watch consumes the pushed-down cursor asynchronously. SQLite steps
through a dedicated reader on a blocking worker and forwards rows over a bounded channel. A feed
applies filters, windows and projections as each input arrives and rejects a sort before
polling upstream. The core evaluates expressions and owns the observer. The MongoDB adapter
owns count acquisition, and the stream adapter owns polling and releases the stream on drop.
[Watcher semantics](adr/0017-observing-query-execution.md)

### Aggregate execution

`AggregateSource` folds one or more `AggregateOp`s (`Count`, `Sum`, `Min`, `Max`, `Avg`) over one
selected population. Collections return `Result<Out, EvalError>` directly; `Feed` folds the stream
in $O(1)$ memory and returns `FeedAggregate`; `MongoCollection` and `JsonDocStore` execute
synchronously; and `AsyncSqliteDb`, `AsyncJsonDocDb`, and `AsyncMongoCollection` return futures.
Storage lowers the demand to `TerminalDemand::Aggregate(Vec<AggregateOp>)`, and each adapter
compiles a single engine-side statement or pipeline.

SQLite evaluates checked aggregates (`_linqr_sum_i64`, `_linqr_sum_u64`, `_linqr_sum_f64`,
`_linqr_avg`, and declaration-order `CASE` enum extremes) on a Tokio blocking worker, preserving
row order across windows with `rowid` as tie breaker. MongoDB's sync and native async handles share
one checked aggregation compiler and scalar decoder.

### Storage translation

For implementation steps, required capabilities, and certification, see the [database adapter manual](ADAPTERS.md).

`linqr-storage` gives an adapter three things.

**Lowering.** `lower_to_physical(scope, plan, demand)` fuses a plan's stages into a
`PhysicalTemplate` and its parameter values. `PhysicalTemplate::output_types()` gives the type of
each value in a result row.

**`PlanCompiler`** turns a template into an artifact:

```text
trait PlanCompiler { type Artifact; type Refusal; fn compile(&PhysicalTemplate) -> Result<Artifact, Refusal>; }
```

`ArtifactCache<A>` stores artifacts keyed on the template. Because the template is value-free, a
hit is correct for any parameter values.

**`StorageError`** is the error type of every adapter: `Unsupported(Reason)`, `Value(Reason)`,
`Eval(EvalError)`, `Engine(Reason)`, where `Reason` is a boxed `std::error::Error`. The storage
tier defines the four kinds and nothing else. Each adapter defines an error type of its own
(`SqliteRefusal`, `MongoRefusal`, `JsonDocRefusal`) and so owns the list of what its engine
cannot do. The reason is the error's `source()`; `StorageError::reason::<T>()` walks the chain
and returns the first `T`, so a layer that wraps an adapter's reason does not hide it.

An adapter's handle implements the core's `Executor`. It lowers the plan itself; a scoped handle
passes its private scope to `lower_to_physical`, and the scope is never handed to `linqr` or to
the caller.

**Stored forms belong to the adapter.** `ColumnType::from_scalar` accepts exactly the scalar
`to_scalar` produces. What an engine returns (an integer for a `bool`, text for an enum, a BSON
date for a calendar day) is turned back into that scalar by the adapter's own `decode`, against
`output_types()`. A stored value that does not fit is an `Engine` error.

### `linqr-relational`, `linqr-sqlite`, and `linqr-sqlx`

`linqr-relational` compiles a `PhysicalTemplate` or filter-only `WHERE` predicate into structured
`ChunkList` tokens (`SqlChunk::Raw` and `SqlChunk::Param`) plus `BindRecipe` slots across three
dialects ([ADR 0025](adr/0025-structured-relational-chunks-and-checked-sql-execution.md)):

- `SqliteChecked` emits `_linqr_add`, `_linqr_sub`, `_linqr_mul`, `_linqr_div`, `_linqr_sum_i64`,
  `_linqr_sum_u64`, `_linqr_sum_f64`, and `_linqr_avg` calls registered on managed `SqliteStore`
  connections, together with derived `GROUP BY` subqueries and declaration-order enum extremes,
  certified across all 29 conformance capabilities.
- `SqliteHeadless` emits standard SQLite syntax (`json_each` membership, `INSTR` prefix matching,
  `IS` / `IS NOT` nullable equality, `GROUP BY`, `AVG(CAST(.. AS REAL))`) for caller-owned
  connections without custom functions, and refuses fallible predicates in `WHERE`-fragment
  compilation.
- `Postgres` emits `$1`..`$N` placeholders, `IS NOT DISTINCT FROM`, `= ANY($N)` typed array binds,
  explicit `NULLS FIRST` / `NULLS LAST`, `OCTET_LENGTH`, `starts_with`, single-evaluation `__gk*`
  pre-projections for computed `GROUP BY` keys, `BOOL_AND` / `BOOL_OR` boolean extremes, and
  `AVG(CAST(.. AS DOUBLE PRECISION))`.

`linqr-sqlx` walks `ChunkList` directly to push SQL fragments and typed parameter binds into
`sqlx::QueryBuilder<Sqlite>` or `sqlx::QueryBuilder<Postgres>` without re-lexing SQL text or
depending on `rusqlite`. `AsyncSqliteDb` and `ScopedSqliteDb` execute queries on
`tokio::task::spawn_blocking` when a Tokio runtime is active.

### `linqr-jsondoc`

`JsonDocCompiler` renders a list of `Match`, `Sort`, `Skip`, `Limit`, `Group`, `Project`,
`Aggregate`, `Count` and `Exists` stages over a `DocExpr` tree with dotted paths;
`JsonDocArtifact::to_json` prints it in MongoDB style. A separate interpreter runs the pipeline over
`serde_json::Value` documents; it shares no evaluation code with `linqr`. Documents are built
from the schema (`to_document`: one value per column at its path) and entity rows are read back
the same way (`from_document`); projected and aggregate rows are decoded value by value.

### `linqr-mongodb`

`MongoCompiler` renders an aggregation pipeline as a tree of BSON values with parameter slots
(`Tpl`); `MongoArtifact::bind` fills the slots. The rules, each pinned against a real server by
`the_server_behaviours_the_lowering_is_built_around` in `adapters/linqr-mongodb/tests/live.rs`:

- **Predicates.** A comparison of a column with a parameter becomes a query operator
  (`{price: {$gte: p}}`), which compares within one BSON type and so is already two-valued.
  `!=` is `$nin: [p, null]`, because `$ne` alone matches null. Nullable equality is `$eq` / `$ne`,
  which treat null and a missing field as the same "no value". Everything else (arithmetic,
  `trim`, lengths, column-to-column comparison, `CaseWhen`, ordered enum comparison) goes through
  `$expr`, where null sorts below every number: there each nullable operand is first guarded with
  `{$gt: [x, null]}`, using the operand's node type.
- **Literals.** Inside `$expr` a string that starts with `$` is a field path, and in `$project` a
  bare `true` means "include". Parameters and constants are wrapped in `$literal`.
- **Sorting.** `$sort` accepts field paths only. A plain non-enum column is sorted directly. An
  enum key (ranked with `$indexOfArray` over the variant table from the node type) or a computed
  key is written to `__linqr_s<n>` with `$addFields`, sorted, and removed with `$unset`.
- **Order.** `$sort` is not stable. Every sort ends with the keys of the order already
  established and then `_id`; a window over a stream nothing has sorted sorts by `_id` first.
  Source order is therefore ascending `_id`. `MongoCollection::insert_ordered` numbers `_id` in
  insertion order.
- **Stages.** Blocks become `$match`, `$sort`, `$skip`, `$limit` in sequence, with no
  sub-pipelines. `$limit` rejects zero, so an empty window is a `$match` nothing passes. `Count`
  appends `$count` (no output document means zero); `Exists` appends `$limit: 1` and a projection
  of `_id`.
- **Text.** `starts_with` binds its parameter as an anchored, escaped regular expression. A BSON
  regular expression is a C string, so a prefix with an embedded NUL is refused with
  `MongoRefusal::EmbeddedNul`; an ordinary string value with a NUL is sent and compared
  exactly. `$strLenBytes` and `$strLenCP` raise an error on null and are wrapped in `$cond`.
- **Integers.** BSON has no unsigned 64-bit integer: a `u64` above `i64::MAX` is refused at bind
  and at `to_document`. Division is `(a - a mod b) / b` converted with `$toLong`, because
  `$divide` yields a double.

Whole-query aggregates (`TerminalDemand::Aggregate`) and `GroupSegment`s share one server-side
accumulator compiler across `MongoCollection<T>` and `AsyncMongoCollection<T>` (`AggregateSource`).
Signed integer sums use `$setWindowFields` (with `partitionBy: "$__gk"` on grouped pipelines) and
Decimal128 running prefix totals to detect intermediate `i64` overflow without buffering documents
into arrays, even if later rows cancel it. Unsigned sums and integer `Avg` use Decimal128 grouped
totals. Floating-point sums, fallible selectors, and overflow-safe `F64` Welford `Avg` use an
ordered `$push` + `$reduce` fold on the server. Enum `Min`/`Max` rank variants with `$indexOfArray`
and reconstruct variant names via `$arrayElemAt`, while `Min`/`Max` on `Vec<u8>` is refused with
`MongoRefusal::Operator`. Ungrouped `TerminalDemand::Aggregate` pipelines synthesize default empty
scalars (`0` for `Count`/`Sum`, `Null` for `Min`/`Max`/`Avg`) when zero documents match.

`MongoCollection<T>` wraps the driver's synchronous collection, while `AsyncMongoCollection<T>`
and `ScopedAsyncMongoCollection<T>` execute every container (`.all()`, `.one()`, `.await`),
scalar (`.count()`, `.exists()`), cardinality (`.at_least()`, `.is_unique()`), `AggregateSource`
(`.sum(..)`, `.min(..)`, `.max(..)`, `.avg(..)`, `.summarize(..)`), grouped `.group_by(..)`,
`.watch()`, and `.paging()` terminal natively on the driver's asynchronous
collection without blocking Tokio worker threads. Documents are written and read through the
schema, as in `linqr-jsondoc`; projected rows are decoded value by value.

### Rules and restricted-data governance

`linqr-rules` ([ADR 0019](adr/0019-composable-business-rules-and-domain-vocabulary.md),
[ADR 0023](adr/0023-unified-column-protocol-and-single-pass-rule-lowering.md)) and `linqr-guard`
([ADR 0022](adr/0022-contributor-driven-data-guard.md)) depend on `linqr` alone and have no
dependency on `linqr-storage` or on each other:

- `#[rules]` on an inherent `impl Entity` lowers the method body in a single AST pass over the
  `q!` expression model (`RuleOutput` + `eval_explicit_rule`), supporting multi-branch `if` /
  `match` literals across `&T`, unadorned closures, and `q!` without exponential concolic replay.
  `#[rule(label = "..")]` attaches `Note { owner: "rules", .. }` metadata.
- `Policy<T>` interns all rules into one shared `PlanArena`, supports `Policy::merge`, rejects
  canonically duplicate predicates, evaluates all non-fallible `And` conjuncts when explaining a
  failed rule, attaches structural `&'static ColumnDef` references to each `Clause`, formats
  values with `Scalar::display_human()`, and provides `audit_slice` and push-down `audit_async`.
- `Guard<Ctx>` checks column usages against `GuardDemand` (`Rows` vs `ScalarAggregate` so scalar
  counts over whole-row plans do not trip projection restrictions), wraps any source in a
  flow-integrated `Guarded<S, Ctx>`, and supplies a `ScalarPresenter` for veiled diagnostics.

### Interop with caller-owned execution

`linqr-sqlx` pushes structured `linqr-relational` chunks and typed binds into
`sqlx::QueryBuilder<Sqlite>` and `sqlx::QueryBuilder<Postgres>` ([ADR 0025](adr/0025-structured-relational-chunks-and-checked-sql-execution.md)).
MongoDB exposes bound BSON pipelines and `$expr` collection validators. `linqr-garde` maps
`Clause::columns` onto `garde::Report` field paths. `linqr-cedar` emits Cedar `when` clauses and
lifts partial-evaluation residuals into typed `Filter<T>` across booleans, signed and unsigned
integers, strings, unit enums, `InSet`, and `has`-guarded `Option<T>` attributes.

### What the template carries for drivers

Every node is a `TypedNode { ty: ValueType, op: ExprNode }`. A driver reads
`PhysicalTemplate::ty(id)` to learn in constant time whether an expression is nullable and, for
an enum, its variant table in declaration order (`EnumMeta`, with `rank(name)`). All three
compilers rank enum sort keys and ordered enum comparisons from it; none inspects a subtree.

## 7. Conformance

`linqr-conformance` gives a `ConformanceTarget` seed rows, a template and bound parameters.
The target implements rows, count and existence, and overrides `execute_aggregate` and
`execute_projected` to certify `CheckedSum`, `CountAndCheckedSum`, `WholeQueryExtremesAndAvg`, and
`GroupByAggregate`. The kit checks results, expected errors, and 7 sabotage mutants across all 29
capabilities.

- Outcomes are `Verified`, `Unsupported` or `Failed`. A driver may refuse an optional capability;
  it may not refuse a mandatory one.
- A `TotalOrder` result is compared as a sequence, anything else as a multiset.
- Mutant drivers wrap a real driver and hand it a sabotaged template: filters dropped, sort
  directions reversed, offsets ignored, enum variant tables sorted by name. `certify` requires the
  real driver to pass and every mutant to fail on the capabilities it sabotages.

The property tests in `integration/tests/algebra.rs` generate random pipelines over two entities
and require agreement of six executions per pipeline, and of a live MongoDB server as well when
one is reachable (`LINQR_TEST_MONGODB_URI`, or a listener on `127.0.0.1:27017`). See
[ADR 0006](adr/0006-non-vacuous-tck-and-multi-oracle-verification.md).
