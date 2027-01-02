# Move a query to the right source

Use when a local rule needs to run against a database or another backend. Keep the entity and query in the domain crate; the application owns connections, storage mappings, and execution mode. Pin `linqr` and all adapters to the same release and dependency source.

## Prove the same count on a vector and SQLite

Add `linqr` and `linqr-sqlite`. Pick `.blocking()` for direct reads in this
synchronous example. In an async function use the default handle and await
the terminal. Either handle can answer the same detached question.

```rust
use linqr::prelude::*;
use linqr_sqlite::Sqlite;

#[derive(Queryable)]
struct Job { id: i64, ready: bool }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let jobs = vec![Job { id: 1, ready: false }, Job { id: 2, ready: true }];
    let ready = Job::rule(|j| j.ready);
    let count = ready.count();

    let db = Sqlite::in_memory()?.blocking();
    let table = db.create_table::<Job>()?;
    db.insert(&jobs)?;

    let expected = jobs.ask(&count)?;
    assert_eq!(expected, 1);
    assert_eq!(table.ask(&count)?, expected);
    let _plan = table.explain(&count)?;
    assert_eq!(table.query(ready.test()).select(|j| j.id).all()?, [2]);
    Ok(())
}
```

## Select the adapter

| Input | Crate and starting point |
| --- | --- |
| Managed SQLite | `linqr-sqlite` with `Sqlite::open(path)?` or `Sqlite::in_memory()?` |
| Existing SQLx pool or transaction | `linqr-sqlx` with `Postgres::pool(pool)`, `Postgres::tx(&mut tx)` or `SqlxSqlite::pool(pool)`. Await the terminal, for example `table.count().await?`. |
| MongoDB | `linqr-mongodb` with `Mongo::db(&db)` for async or `MongoSync::db(&db)` for sync |
| Local JSON documents | `linqr-jsondoc` with `JsonDoc::new()` |
| Parquet or Arrow | `linqr-parquet` with `Parquet::open_dir(path)` or `Parquet::in_memory()` |
| Embedded key/value records | `linqr-redb` with `Redb::open(path)` |
| Vector search | `linqr-qdrant` with `Qdrant::connect(url)` |
| File entries and changes | `linqr-fs` with `Entries` |
| Incoming typed rows | `linqr-stream` with [`Feed::new(stream)`](arrivals.md) |

## Check where the work happens

- For existing SQL tables, map custom table/column names with `#[relational(table = "jobs")]` / `#[relational(column = "is_ready")]` above `#[derive(Queryable)]` (from `linqr_store::sql::relational`), open them via `db.table::<Job>()` or `db.table_named::<Job>("jobs")`, and verify live columns with `table.verify().await?` (or `db.blocking().table::<Job>().verify()?` for direct SQLite verification).
- Apply mandatory scoping, filtering, ordering, and projections before fetching. For large tables, stream with `.stream()` or `.chunks(n)?` instead of collecting unbounded rows with `.all()`. By default `.stream()` skips counting. Use `.with_total().stream()` to request an exact total. SQLite can compute it with `COUNT(*) OVER ()`. Inspect `table.explain(&count)?` on blocking SQLite or `table.explain(&count).await?` on worker SQLite and SQLx, and measure delivery timings separately with `Monitor`.
- Database adapters return `linqr_store::StorageError` (`Unsupported`, `Value`, `Eval`, `Engine`). Inspect `err.is_refusal()` or `err.reason::<SqliteRefusal>()` (or `SqlxRefusal` / `MongoRefusal`, etc.) before changing the query; never fall back to an unrestricted full scan. For joins across distinct backends bind the sources once with `let (a, b) = locally((&left, &right), 500);` then join normally. The budget counts transferred input rows across both sealed branches per execution. Await the answer if either input is async.
- Verify rows, ties, missing values and failure cases on the actual target.
  SQLx SQLite and managed SQLite have different capabilities. Test checked
  arithmetic, collation and column mappings on the chosen connection.

[Provider contracts and conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md)
