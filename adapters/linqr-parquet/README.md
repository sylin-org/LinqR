# linqr-parquet

Pure-Rust Apache Parquet and Arrow `RecordBatch` adapter for [`linqr`](https://crates.io/crates/linqr) (`#![forbid(unsafe_code)]`).

```sh
cargo add linqr linqr-parquet
```

Minimum supported Rust version: `1.89` (synchronous terminals return a `Result`).

`linqr-parquet` decodes only the leaf columns referenced by a query using Parquet `ProjectionMask`, skips non-matching row groups via infallible stage-0 and mandatory-scope min/max and null-count statistics without changing two-valued predicate or arithmetic-error semantics, and passes the full `linqr-conformance` suite. You can join Parquet datasets with other backends using explicit cross-source [`locally`](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#joining-different-sources) joins.

A single-dataset scan opens surviving row groups as needed. Arrow reads batches, and LinqR converts only the rows the query reaches. An unfiltered count uses footer row counts without decoding column pages. In `scan_stats()`, `row_groups_skipped` counts groups excluded by pruning. An early stop can leave other groups neither read nor pruned.

The physical plan includes fields used by filters, ordering, joins and checked expressions. For example, a count over a fallible division still needs its operands. For a single dataset, a sort followed by `take(1)` evaluates the sort keys on every candidate but converts projection-only cells on just the winning row. A join retains batch handles and row positions so an unmatched row can skip its output cells. Arrow can still read the projected columns for a whole batch.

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
        .select(|e| e.id).all()?;
    assert_eq!(fast, vec![1]);
    Ok(())
}
```

## Registrations and writes

Default names use the first available schema note in this order, independent
of declaration order. `columnar.dataset` takes precedence over `parquet.dataset`,
then `relational.table`. With none present, `UserAccount` maps to `user_accounts`.

File, byte and batch registrations take precedence on reads. If a registration
shadows an existing `<name>.parquet` entry, clear and replacement refuse and
preserve both sources. This includes registering that very file. Call
`db.unregister_named(name)` to detach only the registration. It returns
`true` if detached. Check the newly visible managed dataset before changing it.

With no conflicting entry, clear detaches the registration and replacement
creates managed data. Neither operation writes to the external source.
Append requires managed data or an unused name.

Use one writer per directory. Clones share registrations and serialize writes.
Independent opens see the directory with their own registrations and locks.
Coordinate independent writers across the whole operation, including append.
An open reader can finish on the previous file during atomic replacement.

## Logical schema checks

An absent managed file reads as an empty dataset, including after a clear
from another handle. A missing explicitly registered file and other open
failures return engine errors on both reads and explanation.

Managed files store a versioned logical descriptor in Arrow schema metadata.
The driver checks it before pruning, footer counts, append and replacement.
`explain()` checks mappings and embedded descriptors without scanning rows.
For an untagged file or batch, explicitly declare the verified mapping with
`register_parquet_file::<T>`, `register_parquet_bytes::<T>` or
`register_record_batches::<T>`. That mapping cannot override an embedded
descriptor. A legacy file can be registered under a separate name and copied
to a fresh managed dataset after validation.

## Documentation

[API docs](https://docs.rs/linqr-parquet) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) · [Conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
