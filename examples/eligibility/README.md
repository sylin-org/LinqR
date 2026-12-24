# Eligibility example

This example enforces one rebate policy across three execution boundaries: in-memory intake triage, a `Feed`, and a PostgreSQL backfill. An invoice qualifies when it is paid and its unit price reaches a minimum threshold (zero units fail before division).

[The application](src/main.rs) builds the `Policy` once and reuses it across all three paths:

```rust
let policy = eligibility(minimum)?;
let intake = policy.triage(&invoices)?;
let eligible = policy.passing();
let ids = eligible.select(|i| i.id);
let mut query = backfill(&eligible, batch, false)?;
```

Intake triage returns a reason for each rejected invoice, the vector and live feed share the `ids` projection, and the SQLx backfill binds its batch ID, appends the rule with `query.push_filter(rule)?`, orders the IDs, and runs inside the caller's transaction.

## Running from the repository root

Point `LINQR_TEST_POSTGRES_URI` at a PostgreSQL database where the caller can create temporary tables, then run the standalone workspace:

```sh
cargo run --release --locked --manifest-path examples/eligibility/Cargo.toml
```

The [comparison harness](src/comparison.rs) creates a session-local temporary table with 50,000 synthetic invoices, leaves one invoice edit uncommitted inside the transaction, runs the intake and feed checks on a 250-row batch, and runs the backfill on the same transaction. It checks exact ordered IDs against a plain Rust loop and handwritten SQL at minimums of 100 and 150 cents, verifies rejection codes, guards against arithmetic failures, and checks rollback behavior.

Both SQL paths print their PostgreSQL query plans. The benchmark alternates execution order on one connection, discards five warm-up pairs, and reports the 95th fastest of 100 samples per path (covering statement construction, rule lowering, binding, execution and decoding, while excluding policy construction, fixture setup, intake reads, and `EXPLAIN`). CI checks correctness and transaction behavior without enforcing a timing threshold.
