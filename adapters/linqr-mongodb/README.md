# linqr-mongodb

Run [`linqr`](https://crates.io/crates/linqr) queries on MongoDB as
aggregation pipelines.

`Mongo` uses the asynchronous driver and `MongoSync` the synchronous one.
Parameters and foreign collection names bind as BSON values, with decimals as
`Decimal128`. The adapter refuses what MongoDB cannot answer with LinqR's
meaning. Sorting by a byte string is one such case, because MongoDB compares
binary lengths before byte values.

## Documentation

[Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) ·
[Conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
