<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/brand/linqr-dark.svg">
    <img src="docs/brand/linqr-light.svg" alt="LinqR" width="320">
  </picture>
</h1>

<p align="center">Write typed Rust queries once and run them over collections, databases, streams, and consoles.</p>

Count the open tickets that have no owner:

<!-- example: readme_count -->
```rust
let count = tickets.query(|t| t.open && t.assignee.is_none()).count()?;
```

```sh
cargo add linqr
```

[Run your first query](docs/wiki/Run-the-example.md) · [Take the tour](docs/wiki/Home.md) · [Coming from .NET?](docs/LINQ-COMPARISON.md)

### For experienced engineers: LinqR in 30 seconds

- Not an ORM: your application owns writes, migrations, pools, and transactions (`sqlx`, `rusqlite`, `mongodb`, etc.). LinqR captures typed read queries, policies, and mandatory tenant/column guards as IR, compiles them to native SQL or pipelines, and refuses unsupported shapes instead of silently pulling rows to the client.
- How plain closures work (and when to use `q!`): `#[derive(Queryable)]` generates a proxy struct whose fields are typed `Val<T>` handles. Rust checks field names and types at compile time; LinqR traces pure closure branches into a logical plan and binds captured values as parameters. For branch-heavy predicates or single-pass compile-time AST capture, use `q!(|t| ...)`.
- Footprint and maturity: `linqr` `0.2.0` (pre-1.0 [LinqR:Prelude](VISION.md#prelude), Rust `1.89+`) has zero runtime dependencies with default features (`linqr-macros` only).

Jump straight to: [Architecture](docs/ARCHITECTURE.md) · [Providers & conformance matrix](docs/PROVIDERS.md) · [Query reference](docs/QUERY.md) · [Operator quicksheet](docs/QUICKSHEET.md) · [Verification & benchmarks](docs/VERIFICATION.md) · [Security boundaries](SECURITY.md)

| Workload | Primitive | Crate |
| --- | --- | --- |
| In-memory collections, policies, guards, rule diffs, `Router` | `query`, `Rule`, `Policy`, `Permit`, `verify`, `Router` | `linqr` |
| SQLite, PostgreSQL (`sqlx` + `pgvector`), MongoDB, Parquet, Redb, Qdrant | `Table` / `Collection` / `Dataset`, [`locally`](docs/PROVIDERS.md#joining-different-sources) | `linqr-sqlite`, `linqr-sqlx`, `linqr-mongodb`, `linqr-parquet`, `linqr-redb`, `linqr-qdrant` |
| Append-only arrival streams & running counts | `Feed::new`, `.rows()`, `.running().ask(&q)` | `linqr-stream` |
| Signal-driven refresh & keyed snapshot diffs | `follow(signals)`, `changes(capacity)?`, `KeyedView::follow` | `linqr-stream` |
| Ordered change data capture (CDC) | [`view.advance(revision, edits)?`](docs/wiki/Watch-a-queue.md#following-a-versioned-change-log) | `linqr-stream`, optionally `linqr` with `router` for many listeners |
| Guarded JSON / MCP / operator text consoles | `Questions`, `Console` | `linqr-wire`, `linqr-codec` |

---

The walkthrough below introduces each piece using four tickets: from a `Vec`, to [a database](#querying-a-database), to [a stream](#following-a-stream), to rule diffs and a text console.

## Querying a collection

Derive `Queryable` on `Ticket` so LinqR can inspect its fields:

<!-- example: ticket -->
```rust
use linqr::prelude::*;

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    assignee: Option<String>,
    points: i64,
}
```

Suppose `tickets` is a `Vec<Ticket>` with four rows (a dash marks `assignee: None`):

| Ticket | Open | Assignee | Points |
| ---: | :---: | --- | ---: |
| 41 | Yes | — | 3 |
| 42 | Yes | Jo | 8 |
| 43 | Yes | — | 13 |
| 44 | No | — | 21 |

Use `select` to choose a field from each row and `all()?` to collect the values into a vector.

<!-- example: readme_ids -->
```rust
let ids = tickets.select(|t| t.id).all()?;
// result: [41, 42, 43, 44]
```

If you have used .NET LINQ, `select` works the same way.

## Filtering tickets

Pass a closure to `query` to filter rows:

<!-- example: readme_open -->
```rust
let open = tickets.query(|t| t.open).all()?;
// result: tickets 41, 42 and 43
```

Combine conditions with standard Rust operators to find open tickets with no owner:

<!-- example: readme_waiting -->
```rust
let waiting = tickets.query(|t| t.open && t.assignee.is_none()).all()?;
// result: tickets 41 and 43
```

## Reusing a rule

A dashboard needs a count. A support queue needs the tickets. Name the condition once and ask for each answer separately.

<!-- example: readme_rule -->
```rust
let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());

let count = waiting.on(&tickets).count()?;
// result: 2

let queue = waiting.on(&tickets).all()?;
// result: tickets 41 and 43
```

At shift change, the same rule can [check whether any tickets still need an owner](docs/wiki/Run-the-example.md#is-the-queue-ready-for-handoff).

## Checking a queue handoff

A ticket must still be waiting to enter the handoff queue. A large estimate
deserves a second look. Give each condition a code so the team can act on it.

<!-- example: readme_trust -->
```rust
let rules = Ticket::policy()
    .must("waiting", "Choose an open ticket without an owner", waiting.test())?
    .warn("large", "Review estimates over eight points", |t| t.points <= 8)?;

let submission = rules.validate(&tickets[2]);
let findings = tickets.audit(&rules)?;
```

Ticket 43 passes validation with 13 points. The audit flags its size and
explains why tickets 42 and 44 fail the handoff rule.

Suppose the handoff dashboard may read only eligible tickets. Check its
question once before opening the source. The checked question carries the
row restriction into execution.

<!-- example: readme_checked -->
```rust
let permit = Permit::from(rules.passing());
let question = Ticket::plan().select(|t| t.id).all();
let checked = question.under(&permit)?;
let eligible = tickets.ask(&checked)?;
// result: [41, 43]
```

To show only **eligible tickets with a size warning**, borrow the condition
by its code. A policy rule names what passes, so its complement finds the
tickets that triggered the warning.

<!-- example: readme_warning -->
```rust
let size = rules.rule("large").expect("declared above");
let review = size.failing().select(|t| t.id).all();
let flagged = tickets.under(&permit).ask(&review)?;
// result: [43]
```

For column restrictions, [bind a guard to the permit](docs/QUERY.md#domain-rules-permit-guards-and-standing-query-routing).
Execution also enforces any narrower restrictions on the source.

## Querying a database

If the tickets live in a database table (see [SQLite](adapters/linqr-sqlite/README.md) or [PostgreSQL via SQLx](adapters/linqr-sqlx/README.md) for table setup), use the same rule and `.await` the result.

<!-- example: readme_database -->
```rust
let count = waiting.on(&table).count().await?;
// result: 2
```

The database runs the count server-side and returns a single integer.

Use `rows()` for incremental reads. A database cursor skips extra counting work by default. Request `with_total().rows()` when you need a percentage.

<!-- example: readme_rows -->
```rust
let mut rows = waiting.on(&table).rows();
while let Some(ticket) = rows.next().await? {
    println!("Ticket {} needs an owner", ticket.id);
}
```

## Following a stream

You can run the same rule over an async stream of arrivals, built here with `stream!` from `async-stream` ([complete example](docs/wiki/Follow-a-count.md#what-if-the-stream-never-ends)):

<!-- example: readme_incoming -->
```rust
use async_stream::stream;

let incoming = stream! {
    for ticket in tickets {
        println!("Ticket {} arrives", ticket.id);
        yield ticket;
    }
};
```

The stream is lazy: nothing runs until a consumer polls it, and each `yield` pauses until the next item is requested.

Wrapping it in a [`linqr-stream`](adapters/linqr-stream/README.md) `Feed` lets you subscribe to changes in a count. Each `try_next()` resolves only when the count moves:

<!-- example: readme_feed -->
```rust
use futures_util::TryStreamExt;
use linqr_stream::Feed;

let reviews = waiting.count();
let mut updates = Feed::new(incoming).running().ask(&reviews);

while let Some(count) = updates.try_next().await? {
    println!("  Count is now {count}");
}
```

```text
Ticket 41 arrives
  Count is now 1
Ticket 42 arrives
Ticket 43 arrives
  Count is now 2
Ticket 44 arrives
```

Ticket 42 already has an owner and ticket 44 is closed, so neither changes the count.

## Checking how a row changed

When Jo picks up ticket 41, the arrival count above stays at 2 even though only ticket 43 is still waiting. Passing both versions of ticket 41 to `change` reports whether the edit moved the row into or out of the filter:

<!-- example: readme_transition -->
```rust
let change = waiting.change(Some(&before), Some(&after))?;
// result: Some(Delta::Exited(&before))
```

A [keyed selection](examples/review_queue/examples/follow.rs) compares the fields the listener sees. If only a private note changed, `view.advance(rev, selection.change(before, after)?)?` records the revision without sending an update. For many listeners, `router.route_pair(before, after)?` finds whose rules match either side.

If you only receive an external notification that a table changed, [`follow`](docs/wiki/Watch-a-queue.md#you-only-know-that-something-changed) re-runs the count on each signal, and [`changes(capacity)?`](adapters/linqr-stream/README.md#tracking-mutable-state) diffs matching rows by key.

## Comparing two rules

Back on the original four tickets, suppose the team proposes switching the review rule to every open ticket worth at least 8 points, regardless of assignee:

<!-- example: readme_proposed -->
```rust
let proposed = Ticket::rule(|t| t.open && t.points >= 8);

let count = proposed.on(&tickets).count()?;
// result: 2
```

The count is still 2, even though the set of matching tickets changed. `except` computes the difference between two rules.

<!-- example: readme_change -->
```rust
let joining = proposed.except(&waiting);
let leaving = waiting.except(&proposed);

let joins = joining.on(&tickets).select(|t| t.id).all()?;
// result: [42]

let leaves = leaving.on(&tickets).select(|t| t.id).all()?;
// result: [41]
```

Ticket 42 enters the queue and ticket 41 leaves it. Even without sample data, LinqR can [synthesize a witness ticket](docs/wiki/Test-a-rule.md) that satisfies one rule and not the other.

## Reacting to live arrivals

Combine saved rules with `&`. Borrow both to keep them available. On a live `incoming` stream, you can alert whenever a ticket matches both `waiting` and `proposed`:

<!-- example: readme_alert_query -->
```rust
let urgent = &waiting & &proposed;

let alerts = urgent.on(Feed::new(incoming)) // Keep arrivals that match both rules.
    .select(|t| (t.id, t.points)); // and give me the ID and estimate.
```

Pass an async handler such as `send_alert` to `try_for_each`:

<!-- example: readme_alerts -->
```rust
alerts.try_for_each(send_alert).await?;
```

When ticket 43 arrives, `send_alert((43, 13))` runs immediately even if ticket 44 is an hour away. LinqR awaits each handler call before polling the next item, so backpressure comes from the stream itself.

To stop after five alerts, add `take(5)`:

<!-- example: readme_five_alerts -->
```rust
alerts.take(5).try_for_each(send_alert).await?;
```

## Exposing a text query syntax

[`linqr-codec`](adapters/linqr-codec/README.md) turns a command into the same request that [`linqr-wire`](adapters/linqr-wire/README.md) reads from JSON. The caller's permit determines which questions a tool can offer and which answers the caller can receive. Use `Permit::from(rule)` for row scope and `Permit::new` to add column grants and veiling.

The opening count query looks like this:

```text
tickets where open = true and assignee is null count
```

Bind a [console](docs/wiki/Build-a-query-language.md) to the questions this caller may ask. Parse once and ask again when the tickets change.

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

The question carries its permit even when `tickets` is a plain vector.
`WireLimits` sets default and maximum row counts. For a complete keyed
snapshot, use `permit.answers(linqr_wire::AllOrError { max_rows: 100 })`.
If 101 rows qualify, `ask` fails without returning a partial result.
[Try both cases](docs/SCENARIOS.md#can-you-predict-the-observatorys-answers).

A filter can nest up to 64 levels and contain up to 1,024 values across all `in` lists. Pass JSON text (`&str`) or a `serde_json::Value` directly to `answers.json(input)?`. It returns the same question type as `console.parse(input)?`. For multiple entities use `Codec::builder().questions("tickets", &[], &answers)` and dispatch by `command.entity`.

`parse` rejects unhandled host clauses. Applications implementing custom verbs use `decode` and explicitly check the clauses they handle, such as `watch` for a live count.

```text
tickets where open = true and assignee is null count watch
```

The five-alert query above parses from the same grammar when wired to the stream and `send_alert`:

```text
tickets where open = true and assignee is null and points >= 8 select id, points take 5
```

### Following a permitted answer

[Follow a ticket queue](examples/review_queue/examples/follow.rs) uses one
checked selection to read the current queue, route inserts and recover after a
missed revision. It also checks what a caller can discover and which fields
and operations the host refuses.

```sh
cargo run --locked --manifest-path examples/review_queue/Cargo.toml --example follow
```

For a new data source, start with the [native reader](docs/ADAPTERS.md#supplying-native-rows).
It supplies a snapshot and a fallible field reader. LinqR handles filtering,
sorting, counts and owned results.

## Routing one stream to multiple handlers

The same streaming model works for any `Queryable` type. If you poll a build API where one subscription watches for unsigned releases and another watches for releases over 100 MB, a single artifact that matches both rules triggers both handlers:

```text
Received desktop.zip
Storage: desktop.zip is 180 MB
Signing: desktop.zip is unsigned
```

See the [artifact watch example](examples/artifact_watch/README.md) for a runnable version against a local server or an external HTTP API.

## Using with coding agents

If you use Claude Code or Codex, LinqR ships seven tested playbooks under [`skills/linqr/`](skills/linqr/SKILL.md). You can copy that directory directly into your project (no Node.js required) or install it via the Skills CLI:

```sh
npx skills add sylin-org/LinqR --skill linqr
```

See [Teach your agent LinqR](docs/AGENT-SKILL.md) for lockfile sharing and offline setup.

## Documentation

- [Recipes](docs/SCENARIOS.md) · [Operator quick sheet](docs/QUICKSHEET.md) · [API docs](https://docs.rs/linqr)
- [Providers](docs/PROVIDERS.md) · [Compatibility](docs/COMPATIBILITY.md#choose-dependencies) · [Query guide](docs/QUERY.md) · [Contributing](CONTRIBUTING.md)

[Architecture](docs/ARCHITECTURE.md) · [Roadmap](docs/ROADMAP.md) · [Security](SECURITY.md) · [AI development disclosure](AI-DECLARATION.md) · [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE)
