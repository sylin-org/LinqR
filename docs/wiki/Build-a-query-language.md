# Build a query language

[The LinqR tour](Home.md) · 6 of 6

This lesson exposes a text console so operators can run the dashboard count themselves:

```text
tickets where open = true and assignee is null count
```

## Registering an entity

Create a new project and add `linqr`, `linqr-codec`, and `linqr-wire` (if you are working from a local `LinqR` checkout rather than crates.io, use `--path ../LinqR/...` for all three so they share the same revision; see [choosing dependencies](../COMPATIBILITY.md#choose-dependencies)):

```sh
cargo new ticket-console
cd ticket-console
cargo add linqr linqr-codec linqr-wire
```

Copy the [first program](Run-the-example.md) into `src/main.rs`, keeping the prelude, `Ticket`, and `backlog()`. Replace the body of `main` before `Ok(())` with the next two blocks:

<!-- example: wiki_codec -->
```rust
use linqr_codec::Console;
use linqr_wire::{Questions, WireLimits, WireResponse};

let permit = Permit::from(Ticket::rule(|t| t.open));
let limits = WireLimits { default_take: 10, max_take: 50 };
let answers = permit.answers(limits);
let console = Console::new("tickets", &answers)?;
```

The application restricts the console to open tickets. Its field names and spelling suggestions come from the same permitted questions.

## Running the command under a permit

`console.parse` checks the entity, syntax, field uses and limits. A misspelling such as `opne` fails before any read.

<!-- example: wiki_answer -->
```rust
let tickets = backlog();
let input = "tickets where open = true and assignee is null count";
let question = console.parse(input)?;
let answer = tickets.ask(&question)?;
assert_eq!(answer, WireResponse::Count(2));
println!("{answer:?}");
```

If you change the query to `tickets count` (and adjust the assertion to `Count(3)`), the closed ticket still stays hidden. A row filter leaves all columns on matching rows readable; use [column grants](../../adapters/linqr-wire/README.md) to restrict individual fields.

## Inspecting permitted fields for autocomplete

To tell a UI or CLI which fields a caller may filter, sort, or select, generate a JSON schema from the same `Permit`:

<!-- example: wiki_discovery -->
```rust
let tool = answers.describe_tool("tickets");
let schema = &tool["inputSchema"]["x-linqr-entity"];
println!("{}", schema["properties"]["points"]);
```

The schema reports `points` as an integer along with its allowed operations. Call `console.describe()` for CLI help. For JSON text (`&str`) or a `serde_json::Value`, `answers.json(input)?` returns a question you can pass to the same `tickets.ask(&question)?`. Use `console.parse_tokens(&args)?` for a shell argument vector.

## Adding a custom verb

```text
tickets where open = true and assignee is null count watch
```

Here `watch` tells the CLI to print the current answer and keep printing after each update. Replace the body of `main` before `Ok(())` with the two blocks below to read a command from CLI arguments and run it across two snapshots (before and after Jo takes ticket 41):

<!-- example: wiki_cli -->
```rust
use linqr_codec::{Clause, Codec};
use linqr_wire::{Questions, WireLimits};

let permit = Permit::from(Ticket::rule(|t| t.open));
let limits = WireLimits { default_take: 10, max_take: 50 };
let answers = permit.answers(limits);
let codec = Codec::builder()
    .questions("tickets", &[], &answers)
    .clause(Clause::flag("watch").doc("Refresh until stopped"))
    .build()?;
let input = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
```

Decode the command once, reject any unknown trailing flags, and stop after the first snapshot unless `watch` was set:

<!-- example: wiki_watch -->
```rust
let command = codec.decode(&input)?;
command.clauses.reject_unhandled(&["watch"])?;

let tickets = backlog();
let mut edited = backlog();
edited[0].assignee = Some("Jo".into());

let question = answers.compile(&command.query)?;
for snapshot in [&tickets, &edited] {
    let answer = snapshot.ask(&question)?;
    println!("{answer:?}");
    if !command.clauses.has_flag("watch") {
        break;
    }
}
```

Run both commands from the project directory:

```sh
cargo run -- "tickets where open = true and assignee is null count"
cargo run -- "tickets where open = true and assignee is null count watch"
```

The first command prints `Count(2)` and exits; the second prints `Count(2)` followed by `Count(1)`. Changing `count` to `select id` shows which ticket left the queue.

The codec only parses the flag, while your loop decides when to re-run the query. A live console would read snapshots from an event source and pass the caller's current permissions on every run.

[Review queue example](../../examples/review_queue/src/main.rs) · [Codec syntax](../../adapters/linqr-codec/README.md) · [Back to the tour](Home.md)
