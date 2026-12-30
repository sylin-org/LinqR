# linqr

How many open tickets need an owner? A dashboard wants the count.
The support team wants the IDs. Both answers use the same condition.

```sh
cargo add linqr
```

```rust
use linqr::prelude::*;

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    assignee: Option<String>,
    points: i64,
}

fn main() -> Result<(), linqr::EvalError> {
    let tickets = vec![
        Ticket { id: 41, open: true, assignee: None, points: 3 },
        Ticket { id: 42, open: true, assignee: Some("Jo".into()), points: 8 },
        Ticket { id: 43, open: true, assignee: None, points: 13 },
        Ticket { id: 44, open: false, assignee: None, points: 21 },
    ];

    let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
    assert_eq!(waiting.on(&tickets).count()?, 2);
    assert_eq!(waiting.on(&tickets).select(|t| t.id).all()?, [41, 43]);

    let workload = waiting.aggregate(|t| (t.count(), t.points.sum()));
    let large = Ticket::rule(|t| t.points >= 8);
    assert_eq!(tickets.ask(&workload)?, (2, 16));
    assert_eq!(tickets.under(&large).ask(&workload)?, (1, 13));
    Ok(())
}
```

`waiting` decides which tickets qualify. Each `ask` reads the current tickets.
The same `workload` question counts and sums both waiting tickets first,
then just the one worth at least eight points.

[Run the example](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Run-the-example.md) · [From five numbers to a live monitor](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/From-five-numbers-to-a-live-monitor.md) · [Ticket tour](https://github.com/sylin-org/LinqR/wiki) · [Operator quicksheet](https://github.com/sylin-org/LinqR/blob/main/docs/QUICKSHEET.md)

## What if Jo takes ticket 41?

Only 43 still needs an owner. The arrival count stays at two. A [live queue](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Watch-a-queue.md)
can report that 41 left with `Delta::matching(&waiting, Some(&before), Some(&after))?`.

Save the count with `let count = waiting.count();` to ask across sources.

| To ask | Use |
| --- | --- |
| How many are waiting in the database? | `table.ask(&count).await?` on an [async table](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Follow-a-count.md) |
| How many can this caller see? | `tickets.under(&permit).ask(&count)?` |
| Has the count changed? | `table.follow(signals).ask(&count)` with [linqr-stream](https://github.com/sylin-org/LinqR/tree/main/adapters/linqr-stream) |
| Which tickets would the new rule add? | [Compare rules](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Test-a-rule.md) with `proposed.except(&waiting)` |

## How queries run

Rust checks fields and types against the proxy that `Queryable` generates.
LinqR binds captured values as parameters. Keep closures pure because
LinqR may replay them to trace branches. For branch-heavy expressions,
`q!` captures the expression in one pass at compile time.

Your application manages writes, pools, transactions and migrations.
[Check provider support](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md)
before moving a query. By default a `Dataset` refuses a query the provider
can't run. On supported stores you can [limit how many candidates Rust may process](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#bounded-local-completion)
with `.locally(max_candidates)`. Mandatory row restrictions stay in the store.

A [console or JSON tool](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Build-a-query-language.md)
can offer questions under the same permit.

## Features

With default features the only dependency is the `linqr-macros` proc macro.
See [compiler and runtime requirements](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md#choose-an-adapter) for the core and adapters.

| Feature | Default | Adds |
| --- | --- | --- |
| `policy` | yes | `#[rules]`, `Policy<T>`, validation and audits |
| `guard` | yes | `Guard`, `Permit`, column checks and sealed row scopes |
| `verify` | no | Static comparison of rules and generated witness rows |
| `router` | no | `Router<T>` for standing queries over events and row changes |
| `uuid`, `chrono`, `time`, `jiff`, `rust_decimal` | no | Column types from those crates |

`full` enables `policy`, `guard`, `verify`, and `router`.

## Documentation

[API docs](https://docs.rs/linqr) · [Query reference](https://github.com/sylin-org/LinqR/blob/main/docs/QUERY.md) · [Recipes](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md) · [Compiler errors](https://github.com/sylin-org/LinqR/blob/main/docs/DIAGNOSTICS.md) · [Coding agent playbooks](https://github.com/sylin-org/LinqR/blob/main/docs/AGENT-SKILL.md)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Choose [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE). See the [AI declaration and BoM](https://github.com/sylin-org/LinqR/blob/main/AI-DECLARATION.md).
