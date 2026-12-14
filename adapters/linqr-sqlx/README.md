# linqr-sqlx

Run [`linqr`](https://crates.io/crates/linqr) queries on PostgreSQL and SQLite
through [SQLx](https://crates.io/crates/sqlx), on a pool or inside a
transaction the caller owns.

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
