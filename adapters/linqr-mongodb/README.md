# linqr-mongodb

Run [`linqr`](https://crates.io/crates/linqr) queries on MongoDB as aggregation pipelines.

```sh
cargo add linqr linqr-mongodb
```

Minimum supported Rust version: `1.94.1` (required by `mongodb`; uses `tokio` for async `Mongo`, with synchronous `MongoSync` also available).

`Mongo` is always available. Set `default-features = false` to omit `sync` and its blocking `MongoSync` API. The upstream MongoDB driver still enables Tokio macros in async-only builds.

`Mongo` wraps the asynchronous MongoDB driver and `MongoSync` wraps the synchronous driver. Parameters and foreign collection names bind as BSON values, with decimals stored as `Decimal128`. The adapter refuses operations MongoDB cannot evaluate with LinqR semantics (for example, sorting byte strings, which MongoDB orders by length before bytes, or full-Unicode case folding).

A collection holds whatever writers inserted. Comparisons evaluate to false on documents missing the compared field or storing an undeclared enum variant, while decoding such a field into a row returns an error.

## Example

```rust
use linqr::prelude::*;
use linqr_mongodb::Mongo;

#[derive(Queryable)]
struct Ticket {
    id: i64,
    tenant_id: i64,
    open: bool,
    points: i64,
}

async fn open_points(raw: &mongodb::Database) -> Result<i64, Box<dyn std::error::Error>> {
    let mongo = Mongo::db(raw);
    let tickets = mongo.collection_named::<Ticket>("tickets");

    // The scope becomes the first `$match` of every pipeline this handle builds.
    let tenant = tickets.scoped(|t| t.tenant_id == 42);
    let points = tenant.query(|t| t.open).sum(|t| t.points).await?;
    Ok(points)
}
```

## Documentation

[API docs](https://docs.rs/linqr-mongodb) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) · [Conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
