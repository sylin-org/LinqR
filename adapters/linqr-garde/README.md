# linqr-garde

Use [`linqr`](https://crates.io/crates/linqr) policies in [Garde](https://crates.io/crates/garde) validation.

```sh
cargo add linqr linqr-garde
```

Minimum supported Rust version: `1.89` (no async runtime required).

`#[garde(custom(policy.as_garde()))]` applies a `Policy<T>` to a field of a Garde struct. `validate_garde` reports each failed required rule at the column paths of its failed clauses, or at the root when the rule reads no column.

## Example

```rust
use garde::Validate;
use linqr::policy::{Policy, PolicyExt};
use linqr::prelude::*;
use linqr_garde::GardePolicyExt;

#[derive(Queryable)]
struct Order {
    quantity: i64,
    capacity: i64,
}

type OrderPolicy = Policy<Order>;

#[derive(Validate)]
#[garde(context(OrderPolicy as policy))]
struct Request {
    #[garde(length(min = 1))]
    name: String,
    #[garde(custom(policy.as_garde()))]
    order: Order,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let policy = Order::policy().must("capacity", "Quantity exceeds capacity", |o| {
        o.quantity <= o.capacity
    })?;

    let request = Request {
        name: "Restock".into(),
        order: Order { quantity: 750, capacity: 2 },
    };
    let report = request.validate_with(&policy).unwrap_err();
    let (path, error) = report.iter().next().unwrap();

    assert_eq!(path.to_string(), "order");
    assert_eq!(error.to_string(), "Quantity exceeds capacity (capacity)");
    Ok(())
}
```

## Documentation

[API docs](https://docs.rs/linqr-garde) · [Query reference](https://github.com/sylin-org/LinqR/blob/main/docs/QUERY.md) · [Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice.
