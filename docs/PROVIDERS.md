# Choosing a source

Use `linqr` alone for in-memory collections, add a database adapter to run queries against a store, or wrap an async stream in `linqr-stream::Feed` to follow arrivals.

[Choose an adapter](#choose-an-adapter) · [Try three sources](wiki/Follow-a-count.md) · [Use an existing connection](#use-an-existing-connection) · [Conformance matrix](#conformance-matrix)

## Try the ticket queries

Starting from the [four tickets](wiki/Run-the-example.md) inside an async function returning `Result`, save the filter and count for open, unassigned tickets:

<!-- example: provider_filter -->
```rust
let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
let reviews = waiting.count();
let local = tickets.ask(&reviews)?; // 2
```

Add `linqr-sqlite`. Copy the rows into a temporary table and ask it the same question.

<!-- example: ticket_table -->
```rust
let db = linqr_sqlite::Sqlite::in_memory()?;
let table = db.create_table::<Ticket>()?;
table.verify().await?;
db.insert(&tickets)?;
let stored = table.ask(&reviews).await?; // 2
let direct = db.blocking().table::<Ticket>().ask(&reviews)?; // 2
```

Both handles share one SQLite connection. `verify()` checks the live schema of
the mapped table. On the calling thread use `db.blocking().table::<Ticket>().verify()?`.
Mapping a handle performs no I/O and verification never changes a table. Pick direct reads when the caller
can block. Inside an async function, `.await` belongs on the final answer.
A synchronous function using an async-only store needs the application's
executor at that boundary, for example `runtime.block_on(table.ask(&reviews))?`.
LinqR never creates a runtime for a query.

For a feed, add `linqr-stream`. This finite feed replays the same tickets in
order and stands in for arrivals. Each subscription starts with its own empty input.

<!-- example: ticket_feed -->
```rust
let feed = linqr_stream::Feed::replay(tickets);
```

Ask the feed to follow the count as the tickets arrive.

<!-- example: ticket_changes -->
```rust
let updates = feed.running().ask(&reviews);
```

Await the answers of this finite feed. Tickets 41 and 43 qualify, so the count
changes twice. For an unbounded feed,
[read each answer as it arrives](wiki/Follow-a-count.md#what-if-the-stream-never-ends).

<!-- example: ticket_answers -->
```rust
assert_eq!(updates.await?, [1, 2]);
```

A running sum must stay within the output type at every observed prefix. On `[i64::MAX, 1, -1]`, a final `sum()` fits in `i64` because the accumulator uses `i128`, whereas `running().sum(...)` returns `ArithmeticOverflow` on the second arrival as soon as the prefix exceeds `i64::MAX`.

## What reaches the database?

You can inspect the PostgreSQL predicate for `waiting` without opening a connection:

<!-- example: pg_waiting -->
```rust
use linqr_sqlx::PushFilter;
let mut predicate = sqlx::QueryBuilder::<sqlx::Postgres>::new("");
predicate.push_filter(&waiting)?;
```

The filter compiles to `(("open") AND (("assignee" IS NULL)))`.

If every ticket also carries a tenant ID, restrict the table before
applying a filter supplied by a caller.

<!-- example: provider_scope -->
```rust
let tenant_table = table.scoped(|t| t.tenant_id == current_tenant);
```

The scope stays in effect even if a later filter accepts every row.
For column permissions, see [the wire adapter](../adapters/linqr-wire/README.md).

## Bounded local completion

By default, a native query fails if the adapter cannot execute an operation.
To match a wildcard on the [ticket table](#try-the-ticket-queries), allow up
to three candidates per execution. SQLite filters out the closed ticket.
The local evaluator checks the three open tickets and returns one ID.

<!-- example: bounded_pattern -->
```rust
let limited = table.locally(3);
let matches = limited
    .query(|t| t.open && t.assignee.unwrap_or("").matches_pattern("J?", None))
    .select(|t| t.id)
    .all().await?;
assert_eq!(matches, [42]);
```

The allowance covers rows entering local evaluation. Reading a fourth candidate
stops the cursor with `StorageError::Unsupported`. Inspect
`error.reason::<linqr_store::CandidateLimit>()` to distinguish this case.
A streaming caller may already have received rows. A fully native execution
uses no local allowance.

On a single SQLite, PostgreSQL, MongoDB or JSON document source, the provider
keeps mandatory predicates and any safe initial filters and ordering. A scope
it cannot enforce fails before reading. A split keeps result windows, groups
and reductions local. The provider can limit transfer to one row beyond the
allowance to detect overflow. Use `explain()` to see `STORE_PREFIX` and
`LOCAL_RESIDUAL`, including the reason and cap. The run report records
candidates in `progress.seen` and results in `progress.yielded`. The probe
that exceeds the allowance counts as seen. It never counts as delivered.
For example, if only the first and fourth candidates match and the allowance
is three, a streaming reader can receive one row before the error. Its
progress then shows four seen and one yielded.

Use `.locally(n).opaque(&[field])` when the provider cannot compare a stored
leaf. Add `.decode_with(|field, value| ...)` to restore each requested opaque
cell to its logical scalar before local evaluation. Stored values must still
fit the adapter's representation. A mandatory scope using an opaque leaf is
refused. For joins across sources, use `locally((left, right), max_rows)`.

## Choose an adapter

Use `plan.on(source)` to bind a [saved plan](QUERY.md#rules-plans-and-questions) or `ask` to answer a saved question. Use `?` on a synchronous answer and `.await?` on an asynchronous answer. Unsupported operations return a typed [`StorageError`](#errors).

### Core collections and relational databases

| Source | Dependency | MSRV / runtime | Execution |
| --- | --- | --- | --- |
| Rust collections | `linqr` | `1.89` / none | Borrow, move, or collect rows synchronously. |
| SQLite (managed) | `linqr-sqlite` | `1.89` / none (bundled SQLite) | `Sqlite::in_memory()` and `Sqlite::open(path)` return worker-backed handles. Use `db.blocking()` for direct reads on the same connection. |
| SQLite through SQLx | `linqr-sqlx` | `1.94` / `tokio` | `SqlxSqlite::pool(pool)` and `SqlxSqlite::tx(&mut tx)` use an existing connection without LinqR's custom SQLite functions. See [headless limits](#storage-types). |
| PostgreSQL (+ `pgvector`) | `linqr-sqlx` | `1.94` / `tokio` | `Postgres::pool(pool)` and `Postgres::tx(&mut tx)` run async queries through SQLx; call `.with_pgvector()` for `vector(N)` columns and native `<->`/`<=>`/`<#>` pushdown. |

### Document, columnar, key-value, and vector engines

| Source | Dependency | MSRV / runtime | Execution |
| --- | --- | --- | --- |
| JSON documents | `linqr-jsondoc` | `1.89` / none | `JsonDoc::new()` runs document pipelines in process with `serde_json`. |
| MongoDB | `linqr-mongodb` | `1.94.1` / `tokio` | `MongoSync::db(&db)` runs synchronously; `Mongo::db(&db)` and `Mongo::connect(..)` use the async driver (`.await?`). |
| Apache Parquet | `linqr-parquet` | `1.89` / none | `Parquet::in_memory()` and `Parquet::open_dir(path)` query Parquet files and Arrow `RecordBatch`es in process with `ProjectionMask` column pruning and sound row-group statistics skipping. |
| redb | `linqr-redb` | `1.89` / none | `Redb::in_memory()` and `Redb::open(path)` query single-file or in-memory pure-Rust key-value tables with B-tree `PointGet`, `MultiPointGet`, and `KeyRange` pushdown. |
| Qdrant | `linqr-qdrant` | `1.89` / none (`tls` enabled by default) | `Qdrant::connect(url)` queries live Qdrant collections over REST with pre-filtered `/points/query` pushdown, `QdrantSearchMode::Exact` default, and opt-in `QdrantSearchMode::Approximate { hnsw_ef }`. |

### Streams, files, and wire/policy bridges

| Source / boundary | Dependency | MSRV / runtime | Role |
| --- | --- | --- | --- |
| Live streams & watches | `linqr-stream` | `1.89` / none | `Feed` folds arrivals; `follow` refreshes scalars on signals; `changes(capacity)?` / `KeyedView::follow` reconcile keyed deltas. |
| Filesystem | `linqr-fs` | `1.91` / `tokio` | [List entries or follow live changes](SCENARIOS.md#16-which-rust-files-change) from a directory. |
| JSON queries & MCP | `linqr-wire` | `1.89` / none | [Check fields, permits, veiling, and limits](../adapters/linqr-wire/README.md) and emit JSON Schema / MCP tool descriptors. |
| Text console & codecs | `linqr-codec` | `1.89` / none | [Parse console commands](../adapters/linqr-codec/README.md) into `WireQuery` and write presented answers to JSON, NDJSON, CBOR or SSE. Protobuf rows require a schema. |
| Cedar / Garde bridges | `linqr-cedar`, `linqr-garde` | `1.89` / none | Emit Cedar `when` clauses / lift partial auth into `Rule<T>`, or run `Policy<T>` inside Garde validation. |
| Execution tracing | `linqr-tracing` | `1.89` / none | [Record timing and row counts](../adapters/linqr-tracing/README.md) with a monitor. |

### JSON request limits

`linqr-wire` can describe the permitted fields and operators through
JSON Schema and MCP tool descriptors. It supports row queries, `distinct`,
`count`, `exists`, `aggregate` and `group_by`, as well as text filters
such as `istarts_with` and `iends_with`.

Each request enforces a row limit, allows each sort field at most once, caps filter nesting at 64 levels, and limits total values across all `in` lists to 1,024. Grouping by a veiled column is refused. Comparisons and `in` lists bind numbers at the field's float width and reject out-of-range values.

## Use an existing connection

`linqr-sqlx` enables `postgres` and `sqlite` by default. For one backend, disable
default features and enable only that backend. For async-only MongoDB, disable
the default `sync` feature of `linqr-mongodb`. Its upstream driver still enables
Tokio macros.

Managed SQLite tables and histories, Redb buckets and Parquet datasets compare a versioned logical descriptor before reading stored rows. The descriptor includes key order, logical paths, mapped names, nullability, optional parent boundaries, enum order, element domains and codec version. A custom column with an unspecified domain cannot be fingerprinted. See the migration instructions for [SQLite](../adapters/linqr-sqlite/README.md#logical-schema-checks), [Redb](../adapters/linqr-redb/README.md#logical-schema-checks) and [Parquet](../adapters/linqr-parquet/README.md#logical-schema-checks).

For external databases the application declares the entity mapping and owns schema changes, transactions and writes. Wrap a PostgreSQL pool with `Postgres::pool(pool)` or an active transaction with `Postgres::tx(&mut tx)`, calling `table::<Ticket>()` for the mapped name or `table_named::<Ticket>("backlog")` for an existing table. Use `Sqlite::open(path)` for file-backed managed SQLite, `SqlxSqlite` for a caller-owned SQLx SQLite pool or transaction, and `Mongo::db` or `MongoSync::db` for an existing [MongoDB handle](#mongodb-execution).

Managed SQLite cursors keep one statement per reader, delivering one row at startup and up to 32 rows per refill; a paused reader frees the connection for other queries. A reader from `db.blocking()` runs on the calling thread. A reader from `db` uses the shared worker and awaits each pull. `with_connection` needs exclusive mutable access, so close suspended statements first or it returns an error.

`.with_total()` can require materializing the selected rows before the first delivery. The default skips that count. Neither mode guarantees snapshot isolation from writes on the same connection ([SQLite leaves visibility of concurrent same-connection writes undefined](https://www.sqlite.org/isolation.html)), so finish a traversal before mutating its table on that handle or use separate connections.

PostgreSQL `create_table` and `create_table_named` create regular logged tables and fail without modifying an existing table of the same name; use `insert_named` to append. Temporary tables live for one session, so call `create_temp_table_named` inside a transaction or on a dedicated connection, and wrap creation and loading in an explicit transaction when they must be atomic.

PostgreSQL reports evaluation errors such as overflow or division by zero as statement failures. Inside `Postgres::tx(&mut tx)`, a failed statement aborts the transaction until you roll back, and LinqR does not create savepoints automatically; wrap fallible queries in `tx.begin()` if you want to roll back only the savepoint.

For caller-owned connections, `linqr_store::sql` compiles plans into dialect-aware SQL chunks and suggests covering indexes with `IndexDialect::Postgres.advise_indexes([&reviews])`, `linqr-sqlx` binds chunks into `sqlx::QueryBuilder<Sqlite>` or `sqlx::QueryBuilder<Postgres>` without `rusqlite`, and `MongoArtifact` binds a BSON pipeline or emits a filter-only collection validator. The Garde bridge maps `Policy<T>` clause columns onto `garde::Report` field paths. The Cedar bridge emits `when` clauses and lifts partial authorization responses for unknown resources into typed `Rule<T>` values; for nested optional fields, test presence from the resource (`resource has address.city`) rather than evaluating a potentially absent parent attribute first, which LinqR declines to lift. See [SQLx transactions](SCENARIOS.md#14-add-a-rule-audit-to-a-caller-owned-sqlx-transaction) and [Cedar policies](SCENARIOS.md#15-reuse-a-rule-at-a-policy-boundary).

## Replacing a dataset

Replacement helpers validate local values across the batch before discarding
the previous rows. A value error in the last row leaves the old data intact.
Publication and recovery depend on the adapter.

| Adapter | When readers can see the replacement |
| --- | --- |
| SQLite | A savepoint covers deletion and insertion. A failed insert rolls both back. History appends also roll back if retention trimming fails. |
| redb | The write transaction publishes at commit. |
| JsonDoc | The encoded collection replaces the old one under the lock. |
| Parquet | The adapter swaps in-memory parts or persists a prepared temporary file over the managed path. Readers with an open file can finish on the old version. |
| MongoDB (sync and async) | Deletion precedes ordered insertion. A server validator can leave an empty collection or an inserted prefix. |
| Qdrant | Clearing precedes upserts in chunks of 256. A failed chunk can leave earlier chunks visible. |

For both remote seeding helpers, inspect the target after an ambiguous failure
before deciding whether to retry. For atomic cutover, stage and validate a
separate collection and switch the binding, or use a suitable database transaction.

## Cursor lifetime

Dropping a [pending read](QUERY.md#reading-rows-and-pages) lets the caller
resume the same traversal. Drop the traversal itself to stop delivery and
release its cursor. The monitor reports local delivery. It cannot confirm
that a server interrupted a statement or rolled back a transaction.

| Source | What happens when the traversal drops |
| --- | --- |
| Managed SQLite | Queued work can be skipped before admission. An admitted operation can finish. The session reaps the statement immediately if available or on its next handoff. Failed savepoint cleanup prevents reuse. |
| SQLx pool | A streaming cursor closes its receiver and requests worker cancellation. The runtime must drive cleanup before the connection can return. Await pool closure before removing a SQLite file. |
| SQLx transaction | Rows are buffered under the transaction lock, which is released before cursor delivery. The caller owns transaction cleanup. |
| MongoDB | Async readers drop the driver cursor. Sync readers already hold a buffered answer. |
| Filesystem feed | Closing the receiver releases a blocked send and a wake signal releases an idle subscription. The producer can finish its current filesystem call. |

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

Note on unsigned IDs: SQLite, PostgreSQL, and MongoDB store signed 64-bit integers (`BIGINT` / `INTEGER`), so stored or bound `u64` values above `i64::MAX` return `StorageError::Value`. Use `i64` (or keep `u64` values within `0..=i64::MAX`) for tables targeting SQL or MongoDB.

SQL orders enum variant names by declaration rank with a `CASE` expression.
Documents use Rust field names and enum variant names. Both document providers
read and write through the schema without `serde`. Document field renaming is unsupported.

### Storage types

SQLite uses `INTEGER`, `REAL`, `TEXT`, and `BLOB`: timestamps and signed `Duration` values are microseconds (`INTEGER`), dates are days, UUIDs are 16 bytes, `Vector<N>` is a `4 * N`-byte `BLOB` of packed little-endian finite `f32` coordinates, `Vec<T>` array columns (for `T: ArrayElem`, keeping `Vec<u8>` as `BLOB`) are stored as canonical JSON `TEXT` queried via `json_each`/`json_array_length`, and `Decimal` is stored as a 24-byte `BLOB` via `Decimal::to_ordered_bytes()` (decoded with `Decimal::from_ordered_bytes`), preserving numeric order and equality. Managed SQLite registers custom window and scalar functions for checked integer, float, and decimal arithmetic and sliding-window sums/averages, Unicode case folding, exact vector distances (`VEC_L2`, `VEC_COSINE`, `VEC_INNER`), and exact float `IN` membership (using compact binary payloads without `serde_json`).

Headless SQLite (`compile_sqlite`, `SqliteStatement::predicate`, and `SqlxSqlite`) cannot assume those functions are registered on the connection, so it refuses checked arithmetic, checked sums, checked analytic window aggregates, floating-point `IN` sets, vector distance operators, array columns, and Unicode case conversion (including `ieq` and `icontains`, even for ASCII search terms). Both SQLite modes store signed 64-bit integers; add a unique final sort key for stable paging.

PostgreSQL (`linqr-sqlx`) uses `BOOLEAN`, `BIGINT` (including signed microsecond `Duration` columns with checked `make_interval(secs => ...)` / `EXTRACT(EPOCH FROM ...)` temporal arithmetic), `DOUBLE PRECISION`, `NUMERIC` (for `Decimal`),
`TEXT COLLATE "C"` (with ICU `"und-x-icu"` for Unicode `LOWER`/`UPPER` case folding), `BYTEA`
(for byte strings), and native typed arrays (`TEXT[]`, `BIGINT[]`, `BOOLEAN[]`, `DOUBLE PRECISION[]`,
`NUMERIC[]`, `UUID[]`, `DATE[]`, `TIMESTAMPTZ[]` with `cardinality`, `= ANY`, and `unnest` pushdown). Map `Uuid` to `UUID`, `Date` to `DATE` and `Timestamp` to `TIMESTAMPTZ`.
PostgreSQL reads also accept `SMALLINT` and `INTEGER` for integer columns and computed results.
Stored unsigned fields and bound values must fit `BIGINT`. Unsigned arithmetic and sums
use `NUMERIC` intermediates and check the full `u64` result range. For example, adding
two rows of 6,000,000,000,000,000,000 returns 12,000,000,000,000,000,000.

PostgreSQL checks running and full-partition `Decimal` window sums after
each addition. A later subtraction cannot erase an earlier overflow.
Other `Decimal` sum frames return `StorageError::Unsupported` on a native
read. For those frames, use an explicit candidate budget with `locally`
on a single dataset if local completion is appropriate. Nullable Boolean
minima and maxima ignore nulls and return null for an empty or all-null frame.

Timestamps represent UTC instants at microsecond
precision. Infinite dates and times and values outside the shared finite range return
`StorageError::Value`.

JsonDoc uses `serde_json` and a typed representation that encodes byte strings, decimals,
timestamps, UUIDs, and `Vector<N>` (as finite JSON float arrays) losslessly, and evaluates
`l2_distance`, `cosine_distance`, and `inner_product` natively. MongoDB uses native double,
`Decimal128`, date and binary types.
MongoDB stores a `Date` as midnight on that date. It orders binary data by length first, so the
adapter refuses `BytesOrder` and `min` or `max` on `Vec<u8>`. Because MongoDB's `$toLower` and
`$toUpper` fold ASCII only, `linqr-mongodb` refuses `CaseFold` (`to_lowercase`, `to_uppercase`,
`icontains`, `istarts_with`, `iends_with`, `ieq`). Plain PostgreSQL (`linqr-sqlx`) and
`linqr-mongodb` refuse `VectorDistance`; enabling `.with_pgvector()` on `linqr-sqlx` maps
`Vector<N>` to PostgreSQL `vector(N)`, pushes `l2_distance` (`<->`), `cosine_distance` (`<=>`
with non-finite zero-norm guards), and `inner_product` (`-(a <#> b)` with HNSW-friendly
`ORDER BY col <#> $1 ASC` for descending Top-K), verifies `vector(N)` dimensions in `verify()`,
and recommends HNSW indexes via `IndexDialect::Postgres.advise_indexes`.

Parquet (`linqr-parquet`) maps columns to native Arrow/Parquet types: `Boolean`, `Int64`, `UInt64`,
`Float64`, `Utf8`, `Binary`, `Date32`, `Timestamp(Microsecond, UTC)`, `Duration(Microsecond)`, `FixedSizeBinary(16)` for
`Uuid`, `FixedSizeBinary(24)` (`Decimal::to_ordered_bytes()`) for `Decimal`, and
`FixedSizeList<Float32>` for `Vector<N>`. `linqr_store::columnar` projects only referenced leaf
columns via Parquet `ProjectionMask` and prunes row groups using infallible stage-0 and
mandatory-scope min/max/null statistics.

Parquet registrations can shadow managed files. To change a shadowed file,
[detach its registration](../adapters/linqr-parquet/README.md#registrations-and-writes)
first. Use one writer per directory or coordinate independent writers externally.

Redb (`linqr-redb`) stores rows in a compact binary format keyed by order-preserving byte encodings
(`linqr_store::kv`) of the entity's `#[linqr(key)]` (or `id`) columns, pushing leading infallible
key predicates directly into B-tree `PointGet`, `MultiPointGet`, and `KeyRange` scans.

Qdrant (`linqr-qdrant`) stores columns as Qdrant point payloads with named `Euclid`, `Cosine`, and
`Dot` vectors per `Vector<N>` column. `linqr_store::vector` pushes infallible metadata pre-filters
and Top-K vector rankings directly to `/points/query` (`QdrantSearchMode::Exact` by default, or opt-in
`QdrantSearchMode::Approximate { hnsw_ef }`), falling back to pre-filtered `/points/scroll` for arbitrary
relational, grouped, and joined queries. The adapter uses lossless payload
fields for unsigned and floating-point equality. Ordering comparisons for
those types stay in LinqR. Use `Qdrant::connect_with_timeout` to set a
request deadline. HTTPS support is enabled by default.

For externally exposed Qdrant endpoints keep the default remote-only policy.
The [trusted host exception](../SECURITY.md#qdrant-scope-enforcement) permits
internal hosts to receive candidates for local scope checks. A mandatory
local check forces a scroll before ranking in either search mode.

A document store holds what any writer put there. On JsonDoc and MongoDB, a comparison is
false for a document that lacks the compared field, holds null in it, or holds an enum name
the entity does not declare, and a Boolean column counts only when it holds `true`. A
mandatory scope's conjuncts run as query operators ahead of any checked expression, so the
scope selects the same documents whatever the caller's query adds. Reading such a field
into a row is an error.

Managed SQLite and JsonDoc accept an integer stored in an `f64` field only when it is exactly representable as an `f64` (such as `2^53`), returning an error rather than rounding wider integers such as `2^53 + 1`. That check applies on read; expressions the engine evaluates on a pre-existing stored integer are not checked.

## Grouping and joins

Collections, managed SQLite, PostgreSQL, JsonDoc, MongoDB, Parquet, Redb and Qdrant support row queries,
count, existence, bounded cardinality, distinct values, stateless keyset pagination
(`seek_after`), dynamic `ScalarRow` projection (`select_fields`), projected groups,
relationship filters (`with` / `without`), composite-key inner joins,
`left_join` and [aggregates](QUERY.md#group-members-or-compute-measures).

To run a multi-relation query on SQLite, PostgreSQL, JsonDoc, MongoDB, Parquet, Redb or Qdrant, obtain the
input `Dataset` handles (`table`, `collection`, or `dataset`) from one `Db` binding (`Sqlite`,
`Postgres`, `JsonDoc`, `MongoSync`, `Mongo`, `Parquet`, `Redb`, or `Qdrant`). Each side's mandatory
`.scoped(..)` or `.under(&rule)` filter and pre-join stages apply before matching, and
cross-database handle combinations are refused before sending a command. Use [`locally`](#joining-different-sources) to opt in.

A filter written after a join or a grouping tests only the rows the earlier filters kept,
each input's mandatory scope included. A SQL planner may move such a filter down beside the
earlier ones and test the cheaper first. When the later filter can fail, managed SQLite and
PostgreSQL therefore close each join input and the grouped rows to the planner (`OFFSET 0`),
so a division by zero on a hidden row is never reported. A filter that cannot fail leaves
them open, and the planner keeps its choice of index.

Member lists (`g.rows()`, `Groups<K, _>`) and borrowed `.pairs()` require in-memory
collections. `Feed` filters, projects, skips and takes in arrival order. It supports
`first()`, `count()`, `exists()`, bounded cardinality, `stream()` / `chunks(n)` pulls and single-pass
whole-stream aggregates with constant accumulator space. It refuses sorting, grouping, distinct
and joins before polling upstream with `FeedError::UnsupportedSort`, `UnsupportedGroup`,
`UnsupportedDistinct` or `UnsupportedJoin`. `Feed::replay(rows)` builds a feed that delivers
rows already in memory and then ends. A running answer is a stream, and awaiting it on a feed that
ends collects every answer in order.

A running count over arrivals can only grow. To track the current matching count in a table that also allows updates or deletions, use [`follow`](SCENARIOS.md#19-render-a-total-and-follow-updates), which evaluates the question on the first poll and after each signal while suppressing unchanged answers. Because a refresh can miss a change that reverses between signals, use `Delta::matching` with before/after row pairs when every edit matters.

### Joining different sources

Which of the [stored tickets](#try-the-ticket-queries) are on a local shortlist
and still waiting for an assignee? Apply the rule on SQLite and join by ID.

<!-- example: local_shortlist -->
```rust
use linqr::prelude::*;
let shortlist = vec![42_i64, 43];
let (waiting_tickets, ids) = locally((table.query(waiting.test()), &shortlist), 4);
let matching = waiting_tickets.join(ids.on(|ticket, id| ticket.id == *id))
    .select(|ticket, _| ticket.id)
    .all().await?;
assert_eq!(matching, [43]);
```

`locally` accepts two to six inputs. Each source keeps its own mandatory scope
and window. If any input is asynchronous, await the answer. With only direct
sources the answer is a `Result`. A synchronous input still runs on the calling
thread. Use the same handles for `left_join`, `with` and `without`.

The limit counts rows transferred from all branches per execution. When
you combine handles with different limits, the smallest applies to the whole
join. Repeated probes count again. A source can return one extra row to
detect overflow.
`SeamError::RowLimit` fails the read without truncating a batch. Earlier cursor
batches stay delivered. This limit says nothing about bytes, native scans,
prefetch or how many pairs the join produces.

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
    .take(10).all()?;
let points = (&tenant).query(|t| t.open).sum(|t| t.points)?;
let open = (&tenant).query(|t| t.open).count()?;
```

`linqr_store::doc` compiles the aggregation pipeline so MongoDB applies the tenant scope, filters, and windows on the server. Empty and all-null inputs sum to zero. Integer `.sum()` accumulates associatively in `Decimal128` and range-checks `i64`/`u64` at completion, while `Decimal` binds as native BSON `Decimal128` with 96-bit scale-28 bounds. Floating-point sums and checked arithmetic selectors use an ordered server-side fold to preserve rounding and report the first arithmetic error; because ordered folds buffer the referenced values per group on the server, memory grows with the largest group, so test representative group sizes against MongoDB's aggregation limits.

MongoDB generates missing `_id` values on insert (`insert_ordered` sends rows in batch order), and sorting by `_id` does not establish global insertion order across writers; specify a unique final sort key for reproducible windows. Suffix matches anchor to the absolute end of the string, so `"notes.rs\n"` does not match `ends_with(".rs")`.

## Progress and counts

| Source | Open a cursor or terminal | Facts at startup |
| --- | --- | --- |
| Vec / slices | `?` | Exact input length. A projection, sort or window can also preserve a known output count. |
| `linqr_mongodb::Mongo` (`Dataset`) | `.await?` | `with_total()` computes the selected count in the same aggregation. The default streams without a counting stage. |
| `linqr_sqlite::Sqlite` (`Dataset`) | `.await?` or `?` via `db.blocking()` | Streams rows on demand through a 32-row bounded cursor (`COUNT(*) OVER ()` only with `with_total()`). Each refill releases the connection before delivering the batch. |
| `linqr_sqlx::Postgres` / `SqlxSqlite` (`Dataset`) | `.await?` | Streams rows from SQLx pool cursors and adds `COUNT(*) OVER ()` with `with_total()`. Active transaction cursors materialize on `&mut Transaction`. |
| `linqr-jsondoc`, `linqr-parquet`, `linqr-redb`, `linqr-qdrant` (`Dataset`) | `?` | Supports selected totals with `with_total()` and exposes compiled pushdown plans (`ProjectionMask`, row-group pruning, B-tree key ranges, or Qdrant `/points/query` filters) via `explain()`. |
| `linqr_stream::Feed::new(stream)` | `.await?` | An open stream counts arrivals and yielded rows (`RunFacts::stream()`). Its total stays unknown. |

Use `.observe(mon)` before a terminal, including `stream()` and `chunks(n)`, to observe progress, delivery and cancellation. Use `.measure()` before a terminal for the answer and report alone.

## Inspect a run

`plan.describe()` explains intent locally. On any `Dataset` handle (`Sqlite`, `Postgres`, `SqlxSqlite`, `Mongo`, `MongoSync`, `JsonDoc`, `Parquet`, `Redb`, `Qdrant`), `let evidence = ranked.explain().await?;` (or `.explain()` synchronously on sync drivers) returns the compiled pushdown strategy or native engine query plan while keeping `ranked` reusable. The report omits predicate values, command text, and rejected alternatives.

Use `ranked.measure().all().await?` on an async source to measure
`opened_after`, `first_row_after` and `elapsed` wall-clock delivery times without issuing an extra query.

## Errors

Database adapters return `linqr_store::StorageError`. Match the category
to decide how to handle a failure. Each provider attaches a specific cause.

- `Unsupported(reason)` means the provider cannot express this operation.
- `Value(reason)` means the adapter cannot represent a value exactly.
- `Eval(..)` reports a query error such as overflow or division by zero.
- `Engine(reason)` reports a database or driver failure or an invalid stored value, including
  `linqr::DecodeError` when a column falls outside its Rust type.

PostgreSQL, including the pgvector profile, checks the remainder before
dividing a decimal. Dividing a charge of 10 by 4 returns 2.5. Dividing it
by 3 reports `InexactDivision`, as on managed SQLite and JsonDoc. MongoDB
and SQLx SQLite refuse the native operation.

<!-- example: refusal -->
```rust
use linqr::prelude::*;
use linqr_sqlite::{compile_sqlite, SqliteRefusal};

#[derive(Queryable)]
struct Ticket { owner: i64, points: i64 }

let by_owner = Ticket::plan()
    .group_by(|t| t.owner)
    .select(|g| (g.key(), g.points.avg()));

let error = compile_sqlite(&by_owner).unwrap_err();
assert!(error.is_refusal());
assert_eq!(error.reason::<SqliteRefusal>(), Some(&SqliteRefusal::IntegerArithmetic));
```

Use `reason::<T>()` to inspect a nested cause such as `SqliteRefusal`, `SqlxRefusal`,
`MongoRefusal`, `JsonDocRefusal`, `ParquetRefusal`, `RedbRefusal`, or `QdrantRefusal`.

## Conformance matrix

Each column shows what a provider can do by default. The matrix accepts
only native reports. [Bounded local completion](#bounded-local-completion)
has a separate [certification run](ADAPTERS.md#verify-before-claiming-support)
for managed SQLite (blocking and async), SQLx SQLite, PostgreSQL with and
without pgvector, JsonDoc and MongoDB (sync and async). These runs check
`TextPattern` with a candidate limit. A wildcard like `J?` can succeed
there even when the native column below says `refused`.

Each mode must pass the [mandatory cases](ADAPTERS.md#mandatory-certification-baseline).
The kit also runs deliberately faulty drivers to check that it catches wrong answers.
A refusal means the provider cannot cover the whole capability.
For instance, a simple distinct projection can work on SQLx SQLite even though
the full distinct suite includes checked expressions.

Each adapter certification test compares the observed capabilities with its
reviewed expectations and this table. The check includes the mandatory flags
and qualifications such as value rejection and single-key ranking. A missing
case group makes a report incomplete. An unavailable live service supplies
no report and fails the required live job.

The [verification guide](VERIFICATION.md) lists the server versions and commands.
JsonDoc, Parquet and Redb run in process. PostgreSQL, PostgreSQL + `pgvector`,
MongoDB (sync and async) and Qdrant run against live servers.

| Capability | Mandatory | Managed SQLite | SQLx SQLite | PostgreSQL | PostgreSQL + `pgvector` | `linqr-jsondoc` | `linqr-mongodb` (live) | `linqr-parquet` | `linqr-redb` | `linqr-qdrant` (live) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `BasicFilter` | yes | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `NullableTwoValuedEq` | yes | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `InSet` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `TotalOrderSort` | yes | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `WindowTakeOffset` | yes | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `CheckedProjection` |  | verified | refused | verified | verified | verified | verified | verified | verified | verified |
| `WindowedCount` | yes | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `WindowedExists` | yes | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `BoundedCount` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `CheckedSum` |  | verified | refused | verified | verified | verified | verified | verified | verified | verified |
| `CountAndCheckedSum` |  | verified | refused | verified | verified | verified | verified | verified | verified | verified |
| `WholeQueryExtremesAndAvg` |  | verified | refused | verified | verified | verified | verified | verified | verified | verified |
| `GroupByAggregate` |  | verified | refused | verified | verified | verified | verified | verified | verified | verified |
| `GroupedSeek` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `MultiBlockStageBarrier` |  | verified | refused | verified | verified | verified | verified | verified | verified | verified |
| `StringContains` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `StringEndsWith` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `CaseFold` |  | verified | refused | verified | verified | verified | refused: `$toLower`/`$toUpper` fold ASCII only | verified | verified | verified |
| `TextPattern` |  | refused | refused | refused | refused | refused | refused | verified | verified | verified |
| `DistinctStage` |  | verified | refused | verified | verified | verified | verified | verified | verified | verified |
| `DecimalColumnAndArith` |  | verified | refused | verified | verified | verified | verified | verified | verified | verified |
| `ExactDecimalDivision` |  | verified | refused | verified | verified | verified | refused | verified | verified | verified |
| `UnsignedAndFloatArith` |  | verified | refused | verified | verified | verified | verified | verified | verified | verified |
| `OptionOrder` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `SemiJoinWithWithout` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `InnerJoinProjectAndGroup` |  | verified | refused | verified | verified | verified | verified | verified | verified | verified |
| `CompositeAndLeftJoin` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `Utf8ByteLen` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `UnicodeCharCount` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `NulInText` |  | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value | verified by executing it | verified by executing it | verified by executing it | verified by executing it | verified by executing it |
| `EnumDeclarationOrderSort` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `EnumOrderedComparison` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `NestedValuePath` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `IntegerWidths` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `CharColumn` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `BytesEquality` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `BytesOrder` |  | verified | verified | verified | verified | verified | refused: the server orders binary data by length first | verified | verified | verified |
| `FloatOrder` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `NonFiniteFloatGuard` |  | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value | verified by rejecting the value |
| `TimestampOrder` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `SubMillisecondTimestamps` |  | verified | verified | verified | verified | verified | refused: a BSON date holds milliseconds | verified | verified | verified |
| `DateOrder` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `UuidColumn` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `VectorDistance` |  | verified | refused | refused | verified | verified | refused | verified | verified | verified |
| `GroupWindow` |  | verified | verified | verified | verified | verified | verified | verified | verified | verified |
| `ArrayColumn` |  | verified | refused | verified | verified | verified | verified | verified | verified | verified |
| `NonEquiOuterJoin` |  | verified | refused | verified | verified | verified | verified | verified | verified | verified |
| `DurationColumn` |  | verified | refused | verified | verified | verified | verified | verified | verified | verified |
| `AnalyticWindow` |  | verified | refused | verified | verified | verified | verified (single-key `rank`/`dense_rank`) | verified | verified | verified |
