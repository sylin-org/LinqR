# Architecture

LinqR has three parts with one-way dependencies between them:

```text
 frontend                      plan                               driver
 --------                      ----                               ------
 #[derive(Queryable)]   ->   Plan<T>                    ->   PlanCompiler::compile(&PhysicalTemplate)
 |p| ..   (probed)           ordered LogicalStages           artifact (SQL text, document pipeline)
 q!(|p| ..) (one run)        lower_to_physical(..)           bind &[Scalar], execute, decode rows
                             PhysicalTemplate + &[Scalar]
```

A frontend knows nothing about engines. A driver knows nothing about closures. The plan and the
template between them are plain values.

## Workspace

Two tiers. Dependencies point from `adapters/` to `core/`, never the other way.

| Path | Tier | Contents |
| --- | --- | --- |
| `core/linqr-macros` | core | `#[derive(Queryable)]` (structs and unit enums), `#[derive(Projection)]`, `q!` |
| `core/linqr` | core | entity contract, both capture frontends, `Plan`, `Query`, lowering, reference evaluators, in-memory execution, driver contract |
| `core/linqr-conformance` | core | capability cases, comparison by order state, mutant drivers, `certify`, fixture entities |
| `adapters/linqr-sqlite` | adapter | `SqliteCompiler`, `SqliteStore`, `AsyncSqliteDb`, `ScopedSqliteDb` |
| `adapters/linqr-mongodb` | adapter | `MongoCompiler`, `MongoArtifact`, `MongoCollection`, `ScopedMongoCollection`, server discovery for the live suites |
| `adapters/linqr-jsondoc` | adapter | `JsonDocCompiler`, pipeline interpreter, `JsonDocStore`, `AsyncJsonDocDb`, `ScopedJsonDocDb`; a reference engine for tests |
| `integration` | both | cross-adapter tests, property tests, benchmarks, the README doctest |

An adapter uses the public items of `linqr::driver` and nothing else. When an adapter needs
something the contract lacks, the contract is extended deliberately, for every adapter; nothing
is added to the core for one engine.

`linqr` depends on `linqr-macros` and nothing else. Providers depend on `linqr` and their engine.
`linqr-conformance` depends on `linqr` only (public API), and is a dev-dependency of
each provider. `linqr` uses the conformance fixtures in its own tests as a dev-dependency.

Modules of `linqr`:

| Module | Contents |
| --- | --- |
| `entity` | `Queryable`, `QueryableEnum`, `Field`, `ColumnType`, `FromRow`, `Schema`, `ColumnDef`, `ProxyOf` |
| `capture` | the unadorned-closure frontend: `Val<T>`, the probe driver, the decision diagram and its reducer |
| `explicit` | runtime support for `q!`: `Ex<T>`, `Q<_>`, `Pred`, operator functions |
| `ir` | `PlanArena`, `ExprNode`, `Plan`, `LogicalStage`, `lower_to_physical`, `PhysicalTemplate`, `QueryBlock`, evaluators, errors, `PlanCompiler`, `ArtifactCache` |
| `query` | `Query`, `LinqSource`, the `IntoFilter` / `IntoOrder` / `IntoSelect` frontend traits, slice execution, `DriverSource`, `Collect`, `Terminals` |
| `driver` | re-export of everything a provider author needs from `ir` and `query` |

## 1. Entities and schema

`#[derive(Queryable)]` generates, for `struct Ticket`:

- a `Schema`: table name, one `ColumnDef` per leaf column, and the optional unique key;
- `TicketProxy`, the value a query closure receives, and `TicketFields`, typed column accessors
  used by `q!`;
- `FromRow`, the conversions between a row and its `Scalar`s, and `duplicate`, which builds an
  equal row column by column.

`Queryable` is the only trait an entity needs. It has no `Clone`, `Copy`, `Eq` or `serde`
supertrait: where the engine must copy a row it calls `duplicate`, and providers read and write
rows through the schema. The table name defaults to the type name in snake case, plural; the key
defaults to the field `id`. `#[linqr(table = "..")]`, `#[linqr(key)]` and `#[linqr(val)]`
override the defaults.

A `FieldId` is a leaf index. The derive classifies a field by its type name when that is a
built-in column type (`bool`, `u64`, `i64`, `String`, `Option<_>`). Any other type must derive
`Queryable` itself, which also implements `Field` for it; the containing struct's generated code
goes through `Field`, so the trait system, not an attribute, decides whether the field is an
enum (one column, one native proxy value) or a nested struct (its leaves inlined, its proxy
nested). Every `ColumnDef` carries both a flattened `name` (`meta_priority`) and a `path`
(`["meta", "priority"]`). Relational providers use the name, document providers the path. The
expression tree refers to `FieldId` only, so it is the same tree for both.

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
adapters return `DataDomainError::NonFiniteFloat`.

The derive recognizes the built-in scalar types by name. `Timestamp`, `Date` and `Uuid` are not
on that list: they implement `Field`, as enums do, so any type that implements `Field` and
`ColumnType` is a column without a change to the derive (`core/linqr/src/value.rs`).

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

## 3. `Plan<T>`

A plan is an expression arena, an ordered list of stages and an optional projection.

- `PlanArena` interns `ExprNode`s (hash-consed, `u16` ids) and stores each as a `TypedNode`
  whose `ValueType` (kind and nullability; for an enum, its variant table) is computed once, when
  the node is interned, from the schema, the parameter kinds and the operand types. `And` / `Or` operands are flattened,
  deduplicated and sorted by structural comparison of interned nodes, without allocating keys.
  Commuted conjunctions, De Morgan forms and mirrored comparisons intern to the same node.
- Values never appear in nodes. A captured value becomes `ExprNode::Param(ParamId)`; equal values
  share one parameter.
- `LogicalStage` is `Filter`, `Sort`, `Skip` or `Take`, kept in call order.
- `Debug` for a plan redacts parameter values.

`ExprNode` covers boolean connectives, comparisons, checked integer arithmetic, null tests,
two-valued nullable equality, `Coalesce`, `Trim`, `ByteLen`, `CharCount`, `StartsWith`, `InSet`
and `CaseWhen`.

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
5. Each windowed block, and the last block, receives its full effective ordering: its own keys
   followed by the keys inherited from inner blocks. An engine therefore needs neither a stable
   sort nor an order-preserving subquery to produce the defined result.

`PhysicalTemplate` holds the schema, the nodes, the parameter kinds, the blocks and the demand
(`Rows`, `First`, `Count`, `Exists`). It is `Eq + Hash` and contains no parameter value.

`Plan::order_state` classifies a result as `UnorderedBag`, `PartialOrder` or `TotalOrder` (a sort
that includes the unique key). The classification decides how results are compared in tests.

## 5. Reference evaluators

`linqr` contains two independent in-memory evaluators:

- `eval_unfused_rows` applies the logical stages one at a time. It defines the meaning.
  `eval_unfused_items` is the same interpreter over items that are or borrow the entity (`&T` or
  `T`): rows are filtered, sorted and windowed by move and none is copied. In-memory sources
  execute it.
- `eval_fused_rows` interprets a `PhysicalTemplate`. Agreement between the two checks the fuser.

### In-memory sources

`linqr::collections` implements `MemSource` for borrowed collections (`Item = &T`) and for
`Owned<Vec<T>>` / `Owned<VecDeque<T>>` (`Item = T`, built with `.into_source()`). Each source
declares the `OrderState` of its iteration order: `TotalOrder` for sequences and ordered
collections, `UnorderedBag` for hash-based ones. A query over a `MemSource` is an iterator
(`MemIter`): stages run when it is created, and each item is projected, moved or duplicated when it
is requested. Borrowed destinations (`Vec<&T>` and the like) exist only for `Item = &T` and an
un-projected query, which is how the type system keeps a projection from being collected as
references. `retain_query` evaluates the filter stages of a one-stage plan per element.

### Grouping

`linqr::group` implements `group_by` for in-memory sources. `Grouped<S, K>` holds the source, the
plan of the stages written before it, and the key's expression nodes, lowered into the plan's
arena by the same projection capture `.select` uses (so both frontends work and a key may be a
tuple or computed).

Execution runs the plan, then reads the surviving rows once. Each row's key is evaluated to
scalars and looked up in a hash index; keys are therefore compared as the engine compares values
and a key type needs no trait of its own. Groups are kept in order of first appearance.

What is kept per group is decided by a `GroupShape`: `g.key`, `g.count()`, `g.sum(..)`,
`g.min(..)`, `g.max(..)`, `g.rows()`, or a tuple of those. Each slot has an accumulator that
observes every member; only `Rows` stores the member itself. A destination that wants members
(`Groups`, a map of `Vec`s, iteration) is the projection `(g.key, g.rows())`. The closure given
to `.select` on a grouped query is plain builder code that runs once; the aggregate expressions
inside it are ordinary captured closures.

`Groups<K, M>` is the read-only result: entries in order, an index from key scalars to entry,
and `get` returning `Members`, a slice wrapper that is itself a source when the members are
references.

A grouped query is not a `Plan` stage and has no physical template; adapters cannot run one.

## 6. Drivers

A provider implements two things.

**`PlanCompiler`** turns a template into an artifact:

```text
trait PlanCompiler { type Artifact; fn compile(&PhysicalTemplate) -> Result<Artifact, Unsupported>; }
```

`ArtifactCache<A>` stores artifacts keyed on the template. Because the template is value-free, a
hit is correct for any parameter values.

**`DriverSource`** makes a handle queryable:

```text
trait DriverSource: LinqSource {
    fn fetch<Out: FromRow>(&self, plan: &Plan<Entity>, demand: TerminalDemand) -> Result<Vec<Out>, DriverError>;
    fn count(&self, plan: &Plan<Entity>) -> Result<usize, DriverError>;
    fn exists(&self, plan: &Plan<Entity>) -> Result<bool, DriverError>;
}
```

The handle lowers the plan itself. A scoped handle passes its private scope to
`lower_to_physical`; the scope is never handed to `linqr` or to the caller. `linqr` supplies the
rest for any `DriverSource`: awaiting a query into `Vec`, `VecDeque`, `Option`, `HashSet`,
`BTreeSet`, `HashMap` or `BTreeMap` (`Collect`), the blocking `.to_vec()` / `.first()`, and
`.apply(&plan)`.

### `linqr-sqlite`

`SqliteCompiler` renders one `SELECT` per block, nested as derived tables, with `?N`
placeholders and a list of bind recipes (direct, escaped `LIKE` prefix, JSON array for `IN`).
Nullable equality uses `IS` / `IS NOT`. Enum-typed expressions in sort keys and ordered
comparisons are wrapped in a `CASE .. WHEN 'Low' THEN 0 ..` rank. Values outside SQLite's
domain (`u64` above `i64::MAX`, strings with an embedded NUL) are rejected as
`DataDomainError` before execution.

### `linqr-jsondoc`

`JsonDocCompiler` renders a list of `Match`, `Sort`, `Skip`, `Limit`, `Project`, `Count` and
`Exists` stages over a `DocExpr` tree with dotted paths; `JsonDocArtifact::to_json` prints it in
MongoDB style. Blocks map to stages one to one. A separate interpreter runs the pipeline over
`serde_json::Value` documents; it shares no evaluation code with `linqr`. Documents are built
from the schema (`to_document`: one value per column at its path) and entity rows are read back
the same way (`from_document`); projected rows are decoded value by value.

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
  `DataDomainError::EmbeddedNul`; an ordinary string value with a NUL is sent and compared
  exactly. `$strLenBytes` and `$strLenCP` raise an error on null and are wrapped in `$cond`.
- **Integers.** BSON has no unsigned 64-bit integer: a `u64` above `i64::MAX` is refused at bind
  and at `to_document`. Division is `(a - a mod b) / b` converted with `$toLong`, because
  `$divide` yields a double.

`MongoCollection<T>` wraps the driver's synchronous collection and runs each command on a scoped
helper thread, so a query can be awaited inside an async runtime; the calling thread blocks until
the server answers. `scoped` returns a `ScopedMongoCollection<T>` whose private scope is the
pipeline's first `$match`. Documents are written and read through the schema, as in
`linqr-jsondoc`; projected rows are
decoded value by value.

### What the template carries for drivers

Every node is a `TypedNode { ty: ValueType, op: ExprNode }`. A driver reads
`PhysicalTemplate::ty(id)` to learn in constant time whether an expression is nullable and, for
an enum, its variant table in declaration order (`EnumMeta`, with `rank(name)`). All three
compilers rank enum sort keys and ordered enum comparisons from it; none inspects a subtree.

## 7. Conformance

`linqr-conformance` drives a `ConformanceTarget` (three methods: rows, count, exists, each given
a seed, a template and parameters) through one case per capability and compares against
`eval_unfused_rows`.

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
