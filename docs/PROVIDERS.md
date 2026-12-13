# Choosing a source

[First query](../README.md) · [Query reference](QUERY.md) · [Worked examples](SCENARIOS.md) · [Conformance matrix](#conformance-matrix)

The LinqR engine runs collection queries directly. Add a provider to use
the same expressions on another source. A database provider translates the
request and asks the database for the result. A stream provider processes
rows as they arrive.

Use `apply` to bind a [saved plan](QUERY.md#plans-filters-and-questions) or
`run` to answer a saved question. The source determines which operations it
can execute, how it delivers results and what it can report about progress.
Unsupported operations return an [error](#errors).

| Source | Dependency | Execution |
| --- | --- | --- |
| Rust collections | `linqr` | Borrow, move or collect rows synchronously. |
| SQLite | `linqr-sqlite` | `SqliteStore` runs synchronously. `AsyncSqliteDb` and `SqliteDatabase` use Tokio blocking workers or a worker thread outside Tokio. |
| PostgreSQL | `linqr-sqlx` | `PgDatabase` runs asynchronous queries through a SQLx pool. |
| JSON documents | `linqr-jsondoc` | `JsonDocStore`, `AsyncJsonDocDb` and `JsonDocDatabase` execute in process. |
| MongoDB | `linqr-mongodb` | `MongoCollection` and `MongoDatabase` run synchronously. `AsyncMongoCollection` and `AsyncMongoDatabase` use the native async driver. |
| Live streams | `linqr-stream` | `Feed` consumes an async stream as rows arrive. |
| Files | `linqr-fs` | [List entries or follow changes](SCENARIOS.md#16-which-rust-files-change) from a directory. |

## Try the ticket queries

Use the [ticket type and questions](../README.md) in an async function that returns
`Result`. Add [the adapter dependencies](COMPATIBILITY.md#choose-dependencies) at
the same revision as `linqr`.

For a disposable SQLite table, add `linqr-sqlite` and run this before the
`workload` example. The table holds a copy of your vector's rows.

<!-- example: ticket_table -->
```rust
let db = linqr_sqlite::SqliteDatabase::open_in_memory()?;
let table = db.create_table(&tickets)?;
```

For a feed, add `linqr-stream` and `futures-util`. This finite stream stands in
for arriving tickets. Each subscription starts with its own empty input.

<!-- example: ticket_feed -->
```rust
use futures_util::{stream, TryStreamExt};

let rows = [0, 8, 0, 3].map(|points| Ticket { open: true, assignee: None, points });
let feed = linqr_stream::Feed::new(stream::iter(rows));
```

After `let totals = feed.changes(&workload);`, collect the answers from this finite
feed. For an unbounded feed, [read each answer as it arrives](SCENARIOS.md#19-render-a-total-and-follow-updates).

<!-- example: ticket_answers -->
```rust
assert_eq!(totals.try_collect::<Vec<_>>().await?, [0, 8, 11]);
```

## Use an existing connection

Your application owns schema changes, transactions and writes.
Wrap a PostgreSQL pool with `PgDatabase::new(pool)`. Use `table::<Ticket>()`
for the mapped name or `table_named::<Ticket>("backlog")` for an existing table.
The managed SQLite API uses an in-memory database. Use SQLx for a caller-owned
SQLite connection. For MongoDB, [wrap a driver collection](#mongodb-execution).

**Use PostgreSQL fixture helpers only on disposable data.** `PgDatabase::create_table`
and `create_table_named` drop and recreate the target table.

For caller-owned connections, `linqr-relational` compiles plans into dialect-aware SQL chunks,
`linqr-sqlx` binds them directly into `sqlx::QueryBuilder<Sqlite>` or
`sqlx::QueryBuilder<Postgres>` without `rusqlite`, and `MongoArtifact` binds a BSON pipeline
or emits a filter-only collection validator. The Garde bridge maps `Policy<T>` structural
clause columns onto `garde::Report` field paths. The Cedar bridge emits a `when` clause or
lifts a partial authorization response for an unknown resource into a typed `Filter<T>`.
See [SQLx transactions](SCENARIOS.md#14-add-a-rule-audit-to-a-caller-owned-sqlx-transaction)
and [Cedar policies](SCENARIOS.md#15-reuse-a-filter-at-a-policy-boundary).

## Map existing data

Relational adapters pluralize the type name in snake case (`WorkItem` becomes
`work_items`) and join nested paths with `_`. Place `#[relational]` above the derive
to override those names. Other adapters ignore this attribute. For example,
`meta.priority` maps to `meta_priority` in SQL and `{"meta": {"priority": ...}}`
in a document.

<!-- example: naming -->
```rust
use linqr::prelude::*;
use linqr_relational::relational;

#[relational(table = "people")]
#[derive(Queryable)]
struct Person {
    id: u64,
    #[relational(column = "full_name")]
    name: String,
}

assert_eq!(linqr_relational::table_name(Person::schema()), "people");
```

SQL orders enum variant names by declaration rank with a `CASE` expression.
Documents use Rust field names and enum variant names. Both document providers
read and write through the schema without `serde`. Document field renaming is unsupported.

### Storage types

SQLite uses `INTEGER`, `REAL`, `TEXT` and `BLOB`. A timestamp is microseconds, a date is days,
and a UUID is 16 bytes. Store `Decimal` as a **24-byte BLOB** using `Decimal::to_ordered_bytes()`.
Decode it with `Decimal::from_ordered_bytes`. This encoding preserves numeric order and equality.
Text and SQLite numeric affinity are incompatible with these bindings. For an existing schema,
[exercise the binding contract](../adapters/linqr-sqlx/tests/transaction.rs) before using a fragment.
The managed store registers the functions for checked decimal arithmetic.

PostgreSQL (`linqr-sqlx`) uses `BOOLEAN`, `BIGINT`,
`DOUBLE PRECISION`, `NUMERIC` (for `Decimal`), `TEXT COLLATE "C"` and `BYTEA` (for byte strings).
Map `Uuid` to `UUID`, `Date` to `DATE` and `Timestamp` to `TIMESTAMPTZ`. These types apply to
fixture tables and SQLx binds. PostgreSQL reads also accept `SMALLINT` and `INTEGER`
for integer columns and computed results. Logical `i64` arithmetic runs at `BIGINT` width,
including multiplication of two `INTEGER` fields. Timestamps represent UTC instants
at microsecond precision. Infinite dates and times and values outside the shared finite range
return `StorageError::Value`. For other physical types, expose a view with these native types.

Managed SQLite quotes fixture column names such as `group`. It refuses a nullable key
when creating a fixture because SQLite can replace a null integer key with a generated ID.
Choose a non-null key with `#[linqr(key)]`. Float membership uses the managed connection's
exact decoder, including in saved scopes. Headless SQLite (including SQLx) refuses this
operation. A direct float comparison still works.

JsonDoc uses numbers and strings, with a byte string as `{"$bytes": "<hex>"}`, a decimal as
`{"$decimal": "<normalized>"}`, and a UUID as its canonical text. MongoDB uses its native double,
`Decimal128`, date and binary types. MongoDB stores a `Date` as midnight on that date. It orders binary data by length
first, so the adapter refuses `BytesOrder` and `min` or `max` on `Vec<u8>`.

## Grouping and joins

Collections and all four database and document providers support row queries,
count, existence, bounded cardinality, distinct values, projected groups, relationship
filters, projected joins and [aggregates](QUERY.md#group-members-or-compute-measures).
Group measures and keys can form a tuple or a named `Projection`.
After projecting a group or join, continue with filters, ordering, windows,
watching or paging. See [joins and relationships](QUERY.md#joins-and-relationships).

To run the same multi-relation query on SQLite, PostgreSQL, or MongoDB, obtain the input handles
from one database binding (`SqliteDatabase`, `PgDatabase`, `MongoDatabase`, or
`AsyncMongoDatabase`). Each side's mandatory `.scoped(..)` filter and pre-join stages apply before
matching, and cross-database handle combinations are refused before sending a command. A direct
joined `.sum(..)` uses `.await?` on SQLite, PostgreSQL, and async MongoDB. Collections,
`JsonDocDatabase`, and sync MongoDB return the result directly with `?`.

Member lists (`g.rows()`, `Groups<K, _>`) and borrowed `.pairs()` require in-memory
collections. `Feed` filters, projects, skips and takes in arrival order. It supports
first, count, existence, bounded cardinality, page pulls and single-pass
whole-stream aggregates with constant accumulator space. It refuses sorting, grouping, distinct
and joins before polling upstream with `FeedError::UnsupportedSort`, `UnsupportedGroup`,
`UnsupportedDistinct` or `UnsupportedJoin`. Bound an unending stream with `take`
to get a final aggregate, or [follow a changing answer](SCENARIOS.md#19-render-a-total-and-follow-updates).

### MongoDB execution

Here `collection` is a synchronous driver collection of ticket documents.
Each terminal uses its own aggregation. The scope supplies the first `$match`.

<!-- example: mongo_scope -->
```rust
use linqr_mongodb::MongoCollection;

let tickets = MongoCollection::<Ticket>::new(collection);
let tenant = tickets.scoped(|t| t.tenant_id == 42);
let urgent: Vec<Ticket> = tenant
    .query(|t| t.open && t.assignee != Some("bot") && t.title.contains("fix"))
    .order_by(|t| ((t.points, SortDir::Desc), t.id))
    .take(10)
    .to_vec()?;
let points = tenant.query(|t| t.open).sum(|t| t.points)?;
let open = tenant.query(|t| t.open).count()?;
```

`linqr-document` compiles the pipeline. The server applies
the tenant scope, filters and windows and returns the rows or scalar. Empty input and all-null
inputs total zero. Signed integer sums check each running total in query order. Unsigned inputs can
only increase the total, so one decimal accumulator and a final range check suffice. `Decimal`
values bind as native BSON `Decimal128` with 96-bit scale-28 range checks. Floating-point sums and
selectors with checked arithmetic use an ordered server-side fold to preserve rounding and the first
arithmetic error. When a checked filter can fail before or after a measure, the
same server-side fold advances predicates, windows and measures in row order.
The fold buffers the referenced fields of candidate rows and is subject to
MongoDB aggregation memory limits. Unsigned group totals remain numeric through
subsequent comparisons and sorts.

## Progress and counts

| Source | Start the watch | Facts at startup |
| --- | --- | --- |
| Vec | `.run()?` | Exact input length. A projection, sort or window can also preserve a known output count. |
| `linqr_mongodb::AsyncMongoCollection<T>` | `.await?` | An ordinary cursor exposes results with an unknown total. `.with_exact_output_total()` requests the exact post-query count in the same aggregation. `.with_batch_size(size)` records the requested fetch size. |
| `linqr_sqlite::AsyncSqliteDb<T>` / `SqliteTable<T>` | `.await?` | An ordinary watch reports an unknown total. `.with_exact_output_total()` obtains the total from the same SQL statement. SQLite steps through the cursor on a Tokio blocking worker. |
| `linqr_sqlx::AsyncPgTable<T>` | `.await?` | Streams rows from a live `sqlx::PgPool` cursor. `.with_exact_output_total()` attaches `COUNT(*) OVER ()` in the same SQL statement. |
| `linqr_stream::Feed::new(stream)` | `.await?` | An open stream counts arrivals and yielded rows. Its total stays unknown, including after a `take`. |

An exact total describes the result after all filters, offsets and limits. A page
size controls delivery only. Requesting a total can delay the first page of an
unbounded query. It cannot expand a bounded query past its limit.

MongoDB needs version 5.0 or later for exact totals. The server finishes counting
before the first result reaches the caller. A pager reads the same run facts as
a watcher. Pulling another page advances the position by the number of rows delivered.
On MongoDB use the async handles for paging. A feed releases the upstream stream
when its window closes or its future is dropped. See the
[adapter contract](ADAPTERS.md#watching-rows-from-a-cursor).
See [callbacks](QUERY.md#observe-a-run) and [a shared watch](SCENARIOS.md#7-how-do-i-watch-open-tickets-as-they-arrive).

## Inspect a run

`plan.describe()` explains intent locally. On SQLite, PostgreSQL and asynchronous
MongoDB handles, `let evidence = ranked.explain().await?;` asks the database to plan
the row query. The same `ranked` query remains available. Look for index access,
scans and sorts. `evidence.cache_hit` refers to the compiled LinqR artifact.
Scopes and parameters go through the ordinary row path. The report omits predicate
values, command text and rejected alternatives. Logical window sizes remain visible.

`table.explain(&summary).await?` plans a saved aggregate. A bounded question
such as `is_unique()` carries its final count limit into inspection.

Use `ranked.on_finish(|run| println!("{:?}", run.elapsed)).all().await?` to measure
delivery. This optional callback receives the final progress, time to open and time
to first row on success. It adds no query. See the [ranked search](SCENARIOS.md#17-will-this-ranked-search-use-an-index).

## Errors

Database adapters return `linqr_storage::StorageError`. Match the category
to decide how to handle a failure. Each provider can attach a specific cause.

- `Unsupported(reason)` means the provider cannot express this operation.
- `Value(reason)` means the adapter cannot represent a value exactly.
- `Eval(..)` reports a query error such as overflow.
- `Engine(reason)` reports a database or driver failure or an invalid stored value, including
  `linqr::DecodeError` when a column falls outside its Rust type.

Managed SQLite and JsonDoc support exact decimal division. PostgreSQL and MongoDB
refuse it during compilation. Headless SQLite refuses arithmetic that needs managed
checked functions.

A standalone SQLite statement has no registered wide integer mean. The caller can
inspect that refusal before sending a command.

<!-- example: refusal -->
```rust
use linqr::prelude::*;
use linqr_sqlite::{compile_sqlite, SqliteRefusal};

#[derive(Queryable)]
struct Ticket { owner: i64, points: i64 }

let by_owner = Ticket::plan()
    .group_by(|t| t.owner)
    .select(|g| (g.key, g.avg(|t| t.points)));

let error = compile_sqlite(&by_owner).unwrap_err();
assert!(error.is_refusal());
assert_eq!(error.reason::<SqliteRefusal>(), Some(&SqliteRefusal::IntegerArithmetic));
```

Use `reason::<T>()` to inspect a nested cause such as `SqliteRefusal`,
`MongoRefusal` or `JsonDocRefusal`.

## Conformance matrix

`certify` runs the suite against each provider and checks it detects deliberately
broken implementations. It distinguishes verified behavior, explicit refusal and
failure by error kind. Of the 36 cases, SQLite and JsonDoc each verify 35,
PostgreSQL verifies 34 and MongoDB verifies 32. The suite includes 15 deliberately
broken drivers. The [verification guide](VERIFICATION.md) lists the tested
server versions and commands. The [adapter guide](ADAPTERS.md) defines the requirements.

| Capability | Mandatory | `linqr-sqlite` | `linqr-sqlx` (live PostgreSQL) | `linqr-jsondoc` | `linqr-mongodb` (live) |
| --- | --- | --- | --- | --- | --- |
| `BasicFilter` | yes | verified | verified | verified | verified |
| `NullableTwoValuedEq` | yes | verified | verified | verified | verified |
| `InSet` |  | verified | verified | verified | verified |
| `TotalOrderSort` | yes | verified | verified | verified | verified |
| `WindowTakeOffset` | yes | verified | verified | verified | verified |
| `WindowedCount` | yes | verified | verified | verified | verified |
| `WindowedExists` | yes | verified | verified | verified | verified |
| `BoundedCount` |  | verified | verified | verified | verified |
| `CheckedSum` |  | verified | verified | verified | verified |
| `CountAndCheckedSum` |  | verified | verified | verified | verified |
| `WholeQueryExtremesAndAvg` |  | verified | verified | verified | verified |
| `GroupByAggregate` |  | verified | verified | verified | verified |
| `MultiBlockStageBarrier` |  | verified | verified | verified | verified |
| `StringContains` |  | verified | verified | verified | verified |
| `TextPattern` |  | refused | refused | refused | refused |
| `DistinctStage` |  | verified | verified | verified | verified |
| `DecimalColumnAndArith` |  | verified | verified | verified | verified |
| `ExactDecimalDivision` |  | verified | refused | verified | refused |
| `SemiJoinWithWithout` |  | verified | verified | verified | verified |
| `InnerJoinProjectAndGroup` |  | verified | verified | verified | verified |
| `Utf8ByteLen` |  | verified | verified | verified | verified |
| `UnicodeCharCount` |  | verified | verified | verified | verified |
| `NulInText` |  | verified by rejecting the value | verified by rejecting the value | verified by executing it | verified by executing it |
| `EnumDeclarationOrderSort` |  | verified | verified | verified | verified |
| `EnumOrderedComparison` |  | verified | verified | verified | verified |
| `NestedValuePath` |  | verified | verified | verified | verified |
| `IntegerWidths` |  | verified | verified | verified | verified |
| `CharColumn` |  | verified | verified | verified | verified |
| `BytesEquality` |  | verified | verified | verified | verified |
| `BytesOrder` |  | verified | verified | verified | refused: the server orders binary data by length first |
| `FloatOrder` |  | verified | verified | verified | verified |
| `NonFiniteFloatGuard` |  | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value |
| `TimestampOrder` |  | verified | verified | verified | verified |
| `SubMillisecondTimestamps` |  | verified | verified | verified | refused: a BSON date holds milliseconds |
| `DateOrder` |  | verified | verified | verified | verified |
| `UuidColumn` |  | verified | verified | verified | verified |
