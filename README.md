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
let count = tickets          // From my collection of tickets,
    .query(|t|               // find the ones that
        t.open &&            // are open and
        t.assignee.is_none() // have no owner.
    )
    .count()                 // Just give me the total.
    .run()?;                 // Do it!
```

```sh
cargo add linqr
```

[Run your first query](docs/wiki/Run-the-example.md) · [Take the tour](docs/wiki/Home.md) · [Coming from .NET?](docs/LINQ-COMPARISON.md)

### For experienced engineers: LinqR in 30 seconds

- Not an ORM: your application owns writes, migrations, pools, and transactions (`sqlx`, `rusqlite`, `mongodb`, etc.). LinqR captures typed read queries, policies, and mandatory tenant/column guards as IR, compiles them to native SQL or pipelines, and refuses unsupported shapes instead of silently pulling rows to the client.
- How plain closures work (and when to use `q!`): `#[derive(Queryable)]` generates a proxy struct whose fields are typed `Val<T>` handles. Rust checks field names and types at compile time; LinqR traces pure closure branches into a logical plan and binds captured values as parameters. For branch-heavy predicates or single-pass compile-time AST capture, use `q!(|t| ...)` or `filter!(T => |t| ...)`.
- Footprint and maturity: `linqr` `0.2.0` (pre-1.0 [LinqR:Prelude](VISION.md#prelude), Rust `1.89+`) has zero runtime dependencies with default features (`linqr-macros` only).

Jump straight to: [Architecture](docs/ARCHITECTURE.md) · [Providers & conformance matrix](docs/PROVIDERS.md) · [Query reference](docs/QUERY.md) · [Operator quicksheet](docs/QUICKSHEET.md) · [Verification & benchmarks](docs/VERIFICATION.md) · [Security boundaries](SECURITY.md)

| Workload | Primitive | Crate |
| --- | --- | --- |
| In-memory collections, policies, guards, rule diffs, `Router` | `query`, `Filter`, `Policy`, `Permit`, `verify`, `Router` | `linqr` |
| SQLite, PostgreSQL (`sqlx` + `pgvector`), MongoDB, Parquet, Redb, Qdrant | `Table` / `Collection` / `Dataset`, `.seam()` | `linqr-sqlite`, `linqr-sqlx`, `linqr-mongodb`, `linqr-parquet`, `linqr-redb`, `linqr-qdrant` |
| Append-only arrival streams & running counts | `Feed::new`, `.rows()`, `.changes(&q)` | `linqr-stream` |
| Signal-driven refresh & keyed snapshot diffs | `watch_on`, `watch_keyed_on`, `watch_keyed_snapshots` | `linqr-stream` |
| Ordered change data capture (CDC) | `Router`, [`KeyedCdcState`](docs/wiki/Watch-a-queue.md#following-a-versioned-change-log) | `linqr` with `router`, `linqr-stream` |
| Guarded JSON / MCP / operator text consoles | `WireQuery`, `Permit`, `WireLimits`, `Codec` | `linqr-wire`, `linqr-codec` |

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

Use `select` to project fields from each row and `run()` to execute the query synchronously:

<!-- example: readme_ids -->
```rust
let ids = tickets.select(|t| t.id).run()?;
// result: [41, 42, 43, 44]
```

If you have used .NET LINQ, `select` works the same way.

## Filtering tickets

Pass a closure to `query` to filter rows:

<!-- example: readme_open -->
```rust
let open = tickets.query(|t| t.open).run()?;
// result: tickets 41, 42 and 43
```

Combine conditions with standard Rust operators to find open tickets with no owner:

<!-- example: readme_waiting -->
```rust
let waiting = tickets.query(|t| t.open && t.assignee.is_none()).run()?;
// result: tickets 41 and 43
```

## Reusing a filter

When a dashboard needs a count and a support queue needs the matching rows, bind the filter once with `Ticket::filter` and apply it to both queries:

<!-- example: readme_rule -->
```rust
let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());

let count = tickets.apply(&waiting).count().run()?;
// result: 2

let queue = tickets.apply(&waiting).run()?;
// result: tickets 41 and 43
```

At shift change, the same filter can [check whether any tickets still need an owner](docs/wiki/Run-the-example.md#is-the-queue-ready-for-handoff).

## Querying a database

If the tickets live in a database table (see [SQLite](adapters/linqr-sqlite/README.md) or [PostgreSQL via SQLx](adapters/linqr-sqlx/README.md) for table setup), pass the same filter and `.await` the result:

<!-- example: readme_database -->
```rust
let count = table.apply(&waiting).count().await?;
// result: 2
```

The database runs the count server-side and returns a single integer.

To pull matching rows incrementally instead of collecting them into a `Vec`, call `rows()` (add `.uncounted()` on large tables when you do not need `Monitor` progress percentages, so the database skips `COUNT(*) OVER ()`):

<!-- example: readme_rows -->
```rust
let mut rows = table.apply(&waiting).rows();
while let Some(ticket) = rows.next().await? {
    println!("Ticket {} needs an owner", ticket.id);
}
```

## Following a stream

You can run the same filter over an async stream of arrivals, built here with `stream!` from `async-stream` ([complete example](docs/wiki/Follow-a-count.md#what-if-the-stream-never-ends)):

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

let reviews = waiting.clone().count();
let mut updates = Feed::new(incoming).changes(&reviews);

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

When Jo picks up ticket 41, the arrival count above stays at 2 even though only ticket 43 is still waiting. Passing both versions of ticket 41 to `classify` reports whether the edit moved the row into or out of the filter:

<!-- example: readme_transition -->
```rust
let change = waiting.classify(Some(&before), Some(&after))?;
// result: Transition::Exited
```

If you only receive an external notification that a table changed, [`watch_on`](docs/wiki/Watch-a-queue.md#you-only-know-that-something-changed) re-runs the count on each signal, and [`watch_keyed_on`](adapters/linqr-stream/README.md#tracking-mutable-state) diffs matching rows by key.

## Comparing two rules

Back on the original four tickets, suppose the team proposes switching the review rule to every open ticket worth at least 8 points, regardless of assignee:

<!-- example: readme_proposed -->
```rust
let proposed = Ticket::filter(|t| t.open && t.points >= 8);

let count = tickets.apply(&proposed).count().run()?;
// result: 2
```

The count is still 2, even though the set of matching tickets changed. `except` computes the difference between two filters:

<!-- example: readme_change -->
```rust
let joining = proposed.except(&waiting);
let leaving = waiting.except(&proposed);

let joins = tickets.apply(&joining).select(|t| t.id).run()?;
// result: [42]

let leaves = tickets.apply(&leaving).select(|t| t.id).run()?;
// result: [41]
```

Ticket 42 enters the queue and ticket 41 leaves it. Even without sample data, LinqR can [synthesize a witness ticket](docs/wiki/Test-a-rule.md) that satisfies one rule and not the other.

## Reacting to live arrivals

Filters combine with `&`. On a live `incoming` stream, you can alert whenever a ticket matches both `waiting` and `proposed`:

<!-- example: readme_alert_query -->
```rust
let urgent = waiting & proposed;

let alerts = Feed::new(incoming)   // As tickets arrive,
    .apply(&urgent)                // keep the ones that match both rules
    .select(|t| (t.id, t.points)); // and give me the ID and estimate.
```

Pass an async handler such as `send_alert` to `try_for_each`:

<!-- example: readme_alerts -->
```rust
alerts.rows().try_for_each(send_alert).await?;
```

When ticket 43 arrives, `send_alert((43, 13))` runs immediately even if ticket 44 is an hour away. LinqR awaits each handler call before polling the next item, so backpressure comes from the stream itself.

To stop after five alerts, add `take(5)`:

<!-- example: readme_five_alerts -->
```rust
alerts.take(5).rows().try_for_each(send_alert).await?;
```

## Exposing a text query syntax

With [`linqr-codec`](adapters/linqr-codec/README.md) and [`linqr-wire`](adapters/linqr-wire/README.md), you can [expose a bounded text or JSON query interface](docs/wiki/Build-a-query-language.md) to operators or tools. For a caller-facing console, pass the caller's `Permit` when generating the schema and executing the query. Passing `None` preserves existing source restrictions and adds no caller-specific scope. Use `Permit::from_filter` for row scope and `Permit::new` to add column grants and veiling.

`WireLimits` sets the default and maximum row counts. The wire compiler separately limits filter depth to 64 levels and all `in` lists combined to 1,024 values.

The opening count query looks like this:

```text
tickets where open = true and assignee is null count
```

Applications can register trailing verbs of their own, such as `watch` for a live count:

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
