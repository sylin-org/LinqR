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

Use the same rule to query a collection, [ask a database](#what-if-the-source-is-async)
or [follow a stream](#what-if-tickets-arrive-one-at-a-time).

**Add LinqR to your application.** The core has no runtime dependencies with its default features.

```sh
cargo add linqr
```

**[Teach your agent LinqR](docs/AGENT-SKILL.md)** (optional). Get seven tested playbooks for queries, streams and rules.

```sh
npx skills add sylin-org/LinqR --skill linqr
```

[Run your first query](docs/wiki/Run-the-example.md) · [Take the tour](docs/wiki/Home.md) · [Coming from .NET?](docs/LINQ-COMPARISON.md)

## It starts with a collection

Derive `Queryable` on `Ticket` to query its fields.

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

Here are the four tickets in our `Vec<Ticket>`. A dash means `assignee: None`.

| Ticket | Open | Assignee | Points |
| ---: | :---: | --- | ---: |
| 41 | Yes | — | 3 |
| 42 | Yes | Jo | 8 |
| 43 | Yes | — | 13 |
| 44 | No | — | 21 |

What are their IDs?

<!-- example: readme_ids -->
```rust
let ids = tickets.select(|t| t.id).run()?;
// result: [41, 42, 43, 44]
```

> If you know LINQ, `select` should feel familiar. It chooses what to
> return from each ticket. `run()` asks for the result.

## Which tickets are still open?

<!-- example: readme_open -->
```rust
let open = tickets.query(|t| t.open).run()?;
// result: tickets 41, 42 and 43
```

What about open tickets nobody has picked up?

<!-- example: readme_waiting -->
```rust
let waiting = tickets.query(|t| t.open && t.assignee.is_none()).run()?;
// result: tickets 41 and 43
```

## What if you need that rule in two places?

The dashboard needs a count. The support team needs a list.
What if we saved the **rule** itself?

<!-- example: readme_rule -->
```rust
let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());

let count = tickets.apply(&waiting).count().run()?;
// result: 2

let queue = tickets.apply(&waiting).run()?;
// result: tickets 41 and 43
```

At shift change, the same rule can [flag tickets that still need an owner](docs/wiki/Run-the-example.md#is-the-queue-ready-for-handoff).

## What if the source is async?

The tickets now live in a database. Apply the same filter and await the count.

<!-- example: readme_database -->
```rust
let count = table.apply(&waiting).count().await?;
// result: 2
```

[SQLite](docs/wiki/Follow-a-count.md) or [PostgreSQL](adapters/linqr-sqlx/README.md)
does the counting. Your application gets one number back.

Want the list instead? With `rows()` you can display the first match
while the rest are still coming in.

<!-- example: readme_rows -->
```rust
let mut rows = table.apply(&waiting).rows();
while let Some(ticket) = rows.next().await? {
    println!("Ticket {} needs an owner", ticket.id);
}
```

## What if tickets arrive one at a time?

Replay the four tickets with `stream!` from the `async-stream` crate.
[Run the complete example](docs/wiki/Follow-a-count.md#what-if-the-stream-never-ends).

<!-- example: readme_incoming -->
```rust
use async_stream::stream;

let incoming = stream! {
    for ticket in tickets {
        println!("Ticket {} arrives", ticket.id);
        yield ticket;
    }
};
```

Nothing has printed yet. The loop starts when you ask for a ticket.
Each `yield` hands one over and pauses until you ask again.

How many arrived open and unassigned? With [`linqr-stream`](adapters/linqr-stream/README.md),
`try_next()` waits for the next **change** to that count.

<!-- example: readme_feed -->
```rust
use futures_util::TryStreamExt;
use linqr_stream::Feed;

let reviews = waiting.clone().count();
let mut updates = Feed::new(incoming).changes(&reviews);

while let Some(count) = updates.try_next().await? {
    println!("  Count is now {count}");
}
```

```text
Ticket 41 arrives
  Count is now 1
Ticket 42 arrives
Ticket 43 arrives
  Count is now 2
Ticket 44 arrives
```

Ticket 42 already has an owner. Ticket 44 is closed.

## Then Jo picks up ticket 41

The arrival count stays at **2**. Only ticket **43** is still waiting.

Give the filter both versions of ticket 41 to see what changed.

<!-- example: readme_transition -->
```rust
let change = waiting.classify(Some(&before), Some(&after))?;
// result: Transition::Exited
```

Only have a signal that something changed? [Refresh the count with `watch_on`](docs/wiki/Watch-a-queue.md#you-only-know-that-something-changed).

## What if the rule changes instead?

Go back to the original four tickets. The team proposes reviewing every
open ticket worth at least eight points, whoever owns it.

<!-- example: readme_proposed -->
```rust
let proposed = Ticket::filter(|t| t.open && t.points >= 8);

let count = tickets.apply(&proposed).count().run()?;
// result: 2
```

The dashboard still says **2**. Would you tell the team nothing changed?

<!-- example: readme_change -->
```rust
let joining = proposed.except(&waiting);
let leaving = waiting.except(&proposed);

let joins = tickets.apply(&joining).select(|t| t.id).run()?;
// result: [42]

let leaves = tickets.apply(&leaving).select(|t| t.id).run()?;
// result: [41]
```

**Ticket 42 joins. Ticket 41 leaves.** Even with an empty queue, you can
[ask LinqR for a ticket that tells the rules apart](docs/wiki/Test-a-rule.md).

## What if the tickets never stop coming?

That replay has ended. Now imagine `incoming` is a fresh, live stream.
Let's alert the team whenever a ticket matches **both** rules.

<!-- example: readme_alert_query -->
```rust
let urgent = waiting & proposed;

let alerts = Feed::new(incoming)   // As tickets arrive,
    .apply(&urgent)                // keep the ones that match both rules
    .select(|t| (t.id, t.points)); // and give me the ID and estimate.
```

Give the query your async `send_alert` function.

<!-- example: readme_alerts -->
```rust
alerts.rows().try_for_each(send_alert).await?;
```

**Ticket 43 arrives. Your application calls `send_alert((43, 13))`.**
Ticket 44 could be an hour away.

LinqR waits for each alert to finish before reading the next ticket.
No separate queue or scheduled job required.

Only want the next five alerts? Change the last line.

<!-- example: readme_five_alerts -->
```rust
alerts.take(5).rows().try_for_each(send_alert).await?;
```

## Can the support team write its own queries?

[Give your application a query language](docs/wiki/Build-a-query-language.md)
and the team can ask the question we started with.

```text
tickets where open = true and assignee is null count
```

Want a live count? Teach the console a word of your own.

```text
tickets where open = true and assignee is null count watch
```

And those five alerts? Connect `tickets` to the stream and pass each match to `send_alert`.

```text
tickets where open = true and assignee is null and points >= 8 select id, points take 5
```

## A ticket was just an example.

Now you're polling a build API. The signing team watches for unsigned
releases. The storage team watches for releases over 100 MB.

What happens when `desktop.zip` matches both rules?

```text
Received desktop.zip
Storage: desktop.zip is 180 MB
Signing: desktop.zip is unsigned
```

One stream. Two subscriptions. Both handlers run.

[Watch two teams react to a single HTTP stream](examples/artifact_watch/README.md)
with a local server or your own API.

## Where to go next

- [Find a recipe](docs/SCENARIOS.md) · [Look up an operator](docs/QUICKSHEET.md) · [Explore the API](https://docs.rs/linqr)
- [Choose a source](docs/PROVIDERS.md) · [Check compatibility](docs/COMPATIBILITY.md#choose-dependencies) · [Read the query guide](docs/QUERY.md) · [Coding agent playbooks](skills/linqr/SKILL.md)

[Architecture](docs/ARCHITECTURE.md) · [Roadmap](docs/ROADMAP.md) · [Security](SECURITY.md) · [AI declaration and BoM](AI-DECLARATION.md) · [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE)
