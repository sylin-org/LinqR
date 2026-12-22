# Architecture

This guide describes the current implementation. See the [architecture
proposal and delivery plan](ROADMAP.md) for work under consideration.

Follow a [saved question](QUERY.md#plans-filters-and-questions) from the
caller to the result. Ask for the sum of points on unassigned open tickets.
The source determines how LinqR executes it.

| Source | Work performed | Result delivered |
| --- | --- | --- |
| `Vec<Ticket>` | The collection executor filters rows and accumulates the total in one pass. | A scalar total or an evaluation error (`.run()?` or `.await?`). |
| SQLite table | The adapter compiles and binds a SQL statement. SQLite filters and aggregates inside the database. | A scalar or a `StorageError`, which can carry the evaluation error. |
| `Feed<Ticket>` | The stream adapter folds matching arrivals into the running total. | With `changes`, the first answer and each subsequent change. |

## Execution paths

`#[derive(Queryable)]` describes a row. A plain closure, `q!`, or `filter!` supplies an
expression. All frontends build the same typed logical plan. A terminal such as `sum`,
`count`, `exists`, `one`, or `all` returns a lazy `Exec` handle.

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
| Rust expression | `Filter`, `Plan` or `Question` bound with `apply` or `ask` | Provide the source and any mandatory scope |
| Text | [`Codec::decode`](../adapters/linqr-codec/README.md) resolves a registered entity and returns a `DecodedQuery` | Dispatch to the typed source and handle or reject each host clause (`ClauseBag::reject_unhandled`) |
| JSON or decoded text | [`WireQuery::answer_sync` / `answer_async`](../adapters/linqr-wire/src/exec.rs), `compile_answer`, or `compile_keyed_selection` validate every field for the requested delivery | Authenticate, supply grants and limits, re-bind with current authority, and deliver the presented answer |

A codec description enumerates registered syntax. The permit-aware JSON
schema describes allowed field uses. A host can combine them for help
and tool discovery. Execution checks still apply to every submitted request.
The optional `HotCodecCache` retains decoded input, including literals,
under an entity, input and epoch. A cache hit reuses parsing. The source
binding still determines which operations and output fields are available.

### What is changing?

| Observation | Mechanism | State and lifetime |
| --- | --- | --- |
| Progress of a single run | `Monitor`, `Observe` | One execution, through finish, error or cancellation |
| Running answer over arrivals | [`Feed::changes`](../adapters/linqr-stream/README.md) | A fold over the accepted prefix of one feed |
| Current answer after invalidation | [`watch_on`](SCENARIOS.md#19-render-a-total-and-follow-updates) | Initial run plus one serialized refresh per signal, suppressing consecutive equal answers |
| Complete keyed snapshot diffs | [`KeyedChanges`, `watch_keyed_on`, `watch_keyed_snapshots`, `KeyedCdcState`](../adapters/linqr-stream/src/keyed.rs) | Initial `Baseline` followed by atomic `Batch` of `Delta<(K, V)>` (exits first, then entries/modifications in ascending key order), coalescing pending current-state invalidations, bounded by `max_rows`, with optional incremental CDC maintenance reporting `HistoryLost` on gaps |
| Explicit-time sliding window counts | [`Feed::sliding_window_count`](../adapters/linqr-stream/src/window.rs) | Caller-supplied UTC `Timestamp` arrivals and monotonic ticks over `(t - window, t]`, identical across `Feed::new` and `Feed::replay`, refusing late arrivals, clock regression, budget overflow, and missing final ticks |
| Membership of an edited entity | `Filter::classify` / `transition` | The caller supplies the previous and current versions |
| Many filters over the same change | [`Router::route_cdc`](../core/linqr/src/router.rs) | The router indexes standing filters and checks candidate matches |
| Membership of a directory | [`Entries` and filesystem changes](SCENARIOS.md#16-which-rust-files-change) | The adapter maintains an inventory keyed by relative path |

### Crate boundaries

**Core** (`linqr`) defines the query language, observable semantics, collection execution,
`Exec` / `Rows` / `Monitor`, `#[rules]` / `Policy<T>`, `Guard` / `Permit<T>`, `verify`,
and `Router<T>`. **Store** (`linqr-store`) translates plans and join DAGs into value-free
templates, provides the universal `Db<D>` / `Dataset<D, T>` driver shells, compiles SQL
(`feature = "sql"`, including `pgvector` and `advise_indexes`), document pipelines (`feature = "doc"`),
columnar projection and row-group pruning plans (`feature = "columnar"`), key-value
access plans with order-preserving key encoding (`feature = "kv"`), and vector search
pre-filter / Top-K plans (`feature = "vector"`),
and pairs with `linqr-conformance`. **Adapters** connect concrete engines, live streams,
filesystems, policy languages, and wire boundaries. [ADR 0013](adr/0013-an-agnostic-core.md)
and [ADR 0043](adr/0043-minimalist-ddd-topology-and-unified-execution.md) record these boundaries.

## Workspace

Database adapters depend on `linqr-store` and `linqr`. `linqr` depends only on `linqr-macros`
by default, and `linqr-store` depends only on `linqr` and optional `linqr-store-macros`.

| Path | Tier | Contents |
| --- | --- | --- |
| `core/linqr-macros` | core | `#[derive(Queryable)]` (>128-column direct proxy fields, `Option<Nested>`, unit enums with optional `rename_all`/`rename`), `#[derive(Projection)]` (value constructors without `*Proj` leak), `q!` (single- and multi-row), `filter!`, `#[rules]` (`#[must]` / `#[should]`), `#[guard(..)]` |
| `core/linqr` | core | entity contract, capture, logical plans (`ScalarRow`, backward column pruning), `Exec` / `Rows` / `Pages` / `Monitor`, `seek_after`, composite & `left_join`, `Rel<A, B>`, in-memory execution, `policy`, `guard` (`Permit<T>`), `verify`, `router` (`Router<T>`) |
| `core/linqr-fixture` | core | sample entities for workspace tests |
| `storage/linqr-store` | storage | value-free `PhysicalTemplate`, `lower_to_physical`, `lower_join_to_physical`, `ArtifactCache`, `StorageError`, universal `Db<'a, D>` / `Dataset<'a, D, T>`, `sql` compiler (`pgvector` + `advise_indexes`), `doc` pipeline compiler, `columnar` projection/row-group pruning compiler, `kv` order-preserving key-access compiler, `vector` pre-filter/Top-K search compiler, fused reference evaluators |
| `storage/linqr-store-macros` | storage | `#[relational(..)]` table and column naming attribute |
| `storage/linqr-conformance` | storage | 43 capabilities, order-state comparison, 28 deliberately altered drivers, `certify`, schema-driven row generation |
| `adapters/linqr-sqlite` | adapter | zero-Tokio, zero-`serde_json` `Sqlite` (`in_memory`, `open`), `SyncDriver` and `AsyncDriver` (one cursor for both), checked integer/float/decimal/vector UDFs, Unicode case folding, headless `compile_sqlite` |
| `adapters/linqr-sqlx` | adapter & bridge | `Postgres` (`pool`, `tx`, `connect`, `.with_pgvector()`) and `SqlxSqlite` (`pool`, `tx`) over `sqlx`, plus `sqlx::QueryBuilder<Sqlite>` and `QueryBuilder<Postgres>` chunk binders |
| `adapters/linqr-jsondoc` | adapter | `serde_json`-backed in-process document store (`JsonDoc::new()`) interpreting `linqr_store::doc::DocPipeline` |
| `adapters/linqr-mongodb` | adapter | `Mongo` (native async) and `MongoSync` (sync) over `linqr_store::doc`, BSON `Decimal128`, `$lookup` composite & left joins, `$expr` collection validators |
| `adapters/linqr-parquet` | adapter | pure-Rust Apache Parquet and Arrow `RecordBatch` adapter (`Parquet::in_memory`, `Parquet::open_dir`) over `linqr_store::columnar` with `ProjectionMask` and row-group pruning |
| `adapters/linqr-redb` | adapter | pure-Rust embedded single-file and in-memory `redb` key-value adapter (`Redb::in_memory`, `Redb::open`) over `linqr_store::kv` with B-tree key pushdown |
| `adapters/linqr-qdrant` | adapter | pure-Rust Qdrant REST vector adapter (`Qdrant::connect`) over `linqr_store::vector` with pre-filtered `/points/query`, `SearchMode::Exact` default, and opt-in HNSW `SearchMode::Approximate` |
| `adapters/linqr-stream` | stream source | `Feed<S>` (`RowStream`), single-pass $O(1)$ aggregates, `Rows` / `Pages` cursors, `changes` live totals, `watch_on` invalidation refresh, `KeyedChanges` / `reconcile_keyed` / `watch_keyed_on` / `watch_keyed_snapshots` / `KeyedCdcState`, and explicit-time `Feed::sliding_window_count` |
| `adapters/linqr-fs` | filesystem source | `Entries` directory traversal and `notify`-backed `.changes()` live membership feed |
| `adapters/linqr-garde` | bridge | `validate_garde(&Policy<T>)` mapping structural `&ColumnDef` clause metadata onto `garde` field paths |
| `adapters/linqr-cedar` | bridge | structured Cedar `when` emission and partial-evaluation `Filter<T>` lifting |
| `adapters/linqr-wire` | boundary | `Guard`-filtered JSON Schema / MCP tool & keyed-subscription descriptors, exhaustive delivery validation (`WireDelivery`), reusable `PreparedAnswer` & completeness-checked `KeyedSelection`, and bounded JSON query + analytical execution (`execute_sync`, `execute_async`, `answer_sync`, `answer_async`) |
| `adapters/linqr-codec` | boundary | `Codec`, `DecodedQuery`, host clauses (`ClauseBag::reject_unhandled`), canonical formatting, grammar descriptions, `HotCodecCache` and binary row encoders |
| `integration` | all | cross-adapter tests, 20,000-case live-database multi-oracle property tests, and benchmarks |
| `integration/live` | test | Private MongoDB and PostgreSQL connections and reusable fixtures for tests and benchmarks |
| `integration/edition-2021` | test | `linqr-edition-2021` calls every macro from a 2021-edition crate |
| `docs/tests` | test | `linqr-doc-tests` runs the Rust examples from the README, the guides and the [wiki](wiki/Home.md) |

### Core modules

| Module | Contents |
| --- | --- |
| `entity` | `Queryable`, `QueryableEnum`, `HasKey` (1..=8 `#[linqr(key)]` fields or `id`), `Field`, `OptionalField`, `ColumnType`, `FromRow`, `RowAccess`, `Schema`, `ColumnDef`, `ProxyOf` |
| `capture`, `explicit`, `expression` | unadorned-closure probe driver & MDD reducer, `q!` / `filter!` single- and multi-row AST lowering, typed `Ex<T>` operators |
| `ir` | `#[non_exhaustive]` `Scalar`, `ScalarRow`, `PlanArena`, `ExprNode`, `Plan`, `LogicalStage`, backward `needed_fields`, reference evaluator |
| `query`, `seek` | `Query`, `LinqSource`, `Filter<T>` (`&`, `\|`, `!`, `matches`, `classify`, `transition`), `IntoFilter` / `IntoOrder` / `IntoSelect`, stateless keyset `Cursor` / `SeekPage` (`seek_after`) |
| `exec`, `rows`, `monitor` | lazy `Exec` / `ExecReport` (`IntoFuture` `.await` + sync `.run()`), pull-based `Rows` / `Pages`, `Monitor` / `Observe` / `RunFacts` / `Progress` / `RunReport` |
| `group`, `join`, `seam` | `GroupBy` (`group_by`), `Summary` measures for `summarize`, server-pushed `GroupSpec`, `Rel<A, B>` / `RelatedTo<B>`, `FlatJoinExt` (`inner_join`, `left_join`, `NullableRow<R>`), `HasExt` (`has`, `lacks`, `with`, `without`, `having`), explicit cross-source `Seam` / `AsyncSeam` (`.seam()` / `.seam_async()`) |
| `collections` | 64-row bitmask scans, prefix first-hit seeking, associative `i128`/`u128` `.sum()`, zero-copy borrows and `retain_query` |
| `policy`, `guard`, `verify`, `router` | `#[rules]` / `Policy<T>` (`audit`, `Policy::only`, `any_violating_filter`), `Guard` / `Permit<T>`, interval & string/enum/field-chain `verify` (`Witness::materialize`, `audit_rules`), sub-linear `Router<T>` standing-query & CDC router |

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

The `summarize` and group `select` builders issue their own keys and measures.
They check the returned shape once, including nested tuples and derived
projections, before lowering slots or retaining group members. A completed
plan can be shared across threads without repeating these checks per row.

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

## 2. Unified execution (`Exec`), cursors (`Rows`), and observation (`Monitor`)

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

- **Execution.** Use `.await` on any supported source and `.run()` on synchronous sources.
  A query with no terminal builds its `all` question first, so `.run()`, `.await`,
  `.monitor(..)` and `.report()` on a query execute the same plan as the named form.
  Converting an execution into a future is inert. First poll starts authorization,
  monitoring and dispatch. `InMemory` and `SyncAdapter` call `QuestionSync` at that point.
  A synchronous terminal needs no separate async implementation in those families.
  `AsyncAdapter` uses the driver's own future and can independently support `.run()`.
  A saved question stays borrowed through synchronous execution and first-poll
  execution. An asynchronous driver takes ownership when it needs the plan.
  [ADR 0045](adr/0045-suspended-sqlite-readers.md) covers SQLite's shared cursor.
- **Expression ownership.** Each predicate, including `find(key)`, names fields
  on the current output. A projection can turn a field into a computed expression
  or a group slot. Composition, seek windows and storage lowering share
  `LogicalStage`'s expression mapping. A failed capture retains the field uses
  of every completed stage and the requested reduction. A saved page keeps its
  input stages, cursor and limit. Composition creates a fresh page over the
  combined stages before deriving its order or binding the cursor. See [ADR 0049](adr/0049-expression-ownership.md).
- **Aggregation.** A `Question<T, Measures<Out>>` stores the operations in
  `LogicalPlan::reduction()`. `Measures<Out>` specifies the result type. A scoped source can change which rows it
  offers to `MeasureFold` while the fold reads from that original plan.
  Collections use the same fold for general summaries and grouped results.
  Counts and summaries consume the final projection's checked expressions
  in order. Column discovery and physical lowering use this same list.
  The filesystem streams entries directly when possible. A sort or group runs
  on the inventory through the collection executor.
- **Restrictions.** `ScopeExt::scoped_filter` seals a mandatory predicate on a
  base source. Each input of a join or semi-join owns its row scope. The
  `guard` feature adds column checks to single-entity sources through
  `Restricted<'g, S>`. Each distinct predicate narrows the scoped handle at
  binding through `NarrowScope`. This keeps input totals and observed rows
  consistent across column guard and row filter attachment orders.
  Every grant checks the question's distinct field uses before any grant
  receives an `on_access` notification. A saved page retains its key requirements
  even when its final output changes. A cursor contains reversible values, so
  the guard rejects masked keys. A bound wire selection owns both execution
  and JSON presentation. See [ADR 0048](adr/0048-binding-demands-and-presentation.md)
  and [ADR 0053](adr/0053-expression-and-result-boundaries.md).
- **Inspection.** `LogicalPlan::visit_columns` follows stages, group slots,
  cursor keys and consumed output expressions. Inspection, routing and column
  checks use that traversal. Row-producing operations, including audits, share
  `Fetch`. Storage compiles against core with all optional features disabled.
- **Async execution.** Each source owns pinning for its computations. Core and
  storage poll movable future handles, including ready results and pinned boxes.
  A watch combines an initial evaluation with one refresh per signal. `Changes`
  pins the subscription and suppresses consecutive equal answers.
  [ADR 0054](adr/0054-movable-future-handles.md) describes the compiler checks
  and SQLite's separate threading contract.
- **Traversal.** `Rows` owns one opening operation, cursor and partial page. `next()`,
  `pull(n)` and `pages(n)` share the [same delivery rules](QUERY.md#reading-rows-and-pages).
  On a feed, `.all()` and `.one()` drive the same cursor with a shared input
  budget per poll. The file walker and feed cursor both use `StreamingSelection`
  to decode each accepted row. Dropping the traversal cancels outstanding work.
  `ActiveRun` owns the monitor
  from the first pull through exactly one finish, error or cancellation event.
- **Standalone observation (`Monitor`):** Observation lives outside `Plan` and attaches at the
  execution leaf via `.monitor(mon)` or `.report()`, keeping logical plans pure and reusable.

## 3. Lowering, associative sums, and `linqr-store`

A table is a single `StorageRelation` leaf. A relationship extends this leaf,
and a join tree connects leaves. All three use `Dataset` execution. A single
`prepare_request` applies the terminal bound and attaches the request for an exact
total. Fetch, count, existence, aggregates, cursors and explanation dispatch from
that request. The open table is the only shape that exposes the driver or renaming.

`lower_to_physical` hands a single leaf to `lower_relation_to_physical`.
A join binds its branches before entering the same `finish_relation` step.
This step fuses stages into `QueryBlock`s, normalizes sorts, prunes unused
columns and produces the value-free, relation-name-free `PhysicalTemplate`
used by `ArtifactCache`.

A question stores up to two measures inline and keeps larger summaries in
declaration order. Vec borrows these measures. Its integer reductions consume
the same 64-row masks as other terminals. Sparse blocks visit the set bits.
Dense blocks zero rejected primitive lanes before widening. Checked expressions
and custom or nullable fields keep their selected-row evaluation order.

Integer `.sum()` accumulates associatively in `i128` / `u128` and checks the target integer range
at completion, allowing SQL and MongoDB engines to execute native set-based sums without artificial
window barriers while preserving step-by-step domain checks on per-row expressions, `Decimal` sums,
and `f64` sums.

## 4. Conformance and multi-oracle verification

`linqr-conformance` checks each [execution mode](PROVIDERS.md#conformance-matrix)
against 43 capabilities. A further 28 deliberately altered drivers check whether
the suite detects wrong answers. Managed SQLite and SQLite through SQLx have
separate results.

`integration/tests/algebra.rs` compares random pipelines, observable error
ordering, grouped rollups, joins and vector distances across collections, managed SQLite,
JsonDoc, Parquet, Redb, PostgreSQL 19 and MongoDB 9.0. The [verification guide](VERIFICATION.md)
explains which checks require live databases.
