# linqr-jsondoc

Run [`linqr`](https://crates.io/crates/linqr) queries over JSON documents held
in the current process.

`JsonDoc::new` opens an in-memory database of `serde_json::Value` documents
and evaluates compiled document pipelines itself. It shares the document
compiler in `linqr-store` with `linqr-mongodb`. It is not a MongoDB emulator:
certify a query on the engine that will run it. Nested structs are nested
objects and an enum is its variant name.

## Documentation

[Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) ·
[Conformance matrix](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#conformance-matrix)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
