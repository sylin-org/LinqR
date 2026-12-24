# Run your first query

[The LinqR tour](Home.md) · 1 of 6

Two open tickets need owners. Put their count on a dashboard and their
IDs in a queue. Start a project on stable Rust.

```sh
cargo new ticket-review
cd ticket-review
cargo add linqr
```

## Querying the four tickets

Replace `src/main.rs` with this program. `Queryable` makes the fields
available to LinqR. An unassigned ticket has `assignee: None`.

<!-- example: wiki_program -->
```rust
use linqr::prelude::*;

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    assignee: Option<String>,
    points: i64,
}

fn backlog() -> Vec<Ticket> {
    vec![
        Ticket { id: 41, open: true,  assignee: None,              points: 3 },
        Ticket { id: 42, open: true,  assignee: Some("Jo".into()), points: 8 },
        Ticket { id: 43, open: true,  assignee: None,              points: 13 },
        Ticket { id: 44, open: false, assignee: None,              points: 21 },
    ]
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tickets = backlog();
    let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
    let count = waiting.count();
    let ids = waiting.select(|t| t.id).all();

    println!("Waiting: {}", tickets.ask(&count)?);
    println!("Queue: {:?}", tickets.ask(&ids)?);
    Ok(())
}
```

Run `cargo run`.

```text
Waiting: 2
Queue: [41, 43]
```

## Reusing the rule for a count and a list

`waiting` decides which rows qualify. `count` and `ids` save two questions.
Each `ask` reads the vector. To try a handoff, insert these lines before `Ok(())`.

<!-- example: wiki_reuse -->
```rust
let mut edited = backlog();
edited[0].assignee = Some("Jo".into());
assert_eq!(edited.ask(&count)?, 1);
assert_eq!(edited.ask(&ids)?, [43]);
```

Only ticket 43 still needs an owner. The original `tickets` vector hasn't changed.

## Is the queue ready for handoff?

At shift change, every open ticket needs an owner. Add an audit of the
original tickets before `Ok(())`.

<!-- example: wiki_handoff -->
```rust
let ready = !&waiting;
let handoff = Ticket::policy().must("owner", "Assign an owner", ready.test())?;
let findings = tickets.audit(&handoff)?;
for (ticket, issues) in &findings {
    println!("Ticket {}: {}", ticket.id, issues[0].description);
}
```

`!&waiting` passes when a ticket has an owner or is closed. The audit
reports each failure.

```text
Ticket 41: Assign an owner
Ticket 43: Assign an owner
```

Ticket 44 also has no owner. It passes because it's closed.

## When a query executes

For a one-off answer, `tickets.query(|t| t.open).count()?` counts all
three open tickets immediately. To reuse just the rule, start with
`waiting.on(&tickets)` and add `.all()?` to collect the matching tickets.

Keep query closures pure. LinqR can replay them while recording branches.
Log results in the code that reads them.

[Next lesson: Build a queue](Build-a-queue.md)
