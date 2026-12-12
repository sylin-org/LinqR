# Verification and performance

[Provider conformance](PROVIDERS.md#conformance-matrix) · [Test coverage](#test-coverage) · [Capture](#measured-cost-of-capture) · [Open tickets](#the-open-tickets-benchmark)

## Test coverage

Three checks cover different failure modes. The collection executor must
agree with ordinary Rust. Translating a plan must preserve its results and
observable errors. A database adapter must match that behavior for every
[capability it claims](PROVIDERS.md#conformance-matrix).

Run these commands from the repository root. The live tests use disposable fixtures.
Point the two database variables at isolated test instances.

```sh
cargo test --locked --workspace
PROPTEST_CASES=20000 cargo test --locked -p linqr-integration --test algebra proptest
cargo bench --locked -p linqr-integration                                  # capture and end-to-end timings
cargo test --locked -p linqr-mongodb --test live -- --include-ignored      # fails without a MongoDB server
cargo test --locked -p linqr-sqlx --test live_pg -- --include-ignored      # fails without a PostgreSQL server
```

The live MongoDB tests look for a server at `LINQR_TEST_MONGODB_URI`, then at `127.0.0.1:27017`
(certified against standalone `mongod` 9.0.2). The live PostgreSQL tests look for a server at
`LINQR_TEST_POSTGRES_URI`, then at `127.0.0.1:5432` (certified against `postgres:17-alpine`).
A workspace run can skip live checks when a server is missing. Use the last two commands to require those checks.

| Coverage | Tests |
| --- | --- |
| Capture, canonical form, replay drift and compile diagnostics | `core/linqr/tests/capture.rs`, `core/linqr/tests/ui` |
| Collection sources, destinations, plan reuse, projections and checked arithmetic | `core/linqr/tests/collections.rs`, `core/linqr/tests/vec_api.rs` |
| Flat join bindings, stable fan-out, self-joins and checked sum | `core/linqr/tests/join_api.rs` |
| Save once and rebind relationships and joins across collections and databases | `integration/tests/semantic_plans.rs` |
| Grouping and column types in both frontends | `core/linqr/tests/grouping.rs`, `core/linqr/tests/types.rs` |
| Conformance and refusal behavior | `storage/linqr-conformance/tests/kit.rs`, adapter test suites |
| MongoDB pipelines and live execution, including tenant filters and joined sums | `adapters/linqr-mongodb/tests/compiler.rs`, `adapters/linqr-mongodb/tests/live.rs` |
| Cross-provider parity and generated query algebra | `integration/tests` |
| Saved questions, refresh signals, cancellation and field comparisons | `integration/tests/questions.rs` |
| Filter proofs and exhaustive narrow integer checks | `rules/linqr-verify/tests/proofs.rs` |
| File selection, live membership and startup | `adapters/linqr-fs/tests/files.rs` |

The algebra tests compare the core evaluator, the storage template evaluator,
SQLite and JsonDoc over generated single-source queries. A reachable MongoDB
server provides an additional oracle. A separate property compares Vec joins to a
native Rust nested loop with the same filtering, windows, multiplicity and checked arithmetic.
The [observable semantics property](../integration/tests/algebra/observable.rs) also computes
expected values and errors directly with Rust sets, short-circuiting and checked operations.
It checks both frontends on Vec, JsonDoc, SQLite and the two live servers. Set
`LINQR_REQUIRE_LIVE_DATABASES=1` to require both databases.

### Documentation tests

`cargo doc --locked --workspace --no-deps` builds the public API reference.
`cargo test --locked --doc -p linqr` runs the core crate's Rustdoc examples.

Run `cargo test --locked -p linqr-doc-tests` to execute the Rust examples in
the README and top-level guides. The workspace suite includes this test package.
The live CI job requires MongoDB for the collection, join and watcher examples.

Put `<!-- example: name -->` immediately above each Rust block. In
[the fixtures](tests/cases.rs), place `example!(name);` between setup and
assertions. The [test builder](tests/build.rs) inserts the published block there.
A block can run against multiple fixtures. For example, `example!(paid);`
executes the same paid-order sum on Vec and MongoDB. A duplicate block name,
a block without a fixture or a marker without a block fails the build.

The [standalone tickets program](../examples/tickets/src/main.rs) exercises a consumer with
only the core dependency, then the optional SQLite feature. The [live total](../integration/examples/live_total.rs)
formats an initial HTML value and subsequent events. The [eligibility example](../examples/eligibility/)
runs a policy at intake, on a feed and within a caller-owned PostgreSQL transaction.

## Measured cost of capture

Release build, one Windows machine, single thread. `cargo bench --locked -p linqr-integration --bench frontends` prints the
full table. Times are per call and are the spread of three runs. Expect about 20% variation.

| Building a plan | Unadorned closure | `q!` |
| --- | --- | --- |
| filter, 1 comparison | 6–7 µs | 0.3 µs |
| filter, 2 bools + 3 comparisons | 8–10 µs | 1.8–2.4 µs |
| filter, or-heavy, 4 comparisons | 31–40 µs | 1.8–2.6 µs |
| `order_by`, 3 column keys | 1.05–1.4 µs | 0.2–0.3 µs |
| `order_by`, enum + bool + id | 5.5–7 µs | 0.2–0.3 µs |
| `select`, `match` with guard | 8–11 µs | 1.4–1.9 µs |

| End to end: build, lower, cached artifact, execute `count` over 200 rows | Unadorned closure | `q!` |
| --- | --- | --- |
| SQLite, in memory | 18–27 µs | 13–19 µs |
| Document provider | 34–54 µs | 32–47 µs |

The `frontends` benchmark runs locally. Each fresh query captures its expression, lowers its
plan and binds its parameters. Storage adapters reuse compiled artifacts by plan shape.

## The open-tickets benchmark

The [collection executor](ARCHITECTURE.md) reads up to 64 tickets at a time. Boolean and integer predicates mark
matching rows in a bit mask. Count uses the number of set bits. Sum visits those rows in order
and checks each addition before advancing to the next block. The same selection handles `or`,
`not`, additional filters, skip and take. A sort buffers its input and starts a new stream.
For first-match requests on a vector or slice, a leading boolean field or integer comparison
can seek directly to its first candidate. The remaining stages decide whether that row
qualifies. Aggregates consume masks from the same executor. Both closure syntaxes share it.

### Saved plans and typed expressions on Vec

These searches use `tickets.query(|t| t.points < limit).exists()?`. The sum uses
`tickets.query(|t| t.open).sum(|t| t.points)?`. Each input has 100,000 tickets.
The saved case constructs a detached filter once and applies it to the current vector on
every call. The `#[queries]` case keeps the ordinary closure syntax in a function whose
argument is `tickets: &Vec<Ticket>`.

| Query path | First ticket matches (ns) | No match (µs) | Checked open-ticket sum (µs) |
| --- | ---: | ---: | ---: |
| LinqR ordinary closure | 938.2 | 18.70 | 80.30 |
| LinqR `q!` | 76.7 | 18.41 | 86.26 |
| LinqR `#[queries]` | 83.1 | 16.78 | 79.17 |
| LinqR saved filter | 33.3 | 16.11 | 79.48 |
| Native Rust iterator | 0.8 | 26.13 | 37.84 |
| .NET `Where().Any()` / `Where().Sum()` | 60.5 | 37.25 | 427.85 |
| .NET direct `Any(predicate)` | 29.8 | 38.21 | — |
| .NET saved `Where` | 41.8 | 38.15 | 626.96 |
| C# checked `foreach` | — | — | 86.11 |

Each sum returns 412,899. Each timing is the median of three release processes on
logical CPU 2 of a Windows i7-12700KF, using rustc 1.98.1 and .NET 10.0.12.
Each operation warms up for one second and reports the median of seven timed batches.

```sh
cargo bench --locked -p linqr-integration --bench open_tickets -- --plan-reuse
dotnet run --file integration/benches/OpenTickets.cs -c Release -- --plan-reuse
```

Use `-- --hit-positions` for the search by match position, or `-- --query-setup` with
Cargo to measure capture on its own.

On local MongoDB 9.0.2 the checked LinqR sum took 226–287 ms for 100,000 tickets. The identical
prebound pipeline through the Rust driver took 233–263 ms. A simple native `$match` and `$group` with
`$sum` took 43–47 ms on these in-range values. That accumulator promotes an overflowing signed
integer to double. LinqR detects the first overflowing addition in query order. The checked
pipeline examined 100,000 documents and zero index keys, with one total returned to the caller.

To reproduce, run `cargo bench --locked -p linqr-integration --bench open_tickets` and
`dotnet run --file integration/benches/OpenTickets.cs -c Release`. Append `-- --mongo` to
the Cargo command to measure the server pipelines against a running local MongoDB.

Use `-- --questions` on the Rust benchmark for saved sums, argument binding, field
comparisons and borrowed text prefixes. See the [paired measurements](ROADMAP.md#epic-14--complete-questions-and-live-answers)
for the controls and workload.
