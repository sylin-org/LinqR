# linqr-sqlite

SQLite adapter for [`linqr`](https://crates.io/crates/linqr), supporting direct and worker-thread queries with no async runtime dependency.

```sh
cargo add linqr linqr-sqlite
```

Minimum supported Rust version: `1.89` (uses bundled SQLite; zero Tokio dependency).

## Example

Define one filter and reuse it to fetch sorted ticket IDs and sum their points in SQLite:

```rust
use linqr::prelude::*;
use linqr_sqlite::Sqlite;

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    assignee: Option<String>,
    points: i64,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = Sqlite::in_memory()?.blocking();
    let tickets = db.create_table::<Ticket>()?;
    db.insert(&[
        Ticket { id: 41, open: true, assignee: None, points: 3 },
        Ticket { id: 42, open: true, assignee: Some("Jo".into()), points: 8 },
        Ticket { id: 43, open: true, assignee: None, points: 13 },
    ])?;

    let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
    let ids = waiting.on(&tickets).order_by(|t| t.id).select(|t| t.id).all()?;
    let points = waiting.on(&tickets).sum(|t| t.points)?;

    assert_eq!((ids, points), (vec![41, 43], 16));
    Ok(())
}
```

Use `db.blocking().table::<Ticket>()` for direct calls on this connection. Use `query.explain()?` (or `table.explain(&question)?`) on a blocking handle and `query.explain().await?` (or `table.explain(&question).await?`) on a worker handle. The default handle dispatches verification, inspection and reads to a worker on first poll ([async example](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Follow-a-count.md)).

## Managed and headless SQLite

Open a database with `Sqlite::in_memory`, `Sqlite::open`, or `Sqlite::from_connection`. Managed connections register SQLite scalar and aggregate functions for checked arithmetic, exact vector distances, and Unicode case folding, so overflow and division by zero return errors instead of silently wrapping or producing `NULL`.

`compile_sqlite` and `SqliteStatement::predicate` emit SQL for connections this crate does not manage and refuse expressions that depend on those functions.

## Retain repeated observations

An independent `_linqr_seq` orders appends even when entity keys repeat.
A writable open verifies the schema and applies retention. Each append
inserts and trims in a single savepoint. Choose `HistoryRetention::Unbounded`
to keep every observation. Avoid using a repeating key as a unique cursor.

```rust
use linqr::prelude::*;
use linqr_sqlite::{Sqlite, HistoryRetention};

#[derive(Queryable)]
struct Sample { #[linqr(key)] id: i64, value: i64 }

let db = Sqlite::in_memory()?.blocking();
let log = db.open_history::<Sample>("samples", HistoryRetention::MaxRows(2))?;
log.append(&[Sample { id: 1, value: 4 }, Sample { id: 1, value: 5 }])?;
log.append(&[Sample { id: 1, value: 6 }])?;
let read = db.open_history_readonly::<Sample>("samples")?;
assert_eq!(read.latest_sequence()?, Some(3));
assert_eq!(read.table().sum(|s| s.value)?, 11);
# Ok::<(), Box<dyn std::error::Error>>(())
```

## Documentation

[API docs](https://docs.rs/linqr-sqlite) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) ·
[Conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix) · [Worked examples](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
