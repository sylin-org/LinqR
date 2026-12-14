# One rebate policy at three boundaries

Which paid invoices qualify for a rebate? An invoice qualifies when its price
per unit reaches a minimum. Zero units fail the rule before division.

[The application](src/main.rs) defines one LinqR policy. The query engine
checks it in memory at intake, applies it to a feed and supplies the predicate
for a PostgreSQL backfill.

```rust
let policy = eligibility(minimum)?;
let intake = policy.triage(&invoices)?;
let eligible = policy.compliant_plan();
let ids = eligible.clone().select(|i| i.id);
let predicate = compile_postgres_where(&eligible)?;
```

Intake reports a reason for every rejection. A vector and a live feed reuse the ID
projection. The SQLx caller binds its batch ID, appends the predicate with
`push_postgres`, orders the IDs and executes on its own transaction. PostgreSQL
evaluates the rule in one statement.

## Run from the repository root

Set `LINQR_TEST_POSTGRES_URI` to a PostgreSQL database where the caller can create
temporary tables. Run the standalone consumer with its own lockfile.

```sh
cargo run --release --locked --manifest-path examples/eligibility/Cargo.toml
```

The [comparison harness](src/comparison.rs) creates a session-local temporary table
with 50,000 synthetic invoices. A change to one invoice remains uncommitted. The
example reads the 250-row batch for the intake and feed checks, then runs the
backfill against that same transaction. It compares exact ordered IDs to an independent
Rust loop and hand-written SQL at minimums of 100 and 150 cents. It checks rejection
codes, guards against unexpected arithmetic failures and verifies rollback.

Both statements print their actual PostgreSQL plans. The benchmark alternates
execution order on one connection, discards five warm-up pairs and reports the
95th fastest of 100 samples for each path. Each sample covers statement construction
or binding, one query and decoding the result. It excludes rule compilation, fixture
creation, the intake read and plan inspection. Timings depend on server load and
connection latency. CI checks the answers and transaction behavior without a timing
threshold.
