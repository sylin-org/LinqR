# Follow the count

[The LinqR tour](Home.md) · 3 of 6

This lesson runs the same unassigned-ticket count against a `Vec`, an in-memory SQLite table, and an arrival stream.

## Saving a question

A filter decides which tickets match. Calling `count()` on it fixes the result shape as well:

<!-- example: wiki_question -->
```rust
let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());
let reviews = waiting.clone().count();
```

`count()` takes ownership of the filter, so cloning keeps `waiting` around for row queries. Neither line reads any data.

## Querying a vector and a table

<!-- example: wiki_ask -->
```rust
let local = tickets.ask(&reviews).run()?;
// result: 2

let stored = table.ask(&reviews).await?;
// result: 2
```

SQLite computes the count inside the database and returns one integer. See [Inspect a query](Inspect-a-query.md) to check the plan SQLite receives.

## Streaming rows with a cursor

Calling `rows()` lets you read matches as the database yields them rather than buffering the full list. Ordering by `id` ensures ticket 41 arrives before ticket 43:

<!-- example: wiki_cursor -->
```rust
let mut rows = table.apply(&waiting).order_by(|t| t.id).rows();
while let Some(ticket) = rows.next().await? {
    println!("Waiting: {}", ticket.id);
}
```

For paged UIs, you can [pull rows in batches](../SCENARIOS.md#8-pull-the-next-page-when-the-caller-asks).

## Following arrivals

`Feed::replay` sends the four tickets through the query one at a time, and awaiting `changes` collects each distinct value the count moves through:

<!-- example: wiki_replay -->
```rust
let feed = Feed::replay(tickets);
let updates = feed.changes(&reviews).await?;
// result: [1, 2]
```

Ticket 41 moves the count to 1, ticket 42 is already assigned, ticket 43 moves the count to 2, and ticket 44 is closed.

## Running all three together

Keep the prelude, `Ticket`, and `backlog()` from [the first program](Run-the-example.md), and add the SQLite adapter, stream adapter, and Tokio:

```sh
cargo add linqr-sqlite linqr-stream
cargo add tokio --features rt,macros
```

Replace `main` with:

<!-- example: wiki_sources -->
```rust
use linqr_sqlite::Sqlite;
use linqr_stream::Feed;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tickets = backlog();
    let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());
    let reviews = waiting.clone().count();
    let local = tickets.ask(&reviews).run()?;

    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Ticket>()?;
    db.insert(&tickets)?;
    let stored = table.ask(&reviews).await?;

    let mut rows = table.apply(&waiting).order_by(|t| t.id).rows();
    while let Some(ticket) = rows.next().await? {
        println!("Waiting: {}", ticket.id);
    }

    let feed = Feed::replay(tickets);
    let updates = feed.changes(&reviews).await?;
    assert_eq!((local, stored), (2, 2));
    assert_eq!(updates, [1, 2]);
    println!("Vec {local}, SQLite {stored}, feed {updates:?}");
    Ok(())
}
```

Running `cargo run` prints `Vec 2, SQLite 2, feed [1, 2]`.

## What if the stream never ends?

To react to each change as it happens, wrap any async stream in `Feed::new`. This example replays the four tickets from the [README](../../README.md#following-a-stream) using `async-stream`.

Starting from [the first program](Run-the-example.md), add the stream dependencies:

```sh
cargo add linqr-stream async-stream futures-util
cargo add tokio --features rt,macros
```

Keep the prelude, `Ticket`, and `backlog()`, and replace `main` with:

<!-- example: wiki_live -->
```rust
use async_stream::stream;
use futures_util::TryStreamExt;
use linqr_stream::Feed;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tickets = backlog();
    let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());
    let incoming = stream! {
        for ticket in tickets {
            println!("Ticket {} arrives", ticket.id);
            yield ticket;
        }
    };

    let reviews = waiting.count();
    let mut updates = Feed::new(incoming).changes(&reviews);
    while let Some(count) = updates.try_next().await? {
        println!("  Count is now {count}");
    }
    Ok(())
}
```

Running `cargo run` prints four arrivals and two count updates. Swapping `incoming` for a live stream keeps the same loop running indefinitely.

Next: [Watch the queue](Watch-a-queue.md)
