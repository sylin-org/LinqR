# Verification and performance

[Provider conformance](PROVIDERS.md#conformance-matrix) · [Test coverage](#test-coverage) · [Capture](#measured-cost-of-capture) · [Open tickets](#the-open-tickets-benchmark) · [Keyed subscriptions](#keyed-subscription-measurements-m4)

## Build artifacts

Run Cargo from the checkout. The [Cargo configuration](../.cargo/config.toml)
shares one ignored `target/` across the workspace and standalone examples.
Build scripts, tests and examples use it for temporary files. Development and
test builds omit debug symbols. Set `CARGO_PROFILE_DEV_DEBUG=2` or
`CARGO_PROFILE_TEST_DEBUG=2` for a debugging session.

Keep logs, probes and disposable datasets in a dedicated subdirectory of
`target/` or `.tmp/`. For an isolated build, point `CARGO_TARGET_DIR` at a fresh
subdirectory of `target/` and remove that directory when the run ends, including
on failure. Leave the shared cache in place between runs. To reclaim it, stop
active builds and run `cargo clean` from the repository root.

## Release verification

Run `python -B .github/check_packages.py` from a clean checkout. The command
checks direct dependencies, builds the public crates in a fresh directory under
`target/` with `cargo publish --dry-run`, compares both license texts in each
archive with the repository copies and checks `linqr`'s packaged `SKILL.md`
against [skills/linqr/SKILL.md](../skills/linqr/SKILL.md). It removes the temporary registry and build
files on exit. Add `--allow-dirty` to check uncommitted changes locally.

Tests that use the private fixtures and conformance kit run from the repository.

## Test coverage

Three checks cover different failure modes. The collection executor must
agree with ordinary Rust. Translating a plan must preserve its results and
observable errors. A database adapter must match that behavior for every
[capability it claims](PROVIDERS.md#conformance-matrix).

Run these commands from the repository root. Point `LINQR_TEST_POSTGRES_URI`
and `LINQR_TEST_MONGODB_URI` at isolated test instances.

```sh
cargo tree -p linqr -e normal
cargo tree -p linqr-store -e normal --all-features
cargo check --locked -p linqr --no-default-features
cargo check --locked -p linqr-store --no-default-features
cargo check --locked -p linqr-store --all-features
cargo test --locked --workspace
cargo test --locked -p linqr --all-features --tests
LINQR_REQUIRE_LIVE_DATABASES=1 PROPTEST_CASES=20000 cargo test --locked --release -p linqr-integration --test algebra
cargo build --locked --workspace --all-targets
cargo clippy --locked --workspace --all-targets -- -D clippy::suspicious
RUSTDOCFLAGS=-Dwarnings cargo doc --locked --workspace --no-deps
RUSTDOCFLAGS=-Dwarnings cargo doc --locked -p linqr -p linqr-store --all-features --no-deps
cargo test --locked -p linqr-mongodb --test live -- --include-ignored
cargo test --locked -p linqr-sqlx --tests -- --include-ignored
cargo audit
cargo audit --file examples/tickets/Cargo.lock
cargo audit --file examples/eligibility/Cargo.lock
cargo audit --file examples/review_queue/Cargo.lock
python -B .github/check_rust_versions.py
cargo run --locked --manifest-path examples/tickets/Cargo.toml --features sqlite
cargo run --locked --manifest-path examples/tickets/Cargo.toml --example rule_change --features rule-change
cargo run --locked --manifest-path examples/review_queue/Cargo.toml
cargo run --locked --release --manifest-path examples/eligibility/Cargo.toml
```

The last four cover the declared minimum Rust versions and the standalone
examples, which are separate workspaces with their own lockfiles. The script
checks each package on the compiler version its manifest declares and installs
a missing compiler with `rustup`.

[`cargo audit`](https://crates.io/crates/cargo-audit) compares each of the three
lockfiles with the RustSec advisory database. A known vulnerability fails the
check. A notice, such as an unmaintained crate, is printed and does not. To
report a vulnerability in LinqR, see the [security policy](../SECURITY.md).

| Coverage | Tests |
| --- | --- |
| Capture, >128-column proxies, canonical form, replay drift and compile diagnostics | `core/linqr/tests/capture.rs`, `core/linqr/tests/ui` |
| Unified `Exec`, pull-based `Rows`/`Pages`, `Monitor` lifecycle hooks and cancellation | `core/linqr/src/exec.rs`, `core/linqr/tests/terminals.rs`, `integration/tests/questions.rs` |
| A query run, awaited, monitored or reported without a terminal equals its `all` form; a table is asked repeatedly without a borrow | `core/linqr/tests/terminals.rs`, `storage/linqr-store/src/driver.rs`, `adapters/linqr-sqlite/tests/provider.rs`, `core/linqr/tests/ui/sync_run_without_terminal_on_async_only_source.rs` |
| A replayed feed and awaited `changes` collect the answers the stream yields | `adapters/linqr-stream/tests/feed.rs` |
| `#[rules]` (`#[must]` / `#[should]`), `Policy<T>`, `Guard`, `Permit<T>`, `verify` and `Router<T>` | `core/linqr/src/{policy.rs, guard.rs, verify.rs, router.rs}`, `integration/tests/{guard.rs, policy.rs, nullable_algebra.rs}` |
| Dynamic `ScalarRow`, backward column pruning, `seek_after`, composite & `left_join`, `Rel<A, B>` | `core/linqr/tests/join_api.rs`, `storage/linqr-store/tests/*`, `adapters/linqr-wire/tests/wire.rs` |
| 43 capabilities and 28 deliberately altered drivers across managed SQLite, SQLx SQLite, PostgreSQL 19, PostgreSQL + `pgvector`, JsonDoc, MongoDB 9.0, Parquet, Redb and Qdrant | `storage/linqr-conformance/tests/kit.rs`, adapter test suites |
| A `linqr-wire` request of any JSON shape and a cursor of any bytes stay inside the `WireLimits` and the `Permit`, compared with a reference answer written in plain Rust | `adapters/linqr-wire/tests/properties.rs` |
| A caller's expression that can fail never runs on a row a mandatory scope hides: 30 query shapes under three scopes across Vec, SQLite, JsonDoc, PostgreSQL and MongoDB | `integration/tests/scope_oracle.rs`, `adapters/linqr-sqlite/tests/checked_stages.rs` |
| All 6,174 sequences of one to three stages from 18 operations across Vec, SQLite and JsonDoc | `integration/tests/algebra/stage_sequences.rs` |
| Independent Rust expectations and multi-oracle property tests across Vec, SQLite, JsonDoc, PostgreSQL and MongoDB | `integration/tests/algebra.rs`, `integration/tests/algebra/observable.rs`, `integration/tests/algebra/composed.rs` |
| File selection, live membership and startup | `adapters/linqr-fs/tests/files.rs` |

The live PostgreSQL suites require `LINQR_TEST_POSTGRES_URI`. MongoDB discovery
uses `LINQR_TEST_MONGODB_URI` or a local server on port 27017. An ordinary test run
can skip unavailable servers. Use `LINQR_REQUIRE_LIVE_DATABASES=1` for the algebra
suite and `--include-ignored` for the adapter suites to require live evidence.

Randomized product queries, nested records, grouped measures and joins run on
both live engines. PostgreSQL reuses temporary tables per input and session.
MongoDB reuses collections within a suite. Each generated case replaces their
contents. Run the [SQLx checks](../adapters/linqr-sqlx/tests/live_pg.rs) to measure
nested decimal SQL size separately from query execution.

### Documentation tests

`cargo doc --locked --workspace --no-deps` builds the public API reference.
`cargo test --locked --doc -p linqr` runs the core crate's Rustdoc examples and
the examples in [its README](../core/linqr/README.md) and bundled [SKILL.md](../core/linqr/SKILL.md).
Run `cargo test --locked -p linqr-doc-tests` to execute the published Rust examples
in `README.md`, `docs/*.md` and `docs/wiki/*.md` via `docs/tests/cases.rs`. The same run
compares each figure the README prints with the result it describes: the ticket rows,
the answer beside each query and the PostgreSQL predicate. It also checks every
compiler message quoted in [Read a compiler error](DIAGNOSTICS.md) against the
recorded case the page names. Each adapter's README example compiles with that
crate's own documentation tests. The SQLx and MongoDB examples need a server
and are not run.

## Wiki examples

Edit [the tour](wiki/Home.md) in `docs/wiki/`. Each Rust block uses the same
`<!-- example: name -->` marker and `example!(name)` fixture as the other guides.
Run `cargo test --locked -p linqr-doc-tests --test guides wiki::` for the tour alone.
Try the setup steps in a fresh Cargo project too. The guide tests use workspace
dependencies, so they cannot catch a missing feature in a reader's manifest.

Render the pages for the GitHub wiki with
`python -B .github/render_wiki.py --out target/wiki`. Lesson links become wiki
URLs, repository links point at the main branch and the example markers
stay behind. The command warns about a link to a file this checkout lacks. Add
`--check <wiki checkout>` to list the pages that differ from a clone of the wiki. Copy the rendered pages and `_Sidebar.md` into that clone
and push them together.

## Local checks for reusable questions

Run `cargo test --locked -p linqr --test ownership` for join offsets,
optional inputs, nested captures and aggregate slots. The tests compare
results with literal rows and ordinary Rust arithmetic. The unfused and
fused evaluators share expression evaluation and accumulator code, so their
agreement checks lowering and fusion. SQLite also shares the mean accumulator.
Independent expected values check the arithmetic itself.

Run `cargo test --locked -p linqr-integration --test algebra stage_sequences::`
for the local terminal matrix. It enumerates 6,174 short pipelines over rows
that distinguish division by zero from overflow. The unfused evaluator supplies
the expected prefix or first error. Checks cover fetch, cursor delivery, count,
existence, bounds 0, 1, 2 and 4, restricted sources with a column rule and saved suffixes. Feed
cases require an explicit refusal for unsupported sorting. Use
`cargo test --locked -p linqr-fs --test files` for the filesystem cases.

Run `cargo test --locked -p linqr-integration --test semantic_laws` without
external services. These tests vary one aspect of the same question at a time.

| What varies | What must agree |
| --- | --- |
| Key lookup, closure and `q!` after projection, grouping or a window | The first matching output row, including computed keys and misses |
| Empty prefix, empty suffix and grouping of saved plans | The first capture error and the fields used by completed stages |
| Filter subsets, ordering, skip, take and page delivery | The ordered IDs and counts computed independently in Rust |
| Inline and saved pages over projected or sorted rows | Every item, cursor and inherited tie-breaker |
| Counts, count summaries, sums and multi-measure summaries | The checked output columns and the first error on the consumed rows |
| Scope, attachment order, final and rolling summaries | The selected rows, totals and arithmetic errors |
| Feed collection, first result and cursor reads | The same selected prefix and first demanded error |
| Dropping a pending pull before, during or after selection | Each selected row arrives once and progress counts delivered rows |

Vec, in-memory SQLite, JsonDoc and finite feeds exercise the operations they
support. The [filesystem cases](../adapters/linqr-fs/tests/files.rs) also compare
streaming selection with buffered execution.

- `core/linqr/src/exec.rs` defines a test terminal with only a synchronous answer.
  Both a collection and a synchronous adapter can await it. Neither runs until polled.
- `adapters/linqr-sqlite/tests/checked_stages.rs` executes one projected seek
  question on Vec and SQLite with different scopes. It checks both pages, the
  implicit key, denial, inspection and a zero limit. `adapters/linqr-wire/tests/wire.rs`
  covers JSON projection and paging, valid and malformed cursor keys, borrowed
  and owned grants, diagnostic access and output veiling. The same-type
  relationship tests in `checked_stages.rs` run on Vec and SQLite and check
  the returned values, borrowed join inputs and the exact access notifications.
  Saved windows retain their key requirements across rebinding and composition.
- `adapters/linqr-stream/tests/feed.rs` checks that a refused mandatory filter on
  an already scoped feed fails before polling for input.
- `adapters/linqr-sqlite/src/driver.rs` checks the 32-row batch bound over 128
  and 100,000 rows, worker reuse and prompt cancellation of a queued job.
  `checked_stages.rs` interleaves readers and nested queries at 1, 2, 31, 32,
  33, 34, 64, 65 and 97 rows. SQLite may use additional memory for sorting or window functions.
- The [rule change example](COMPATIBILITY.md#try-it-locally) replays a generated
  ticket through two filters and checks the Vec, SQLite and feed results against
  ordinary Rust. The [quicksheet](QUICKSHEET.md) gives the individual calls.

For a separate usability check, give a fresh reader only the quicksheet and a
starter manifest with dependencies enabled. Ask for a rule change, a concrete
newly accepted ticket, one saved sum, two snapshot results and the running answers
from a finite feed. Check the snapshots against an ordinary Rust loop. Compare
the feed with the distinct consecutive totals for each prefix. Record which
calls the reader can discover without opening the reference guide. Test package
setup separately in a fresh project.

## Measured cost of capture

Run `cargo bench --locked -p linqr-integration --bench frontends` and
`cargo bench --locked -p linqr-integration --bench capture_allocations` to measure
plain-closure and `q!` capture latency and heap allocation counts per plan shape.
The allocation probe also asserts zero allocations across 1,000 warm Vec calls
for each of five operations — binding a saved question, applying a saved filter
and testing existence, running a saved existence question, running a saved sum,
and polling the saved sum to completion. The fixture has one matching row.
These checks exclude capture, initialization, observers and output collections.
A separate comparison checks that 32 signal-driven refreshes of the saved Vec
search allocate no more than the initial watch and its collected answer.

## The open-tickets benchmark

Run `cargo bench --locked -p linqr-integration --bench open_tickets -- --plan-reuse`
(and `-- --hit-positions`, `-- --questions`, or `-- --mongo`) to compare 64-row bitmask
scans, first-hit prefix seeking, saved plans, and checked server-side aggregations against
native Rust iterators and handwritten database queries.

### Local measurements

Use `cargo bench --locked -p linqr-integration --bench open_tickets -- --polling`
to measure first-poll latency and future sizes, a saved sum over 100,000 rows,
and a watch over one matching row with 32 signals. The SQLite portion runs
in memory on 65 rows, enough to cross two 32-row refills after the first row.
Its timings include worker scheduling. Compare repeated runs on the same CPU
affinity with other builds stopped.

The fixture has 100,000 tickets. Each mode asserts its results. The open-ticket
sum is 412,899. SQLite runs in memory.

```sh
cargo bench --locked -p linqr-integration --bench open_tickets -- --plan-reuse
cargo bench --locked -p linqr-integration --bench open_tickets -- --local-pipeline
cargo bench --locked -p linqr-integration --bench open_tickets -- --density
```

The search, sum and SQLite tables show medians of three optimized processes on
an Intel Core i7-12700KF with Windows x86-64 and rustc 1.98.1 MSVC. Each process
warms up the operation and reports the median of seven timed batches. The first
SQLite execution is timed once per process. First-hit results near a nanosecond
are sensitive to the benchmark loop and compiler optimizations.

The benchmark processes in these tables use logical processor 4 (Windows
affinity mask 0x10). The commands above use the default scheduler unless you
set affinity. The three pinned medians for the saved sum were 82.40, 92.94, 97.04 µs.
With default scheduling, the same binary recorded 85.42, 88.62 and 144.29 µs.
These samples show how much a single measurement can vary.

| Vec operation | Rust iterator | Plain closure | `q!` | Saved filter | Saved question |
| --- | ---: | ---: | ---: | ---: | ---: |
| First ticket matches | 0.6 ns | 210.3 ns | 103.2 ns | 44.0 ns | 31.9 ns |
| No ticket matches | 29.14 µs | 23.34 µs | 25.79 µs | 23.89 µs | 21.08 µs |
| Sum open points | 50.25 µs | 85.61 µs | 86.52 µs | 82.99 µs | 92.94 µs |

A saved filter still builds its terminal. A saved question includes the terminal.
Both LinqR and Rust accumulate signed points in `i128` and check the final `i64`
result. The two capture frontends use the same scan. The timings describe this
build and make no assumption about SIMD instructions.

The density sweep uses one separate process and a deterministic distribution
of open tickets. Every run computes the same sum as its matching Rust loop.

| Open tickets | Rust iterator | Saved sum question |
| ---: | ---: | ---: |
| 0% | 48.98 µs | 37.49 µs |
| 1% | 51.86 µs | 39.29 µs |
| 10% | 48.56 µs | 51.13 µs |
| 25% | 48.96 µs | 80.09 µs |
| 50% | 48.65 µs | 85.23 µs |
| 90% | 48.23 µs | 83.68 µs |
| 100% | 48.52 µs | 81.88 µs |

| SQLite sum | Median | Range across processes |
| --- | ---: | ---: |
| First artifact lookup and execution | 2.50 ms | 2.50–2.51 ms |
| Warm saved question | 2.47 ms | 2.41–2.52 ms |
| Handwritten SQL with `_linqr_sum_i64` | 2.45 ms | 2.43–2.49 ms |
| Built-in `SUM` on these in-range values | 2.21 ms | 2.20–2.28 ms |

The first invocation asserts an artifact cache miss after seeding SQLite.
Warm queries assert cache hits. Handwritten queries include statement preparation
on the same connection. Built-in `SUM` can overflow on intermediate values.

| Uncounted SQLite cursor | Median | p95 |
| --- | ---: | ---: |
| Open through first row | 2.8 µs | 3.4 µs |
| Drop waiting pull and reader | 0.2 µs | 0.3 µs |
| Drop active reader through next reader's first row | 3.1 µs | 3.4 µs |

Each process discards five warm-ups and samples 100 iterations. Columns are
medians of the three process statistics. The queued pull waits behind an
exclusive connection callback. Dropping the pull measures caller time. An
ordinary paused cursor releases the connection between refills. The final
line includes closing the first statement and returning the next reader's
first row. Timings exclude exact totals and long-running statements.

### Core feature cost

Run `cargo check --locked --offline -p linqr --lib` with `CARGO_PROFILE_DEV_DEBUG=0`
and `CARGO_INCREMENTAL=0`. Use an [isolated build](#build-artifacts) for each
configuration and repeat the command once in that directory before cleanup.
The figures include Cargo startup and locally cached dependencies. They are
wall-clock medians over three rotations of the configuration order on the same
machine.

| Core flags | Empty target | Unchanged repeat |
| --- | ---: | ---: |
| `--no-default-features` | 7.37 s | 0.26 s |
| Defaults (`policy`, `guard`) | 7.71 s | 0.29 s |
| `--no-default-features --features full` | 7.68 s | 0.25 s |

The default and full ranges overlap. These numbers cover library checking,
excluding application code generation and linking.

## Keyed subscription measurements (M4)

Run `cargo bench --locked -p linqr-integration --bench keyed_subscriptions` (add `-- --quick` for a
short smoke sweep) to measure full-refresh keyed reconciliation, host-shared immutable snapshot
acquisition, and incremental `Router` + `KeyedCdcState` maintenance across 1, 10, and 50
subscriptions.

- **Toolchain & host:** `rustc 1.100.1 (20ddd0171 2026-11-25)`, `x86_64-windows`, `bench`
  (`release`) profile.
- **Fixture:** `Ticket { id, tenant, open, points, category, assignee, secret_note }` at `1,000`
  and `100,000` rows with ~5% matching selectivity (`50` / `5,000` matching rows per subscription).
  Sparse mutations touch 5 rows per refresh; dense mutations touch 10% (`100` / `10,000` rows).
  Identical grants share tenant 0 and 3 unmasked columns; distinct grants vary point thresholds,
  tenants, projected columns, and `assignee` veils.
- **Memory pass:** Retained and peak heap bytes are measured in a separate allocator-tracked pass
  so latency timings pay no accounting overhead. Every run verifies exact map equivalence against a
  fresh reference query and verifies last-subscriber teardown on shared sample hubs.

### Selected 100,000-row results (50 subscriptions, `--quick`: 3 refreshes / 5×32 slow-reader bursts)

| Scenario | Preps | Reads | Drop | TTFA | p50 upd | p95 upd | Retained | Peak |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `typed-full/sparse/identical` (pre-opt M2) | 50 | 200 | 0 | 87.98 ms | 90.44 ms | 91.21 ms | 30.48 MiB | 39.57 MiB |
| `typed-full/sparse/identical` (in-place M4) | 50 | 200 | 0 | 76.41 ms | 52.10 ms | 58.78 ms | 30.46 MiB | 39.55 MiB |
| `typed-cdc/sparse/identical` | 50 | 4 | 0 | 347.30 ms | 3.1 µs | 256.4 µs | 30.66 MiB | 30.91 MiB |
| `wire-full/sparse/identical` | 50 | 200 | 0 | 1120.62 ms | 748.31 ms | 862.50 ms | 294.46 MiB | 306.27 MiB |
| `wire-shared/sparse/identical` | 50 | 4 | 0 | 512.80 ms | 300.97 ms | 303.81 ms | 303.55 MiB | 312.64 MiB |
| `wire-cdc/sparse/identical` | 50 | 4 | 0 | 1028.43 ms | 3.0 µs | 623.3 µs | 294.30 MiB | 297.32 MiB |
| `wire-full/sparse/distinct` | 50 | 200 | 0 | 885.79 ms | 780.25 ms | 879.88 ms | 210.75 MiB | 222.56 MiB |
| `wire-cdc/sparse/distinct` | 50 | 4 | 0 | 930.94 ms | 425.0 µs | 471.3 µs | 210.58 MiB | 213.60 MiB |
| `wire-full/dense/identical` | 50 | 200 | 0 | 1637.99 ms | 1671.44 ms | 2136.79 ms | 595.38 MiB | 610.42 MiB |
| `wire-cdc/dense/identical` | 50 | 4 | 0 | 816.99 ms | 383.7 µs | 1064.43 ms | 676.76 MiB | 683.38 MiB |
| `slow-reader/burst32` | 50 | 750 | 7,300 | 543.48 ms | 988.88 ms | 1139.93 ms | 305.60 MiB | 591.99 MiB |

### Selected 1,000-row SQLite & scaling results (5 refreshes)

| Scenario | Subs | Reads | TTFA | p50 upd | p95 upd | Retained | Peak |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `sqlite-wire-full/sparse/identical` | 1 | 6 | 256.6 µs | 99.6 µs | 112.6 µs | 71.2 KiB | 359.0 KiB |
| `sqlite-wire-shared/sparse/identical` | 1 | 6 | 387.1 µs | 241.0 µs | 245.0 µs | 118.1 KiB | 405.9 KiB |
| `sqlite-wire-full/sparse/identical` | 10 | 60 | 1.16 ms | 718.9 µs | 795.1 µs | 709.0 KiB | 996.8 KiB |
| `sqlite-wire-shared/sparse/identical` | 10 | 6 | 1.17 ms | 687.9 µs | 712.7 µs | 759.6 KiB | 1.02 MiB |
| `sqlite-wire-full/sparse/identical` | 50 | 300 | 5.74 ms | 3.74 ms | 3.92 ms | 3.46 MiB | 3.74 MiB |
| `sqlite-wire-shared/sparse/identical` | 50 | 6 | 5.72 ms | 2.87 ms | 3.11 ms | 3.53 MiB | 3.81 MiB |

### Recorded regressions and limits

- **Typed CDC baseline TTFA:** Routing 100,000 rows one-by-one through `Router::route_into` for
  the initial baseline is `4.5×` slower (`347.3 ms`) than `typed-full`'s vectorized collection scan
  (`76.4 ms`). Hosts should acquire initial baselines with ordinary plan execution and reserve
  `Router` for incremental updates.
- **Shared-sample memory & single-subscriber SQLite:** Retaining one shared `Arc<Vec<Ticket>>` adds
  `+9.1 MiB` on 100,000 rows while subscribers are live (reclaimed on last-subscriber drop), and
  materializing the full tenant slice is slower than pushed-down SQLite `WHERE` at 1 subscriber
  (`241 µs` vs `99.6 µs`), breaking even near 10 subscribers.
- **Dense CDC staging memory:** On 10% dense updates (`10,000` mutations/tick at 50 wire
  subscribers), CDC's staging delta map raises peak memory `+13.7%` (`683.4 MiB` vs `610.4 MiB`)
  while cutting p95 update latency `2.0×`.
- **Slow-reader coalescing:** Under 5 bursts of 32 signals arriving while refreshes yield
  `Pending`, `RefreshPolicy::CoalescePending` drops `91.3%` of redundant intermediate refreshes
  (`7,300` of `8,000` signals across 50 subscribers) and converges to the exact final snapshot.
