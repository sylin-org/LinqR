# Architecture

This document describes the current implementation; for planned and exploratory work, see the [roadmap](ROADMAP.md).

Consider a [saved question](QUERY.md#rules-plans-and-questions) that sums points on open, unassigned tickets. Each source runs the same question differently:

| Source | Work performed | Result delivered |
| --- | --- | --- |
| `Vec<Ticket>` | The collection executor filters rows and accumulates the total in one pass. | A scalar total or an evaluation error. |
| SQLite table | The adapter compiles and binds a SQL statement. SQLite filters and aggregates inside the database. | A scalar or a `StorageError`, which can carry the evaluation error. |
| `Feed<Ticket>` | The stream adapter folds matching arrivals into the running total. | With `running()`, the first answer and each subsequent change. |

## Execution paths

`#[derive(Queryable)]` describes a row type, and plain closures and `q!` build the same typed logical plan. The question fixes the answer shape. The bound source determines whether the terminal returns a result or a future.

```text
Rust closure or q! ──────────────────────┐
text → Codec → WireQuery ← JSON          │
                   └─ wire compilation ──┤
                                         ▼
                          typed operation + source grants
                                         │
                           checked binding and execution
                             ├─ collection → local evaluation
                             ├─ feed → ordered arrival scan
                             └─ storage → template + bindings → driver
```

A filter can also be evaluated on one entity, compared with a proposed
replacement or registered with a standing-query router. These operations
use the captured predicate without opening a source.

## Embedding LinqR

Start with the smallest interface the caller needs.

| Input | Existing path | Responsibility of the application |
| --- | --- | --- |
| Rust expression | `Rule`, `Plan` or `Question` bound with `on` or `ask` | Provide the source and any mandatory scope |
| Text | [`Codec::decode`](../adapters/linqr-codec/README.md) resolves a registered entity and returns a `DecodedQuery` | Dispatch to the typed source and handle or reject each host clause (`ClauseBag::reject_unhandled`) |
| JSON or decoded text | [The permit compiles a rule, bounded question or complete keyed selection](../adapters/linqr-wire/src/exec.rs). `source.ask(&question)` executes the selected terminal. | Authenticate, choose limits and deliver the presented answer. Use the same grant for discovery. |

[`Questions`](../adapters/linqr-wire/src/exec.rs) describes what a caller
can ask. Its field list intersects the grant with predicate, bounded answer
or complete membership requirements. The [text catalog](../adapters/linqr-codec/src/lib.rs)
indexes those fields for parsing, help and spelling suggestions. The tool
descriptor uses the same fields for the input grammar and projected rows.
`permit.schema()` describes the general grant, which may allow more uses
than a particular tool. Only the permit chooses the budget. Prepared
requests retain it through execution. Both typed and wire questions apply
their permit through `under`, preserving restrictions on the actual source.

A bound `Console` checks the entity and passes decoded input to the same
compiler as `questions.json(input)?` for JSON text or a decoded value.
A host `Clause` carries syntax and help through registration, parsing and
discovery. Custom clauses require explicit handling. `HotCodecCache` stores decoded commands by entity, input and
epoch. Rebuild indexes and change the cache epoch when grants change.
A cached command still requires compilation. Presentation applies the
effective source grant, including veils, before the host selects a format.

### What is changing?

| Observation | Mechanism | State and lifetime |
| --- | --- | --- |
| Progress of a single run | `Monitor`, `Observe` | One execution, through finish, error or cancellation |
| Running answer over arrivals | [`Feed::running`](../adapters/linqr-stream/README.md) | A fold over the accepted prefix of one feed |
| Current answer after invalidation | [`follow`](SCENARIOS.md#19-render-a-total-and-follow-updates) | Initial run plus one serialized refresh per signal, suppressing consecutive equal answers |
| Keyed snapshots and ordered changes | [`Changes`, `changes(capacity)?`, `KeyedView::follow`, `KeyedView`](../adapters/linqr-stream/src/keyed.rs) | One visible map per subscription, bounded by `max_rows`. An initial `Baseline` precedes atomic batches (exits first, then entries and modifications in key order). Watches coalesce pending invalidations. Hosts can [alternate complete answers and CDC](../adapters/linqr-stream/README.md#continuing-a-change-log-with-a-complete-answer). A CDC gap reports `HistoryLost`. |
| Explicit-time sliding window counts | [`Feed::window`](../adapters/linqr-stream/src/window.rs) | Caller-supplied UTC `Timestamp` arrivals and monotonic ticks over `(t - window, t]`, identical across `Feed::new` and `Feed::replay`, refusing late arrivals, clock regression, budget overflow, and missing final ticks |
| Membership of an edited entity | `Delta::matching(&rule, before, after)?` or `selection.change(before, after)?` | `Delta::matching` compares whole rows under the rule. A keyed wire selection compares visible keys and presented values. |
| Many filters over the same change | [`Router::route_pair`](../core/linqr/src/router.rs) | Get the matching sides per subscription. Use `route_cdc` for whole-row changes. |
| Membership of a directory | [`Entries` and filesystem changes](SCENARIOS.md#16-which-rust-files-change) | The adapter maintains an inventory keyed by relative path |

`running()`, `window(duration, capacity)` and `follow(signals)` supply the
population and timing. The standard terminals build the same question on
each source. `Changes` owns the input, delivery limit, poll budget and
comparison state. A scalar keeps its previous value. A `KeyedView` keeps
the permitted map. Explicit ticks yield a count even when the count stays
equal, since the tick itself is part of the answer.

These operations have different meanings for the same edit. Suppose an open
ticket changes only in a field hidden from a listener. A monitored query
reports each row it yields. A whole-row filter can report a modification.
The listener's visible value stays equal, so its keyed watch sends nothing.
The watch still records the new revision.

The router keeps the selected index triggers for each filter and uses them
both to register and to remove it. Single rows and change pairs share candidate
selection. `route_pair` checks both sides against each candidate rule in
subscription order. A hit can contain two equal rows. Pass the matching
sides to `selection.change(was, now)?`. The selection checks the actual
rows against its grant and compares only the permitted key and presented
values. `route_cdc` compares whole entities, including fields a projection
could omit. A single listener can skip routing entirely.

[`Delta::between`](../core/linqr/src/ir/plan.rs) classifies absence, entry,
exit and modification. For one source edit, pass the result directly to
`view.advance(&selection.identity(source, epoch), rev, selection.change(before, after)?)?`. For a transaction,
collect the changes per listener and advance every view once. The final
comparison per key suppresses edits that cancel and splits key moves into
an exit and an entry. A view with no matching edits still accepts the
revision via `view.unchanged(&selection.identity(source, epoch), rev)?`.

For a keyed subscription the host chooses the read **before acquisition**. Only the
host knows whether a complete answer is already available, whether the log covers
the next revision and what either read costs. Each path must enforce the same
row scope and projection before passing visible values to `linqr-stream`.

The stream adapter owns the visible map, revision checks and ordered deltas.
A complete answer proves that absent keys have left. A change batch says
nothing about untouched keys. Both inputs can continue one subscription,
and a missing log revision requires recovery. [Host policy measurements](VERIFICATION.md#host-policy-m64)
show how source costs affect that choice.

### Crate boundaries

The core crate (`linqr`) owns the query language, observable semantics, collection execution, `Rows` / `Monitor`, `#[rules]` / `Policy<T>`, `Guard` / `Permit<'_, T>`, `verify`, and `Router<T>`. The store tier (`linqr-store`) lowers plans and join DAGs into value-free templates, provides the shared `Db<D>` / `Dataset<D, T>` driver shells, compiles SQL (`feature = "sql"`, including `pgvector` and `IndexDialect::advise_indexes`), document pipelines (`feature = "doc"`), columnar projection and row-group pruning plans (`feature = "columnar"`), key-value access plans with order-preserving key encoding (`feature = "kv"`), and vector search pre-filter / Top-K plans (`feature = "vector"`), and pairs with `linqr-conformance`. Adapters connect concrete engines, live streams, filesystems, policy languages, and wire boundaries. See [ADR 0013](adr/0013-an-agnostic-core.md) and [ADR 0043](adr/0043-minimalist-ddd-topology-and-unified-execution.md).

## Workspace

Database adapters depend on `linqr-store` and `linqr`. `linqr` depends only on `linqr-macros`
by default, and `linqr-store` depends only on `linqr` and optional `linqr-store-macros`.

| Path | Tier | Contents |
| --- | --- | --- |
| `core/linqr-macros` | core | `#[derive(Queryable)]` (>128-column direct proxy fields, `Option<Nested>`, unit enums with optional `rename_all`/`rename`), `#[derive(Projection)]` (value constructors without `*Proj` leak), `q!` (single- and multi-row), `#[rules]` (`#[must]` / `#[should]`), `#[guard(..)]` |
| `core/linqr` | core | entity contract, capture, logical plans (`ScalarRow`, backward column pruning), `Rows` / `Chunks` / `Monitor`, `seek_after`, composite & `left_join`, `Rel<A, B>`, in-memory execution, `policy`, `guard` (`Permit<'_, T>`), `verify`, `router` (`Router<T>`) |
| `core/linqr-fixture` | core | sample entities for workspace tests |
| `storage/linqr-store` | storage | value-free `PhysicalTemplate`, `lower_to_physical`, `lower_join_to_physical`, `ArtifactCache`, `StorageError`, universal `Db<'a, D>` / `Dataset<'a, D, T>`, `sql` compiler (`pgvector` + `IndexDialect::advise_indexes`), `doc` pipeline compiler, `columnar` projection/row-group pruning compiler, `kv` order-preserving key-access compiler, `vector` pre-filter/Top-K search compiler, fused reference evaluators |
| `storage/linqr-store-macros` | storage | `#[relational(..)]` table and column naming attribute |
| `storage/linqr-conformance` | storage | Capability cases, order-state comparison, mutation checks, `certify` and `certify_async`, schema-driven row generation |
| `adapters/linqr-sqlite` | adapter | zero-Tokio, zero-`serde_json` `Sqlite` (`in_memory`, `open`), `SyncDriver` and `AsyncDriver` (one cursor for both), checked integer/float/decimal/vector UDFs, Unicode case folding, headless `compile_sqlite` |
| `adapters/linqr-sqlx` | adapter & bridge | `Postgres` (`pool`, `tx`, `connect`, `.with_pgvector()`) and `SqlxSqlite` (`pool`, `tx`) over `sqlx`, plus `sqlx::QueryBuilder<Sqlite>` and `QueryBuilder<Postgres>` chunk binders |
| `adapters/linqr-jsondoc` | adapter | `serde_json`-backed in-process document store (`JsonDoc::new()`) interpreting `linqr_store::doc::DocPipeline` |
| `adapters/linqr-mongodb` | adapter | `Mongo` (native async) and `MongoSync` (sync) over `linqr_store::doc`, BSON `Decimal128`, `$lookup` composite & left joins, `$expr` collection validators |
| `adapters/linqr-parquet` | adapter | pure-Rust Apache Parquet and Arrow `RecordBatch` adapter (`Parquet::in_memory`, `Parquet::open_dir`) over `linqr_store::columnar` with `ProjectionMask` and row-group pruning |
| `adapters/linqr-redb` | adapter | pure-Rust embedded single-file and in-memory `redb` key-value adapter (`Redb::in_memory`, `Redb::open`) over `linqr_store::kv` with B-tree key pushdown |
| `adapters/linqr-qdrant` | adapter | pure-Rust Qdrant REST vector adapter (`Qdrant::connect`) over `linqr_store::vector` with pre-filtered `/points/query`, `SearchMode::Exact` default, and opt-in HNSW `SearchMode::Approximate` |
| `adapters/linqr-stream` | stream source | `Feed<S>` (`RowStream`), single-pass $O(1)$ aggregates, `Rows` / `Chunks` cursors, `running()` live totals, `follow` invalidation refresh, `KeyedView::snapshots` / `changes(capacity)?` / `KeyedView::follow` / `KeyedView`, and explicit-time `Feed::window` |
| `adapters/linqr-fs` | filesystem source | `Entries` directory traversal and `notify`-backed `.changes()` live membership feed |
| `adapters/linqr-garde` | bridge | `validate_garde(&Policy<T>)` mapping structural `&ColumnDef` clause metadata onto `garde` field paths |
| `adapters/linqr-cedar` | bridge | structured Cedar `when` emission and partial-evaluation `Rule<T>` lifting |
| `adapters/linqr-wire` | boundary | `Questions`, request validation, JSON Schema and MCP discovery, `PreparedAnswer` and complete `KeyedSelection` questions, checked insert presentation |
| `adapters/linqr-codec` | boundary | `Codec`, `DecodedQuery`, host clauses (`ClauseBag::reject_unhandled`), canonical formatting, grammar descriptions, `HotCodecCache` and complete answer writers |
| `integration` | all | cross-adapter tests, 20,000-case live-database multi-oracle property tests, and benchmarks |
| `integration/live` | test | Private MongoDB and PostgreSQL connections and reusable fixtures for tests and benchmarks |
| `integration/edition-2021` | test | `linqr-edition-2021` calls every macro from a 2021-edition crate |
| `docs/tests` | test | `linqr-doc-tests` runs the Rust examples from the README, the guides and the [wiki](wiki/Home.md) |

### Core modules

| Module | Contents |
| --- | --- |
| `entity` | `Queryable`, `QueryableEnum`, `HasKey` (1..=8 `#[linqr(key)]` fields or `id`), `Field`, `OptionalField`, `ColumnType`, `FromRow`, `RowAccess`, `Schema`, `ColumnDef`, `ProxyOf` |
| `capture`, `explicit`, `expression` | unadorned-closure probe driver & MDD reducer, `q!` single- and multi-row AST lowering, typed `Ex<T>` operators |
| `ir` | `#[non_exhaustive]` `Scalar`, `ScalarRow`, `PlanArena`, `ExprNode`, `Plan`, `LogicalStage`, backward `needed_fields`, reference evaluator |
| `query`, `seek` | `Query`, `LinqSource`, `Rule<T>` (`&`, `\|`, `!`, `matches`), `Delta::matching`, `IntoFilter` / `IntoOrder` / `IntoSelect`, stateless keyset `Cursor` / `SeekPage` (`seek_after`) |
| `exec`, `rows`, `monitor` | source-directed terminal answers, pull-based `Rows` / `Chunks`, `Monitor` / `Observe` / `RunFacts` / `Progress` / `RunReport` |
| `group`, `join`, `seam` | `GroupBy` (`group_by`), `Group` for both `aggregate` and grouped projections, server-pushed `GroupSpec`, `Rel<A, B>`, `join` and `left_join` for pairs, `with` and `without` for parent rows, bounded cross-source joins with `locally((left, right), max_rows)` |
| `collections` | 64-row bitmask scans, prefix first-hit seeking, associative `i128`/`u128` `.sum()`, zero-copy borrows and `retain_matching` |
| `policy`, `guard`, `verify`, `router` | `#[rules]` / `Policy<T>` (`audit`, `Policy::only`, `passing`, `failing`), `Guard` / `Permit<'_, T>`, interval & string/enum/field-chain `verify` (`Witness::materialize`, `audit_rules`), sub-linear `Router<T>` standing-query & CDC router |

## 1. Entities, proxies and column types

`#[derive(Queryable)]` generates `Schema`, the query proxy, `Fields` accessors for `q!`,
`FromRow`, and `duplicate`. Non-boolean known column fields sit directly on the generated proxy
without recursive `Deref` chains, so entities with 150+ columns compile under Rust's default
recursion limit. `Option<Nested>` fields automatically expose nullable leaf paths through
`OptionalField`.

Both frontends build proxies from the same column offsets. A join places the
right input after all leaves of the left input, recursively. Each `q!` capture
owns one arena for all inputs. A nested capture restores its caller on return
or unwind. A custom `Field` builds a proxy with `Val::field(FieldId(base))`
and leaves expression interning to capture.

`Rule<T>` is a plan in predicate mode. Sorting or windowing changes its
mode, so only a condition can be applied to one row. `source.query(rule.test())`
shares its existing plan. An embedded `rule.test()` imports the predicate
at the current stage. Field references shift to the correct side of a
join or resolve to the current projection. A preceding window stays in
place. `T::value` supplies the row type and returns the closure unchanged,
so `source.query(&ready)` captures the inputs at each use. File patterns
use the same path through `query(|f| f.matches(pattern))`.

A [policy](../core/linqr/src/policy.rs) names ordinary rules. Its declarations
share their captures across policy composition, severity selection and saved
audits. Each rule keeps its own bound values. Duplicate detection compares
expression structure and values across captures. Verification borrows the
same rules. `passing()` conjoins required checks in declaration order and
`failing()` negates that rule. The audit question carries the policy as its
terminal and pushes the complement of **all** checks to the source.

A terminal can still need a field absent from the selection. If the first
check always fails, selection needs no further tests, yet an independent
warning may still need to read and describe a classified value. The
[grant](../core/linqr/src/guard/permit.rs) checks the union of plan and
terminal uses before publishing access. A host can seal any row rule
before the caller’s stages. Only the host chooses which rules are mandatory.

`aggregate` and grouped `select` lend the same row proxy through `Group`.
The result type fixes the operations. Ordinary projection capture traces
their operands, including conditional expressions. The capture identity
and thread must match for every slot on every path. A foreign slot fails
before the plan can read a row.

Tuples and named projections emit the same `GroupSlot` values. A global
question keeps the aggregate operations. A grouped projection can also
emit its keys. Only an in-memory group can keep its members. The completed
plan can cross threads without repeating ownership checks for each row.

A join supplies a proxy for each role. `IntoFilter` and `IntoSelect`
capture their expressions against the combined schema. A joined sum uses
the same terminal as a sum over one source.

`#[derive(Projection)]` generates both row decoding and a value-namespace constructor function
`Summary(..)` so plain closures (`|t| Summary(t.id, ..)`) and `q!` (`Summary { id: t.id, .. }`)
share the exact struct name without leaking `*Proj` wrapper types.

| `ColType` | `Scalar` | Rust types |
| --- | --- | --- |
| `Bool` | `Bool` | `bool` |
| `I64` | `I64` | `i64`, `i8`, `i16`, `i32`, `u8`, `u16`, `u32` (checked arithmetic & range-checked decoding) |
| `U64` | `U64` | `u64` (checked arithmetic) |
| `F64` | `F64(Real)` | `f64`, `f32` (total finite order, `-0.0 == 0.0`, checked finite `+ - * /`) |
| `Decimal` | `Decimal` | `linqr::Decimal` (normalized 96-bit, scale `0..=28`; optional `rust_decimal`) |
| `Text` | `Str` | `String`, `char` (`starts_with`, `ends_with`, `contains`, `to_lowercase`, `to_uppercase`, `icontains`, `istarts_with`, `iends_with`, `ieq`, `trim`, `len`, `chars().count()`) |
| `Bytes` | `Bytes` | `Vec<u8>` (byte-wise order) |
| `Timestamp` | `Timestamp(i64)` | `linqr::Timestamp` (UTC microseconds; optional `chrono` / `time`) |
| `Date` | `Date(i32)` | `linqr::Date` (days since 1970-01-01; optional `chrono` / `time`) |
| `Uuid` | `Uuid(u128)` | `linqr::Uuid` (byte-wise order; optional `uuid`) |
| `Vector(u16)` | `Vector(VectorData)` | `linqr::Vector<N>` (`1 <= N <= 65535`, finite `f32`, `-0.0 == 0.0`, exact `l2_distance`, `cosine_distance`, `inner_product`) |
| `Sym` | `Sym` | unit enums with `#[derive(Queryable)]` (ordered by declaration position) |

### Which row owns a window decision?

The [window selector](../core/linqr/src/window.rs) captures a fixed window
operation for each result. Every replay must agree on the operator, frame,
offset and interned operand. Only row expressions enter the decision diagram.
An input selector passed to `w.value` has its own capture. A later projection
can branch on the completed results. This distinction keeps a decision on
the current row from moving to the row read by `lag`.

In PostgreSQL, the select that reads the partition computes the sums.
A following projection checks the resulting column values. Full-partition
Decimal sums retain a running total for the evaluation fence to check before
a later filter or limit can discard any rows.

### What a predicate tells its consumers

The [expression model](../core/linqr/src/ir/mod.rs) owns operand order, null
semantics and child references. `ExprNode::field_comparison` reads `5 < price`
as `price > 5` for a consumer that needs the field first. It keeps the parameter
slot and records whether equality treats null as a value. The plan stays in
evaluation order. Prepared scans, the router, verification and storage planners
can use that view without rewriting the predicate.

Swapping operands preserves the answer. Negation has a different rule. When
`price` is absent, both `price < 5` and `price >= 5` are false, so
`!(price < 5)` is true. A planner using the complementary operator must also
cover missing values on either side.

The [storage planner](../storage/linqr-store/src/plan/mod.rs) uses the checked
operations recorded on each expression to find the leading conditions that
can safely restrict a scan. In `id > 0 && 10 / id > 1`, a source can skip
`id == 0`. With the operands of `&&` exchanged, that same row must raise
division by zero. The walk stops at the first checked condition and treats
each disjunction as a unit. Each provider decides which of the eligible
conditions it can represent. For example, a columnar reader can use exact
bounds on an integer column, while alphabetical bounds on enum names cannot
establish declaration order.

## 2. Execution, cursors (`Rows`), and observation (`Monitor`)

[ADR 0046](adr/0046-question-binding-run.md) and
[ADR 0050](adr/0050-terminal-demand.md) define the ownership boundaries.
[ADR 0051](adr/0051-composing-questions.md) covers saved questions and checked outputs.
[ADR 0052](adr/0052-capture-inputs-and-measures.md) covers join inputs and aggregate shapes.

| Owner | Lifetime | Responsibility |
| --- | --- | --- |
| Expression builder | One capture | Resolve every input against its capture and every aggregate slot against its builder. Dynamic predicate handles carry a scoped lifetime. |
| Logical plan and question | Reusable | Own stages, projection, count bound, measure operands, cursor keys and policy predicates. The typed terminal supplies the Rust result type. A page caches its preparation result for its complete input. |
| Binding | One source and question | Check the caller's operations against the source capabilities. Keep mandatory predicates separate until every layer has checked the user operations. Retain output masking through serialization. |
| Run | One execution | Own dispatch, pending work, observed facts, partial pages and completion. A borrowed wait can be interrupted and resumed. |

- Synchronous sources answer at the terminal. Async sources return a future that starts on first poll. Capture, composition and lowering have no scheduling choice. A guarded source preserves the underlying timing and keeps its grant attached. SQLite can run the same query on the calling thread through `db.blocking()` or on its worker through `db`. See [SQLite readers](adr/0045-suspended-sqlite-readers.md).
- Expression ownership: every predicate, including `find(key)`, names fields on the current output, which a projection may turn into a computed expression or group slot. Composition, seek windows, and storage lowering share `LogicalStage`'s expression mapping. Failed captures still record field uses from completed stages and the requested reduction. Saved seek pages keep their input stages, cursor, and limit, and composition constructs a fresh page over the combined stages before deriving order or binding the cursor. See [ADR 0049](adr/0049-expression-ownership.md).
- Aggregation: `Question<T, Measures<Out>>` stores its reduction in `LogicalPlan::reduction()` and carries the Rust output type in `Measures<Out>`. Scoped sources filter which rows reach `MeasureFold` while the fold reads the original plan; collections share the same fold for summaries and groups. Counts and summaries evaluate the final projection's checked expressions in order, and column discovery and physical lowering read the same list. The filesystem adapter streams entries when possible and delegates sorts or groups to the collection executor.
- Restrictions: `ScopeExt::seal` seals a mandatory predicate on a base source, and each join or semi-join input keeps its own row scope. With the `guard` feature, `Restricted<'g, S>` adds column checks to single-entity sources, narrowing the scoped handle via `NarrowScope` at bind time so input totals and observed rows stay consistent regardless of attachment order. All grants check distinct field uses before any `on_access` callback fires. Saved seek pages retain their key requirements even if the final output changes, and guards reject masked cursor keys because cursors encode values reversibly. Wire questions apply the effective column presentation to the selected answer. See [ADR 0048](adr/0048-binding-demands-and-presentation.md) and [ADR 0053](adr/0053-expression-and-result-boundaries.md).
- A prepared page records whether its order relies on a unique entity key. The same order analysis recognizes a complete group key. Storage uses `LogicalPlan::cursor_requires_entity_key()` to request source verification for direct reads and join inputs. A later projection or group cannot remove that requirement.
- Inspection: `LogicalPlan::visit_columns` traverses stages, group slots, cursor keys, and consumed output expressions for inspection, routing, and column checks. Row-producing operations (including audits) share `Fetch`, and `linqr-store` compiles against `linqr` with all optional features disabled.
- Async execution: sources own pinning for their futures, while core and storage poll movable future handles (`Ready` or pinned boxes). Watches pair an initial run with one refresh per signal, and `Changes` pins the subscription and suppresses equal consecutive answers. See [ADR 0054](adr/0054-movable-future-handles.md).
- Traversal: `Rows` owns one open operation, cursor and partial page. Fixed pages, variable pulls and callback terminals follow the [same delivery rules](QUERY.md#reading-rows-and-pages). On feeds, `.all()` and `.first()` drive the same cursor with a shared per-poll input budget, and both `linqr-fs` and `linqr-stream` decode accepted rows through `StreamingSelection`. `ActiveRun` delivers one terminal event per started traversal (finish, error, or cancel). [Cursor cleanup](PROVIDERS.md#cursor-lifetime) depends on the source.
- Observation belongs to a run. Place `.observe(mon)` or `.measure()` before the terminal. The same `.observe(mon)` attaches to a pull traversal. Only `.with_total()` asks a source to compute the selected count.

### Federated joins

[`locally`](PROVIDERS.md#joining-different-sources) binds a tuple of handles
or whole-row questions through the existing join inputs. The row families
determine whether the answer is ready or deferred. The join tree takes the
smallest limit across its inputs. Every execution creates a fresh counter.
Native reads ask for the remaining allowance plus one and charge each
returned row once, before pair expansion or local filtering.

A federated read combines the columns used by the logical plan with the fields
used by join predicates and filters. Each branch receives its own local field
IDs. A count or aggregate can omit unused output columns, but still evaluates
checked projections on the rows it consumes.

For each join, [`JoinStep`](../core/linqr/src/seam/step.rs) extracts equality keys
once. It uses the same pairs to narrow the right read and to check matches.
For example, separate lists of tenant IDs and product IDs can admit a product
from the wrong tenant. The complete pair must match before the row is emitted.

A streaming equijoin can request right rows for each left chunk. When the
right side has a window, filtering it by the current chunk's keys could change
which rows survive `skip` or `take`. The cursor reads that side once and borrows
the rows across chunks. It does the same for a general join predicate, evaluating
each candidate pair before building a combined row. Hash tables borrow key
values and live only for the current join step over a batch.

Federated joins and semi-joins apply filters, `skip` and `take` in order through
[`RowSelection`](../core/linqr/src/collections/prepared.rs). A cursor retains
the remaining window across chunks. The first row reaching `take(1)` consumes
its place even if a later filter drops it. The cursor drains accepted rows and
stops before requesting another chunk. Sorts and groups consume their input
before later stages begin.

### Document answers

The document compiler records the result shape, ordered output slots and
empty aggregate defaults. `DocPipeline::decode_rows` uses that contract
for both JSON and BSON. Only the adapter knows how to read a stored entity,
convert a native field or interpret the count. Owned projected JSON fields
move out of the result. Buffered document readers use the same
`FusedCursor::buffered` as local selection.

### Ordering and selecting buffered rows

The [stable sorter](../core/linqr/src/ir/eval/pipeline.rs) evaluates keys in encounter
order into one flat vector. It sorts the input positions, then follows the
cycles of that permutation to reorder the original slice. Ties preserve the
order at the start of this sort. If a key fails, the slice is still intact.

Filters, windows and membership checks compact buffered survivors in place,
preserving their order. Joined scalar rows and group results share one logical
stage evaluator. Before grouping it reads fields. After grouping it reads
slots from the current group generation.

The group index owns each distinct key and records its first encounter
position. The fold places keys in those positions before finishing measures,
so hash iteration order cannot change the result or the first error.
`distinct()` returns those keys directly. A projection of all group slots in
order can pass the completed rows through unchanged.

### Borrowing expression inputs

[`FieldValue`](../core/linqr/src/ir/eval/mod.rs) lets an expression read a borrowed
scalar, a native text or byte slice, or an owned scalar. Its constructors put
text and bytes in the same representation regardless of ownership. A hash join
can index an owned key and find it with a slice borrowed from another input.
Null handling stays with the operator.

`ColumnVisitor` locates a typed entity field. `InputRow` reads a field from a
physical candidate. Both supply the same value to the evaluator. The
[prepared predicate](../core/linqr/src/collections/prepared/predicate.rs)
also uses native readers. Its `Key` represents infallible comparisons, including
enum ranks. It keeps parameter IDs for patterns, comparisons and membership
lists. The plan owns those values. `RowAccess` consumes ordered output cells
for typed decoding and can transfer their ownership.

For example, evaluating `name.trim().len()` can count the bytes in a slice of
the original string. If a reader supplies an owned string, trimming can reuse
its allocation. `CASE` and `COALESCE` forward the selected operand, so a later
comparison can still borrow it. Returning a borrowed string as a result makes
one owned copy. Case conversion produces new text.

Each read and validation happens when the expression reaches it. Two uses of
a field still request two reads. The evaluator keeps no per-row value cache.

### Who owns the output?

The [row assembler](../core/linqr/src/ir/eval/aggregate.rs) uses the same rule for
group keys, completed group slots and federated join fields. When a result
keeps the existing cells in order, it can truncate the row or append computed
values. For example, `(g.key(), g.count())` can extend the key vector itself.

For a reordered or mixed output, the evaluator checks direct reads and
evaluates expressions from left to right while the input is intact. It then
moves each directly selected cell into its last destination. In
`(name, name.len(), name)` the length sees the original name, the first
output receives a copy and the last receives the original string. The
assembler reuses the previous input buffer for the next result.

A federated join gives its last match the owned left row. Earlier matches
need independent copies. The right side can serve other matches and chunks,
so the join copies its output cells. A completed group batch can pass directly
to projection in the physical evaluator.

[`FromRow`](../core/linqr/src/entity/row.rs) drains owned scalar buffers through
the ordinary typed decoder. A dynamic `ScalarRow` takes the vector itself.
The collection executor reserves the projected width before filling each
row. A borrowed entity and an adapter field reader still supply their own
scalar values on demand.

## 3. Lowering, associative sums, and `linqr-store`

Tables, relationships, and join trees all execute through `Dataset`: a single `prepare_request` applies terminal bounds and requests exact totals, and fetch, count, existence, aggregates, cursors, and `explain` all dispatch from that request. Only an open table exposes the underlying driver or table renaming.

`lower_to_physical` forwards single leaves to `lower_relation_to_physical`, and `lower_join_to_physical` reads a join tree whose leaves are storage relations or wrappers implementing `Borrow<StorageRelation<Meta>>`. Drivers use `lower_bound_join` to check that the leaves share an execution context. Both single inputs and joins reach `finish_relation`, which fuses stages into `QueryBlock`s, normalizes sorts, prunes unused columns, and emits the value-free, relation-name-free `PhysicalTemplate` keyed by `ArtifactCache`.

The physical plan distinguishes input slots from fields in a joined row. For example, if A tests membership in B before joining C, the inputs occupy slots 0, 1 and 2. C’s fields start just after A’s fields because B contributes only a membership test. Adapters use `PhysicalTemplate::relation_slots()` to size their input tables. Each join step records the width on its left and the slot of its right input. Column selection, enum ordering and joined field reads use that mapping.

The plan visits each input with its own expression arena, including semi-joins inside group segments. Parameter slots are global. The key-value, columnar and vector planners compile scan restrictions from the first block of each input. Intermediate join predicates run before the next branch. Lowering moves the last join’s predicates into the ordinary result pipeline. When `take(0)` discards a semi-join, lowering releases the corresponding input slots and names together.

The [physical input plan](../storage/linqr-store/src/plan/inputs.rs) pairs each adapter's access strategy with the columns its evaluator needs. It marks expressions used by the surviving stages and terminal, then walks each expression arena backwards. Shared expressions contribute their fields once. A discarded sort adds no fields. A sort that determines the first observable arithmetic error still contributes its keys. Join and membership keys, mandatory scopes and checked projections participate even when absent from the result.

Each input’s `demanded_columns` bounds what the adapter fetches. The [expression evaluator](../core/linqr/src/ir/eval/mod.rs) decides which of those fields to convert for each row. For example, a query that filters on `active` and selects `if preferred { email } else { phone }` may fetch all four columns. A rejected row needs only `active`. An accepted row reads `preferred` and one contact field. Repeated field references can repeat conversion. The evaluator keeps no decoded field cache.

The fused evaluator can borrow typed entities and scalar rows or consume rows as an adapter decodes them. Filters and windows feed each selected row directly to the projection, count, aggregate or first group fold. A plain count reads no fields. A count over a checked projection evaluates `projection_checks` before adding the contribution of a row or a run of identical operands. An existence request stops after its first accepted row, subject to earlier operations that must finish.

### Native access and local work

[`InputDriver`](../storage/linqr-store/src/plan/eval.rs) connects a synchronous
source of native candidates to the physical evaluator. The same `RowSelection`
that applies the filters and windows decides when to pull again. For example,
`skip(2).take(3).sum(...)` needs five qualifying rows. A limit on raw entries
would give the wrong answer when the filter rejects a candidate.

| Source | Native decision used by execution and explanation | What keeps the field alive? |
| --- | --- | --- |
| [redb](../adapters/linqr-redb/src/lib.rs) | Resolve the bound keys to empty, one or more points, a range or a full scan. Open the relations on one read transaction. | An entry guard lends framed bytes and validated UTF-8. |
| [Arrow and Parquet](../adapters/linqr-parquet/src/lib.rs) | Resolve the dataset. Only Parquet can prune row groups with file statistics. Both paths can restrict columns. | A record batch lends text and binary slices. |
| [Qdrant](../adapters/linqr-qdrant/src/lib.rs) | Bind the filter, metric, vector and window. Exact ranking with residual filters or secondary keys falls back to scrolling. Approximate mode is explicit. | A JSON point lends strings. Hexadecimal binary values need decoding. |

Each driver checks bindings before acquisition. The shared implementation
opens the cursor and decodes typed outputs. A flat cursor can release its
source on early drop. Requesting a total with `with_total()` can require
finishing the selection before returning the first row. The
[smallest example](../storage/linqr-store/tests/native_input.rs) uses no
compiler family or artifact cache.

`explain_inputs` combines structural access steps with local order and group
barriers. A plan describes intended work under the current bindings. A
pruning step does not guarantee a skipped group. Use the adapter's scan
counters to measure actual reads or transfers. A native vector page consumes
the window only on successful search. A scroll leaves the window for local
evaluation.

A block's effective ordering includes inherited tie breakers for database
compilers. Its `local_order_len` records how many leading keys this block
introduces. For example, after `order_by(rank).skip(3).order_by(bucket)`,
the surviving input is already in rank order. The fused evaluator stably
sorts by bucket alone. A block that only inherits order needs no sort.
The first sort or membership check buffers native candidates. Later checks
reuse that buffer, and a fold replaces it with scalar rows whose size is
independent of the native candidate type.

Redb advances keys within one read snapshot. It skips intervening values by length and rewinds for earlier fields. Parquet projects the required leaves and uses footer counts for a zero-column scan. Qdrant requests just the required payload keys and their lossless numeric companions for both scrolls and native vector searches. With no required fields, it requests `with_payload: false` and still pages through point IDs.

A flat typed query decodes straight into its result vector. With `.stream()`, dropping the cursor also stops upstream reads. An exact cursor total requires completing the selected output before the first delivery. A sort retains native candidates and evaluates sort keys before the window. A rejected or skipped row can avoid an invalid projected value. Schema checks, framing needed to reach a field, Arrow batch construction and HTTP response parsing can still fail earlier.

### Joining native rows

The fused evaluator runs each branch’s filters, windows and groups before using its rows. A membership check keeps the qualifying right keys in a set. An ordinary join retains each surviving input row once and indexes the right rows by key in encounter order. It checks all right keys before probing the left keys in order. Null keys never match. A left join with no match supplies one absent right row whose fields read as null. Filtering out a match never creates a replacement row.

The [join evaluator](../storage/linqr-store/src/plan/eval/joins.rs) uses the physical column mapping to find which earlier row supplies a key. Suppose A joins B, then B joins C. Each reachable B row points to its list of C matches even if thousands of A rows match that B. A sibling that joins on A can use A directly. The evaluator checks keys in first encounter order. Intermediate predicates that read just one branch run once per reachable row at that stage. When a list loses its last match, the evaluator removes the parent row from consideration before checking later keys.

Match lists hold indices into the original inputs. The evaluator follows the parent links to visit each reachable list once when checking a later key or predicate. To produce results it walks the lists in join order, varying the last branch fastest. After key checks, `take(3)` can finish after three combinations. Skipped rows can leave malformed projection fields unread.

A composite key or intermediate predicate that needs rows from separate branches forces the evaluator to enumerate the prefix so far. Only these correlated combinations need an extra mapping back to the original input indices. Subsequent joins can share match lists again. This prefix can be large. A final sort can buffer every result and joined cursors buffer selected output before delivery.

### Counting and skipping join results

After key checks and pruning, each remaining root has at least one complete result. This can settle `exists()` and bounded counts immediately. For an exact count, the evaluator starts with the lengths of the final match lists. Alternatives in one list add. Independent branches multiply. For example, if one A row has two B matches with three and five D matches respectively, plus four independent C matches, that A contributes `(3 + 5) × 4 = 32` results.

A join can consume a leading offset and limit directly, including before the first group fold, when the block has no filter, sort, membership test or pending order check. The iterator skips whole sets of combinations using the same list sizes. It includes later siblings whose parents are already bound, so the order stays the same even when C is visited between B and D. The last list supports direct indexing. An ordinary projection starting at the first row needs no size table.

Counts and aggregates consume the same runs of consecutive results. When a count needs no fields, the entire selected window can form one run. Checked projections keep the branches needed to evaluate them. Remaining filters, sorts or membership checks require individual rows.

Leaf lists supply their own lengths. The evaluator computes totals for parent lists only when needed, using saturating `u128` arithmetic. It applies the window before emitting a run. A run larger than `u64::MAX` splits into smaller runs along the join branches. The count adds their lengths with checked arithmetic and returns `EvalError::ArithmeticOverflow` if the selected count exceeds `usize::MAX`.

### Aggregating repeated join results

In the example above, a summary of A’s fields sees 32 consecutive copies of the same values. The join iterator can supply A once with multiplicity 32. If a measure also needs B, it supplies the two A–B pairs with multiplicities 12 and 20. An offset and limit can shorten either run. Results keep their original order.

The evaluator finds the last branch required by the aggregate operands and checked projections, or by the keys and operands of the first group. It uses the same expression walk that determines which fields an adapter fetches. Any intervening filter, sort or membership check keeps the ordinary row scan. Each completed group contributes one row to the next stage.

The [shared accumulator](../core/linqr/src/ir/eval/aggregate.rs) adds the multiplicity to counts, scales integer contributions to sums and means, and compares a repeated minimum or maximum once. Null operands contribute only to the row count. Floating-point and Decimal sums and non-integer means still perform each arithmetic step in order. For multiple measures, the accumulator checks the first row before applying the remaining copies, so a later overflow cannot hide an earlier expression error.

Error order determines where buffering matters. If the first selected row overflows in a projection and the next row fails its filter, the projection error wins. A sort between the filter and projection must finish consuming its input first, so the filter error wins. Filters on completed group slots finish before the next fold or projection.

Questions store up to two measures inline and keep larger summaries in declaration order. On `Vec`, integer reductions share the 64-row filter bitmasks (sparse blocks iterate set bits; dense blocks zero rejected primitive lanes before widening), while checked expressions and custom or nullable fields keep selected-row evaluation order.

Integer `.sum()` accumulates associatively in `i128` / `u128` and checks the target range at completion, letting SQL and MongoDB run native set-based sums without artificial window barriers while keeping step-by-step domain checks for per-row expressions, `Decimal` sums, and `f64` sums.

## 4. Conformance and multi-oracle verification

`linqr-conformance` tests each [execution mode](PROVIDERS.md#conformance-matrix) against the same capability inventory. Store fixtures exercise typed row decoding, cursor cancellation, counted windows and scoped explanations. Mutation checks inject incorrect answers and leaked scope details. The kit certifies synchronous and asynchronous MongoDB separately, as well as managed SQLite and SQLx SQLite.

`integration/tests/algebra.rs` compares randomized pipelines, observable error ordering, grouped rollups, joins, and vector distances across collections, managed SQLite, JsonDoc, Parquet, redb, PostgreSQL and MongoDB. Live Qdrant participates in the vector comparisons. See [Verification and performance](VERIFICATION.md) for the live-database commands.
