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

## When SQLite can't run a filter

Suppose you want open tickets whose assignee matches `J?`. SQLite can check
`open`, but the adapter can't translate that pattern. By default the query
fails before reading rows.

With [`table.locally(3)`](../PROVIDERS.md#bounded-local-completion), SQLite
sends the three open tickets to Rust. Only Jo matches, so you get ticket 42.
If a fourth candidate arrives, LinqR returns an error even if the first
three gave you just one match. A streaming caller may already have seen it.

Look for `STORE_PREFIX` and `LOCAL_RESIDUAL` in the explanation to see
where the work runs. The store must apply the row restrictions on a
`Scoped` or `Restricted` handle. If it can't, the query fails before
any rows leave the store.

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

See [storage errors](../PROVIDERS.md#errors) for how to handle a failed query and the [provider matrix](../PROVIDERS.md#conformance-matrix) for what each provider supports by default.

[Back to the tour](Home.md) · [Diagnostics](../DIAGNOSTICS.md) · [Recipes](../SCENARIOS.md)
