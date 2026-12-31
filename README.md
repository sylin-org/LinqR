<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/brand/linqr-dark.svg">
    <img src="docs/brand/linqr-light.svg" alt="LinqR" width="320">
  </picture>
</h1>

<p align="center">Use the same Rust query on a vector and a database. Follow the result as the data changes.</p>

## How many open tickets still need an owner?

<!-- example: readme_now -->
```rust
let now = tickets.query(|t| t.open && t.assignee.is_none()).count()?;
// result: 2
```

Tickets 41 and 43 are open and unassigned. To try the query, add LinqR to your project.

```sh
cargo add linqr
```

The examples use a `Vec<Ticket>`. Derive `Queryable` to make the fields available in queries.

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

[Run the complete example](docs/wiki/Run-the-example.md) · [Use local paths](docs/COMPATIBILITY.md#using-this-checkout) · [Coming from .NET?](docs/LINQ-COMPARISON.md)

### Which tickets should we pick up first?

Save the filter as a `Rule` and put the smallest estimate first. The ticket ID breaks ties.

<!-- example: readme_queue -->
```rust
let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
let queue = waiting.on(&tickets).order_by(|t| (t.points, t.id)).select(|t| t.id).all()?;
// result: [41, 43]
```

Use `waiting.matches(&ticket)?` to check a single ticket. The dashboard needs both the ticket count and the total estimate. Save them as one question with `aggregate`. Each call to `ask` reads the current rows.

<!-- example: readme_totals -->
```rust
let workload = waiting.aggregate(|t| (t.count(), t.points.sum()));
let overall = tickets.ask(&workload)?;
let large = Ticket::rule(|t| t.points >= 8);
let visible = tickets.under(&large).ask(&workload)?;
```

The two waiting tickets add up to 16 points. With an eight-point minimum, only 43 qualifies, so `visible` is `(1, 13)`.

### How is the open work split?

<!-- example: readme_groups -->
```rust
let by_owner = tickets.query(|t| t.open)
    .group_by(|t| t.assignee)
    .select(|g| (g.key(), g.points.sum()))
    .all()?;
```

Jo has 8 points. The remaining 16 have no owner. The filter excludes ticket 44 because it’s closed.

If you need named fields in the result, [derive `Projection` on a struct](docs/QUERY.md#project-and-reuse-rows). You can also ask a saved plan which fields it copied and which it calculated.

### Run the same query on SQLite

Add [`linqr-sqlite`](adapters/linqr-sqlite/README.md) and put the four tickets in an in-memory database. The worker runs the query when you await the result.

<!-- example: readme_database -->
```rust
use linqr_sqlite::Sqlite;

let db = Sqlite::in_memory()?;
let table = db.create_table::<Ticket>()?;
db.insert(&tickets)?;

let count = waiting.count();
let stored = table.ask(&count).await?;
assert_eq!(stored, now);
assert_eq!(table.ask(&workload).await?, overall);
```

For synchronous calls, use `db.blocking()` before creating the table and drop the two `.await`s. The core has no runtime dependencies by default. [Check the Rust and runtime requirements for your adapter](docs/PROVIDERS.md#choose-an-adapter).

### What if the database can’t run part of the query?

By default, a `Dataset` returns an error if the provider can’t run the query. To let Rust finish part of it, [set a candidate limit](docs/PROVIDERS.md#bounded-local-completion) with `table.locally(3)`.

For example, SQLite can select the three open tickets and let Rust match the assignee against `J?`. Only Jo matches, so the result is `[42]`. A fourth candidate would cause an error even if it didn’t match. The store must always enforce mandatory row restrictions before sending any rows.

### What if we changed the rule?

Suppose we review every open ticket worth at least eight points. Would the queue change?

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

Both counts are two. Ticket 42 replaces 41, and 43 stays on the list.

Keep closures pure because capture can replay them. LinqR binds captured values as parameters. Use [`q!`](docs/QUERY.md#capture-a-predicate) for branch-heavy expressions.

[Find a recipe](docs/SCENARIOS.md) · [Choose a provider](docs/PROVIDERS.md) · [Inspect a query](docs/wiki/Inspect-a-query.md) · [Supply native rows](docs/ADAPTERS.md#supplying-native-rows)

## Follow the queue as it changes

Give [`linqr-stream`](adapters/linqr-stream/README.md) a stream of signals from your application. The first poll reads the count. Each signal refreshes it.

<!-- example: readme_follow -->
```rust
use linqr_stream::Follow;

let mut updates = table.follow(signals).ask(&count);
```

Jo takes ticket 41. The count falls from two to one. If Jo switches to 43, the count stays at one and the stream skips that update.

| What do you need to know? | Use |
| --- | --- |
| How many matching tickets arrived? | [`feed.running().ask(&count)`](docs/wiki/Follow-a-count.md#following-arrivals) |
| Which tickets entered or left, even if the count stayed the same? | [Follow a queue by key](examples/review_queue/examples/follow.rs) |
| Which log files changed? | Filter `fs.files(root)` and call `.changes()` with [`linqr-fs`](adapters/linqr-fs/README.md) |
| Can two teams watch the same release feed? | [Route file events to both teams](examples/artifact_watch/README.md) |

In `artifact_watch`, one HTTP stream feeds both handlers. When a large unsigned file arrives, both teams see it.

```text
Received desktop.zip
Storage: desktop.zip is 180 MB
Signing: desktop.zip is unsigned
```

### Keep the last 100 observations

Append a fresh snapshot whenever the application samples the queue. A ticket can appear more than once. The log keeps the last 100 **rows** in insertion order, even across batches.

<!-- example: readme_history -->
```rust
use linqr_sqlite::{HistoryRetention::MaxRows, HistorySchemaPolicy::AdditiveNullable};

let history = db.open_history_with_policy::<Ticket>("samples", MaxRows(100), AdditiveNullable)?;
history.append(&tickets)?;
let waiting_samples = history.table().ask(&count).await?;
```

This first sample has two waiting tickets. If you add a trailing `Option<String>` to `Ticket`, older rows read it as `None`. [SQLite history](adapters/linqr-sqlite/README.md#add-optional-fields-to-an-existing-log) adds nullable fields and trims old rows atomically. Both `open_history` and `open_history_readonly` require an exact match on reopen.

[From five numbers to a live monitor](docs/wiki/From-five-numbers-to-a-live-monitor.md) walks through arrivals, file changes and a live SQLite count.

## Let other people query the queue

Suppose a reviewer can see open tickets but only needs their IDs and estimates. Use a `Permit` to limit the rows, a `Guard` to control how the reviewer can use each column, and a `Veil` to mask sensitive values in the answer.

| Task | Start here |
| --- | --- |
| Accept JSON requests or describe an MCP tool | [`linqr-wire`](adapters/linqr-wire/README.md) derives JSON schemas from the caller’s allowed operations. |
| Accept shell commands | [`linqr-codec`](adapters/linqr-codec/README.md) parses a shell grammar under the same limits. |
| Check whether a rule change could drop a ticket | Enable [`verify`](docs/wiki/Test-a-rule.md) for implication proofs and counterexamples. |
| Combine results from multiple sources | Each source applies its own restrictions. Pass complete results to [`PreparedAnswer::merge`](adapters/linqr-wire/README.md#combining-partial-answers) before applying global pagination. |
| Track execution time and row counts | Attach [`linqr-tracing`](adapters/linqr-tracing/README.md) through `.observe(monitor)`. |

[How S² queries live systems](docs/wiki/Case-study-S2.md) shows what subscribers see when only a hidden field changes.

### Checking a queue handoff

<details>
<summary>Try a reviewer’s checks, console and JSON tool on the four tickets</summary>

Require an open, unassigned ticket. Flag estimates over eight points for review.

<!-- example: readme_trust -->
```rust
let rules = Policy::<Ticket>::new()
    .must("waiting", "Choose an open ticket without an owner", waiting.test())?
    .warn("large", "Review estimates over eight points", |t| t.points <= 8)?;

let submission = rules.validate(&tickets[2]);
let findings = tickets.audit(&rules)?;
```

Ticket 43 passes with a warning. Tickets 42 and 44 fail the required check. Use that check to limit the reviewer’s queue.

<!-- example: readme_checked -->
```rust
let permit = Permit::from(rules.passing());
let question = Ticket::plan().select(|t| t.id).all();
let checked = question.under(&permit)?;
let eligible = tickets.ask(&checked)?;
// result: [41, 43]
```

Which eligible ticket triggered the warning?

<!-- example: readme_warning -->
```rust
let size = rules.rule("large").expect("declared above");
let review = size.failing().select(|t| t.id).all();
let flagged = tickets.under(&permit).ask(&review)?;
// result: [43]
```

With `tickets count` as input, the console returns `Count(2)`. The JSON tool shares the same permit.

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

Use `answers.json(input)?` for JSON text or a decoded value. For a [complete subscription](examples/review_queue/README.md), `permit.answers(linqr_wire::AllOrError { max_rows: 100 })` fails at 101 matches. A partial list could make a missing ticket look like an exit.

</details>

---

[Ticket tour](https://github.com/sylin-org/LinqR/wiki) · [Quicksheet](docs/QUICKSHEET.md) · [Query semantics](docs/QUERY.md) · [API](https://docs.rs/linqr) · [Verification and benchmarks](docs/VERIFICATION.md)

[Agent playbooks](docs/AGENT-SKILL.md) · [Architecture](docs/ARCHITECTURE.md) · [Roadmap](docs/ROADMAP.md) · [Security](SECURITY.md) · [Contributing](CONTRIBUTING.md) · [AI disclosure](AI-DECLARATION.md) · [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE)
