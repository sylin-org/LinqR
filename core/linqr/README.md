# linqr

**LinqR makes Rust domains queryable across sources, interfaces and time.**

Embed a query and rules engine in your application. Start with a filter
on a collection. Add adapters to run it on a database, follow changes
or let people and tools write their own queries.

**Add LinqR to your application.**

```sh
cargo add linqr
```

**[Teach your agent LinqR](https://github.com/sylin-org/LinqR/blob/main/docs/AGENT-SKILL.md)** (optional). Get seven tested playbooks for queries, streams and rules.

```sh
npx skills add sylin-org/LinqR --skill linqr
```

[Run the example](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Run-the-example.md) · [Take the tour](https://github.com/sylin-org/LinqR/wiki) · [Operator quicksheet](https://github.com/sylin-org/LinqR/blob/main/docs/QUICKSHEET.md)

## Which tickets need an owner?

You have four tickets. Three are open. Jo has already picked up one of
them. The dashboard needs a count and the support team needs the list.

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

## What happens when Jo takes ticket 41?

The filter can tell you that ticket 41 left the queue. Give
`waiting.classify(Some(&before), Some(&after))?` both versions of the
ticket and it returns `Transition::Exited`.
[Follow the edit](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Watch-a-queue.md).

## What if the rule changes?

Suppose the team starts reviewing every open ticket worth eight points
or more. The count stays at two. The queue changes to **42 and 43**.
[Compare the filters](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Test-a-rule.md)
to find who joins and who leaves.

## How it works

`#[derive(Queryable)]` gives LinqR a typed stand-in for a row. Rust checks
the field names and types. LinqR records the comparisons and turns captured
values into parameters. Keep closures pure because LinqR can call them
more than once to follow different branches. The `q!` macro captures
an expression in one pass.

Building a query reads no rows. Use `.run()?` on synchronous sources or
`.await?` on any source. Leave off `count()` to get the matching rows.
The core has one required dependency, its own macro crate.

## Features

| Feature | Default | Adds |
| --- | --- | --- |
| `policy` | yes | `#[rules]`, `Policy<T>`, validation and audits |
| `guard` | yes | `Guard`, `Permit`, column checks and sealed row scopes |
| `verify` | no | Static comparison of filters and generated witness rows |
| `router` | no | `Router<T>` for standing queries over events and row changes |
| `uuid`, `chrono`, `time`, `rust_decimal` | no | Column types from those crates |

`full` enables `policy`, `guard`, `verify` and `router`.

## Where else can the query run?

Use the same filter with a [database or a stream](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Follow-a-count.md).
The [provider guide](https://github.com/sylin-org/LinqR/blob/main/docs/PROVIDERS.md)
lists adapters, supported operations and execution limits.

To let users write their own queries, [build a support console](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Build-a-query-language.md).
Your application decides which rows and fields a caller may use.

## Documentation

[Query reference](https://github.com/sylin-org/LinqR/blob/main/docs/QUERY.md) · [Recipes](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md) · [Compiler errors](https://github.com/sylin-org/LinqR/blob/main/docs/DIAGNOSTICS.md) · [Coding agent playbooks](https://github.com/sylin-org/LinqR/blob/main/skills/linqr/SKILL.md)

## Versions

Every LinqR crate in a build has the same version. During
[LinqR:Prelude](https://github.com/sylin-org/LinqR/blob/main/VISION.md#prelude), which covers every release before
`1.0.0`, an API can change between releases.

## License

Licensed under [MIT](https://github.com/sylin-org/LinqR/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/sylin-org/LinqR/blob/main/LICENSE-APACHE), at your choice · Development and architecture assisted by AI: [AI declaration and BoM](https://github.com/sylin-org/LinqR/blob/main/AI-DECLARATION.md).
