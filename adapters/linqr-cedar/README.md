# linqr-cedar

Translate between [Cedar](https://www.cedarpolicy.com) policy conditions and
[`linqr`](https://crates.io/crates/linqr) filters.

`emit_when` writes a filter as a Cedar `when` clause. `lift_authorization`
turns a partial authorization response for an unknown resource into a
`Filter<T>`, and `lift_permit` into a `Permit<T>`, so the database returns
only the rows the policy allows. Both directions cover Boolean, integer,
string and unit-enum attributes, and optional attributes behind a `has` test
rooted at the resource. A condition outside that set is refused, never
approximated.

This crate pins `cedar-policy` to one exact version.

## Documentation

[Reuse a filter at a policy boundary](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md#15-reuse-a-filter-at-a-policy-boundary) ·
[Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
