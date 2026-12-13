# LinqR

**A native query engine for Rust.**

Express complex data operations in simple, readable Rust. Query collections,
databases and live streams through a single, composable API.

**How many open tickets are unassigned?**

<!-- example: unassigned -->
```rust
let count = tickets.query(|t| t.open && t.assignee.is_none()).count().await?;
```

**How many points are those tickets worth?** Save the question and ask a `Vec` or SQLite.

<!-- example: workload_points -->
```rust
let workload = Ticket::plan()
    .query(|t| t.open && t.assignee.is_none())
    .sum(|t| t.points);

let local = tickets.exec(&workload).run()?;
let stored = (&table).exec(&workload).await?;
```

Every terminal returns a lazy `Exec` handle: `.await` works uniformly across collections,
databases and live streams (with zero Tokio dependency in core), while `.run()` executes
synchronously on collections and synchronous stores. The vector filters and sums in one pass;
SQLite computes the sum inside the database and returns just the total. Both check for overflow.
A source that can’t preserve the query’s meaning must [return an error](docs/PROVIDERS.md#errors).

**Keep the dashboard up to date as tickets arrive.**

<!-- example: follow -->
```rust
let totals = feed.changes(&workload);
```

Matching tickets worth `0, 8, 0, 3` points produce **0, 8, 11**.
[Render the first answer and stream updates](docs/SCENARIOS.md#19-render-a-total-and-follow-updates).

## Quick start

1. Add [`linqr`](https://crates.io/crates/linqr) to `[dependencies]` in `Cargo.toml`.

   ```toml
   linqr = "=0.2.0-rc.1"
   ```

2. Import the prelude and derive `Queryable` on your type.

   <!-- example: ticket -->
   ```rust
   use linqr::prelude::*;

   #[derive(Queryable)]
   struct Ticket {
       open: bool,
       assignee: Option<String>,
       points: i64,
   }
   ```

3. Run the first query on a `Vec<Ticket>` with `.run()?` (or `.await?` inside `async fn`).
   Keep query closures pure. LinqR may call them more than once.

[Run a complete example](docs/COMPATIBILITY.md#try-it-locally) · [Connect SQLite, PostgreSQL, MongoDB or a feed](docs/PROVIDERS.md)

## What changed when the rule changed?

A filter can also explain a decision. With the `verify` feature,
`before.compare(&after).added.materialize::<Ticket>()?` can produce a ticket that
only the new rule accepts. [Run the example](docs/COMPATIBILITY.md#try-it-locally)
to check that ticket against both rules and reuse one question on a vector, SQLite and a feed.

## Go further

[Operator quicksheet](docs/QUICKSHEET.md) · [Worked examples](docs/SCENARIOS.md) · [Query reference](docs/QUERY.md) · [.NET LINQ comparison](docs/LINQ-COMPARISON.md)

[Tests and benchmarks](docs/VERIFICATION.md) · [Adapter guide](docs/ADAPTERS.md) · [Architecture](docs/ARCHITECTURE.md) · [Design principles](VISION.md#principles)

Licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your choice.
