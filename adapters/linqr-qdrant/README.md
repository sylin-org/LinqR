# linqr-qdrant

Pure-Rust [Qdrant](https://qdrant.tech/) vector database adapter for [`linqr`](https://crates.io/crates/linqr), built on `linqr_store::vector` with `#![forbid(unsafe_code)]`.

```sh
cargo add linqr linqr-qdrant
# Plain HTTP only, for local deployments:
cargo add linqr-qdrant --no-default-features
```

Minimum supported Rust version: `1.89` (synchronous terminals return a `Result`).

`linqr-qdrant` pushes leading infallible metadata predicates (`==`, `!=`, `<`, `<=`, `>`, `>=`, `is_in`, `is_null`, `is_not_null`, `&&`, `||`) and Top-K `l2_distance`, `cosine_distance`, and `inner_product` rankings directly to Qdrant's `/points/query` endpoint. It defaults to `SearchMode::Exact` (passing all 43 capabilities in `linqr-conformance`, including zero-norm cosine guards) and supports opt-in `SearchMode::Approximate { hnsw_ef }` for approximate nearest-neighbor retrieval. You can join Qdrant results with SQLite, PostgreSQL, Parquet, or Redb via explicit cross-source [`locally`](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#joining-different-sources) joins.

A distance in `order_by` can drive native ranking. A distance in a filter
requires checked evaluation. For example, `active && embedding.l2_distance(&q) <= 2.0`
can push the `active` condition into a scroll. LinqR evaluates the distance
before applying a limit. For exact ranking, the adapter also requires the
entire filter to be supported. The planner records that coverage on
`VectorAccess::fully_pushed_filter`, and the adapter checks whether
Qdrant can express it exactly.

Single-collection scrolls request another page only when the query needs more rows. `scan_stats().points_fetched` includes the whole response, even if `exists()` succeeds on its first point. Dropping a flat `.rows()` cursor prevents further page requests.

## Mandatory scopes

Keep the default remote-only policy on externally exposed endpoints.
If any mandatory scope cannot run exactly on Qdrant, the driver refuses the
query before contacting the server. Native joins require the same client and
policy on every input.

Only an internal host authorized to receive all candidates may opt into
`db.allow_host_scope_filtering()`. The new handle retains its policy across
search mode changes. If a scope needs local evaluation, the adapter scrolls
and enforces it before caller expressions, ranking, skip and take. This also
applies in approximate mode. A caller must never control this opt-in.

## Payloads and writes

Both scrolls and native searches request the payload fields needed for evaluation. Projecting only `id` from a `u64` field requests `id` and `__linqr_u64_id` to preserve values above the signed range. Local filter checks and final ranking can require additional fields. The HTTP client parses the response as JSON. LinqR converts each payload field to a scalar only when evaluation reaches it. Joins keep the input points and read their payloads through references. Plain counts and existence checks request no payload and still visit point IDs.

`create_collection` fails if the name exists. Use `insert` to append across
connections, `replace` to clear and refill, or `drop_collection` to remove
the collection explicitly. Writes use time-ordered UUIDs as point IDs.
Use `order_by` to establish a total order across independent writers.

Unsigned and floating-point equality use exact string payloads. Ranges
on those fields run in the evaluator to preserve precision.

HTTP requests default to 30 seconds per attempt. Set a different timeout
with `Qdrant::connect_with_timeout(url, api_key, mode, timeout)`. Reads retry
up to twice on transient connection failures or HTTP 429, 502, 503 and 504.
The adapter decides retry eligibility by operation and sends each mutation
once. After a timeout or lost reply the server may have applied the write.
Replacement clears the collection and uploads batches, so readers can see
an empty or partially refilled collection. Inspect its state before retrying.
For atomic publication, stage a separate collection and switch its alias.

## Features

| Feature | Default | Adds |
| --- | --- | --- |
| `tls` | yes | HTTPS support via `ureq/rustls` (required for TLS / Qdrant Cloud endpoints) |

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
        .select(|d| (d.id, d.embedding.l2_distance(&probe))).all()?;
    Ok(top)
}
```

## Documentation

[API docs](https://docs.rs/linqr-qdrant) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) · [Conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
