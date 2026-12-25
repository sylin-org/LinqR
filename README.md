<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/brand/linqr-dark.svg">
    <img src="docs/brand/linqr-light.svg" alt="LinqR" width="320">
  </picture>
</h1>

<p align="center">Ask the same question of a Rust collection or a database. Follow the answer as it changes.</p>

How many open tickets still need an owner?

<!-- example: readme_now -->
```rust
let now = tickets.query(|t| t.open && t.assignee.is_none()).count()?;
// result: 2
```

[From five numbers to a live monitor](docs/wiki/From-five-numbers-to-a-live-monitor.md) · [Run the ticket example](docs/wiki/Run-the-example.md) · [Try SQLite](docs/wiki/Follow-a-count.md) · [Find a recipe](docs/SCENARIOS.md) · [Coming from .NET?](docs/LINQ-COMPARISON.md)

## Which tickets are they?

```sh
cargo add linqr
```

To run against this checkout, [use local paths](docs/COMPATIBILITY.md#using-this-checkout) for all LinqR crates.

Derive `Queryable` on your Rust type. The examples use four tickets in a `Vec<Ticket>`.

<!-- example: ticket -->
```rust
use linqr::prelude::*;

#[derive(Queryable)]
struct Ticket { id: i64, open: bool, assignee: Option<String>, points: i64 }
```

| Ticket | Open | Assignee | Points |
| ---: | :---: | --- | ---: |
| 41 | Yes | None | 3 |
| 42 | Yes | Jo | 8 |
| 43 | Yes | None | 13 |
| 44 | No | None | 21 |

Give the rule a name when the queue and dashboard both need it.

<!-- example: readme_queue -->
```rust
let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
let queue = waiting.on(&tickets).select(|t| t.id).all()?;
// result: [41, 43]
```

Use `waiting.matches(&ticket)?` to check one ticket or `tickets.every(waiting.test())?` to check them all.

How much work is waiting? Save the count and total points as one question.
Ask it across the full queue and again for tickets worth at least eight points.

<!-- example: readme_totals -->
```rust
let workload = waiting.aggregate(|t| (t.count(), t.points.sum()));
let overall = tickets.ask(&workload)?;
let large = Ticket::rule(|t| t.points >= 8);
let visible = tickets.under(&large).ask(&workload)?;
```

`overall` is `(2, 16)`. Only ticket 43 meets the minimum, so `visible` is `(1, 13)`.

[Rank tickets](docs/wiki/Build-a-queue.md) · [Group by owner](docs/SCENARIOS.md#5-how-is-open-work-split-between-owners) · [Count and sum together](docs/SCENARIOS.md#9-count-the-backlog-and-its-points-in-one-result)

## Following a stream

Save the count to read it from SQLite and follow it as tickets change.

<!-- example: readme_database -->
```rust
use linqr_stream::Follow;

let count = waiting.count();
let stored = table.ask(&count).await?;
let mut updates = table.follow(signals).ask(&count);
```

SQLite returns `2`. The stream reads the table on its first poll and again on each signal from your application. It skips unchanged counts.

Jo takes ticket 41. Two unassigned tickets arrived. Only one is still waiting.

| Question | Expression | Answer |
| --- | --- | --- |
| How many arrived? | [`feed.running().ask(&count)`](docs/wiki/Follow-a-count.md#following-arrivals) | `1`, then `2` |
| How many are waiting now? | [`table.follow(signals).ask(&count)`](docs/wiki/Watch-a-queue.md#you-only-know-that-something-changed) | `2`, then `1` |
| Which ticket left? | [`Delta::matching(&waiting, Some(&before), Some(&after))?`](docs/wiki/Watch-a-queue.md) | `Delta::Exited` for 41 |

A [keyed queue](examples/review_queue/examples/follow.rs) reports a swap even when the count stays the same. An edit to a private note advances the revision without notifying listeners who can't see it. A gap in the log requires a fresh, complete answer.

## What if we changed the rule?

Go back to the original four tickets. What if the team reviewed every open ticket worth at least eight points?

<!-- example: readme_proposed -->
```rust
let proposed = Ticket::rule(|t| t.open && t.points >= 8);
let total = tickets.ask(&proposed.count())?;
// result: 2

let joins = tickets.query(proposed.except(&waiting).test()).select(|t| t.id).all()?;
// result: [42]
let leaves = tickets.query(waiting.except(&proposed).test()).select(|t| t.id).all()?;
// result: [41]
```

Both counts are two. Only ticket 43 qualifies under both rules. With `verify`, LinqR can [generate a ticket that separates the rules](docs/wiki/Test-a-rule.md) even when the queue is empty.

## Checking a queue handoff

Keep the original rule. Flag estimates over eight points for review.

<!-- example: readme_trust -->
```rust
let rules = Ticket::policy()
    .must("waiting", "Choose an open ticket without an owner", waiting.test())?
    .warn("large", "Review estimates over eight points", |t| t.points <= 8)?;

let submission = rules.validate(&tickets[2]);
let findings = tickets.audit(&rules)?;
```

Ticket 43 passes with a warning. The audit explains why 42 and 44 fail. Use the required checks to limit a reviewer's access.

<!-- example: readme_checked -->
```rust
let permit = Permit::from(rules.passing());
let question = Ticket::plan().select(|t| t.id).all();
let checked = question.under(&permit)?;
let eligible = tickets.ask(&checked)?;
// result: [41, 43]
```

Which eligible tickets triggered the size warning?

<!-- example: readme_warning -->
```rust
let size = rules.rule("large").expect("declared above");
let review = size.failing().select(|t| t.id).all();
let flagged = tickets.under(&permit).ask(&review)?;
// result: [43]
```

The checked question carries its permit. A source can restrict access further. [Column rules](adapters/linqr-wire/README.md#column-grants-and-veiling) can hide a field or mask its value.

## What can a person or an agent ask?

The console and the JSON tool share the reviewer's permit. With `tickets count` as input, the answer is `Count(2)`.

<!-- example: readme_console -->
```rust
use linqr_codec::Console;
use linqr_wire::{Questions, WireLimits};

let answers = permit.answers(WireLimits::default());
let tool = answers.describe_tool("search_tickets");
let console = Console::new("tickets", &answers)?;
let question = console.parse(input)?;
let answer = tickets.ask(&question)?;
```

`tool` describes the allowed requests. For JSON text or a decoded value, use `answers.json(input)?` in place of `console.parse(input)?`.

A [complete subscription](examples/review_queue/README.md) needs every matching key. With `permit.answers(linqr_wire::AllOrError { max_rows: 100 })`, 101 matches fail the read. A partial snapshot would make a missing ticket look like an exit.

## Can two teams share a feed?

In [Artifact watch](examples/artifact_watch/README.md), the signing team watches for unsigned releases. Storage watches for files over 100 MB. The `router` feature lets both handlers act on the same event.

```text
Received desktop.zip
Storage: desktop.zip is 180 MB
Signing: desktop.zip is unsigned
```

## What do I need?

| Task | Start with |
| --- | --- |
| Query collections, validate rows, audit a batch | [`linqr`](core/linqr/README.md) |
| Run a query on SQLite, PostgreSQL, MongoDB, Parquet, Redb or Qdrant | [Choose a provider](docs/PROVIDERS.md) |
| Follow arrivals, refresh totals or track edits by key | [`linqr-stream`](adapters/linqr-stream/README.md) |
| Accept JSON or operator commands | [`linqr-wire`](adapters/linqr-wire/README.md) and [`linqr-codec`](adapters/linqr-codec/README.md) · [Build a console](docs/wiki/Build-a-query-language.md) |
| Read a new source | [Supply native rows](docs/ADAPTERS.md#supplying-native-rows) |
| Work with a coding assistant | [Install the seven playbooks](docs/AGENT-SKILL.md) |

The core targets Rust 1.89+ and has no runtime dependencies by default. [Adapter requirements vary](docs/COMPATIBILITY.md#choose-dependencies). APIs can change before [1.0](VISION.md#prelude).

Your application owns writes, migrations, pools and transactions. LinqR binds captured values as parameters. Keep closures pure because capture can replay them. Use [`q!`](docs/QUERY.md#capture-a-predicate) for branch-heavy expressions.

Providers refuse unsupported operations. [Inspect the plan](docs/wiki/Inspect-a-query.md) to see where work runs.

[Ticket tour](docs/wiki/Home.md) · [Quicksheet](docs/QUICKSHEET.md) · [Query semantics](docs/QUERY.md) · [API](https://docs.rs/linqr) · [Verification and benchmarks](docs/VERIFICATION.md)

[Architecture](docs/ARCHITECTURE.md) · [Roadmap](docs/ROADMAP.md) · [Security](SECURITY.md) · [Contributing](CONTRIBUTING.md) · [AI disclosure](AI-DECLARATION.md) · [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE)
