<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/brand/linqr-dark.svg">
    <img src="docs/brand/linqr-light.svg" alt="LinqR" width="320">
  </picture>
</h1>

<p align="center"><strong>Make Rust domains queryable across sources, interfaces and time.</strong></p>

**How many open tickets need an owner?** Read the query like a sentence.

<!-- example: readme_count -->
```rust
let count = tickets          // From my collection of tickets,
    .query(|t|               // find the ones that
        t.open &&            // are open and
        t.assignee.is_none() // have no owner.
    )
    .count()                 // Just give me the total.
    .run()?;                 // Do it!
```

The answer is **2**. You can ask a collection or a database, then let
your team follow the count from a console as they pick up tickets.

```sh
cargo add linqr
```

[Run your first query](docs/wiki/Run-the-example.md) · [Take the tour](docs/wiki/Home.md) · [Look up an operator](docs/QUICKSHEET.md) · [Coming from .NET?](docs/LINQ-COMPARISON.md)

## It starts with a collection

You have a `Vec<Ticket>`. Derive `Queryable` on `Ticket` and ask for the IDs.

<!-- example: readme_ids -->
```rust
let ids = tickets.select(|t| t.id).run()?; // [41, 42, 43, 44]
```

If you've used LINQ in .NET, `select` should feel familiar. It says what
to return from each ticket. `run()` asks the collection for the result.

<details>
<summary>Show the ticket type and the four rows</summary>

<!-- example: ticket -->
```rust
use linqr::prelude::*;

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    assignee: Option<String>,
    points: i64,
}
```

| Ticket | Open | Assignee | Points |
| ---: | :---: | --- | ---: |
| 41 | Yes | — | 3 |
| 42 | Yes | Jo | 8 |
| 43 | Yes | — | 13 |
| 44 | No | — | 21 |

An unassigned ticket has `assignee: None`. [Copy the complete program](docs/wiki/Run-the-example.md).

</details>

## Which tickets are still open?

<!-- example: readme_open -->
```rust
let open = tickets.query(|t| t.open).run()?; // tickets 41, 42 and 43
```

What about open tickets nobody has picked up?

<!-- example: readme_waiting -->
```rust
let waiting = tickets.query(|t| t.open && t.assignee.is_none()).run()?; // tickets 41 and 43
```

## Now you need that rule in two places

The dashboard needs a count. The support team needs a list. Give the
filter a name and use it for both.

<!-- example: readme_rule -->
```rust
let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());

let count = tickets.apply(&waiting).count().run()?; // 2
let queue = tickets.apply(&waiting).run()?; // tickets 41 and 43
```

At shift change, every open ticket should have an owner. The same filter
can [flag tickets that still need one](docs/wiki/Run-the-example.md#is-the-queue-ready-for-handoff).
Change what *waiting* means in one place and the count, list and audit stay in sync.

## What if the source is async?

The tickets now live in a database. Apply the same filter to a table and
await the count.

<!-- example: readme_database -->
```rust
let count = table.apply(&waiting).count().await?; // 2
```

[SQLite](docs/wiki/Follow-a-count.md) or [PostgreSQL](adapters/linqr-sqlx/README.md)
does the counting. Your application gets one number back.

## Can I do something with each ticket as it arrives?

Use `rows()` to start displaying tickets before the whole list is ready.

<!-- example: readme_rows -->
```rust
let mut rows = table.apply(&waiting).rows();
while let Some(ticket) = rows.next().await? {
    println!("Ticket {} needs a reviewer", ticket.id);
}
```

## How many tickets have arrived needing review?

Give [`linqr-stream`](adapters/linqr-stream/README.md) a stream of incoming
tickets. Save the count itself as a question and follow its answers.

<!-- example: readme_feed -->
```rust
use linqr_stream::Feed;

let feed = Feed::new(incoming);
let reviews = waiting.clone().count();
let updates = feed.changes(&reviews);
```

Replay our four tickets in order. Ticket 41 brings the count to **1**.
Ticket 42 already has an owner. Ticket 43 brings it to **2**. Ticket 44 is closed.

## Then Jo picks up ticket 41

Two tickets arrived needing review. Only **one** still needs it.

If your stream carries edits, ask the filter what happened to the ticket.

<!-- example: readme_transition -->
```rust
let change = waiting.classify(Some(&before), Some(&after))?; // Transition::Exited
```

If all you have is a signal that the table changed, use
[`watch_on`](docs/SCENARIOS.md#19-render-a-total-and-follow-updates) to
refresh the count. [Follow the queue through an edit](docs/wiki/Watch-a-queue.md).

## What if the rule changes instead?

Go back to the original four tickets. The team proposes reviewing every
open ticket worth at least eight points, whoever owns it.

<!-- example: readme_proposed -->
```rust
let proposed = Ticket::filter(|t| t.open && t.points >= 8);
let count = tickets.apply(&proposed).count().run()?; // 2
```

The dashboard still says **2**. Would you tell the team nothing changed?

<!-- example: readme_change -->
```rust
let joining = proposed.except(&waiting);
let leaving = waiting.except(&proposed);

let joins = tickets.apply(&joining).select(|t| t.id).run()?; // [42]
let leaves = tickets.apply(&leaving).select(|t| t.id).run()?; // [41]
```

**Ticket 42 joins. Ticket 41 leaves.** You can even
[look for a ticket that distinguishes the rules](docs/wiki/Test-a-rule.md)
when your queue is empty.

## What if the tickets never stop coming?

The team wants an alert for the next five open, unassigned tickets worth
at least eight points. Start with the original `waiting` filter and a live
stream of tickets. Your application supplies `notify`.

<!-- example: readme_alerts -->
```rust
let mut alerts = Feed::new(incoming) // As tickets arrive,
    .apply(&waiting)                 // keep those waiting for an owner
    .query(|t| t.points >= 8)        // that are worth at least eight points.
    .select(|t| (t.id, t.points))    // Give me the ID and estimate
    .take(5)                         // for the first five matches,
    .rows();                         // one at a time.

while let Some((id, points)) = alerts.next().await? {
    notify(id, points);
}
```

Still reads like a sentence. Of our four tickets, only **43** qualifies.
The team hears about it right away, while the query waits for four more.

## Can the support team write its own queries?

[Give your application a query language](docs/wiki/Build-a-query-language.md)
with `linqr-codec` and `linqr-wire`. Now the team can type the question
we started with.

```text
tickets where open = true and assignee is null count
```

Want the console to keep that number up to date? Give it a word of your own.

```text
tickets where open = true and assignee is null count watch
```

Your application decides what `watch` does and which data a caller can
see. Tools can [discover the fields they can use](docs/wiki/Build-a-query-language.md#how-does-a-tool-know-what-to-ask).

And those five alerts? Connect `tickets` to the incoming stream and the
team can type the same request you just wrote in Rust.

```text
tickets where open = true and assignee is null and points >= 8 select id, points take 5
```

## Where to go next

- [Run the example](docs/wiki/Run-the-example.md) or [work through the tour](docs/wiki/Home.md).
- [Find a recipe](docs/SCENARIOS.md), [look up query semantics](docs/QUERY.md) or [choose a source](docs/PROVIDERS.md).
- [Read the API docs](https://docs.rs/linqr) or [use the coding agent guide](skills/linqr/SKILL.md).

This README follows the checkout. Before 1.0, APIs can change between
releases. [Choose compatible dependencies](docs/COMPATIBILITY.md#choose-dependencies).

[Architecture](docs/ARCHITECTURE.md) · [Roadmap](docs/ROADMAP.md) · [Security](SECURITY.md) · [AI declaration and BoM](AI-DECLARATION.md) · [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE)
