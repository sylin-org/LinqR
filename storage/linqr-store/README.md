# linqr-store

Shared compilation and driver layer for [`linqr`](https://crates.io/crates/linqr) database adapters (applications normally depend on a concrete adapter rather than this crate directly).

`linqr-store` lowers logical plans and multi-relation join DAGs into value-free `PhysicalTemplate`s, caches compiled artifacts by template, and provides `Db` and `Dataset` handles that wire a driver into LinqR's joins, mandatory row scopes, keyset pages, `Rows` cursors, and `Monitor` hooks. Refusals and driver errors surface through `StorageError` with the adapter's own error as its source.

All five compiler modules are enabled by default; database adapters should depend on `linqr-store` with `default-features = false` and enable only the compiler family they use. Minimum supported Rust version: `1.89` (no async runtime required).

## Features

| Feature | Default | Adds |
| --- | --- | --- |
| `sql` | yes | SQL compilation into dialect-aware chunks, `pgvector` distance pushdown, index advice, `#[relational]` and `#[sql]` |
| `doc` | yes | Document pipeline compilation for JSON and BSON engines |
| `columnar` | yes | Columnar leaf-projection masks and sound row-group statistics pruning |
| `kv` | yes | Order-preserving key encoding and B-tree `PointGet` / `MultiPointGet` / `KeyRange` access plans |
| `vector` | yes | Pre-filtered Top-K vector search planning (`Exact` and `Approximate`) |

With default features, `linqr-store` depends only on `linqr` and `linqr-store-macros`.

## Documentation

[API docs](https://docs.rs/linqr-store) · [Adapter guide](https://github.com/sylin-org/LinqR/blob/main/docs/ADAPTERS.md) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) · [Architecture](https://github.com/sylin-org/LinqR/blob/main/docs/ARCHITECTURE.md)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
