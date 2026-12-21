# linqr-parquet

Pure-Rust Apache Parquet and Arrow `RecordBatch` adapter for [LinqR](https://github.com/sylin-org/LinqR), featuring:

- **Column projection pruning (`ProjectionMask`):** Decodes only the leaf columns referenced by a query's filters, sorts, joins, and projections.
- **Row-group statistics pruning:** Skips non-matching Parquet row groups using infallible stage-0 and mandatory-scope min/max and null-count statistics while preserving two-valued predicates and observable arithmetic errors.
- **Full conformance:** Certified against `linqr-conformance` (all 43 capabilities) with zero `unsafe` code (`unsafe_code = "forbid"`).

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
