# linqr-jsondoc

Run [`linqr`](https://crates.io/crates/linqr) queries over JSON documents held
in the current process.

`JsonDoc::new` opens an in-memory database of `serde_json::Value` documents
and evaluates compiled document pipelines itself. It shares the document
compiler in `linqr-store` with `linqr-mongodb`. It is not a MongoDB emulator:
certify a query on the engine that will run it. Nested structs are nested
objects and an enum is its variant name.

`insert_documents` on the driver stores ready-made JSON documents, as another
writer would have left them. A comparison is false for a document that lacks
the compared field or holds an enum name the entity does not declare.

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

[Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) ·
[Conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
