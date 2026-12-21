# linqr-qdrant

Pure-Rust [Qdrant](https://qdrant.tech/) vector database adapter for [LinqR](https://github.com/sylin-org/LinqR), built on [`linqr_store::vector`] with `#![forbid(unsafe_code)]`:

- **Pre-filtered vector search:** Pushes leading infallible metadata predicates (`==`, `!=`, `<`, `<=`, `>`, `>=`, `is_in`, `is_null`, `is_not_null`, `&&`, `||`) and Top-K `l2_distance`, `cosine_distance`, and `inner_product` rankings directly to Qdrant's `/points/query` endpoint.
- **Explicit exactness contract:** Defaults to [`SearchMode::Exact`] (full 43-capability `linqr-conformance` certification with zero-norm cosine guards) and supports opt-in [`SearchMode::Approximate`] (`hnsw_ef`) for production ANN retrieval.
- **Cross-engine composition:** Combines Qdrant vector retrieval with SQLite, PostgreSQL, Parquet, or Redb via `.seam()`.

```rust,no_run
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

fn main() -> Result<(), Box<dyn std::error::Error>> {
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
    assert_eq!(top, vec![(1, 0.0)]);
    Ok(())
}
```
