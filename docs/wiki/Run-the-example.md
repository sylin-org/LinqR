# Run the ticket example

[Home](Home.md) · **Run it** · [Check a rule](Test-a-rule.md) · [Follow the count](Follow-a-count.md)

The [review queue](Home.md) takes one crate and four rows. Start with a
current stable Rust toolchain. No server or async runtime is required.

## Create a project

```sh
cargo new ticket-review
cd ticket-review
```

Add this line under `[dependencies]` in `Cargo.toml`. The revision keeps this
tour reproducible while LinqR:Prelude evolves.

```toml
linqr = { git = "https://github.com/sylin-org/LinqR", rev = "9c9e2b5bf0c9e6cdb6e8bc52c3cbf8571db9a4b3" }
```

Replace `src/main.rs` with the following program. Import the prelude and
derive `Queryable` on the row type. An unassigned ticket stores `None`.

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
    let current = Ticket::filter(|t| t.open && t.assignee.is_none());
    let proposed = Ticket::filter(|t| t.open && t.points >= 8);

    let count = tickets.apply(&current).count().run()?;
    let next = tickets.apply(&proposed).count().run()?;
    println!("Current {count}, proposed {next}");

    let entering = proposed.except(&current);
    let leaving = current.except(&proposed);
    let added = tickets.apply(&entering).select(|t| t.id).all().run()?;
    let removed = tickets.apply(&leaving).select(|t| t.id).all().run()?;
    println!("Entering {added:?}, leaving {removed:?}");

    Ok(())
}
```

Run `cargo run` from the project directory.

```text
Current 2, proposed 2
Entering [42], leaving [41]
```

## When does a query run?

| What you have | What it means |
| --- | --- |
| `Ticket::filter(…)` | A rule independent of a particular collection. Keep closures pure because capture can evaluate them more than once. |
| `tickets.apply(&current)` | The rule bound to these tickets. Use `.query(…)` for an inline closure. |
| `.count()` on that query | A pending request for a number. No rows have been read. |
| `.run()?` | Execute synchronously. In async Rust, `.await?` starts execution when first polled. |
| `.select(…).all().run()?` | Collect just the selected values. Here those values are ticket IDs. |

## Change one character

Change `>= 8` to `> 8`. Predict the two counts and the IDs before you run it again.

<details>
<summary>Check your prediction</summary>

```text
Current 2, proposed 1
Entering [], leaving [41]
```

Ticket 42 sits exactly on the boundary. Ticket 43 still qualifies under both
rules. Ticket 41 still leaves.

</details>

Restore `>= 8` before continuing. Each lesson starts with this original program.

**Next** · [Build a queue](Build-a-queue.md) · [Check a rule without data](Test-a-rule.md) · [Use SQLite and a feed](Follow-a-count.md)
