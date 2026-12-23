# linqr-parquet

Pure-Rust Apache Parquet and Arrow `RecordBatch` adapter for [`linqr`](https://crates.io/crates/linqr) (`#![forbid(unsafe_code)]`).

```sh
cargo add linqr linqr-parquet
```

Minimum supported Rust version: `1.89` (no async runtime required; supports both `.run()?` and `.await?`).

`linqr-parquet` decodes only the leaf columns referenced by a query using Parquet `ProjectionMask`, skips non-matching row groups via infallible stage-0 and mandatory-scope min/max and null-count statistics without changing two-valued predicate or arithmetic-error semantics, and passes all 43 capabilities in `linqr-conformance`. You can join Parquet datasets with other backends using explicit cross-source [`.seam()`](https://github.com/sylin-org/LinqR/blob/main/docs/QUICKSHEET.md#compose-filters-joins-policies-proofs-and-routers) joins.

## Example

```rust
use linqr::prelude::*;
use linqr_parquet::Parquet;

#[derive(Queryable, Debug, PartialEq)]
struct Event {
    id: u64,
    region: String,
    latency_ms: i64,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let store = Parquet::in_memory();
    let events = store.dataset::<Event>();
    store.insert(&[
        Event { id: 1, region: "us-east".into(), latency_ms: 12 },
        Event { id: 2, region: "eu-west".into(), latency_ms: 48 },
    ])?;

    let fast: Vec<u64> = events
        .query(|e| e.latency_ms < 20)
        .select(|e| e.id)
        .run()?;
    assert_eq!(fast, vec![1]);
    Ok(())
}
```

## Documentation

[API docs](https://docs.rs/linqr-parquet) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) · [Conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
