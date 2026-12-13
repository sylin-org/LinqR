# Architecture

LinqR is a native query engine for Rust. Follow a [saved question](../README.md)
from the caller to the result. The same `workload` asks for the sum of points
on unassigned open tickets. The source determines how LinqR executes it.

| Source | Work performed | Result delivered |
| --- | --- | --- |
| `Vec<Ticket>` | The collection executor filters rows and checks each addition in one pass. | A total or an evaluation error. |
| SQLite table | The adapter compiles and binds a SQL statement. SQLite filters and aggregates inside the database. | A scalar or a storage error, which can carry the evaluation error. |
| `Feed<Ticket>` | The stream adapter folds matching arrivals into the running total. | With `changes`, the first answer and each subsequent change. |

## Execution paths

`#[derive(Queryable)]` describes a row. A plain closure or `q!` supplies an
expression. Both use the same operators to build a typed logical plan.
A terminal such as `sum` completes the question.

```text
                                   +-- Rust collection -> local executor
Rust expression -> logical plan ---+-- stream -> incremental evaluation
                                   +-- database -> physical template
                                                   -> adapter command
                                                   -> database execution
```

**Core** defines the query language, its observable behavior and collection
execution. **Storage** translates plans into value-free templates, defines the
database adapter contract and supplies the conformance kit. **Adapters** connect
specific sources. A database adapter binds values and decodes results. The
database chooses its own physical access paths. [ADR 0013](adr/0013-an-agnostic-core.md)
describes why database details stay outside core.

## Workspace

Database adapters depend on the storage layer, which depends on core. The stream adapter
depends directly on core for plan evaluation and watcher dispatch. Core depends on
`linqr-macros` alone by default and re-exports the macros. See the
[optional column features](QUERY.md#column-types) and [provider capabilities](PROVIDERS.md#conformance-matrix).

| Path | Tier | Contents |
| --- | --- | --- |
| `core/linqr-macros` | core | `#[derive(Queryable)]` (structs and unit enums), `#[derive(Projection)]`, `q!`, `#[linqr::queries]` via `syn`, `quote` and `proc-macro2` |
| `core/linqr` | core | entity contract, capture, logical plans, query and join execution contracts, in-memory execution, grouping, plan descriptions |
| `core/linqr-fixture` | core | sample entities for the workspace's tests |
| `rules/linqr-verify` | rules | satisfiability, containment and change witnesses for [filters](QUICKSHEET.md#verify-a-filter) |
| `rules/linqr-rules` | rules | single-pass `#[rules]` (in `linqr-rules-macros`), shared-arena `Policy<T>` (`merge`), `PolicyExt`, `Validate<T>`, `triage`, `audit_slice` / `audit_async`, `explain` / `explain_with`, `compliant_filter` / `violating_filter` |
| `guard/linqr-guard` | guard | `#[guard(..)]` (in `linqr-guard-macros`), `Guard<Ctx, T>` (including `Guard::for_entity` and multi-relation `Guard::join`), `GuardDemand`, `Guarded<S, Ctx, T>` (including in-flow `AggregateSource`), `GuardContributor<Ctx>`, plan access checks, value veiling `ScalarPresenter` |
| `storage/linqr-storage` | storage | `lower_to_physical`, `lower_relation_to_physical`, `lower_join_to_physical`, `StorageRelation<Meta>`, `PhysicalTemplate` (`GroupSegment`, `PhysicalSemiJoin`, `PhysicalJoinSpec`), `PlanCompiler`, `ArtifactCache`, `StorageError`, `eval_fused_rows` / `eval_fused_multi_projected` / `eval_fused_multi_aggregate` |
| `storage/linqr-conformance` | storage | 36 capability cases, comparison by order state, 15 mutant adapters, `certify`, schema-driven row generation |
| `storage/linqr-relational` | storage (relational ring) | `table_name`, `column_name`, `#[relational(..)]`, dialect-aware `SqlChunk` compilation (`SqliteHeadless`, `SqliteChecked`, `Postgres`) including `INNER JOIN`, `EXISTS` / `NOT EXISTS`, `SELECT DISTINCT`, `GROUP BY`, `Decimal`, and `BindRecipe` parameter binding |
| `storage/linqr-document` | storage (document ring) | shared `DocumentCompiler`, `CountedDocumentCompiler`, value-free `DocPipeline` / `DocVal` with parameter and relation slots, `$lookup` joins & semi-joins, `$group`, distinct `$group`, checked `Decimal` / `i64` / `u64` / `f64` folds, and shared `ArtifactCache<DocPipeline>` |
| `adapters/linqr-sqlite` | adapter | `SqliteCompiler` (checked `i64` and `Decimal` UDFs, `GROUP BY`, joins, semi-joins, `distinct`), headless SQL / `WHERE` compilation, `SqliteDatabase`, `SqliteStore`, `AsyncSqliteDb`, `ScopedSqliteDb`, `SqliteRefusal` |
| `adapters/linqr-sqlx` | adapter & bridge | live `PgDatabase` / `AsyncPgTable` / `ScopedPgTable` over `sqlx::PgPool` plus headless `sqlx::QueryBuilder<Sqlite>` and `QueryBuilder<Postgres>` chunk binders |
| `adapters/linqr-mongodb` | adapter | `MongoCompiler` and `MongoArtifact` (built on `linqr-document`, binding BSON including `Decimal128`), synchronous `MongoDatabase` / `MongoCollection` and native async `AsyncMongoDatabase` / `AsyncMongoCollection`, `$expr` validators |
| `adapters/linqr-stream` | stream source | `Feed<S>` uses `futures-core` and `futures-util`, with optional Tokio polling. It drives a caller-supplied asynchronous stream in arrival order across container, count/exists/cardinality, single-pass $O(1)$ `AggregateSource` (including `Decimal`), watched, and micro-batch `paging` terminals |
| `adapters/linqr-fs` | filesystem source | `Entries` traverses a literal root using Tokio and `notify`. `.changes()` turns a filter plan into a `Feed` of typed membership changes. |
| `adapters/linqr-jsondoc` | adapter | `JsonDocCompiler` (built on `linqr-document`), independent JSON pipeline interpreter, `JsonDocDatabase`, `JsonDocStore`, `AsyncJsonDocDb`, `ScopedJsonDocDb` |
| `adapters/linqr-garde` | bridge | `validate_garde(&Policy<T>)` adapter mapping structural `&ColumnDef` clause metadata (including `Decimal` and `.contains(..)`) onto `garde` field paths |
| `adapters/linqr-cedar` | bridge | structured Cedar `when` emission and inbound `Filter<T>` lifting across booleans, signed/unsigned ints, strings (including `.contains(..)`), unit enums, `InSet`, and `has`-guarded `Option<T>` |
| `integration` | all | cross-adapter tests, property tests and benchmarks |
| `docs/tests` | test | `linqr-doc-tests` executes the published Rust examples with [shared fixtures](VERIFICATION.md#documentation-tests) |

Core tests stay inside `core/`. Database adapters use the intermediate representation
re-exported by `linqr-storage` and run `linqr-conformance` as a development dependency.

`Executor` and `AsyncExecutor` run single-source plans (including grouped projections) for rows,
count or existence. `AggregateSource` folds one or more `AggregateOp`s (`Count`, `Sum`, `Min`,
`Max`, `Avg`) over a single source for `.sum(..)`, `.min(..)`, `.max(..)`, `.avg(..)`, and
`.summarize(..)`. `JoinSource` supplies a deferred input to a `JoinBackend`, which
runs the joined sum. These contracts pass logical intent and let each source choose its
error type. The core supplies container conversion and exposes the same query expressions
to collection and provider callers.

### Core modules

| Module | Contents |
| --- | --- |
| `entity` | `Queryable`, `QueryableEnum`, `Field`, `ColumnType`, `FromRow`, `DecodeError`, `Schema`, `ColumnDef`, `ProxyOf` |
| `capture` | the unadorned-closure frontend: `Val<T>`, the probe driver, the decision diagram and its reducer |
| `explicit` | `Q<_>`, `Pred`, typed accessors, capture for `q!` and dispatch for `#[queries]` |
| `expression` | shared `Ex<T>` handles, typed operands, operator functions and comparison construction on `PlanArena` |
| `ir` | `Scalar`, `PlanArena`, `ExprNode`, `Plan`, `LogicalStage`, the reference evaluator, `EvalError` |
| `query` | `Query`, `LinqSource`, the `IntoFilter` / `IntoOrder` / `IntoSelect` frontend traits, slice execution, `Executor`, `Collect`, `Terminals` |
| `group` | `AggregateSource`, `Aggregates`, `PortableGroupShape`, `SummaryShape`, `GroupShape`, `Groups`, in-memory and plan-lowered `group_by` |
| `join` | relationship descriptors, flat binding scopes, the deferred join tree, and collection join execution |
| `collections` | collection sources, destinations, local scans and in-place selection |
| `question`, `cardinality` | typed answers, saved terminals and bounded decisions |
| `watch`, `paging`, `streaming` | startup facts, delivery callbacks, page state and incremental execution |
| `describe`, `inspect` | local descriptions and the contract for source planning evidence |
| `scoped` | mandatory filters that apply before caller stages |
| `value` | portable decimal, date, timestamp and UUID types |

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
decides whether a field is a primitive column, an `Option<T>`, a unit enum (one symbolic column), a nested `#[derive(Queryable)]` struct (its leaves inlined, its proxy nested), a
type alias, a user-defined `ColumnType`, or an optional feature-gated ecosystem type (`uuid`,
`chrono`, `time`). A `ColumnDef`
carries a path such as `["meta", "priority"]`. A relational adapter flattens it to `meta_priority`,
and a document adapter addresses the nested field. Expressions refer to the column by `FieldId`
and use the same tree on every executor.

A unit enum defines a variant table in declaration order. Its scalar carries a rank
and the variant table. A closure receives a `Val<E>` and `q!` receives a typed
expression. Both compare the column's rank. Query comparisons never invoke a
user's Rust ordering implementation. Use `q!` for patterns or `matches!` in a supported `#[queries]` predicate.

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
| `Decimal` | `Decimal` | `linqr::Decimal` (normalized 96-bit, scale `0..=28`; optional `rust_decimal::Decimal` feature) |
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

### One definition per operation

The frontends discover operands and control flow. [Typed expressions](../core/linqr/src/expression.rs)
define how comparisons, arithmetic, text and membership enter the plan. `PlanArena` owns
Boolean composition and negation. A captured value uses its column's `to_scalar` encoding.
A proxy overload or a generated accessor only supplies a typed operand.

For `r.have == r.want`, the arena inspects both operands. Two absent values compare equal.
A null literal becomes an absence test. Inequality negates that same meaning. A direct
integer comparison may stay compact through execution. If the plan needs an expression
tree, it binds the current literal through the same threshold normalization as a closure.
The [capture tests](../core/linqr/tests/capture.rs) compare results with Rust independently
of plan equality. See [ADR 0033](adr/0033-thin-adapters.md).

### How ordinary closures record decisions

A closure sees native flags and symbolic columns, including unit enums. Its
[generated proxy](../core/linqr-macros/src/derive.rs) exposes fields through
inline views. Rust follows `Deref` until it reaches the named field. Consecutive
flag views refine one lookup. Reaching a symbolic field cancels the candidate.
Only the destination can record a read. `Field::NATIVE_FLAG` lets Rust resolve
aliases. Nested values and joined inputs use their ordinary leaf offsets.

The [capture driver](../core/linqr/src/capture.rs) finishes a lookup at the next
independent read, symbolic decision or return. A field handle names a column
until an operation needs its expression node. A flag and an integer comparison
can enter the ordered path directly. Other operations enter as expression IDs.
The driver reuses the answer to a repeated test, including equivalent integer
thresholds such as `> 7` and `>= 8`. A nested capture saves and restores this state.
A thread-local identity distinguishes each capture. Field IDs, expression handles
and native flag lookups must belong to the active capture. The identity expires
when capture returns or unwinds. Saved plans contain only bound expressions.

Each invocation follows a known prefix and answers new tests with false. The
driver keeps that entire path, flips the last unexplored decision to true, and
replays from the start. A branch-free selector runs once. A chain of `n` flags
joined by `&&` visits `n + 1` paths. Independent decisions can require `2^n`.

One decision diagram reduces a predicate or measure to a single result and
a sort or projection to one result per slot. The replay path and diagram each
keep their first entry inline. The two Boolean constants need no entries.
A decision whose false and true branches return false and true respectively
can pass through unchanged. Independent slots stay independent. A decision that
changes no output still runs once because a subsequent projection binding
can turn it into a checked operation. Opposite answers to the same second
test recover Boolean equality or inequality through `PlanArena::compare`.
The diagram shares nodes by scanning up to eight entries, then indexes them
by hash. The resulting plan stores only expressions and bound parameters.

For example, `valid && high` reads `valid` first even when `high` is declared
first. If a projection defines `high` using division, the order determines
whether zero causes an error. Both capture paths supply that order to the
same logical operators. See [ADR 0040](adr/0040-ordered-flag-reads.md).

A probe can make 64 decisions. The total budget is 2,048 decisions, and the arena
allows 1,024 nodes and 1,024 parameters. Replay drift and exhausted budgets become
`CaptureError`. The arena carries the first refusal through composition. Execution
checks the result before reading rows, including empty sources. `try_query` and
`try_filter` let callers check at construction. User panics propagate normally.
A closure must terminate and be pure. Replay can only detect changes it observes.

A dynamic `contains_at_least` expression converts each match into a zero or a one,
adds the terms in a balanced tree and compares once against the threshold. This
keeps the expression size linear in the number of terms without adding an evaluator operation.

### `q!`: rewriting

`q!(|p| body)` expands to a closure that returns `Q<_>`. Field access becomes a typed accessor
call, operators become functions over `Ex<T>` handles, and `if` / `match` become `CaseWhen`
nodes. The closure runs once. Type errors are ordinary trait errors on the user's expression
(`OrdSem` for ordered comparison, `ExShape` for projections). `q!(Entity => |p| ..)` writes the
parameter type, so the result can be bound to a `let` and reused.

The `#[linqr::queries]` attribute can use syntax to capture an ordinary closure
when it can establish the receiver, row and operation. An opaque
receiver keeps its original method and closure. An immutable local initialized from a
recognized chain carries its source witness through the binding. Field implementations with custom proxy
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
shares its expression tree. Adding an operator to one copy detaches it on mutation.

Both capture paths can supply a `KnownExpr` for a direct field or a non-null integer
comparison. A fresh predicate can keep it inline. The collection executor can read that
representation directly. A direct aggregate selector names its source field or resolves
to the projected expression at that position. When composition, inspection or a provider
requires a tree, the engine builds the ordinary typed nodes in parameter order.
Thresholds belong to the invocation that captured them. Two calls at the same source
location can bind different values or produce different expressions.
See [ADR 0041](adr/0041-single-expression-capture.md).

- `PlanArena` interns each expression as a `TypedNode` with a `u16` ID. It derives
  the value type, nullability, checked operations and validation requirements from
  the bound operands. Field discovery and effect propagation traverse the same
  child edges. `InSet` takes a value expression and one list parameter, so a field,
  a calculation and a group key use the same membership operation.
- A composable predicate preserves short-circuit order. During execution lowering,
  the arena canonicalizes safe `And` and `Or` operands before assigning parameter
  slots. Equivalent infallible predicates can share a compiled artifact. A guard
  ahead of a checked operand keeps its place. See [ADR 0037](adr/0037-semantic-ownership.md).
- Values never appear in nodes. A captured value becomes `ExprNode::Param(ParamId)`; equal values
  share one parameter.
- `LogicalStage` is `Filter`, `Sort`, `Skip`, `Take`, `Distinct` or `Group(GroupSpec)`, kept in call order.
- `Debug` for a plan redacts parameter values.

`ExprNode` covers column `Field`s, post-group `GroupSlot { generation, slot, ty }` references,
boolean connectives, comparisons, checked `i64` and `Decimal` arithmetic, null tests, two-valued
nullable equality, `Coalesce`, `Trim`, `ByteLen`, `CharCount`, `StartsWith`, `Contains`, `InSet`
and `CaseWhen`.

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
   - Adjacent filters compose in row order. Windows preserve membership. A sort
     consumes the input offered by earlier stages. Checked work observes the
     order established by preceding sorts and the membership set by semi-joins.
   - Within a block, the latest `order_by` supplies the primary keys.
   - `Skip` and `Take` compose arithmetically inside one block. `skip(0)` is dropped.
4. Sort normalization drops redundant keys while preserving checked evaluations.
5. Demand-driven pruning strips work the terminal cannot observe ([ADR 0024](adr/0024-typed-predicates-demand-pruning-and-flow-execution.md)):
   `Count`, `Exists`, and `BoundedCount` drop non-fallible projections and prune any unwindowed
   infallible `Sort` stage (`!arena.can_error(key)`). Any windowed block, fallible sort block, or
   order-sensitive row demand receives its full effective ordering: its own keys followed by the
   keys inherited from inner blocks. A database therefore needs neither a stable sort nor an
   order-preserving subquery to produce the defined result.

`PhysicalTemplate` holds the schema, the nodes, the parameter kinds, any `GroupSegment`s
(`blocks` before each `GroupSpec` barrier), the trailing `blocks`, and the demand
(`Rows`, `First`, `Count`, `Exists`, `Aggregate(Vec<AggregateOp>)`). Post-group sort normalization
recognizes when all projected group keys of the active `GroupSpec` are covered (`UniqueDomain::Group`).
Storage records `requires_input` on each block following observable work.
A downstream predicate can be false for every row, even when that fact only
becomes known at execution. The relational compiler keeps that predicate
dependent on its input through a window expression. A database can still use
its ordinary filter path where there is no such dependency.
Each `GroupSegment` carries `must_evaluate` when its inputs, keys or folds can fail.
This includes `distinct`. The compiler consumes that stage in full before a later
filter or terminal can discard a group. A group slot reads the value produced there.
For cardinality, `projection_checks` lists the final output expressions that can fail.
Those checks apply only to the consumed prefix after the final window. Unchecked
cardinality keeps its direct path. See [ADR 0032](adr/0032-semantic-authority.md). The template is `Eq + Hash` and contains no parameter value.

`Plan::order_state` classifies a result as `UnorderedBag`, `PartialOrder` or `TotalOrder` (a sort
that includes the unique key). The classification decides how results are compared in tests.

### Inner joins and semi-joins

`Query` separates typed input bindings from the output stages. A plain source supplies itself
and carries no extra state. Multi-source inputs keep the ordered handles beside a typed
description of the branches. This description includes each branch's filters and windows,
the relationship predicate, joined filters, and whether a match is required or excluded.

`plan()` on a join returns a source-independent `JoinPlan`. A relationship query or a
projected join yields a `MultiPlan` that also owns its output stages. `bind((&orders, &items))`
supplies source handles in occurrence order. A three- or four-way join takes a flat tuple.
Nested relationships mirror the expression, for example `bind(((&orders, &items), &refunds))`
for `orders.with(items.on(..)).without(refunds.on(..))`. Row types and the backend must agree.
The same row type can occupy multiple slots. Every handle supplies its own mandatory scope
when bound. `describe()` redacts values and shows the user-authored branches. `into_parts()`
is the execution boundary, returning a resolved source and its remaining stages.

The in-memory executor indexes right equality keys and visits matching buckets in source
order. `pairs()?` and `tuples()?` can borrow rows. A joined `sum` uses the associated
`JoinBackend::Sum<V>`. Memory folds over joined rows, while stored joins send the same
aggregate demand as other queries. An asynchronous source returns a future.

`linqr-storage` lowers semi-joins and inner joins into `PhysicalTemplate` with ordered
`RelationSlot` bindings. `lower_bound_join` borrows the adapter leaves in one traversal.
The first leaf supplies the execution handle and the adapter tests binding compatibility.
The cached template carries neither collection names nor values.

## 5. Reference evaluators

The workspace checks execution at two levels.

- In [core](../core/linqr/src/ir.rs), `eval_unfused_rows` applies the logical
  stages one at a time. `eval_unfused_items` interprets the same operations
  over borrowed or owned items, moving rows through filters, sorts and windows.
  This provides a reference for the optimized collection executor.
- In [storage](../storage/linqr-storage/src/lib.rs), `eval_fused_rows` interprets
  the `PhysicalTemplate`. Comparing the results of the two interpreters checks
  that combining stages preserves the query's meaning.

### In-memory sources

`linqr::collections` implements `MemSource` for borrowed collections (`Item = &T`) and for
`Owned<Vec<T>>` / `Owned<VecDeque<T>>` (`Item = T`, built with `.into_source()`). Each source
declares the `OrderState` of its iteration order: `TotalOrder` for sequences and ordered
collections, `UnorderedBag` for hash-based ones. `to_vec()?` yields the source's own items for whole rows and owned values for projections.
`collect_into()?` selects a destination, including an owned copy from a borrowed source.
`Vec<&T>` can be queried while preserving the underlying lifetimes. In a `#[linqr::queries]`
function, a `Result<Vec<_>, _>` binding requests execution at that statement.

[Preparation](adr/0036-single-source-query-semantics.md) borrows the immutable
plan after checking capture. Collection scans and selection masks share the same
prepared recipe. The last window or checked stage determines which earlier sorts
must be preserved, including for a count. A sort can change the first observable
error even when the caller never sees the ordered rows.

A failure on a demanded row reaches the terminal through `Result`. Each member passes
through its predicates and windows before the next member is needed. A sort consumes
its stage input. A final projection runs on the rows the terminal consumes
after the windows. `count` consumes all selected rows, `exists` at most one and `is_unique`
at most two. An overflow on the second projected row fails the count and uniqueness checks
while existence succeeds after the first valid row. `at_least(0)` needs no rows.
`retain_query` computes
the selection before changing the collection. A group can hand out its owned member rows once,
enforced by the projection type.

The collection executor scans blocks of up to 64 rows. A bit in a 64-bit mask identifies a
selected row in the current block. Boolean fields and integer comparisons have native mask
functions. The derive memoizes the function per entity field. Scalar and tuple rows use the
same primitives. Direct integer comparisons bind the operator outside the row loop,
including comparisons between two fields. Null tests, nullable equality, prefixes and
substrings use typed readers. Text remains borrowed. Query preparation binds current parameters and composes masks for conjunction,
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

[Row demand](adr/0038-demand-and-completion.md) determines completion. The shared
selection recipe keeps window counters on each run. Fallible tests advance one member
at a time, including inside a private scope. An infallible native mask can inspect
a block at once. Neither the batch width nor the availability of a total determines
when a terminal may stop. Feeds resume the same selection for each arrival.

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
retains its `SumRead` register fast path. General single-pass folds use `AggregateAcc`.
The same `Mean` state serves grouped projections, whole-query averages, streams and managed
SQLite. Integers accumulate in a checked `i128` before converting the total and count to
`f64` for division. Real values also maintain a running mean with separately scaled terms
so an overflowing sum can still yield a finite mean. Enum extremes use declaration order.

## 6. Storage and adapters

### Questions and delivery

A `Question<T, K>` pairs the logical population with a typed terminal. `Answer<S>`
routes it through the same source contract as an immediate terminal. The return
type remains a native result or future. Inspection consumes the terminal demand
without executing it. A `q!` argument list reserves independent parameter slots
before capturing helpers and literals. Rebinding never mutates an issued filter.

`Observation` holds a delivery and its callbacks. A single answer announces one
output. A row cursor supplies the facts it knows. A stream of successive answers
announces no total. `FeedFold` drives counts, bounded decisions and measures with
one stream poll loop. `Changes` compares successive answers per subscription.
An invalidation stream can request fresh snapshots with the same question.
[Execution-relative observation](adr/0034-execution-relative-observation.md)

`having` compiles a grouped right branch with a key and one measure. Membership
uses the resulting key. The relation retains its original key metadata for type
checks. A qualified group exposes its key in slot zero. `linqr-verify` reads the
filter IR and asks the core evaluator for truth at representative values.
[Reusable predicates](adr/0035-reusable-predicates.md)

### Watched execution

`WatchSource` supplies output items and startup metadata to a common `RunObserver`. The
observer belongs to one execution and invokes the registered callbacks inline. Logical plans
retain their existing value semantics. Both the callbacks and the counters live outside them.
`Observation` changes type when `on_each` takes ownership of the items. Synchronous and
asynchronous collectors use the same transition. Taps borrow the item before delivery.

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
compiles one database statement or aggregation pipeline.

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

`ArtifactCache<A>` retains up to 256 shapes per cache by default. Hits update
recency. A full cache evicts the least recently used artifact on successful insertion.
A caller holding an `Arc` can finish using an evicted artifact. Positive limits and
offsets use parameter slots. Empty and unbounded windows retain their own shapes.
`stats()` reports entries, capacity, hits, misses, evictions and compilation failures.

`ExplainSource` accepts the same logical inputs as a row terminal. A provider
returns its own evidence. Database adapters lower the scoped plan and bind the
same artifact as row execution, then ask the database to plan the request.
`ExecutionPlan` keeps the redacted logical description, artifact hit flag and native
operations. Native commands, operands and rejected candidates stay in the adapter.
`on_finish` uses the ordinary watcher. Only observers requesting timing read the clock.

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
`to_scalar` produces. What a database returns (an integer for a `bool`, text for an enum, a BSON
date for a calendar day) is turned back into that scalar by the adapter's own `decode`, against
`output_types()`. A stored value that does not fit is an `Engine` error.

### Shared execution by topology

`linqr-relational` prepares `RelationalQuery` for a table, a related source or a join. One
table uses an inline binding array. A join uses the numbered table slots from storage. SQL
dialects share the checked count bound and the compiler's identifier, parameter and table
chunks. SQLite and PostgreSQL own their connections, native values, execution and cursors.

`linqr-document` compiles a physical template into cached `DocPipeline` stages. Its
`DocumentResult` identifies whole documents, projected rows, aggregates with empty defaults,
counts or existence. JSON and BSON use the same ordered column names. JsonDoc interprets
the stages locally. MongoDB binds the pipeline to BSON and manages its cursor.

Checked Boolean operands compile to ordered conditional expressions. Where an optimizer
could move a filter ahead of a required sort or group, the relational compiler uses
a full-frame window and the document compiler reuses the exact-total window. Scalar
terminals consume checked projections on the server. No row fetch is required to verify
a count. See [ADR 0031](adr/0031-observable-query-semantics.md).

For a checked final projection over an ordered or windowed input, `linqr-relational`
renders the input block first. The outer query evaluates the projection on the selected
rows. A counted cursor computes `COUNT(*) OVER ()` on the selected rows, outside
the final offset and limit. The adapter reads that number directly. An unbounded
selection with an infallible projection needs no extra boundary. Count checks every
selected row. Existence checks the first selected row.

PostgreSQL widens narrower operands before logical `i64` arithmetic. The SQLx reader
owns its worker while waiting for startup facts, so dropping a pending page or watch
cancels queued work. Managed SQLite passes finite floats through `json_each` as signed
integer bit patterns and decodes them before membership comparison. Headless SQLite
refuses float membership because it lacks that decoder.

Fixed-point division requires a quotient representable by LinqR Decimal. Core, managed
SQLite and JsonDoc report zero divisors, inexact division and overflow separately.
PostgreSQL and MongoDB refuse that expression. Headless SQLite also refuses checked
integer and Decimal arithmetic requiring the managed connection's functions.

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
  Source scopes are sealed before wrapping. The guard and group fold use
  `GroupSpec::aggregates` to identify every member computation. A count can skip
  pure output fields while still demanding the inputs of each grouped measure.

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

### Filesystem queries and live changes

[One intent, one plan](adr/0029-canonical-predicates-and-filesystem-changes.md) keeps
adapter vocabulary at capture time. `matching(p)` calls `query(|f| f.matches(p))`, which
selects `f.path.matches(p)`. The adapter supplies the component separator. The only core
operation involved is a parameterized text predicate, valid on any string field. The root,
entry kind and OS resources belong to the source. The plan can run against a Vec of entries.

`linqr-stream::RowStream` gives `Feed` a fallible open and row poll. Ordinary `Stream`
inputs use a blanket implementation. A filesystem input starts a worker on demand and sends
rows over a bounded channel. Scans use the feed terminals directly. Finite sorts and groups
buffer the tree and use the existing reference evaluators. Only a known selected count
enables output percentages. Dropping the receiver unblocks a producer and wakes an idle worker.

Subscriptions share a `notify` watcher by canonical root. Each subscriber registers
before the baseline walk and owns a bounded invalidation queue, selection and retained
matches. Each matching entry starts as an addition. Initial and subsequent comparisons
use the shared transition function. `StreamingStages` evaluates each candidate. A change refreshes the affected
path or subtree. Deletions use the retained metadata. Overflow and a 30-second
recovery interval trigger a full reconciliation. The adapter coalesces notifications
in short bursts and sends `Change` rows through `Feed`. Dropping the last subscriber
releases the OS watcher.

## 7. Conformance

`linqr-conformance` gives a `ConformanceTarget` seed rows, a template and bound parameters.
The target implements rows, count and existence, and overrides `execute_aggregate`,
`execute_projected`, and `execute_multi_projected` to certify `CheckedSum`, `CountAndCheckedSum`,
`WholeQueryExtremesAndAvg`, `GroupByAggregate`, `DistinctStage`, `DecimalColumnAndArith`,
`ExactDecimalDivision`, `SemiJoinWithWithout`, and `InnerJoinProjectAndGroup`. The kit checks results, expected errors, and
15 sabotage mutants across all 36 capabilities.

- Outcomes are `Verified`, `Unsupported` or `Failed`. A driver may refuse an optional capability;
  it may not refuse a mandatory one.
- A `TotalOrder` result is compared as a sequence, anything else as a multiset.
- Each mutant changes the template passed to the real driver. Mutations include dropping
  filters, reversing sorts, ignoring offsets, evaluating projections on discarded rows,
  reordering enums and skipping checked division under group cardinality. `certify` requires
  the real driver to pass and every mutant to fail on the capabilities it sabotages.

The [algebra suite](../integration/tests/algebra.rs) generates pipelines and compares
execution paths. The [independent Rust property](../integration/tests/algebra/observable.rs)
computes expected values and errors with ordinary Rust loops, collections and checked
operations. It exercises both capture frontends on Vec, JsonDoc, managed SQLite and the
live PostgreSQL and MongoDB servers. Set `LINQR_REQUIRE_LIVE_DATABASES=1` to require
both live fixtures. `PROPTEST_CASES` controls the number of cases per property. See
[ADR 0006](adr/0006-non-vacuous-tck-and-multi-oracle-verification.md).
