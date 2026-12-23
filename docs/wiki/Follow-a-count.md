# What if the tickets live somewhere else?

[The LinqR tour](Home.md) · 3 of 6

The dashboard counts open tickets without an owner. You want to check
that number against a database and follow new tickets as they arrive.

## Save the question

A filter says which tickets belong. Add `count()` to save **what you
want back** as well.

<!-- example: wiki_question -->
```rust
let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());
let reviews = waiting.clone().count();
```

`count()` takes ownership of the filter. Cloning it keeps `waiting`
available for the list. Neither line reads a ticket.

## Ask a vector and a table

<!-- example: wiki_ask -->
```rust
let local = tickets.ask(&reviews).run()?;
let stored = table.ask(&reviews).await?;
```

Both return **2**. SQLite counts the matches inside the database.
[Inspect the query](Inspect-a-query.md) to see what SQLite receives.

## Show each ticket as it arrives

The queue can display the first match while the database is still
returning rows. Order by ID so ticket 41 appears before ticket 43.

<!-- example: wiki_cursor -->
```rust
let mut rows = table.apply(&waiting).order_by(|t| t.id).rows();
while let Some(ticket) = rows.next().await? {
    println!("Waiting: {}", ticket.id);
}
```

For a paged interface, [pull a batch of rows](../SCENARIOS.md#8-pull-the-next-page-when-the-caller-asks)
when the reader asks for more.

## Follow new tickets

`Feed::replay` sends the original four tickets through the query one at
a time. Start with an empty feed and ask for each change to the count.

<!-- example: wiki_replay -->
```rust
let feed = Feed::replay(tickets);
let updates = feed.changes(&reviews).await?;
```

Ticket 41 makes the answer **1**. Ticket 42 already has an owner.
Ticket 43 makes the answer **2**. Ticket 44 is closed. You get `[1, 2]`.

## Run all three together

Keep the prelude, `Ticket` and `backlog()` from [the first program](Run-the-example.md).
Add the adapters and a runtime.

```sh
cargo add linqr-sqlite linqr-stream
cargo add tokio --features rt,macros
```

Replace the original `main` function with this block.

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

Run `cargo run`. The final line reads `Vec 2, SQLite 2, feed [1, 2]`.

## What if the stream never ends?

Awaiting the whole replay works because it ends. For an ongoing stream,
add `futures-util` and replace the replay and the lines that use `updates`
with this loop. Supply your own `incoming` stream of tickets.

<!-- example: wiki_live -->
```rust
use futures_util::TryStreamExt;

let mut updates = Feed::new(incoming).changes(&reviews);
while let Some(count) = updates.try_next().await? {
    println!("Arrivals needing review: {count}");
}
```

What happens to that number when someone picks up a ticket?

[Next, follow an edit →](Watch-a-queue.md)
