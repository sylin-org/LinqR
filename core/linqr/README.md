# linqr

**Ask your data a question in one line of Rust.** The same question goes to a
list in memory or, through an adapter crate, to a table in a database.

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

An adapter crate takes the same `unassigned` rule to a database or a live
stream, and the database does the work. A source that cannot preserve the
meaning of a query returns an error. [The overview](https://github.com/sylin-org/LinqR/blob/main/README.md)
shows the rule in SQLite and PostgreSQL.

## Is this just another query library?

| If you expected | What you get |
| --- | --- |
| Iterator adaptors | The same shape, but the question is a value, so it can leave your process. With an adapter, the database does the counting. |
| An ORM | LinqR only asks. Writes, migrations and connections stay yours. It asks through the [SQLx pool or transaction](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-sqlx/README.md) you already have, or compiles a rule to a `WHERE` clause for your own statement. |
| .NET LINQ | The LINQ part without the Entity Framework part. [What carries over](https://github.com/sylin-org/LinqR/blob/main/docs/LINQ-COMPARISON.md) |

The rule built into `triage` runs ahead of anything the caller adds, and nothing
written after it can take it off. A permit adds rules for columns: which ones a
caller may filter by, sort by and see. Through
[`linqr-wire`](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-wire/README.md), a caller you don't trust,
such as an AI agent, asks in JSON and stays inside the permit. The
[security policy](https://github.com/sylin-org/LinqR/blob/main/SECURITY.md) lists what these two promise.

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
