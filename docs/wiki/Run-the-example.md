# Run your first query

[The LinqR tour](Home.md)

The dashboard needs a count of open tickets without owners. The team needs
their IDs. You can use the same rule for both. Start a project on stable Rust.

```sh
cargo new ticket-review
cd ticket-review
cargo add linqr
```

## Querying the four tickets

If you are using this checkout, [point Cargo at the local crates](../COMPATIBILITY.md#using-this-checkout).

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

    println!("Waiting: {}", waiting.on(&tickets).count()?);
    println!("Queue: {:?}", waiting.on(&tickets).select(|t| t.id).all()?);
    Ok(())
}
```

Run `cargo run`.

```text
Waiting: 2
Queue: [41, 43]
```

`waiting` is a named rule. Use `waiting.matches(&tickets[0])?`
to check ticket 41 alone, or `tickets.every(waiting.test())?` to ask about all four.
The first returns `true` and the second returns `false`.

## Reusing the rule for a count and a list

What changes when Jo takes ticket 41? Ask both questions
before and after the handoff. Insert these lines before `Ok(())`.

<!-- example: wiki_reuse -->
```rust
let count = waiting.count();
let ids = waiting.select(|t| t.id).all();
assert_eq!(tickets.ask(&count)?, 2);
assert_eq!(tickets.ask(&ids)?, [41, 43]);

let mut edited = backlog();
edited[0].assignee = Some("Jo".into());
assert_eq!(edited.ask(&count)?, 1);
assert_eq!(edited.ask(&ids)?, [43]);
```

Only ticket 43 still needs an owner. The original `tickets` vector hasn't changed.

## Is the queue ready for handoff?

At shift change, every open ticket needs an owner. Use the `waiting` rule
from the previous block to audit the original tickets before `Ok(())`.

<!-- example: wiki_handoff -->
```rust
let ready = !&waiting;
let handoff = Policy::<Ticket>::new().must("owner", "Assign an owner", ready.test())?;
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
three open tickets immediately. To reuse a rule, start with
`waiting.on(&tickets)` and add `.all()?` to collect the matching tickets.

Keep query closures pure. LinqR can replay them while recording branches.
Log results in the code that reads them.

Continue to [Build a queue](Build-a-queue.md).
