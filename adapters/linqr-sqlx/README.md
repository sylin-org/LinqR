# linqr-sqlx

Run [LinqR](https://crates.io/crates/linqr) queries through an existing
SQLx pool or transaction on PostgreSQL or SQLite.

## Can I keep my SQL?

Your dashboard needs a count. Your support team already has a SQL query
that lists ticket IDs. Share one filter between the LinqR count and the
`WHERE` clause of your own statement.

```rust
use linqr::prelude::*;
use linqr_sqlx::{compile_postgres_where, push_postgres, Postgres};
use sqlx::{PgPool, QueryBuilder};

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    assignee: Option<String>,
    points: i64,
}

async fn waiting(pool: &PgPool) -> Result<(usize, Vec<i64>), Box<dyn std::error::Error>> {
    let unassigned = Ticket::filter(|t| t.open && t.assignee.is_none());

    // Ask the pool through LinqR.
    let db = Postgres::pool(pool);
    let tickets = db.table_named::<Ticket>("tickets");
    let count = tickets.apply(&unassigned).count().await?;

    // Or add the same rule to a statement of your own.
    let predicate = compile_postgres_where(&unassigned)?;
    let mut query = QueryBuilder::new("SELECT id FROM tickets WHERE ");
    push_postgres(&mut query, &predicate);
    let ids: Vec<i64> = query.build_query_scalar().fetch_all(pool).await?;

    Ok((count, ids))
}
```

## Choose a connection

Use `Postgres::pool`, `Postgres::connect` or `Postgres::tx` for PostgreSQL and
`SqlxSqlite::pool`, `SqlxSqlite::connect` or `SqlxSqlite::tx` for SQLite. To
add a LinqR question to a statement of your own, compile it and append it to a
`sqlx::QueryBuilder` with `push_postgres` or `push_sqlite`.

A SQLx SQLite connection has none of the functions that `linqr-sqlite`
registers. This crate refuses the expressions that need them. On PostgreSQL an
evaluation error is a failed statement, which aborts an enclosing transaction
unless a savepoint holds it.

## Documentation

[Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) ·
[Conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix) ·
[A rule audit in a caller-owned transaction](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md#14-add-a-rule-audit-to-a-caller-owned-sqlx-transaction)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
