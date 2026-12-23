# linqr-qdrant

Pure-Rust [Qdrant](https://qdrant.tech/) vector database adapter for [`linqr`](https://crates.io/crates/linqr), built on `linqr_store::vector` with `#![forbid(unsafe_code)]`.

```sh
cargo add linqr linqr-qdrant
# Enable rustls for HTTPS / Qdrant Cloud endpoints:
cargo add linqr-qdrant --features tls
```

Minimum supported Rust version: `1.89` (no async runtime required; supports both `.run()?` and `.await?`).

`linqr-qdrant` pushes leading infallible metadata predicates (`==`, `!=`, `<`, `<=`, `>`, `>=`, `is_in`, `is_null`, `is_not_null`, `&&`, `||`) and Top-K `l2_distance`, `cosine_distance`, and `inner_product` rankings directly to Qdrant's `/points/query` endpoint. It defaults to `SearchMode::Exact` (passing all 43 capabilities in `linqr-conformance`, including zero-norm cosine guards) and supports opt-in `SearchMode::Approximate { hnsw_ef }` for approximate nearest-neighbor retrieval. You can join Qdrant results with SQLite, PostgreSQL, Parquet, or Redb via explicit cross-source [`.seam()`](https://github.com/sylin-org/LinqR/blob/main/docs/QUICKSHEET.md#compose-filters-joins-policies-proofs-and-routers) joins.

## Features

| Feature | Default | Adds |
| --- | --- | --- |
| `tls` | no | HTTPS support via `ureq/rustls` (required for TLS / Qdrant Cloud endpoints) |

## Example

```rust
use linqr::prelude::*;
use linqr::Vector;
use linqr_qdrant::Qdrant;

#[derive(Queryable, Debug, PartialEq)]
struct Doc {
    #[linqr(key)]
    id: u64,
    tenant_id: i64,
    embedding: Vector<3>,
}

fn search_docs() -> Result<Vec<(u64, f64)>, Box<dyn std::error::Error>> {
    let qdrant = Qdrant::connect("http://127.0.0.1:6333");
    let docs = qdrant.collection::<Doc>();
    qdrant.replace(&[
        Doc { id: 1, tenant_id: 7, embedding: Vector::new([1.0, 0.0, 0.0]) },
        Doc { id: 2, tenant_id: 7, embedding: Vector::new([0.0, 1.0, 0.0]) },
    ])?;

    let probe = Vector::new([1.0, 0.0, 0.0]);
    let top: Vec<(u64, f64)> = docs
        .query(|d| d.tenant_id == 7)
        .order_by(|d| d.embedding.l2_distance(&probe))
        .take(1)
        .select(|d| (d.id, d.embedding.l2_distance(&probe)))
        .run()?;
    Ok(top)
}
```

## Documentation

[API docs](https://docs.rs/linqr-qdrant) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) · [Conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
