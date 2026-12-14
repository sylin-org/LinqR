# linqr-sqlite

Run [`linqr`](https://crates.io/crates/linqr) queries on SQLite through a
bundled `rusqlite`.

Open a database with `Sqlite::in_memory`, `Sqlite::open` or
`Sqlite::from_connection`, then query a table handle with `.run()` on the
calling thread or with `.await`. No async runtime is required. A managed
connection registers scalar and aggregate functions for checked arithmetic and
Unicode case conversion, so an overflow or a division by zero is an error and
never a wrapped or missing value.

`compile_sqlite` and `compile_sqlite_where` produce SQL for a connection that
this crate does not manage. They refuse an expression that needs those
functions.

## Documentation

[Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) ·
[Conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix) · [Worked examples](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
