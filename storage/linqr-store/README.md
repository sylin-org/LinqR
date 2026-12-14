# linqr-store

The storage tier of [`linqr`](https://crates.io/crates/linqr). A database
adapter depends on this crate. An application depends on the adapter.

It lowers a logical plan into a `PhysicalTemplate` that holds no runtime
value, caches compiled artifacts by template, and provides the `Db` and
`Dataset` handles that give a driver the LinqR query surface: joins, mandatory
row scopes, keyset pages, `Rows` cursors and `Monitor` observation. A refusal
or failure reaches the caller as a `StorageError`, with the adapter's own
reason as its source.

It depends on `linqr` and, with `sql`, on `linqr-store-macros`.

## Features

| Feature | Default | Adds |
| --- | --- | --- |
| `sql` | yes | SQL compilation into dialect-aware chunks, index advice, `#[relational]` and `#[sql]` |
| `doc` | yes | Document pipeline compilation for JSON and BSON engines |

## Documentation

[Adapter guide](https://github.com/sylin-org/LinqR/blob/main/docs/ADAPTERS.md) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) ·
[Architecture](https://github.com/sylin-org/LinqR/blob/main/docs/ARCHITECTURE.md)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
