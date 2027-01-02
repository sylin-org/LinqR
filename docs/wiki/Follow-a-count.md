# Follow the count

[The LinqR tour](Home.md) · Back to [Build a queue](Build-a-queue.md)

The vector and SQLite each return `2`. A feed reports `1` as ticket 41 arrives and `2` when ticket 43 arrives. All three use the same question.

## Saving a question

A rule decides which tickets match. Calling `count()` on the rule saves a question.

<!-- example: wiki_question -->
```rust
let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
let reviews = waiting.count();
```

`count()` borrows `waiting`. You can still use `tickets.query(waiting.test())` to list the matches. Neither line reads any data.

## Querying a vector and a table

<!-- example: wiki_ask -->
```rust
let local = tickets.ask(&reviews)?;
// result: 2

let stored = table.ask(&reviews).await?;
// result: 2
```

SQLite computes the count inside the database and returns one integer. See [Inspect a query](Inspect-a-query.md) to check the plan SQLite receives.

## Streaming rows with a cursor

Read matches one at a time with `stream()`. Order by ID to get ticket 41 before 43.

<!-- example: wiki_cursor -->
```rust
let mut rows = table.query(waiting.test()).order_by(|t| t.id).stream();
while let Some(ticket) = rows.next().await? {
    println!("Waiting: {}", ticket.id);
}
```

For paged UIs, you can [pull rows in batches](../SCENARIOS.md#8-pull-the-next-page-when-the-caller-asks).

## Following arrivals

Replay the four arrivals and collect each change to the running count.

<!-- example: wiki_replay -->
```rust
let feed = Feed::replay(tickets);
let updates = feed.running().ask(&reviews).await?;
// result: [1, 2]
```

A repeated delivery counts again. To follow the current backlog, [refresh the table](Watch-a-queue.md#you-only-know-that-something-changed).

## Running all three together

Keep the prelude, `Ticket`, and `backlog()` from [the first program](Run-the-example.md), and add these dependencies.

```sh
cargo add linqr-sqlite linqr-stream
cargo add tokio --features rt,macros
```

Use this `main`.

<!-- example: wiki_sources -->
```rust
use linqr_sqlite::Sqlite;
use linqr_stream::Feed;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tickets = backlog();
    let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
    let reviews = waiting.count();
    let local = tickets.ask(&reviews)?;

    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Ticket>()?;
    db.insert(&tickets)?;
    let stored = table.ask(&reviews).await?;

    let mut rows = table.query(waiting.test()).order_by(|t| t.id).stream();
    while let Some(ticket) = rows.next().await? {
        println!("Waiting: {}", ticket.id);
    }

    let feed = Feed::replay(tickets);
    let updates = feed.running().ask(&reviews).await?;
    assert_eq!((local, stored), (2, 2));
    assert_eq!(updates, [1, 2]);
    println!("Vec {local}, SQLite {stored}, feed {updates:?}");
    Ok(())
}
```

Running `cargo run` prints `Vec 2, SQLite 2, feed [1, 2]`.

## What if the stream never ends?

An alert can go out as soon as a ticket arrives. Start from
[the first program](Run-the-example.md) and add the stream dependencies.

```sh
cargo add linqr-stream async-stream futures-util
cargo add tokio --features rt,macros
```

Keep `Ticket` and `backlog()`. Replace `main` with the following program.

<!-- example: wiki_live -->
```rust
use async_stream::stream;
use futures_util::TryStreamExt;
use linqr_stream::Feed;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tickets = backlog();
    let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
    let incoming = stream! {
        for ticket in tickets {
            println!("Ticket {} arrives", ticket.id);
            yield ticket;
        }
    };

    let reviews = waiting.count();
    let mut updates = Feed::new(incoming).running().ask(&reviews);
    while let Some(count) = updates.try_next().await? {
        println!("  Count is now {count}");
    }
    Ok(())
}
```

The stream starts when you poll it. Each `yield` waits for the next poll.

```text
Ticket 41 arrives
  Count is now 1
Ticket 42 arrives
Ticket 43 arrives
  Count is now 2
Ticket 44 arrives
```

Ticket 42 already has an owner. Ticket 44 is closed. Neither moves the count.

## Send an alert before the stream ends

To flag unassigned tickets worth at least eight points, remove the
`futures_util::TryStreamExt` import. Replace `let reviews` through the
end of the loop with the next four blocks.

<!-- example: alert_rule -->
```rust
let proposed = Ticket::rule(|t| t.open && t.points >= 8);
```

<!-- example: wiki_alert_query -->
```rust
let urgent = &waiting & &proposed;

let alerts = Feed::new(incoming).query(urgent.test()).select(|t| (t.id, t.points));
```

Supply a handler for each match. This one prints the ticket ID and estimate.

<!-- example: wiki_send_alert -->
```rust
let send_alert = async |(id, points): (i64, i64)| {
    println!("Ticket {id} needs review ({points} points)");
    Ok::<(), linqr_stream::FeedError>(())
};
```

<!-- example: wiki_alerts -->
```rust
alerts.try_for_each(send_alert).await?;
```

Ticket 43 triggers `send_alert((43, 13))` even if 44 is an hour away.
The feed waits for the handler before polling again. To stop after five
alerts, replace the last line with this one.

<!-- example: wiki_five_alerts -->
```rust
alerts.take(5).try_for_each(send_alert).await?;
```

A [console](Build-a-query-language.md) can request the same five rows.

```text
tickets where open = true and assignee is null and points >= 8 select id, points take 5
```

Continue to [Watch the queue](Watch-a-queue.md).
