# LinqR

**Ask your data a question in one line of Rust.** The same question goes to a
list in memory or a table in a database.

Your team needs to know how many open tickets nobody has picked up.

<!-- example: readme_count -->
```rust
let waiting = tickets.query(|t| t.open && t.assignee.is_none()).count().run()?; // 2
```

Here `tickets` is a `Vec<Ticket>` holding four tickets, and `run()` asks it for
the answer.

<details>
<summary>The four tickets behind these answers</summary>

| Ticket | Open | Assignee | Points |
| ---: | :---: | --- | ---: |
| 41 | Yes | — | 3 |
| 42 | Yes | Jo | 8 |
| 43 | Yes | — | 13 |
| 44 | No | — | 21 |

</details>

## What does it do?

It keeps a rule in one place, wherever the data lives. Give the rule a name,
then ask it for a count and for the rows.

<!-- example: readme_rule -->
```rust
let unassigned = Ticket::filter(|t| t.open && t.assignee.is_none());

let count = tickets.apply(&unassigned).count().run()?; // 2
let rows = tickets.apply(&unassigned).run()?; // tickets 41 and 43
```

Then the tickets move into a database. The rule stays as it is.

<!-- example: readme_database -->
```rust
let count = table.apply(&unassigned).count().await?; // 2
```

Here `table` is those four tickets in SQLite, asked with `.await`. SQLite does
the counting and returns one number. For PostgreSQL the same rule
becomes `(("open") AND (("assignee" IS NULL)))`.

LinqR also asks MongoDB, JSON documents, live streams and directories, and you
write sorting, paging, grouping and joins the same way. A source that can't keep
a question's meaning [returns an error](docs/PROVIDERS.md#errors). A database
adapter never fetches rows to finish the work in your process.
[What each source is tested for](docs/PROVIDERS.md#conformance-matrix)

## Is this just another query library?

| If you expected | What you get |
| --- | --- |
| Iterator adaptors | The same shape, but the question is a value, so it can leave your process. Above, SQLite did the counting. |
| An ORM | LinqR only asks. Writes, migrations and connections stay yours. It asks through the [SQLx pool or transaction](adapters/linqr-sqlx/README.md) you already have, or compiles a rule to a `WHERE` clause for your own statement. |
| .NET LINQ | The LINQ part without the Entity Framework part. [What carries over](docs/LINQ-COMPARISON.md) |

You can also hand someone a table with a rule built in. Whatever they ask
through it, the answer comes from inside the rule.

<!-- example: readme_scope -->
```rust
let triage = table.scoped_filter(&unassigned);

let heavy = triage.query(|t| t.points >= 8).count().await?; // 1
```

Three tickets are worth eight points or more. Only ticket 43 is also open and
unassigned, so `triage` counts one. The rule runs in the database ahead of
anything the caller adds, and nothing written after `triage` can take it off.

A [permit](docs/QUERY.md#domain-rules-permit-guards-and-standing-query-routing)
adds rules for columns: which ones a caller may filter by, sort by and see.
Through [`linqr-wire`](adapters/linqr-wire/README.md), a caller you don't
trust, such as an AI agent, asks in JSON and stays inside the permit. The
[security policy](SECURITY.md) lists what these two promise.

## How can a closure do that?

`#[derive(Queryable)]` gives `Ticket` a typed stand-in for a row. LinqR runs
your closure against the stand-in and records the comparisons it makes. A
misspelled field or a mismatched type is a compile error. Values the closure
captures become bound parameters.

Rust evaluates the right side of an `&&` only when the left side is true, so
LinqR runs the closure once for each path. If two runs disagree it reports an
error. It can't catch every impure closure, so keep yours pure, or wrap it in
`q!(..)`, which is rewritten at compile time and called once.
[Capture rules and limits](docs/QUERY.md#capture-a-predicate)

## Quick start

LinqR is before 1.0, and its APIs can [change between releases](VISION.md#prelude).

1. Add `linqr` to your project. [Each adapter](docs/COMPATIBILITY.md#choose-dependencies)
   is a crate you add the same way.

   ```sh
   cargo add linqr
   ```

2. Import the prelude and derive `Queryable` on your type.

   <!-- example: ticket -->
   ```rust
   use linqr::prelude::*;

   #[derive(Debug, Queryable)]
   struct Ticket {
       id: i64,
       open: bool,
       assignee: Option<String>,
       points: i64,
   }
   ```

3. Ask a `Vec<Ticket>` the first question above. End with `.await?` on any
   source, or with `.run()?` on one that answers without waiting, such as a list.

[Run the ticket example](docs/wiki/Run-the-example.md) builds the whole program
with one crate and four rows. It needs no server and no async runtime.

## Where to go next

[The tour](https://github.com/sylin-org/LinqR/wiki) follows one problem, from
what a new rule changes to a count that keeps up as rows arrive.

[Choose a source](docs/PROVIDERS.md) · [Look up an operator](docs/QUICKSHEET.md) · [Compare with .NET LINQ](docs/LINQ-COMPARISON.md) · [What can change](docs/COMPATIBILITY.md) · [Tests and benchmarks](docs/VERIFICATION.md) · [Everything else](docs/)

A coding agent can learn to write LinqR from the [agent skill](skills/linqr/SKILL.md)
(`npx skills add sylin-org/LinqR`).

Licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your choice · Development and architecture assisted by AI: [AI declaration and BoM](AI-DECLARATION.md) · [Security policy](SECURITY.md).
