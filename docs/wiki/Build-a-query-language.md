# Build a query language

[The LinqR tour](Home.md) · Back to [Test a new rule](Test-a-rule.md)

Give an operator a console and an agent a JSON tool. Both can count the tickets they're allowed to see. The operator types this command.

```text
tickets where open = true and assignee is null count
```

## Registering an entity

Use the same release of `linqr`, `linqr-codec` and `linqr-wire`. For a
local checkout, [use path dependencies](../COMPATIBILITY.md#choose-dependencies)
for all three.

```sh
cargo new ticket-console
cd ticket-console
cargo add linqr linqr-codec linqr-wire
```

Copy the [first program](Run-the-example.md) to `src/main.rs`. In `main`, replace everything before `Ok(())` with the next two blocks.

<!-- example: wiki_codec -->
```rust
use linqr_codec::Console;
use linqr_wire::{Questions, WireLimits, WireResponse};

let permit = Permit::from(Ticket::rule(|t| t.open));
let limits = WireLimits { default_take: 10, max_take: 50 };
let answers = permit.answers(limits);
let console = Console::new("tickets", &answers)?;
```

The permit restricts the console to open tickets. It also determines which fields the console can suggest.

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

The command finds 41 and 43. The permit allows every column on open tickets. Use [column grants](../../adapters/linqr-wire/README.md) to restrict individual fields.

## Inspecting permitted fields for autocomplete

Append this block to describe the agent's tool and check its first request. It asks for the total without a filter.

<!-- example: wiki_discovery -->
```rust
let tool = answers.describe_tool("tickets");
let schema = &tool["inputSchema"]["x-linqr-entity"];
println!("{}", schema["properties"]["points"]);

let all = answers.json(r#"{"terminal":"count"}"#)?;
assert_eq!(tickets.ask(&all)?, WireResponse::Count(3));
```

The answer includes Jo's ticket, 42. The permit still excludes 44. Try
`tickets count` in the console and you'll get the same three.

The tool lists `points` as an integer with its allowed operations.
`answers.json` accepts either `&str` or `serde_json::Value`. For CLI help
use `console.describe()`. Pass shell arguments to `console.parse_tokens(&args)?`.

Check the [request limits](../PROVIDERS.md#json-request-limits) before
building nested filters. All `in` lists in a request share one allowance.

## Adding a custom verb

```text
tickets where open = true and assignee is null count watch
```

Make `watch` print the count again after Jo takes ticket 41. Replace
the body of `main` before `Ok(())` with the next two blocks.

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

`parse` rejects unhandled host clauses. Use `decode` to claim `watch` and reject anything else.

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

Run both commands from the project directory.

```sh
cargo run -- "tickets where open = true and assignee is null count"
cargo run -- "tickets where open = true and assignee is null count watch"
```

The first command prints `Count(2)` and exits. The second prints `Count(2)` followed by `Count(1)`. Changing `count` to `select id` shows which ticket left the queue.

Your loop decides when to run the query again. Rebuild the console and tool when the caller's permissions change.

[Review queue example](../../examples/review_queue/src/main.rs) · [Codec syntax](../../adapters/linqr-codec/README.md) · [Back to the tour](Home.md)
