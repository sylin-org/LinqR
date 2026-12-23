# linqr-store-macros

The `#[relational(..)]` and `#[sql(..)]` attributes for
[`linqr-store`](https://crates.io/crates/linqr-store). They declare how a
relational adapter names an entity's table and columns.

Depend on `linqr-store` with its `sql` feature, which re-exports both
attributes. They become schema notes that `linqr` carries without reading and
that the SQL compiler in `linqr-store` consumes.

## Documentation

[API docs](https://docs.rs/linqr-store-macros) · [Map existing data](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#map-existing-data) · [Adapter guide](https://github.com/sylin-org/LinqR/blob/main/docs/ADAPTERS.md)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
