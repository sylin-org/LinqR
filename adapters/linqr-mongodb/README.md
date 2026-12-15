# linqr-mongodb

Run [`linqr`](https://crates.io/crates/linqr) queries on MongoDB as
aggregation pipelines.

`Mongo` uses the asynchronous driver and `MongoSync` the synchronous one.
Parameters and foreign collection names bind as BSON values, with decimals as
`Decimal128`. The adapter refuses what MongoDB cannot answer with LinqR's
meaning. Sorting by a byte string is one such case, because MongoDB compares
binary lengths before byte values.

A collection holds what any writer put there. A comparison is false for a
document that lacks the compared field, holds null in it, or holds an enum name
the entity does not declare. Reading such a field into a row is an error.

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

[Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) ·
[Conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
