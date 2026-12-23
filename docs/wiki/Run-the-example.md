# Run your first query

[The LinqR tour](Home.md) · 1 of 6

You have four tickets in a vector. The support team wants to see which ones
still need an owner. Start with stable Rust and an empty project.

```sh
cargo new ticket-review
cd ticket-review
cargo add linqr
```

## From four tickets to two

Replace `src/main.rs` with this program. `#[derive(Queryable)]` lets you
use the fields of a `Ticket` in a query. A ticket without an owner stores `None`.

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
    let ids = tickets.select(|t| t.id).run()?;
    let open = tickets.query(|t| t.open).run()?;
    let waiting = tickets.query(|t| t.open && t.assignee.is_none()).run()?;

    println!("All tickets: {ids:?}");
    println!("Open: {}", open.len());
    for ticket in waiting {
        println!("Waiting: {}", ticket.id);
    }
    Ok(())
}
```

Run `cargo run`. You should see the queue shrink with each question.

```text
All tickets: [41, 42, 43, 44]
Open: 3
Waiting: 41
Waiting: 43
```

`select` chooses what to return. `query` chooses which tickets qualify.
Ticket 44 is closed. Ticket 42 is open, but Jo already owns it.

## The dashboard needs a count too

Remove the line that defines `waiting`. Replace the `for` loop with this block.

<!-- example: wiki_reuse -->
```rust
let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());

let count = tickets.apply(&waiting).count().run()?;
// result: 2

let queue = tickets.apply(&waiting).run()?;
// result: tickets 41 and 43

println!("{count} tickets need owners");
for ticket in queue {
    println!("Waiting: {}", ticket.id);
}
```

Change the filter to `|t| t.open` and run it again. The dashboard now
says **3** and ticket **42** appears in the queue.

## Is the queue ready for handoff?

At the end of a shift, every open ticket must have an owner. Restore the
original `waiting` filter and add these lines after the loop.

<!-- example: wiki_handoff -->
```rust
let ready = !&waiting;
let handoff = Ticket::policy().must_filter("owner", "Assign an owner", &ready)?;
let findings = tickets.audit(&handoff).run()?;
for (ticket, issues) in &findings {
    println!("Ticket {}: {}", ticket.id, issues[0].description);
}
```

A policy describes what should be true. `!&waiting` means a ticket
should be out of the waiting queue. The audit reports the exceptions.

```text
Ticket 41: Assign an owner
Ticket 43: Assign an owner
```

Ticket 44 has no owner either. It passes because it's closed.

## When does a query run?

`Ticket::filter` saves a rule. `apply` pairs it with a source. `count()`
says you want a number. The first call that reads the tickets is `run()`.
The count and list are two separate executions.

Keep the closure pure. LinqR can call it more than once while recording
the branches of your expression. Put work like logging or sending a
notification in the loop that reads the results.

[Next, choose which tickets come first →](Build-a-queue.md)
