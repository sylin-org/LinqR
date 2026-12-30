# linqr-store

Shared compilation and driver layer for [`linqr`](https://crates.io/crates/linqr) database adapters (applications normally depend on a concrete adapter rather than this crate directly).

`linqr-store` lowers logical plans and multi-relation join DAGs into value-free `PhysicalTemplate`s, caches compiled artifacts by template, and provides `Db` and `Dataset` handles that wire a driver into LinqR's joins, mandatory row scopes, keyset pages, `Rows` cursors, and `Monitor` hooks. Refusals and driver errors surface through `StorageError` with the adapter's own error as its source.

A `Dataset` refuses unsupported queries by default. With
[`.locally(max_candidates)`](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#bounded-local-completion),
a supported driver can run the first part of a query and let Rust finish
it. The store enforces mandatory row restrictions before returning candidates.
Exceeding the limit returns `StorageError::Unsupported`.

The default features enable every compiler family. Adapters can set
`default-features = false` and enable just the family they use.
The store requires no async runtime. See the [workspace manifest](https://github.com/sylin-org/LinqR/blob/main/Cargo.toml)
for the minimum Rust version.

## Features

| Feature | Default | Adds |
| --- | --- | --- |
| `sql` | yes | SQL compilation into dialect-aware chunks, `pgvector` distance pushdown, index advice, `#[relational]` and `#[sql]` |
| `doc` | yes | Document pipeline compilation for JSON and BSON engines |
| `columnar` | yes | Columnar leaf-projection masks and sound row-group statistics pruning |
| `kv` | yes | Order-preserving key encoding and B-tree `PointGet` / `MultiPointGet` / `KeyRange` access plans |
| `vector` | yes | Pre-filtered Top-K vector search planning (`Exact` and `Approximate`) |

The `columnar`, `kv` and `vector` planners share `RelationPlan<A>`. Each input exposes its `slot`, `schema`, sorted `demanded_columns` and engine-specific `access`. The access value is an optional `RowGroupFilter`, a `KvAccess` or a `VectorAccess`. Use `demanded_columns` to restrict retrieval and `variants_for` for enum ranks.

With all compiler features disabled, a synchronous source can still implement `DriverBase` and `InputDriver`. Return one `InputRows<T>` per physical relation. The store supplies `SyncDriver`, including typed collection, count, existence and cursor handling.

Implement `InputRow::read` to lend text, bytes or a scalar through `FieldValue`, or transfer a freshly decoded value. The evaluator requests fields as it reaches them. Repeated reads must give the same result. A join retains the native rows and lets all combinations containing a given row share its list of matches for a later join on that row. It checks the keys before projecting results. The evaluator can count combinations, skip whole match lists and pass repeated contributions directly to the aggregate or group fold when no earlier work requires visiting those rows. A membership test keeps only the qualifying right keys. Keep each candidate’s backing data alive for as long as the evaluator holds it.

With default features, `linqr-store` depends only on `linqr` and `linqr-store-macros`.

## Documentation

[API docs](https://docs.rs/linqr-store) · [Adapter guide](https://github.com/sylin-org/LinqR/blob/main/docs/ADAPTERS.md) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) · [Architecture](https://github.com/sylin-org/LinqR/blob/main/docs/ARCHITECTURE.md)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
