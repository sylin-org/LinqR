# linqr-jsondoc

Run [`linqr`](https://crates.io/crates/linqr) queries over in-process JSON documents.

```sh
cargo add linqr linqr-jsondoc
```

Minimum supported Rust version: `1.89` (no async runtime required; supports both `.run()?` and `.await?`).

`JsonDoc::new` opens an in-memory store of `serde_json::Value` documents and evaluates compiled document pipelines from `linqr-store`. It shares `linqr_store::doc` with `linqr-mongodb`, but it is not a MongoDB emulator: certify production queries on the engine that will run them. Nested structs map to nested JSON objects and enums store their canonical variant names.

`insert_documents` on the driver accepts raw JSON documents written externally. Comparisons return false on documents missing the compared field or storing an undeclared enum name, while decoding such a field into a row returns an error.

## Example

```rust
use linqr::prelude::*;
use linqr_jsondoc::JsonDoc;

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    points: i64,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = JsonDoc::new();
    db.insert(&[
        Ticket { id: 41, open: true, points: 3 },
        Ticket { id: 42, open: false, points: 21 },
        Ticket { id: 43, open: true, points: 13 },
    ])?;

    let tickets = db.collection::<Ticket>();
    let biggest_open = tickets
        .query(|t| t.open)
        .order_by(|t| t.points.desc())
        .take(1)
        .select(|t| t.id)
        .run()?;

    assert_eq!(biggest_open, [43]);
    Ok(())
}
```

## Documentation

[API docs](https://docs.rs/linqr-jsondoc) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) · [Conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
