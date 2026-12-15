# Choosing a source

[First query](../README.md) · [Query reference](QUERY.md) · [Worked examples](SCENARIOS.md) · [Conformance matrix](#conformance-matrix)

The LinqR engine runs collection queries directly. Add a provider to use
the same expressions on another source. A database provider translates the
request and asks the database for the result. A stream provider processes
rows as they arrive.

Use `apply` to bind a [saved plan](QUERY.md#plans-filters-and-questions) or
`ask` to answer a saved question. Every terminal returns a lazy `Exec` handle
(`.await` across all sources; `.run()` on synchronous sources). The source
determines which operations it can execute, how it delivers results and what it
can report about progress. Unsupported operations return an [error](#errors).

| Source | Dependency | Execution |
| --- | --- | --- |
| Rust collections | `linqr` | Borrow, move or collect rows synchronously (`.run()?`) or via `.await?`. |
| SQLite | `linqr-sqlite` | `Sqlite::in_memory()` and `Sqlite::open(path)` run synchronously (`.run()?`) or asynchronously (`.await?`, offloading onto one worker per active async connection with zero Tokio dependency). |
| SQLite through SQLx | `linqr-sqlx` | `SqlxSqlite::pool(pool)` and `SqlxSqlite::tx(&mut tx)` use an existing connection without LinqR functions. See the [headless limits](#storage-types). |
| PostgreSQL | `linqr-sqlx` | `Postgres::pool(pool)` and `Postgres::tx(&mut tx)` run asynchronous queries through SQLx. |
| JSON documents | `linqr-jsondoc` | `JsonDoc::new()` executes document pipelines in process with `serde_json`. Use `.run()?` or `.await?`. |
| MongoDB | `linqr-mongodb` | `MongoSync::db(&db)` runs synchronously (`.run()?`); `Mongo::db(&db)` and `Mongo::connect(..)` use the native async driver (`.await?`). |
| Live streams | `linqr-stream` | `Feed` consumes an async stream as rows arrive. |
| Files | `linqr-fs` | [List entries or follow changes](SCENARIOS.md#16-which-rust-files-change) from a directory. |
| Guarded wire JSON | `linqr-wire` | Exposes `Guard`-filtered JSON Schema / MCP descriptors and executes bounded `ScalarRow` JSON queries: every request has a row limit, a field sorts once, a filter nests at most 64 levels and its `in` lists hold at most 1,024 values together. Comparisons and `in` lists bind JSON numbers to the field’s float width. Values outside the finite range are refused. |

## Try the ticket queries

Use the [ticket type, rows and rules](../README.md) in an
async function that returns `Result`. Add [the adapter dependencies](COMPATIBILITY.md#choose-dependencies)
beside `linqr`.

For a disposable SQLite table, add `linqr-sqlite` and run this before asking the
database. The table holds a copy of your vector's rows.

<!-- example: ticket_table -->
```rust
let db = linqr_sqlite::Sqlite::in_memory()?;
let table = db.create_table::<Ticket>()?;
db.insert(&tickets)?;
```

For a feed, add `linqr-stream`. This finite feed replays the same tickets in
order and stands in for arrivals. Each subscription starts with its own empty input.

<!-- example: ticket_feed -->
```rust
let feed = linqr_stream::Feed::replay(tickets);
```

Ask the feed to follow a count. This one counts the open tickets worth eight
points or more.

<!-- example: ticket_changes -->
```rust
let reviews = Ticket::filter(|t| t.open && t.points >= 8).count();
let updates = feed.changes(&reviews);
```

Await the answers of this finite feed. Tickets 42 and 43 qualify, so the count
changes twice. For an unbounded feed,
[read each answer as it arrives](SCENARIOS.md#19-render-a-total-and-follow-updates).

<!-- example: ticket_answers -->
```rust
assert_eq!(updates.await?, [1, 2]);
```

A running sum must fit the output type at every observed prefix.
For the values `[i64::MAX, 1, -1]`, a final sum fits in `i64` because the
accumulator is wider. `changes` reports `ArithmeticOverflow` on the second
arrival, when the running sum first exceeds `i64::MAX`.

## Use an existing connection

Your application owns schema changes, transactions and writes.
Wrap a PostgreSQL pool with `Postgres::pool(pool)` or an active transaction with
`Postgres::tx(&mut tx)`. Use `table::<Ticket>()` for the mapped name or
`table_named::<Ticket>("backlog")` for an existing table.
`Sqlite::open(path)` opens a file-backed SQLite database; use SQLx for a caller-owned
SQLx SQLite connection. For MongoDB, [wrap a driver database](#mongodb-execution).

Managed SQLite cursors keep one statement per reader and deliver one row
at startup, then up to 32 rows per refill. A paused reader leaves the connection available to other queries.
Sync reads run on the calling thread. Async reads share a worker that starts on
demand. A reader can alternate between `pull_sync` and `pull`. Dropping a reader
cancels pending work and releases its statement at the next opportunity.
`with_connection` requires exclusive mutable access. Close suspended statements
first or the call returns an error.

Counted reads may materialize results to determine the output total. `.uncounted()`
allows an earlier first row. Neither mode promises snapshot isolation from writes
on the same connection. [SQLite leaves visibility of such writes undefined](https://www.sqlite.org/isolation.html)
during an active read. Finish the traversal before changing its input on the same
handle, or use separate connections with appropriate transaction isolation.

PostgreSQL `create_table` and `create_table_named` create ordinary logged tables.
If a table with that name exists, creation fails and the table stays intact.
Use `insert_named` to append to an existing table. Temporary tables belong to a
single database session. Use `create_temp_table_named` with a transaction or a
dedicated connection. Use an explicit transaction for atomic creation and loading.

PostgreSQL reports an evaluation error, such as an overflow or a division by
zero, as a failed statement. Inside `Postgres::tx(&mut tx)` that failure aborts
the transaction, and PostgreSQL refuses every later statement until you roll
back. LinqR opens no savepoint of its own. To keep the earlier work, run the
query in a savepoint (`tx.begin()`), then roll back the savepoint on error.

For caller-owned connections, `linqr_store::sql` compiles plans into dialect-aware SQL chunks
and recommends covering indexes (`advise_indexes`), `linqr-sqlx` binds chunks directly into
`sqlx::QueryBuilder<Sqlite>` or `sqlx::QueryBuilder<Postgres>` without `rusqlite`, and
`MongoArtifact` binds a BSON pipeline or emits a filter-only collection validator.
The Garde bridge maps `Policy<T>` structural clause columns onto `garde::Report` field paths.
The Cedar bridge emits a `when` clause or lifts a partial authorization response for an unknown
resource into a typed `Filter<T>`. For nested optional fields, use a presence
test rooted at the resource, such as `resource has address.city`. Evaluating a
parent attribute first can produce an error when that attribute is absent.
LinqR declines to lift that form. See [SQLx transactions](SCENARIOS.md#14-add-a-rule-audit-to-a-caller-owned-sqlx-transaction)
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
use linqr_store::sql::{relational, table_name};

#[relational(table = "people")]
#[derive(Queryable)]
struct Person {
    id: u64,
    #[relational(column = "full_name")]
    name: String,
}

assert_eq!(table_name(Person::schema()), "people");
```

SQL orders enum variant names by declaration rank with a `CASE` expression.
Documents use Rust field names and enum variant names. Both document providers
read and write through the schema without `serde`. Document field renaming is unsupported.

### Storage types

SQLite uses `INTEGER`, `REAL`, `TEXT` and `BLOB`. A timestamp is microseconds, a date is days,
and a UUID is 16 bytes. Store `Decimal` as a **24-byte BLOB** using `Decimal::to_ordered_bytes()`.
Decode it with `Decimal::from_ordered_bytes`. This encoding preserves numeric order and equality.
The managed store registers functions for checked integer, float and decimal arithmetic, Unicode
case folding, and exact float `IN` set membership (encoded via compact binary payloads without
`serde_json`).

**Headless SQLite** covers `compile_sqlite`, `compile_sqlite_where` and
`SqlxSqlite`. These paths cannot assume functions are installed on the target
connection. They refuse checked arithmetic, checked sums, floating-point set
membership and Unicode case conversion. This includes `ieq` and `icontains`,
even with an ASCII search term. Use managed SQLite for these operations.
Both SQLite modes store signed 64-bit integers. Choose an explicit unique
ordering for a stable page.

PostgreSQL (`linqr-sqlx`) uses `BOOLEAN`, `BIGINT`, `DOUBLE PRECISION`, `NUMERIC` (for `Decimal`),
`TEXT COLLATE "C"` (with ICU `"und-x-icu"` for Unicode `LOWER`/`UPPER` case folding) and `BYTEA`
(for byte strings). Map `Uuid` to `UUID`, `Date` to `DATE` and `Timestamp` to `TIMESTAMPTZ`.
PostgreSQL reads also accept `SMALLINT` and `INTEGER` for integer columns and computed results.
Stored unsigned fields and bound values must fit `BIGINT`. Unsigned arithmetic and sums
use `NUMERIC` intermediates and check the full `u64` result range. For example, adding
two rows of 6,000,000,000,000,000,000 returns 12,000,000,000,000,000,000.
Timestamps represent UTC instants at microsecond
precision. Infinite dates and times and values outside the shared finite range return
`StorageError::Value`.

JsonDoc uses `serde_json` and a typed representation that encodes byte strings, decimals,
timestamps and UUIDs losslessly. MongoDB uses native double, `Decimal128`, date and binary types.
MongoDB stores a `Date` as midnight on that date. It orders binary data by length first, so the
adapter refuses `BytesOrder` and `min` or `max` on `Vec<u8>`. Because MongoDB's `$toLower` and
`$toUpper` fold ASCII only, `linqr-mongodb` refuses `CaseFold` (`to_lowercase`, `to_uppercase`,
`icontains`, `istarts_with`, `iends_with`, `ieq`).

A document store holds what any writer put there. On JsonDoc and MongoDB, a comparison is
false for a document that lacks the compared field, holds null in it, or holds an enum name
the entity does not declare, and a Boolean column counts only when it holds `true`. A
mandatory scope's conjuncts run as query operators ahead of any checked expression, so the
scope selects the same documents whatever the caller's query adds. Reading such a field
into a row is an error.

Managed SQLite and JsonDoc read an integer stored in an `f64` field when it is
that float exactly, such as 2^53. They return an error for a wider integer such
as 2^53 + 1. They never round it. This covers the value read. An expression the
engine evaluates on such a stored integer is not checked.

## Grouping and joins

Collections, managed SQLite, PostgreSQL, JsonDoc and MongoDB support row queries,
count, existence, bounded cardinality, distinct values, stateless keyset pagination
(`seek_after`), dynamic `ScalarRow` projection (`select_fields`), projected groups,
relationship filters (`with` / `without` / `has` / `lacks`), composite-key inner joins,
`left_join` and [aggregates](QUERY.md#group-members-or-compute-measures).

To run a multi-relation query on SQLite, PostgreSQL, JsonDoc or MongoDB, obtain the input
`Dataset` handles (`table` or `collection`) from one `Db` binding (`Sqlite`, `Postgres`,
`JsonDoc`, `MongoSync`, or `Mongo`). Each side's mandatory `.scoped(..)` or `.scoped_permit(..)`
filter and pre-join stages apply before matching, and cross-database handle combinations are
refused before sending a command.

A filter written after a join or a grouping tests only the rows the earlier filters kept,
each input's mandatory scope included. A SQL planner may move such a filter down beside the
earlier ones and test the cheaper first. When the later filter can fail, managed SQLite and
PostgreSQL therefore close each join input and the grouped rows to the planner (`OFFSET 0`),
so a division by zero on a hidden row is never reported. A filter that cannot fail leaves
them open, and the planner keeps its choice of index.

Member lists (`g.rows()`, `Groups<K, _>`) and borrowed `.pairs()` require in-memory
collections. `Feed` filters, projects, skips and takes in arrival order. It supports
one, count, existence, bounded cardinality, `rows()` / `pages(n)` pulls and single-pass
whole-stream aggregates with constant accumulator space. It refuses sorting, grouping, distinct
and joins before polling upstream with `FeedError::UnsupportedSort`, `UnsupportedGroup`,
`UnsupportedDistinct` or `UnsupportedJoin`. `Feed::replay(rows)` builds a feed that delivers
rows already in memory and then ends. `changes` is a stream, and awaiting it on a feed that
ends collects every answer in order.

### MongoDB execution

Here `raw_db` is a synchronous `mongodb::sync::Database` holding a `"scoped"` collection of ticket
documents. Each terminal uses its own aggregation. The scope supplies the first `$match`.

<!-- example: mongo_scope -->
```rust
use linqr_mongodb::MongoSync;

let mongo = MongoSync::db(&raw_db);
let tickets = mongo.collection_named::<Ticket>("scoped");
let tenant = tickets.scoped(|t| t.tenant_id == 42);
let urgent: Vec<Ticket> = (&tenant)
    .query(|t| t.open && t.assignee != Some("bot") && t.title.contains("fix"))
    .order_by(|t| ((t.points, SortDir::Desc), t.id))
    .take(10)
    .run()?;
let points = (&tenant).query(|t| t.open).sum(|t| t.points).run()?;
let open = (&tenant).query(|t| t.open).count().run()?;
```

`linqr_store::doc` compiles the pipeline. The server applies the tenant scope, filters and windows
and returns the rows or scalar. Empty input and all-null inputs total zero. Integer `.sum()`
accumulates associatively in `Decimal128` and range-checks `i64`/`u64` bounds at completion.
`Decimal` values bind as native BSON `Decimal128` with 96-bit scale-28 range checks. Floating-point
sums and selectors with checked arithmetic use an ordered server-side fold to preserve rounding and
the first arithmetic error. Ordered folds for decimals, floats and checked expressions
buffer the referenced values for each group on the server. Memory use grows with the
largest group and the size of those values. Test representative group sizes against
the server's aggregation limits. An ordered fold can fail before it returns a scalar.

MongoDB generates missing `_id` values on insert. `insert_ordered` sends rows in batch
order. Sorting by `_id` does not establish insertion order across writers. Specify an
explicit unique final key for reproducible windows. A suffix match uses the absolute
end of the string, so `"notes.rs\n"` does not end with `".rs"`.

## Progress and counts

| Source | Open a cursor or terminal | Facts at startup |
| --- | --- | --- |
| Vec / slices | `.run()?` or `.await?` | Exact input length. A projection, sort or window can also preserve a known output count. |
| `linqr_mongodb::Mongo` (`Dataset`) | `.await?` | `rows()` cursors compute the exact post-query count in the same aggregation (`RunFacts::output(n)`), or skip counting with `.rows().uncounted()`. |
| `linqr_sqlite::Sqlite` (`Dataset`) | `.run()?` or `.await?` | Streams rows on demand through a 32-row bounded cursor (`COUNT(*) OVER ()` for `rows()`, omitted on `.rows().uncounted()`). Each refill releases the connection before delivering the batch. |
| `linqr_sqlx::Postgres` (`Dataset`) | `.await?` | Streams rows from SQLx pool cursors with `COUNT(*) OVER ()` exact post-query totals (omitted on `.rows().uncounted()`); active transaction cursors materialize on `&mut Transaction`. |
| `linqr_stream::Feed::new(stream)` | `.await?` | An open stream counts arrivals and yielded rows (`RunFacts::stream()`). Its total stays unknown. |

Attach a `Monitor::new()` via `.monitor(mon)` to any `Exec` or `Rows` cursor to observe startup
facts, delivered items, deduplicated integer percentages, completion reports, errors or cancellation.
Use `.report()` on `Exec` when you want `(Output, RunReport)` directly.

## Inspect a run

`plan.describe()` explains intent locally. On SQLite, PostgreSQL and MongoDB `Dataset` handles,
`let evidence = ranked.explain().await?;` (or `.explain()` synchronously on `Sqlite` / `MongoSync`)
asks the database to plan the query while keeping `ranked` reusable. The report omits predicate
values, command text and rejected alternatives.

Use `ranked.report().await?` (or `.monitor(Monitor::new().on_finish(..))`) to measure
`opened_after`, `first_row_after` and `elapsed` wall-clock delivery times without issuing an extra query.

## Errors

Database adapters return `linqr_store::StorageError`. Match the category
to decide how to handle a failure. Each provider attaches a specific cause.

- `Unsupported(reason)` means the provider cannot express this operation.
- `Value(reason)` means the adapter cannot represent a value exactly.
- `Eval(..)` reports a query error such as overflow or division by zero.
- `Engine(reason)` reports a database or driver failure or an invalid stored value, including
  `linqr::DecodeError` when a column falls outside its Rust type.

Managed SQLite and JsonDoc support exact decimal division. PostgreSQL and MongoDB
refuse it during compilation. Headless SQLite refuses arithmetic that needs managed
checked functions.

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

Use `reason::<T>()` to inspect a nested cause such as `SqliteRefusal`, `SqlxRefusal`,
`MongoRefusal` or `JsonDocRefusal`.

## Conformance matrix

Each column below represents an execution mode. `certify` checks its results and
runs 27 deliberately altered implementations to test the suite itself. Each mode
must pass all six mandatory capabilities. A refusal means the mode cannot cover
the entire capability. Individual queries in that category may still work.
For instance, a simple distinct projection can work on SQLx SQLite even though
the full distinct suite includes checked expressions.

The [verification guide](VERIFICATION.md) lists the server versions and commands.
JsonDoc exercises the shared document compiler in process. Only the MongoDB
column measures execution on a live MongoDB server.

| Capability | Mandatory | Managed SQLite | SQLx SQLite | PostgreSQL 19 | `linqr-jsondoc` | `linqr-mongodb` (live) |
| --- | --- | --- | --- | --- | --- | --- |
| `BasicFilter` | yes | verified | verified | verified | verified | verified |
| `NullableTwoValuedEq` | yes | verified | verified | verified | verified | verified |
| `InSet` |  | verified | verified | verified | verified | verified |
| `TotalOrderSort` | yes | verified | verified | verified | verified | verified |
| `WindowTakeOffset` | yes | verified | verified | verified | verified | verified |
| `CheckedProjection` |  | verified | refused | verified | verified | verified |
| `WindowedCount` | yes | verified | verified | verified | verified | verified |
| `WindowedExists` | yes | verified | verified | verified | verified | verified |
| `BoundedCount` |  | verified | verified | verified | verified | verified |
| `CheckedSum` |  | verified | refused | verified | verified | verified |
| `CountAndCheckedSum` |  | verified | refused | verified | verified | verified |
| `WholeQueryExtremesAndAvg` |  | verified | refused | verified | verified | verified |
| `GroupByAggregate` |  | verified | refused | verified | verified | verified |
| `MultiBlockStageBarrier` |  | verified | refused | verified | verified | verified |
| `StringContains` |  | verified | verified | verified | verified | verified |
| `StringEndsWith` |  | verified | verified | verified | verified | verified |
| `CaseFold` |  | verified | refused | verified | verified | refused: `$toLower`/`$toUpper` fold ASCII only |
| `TextPattern` |  | refused | refused | refused | refused | refused |
| `DistinctStage` |  | verified | refused | verified | verified | verified |
| `DecimalColumnAndArith` |  | verified | refused | verified | verified | verified |
| `ExactDecimalDivision` |  | verified | refused | refused | verified | refused |
| `UnsignedAndFloatArith` |  | verified | refused | verified | verified | verified |
| `OptionOrder` |  | verified | verified | verified | verified | verified |
| `SemiJoinWithWithout` |  | verified | verified | verified | verified | verified |
| `InnerJoinProjectAndGroup` |  | verified | refused | verified | verified | verified |
| `CompositeAndLeftJoin` |  | verified | verified | verified | verified | verified |
| `Utf8ByteLen` |  | verified | verified | verified | verified | verified |
| `UnicodeCharCount` |  | verified | verified | verified | verified | verified |
| `NulInText` |  | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value | verified by executing it | verified by executing it |
| `EnumDeclarationOrderSort` |  | verified | verified | verified | verified | verified |
| `EnumOrderedComparison` |  | verified | verified | verified | verified | verified |
| `NestedValuePath` |  | verified | verified | verified | verified | verified |
| `IntegerWidths` |  | verified | verified | verified | verified | verified |
| `CharColumn` |  | verified | verified | verified | verified | verified |
| `BytesEquality` |  | verified | verified | verified | verified | verified |
| `BytesOrder` |  | verified | verified | verified | verified | refused: the server orders binary data by length first |
| `FloatOrder` |  | verified | verified | verified | verified | verified |
| `NonFiniteFloatGuard` |  | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value |
| `TimestampOrder` |  | verified | verified | verified | verified | verified |
| `SubMillisecondTimestamps` |  | verified | verified | verified | verified | refused: a BSON date holds milliseconds |
| `DateOrder` |  | verified | verified | verified | verified | verified |
| `UuidColumn` |  | verified | verified | verified | verified | verified |
