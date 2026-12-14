# linqr-garde

Use [`linqr`](https://crates.io/crates/linqr) policies in
[Garde](https://crates.io/crates/garde) validation.

`#[garde(custom(policy.as_garde()))]` applies a `Policy<T>` to a field of a
Garde type. `validate_garde` reports each failed required rule at the column
paths of its failed clauses, or at the root when the rule reads no column.

## Documentation

[Query reference](https://github.com/sylin-org/LinqR/blob/main/docs/QUERY.md) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
