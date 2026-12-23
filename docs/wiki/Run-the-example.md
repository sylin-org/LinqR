# Run your first query

[The LinqR tour](Home.md) · 1 of 6

This lesson starts with four tickets in a `Vec` and finds the ones that still need an owner. Create a new project on stable Rust and add `linqr`:

```sh
cargo new ticket-review
cd ticket-review
cargo add linqr
```

## Querying the four tickets

Replace `src/main.rs` with the program below. `#[derive(Queryable)]` exposes the fields of `Ticket` to LinqR queries; unassigned tickets store `None`.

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

Run `cargo run`:

```text
All tickets: [41, 42, 43, 44]
Open: 3
Waiting: 41
Waiting: 43
```

`select` chooses what to return from each row, and `query` filters which rows match. Ticket 44 is closed, and ticket 42 is already assigned to Jo.

## Reusing the filter for a count and a list

Remove the line that defines `waiting` and replace the `for` loop with the block below:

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

If you change the filter to `|t| t.open` and run again, the count becomes 3 and ticket 42 appears in the queue.

## Is the queue ready for handoff?

At shift change, every open ticket needs an owner. Restore the original `waiting` filter and add an audit after the loop:

<!-- example: wiki_handoff -->
```rust
let ready = !&waiting;
let handoff = Ticket::policy().must_filter("owner", "Assign an owner", &ready)?;
let findings = tickets.audit(&handoff).run()?;
for (ticket, issues) in &findings {
    println!("Ticket {}: {}", ticket.id, issues[0].description);
}
```

A policy states what should hold for every row. Here `!&waiting` requires tickets to be outside the waiting queue, and `audit` returns the rows that fail:

```text
Ticket 41: Assign an owner
Ticket 43: Assign an owner
```

Ticket 44 also has no owner, so it passes only because it is closed.

## When a query executes

`Ticket::filter` builds a filter, `apply` attaches it to a source, and `count()` selects the return shape. Nothing reads `tickets` until `run()` is called, so the count and the list above run as two separate scans.

Keep filter and projection closures pure. LinqR may invoke a closure more than once while recording its branches, so logging, metrics, or side effects belong in the code that consumes the results.

Next: [Build a queue](Build-a-queue.md)
