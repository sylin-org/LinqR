# linqr-cedar

Translate between [Cedar](https://www.cedarpolicy.com) policy conditions and [`linqr`](https://crates.io/crates/linqr) filters.

```sh
cargo add linqr linqr-cedar
```

Minimum supported Rust version: `1.89` (no async runtime required).

`emit_when` writes a filter as a Cedar `when` clause. `lift_authorization` turns a partial authorization response for an unknown resource into a `Filter<T>` (and `lift_permit` into a `Permit<T>`), so the database returns only the rows the policy allows. Both directions cover Boolean, integer, string, and unit-enum attributes, plus optional attributes behind a `has` test rooted at the resource. Conditions outside that fragment are refused, never approximated.

Because Cedar's partial evaluation and `cedar-policy-core` can change between minor releases, this crate pins `cedar-policy` to a single minor series (`~4.15.0`, accepting patch releases).

## Example

```rust
use linqr::prelude::*;
use linqr_cedar::cedar_policy::{Authorizer, Context, Entities, PolicySet, Request};
use linqr_cedar::{emit_when, lift_authorization};

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    points: i64,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // LinqR to Cedar: a filter becomes a `when` clause.
    let urgent = Ticket::filter(|t| t.open && t.points >= 8);
    let clause = emit_when(&urgent)?;
    let policies: PolicySet = format!("permit (principal, action, resource) {clause};").parse()?;

    // Cedar to LinqR: with the resource unknown, what Cedar leaves undecided becomes a filter.
    let request = Request::builder()
        .principal(r#"User::"alice""#.parse()?)
        .action(r#"Action::"read""#.parse()?)
        .context(Context::empty())
        .build();
    let partial = Authorizer::new().is_authorized_partial(&request, &policies, &Entities::empty());
    let allowed: Filter<Ticket> = lift_authorization(&partial)?;

    let tickets = vec![
        Ticket { id: 41, open: true, points: 3 },
        Ticket { id: 42, open: true, points: 8 },
    ];
    assert_eq!(tickets.apply(&allowed).select(|t| t.id).run()?, [42]);
    Ok(())
}
```

## Documentation

[API docs](https://docs.rs/linqr-cedar) · [Reuse a filter at a policy boundary](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md#15-reuse-a-filter-at-a-policy-boundary) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
