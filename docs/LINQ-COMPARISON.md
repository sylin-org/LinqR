# .NET LINQ and LinqR capability matrix

**Baseline, December 10, 2026** · .NET **11.0.1**, EF Core **11.0.1**, and LinqR **0.1.0** at `25dc455`. The .NET columns distinguish local `Enumerable`, local asynchronous `AsyncEnumerable`, and provider-facing `Queryable`. Provider examples use EF Core and the MongoDB .NET driver. The matrix records API and documented behavior. It includes no fresh benchmark or provider certification for .NET. [Microsoft release policy](https://dotnet.microsoft.com/en-us/platform/support/policy) · [EF Core package](https://www.nuget.org/packages/Microsoft.EntityFrameworkCore/11.0.1) · [LinqR baseline](https://github.com/sylin-org/LinqR/commit/25dc45521526eaf0ae39657b31b95b6474dbb831)

## Query model and developer experience

| Capability | .NET LINQ 11 | LinqR 0.1.0 |
| --- | --- | --- |
| Declare a row | Any CLR element type in local LINQ. Providers map supported types and members. | `#[derive(Queryable)]` on row structs and unit enums. Storage names belong to the adapter. |
| Author a query | Extension methods or C# query syntax. `where`, `select`, `let`, `join`, and `group` are language constructs lowered to methods. | Rust method chains with ordinary proxy closures or the explicit `q!` frontend. `#[linqr::queries]` can lower supported ordinary-looking expressions and explicit Vec destinations. |
| Predicate expressiveness | Local LINQ runs normal delegates and can call arbitrary code. C# expression trees constrain syntax, and providers constrain what they translate. | Both frontends capture a bounded expression language. Ordinary closures also have a finite Boolean and enum capture budget. |
| Named predicate | Save a `Func<T,bool>` for local execution or an `Expression<Func<T,bool>>` for providers. | Capture one named predicate and pass it to `.query(&predicate)`. |
| Reuse a complete query | A saved sequence or `IQueryable<T>` retains its source. Source-parameterized functions and provider-compiled queries provide reusable shapes. | `T::plan()` describes stages without a source. `.apply(&plan)` binds it to current data. The same typed single-source plan can run on collections, database adapters, and feeds within each source's capabilities. |
| Compose conditions | Combine Boolean expressions, chain `Where`, or conditionally add clauses with ordinary C#. | `query`, `and`, `or`, `unless`, `when`, and `when_some`. `or` extends the trailing filter. `or_plan` combines filter-only plans. |
| Inspect the query | Local iterator state is implementation detail. `IQueryable.Expression` exposes the expression tree. Providers can expose translated SQL or an aggregation pipeline. | The typed logical plan exposes stages. Database adapters lower it to a physical template and bind invocation values separately. |
| Scope a source | Compose a prefiltered source. EF Core also has model-level query filters. Exact enforcement depends on the handle the caller receives. | Selected adapters offer a scoped handle that privately binds a mandatory predicate ahead of user stages and windows. The caller supplies the rule. |
| Extend execution | Extension methods and `IQueryProvider`. A provider decides which shapes and CLR operations it implements. | Capability traits including `Executor`, `AsyncExecutor`, `AggregateSource`, `JoinSource`, `WatchSource`, and `PagingSource`. Storage supplies lowering, artifact caching, and a conformance kit. |

[C# standard query operators](https://learn.microsoft.com/en-us/dotnet/csharp/linq/standard-query-operators/) · [Queryable API](https://learn.microsoft.com/en-us/dotnet/api/system.linq.queryable?view=net-11.0) · [EF Core compiled queries](https://learn.microsoft.com/en-us/ef/core/performance/advanced-performance-topics#compiled-queries) · [EF Core query filters](https://learn.microsoft.com/en-us/ef/core/querying/filters) · [LinqR operators](QUICKSHEET.md) · [Adapter contract](ADAPTERS.md)

## Sequence operators

`AsyncEnumerable` entries describe operators over `IAsyncEnumerable<T>`. The database column names examples of provider translation. Check the provider, expression shape, and database version before relying on a particular translation.

| Capability | `Enumerable` | `AsyncEnumerable` | `Queryable` and provider examples | LinqR |
| --- | --- | --- | --- | --- |
| Filter, field comparisons, Boolean expressions | `Where`, including index overloads | `Where`, including awaited predicates | `Where` commonly translates. Method and index support varies. | `query` on collections, database adapters and feeds. Supports field-to-field comparisons. No index argument. |
| Project fields or calculations | `Select` into any type | `Select` with synchronous or awaited selectors | Scalar, record-like and computed projections vary by provider. EF Core can evaluate parts of a top-level projection on the client. | `select` into fields, tuples, computed scalars, or typed projections. Expression support varies by frontend and adapter. |
| Flatten and correlate | `SelectMany`, nested sequences, multiple `from` clauses | `SelectMany` over async sequences | EF Core can translate to joins or `APPLY` depending on shape. SQLite lacks `APPLY`. MongoDB translates supported array flattening. | No general flatten or correlated subquery. Join closures expose named row bindings for the supported join shape. |
| Sort and break ties | Stable `OrderBy` and `ThenBy`, with comparer overloads | Async equivalents, including awaited keys | Commonly translated. Total order and database collation matter. | Tuple keys and per-key direction. A later `order_by` becomes primary while prior order breaks ties. Feeds refuse sorts before polling. |
| Offset and limit | `Skip`, `Take`, range and tail operators | `Skip`, `Take` and tail operators | Basic paging commonly translates. Tail and range support varies. | `skip` and `take` on every source. Filters and windows keep their written sequence. |
| Prefix while, chunk, reverse, shuffle | `TakeWhile`, `SkipWhile`, `Chunk`, `Reverse`, `Shuffle` | `TakeWhile`, `SkipWhile`, `Chunk` and `Reverse` | Shape-specific; for example MongoDB supports prefix windows inside array projections. | No dedicated query stages. Native Rust iterators can supply local operations. |
| Distinct and set algebra | `Distinct`, `DistinctBy`, `Union`, `Intersect`, `Except` and key variants | Corresponding distinct and set operators | Common SQL set operators translate for compatible shapes. MongoDB documents `Distinct` and `DistinctMany`. | `.distinct()` deduplicates rows or projected values across collections, SQLite, PostgreSQL, MongoDB, and `JsonDocStore` (`Feed` refuses `distinct` before polling). `Union`, `Intersect`, and `Except` remain absent. |
| Combine sequences by position | `Concat`, `Append`, `Prepend`, `Zip` | Async counterparts | `Concat` can translate as a set operation that keeps duplicates. Translation varies for positional operations. | No multi-source sequence combinators. A caller can compose native iterators or streams upstream. |
| Generate and adapt sequences | `Range`, `Repeat`, `Empty`, `Cast`, `OfType`, `DefaultIfEmpty` | Async generators and adapters including `ToAsyncEnumerable` | Type filtering and default-row behavior depend on the provider. | Sources come from Rust collections, adapter handles, or caller-supplied feeds. |
| Existence and quantifiers | `Any`, `All`, `Contains` | `AnyAsync`, `AllAsync`, `ContainsAsync` | `Any` and common quantifier or membership shapes translate subject to the provider. | `exists`, plus `at_least(n)` and `is_unique()` over selected rows. Feeds support the two bounded decisions. |
| Count | `Count`, `LongCount`, `TryGetNonEnumeratedCount` | `CountAsync`, `LongCountAsync` | Counts commonly execute on the engine. | `count` on collections and database handles, including after a window. A watcher separately returns delivered-row counts on successful completion. |
| First, only, last, indexed row | `First`, `Single`, `Last`, `ElementAt` and default variants | Async versions | Provider-specific. MongoDB documents `First` and `Single`. | `first` in memory and `one().await?` on database handles yield an `Option`. No dedicated last, indexed, or exactly-one terminal. |
| Numeric and custom reduction | `Sum`, `Average`, `Min`, `Max`, `MinBy`, `MaxBy`, `Aggregate` | Async counterparts, including awaited accumulator overloads | Many fixed aggregates translate. Arbitrary accumulators remain local unless a provider implements them. | `sum`, `avg`, `min`, `max`, and multi-measure `summarize` across collections, `Feed`, SQLite, MongoDB, and `JsonDocStore` through `AggregateSource` (with checked `i64` sum overflow and declaration-order enum extremes). No general fold or `min_by`/`max_by` terminal. |
| Group and look up | `GroupBy`, `ToLookup`, `CountBy`, `AggregateBy` | `GroupBy`, `ToLookupAsync`, `CountBy`, `AggregateBy` | EF Core translates common grouped scalar aggregates. The MongoDB driver supports `GroupBy`. Other shapes vary. | Portable `group_by(..).select(..)` shapes (`g.key`, `g.count()`, `g.sum`, `g.min`, `g.max`, `g.avg`) lower into `Plan<T>` and push down server-side on SQLite, `linqr-sqlx` (SQLite/PostgreSQL), MongoDB, and `JsonDocStore`. Member-retaining shapes (`Groups`, `g.rows()`) run on in-memory collections; `Feed` refuses `group_by` upfront without polling. |
| Inner joins | Key selectors and result selector or tuple output | Corresponding join, with awaited overloads | Common equijoins translate. Composite key support depends on provider. | `.join(items.on(...))` compares one non-null key on each side, supporting `.select(\|a, b\| ..)` into a composable stream (`group_by`, `summarize`, `order_by`, `watch`, `paging`), `.sum(..)` across collections, SQLite (`SqliteDatabase`), PostgreSQL (`PgDatabase`), `JsonDocDatabase`, and MongoDB (`MongoDatabase` / `AsyncMongoDatabase`). Borrowed collections also support zero-copy `.pairs()?`. Composite keys remain absent. |
| Left, right, full, group join | `LeftJoin`, `RightJoin`, `FullJoin`, `GroupJoin` | Same named operators | All four have a `Queryable` API. Translation still depends on provider and shape. MongoDB documents `GroupJoin`. | No outer or group joins. |
| Sequence equality | `SequenceEqual`, with comparer | `SequenceEqualAsync` | Queryable API exists. Translation varies. | No query terminal for sequence equality. |
| Collection destinations and ownership | `ToList`, `ToArray`, `ToDictionary`, `ToHashSet`, `ToLookup`, among others | Async collection terminals | EF Core offers `ToListAsync` and other materializers. | `to_vec` and `collect_into` for supported local destinations, plus provider fetch. Borrowed sources can yield references. Owned Vec and VecDeque can move rows. `retain_query` mutates supported collections in place. |

[Enumerable API](https://learn.microsoft.com/en-us/dotnet/api/system.linq.enumerable?view=net-11.0) · [AsyncEnumerable API](https://learn.microsoft.com/en-us/dotnet/api/system.linq.asyncenumerable?view=net-11.0) · [Queryable API](https://learn.microsoft.com/en-us/dotnet/api/system.linq.queryable?view=net-11.0) · [.NET 11 join additions](https://learn.microsoft.com/en-us/dotnet/core/whats-new/dotnet-11/libraries) · [EF Core translations](https://learn.microsoft.com/en-us/ef/core/querying/complex-query-operators) · [EF Core client evaluation](https://learn.microsoft.com/en-us/ef/core/querying/client-eval) · [MongoDB LINQ translations](https://www.mongodb.com/docs/drivers/csharp/current/aggregation/linq/)

## Execution, streaming, and observability

| Capability | .NET LINQ 11 | LinqR 0.1.0 |
| --- | --- | --- |
| Deferred local execution | Most sequence-producing operators defer execution until enumeration. Streaming operators can produce rows incrementally. Sorts and groupings need buffering. | Queries are deferred until execution or materialization. In-memory materialization returns a fallible collection. The separate watcher can emit during a prepared scan. |
| Short circuit | Operators such as `Any`, `First`, and `Take` can stop reading early. Upstream sort or grouping can change what must be consumed. | Vec `exists` has first-candidate fast paths. Feeds stop at an exhausted `take`, including before an upstream poll for `take(0)`. Vec watches can examine a block beyond the final selected row. |
| Async row stream | `await foreach` over `IAsyncEnumerable<T>`, with composable pull-based operators and cancellation tokens. EF Core can expose a provider stream through `AsAsyncEnumerable`. | `Feed::new(stream)` supplies arrivals. Vec, SQLite, MongoDB, and feeds share callback dispatch. A watched query returns progress and delivers rows through callbacks. |
| Async predicates and selectors | Many local async operators accept `ValueTask`-returning delegates and a cancellation token. | Captured expressions are synchronous. Source retrieval can be asynchronous. Hooks are synchronous callbacks on the executing or awaiting task. |
| Database row execution and cancellation | Async I/O and cancellation depend on the driver. EF Core forwards cancellation tokens. Microsoft.Data.Sqlite's async ADO.NET methods execute synchronously. | MongoDB watches use native async cursors. SQLite watches step a private reader on a Tokio blocking worker with a bounded channel. Dropping a watch releases the cursor or signals the reader to stop. |
| Async scalar or collection terminals | EF Core exposes async fetch, count, existence and aggregate terminals where the provider implements them. | MongoDB uses native async I/O for watches, paging and summaries. SQLite runs those operations on a blocking worker. Other database terminals, including bounded cardinality, use the synchronous execution path. |
| Observe each delivered row | Iterate with `foreach` or `await foreach`, or write a wrapper or callback in application code. | `on_each` delivers each accepted result after projection and windows. |
| Observe startup facts and percentage | A caller can query a count, use a known collection size, or build instrumentation around enumeration. The standard query families have no shared run-facts and percentage contract. | `on_start` captures run-local facts. `on_percent` uses exact output or observable exact input. Vec has input length, MongoDB and SQLite can opt into an exact result total, and an open feed counts arrivals without firing percentages. |
| Parallel local query | PLINQ with `AsParallel` and explicit order controls. | No parallel query executor. |
| Cache and reuse | A saved enumerable re-enumerates. EF Core caches by query shape and exposes compiled-query APIs. | Reused plans share captured state and prepared recipes. Adapters cache value-free native artifacts. A new run reads current results and supplies fresh watcher facts. |

[EF Core async execution](https://learn.microsoft.com/en-us/ef/core/querying/async) · [Microsoft.Data.Sqlite async limitations](https://learn.microsoft.com/en-us/dotnet/standard/data/sqlite/async) · [PLINQ](https://learn.microsoft.com/en-us/dotnet/standard/parallel-programming/introduction-to-plinq) · [LinqR watcher semantics](adr/0017-observing-query-execution.md) · [Worked watcher example](SCENARIOS.md#7-how-do-i-watch-open-tickets-as-they-arrive)

## LinqR support by source

| Capability | Vec / Slices | SQLite (`linqr-sqlite`) | PostgreSQL (`linqr-sqlx`) | MongoDB (`linqr-mongodb`) | JSON document reference | Live feed |
| --- | --- | --- | --- | --- | --- | --- |
| Filter (including `.contains(..)`), projection, skip and take | Yes | Yes | Yes | Yes | Yes | Yes, in arrival order |
| `.distinct()` | Yes (preserves first-appearance order) | Yes | Yes | Yes | Yes | Refused before polling |
| Sort and ordered paging | Yes | Yes | Yes | Yes | Yes | Sort refused before polling |
| Ordinary rows, first, count, exists | Yes | Yes | Yes | Yes (sync & native async) | Yes | Async terminals in arrival order |
| Exact fixed-point division | Yes | Yes, managed | Refused | Refused | Yes | Yes, per row |
| Checked sum, `min`, `max`, `avg`, and multi-measure `summarize` (`i64`, `u64`, `f64`, `Decimal`) | Yes | Yes | Yes | Yes (`Vec<u8>` `min`/`max` refused) | Yes | Yes, single-pass $O(1)$ fold |
| Grouping (`group_by`) | Yes (measures and `g.rows()`/`Groups`) | Yes (portable measure projections) | Yes (portable measure projections) | Yes (portable measure projections) | Yes (portable measure projections) | Refused before polling |
| Projected inner join (`.join(..).select(..)`) + post-join `group_by` / `sum` | Yes (plus zero-copy `.pairs()`) | Yes (`SqliteDatabase`) | Yes (`PgDatabase`) | Yes (`MongoDatabase` & `AsyncMongoDatabase`) | Yes (`JsonDocDatabase`) | Refused before polling |
| Watched rows | Synchronous | Async API, blocking worker | Native async stream | Native async cursor | Async / sync wrapper | Async stream |
| Watch percentage | Exact output when known, otherwise observable input length | Opt-in exact output from the same SQL statement | Opt-in exact output from the same SQL statement | Opt-in exact output from the same aggregation | Input/output where known | Silent for an unknown total |
| Stateful page pulls | Yes | Yes | Yes | Yes on the async handles | Yes | Yes |
| Bounded cardinality | Yes | Yes | Yes | Yes (sync & native async) | Yes | Yes |
| Filter by related match or absence (`.with` / `.without`) | Yes | Yes (`SqliteDatabase`) | Yes (`PgDatabase`) | Yes (`MongoDatabase` & `AsyncMongoDatabase`) | Yes (`JsonDocDatabase`) | Refused before polling |

SQLite is currently an in-memory store. MongoDB conformance runs against a standalone server. The exact-total modes add engine work before the first delivery. MongoDB's mode requires MongoDB 5.0 or later and can separately report a requested cursor batch size. Native engine arithmetic outside proven checked paths can diverge at numeric limits. [LinqR conformance matrix](../README.md#conformance-matrix) · [Verification gaps](ROADMAP.md#known-verification-gaps)

## Semantic differences that matter in a port

| Question | .NET LINQ and providers | LinqR |
| --- | --- | --- |
| Does a typed assignment trigger execution? | Changing a variable's declared type does not materialize a query. A terminal or enumeration executes it. | `#[linqr::queries]` supports `Result<Vec<_>, _>` bindings. Ordinary code uses `to_vec()?` or `collect_into()?`. |
| What does a second sort mean? | `ThenBy` adds a secondary key. A second `OrderBy` establishes a new primary ordering. | A later `order_by` becomes primary and keeps previous order for ties. Put the primary and secondary keys in one tuple when the intent is a single ordering. |
| What happens with missing values? | CLR nullable behavior applies locally. EF Core typically compensates for SQL three-valued logic. Server behavior remains provider-dependent. | Optional equality is two-valued, including absence equaling absence. Checked `sum` skips null values and returns zero on an empty input. `avg`, `min` and `max` return `None` when no value is present across local and server execution. |
| What do lengths measure? | .NET local string length counts UTF-16 code units. Provider string functions depend on the backend. | `len()` means UTF-8 bytes and `chars().count()` means Unicode scalar values. Adapters certify these separately. |
| Which values are portable? | Local LINQ can work with decimals, nested objects and sequences, and caller-defined types. Database translations depend on mappings and the provider. | Supports numeric (`i8`..`i64`, `u8`..`u64`, `f32`, `f64`, `Decimal`) and text scalars, enums, byte strings, dates, timestamps, UUIDs, and one level of nested value fields. Queryable list fields and optional nested structs remain absent. MongoDB refuses sub-millisecond timestamps and byte-string ordering. |
| Can the caller choose equality and ordering? | Local operators expose comparer overloads. Database translation of custom comparers or collation depends on the provider. | Captured expressions use the query language's type semantics. Sort direction is configurable per key. There is no portable overload for passing a user comparer. |
| Where can custom code run? | Local delegates can invoke application code. EF Core can evaluate parts of the top-level projection on the client. | The expression must fit a frontend and the selected backend. Adapters surface refusals for recognized unsupported operations. Once results are delivered, caller code can run in `on_each` or in native Rust iteration. |
| How do numbers and errors travel? | CLR overloads define their types and checked behavior locally. Provider arithmetic, coercion and exceptions depend on translation. | In-memory evaluation and decoding return `Result`. Arithmetic includes checked `i64` and exact Decimal division. Providers preserve the requested semantics or refuse the expression. |
| What counts as 100%? | Application-defined when progress is added around a query. | Completion of the measured quantity. An early window can finish before 100% of input has been examined. A run without a meaningful denominator emits no percentage. |

[EF Core null comparisons](https://learn.microsoft.com/en-us/ef/core/querying/null-comparisons) · [LinqR column types](../README.md#column-types) · [LinqR frontend differences](../README.md#differences-between-the-frontends) · [LinqR limits](../README.md#limits)

## One query in both APIs

For a local collection, both APIs can express an open-ticket search in one line.

```csharp
bool anyOpen = tickets.Any(t => t.Open);
```

```rust
let any_open = tickets.query(|t| t.open).exists()?;
```

For the first ten open IDs, the .NET function can be applied to each compatible provider source. LinqR makes the reusable shape a typed plan value. Here both execution paths request rows explicitly.

```csharp
static IQueryable<long> FirstOpenIds(IQueryable<Ticket> source) =>
    source.Where(t => t.Open).OrderBy(t => t.Id).Take(10).Select(t => t.Id);

var ids = await FirstOpenIds(db.Tickets).ToListAsync();
```

```rust
let first_open_ids = Ticket::plan().query(|t| t.open)
    .order_by(|t| t.id).take(10).select(|t| t.id);
let ids = tickets.apply(&first_open_ids).to_vec()?;
sqlite.apply(&first_open_ids).on_each(show_id).await?;
```

The SQLite watch and the Vec collection return the same ordered IDs for equivalent data. An async feed can run the corresponding filter, limit and projection if arrivals already have the required order. [EF Core async execution](https://learn.microsoft.com/en-us/ef/core/querying/async) · [LinqR worked scenarios](SCENARIOS.md)

## What the comparison says about LinqR

- **The strongest overlap is the single-source query.** Filtering, projection, ordering, and paging already carry the same plan across collections and both databases. Live streams keep the incremental subset. The watcher demonstrates that a second database can implement the execution contract entirely inside its adapter. [Cross-source integration test](../integration/tests/minimal.rs)
- **The strongest difference is a small, inspectable plan that can be reused with another source.** .NET offers expression trees and compiled queries. LinqR makes the portable part explicit and keeps startup facts and callbacks attached to each execution. That lets the caller describe the query once while the source determines how it can execute and what progress it can report. [Architecture](ARCHITECTURE.md)
- **The breadth gap is narrowing deliberately.** .NET has general sequence composition, outer joins, collection quantifiers, and more query providers. For LinqR's set-query use case, filtering (including `.contains(..)`), `.distinct()`, `Decimal` arithmetic, projection, ordering, unified aggregates (`sum`, `min`, `max`, `avg`, `summarize`), `.with` / `.without` semi-joins, projected `.join(..).select(..)`, and server-pushed `group_by` now run across collections, SQLite, PostgreSQL, and MongoDB; the highest-value remaining gaps are outer joins and composite join keys. [Roadmap](ROADMAP.md)
- **Performance answers require a versioned workload.** The repo's existing Vec benchmark separates fresh capture, saved plans, first hit, no match, and checked sum. Its .NET reference is **10.0.12**, so the figures are historical measurements and do not establish .NET 11 performance. Async cursor throughput and exact-total latency are separate measurements. [Open-ticket benchmark](../README.md#the-open-tickets-benchmark)
