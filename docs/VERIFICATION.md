# Verification and performance

[Provider conformance](PROVIDERS.md#conformance-matrix) · [Test coverage](#test-coverage) · [Capture](#measured-cost-of-capture) · [Open tickets](#the-open-tickets-benchmark)

## Release verification

Run `cargo publish --workspace --locked --registry crates-io --dry-run` from a
clean checkout to build the public archives without uploading them. Only
packages that opt in to crates.io are distributed. Tests that use the private
fixtures and conformance kit run from the repository.

A `v<workspace version>` tag on `sylin-org/LinqR` publishes to crates.io after
the tagged commit passes CI and Cargo verifies the full set of archives. The
[publisher](../.github/publish.py) reads dependency order from Cargo, starting
with the ticket example. New names are subject to registry rate limits. Rerun
a failed job on the same tag to resume. The publisher checks archive checksums
before skipping existing versions and stops on a mismatch or a yanked version.

## Test coverage

Three checks cover different failure modes. The collection executor must
agree with ordinary Rust. Translating a plan must preserve its results and
observable errors. A database adapter must match that behavior for every
[capability it claims](PROVIDERS.md#conformance-matrix).

Run these commands from the repository root. The live tests use disposable fixtures.
Point the two database variables at isolated test instances.

```sh
cargo test --locked --workspace
cargo test --locked -p linqr --all-features --tests
LINQR_REQUIRE_LIVE_DATABASES=1 PROPTEST_CASES=20000 cargo test --locked --release -p linqr-integration --test algebra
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
| Nested capture ownership and escaped proxy handles | `core/linqr/tests/capture.rs` |
| Scoped sort barriers and zero demand | `core/linqr/tests/semantic_order.rs` |
| Grouped measure authorization and audits | `guard/linqr-guard/src/lib.rs` |
| Fallible column encoding in cardinality queries | `core/linqr/tests/custom_field.rs` and `column_protocol.rs` with all core features |
| Single watcher consumer | `core/linqr/tests/ui/watcher_has_one_consumer.rs` and `core/linqr/tests/watch_vec.rs` |
| Capture, canonical form, replay drift and compile diagnostics | `core/linqr/tests/capture.rs`, `core/linqr/tests/ui` |
| Refactoring guards, sibling expressions, grouped measures, join demand and counted pages | [Core](../core/linqr/tests/semantic_order.rs) and [five-provider compositions](../integration/tests/algebra/composed.rs) |
| Collection sources, destinations, plan reuse, projections and checked arithmetic | `core/linqr/tests/collections.rs`, `core/linqr/tests/vec_api.rs` |
| Flat join bindings, stable fan-out, self-joins and checked sum | `core/linqr/tests/join_api.rs` |
| Save once and rebind relationships and joins across collections and databases | `integration/tests/semantic_plans.rs` |
| Grouping and column types in both frontends | `core/linqr/tests/grouping.rs`, `core/linqr/tests/types.rs` |
| Conformance and refusal behavior | `storage/linqr-conformance/tests/kit.rs`, adapter test suites |
| MongoDB pipelines and live execution, including tenant filters and joined sums | `adapters/linqr-mongodb/tests/compiler.rs`, `adapters/linqr-mongodb/tests/live.rs` |
| Projection guards, capture refusal and floating-point membership | `core/linqr/tests/composition.rs` |
| All 6,174 sequences of one to three stages from 18 operations, compared with the unfused interpreter on Vec, SQLite and JsonDoc | `integration/tests/algebra/stage_sequences.rs` |
| Independent Rust expectations across Vec, SQLite, JsonDoc, PostgreSQL and MongoDB | `integration/tests/algebra/observable.rs` |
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
It varies the order of overflowing and dividing sort keys, adds a unique key that makes
the earlier sort redundant for ordering, and checks which error reaches each terminal.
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

[`frontends`](../integration/benches/frontends.rs) times 100,000 fresh plans per
shape and 20,000 calls per end-to-end case. These are median times per call
from three release processes on Windows with Rust 1.98.1. The benchmark counts
closure invocations separately from timing. `q!` supplies the expression in
one invocation. All comparison workloads vary the threshold between calls.

| Building a plan | Closure calls | Plain | `q!` |
| --- | ---: | ---: | ---: |
| Product, one flag | 2 | 202 ns | 54 ns |
| Product, price comparison | 2 | 226 ns | 59 ns |
| Two flags and one comparison | 4 | 1.47 µs | 860 ns |
| Two flags and three comparisons | 6 | 3.22 µs | 1.75 µs |
| Same filter plus two enum alternatives | 8 | 5.17 µs | 2.74 µs |
| Same filter plus enum membership | 7 | 4.07 µs | 2.05 µs |
| Four comparisons with disjunctions | 11 | 5.00 µs | 1.77 µs |
| 12 flags, read first | 2 | 239 ns | 48 ns |
| 12 flags, read last | 2 | 268 ns | 48 ns |
| 12 flags, price only | 2 | 288 ns | 54 ns |
| 12 flags, last and price | 3 | 1.09 µs | 561 ns |
| 12 flags, last then first and price | 4 | 1.67 µs | 832 ns |
| 12 flags, all twelve and price | 14 | 8.38 µs | 3.19 µs |
| Sum of one field | — | 309 ns | 222 ns |
| `order_by`, three columns | — | 544 ns | 286 ns |
| `order_by`, enum, flag and ID | — | 676 ns | 288 ns |
| `select`, conditional price | — | 2.87 µs | 1.57 µs |

A dash means the benchmark times the stage without counting invocations.
The 12-flag filter with a final comparison takes 14 calls. Each flag can end
the chain early, and two calls reach the price comparison. Reading a later
field can cost more proxy traversal even with the same number of calls.

| Fresh count over 200 rows, two flags and two comparisons | Plain | `q!` |
| --- | ---: | ---: |
| SQLite | 32.97 µs | 28.91 µs |
| JsonDoc | 307.78 µs | 299.90 µs |

Each count includes capture, lowering, parameter binding and execution with
a cached artifact on an in-memory store. The benchmark checks equal cumulative
counts. Run `cargo bench --locked -p linqr-integration --bench frontends` to
repeat both measurements. For a reusable query, [save the plan](QUERY.md#capture-a-predicate)
and pay the capture cost once.

### Heap allocations during capture

[`capture_allocations`](../integration/benches/capture_allocations.rs) counts
allocator calls in a separate, single-threaded release process. It warms each
shape once, then builds and drops 1,000 plans without inspecting their stages
or reading any rows. The table gives calls per plan. The counter also counts
a resize that requests a new block.

| Plan over Product | Plain | `q!` |
| --- | ---: | ---: |
| `available` | 0 | 0 |
| `price >= min` | 0 | 0 |
| `available && price >= min` | 11 | 9 |
| Sum of `price` | 4 | 4 |
| Sum of `price` for available products | 5 | 5 |

The last two rows include the complete aggregate request. The selector
itself can supply a field ID directly. The complete request still builds
a list of operations and resolves its fields against the plan. Inspecting
a predicate's stages also requests a tree. Custom proxy fields can allocate
during construction.

Run `cargo bench --locked -p linqr-integration --bench capture_allocations`
to reproduce these counts.

## The open-tickets benchmark

The [collection executor](ARCHITECTURE.md) reads up to 64 tickets at a time. Boolean and integer predicates mark
matching rows in a bit mask. Count uses the number of set bits. Sum visits those rows in order
and checks each addition before advancing to the next block. The same selection handles `or`,
`not`, additional filters, skip and take. A sort buffers its input and starts a new stream.
For first-match requests on a vector or slice, a leading boolean field or integer comparison
can seek directly to its first candidate. The remaining stages decide whether that row
qualifies. Aggregates consume masks from the same executor. Both closure syntaxes share it.

Run `cargo bench -p linqr-integration --bench open_tickets -- --hit-positions` to compare
the first, middle, last and absent matches. The checked case places a zero divisor
immediately after the first match in inputs of 2 and 100,000 tickets. A full count
must fail on row two. Existence must succeed at row one in both inputs.

| Checked first match | 2 tickets | 100,000 tickets |
| --- | ---: | ---: |
| Rust `any` | 1.3 ns | 1.3 ns |
| LinqR ordinary closure | 1,886 ns | 1,855 ns |
| LinqR saved filter | 136 ns | 127 ns |

These are the medians of three optimized runs on the same machine, with database
verification running separately on that machine. Each run uses seven timed batches
after warm-up. The useful comparison is how the cost changes with the length of the
unused suffix. The ordinary path includes building both filters for each call.

### Saved plans and typed expressions on Vec

These searches use `tickets.query(|t| t.points < limit).exists()?`. The sum uses
`tickets.query(|t| t.open).sum(|t| t.points)?`. Each input has 100,000 tickets.
The saved case constructs a detached filter once and applies it to the current vector on
every call. The `#[queries]` case keeps the ordinary closure syntax in a function whose
argument is `tickets: &Vec<Ticket>`.

| Query path | First ticket matches (ns) | No match (µs) | Checked open-ticket sum (µs) |
| --- | ---: | ---: | ---: |
| LinqR ordinary closure | 1125.1 | 22.22 | 94.04 |
| LinqR `q!` | 489.6 | 19.70 | 103.93 |
| LinqR `#[queries]` | 527.4 | 19.15 | 98.68 |
| LinqR saved filter | 42.7 | 21.42 | 93.25 |
| Native Rust iterator | 0.6 | 36.93 | 40.86 |
| .NET `Where().Any()` / `Where().Sum()` | 12.5 | 39.88 | 509.17 |
| .NET direct `Any(predicate)` | 2.1 | 43.97 | — |
| .NET saved `Where` | 4.0 | 40.52 | 733.34 |
| C# checked `foreach` | — | — | 66.87 |

Each sum returns 412,899. Each timing is the median of three release processes on
a Windows i7-12700KF using rustc 1.98.1 and .NET 10.0.12 with normal OS scheduling.
Each operation warms up for one second and reports the median of seven timed batches.
The native Rust no-match control ranged from 24.98 to 46.62 µs. Treat small differences
between these medians with caution. [ADR 0037](adr/0037-semantic-ownership.md)
also reports a repeat with fixed CPU affinity.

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
