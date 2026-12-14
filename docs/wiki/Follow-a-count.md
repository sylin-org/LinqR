# How many tickets need review right now?

[Home](Home.md) · [Run the example](Run-the-example.md) · [Check a rule](Test-a-rule.md) · [Build a queue](Build-a-queue.md) · **Follow the count** · [Inspect a query](Inspect-a-query.md)

The team adopts the eight-point rule. You want to test the dashboard count
locally, ask a database and follow new arrivals. Save the complete question
before choosing where to run it.

## Try three sources

Keep the import, `Ticket` and `backlog()` from [the ticket project](Run-the-example.md).
Add these entries under `[dependencies]` alongside `linqr`.

```toml
linqr-sqlite = { git = "https://github.com/sylin-org/LinqR", rev = "feaf8582d76a6eaf255c4fea19c1d9ad5e97d173" }
linqr-stream = { git = "https://github.com/sylin-org/LinqR", rev = "feaf8582d76a6eaf255c4fea19c1d9ad5e97d173" }
tokio = { version = "1", features = ["rt", "macros"] }
```

Replace the original `main` function with this block. The SQLite database
exists only for this run. The feed replays the four tickets in order.

<!-- example: wiki_sources -->
```rust
use linqr_sqlite::Sqlite;
use linqr_stream::Feed;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tickets = backlog();
    let proposed = Ticket::filter(|t| t.open && t.points >= 8);
    let reviews = proposed.count();
    let local = tickets.ask(&reviews).run()?;

    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Ticket>()?;
    db.insert(&tickets)?;
    let stored = table.ask(&reviews).await?;

    let feed = Feed::replay(tickets);
    let updates = feed.changes(&reviews).await?;
    assert_eq!((local, stored), (2, 2));
    assert_eq!(updates, [1, 2]);
    println!("Vec {local}, SQLite {stored}, feed {updates:?}");
    Ok(())
}
```

Run `cargo run`. You should see `Vec 2, SQLite 2, feed [1, 2]`.

## What did we reuse?

- **The rule** `proposed` says which tickets qualify.
- **The question** `reviews` adds what to return. Calling `count()` on the
  detached rule consumes it and produces a reusable question.
- **Each run** borrows that question. The vector counts locally. SQLite
  computes the count in the database and returns one number.
- **The subscription** starts empty and updates its answer as tickets arrive.

| Arrival | Effect on the feed |
| --- | --- |
| 41 · open, 3 points | No qualifying ticket yet |
| 42 · open, 8 points | Emit `1` |
| 43 · open, 13 points | Emit `2` |
| 44 · closed, 21 points | The count stays at two |

The feed counts qualifying arrivals. It knows nothing about edits to rows
already in the database. To refresh a database answer on a signal, use
[`watch_on`](../SCENARIOS.md#19-render-a-total-and-follow-updates).
Collecting every update works here because the replay ends. Read a live
subscription one update at a time with `try_next().await?`.

## Change the threshold

Change `>= 8` to `>= 13` in the rule. Predict all three answers and
update the two assertions before running again.

<details>
<summary>Check your prediction</summary>

Only ticket 43 qualifies. The result is `Vec 1, SQLite 1, feed [1]`.

</details>

**Next:** [Inspect a query](Inspect-a-query.md) · Reference: [Choose another source](../PROVIDERS.md) · [Follow filesystem changes](../SCENARIOS.md#16-which-rust-files-change)
