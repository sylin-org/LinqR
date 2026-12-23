# Inspect a query

[The LinqR tour](Home.md) · Companion to [Follow the count](Follow-a-count.md)

A returned count of 2 does not tell you whether SQLite computed the aggregate or sent rows over the wire. You can inspect the compiled query and engine plan directly.

## Reading SQLite's plan

In [the three-source program](Follow-a-count.md), add this line after `db.insert(&tickets)?;` and before running the stored count:

<!-- example: wiki_explain -->
```rust
println!("{}", table.ask(&reviews).explain()?);
```

The output shows the compiled request alongside SQLite's query plan, confirming that SQLite computes the count and returns a single value to Rust (a table scan inside SQLite still transfers only the aggregate).

Access paths vary with table size and indexes. To measure actual row counts and timings, [attach a monitor](../PROVIDERS.md#inspect-a-run); `explain()` shows the plan, not runtime latency.

## Handling evaluation errors

Back in [the first program](Run-the-example.md), suppose ticket 45 arrives with `points: 0` and a projection divides a fixed budget by `t.points`:

<!-- example: wiki_failure -->
```rust
let mut queue = backlog();
queue.push(Ticket { id: 45, open: true, assignee: None, points: 0 });

let shares = queue.select(|t| 120 / t.points).count().run();
assert_eq!(shares, Err(EvalError::DivisionByZero));
```

Even `count()` propagates errors from the projection it consumes. If you want to skip unestimated tickets, filter them out before dividing:

<!-- example: wiki_guard -->
```rust
let estimated = queue.query(|t| t.points > 0).select(|t| 120 / t.points).count().run()?;
assert_eq!(estimated, 4);
```

LinqR does not guess whether a zero estimate means missing data or an error; the query specifies how to handle it.

Any provider that cannot preserve an operation's semantics must return an error rather than approximating it. See the [four kinds of storage error](../PROVIDERS.md#errors) and the [provider matrix](../PROVIDERS.md#conformance-matrix).

[Back to the tour](Home.md) · [Diagnostics](../DIAGNOSTICS.md) · [Recipes](../SCENARIOS.md)
