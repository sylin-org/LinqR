# Inspect a query

[The LinqR tour](Home.md) · Companion to [Follow the count](Follow-a-count.md)

Did SQLite count the matches, or did Rust read the rows and count them? Inspect the plan that produced the dashboard total.

## Reading SQLite's plan

In [the three-source program](Follow-a-count.md), add this line after `db.insert(&tickets)?;` and before running the stored count.

<!-- example: wiki_explain -->
```rust
println!("{}", table.explain(&reviews).await?);
```

SQLite computes the count. Even if the plan shows a table scan, Rust receives one number.

Access paths vary with table size and indexes. For actual row counts and timings, [attach a monitor](../PROVIDERS.md#inspect-a-run).

## Handling evaluation errors

Back in [the first program](Run-the-example.md), suppose ticket 45 arrives with `points: 0` and a projection divides a fixed budget by `t.points`.

<!-- example: wiki_failure -->
```rust
let mut queue = backlog();
queue.push(Ticket { id: 45, open: true, assignee: None, points: 0 });

let shares = queue.select(|t| 120 / t.points).count();
assert_eq!(shares, Err(EvalError::DivisionByZero));
```

Even `count()` propagates errors from the projection it consumes. If zero means the estimate is missing, filter it out before dividing.

<!-- example: wiki_guard -->
```rust
let estimated = queue.query(|t| t.points > 0).select(|t| 120 / t.points).count()?;
assert_eq!(estimated, 4);
```

Providers must return an error if they can't preserve an operation's semantics. See the [four kinds of storage error](../PROVIDERS.md#errors) and the [provider matrix](../PROVIDERS.md#conformance-matrix).

[Back to the tour](Home.md) · [Diagnostics](../DIAGNOSTICS.md) · [Recipes](../SCENARIOS.md)
