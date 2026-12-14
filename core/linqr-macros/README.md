# linqr-macros

Procedural macros for [`linqr`](https://crates.io/crates/linqr): the
`Queryable`, `Projection` and `Validatable` derives, `q!`, `filter!`,
`#[rules]` and `#[guard]`.

Depend on `linqr` and import its prelude. `linqr` re-exports every macro in
this crate, and the code they generate names `linqr` paths.

## Documentation

[Overview](https://github.com/sylin-org/LinqR/blob/main/README.md) · [Query reference](https://github.com/sylin-org/LinqR/blob/main/docs/QUERY.md) ·
[The two query frontends](https://github.com/sylin-org/LinqR/blob/main/docs/QUERY.md#differences-between-the-frontends)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
