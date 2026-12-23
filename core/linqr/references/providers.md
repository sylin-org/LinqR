# Move a query to the right source

Use when a local rule needs to run against a database or another backend. Keep the entity and query in the domain crate; the application owns connections, storage mappings, and execution mode. Pin `linqr` and all adapters to the same release and dependency source.

## Prove the same count on a vector and SQLite

Add `linqr` and `linqr-sqlite`. The SQLite adapter also supports `.await?`
in async code. A prepared source belongs to its connection. A detached
question can be asked of either source.

```rust
use linqr::prelude::*;
use linqr_sqlite::Sqlite;

#[derive(Queryable)]
struct Job { id: i64, ready: bool }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let jobs = vec![Job { id: 1, ready: false }, Job { id: 2, ready: true }];
    let ready = Job::filter(|j| j.ready);
    let count = ready.clone().count();

    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Job>()?;
    db.insert(&jobs)?;

    let expected = jobs.ask(&count).run()?;
    assert_eq!(expected, 1);
    assert_eq!(table.ask(&count).run()?, expected);
    assert_eq!(table.apply(&ready).select(|j| j.id).run()?, [2]);
    Ok(())
}
```

## Select the adapter

| Input | Crate and starting point |
| --- | --- |
| Managed SQLite | `linqr-sqlite` with `Sqlite::open(path)?` or `Sqlite::in_memory()?` |
| Existing SQLx pool or transaction | `linqr-sqlx` with `Postgres::pool(pool)`, `Postgres::tx(&mut tx)` or `SqlxSqlite::pool(pool)`. Await the query. |
| MongoDB | `linqr-mongodb` with `Mongo::db(&db)` for async or `MongoSync::db(&db)` for sync |
| Local JSON documents | `linqr-jsondoc` with `JsonDoc::new()` |
| Parquet or Arrow | `linqr-parquet` with `Parquet::open_dir(path)` or `Parquet::in_memory()` |
| Embedded key/value records | `linqr-redb` with `Redb::open(path)` |
| Vector search | `linqr-qdrant` with `Qdrant::connect(url)` |
| File entries and changes | `linqr-fs` with `Entries` |
| Incoming typed rows | `linqr-stream` with [`Feed::new(stream)`](arrivals.md) |

## Check where the work happens

- For existing SQL tables, map custom table/column names with `#[relational(table = "jobs")]` / `#[relational(column = "is_ready")]` above `#[derive(Queryable)]` (from `linqr_store::sql::relational`), open them via `db.table::<Job>()` or `db.table_named::<Job>("jobs")`, and verify live columns with `table.verify().await?` (or `.run()?` on SQLite).
- Apply mandatory scoping, filtering, ordering, and projections before fetching. For large tables, stream with `.rows().uncounted()` or `.pages(n)` instead of collecting unbounded rows with `.await?` (default `.rows()` adds `COUNT(*) OVER ()` for progress percentages). Inspect `table.ask(&count).explain()?` on managed SQLite (or `.explain().await?` on async drivers), and measure delivery timings separately with `Monitor`.
- Database adapters return `linqr_store::StorageError` (`Unsupported`, `Value`, `Eval`, `Engine`). Inspect `err.is_refusal()` or `err.reason::<SqliteRefusal>()` (or `SqlxRefusal` / `MongoRefusal`, etc.) before changing the query; never fall back to an unrestricted full scan. For joins across distinct backends use explicit `seam()` or `seam_async()`, keeping each side's scope sealed.
- Verify rows, ties, missing values and failure cases on the actual target.
  SQLx SQLite and managed SQLite have different capabilities. Test checked
  arithmetic, collation and column mappings on the chosen connection.

[Provider contracts and conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md)
