# linqr

Write typed Rust queries once and run them over collections, databases, streams, and consoles.

LinqR is a typed query, verification, and streaming engine, not a change-tracking ORM. Keep your own database pools, transactions, migrations, and writes (`sqlx`, `rusqlite`, `mongodb`), and use `linqr` to express filters, projections, joins, policies, and tenant scopes once as typed IR. With default features, `linqr` has no runtime dependencies (`linqr-macros` only) and targets Rust `1.89+` (pre-1.0 `LinqR:Prelude`).

```sh
cargo add linqr
```

[Run the example](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Run-the-example.md) · [Take the tour](https://github.com/sylin-org/LinqR/wiki) · [Operator quicksheet](https://github.com/sylin-org/LinqR/blob/main/docs/QUICKSHEET.md) · [API docs](https://docs.rs/linqr)

## Example

Four tickets, three open and one assigned to Jo. Define one filter and reuse it for both a dashboard count and the support queue:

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

    let ids = tickets.select(|t| t.id).run()?;
    let open = tickets.query(|t| t.open).run()?;
    assert_eq!(ids, [41, 42, 43, 44]);
    assert_eq!(open.len(), 3);

    let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());
    let count = tickets.apply(&waiting).count().run()?;
    let queue = tickets.apply(&waiting).select(|t| t.id).run()?;
    assert_eq!(count, 2);
    assert_eq!(queue, [41, 43]);
    Ok(())
}
```

## Classifying row updates and comparing rules

When Jo picks up ticket 41, `waiting.classify(Some(&before), Some(&after))?` returns `Transition::Exited` ([watch a queue](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Watch-a-queue.md)).

If the team proposes switching the queue rule to open tickets worth at least 8 points, the count stays at 2 while the matching IDs change to 42 and 43; `except` and the optional `verify` feature [compare two filters directly](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Test-a-rule.md).

## How it works

`#[derive(Queryable)]` generates a typed proxy so Rust checks field names and types at compile time. LinqR records the expression and binds captured values as parameters. Keep plain closures pure because LinqR can replay them to explore branches; `q!` lowers an expression in a single pass at compile time.

Queries are lazy and read no data until you call `.run()?` (on synchronous sources) or `.await?` (on any source). Omitting a terminal returns all matching rows. With default features, `linqr` depends only on its proc-macro crate `linqr-macros`.

## Features

| Feature | Default | Adds |
| --- | --- | --- |
| `policy` | yes | `#[rules]`, `Policy<T>`, validation and audits |
| `guard` | yes | `Guard`, `Permit`, column checks and sealed row scopes |
| `verify` | no | Static comparison of filters and generated witness rows |
| `router` | no | `Router<T>` for standing queries over events and row changes |
| `uuid`, `chrono`, `time`, `rust_decimal` | no | Column types from those crates |

`full` enables `policy`, `guard`, `verify`, and `router`.

## Databases, streams, and consoles

The same filters and plans run against [databases and streams](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Follow-a-count.md); see the [provider guide](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md) for adapters, supported operations, and limits. To expose a guarded query console to users or tools, see [Build a query language](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Build-a-query-language.md).

## Documentation

[API docs](https://docs.rs/linqr) · [Query reference](https://github.com/sylin-org/LinqR/blob/main/docs/QUERY.md) · [Recipes](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md) · [Compiler errors](https://github.com/sylin-org/LinqR/blob/main/docs/DIAGNOSTICS.md) · [Coding agent playbooks](https://github.com/sylin-org/LinqR/blob/main/docs/AGENT-SKILL.md)

## Versions

Every LinqR crate in a build uses the same version. During [LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude) (all releases before `1.0.0`), APIs may change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice · Development and architecture assisted by AI: [AI declaration and BoM](https://github.com/sylin-org/LinqR/blob/main/AI-DECLARATION.md).
