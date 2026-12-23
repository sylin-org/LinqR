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
archive with the repository copies and checks the packaged skill and all its
playbooks against [skills/linqr](../skills/linqr). It removes the temporary registry and build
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
cargo audit --file examples/artifact_watch/Cargo.lock
python -B .github/check_rust_versions.py
cargo run --locked --manifest-path examples/tickets/Cargo.toml --features sqlite
cargo run --locked --manifest-path examples/tickets/Cargo.toml --example rule_change --features rule-change
cargo run --locked --manifest-path examples/review_queue/Cargo.toml
cargo test --locked --manifest-path examples/artifact_watch/Cargo.toml
cargo run --locked --release --manifest-path examples/eligibility/Cargo.toml
```

The standalone examples each have their own workspace and lockfile.
The [artifact watcher](../examples/artifact_watch/README.md) tests both
subscription modes against a local HTTP server. The Rust version script
checks each package on the compiler version its manifest declares and installs
a missing compiler with `rustup`.

[`cargo audit`](https://crates.io/crates/cargo-audit) compares each
lockfile with the RustSec advisory database. A known vulnerability fails the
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

Edit the agent skill in [skills/linqr](../skills/linqr). Copy `SKILL.md` and
`references/` into `core/linqr/` so the same relative links work in the
crate. Register new playbooks in [the doctest suite](tests/src/lib.rs).
Run `cargo test --locked -p linqr-doc-tests --doc` to test just the playbooks.

Run `cargo test --locked -p linqr-doc-tests` to execute the published Rust examples
in `README.md`, `docs/*.md` and `docs/wiki/*.md` via `docs/tests/cases.rs`. The same run
checks the ticket rows and answers in the README, the PostgreSQL predicate
in the provider guide and the console command in the tour. It also checks every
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

Run `cargo bench --locked -p linqr-integration --bench keyed_subscriptions -- --workload steady`
for the balanced steady-state sweep, `-- --workload growth` for the historical growing-result
workload, `-- --quick` for a smoke sweep of both workloads plus validation, or `-- --validate` for
the untimed oracle validation suite alone (`--refreshes-1k`, `--refreshes-100k`, and `--warmup`
override sample and warm-up counts).

- **Toolchain & host:** `rustc 1.100.1 (20ddd0171 2026-11-25)`, `x86_64-windows`, `bench`
  (`release`) profile.
- **Balanced steady-state fixture (`--workload steady`):**
  `Ticket { id, tenant, open, points, category, assignee, secret_note }` at `1,000` and `100,000`
  rows. Per 1,000 rows per tenant: 40 open rows with `points >= 12`, 10 open rows spread across
  `8..=11` (stable threshold band giving 50, 47, 44, 42, and 40 matches per 1,000 rows at
  thresholds `8..=12`), and 450 closed rows. Every refresh rotates disjoint cohorts while keeping
  every subscriber's matched cardinality constant:
  - **Write mix (per tenant):** 60% visible deltas split equally across entries (20%),
    modifications (20%), and exits (20%), plus 40% hidden-only writes (`secret_note` and
    unselected/constantly-veiled `assignee`) on matching rows.
  - **Per-refresh counts:** Sparse writes 10 total rows (1 entry, 1 modification, 1 exit, 2
    hidden-only per tenant = 3 visible deltas/subscriber). Dense writes 10% (100 rows at 1k ->
    10/10/10/20 per tenant; 10,000 rows at 100k -> 1,000/1,000/1,000/2,000 per tenant).
- **Validation (`--validate`):** An independent Rust map oracle and fresh authorized
  `KeyedSelection` queries verify exact `(entries, modifications, exits)` composition, zero
  hidden-only deltas, deterministic ordering, constant cardinality, and byte-for-byte agreement
  across full refresh, shared acquisition, and `Router` + `KeyedCdcState` for both sizes, both
  densities, both tenants, and all thresholds `8..=12`. A 50-tick 1k dense run verifies closed-pool
  wraparound (50 key re-entries), and a negative check confirms a skewed `0/3/0` batch with the
  right total delta count (3) and unchanged cardinality (50) is rejected.
- **Measurement boundaries:** Fixture mutations, synchronized warm-up (`1` tick default), oracle
  checks, and final reference checks all run outside timed intervals. A separate memory pass tracks
  net and peak heap allocations from the end of fixture setup and stops tracking **before**
  constructing reference maps (and pauses tracking around slow-reader burst snapshot setup/drop).
  CDC consumes already-available before/after pairs; update latency covers the entire subscriber
  group; at 7 or 15 measured samples, nearest-rank p95 equals the maximum observed latency
  (`max upd`), so treat maxima as workload-specific observations rather than stable tail estimates.

### Steady-state 100,000-row results (50 subscriptions, 1 warm-up + 7 measured ticks / 5×32 slow-reader bursts)

At 50 subscribers and 7 measured ticks, every non-slow-reader scenario delivers `50` baselines and
`350` batches (`400` total deliveries), with `350` entries, `350` modifications, and `350` exits
across sparse subscribers, or `350,000` of each for dense.

| Scenario | Reads | Base | Batch | Drop | TTFA | med upd | max upd | Retained | Peak |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `steady/typed-full/sparse/identical` | 400 | 50 | 350 | 0 | 75.06 ms | 44.72 ms | 47.60 ms | 30.46 MiB | 39.55 MiB |
| `steady/typed-cdc/sparse/identical` | 8 | 50 | 350 | 0 | 286.67 ms | 102.3 µs | 151.6 µs | 30.50 MiB | 30.63 MiB |
| `steady/typed-full/dense/identical` | 400 | 50 | 350 | 0 | 68.37 ms | 58.84 ms | 61.25 ms | 23.69 MiB | 39.60 MiB |
| `steady/typed-cdc/dense/identical` | 8 | 50 | 350 | 0 | 274.57 ms | 122.85 ms | 130.16 ms | 49.29 MiB | 61.87 MiB |
| `steady/wire-full/sparse/identical` | 400 | 50 | 350 | 0 | 916.80 ms | 688.34 ms | 738.62 ms | 293.90 MiB | 305.83 MiB |
| `steady/wire-shared/sparse/identical` | 8 | 50 | 350 | 0 | 561.94 ms | 254.21 ms | 321.14 ms | 299.63 MiB | 308.72 MiB |
| `steady/wire-cdc/sparse/identical` | 8 | 50 | 350 | 0 | 713.78 ms | 488.8 µs | 637.9 µs | 293.76 MiB | 296.25 MiB |
| `steady/wire-full/sparse/distinct` | 400 | 50 | 350 | 0 | 840.49 ms | 696.01 ms | 798.82 ms | 262.62 MiB | 274.55 MiB |
| `steady/wire-shared/sparse/distinct` | 16 | 50 | 350 | 0 | 433.33 ms | 239.99 ms | 247.06 ms | 274.08 MiB | 283.15 MiB |
| `steady/wire-cdc/sparse/distinct` | 8 | 50 | 350 | 0 | 698.78 ms | 517.7 µs | 681.3 µs | 262.49 MiB | 264.34 MiB |
| `steady/wire-full/dense/identical` | 400 | 50 | 350 | 0 | 949.99 ms | 1035.38 ms | 1072.41 ms | 274.84 MiB | 395.17 MiB |
| `steady/wire-shared/dense/identical` | 8 | 50 | 350 | 0 | 628.87 ms | 470.70 ms | 504.20 ms | 280.62 MiB | 394.36 MiB |
| `steady/wire-cdc/dense/identical` | 8 | 50 | 350 | 0 | 783.35 ms | 2213.48 ms | 2669.79 ms | 340.95 MiB | 456.06 MiB |
| `steady/wire-full/dense/distinct` | 400 | 50 | 350 | 0 | 891.72 ms | 929.10 ms | 1665.49 ms | 245.70 MiB | 365.63 MiB |
| `steady/wire-shared/dense/distinct` | 16 | 50 | 350 | 0 | 478.19 ms | 600.07 ms | 716.08 ms | 257.27 MiB | 370.61 MiB |
| `steady/wire-cdc/dense/distinct` | 8 | 50 | 350 | 0 | 853.55 ms | 969.70 ms | 1446.26 ms | 309.60 MiB | 424.92 MiB |
| `steady/slow-reader/burst32` | 800 | 50 | 250 | 7,250 | 538.76 ms | 996.35 ms | 1058.34 ms | 291.85 MiB | 296.62 MiB |

### Steady-state 1,000-row SQLite scaling (1 warm-up + 15 measured ticks)

| Scenario | Subs | Reads | Base | Batch | TTFA | med upd | max upd | Retained | Peak |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `steady/sqlite-wire-full/sparse/identical` | 1 | 16 | 1 | 15 | 221.7 µs | 77.2 µs | 95.5 µs | 64.6 KiB | 354.7 KiB |
| `steady/sqlite-wire-shared/sparse/identical` | 1 | 16 | 1 | 15 | 332.2 µs | 237.4 µs | 278.6 µs | 111.7 KiB | 401.8 KiB |
| `steady/sqlite-wire-full/sparse/identical` | 10 | 160 | 10 | 150 | 1.16 ms | 683.7 µs | 1.16 ms | 637.5 KiB | 946.5 KiB |
| `steady/sqlite-wire-shared/sparse/identical` | 10 | 16 | 10 | 150 | 1.13 ms | 671.2 µs | 859.7 µs | 688.3 KiB | 997.2 KiB |
| `steady/sqlite-wire-full/sparse/identical` | 50 | 800 | 50 | 750 | 5.29 ms | 3.70 ms | 4.47 ms | 3.11 MiB | 3.49 MiB |
| `steady/sqlite-wire-shared/sparse/identical` | 50 | 16 | 50 | 750 | 4.37 ms | 2.87 ms | 3.48 ms | 3.17 MiB | 3.56 MiB |
| `steady/sqlite-wire-full/dense/identical` | 50 | 800 | 50 | 750 | 5.00 ms | 4.39 ms | 5.66 ms | 3.11 MiB | 4.28 MiB |
| `steady/sqlite-wire-shared/dense/identical` | 50 | 16 | 50 | 750 | 4.18 ms | 3.72 ms | 4.46 ms | 3.18 MiB | 4.34 MiB |

### Historical growth workload (`--workload growth`, 100,000 rows, 50 subscriptions, 7 refreshes)

Preserved separately from steady-state results. In the seven 100k-row growth refreshes (measured
before adding warm-up and ending memory tracking prior to CDC/slow-reader reference checks), each
subscription gained `4, 2, 4, 2, 4, 2, 4` entries in the sparse case and 1,000× those counts in
the dense case (growing the identical dense result from 5,000 to 27,000 rows per subscription; 1k
growth runs also exercise modifications and exits).

| Scenario | Preps | Reads | Deliv | Drop | TTFA | med upd | max upd | Retained | Peak |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `growth/typed-full/sparse/identical` | 50 | 400 | 400 | 0 | 156.81 ms | 76.07 ms | 95.56 ms | 30.53 MiB | 39.62 MiB |
| `growth/typed-cdc/sparse/identical` | 50 | 8 | 400 | 0 | 391.54 ms | 130.0 µs | 324.3 µs | 30.73 MiB | 30.98 MiB |
| `growth/wire-full/sparse/identical` | 50 | 400 | 400 | 0 | 963.24 ms | 743.91 ms | 770.55 ms | 295.42 MiB | 307.23 MiB |
| `growth/wire-shared/sparse/identical` | 50 | 8 | 400 | 0 | 538.16 ms | 317.49 ms | 381.36 ms | 304.50 MiB | 313.42 MiB |
| `growth/wire-cdc/sparse/identical` | 50 | 8 | 400 | 0 | 1124.15 ms | 633.3 µs | 957.5 µs | 295.25 MiB | 298.28 MiB |
| `growth/wire-full/dense/identical` | 50 | 400 | 400 | 0 | 962.82 ms | 1762.59 ms | 2344.82 ms | 1460.00 MiB | 1480.03 MiB |
| `growth/wire-cdc/dense/identical` | 50 | 8 | 400 | 0 | 821.43 ms | 655.18 ms | 846.81 ms | 1499.13 MiB | 1515.36 MiB |

### Recorded regressions and strategy selection

- **Sparse steady-state churn:** Given ready before/after pairs, `Router` + `KeyedCdcState` keeps
  its large advantage under balanced churn at 100k × 50 subscribers: `437×` faster median on typed
  (`44.72 ms -> 102.3 µs`, `-22.6%` peak memory) and `1,344–1,408×` faster median on wire
  (`688–696 ms -> 489–518 µs`, `-9.6 to -10.2 MiB` lower peak).
- **Dense steady-state churn (regression for CDC):** When 10% of 100k rows mutate per tick at 5%
  selectivity (4,000 matching-row touches per tenant, including 2,000 hidden-only writes), CDC
  regresses sharply behind full refresh / shared acquisition:
  - `typed-cdc` is `2.09×` slower than `typed-full` (`122.85 ms` vs `58.84 ms`) with `+56.2%`
    higher peak memory (`61.87 MiB` vs `39.60 MiB`).
  - `wire-cdc` is `1.62–4.70×` slower than `wire-shared` (`969.70–2213.48 ms` vs
    `470.70–600.07 ms`, and slower than unshared `wire-full` on identical grants) with
    `+54.3 to +61.7 MiB` higher peak memory (`424.92–456.06 MiB` vs `370.61–394.36 MiB`), because
    every matched `before`/`after` modification and hidden-only pair is presented twice (`8,000`
    presentations/sub vs `5,000` live rows in `wire-shared`) and staged into a `BTreeMap`.
- **Shared acquisition trade-off:** Sharing one per-tenant immutable sample adds `+5.7 MiB`
  retained per active tenant (`+5.7 MiB` identical / `+11.5 MiB` distinct across two tenants on
  100k rows, reclaimed immediately on last-subscriber drop). On 1k SQLite it loses at 1 subscriber
  (`237.4 µs` vs `77.2 µs` pushed-down `WHERE`), breaks even around 10 subscribers (`671.2 µs` vs
  `683.7 µs`), and wins clearly at 50 subscribers (`2.87 ms` vs `3.70 ms`, `50×` fewer queries).
  On 100k in-memory wire subscriptions it cuts TTFA `1.6–1.9×`, cuts sparse latency `2.7–2.9×`, and
  is the fastest strategy for dense steady-state updates (`1.55–2.20×` faster than unshared full
  refresh).
- **Startup baseline TTFA:** Routing 100k rows per-row through `Router::route_into` is `3.8×`
  slower than `typed-full`'s vectorized scan (`286.67 ms` vs `75.06 ms`), and `wire-shared`
  (`433–562 ms`) beats both `wire-cdc` (`699–854 ms`) and `wire-full` (`840–950 ms`). Build
  initial baselines via vectorized collection scans or shared acquisition, not per-row `Router`.
- **Slow-reader coalescing:** Under 5 bursts of 32 signals arriving while refreshes yield
  `Pending`, `RefreshPolicy::CoalescePending` drops `90.6%` of redundant intermediate refreshes
  (`7,250` of `8,000` signals across 50 subscribers) while keeping retained memory flat
  (`291.85 MiB` at 50 subs) and converging to the exact final snapshot.
