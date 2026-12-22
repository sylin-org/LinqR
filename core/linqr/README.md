# linqr

**Define a rule once in Rust.** Run it on a collection, check how a
proposed rule differs, or use adapters to query a database and follow
changing answers. Your application owns the data and decides who may ask.

Your team needs to know how many open tickets nobody has picked up.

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

    // Name the rule so you write it once, then ask it for the rows.
    let unassigned = Ticket::filter(|t| t.open && t.assignee.is_none());
    let rows = tickets.apply(&unassigned).run()?;
    assert_eq!(rows.len(), waiting);

    // Hand someone the tickets with the rule built in. Three tickets are worth
    // eight points or more. Only ticket 43 is also open and unassigned.
    let triage = (&tickets).scoped_filter(&unassigned);
    let heavy = triage.query(|t| t.points >= 8).count().run()?;
    assert_eq!(heavy, 1);
    Ok(())
}
```

## What else can the rule do?

| Question | Start with |
| --- | --- |
| Which tickets would join a new queue? | `proposed.except(&unassigned)` selects newly eligible rows. The optional `verify` feature can also find a possible counterexample for supported expressions. |
| Did an edit remove a ticket from the queue? | `unassigned.classify(Some(&before), Some(&after))` compares two versions of one ticket. |
| How many arrivals have matched so far? | [`linqr-stream`](https://github.com/sylin-org/LinqR/tree/main/adapters/linqr-stream) folds matching arrivals. Use `watch_on` to refresh the current answer from a source on each signal. |
| Can the database count them? | Use the [SQLx pool or transaction](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-sqlx/README.md) you already have, or compile the filter into a predicate for your own statement. |
| Can a client ask for a subset? | Seal the row scope as in `triage`. A permit controls column uses. [`linqr-wire`](https://github.com/sylin-org/LinqR/tree/main/adapters/linqr-wire) accepts bounded JSON queries and describes them to tools. |

The [overview](https://github.com/sylin-org/LinqR/blob/main/README.md)
follows the rule across sources. Plans are typed Rust values within a
process. External requests are checked at the application boundary.

## How it works

`#[derive(Queryable)]` gives `Ticket` a typed stand-in for a row. LinqR runs
your closure against the stand-in and records the comparisons it makes. A
misspelled field or a mismatched type is a compile error. Values the closure
captures become bound parameters.

LinqR runs the closure once for each path through it. If two runs disagree it
reports an error. It can't catch every impure closure, so keep yours pure, or
wrap it in `q!(..)`, which is rewritten at compile time and called once.

Every terminal returns a lazy `Exec`. Call `.run()` on a synchronous source or
`.await` on any source. A query with no terminal returns all its rows. `linqr`
has one required dependency, its own macro crate.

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
