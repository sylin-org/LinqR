# Give the support team a query language

[The LinqR tour](Home.md) · 6 of 6

Your teammates want to ask the dashboard question themselves. Give them
a command they can type into a support console.

```text
tickets where open = true and assignee is null count
```

## Register one kind of data

From the directory containing your `LinqR` checkout, create a fresh
project. Use the checkout for [all three crates](../COMPATIBILITY.md#choose-dependencies)
so the codec and engine come from the same revision.

```sh
cargo new ticket-console
cd ticket-console
cargo add --path ../LinqR/core/linqr
cargo add --path ../LinqR/adapters/linqr-codec
cargo add --path ../LinqR/adapters/linqr-wire
```

Copy the [first program](Run-the-example.md) into `src/main.rs`. Keep the prelude,
`Ticket` and `backlog()`. Replace the contents of `main` before `Ok(())`
with the first two blocks below.

<!-- example: wiki_codec -->
```rust
use linqr_codec::Codec;
use linqr_wire::{WireLimits, WireResponse};

let codec = Codec::builder().entity::<Ticket>("tickets").build()?;
let input = "tickets where open = true and assignee is null count";
let command = codec.decode(input)?;
```

The codec knows the fields and types of `Ticket`. Try spelling `open` as
`opne` to see the error at the console.

## Answer the question

This console lets the team see open tickets. The application sets that
rule independently of anything the user types.

<!-- example: wiki_answer -->
```rust
let tickets = backlog();
let permit = Permit::from_filter(Ticket::filter(|t| t.open));
let limits = WireLimits { default_take: 10, max_take: 50 };
let answer = command.query.answer_sync(&tickets, Some(&permit), limits)?;
assert_eq!(answer, WireResponse::Count(2));
println!("{answer:?}");
```

Try `tickets count` with the assertion adjusted to `Count(3)`. The team
still can't see the closed ticket. A row filter leaves the columns of
allowed rows available. Use [column grants](../../adapters/linqr-wire/README.md)
if some fields are private.

## How does a tool know what to ask?

Suppose the team wants autocomplete. Which fields should the console
suggest? Add these two lines after the first answer.

<!-- example: wiki_discovery -->
```rust
let schema = linqr_wire::entity_json_schema::<Ticket>(Some(&permit));
println!("{}", schema["properties"]["points"]);
```

The console reports that `points` is an integer. This caller can filter,
sort and select it. A tool can read the same information for every permitted
field. Use `codec.describe()` for the full registered vocabulary, including
custom words. Apply the caller's permissions when building suggestions
and again when executing the query.

## Add a word of your own

```text
tickets where open = true and assignee is null count watch
```

Here `watch` means “answer now and again after each edit.” Replace
the body of `main` before `Ok(())` with the next two blocks. The console reads a command
from the terminal and replays Jo taking ticket 41 using two snapshots.

<!-- example: wiki_cli -->
```rust
use linqr_codec::Codec;
use linqr_wire::WireLimits;

let codec = Codec::builder().entity::<Ticket>("tickets").flag("watch", &[]).build()?;
let input = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
```

Decode the command once. Run it on the first snapshot, then keep going
only if the command includes `watch`.

<!-- example: wiki_watch -->
```rust
let command = codec.decode(&input)?;
command.clauses.reject_unhandled(&["watch"])?;

let permit = Permit::from_filter(Ticket::filter(|t| t.open));
let limits = WireLimits { default_take: 10, max_take: 50 };
let tickets = backlog();
let mut edited = backlog();
edited[0].assignee = Some("Jo".into());

for snapshot in [&tickets, &edited] {
    let answer = command.query.answer_sync(snapshot, Some(&permit), limits)?;
    println!("{answer:?}");
    if !command.clauses.has_flag("watch") {
        break;
    }
}
```

Try both commands from the project directory.

```sh
cargo run -- "tickets where open = true and assignee is null count"
cargo run -- "tickets where open = true and assignee is null count watch"
```

The first command prints `Count(2)` and stops. The second prints `Count(2)`
and then `Count(1)`. Try changing `count` to `select id` to see which ticket
left the queue.

The codec recognizes the flag. Your loop decides when to run the query
again. A live console can read snapshots from an event source and supply
the caller's current permissions on every run.

You started with a Rust expression over four tickets. Now the team can
ask the same question from a prompt.

[Explore the review queue example](../../examples/review_queue/src/main.rs) · [Add more syntax](../../adapters/linqr-codec/README.md) · [Back to the tour](Home.md)
