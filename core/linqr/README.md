# linqr

**Ask your data a question in one line of Rust.**

Your team needs to know how many open tickets nobody has picked up. Then it
needs the tickets, then the one to open first, then what a new rule would change.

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

    // How many open tickets has nobody picked up?
    let waiting = tickets.query(|t| t.open && t.assignee.is_none()).count().run()?;
    assert_eq!(waiting, 2);

    // You need the tickets too. Name the rule so you write it once.
    let unassigned = Ticket::filter(|t| t.open && t.assignee.is_none());
    let rows = tickets.apply(&unassigned).run()?;
    assert_eq!(rows.len(), waiting);

    // Which one should a reviewer open first? Keep the rule and add to it.
    let first = tickets
        .apply(&unassigned)
        .order_by(|t| t.points.desc())
        .take(1)
        .run()?;
    assert_eq!(first[0].id, 43);

    // Someone proposes a different rule. The count is two either way.
    // A rule is a value, so take one away from the other to see who moves.
    let proposed = Ticket::filter(|t| t.open && t.points >= 8);
    let joins = tickets.apply(&proposed.except(&unassigned)).select(|t| t.id).run()?;
    let leaves = tickets.apply(&unassigned.except(&proposed)).select(|t| t.id).run()?;
    assert_eq!((joins, leaves), (vec![42], vec![41]));
    Ok(())
}
```

The same `unassigned` rule runs in a database or on a live stream through an
adapter crate. [The overview](https://github.com/sylin-org/LinqR/blob/main/README.md) continues from here.

Every terminal returns a lazy `Exec`. Call `.run()` on a synchronous source or
`.await` on any source. A query with no terminal returns all its rows. Keep
query closures pure, because LinqR can call them more than once. A source that
cannot preserve the meaning of a query returns an error. `linqr` has one
required dependency, its own macro crate.

## Features

| Feature | Default | Adds |
| --- | --- | --- |
| `policy` | yes | `#[rules]`, `Policy<T>`, validation and audits |
| `guard` | yes | `Guard`, `Permit`, column checks and sealed row scopes |
| `verify` | no | Static comparison of filters and generated witness rows |
| `router` | no | `Router<T>` for standing queries over events and row changes |
| `uuid`, `chrono`, `time`, `rust_decimal` | no | Column types from those crates |

`full` enables `policy`, `guard`, `verify` and `router`.

## Adapters

| Source | Crate |
| --- | --- |
| SQLite with a bundled library | `linqr-sqlite` |
| PostgreSQL and SQLite through SQLx | `linqr-sqlx` |
| MongoDB | `linqr-mongodb` |
| JSON documents in memory | `linqr-jsondoc` |
| Streams of rows | `linqr-stream` |
| Directory entries and file changes | `linqr-fs` |
| Cedar policies, Garde validation, JSON requests | `linqr-cedar`, `linqr-garde`, `linqr-wire` |

## Documentation

[Overview](https://github.com/sylin-org/LinqR/blob/main/README.md) · [Agent skill](https://github.com/sylin-org/LinqR/blob/main/skills/linqr/SKILL.md) · [Query reference](https://github.com/sylin-org/LinqR/blob/main/docs/QUERY.md) ·
[Operator quicksheet](https://github.com/sylin-org/LinqR/blob/main/docs/QUICKSHEET.md) · [Worked examples](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md) ·
[Compiler errors](https://github.com/sylin-org/LinqR/blob/main/docs/DIAGNOSTICS.md) ·
[Sources and adapters](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) · [Tests and benchmarks](https://github.com/sylin-org/LinqR/blob/main/docs/VERIFICATION.md)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice · Development and architecture assisted by AI: [AI declaration and BoM](https://github.com/sylin-org/LinqR/blob/main/AI-DECLARATION.md).
