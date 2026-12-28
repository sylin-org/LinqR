# linqr-sqlx

Run [`linqr`](https://crates.io/crates/linqr) queries on an existing SQLx pool or transaction for PostgreSQL or SQLite, or append compiled predicates to your own `sqlx::QueryBuilder`.

```sh
cargo add linqr linqr-sqlx
```

Minimum supported Rust version: `1.94` (required by `sqlx`; async execution on `tokio`).

Both backends are enabled by default. For a single backend, set `default-features = false` and enable `postgres` or `sqlite`.

## Example

Share one `Ticket::rule` between a LinqR count and a handwritten SQLx `SELECT`:

```rust
use linqr::prelude::*;
use linqr_sqlx::{Postgres, PushFilter};
use sqlx::{PgPool, QueryBuilder};

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    assignee: Option<String>,
    points: i64,
}

async fn waiting(pool: &PgPool) -> Result<(usize, Vec<i64>), Box<dyn std::error::Error>> {
    let unassigned = Ticket::rule(|t| t.open && t.assignee.is_none());

    // Ask the pool through LinqR.
    let db = Postgres::pool(pool);
    let tickets = db.table_named::<Ticket>("tickets");
    let count = tickets.query(unassigned.test()).count().await?;

    // Or add the same rule to a statement of your own.
    let mut query = QueryBuilder::<sqlx::Postgres>::new("SELECT id FROM tickets WHERE ");
    query.push_filter(&unassigned)?;
    let ids: Vec<i64> = query.build_query_scalar().fetch_all(pool).await?;

    Ok((count, ids))
}
```

## Connections and limits

Use `Postgres::pool`, `Postgres::connect`, or `Postgres::tx` for PostgreSQL, and `SqlxSqlite::pool`, `SqlxSqlite::connect`, or `SqlxSqlite::tx` for SQLite. To embed a LinqR predicate in a handwritten statement, import `PushFilter` and call `query.push_filter(&rule)?` on the SQLx builder. The builder supplies the dialect.

SQLite keyset reads check the mapped schema and unique key on the same transaction
as the page. Repeated observations in a history table can be ordered and limited,
but cannot use `seek_after`. A saved seek window used as a cursor buffers its result
to keep validation and execution together.

SQLx SQLite connections do not have the custom functions that `linqr-sqlite` registers, so `SqlxSqlite` refuses expressions that require them. On PostgreSQL, an evaluation error fails the SQL statement and aborts an enclosing transaction unless wrapped in a savepoint.

## Documentation

[API docs](https://docs.rs/linqr-sqlx) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) ·
[Conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix) ·
[A rule audit in a caller-owned transaction](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md#14-add-a-rule-audit-to-a-caller-owned-sqlx-transaction)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
