# Verification and performance

[Provider conformance](PROVIDERS.md#conformance-matrix) · [Test coverage](#test-coverage) · [Capture](#measured-cost-of-capture) · [Open tickets](#the-open-tickets-benchmark) · [Keyed subscriptions](#keyed-subscription-measurements-m4) · [Mixed traces](#mixed-subscription-traces-m62) · [Shared state](#one-map-for-snapshots-and-cdc-m63) · [Host policy](#host-policy-m64) · [Contributor build & release checks](../CONTRIBUTING.md)

## Test coverage

Run `cargo test --locked -p linqr-integration --test business_flows` for
[20 requests](../integration/tests/business_flows.rs) covering invoices,
shipping and stock. A customer with two overdue invoices appears once.
Paying an invoice changes the next month's balance. A repeated stockout
counts twice on an arrival feed and once in the current inventory.

The [parcel study](ROADMAP.md#what-the-parcel-exercise-revealed) separates
first attempts from corrected code. Three regression checks carry its
findings forward.

- The [README fixture](tests/cases.rs) asks one question twice. The count
  and sum change from `(2, 16)` to `(1, 13)` under a narrower scope.
- The [listener test](../integration/tests/keyed_changes.rs) distinguishes
  a whole-row edit from a visible exit and checks an out-of-scope row.
- The [verification test](../core/linqr/tests/frontend_parity.rs) finds a
  possible match when the stored count is zero. It also checks that an
  undecided search stays distinct from a proof of impossibility.

The [observatory exercise](SCENARIOS.md#can-you-predict-the-observatorys-answers)
runs as `cargo test --locked -p linqr-doc-tests --test guides observatory`.
Two West exposures match. A bounded one-row request returns a single ID,
a count gives two and a complete one-row budget fails. The same complete
question succeeds with one or zero matches. The fixture also checks the
projected edit and the [quicksheet](QUICKSHEET.md#accept-external-questions)
has a separate test for the permit on a plain vector.

[External questions](../integration/tests/keyed_changes.rs) compare the
fields and uses listed by tool and console for a predicate, bounded answer,
complete watch and unavailable key. The same page arrives through text,
CLI arguments and JSON. A masked value and the continuation survive
encoding without another read. Revoking a column after preparation blocks
both a second parse and the prepared read before the provider is called.
Rebuilding the console removes the name from discovery.
[Codec tests](../adapters/linqr-codec/tests/codec.rs)
check argument boundaries, comma lists, hidden names and unhandled clauses.

Three checks cover different failure modes. The collection executor must
agree with ordinary Rust. Translating a plan must preserve its results and
observable errors. A database adapter must match that behavior for every
[capability it claims](PROVIDERS.md#conformance-matrix).

### Full verification reference

Choose focused checks for local changes. CI runs the full matrix on pull
requests and pushes to `main`. [Release verification](../CONTRIBUTING.md#release-verification)
reuses the successful `main` run for the tagged commit.

Run the checks from the repository root. For live tests, set `LINQR_TEST_POSTGRES_URI`,
`LINQR_TEST_MONGODB_URI`, `LINQR_TEST_PGVECTOR_URI` and `LINQR_TEST_QDRANT_URI`
to disposable services. The pgvector database must allow the `vector` extension.
The final block requires all four endpoints. An ordinary workspace run can skip unavailable servers.

```sh
cargo tree -p linqr -e normal
cargo tree -p linqr-store -e normal --all-features
cargo tree -p linqr-sqlx -e normal
cargo tree -p linqr-mongodb -e normal
cargo check --locked -p linqr --no-default-features
cargo check --locked -p linqr-store --no-default-features
cargo check --locked -p linqr-store --all-features
cargo check --locked -p linqr-sqlx --no-default-features --features postgres
cargo check --locked -p linqr-sqlx --no-default-features --features sqlite
cargo check --locked -p linqr-mongodb --no-default-features
cargo check --locked -p linqr-qdrant --no-default-features

cargo test --locked --workspace
cargo test --locked -p linqr --all-features --tests
cargo test --locked -p linqr-store --no-default-features --lib --test native_input
cargo test --locked --doc -p linqr
cargo test --locked -p linqr-doc-tests
cargo test --locked -p linqr-doc-tests --doc
RUSTFLAGS=-Dwarnings cargo build --locked --workspace --all-targets
cargo clippy --locked --workspace --all-targets -- -D warnings
RUSTDOCFLAGS=-Dwarnings cargo doc --locked --workspace --no-deps
RUSTDOCFLAGS=-Dwarnings cargo doc --locked -p linqr -p linqr-store --all-features --no-deps
python -B .github/check_guidance.py
python -B .github/check_rust_versions.py
python -B .github/render_wiki.py target/wiki
python -B .github/check_packages.py --allow-dirty
cargo audit
cargo audit --file examples/tickets/Cargo.lock
cargo audit --file examples/eligibility/Cargo.lock
cargo audit --file examples/review_queue/Cargo.lock
cargo audit --file examples/artifact_watch/Cargo.lock
cargo audit --file examples/disk_monitor/Cargo.lock

for example in tickets eligibility review_queue artifact_watch disk_monitor; do
    manifest="examples/$example/Cargo.toml"
    RUSTFLAGS=-Dwarnings cargo check --locked --manifest-path "$manifest" --all-targets
    cargo clippy --locked --manifest-path "$manifest" --all-targets -- -D warnings
done
RUSTFLAGS=-Dwarnings cargo check --locked --manifest-path examples/tickets/Cargo.toml --all-targets --all-features
cargo clippy --locked --manifest-path examples/tickets/Cargo.toml --all-targets --all-features -- -D warnings
cargo run --locked --manifest-path examples/tickets/Cargo.toml
cargo run --locked --manifest-path examples/tickets/Cargo.toml --features sqlite
cargo run --locked --manifest-path examples/tickets/Cargo.toml --example rule_change --features rule-change
cargo test --locked --manifest-path examples/review_queue/Cargo.toml
cargo run --locked --manifest-path examples/review_queue/Cargo.toml
cargo run --locked --manifest-path examples/review_queue/Cargo.toml --example follow
cargo test --locked --manifest-path examples/artifact_watch/Cargo.toml
cargo run --locked --manifest-path examples/disk_monitor/Cargo.toml
cargo run --locked -p linqr-integration --example live_total
cargo bench --locked -p linqr-integration --bench keyed_subscriptions -- --validate

export LINQR_REQUIRE_PGVECTOR=1 LINQR_REQUIRE_QDRANT=1
LINQR_REQUIRE_LIVE_DATABASES=1 PROPTEST_CASES=20000 cargo test --release --locked -p linqr-integration --test algebra
cargo test --locked -p linqr-mongodb --test live -- --include-ignored
cargo test --locked -p linqr-sqlx --tests -- --include-ignored
cargo test --locked -p linqr-qdrant --tests -- --include-ignored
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
| Direct terminal answers, pull-based `Rows`/`Chunks`, `Monitor` lifecycle hooks and cancellation | `core/linqr/src/exec.rs`, `core/linqr/tests/terminals.rs`, `integration/tests/questions.rs` |
| Explicit materialization, first match, exact cardinality and source timing | [Terminals](../core/linqr/tests/terminals.rs), [async answer](../core/linqr/tests/ui/async_answer_requires_await.rs), [unfinished query](../core/linqr/tests/ui/query_needs_a_terminal.rs) |
| Sync and async observation agree on fetch errors, mapping errors and cancellation | `core/linqr/src/exec/futures.rs`, `core/linqr/tests/terminals.rs` |
| All six raw comparisons in both operand orders, below, at and above the boundary, checked against explicit answers for single rows, prepared scans and routing | [Router tests](../core/linqr/src/router.rs) |
| A nested conjunction puts an indexable guard before or after division by zero. Row evaluation, prepared execution and routing check the result or error. Key-value, columnar and vector planners check the allowed scan restriction. | [Storage plan tests](../storage/linqr-store/src/plan/tests.rs) |
| A six-input join checks slot order, column demand, enum order and filter placement across storage planners. Separate cases cover canceled branches, membership before grouping and nested scalar and list parameters. Plain and wrapped leaves must produce identical templates, bindings and errors. | [Physical plan tests](../storage/linqr-store/src/plan/tests.rs) |
| An independent snapshot provider with no compiler features checks short reads, demand, scoped decoding failures, sorted output and invalid bindings. | [Native input](../storage/linqr-store/tests/native_input.rs) |
| Arrow strings and binary values alias the array. Repeated redb reads borrow the same guard. Qdrant text borrows the JSON string while hex decoding owns the bytes. | [Arrow](../adapters/linqr-parquet/src/codec.rs), [redb](../adapters/linqr-redb/tests/provider.rs), [Qdrant](../adapters/linqr-qdrant/src/codec.rs) |
| Exact vector search with a secondary ordering key reports a scan and scrolls. A native page consumes its offset once. A raw batch reports an Arrow scan without file pruning. Bound key lists distinguish a point from multiple points. | [Qdrant](../adapters/linqr-qdrant/tests/live.rs), [Arrow](../adapters/linqr-parquet/tests/provider.rs), [redb](../adapters/linqr-redb/tests/provider.rs) |
| One authorized selection covers discovery, refusals, scoped rows, inserted rows, a hidden edit and recovery after lost history. | [Runnable example](../examples/review_queue/examples/follow.rs) |
| A plain count reads no fields and existence stops at the first match. Competing filter and output errors check the order of evaluation with and without sorting and after grouping. | [Read counters](../storage/linqr-store/src/plan/eval.rs), [terminal tests](../storage/linqr-store/src/plan/tests.rs) |
| All 720 permutations of six identities must match a stable two-key sort with ties. A failed second key leaves the input unchanged. Sorting 65,536 wide candidates by rank, skipping three and sorting by bucket must read 65,536 ranks, 65,533 buckets and just three projected payloads. | [Permutation checks](../core/linqr/src/ir/eval/pipeline.rs), [read counters](../storage/linqr-store/src/plan/eval.rs) |
| A sorted window excludes a duplicate membership key, takes five rows, groups them and projects a repeated key slot. Two groups of equal size must keep their first encounter order. | [Membership and grouping](../storage/linqr-store/src/plan/tests.rs) |
| Grouped and mixed projections check the original string, byte and row buffer addresses. Tests cover repeated destinations, a computed length between two uses of a field, an unused non-finite cell and competing projection failures. A two-match federated join must transfer the original left payload to its last match. | [Projection tests](../core/linqr/src/ir/eval/pipeline.rs), [federated join checks](../core/linqr/src/seam/step.rs) |
| A cursor filters 1,000 candidates to 100 rows, then chooses one of two fields. The four read counters must be 1,000, 100, 50 and 50. Projecting one field twice must issue two reads. A null in a required Arrow column tests both skipped and reached reads within one batch. | [Field counters](../storage/linqr-store/src/plan/eval.rs), [Arrow checks](../adapters/linqr-parquet/tests/provider.rs) |
| A 2,048 × 2,048 join on one shared key skips 2,047 pairs and takes three across a left-row boundary. Each input must report 2,048 key reads and three payload reads. Separate tests check right-before-left key errors, nested membership slots, null extension through another join and invalid Arrow payloads. | [Join tests](../storage/linqr-store/src/plan/tests.rs), [Arrow checks](../adapters/linqr-parquet/tests/provider.rs) |
| Three inputs of 1,024 rows share one key. Joining A to B and B to C, then skipping 1,023 and taking three, requires 1,024, 2,048 and 1,024 key reads respectively and three payload reads per input. A four-way join adds a sibling on A and rejects one B row. Its intermediate predicate runs 1,024 times and only 1,023 B rows supply the later key. A separate four-way case compares ordered results, counts, pages, summaries and grouped results with nested loops for all 4,096 subsets of twelve input rows. | [Branch read counts, error order and composite keys](../storage/linqr-store/src/plan/tests.rs) |
| A four-way join counts 1,099,511,627,776 results on a 64-bit target, checks existence at the last offset and just beyond it, and reads a two-row page across the last list boundary. A join with `usize::MAX + 1` results rejects an exact count but returns valid bounded and offset counts. Separate cases exercise checked projections, filters on both sides of a window and sorting before an offset. A left join followed by a cross-branch filter and a composite key checks that missing rows and duplicate matches survive both correlations in the correct order, count and summary. | [Joined counts and windows](../storage/linqr-store/src/plan/tests.rs) |
| On a 64-bit target a window selects 1,097,364,144,131 combinations across 1,024 root rows. Count, sum, mean, minimum and maximum require exactly 4,096 operand reads, including two partial runs. Separate tests compare repeated operands with individual steps, including rounding, nullable values, integer cancellation and the first error. | [Join summaries](../storage/linqr-store/src/plan/tests.rs), [Accumulator checks](../core/linqr/src/ir/eval/pipeline.rs) |
| A count never opens a Redb value. Narrow reads skip malformed text but reject truncation before a required field. A composite left join compares shortened inputs with full rows. Qdrant requests carry the precise payload selectors for existence, projection and vector ranking. | [Redb codec checks](../adapters/linqr-redb/tests/provider.rs), [join and field tests](../storage/linqr-store/src/plan/tests.rs), [Qdrant requests](../adapters/linqr-qdrant/tests/scroll.rs) |
| Bounded reads, cursor cancellation, exact totals, errors and sort barriers. Tests count B-tree entries, Parquet row groups and Qdrant HTTP requests. A loopback fixture checks offsets and a malformed suffix. A live 513-point collection checks that crossing the first page boundary and dropping the cursor leaves the third page unread. | [Redb](../adapters/linqr-redb/tests/provider.rs), [Parquet](../adapters/linqr-parquet/tests/provider.rs), [Qdrant fixture](../adapters/linqr-qdrant/tests/scroll.rs), [live Qdrant](../adapters/linqr-qdrant/tests/live.rs) |
| Null on either side of a negated comparison, nullable equality and disjunctions with an unsupported branch | [Columnar pruning tests](../storage/linqr-store/src/columnar/mod.rs) |
| A distance predicate blocks native ranking. A partially supported metadata filter keeps its remaining work visible on the relation. | [Vector planning tests](../storage/linqr-store/src/vector/mod.rs) |
| Named rules retain independent thresholds across composition. A 131-row batch agrees with single decisions. A separate batch reports the first diagnostic error before later overflow. | [Policy composition](../core/linqr/tests/frontend_parity.rs), [error order](../integration/tests/semantic_laws.rs) |
| A policy with 512 valid declarations exceeds the combined rule’s expression budget. Both a reviewed count and a bound source refuse the read on empty and nonempty inputs. | [Refused scopes and mask order](../core/linqr/tests/semantic_order.rs) |
| An unconditional finding cannot hide a warning’s field demand. A narrower grant refuses it before a read or access event. Combined grants protect presented values in both orders. | [Audit permissions](../core/linqr/src/guard/tests.rs), [presentation](../integration/tests/guard.rs), [scoped SQLite and live MongoDB](../integration/tests/policy.rs) |
| A reviewed sum agrees across memory, SQLite and refreshes. A repeated wire page makes two reads and one delivery. Direct and routed edits agree with fresh snapshots, including across revision gaps. | [Questions](../integration/tests/questions.rs), [keyed changes](../integration/tests/keyed_changes.rs), [wire projections](../adapters/linqr-wire/tests/wire.rs) |
| Removing overlapping subscriptions preserves other filters and cloned routers. A routing error leaves only verified matches in the output buffer. | `core/linqr/src/router.rs` |
| Scalar, keyed and window streams share a finite collector and yield at the same poll budget | `adapters/linqr-stream/src/changes.rs`, `adapters/linqr-stream/tests/{feed,keyed,window}.rs` |
| Key moves, repeated edits, duplicate detection, final batch capacity and clone counts | `adapters/linqr-stream/tests/keyed.rs`, `integration/tests/keyed_changes.rs` |
| `#[rules]` (`#[must]` / `#[should]`), `Policy<T>`, `Guard`, `Permit<'_, T>`, `verify` and `Router<T>` | `core/linqr/src/{policy.rs, guard.rs, verify.rs, router.rs}`, `integration/tests/{guard.rs, policy.rs, nullable_algebra.rs}` |
| A wildcard runs over four authorized candidates. Tests compare the split explanation with monitor counts, drop a cursor, retry after cancellation, and check how many rows were delivered before overflow. Opaque prices exercise guards, grouping and keyset reads. | [Shared local contract](../storage/linqr-conformance/src/local.rs), [generated candidate counts](../integration/tests/algebra.rs), [SQLite diagnostics](../adapters/linqr-sqlite/tests/local.rs) |
| A local join charges native rows across all branches and starts fresh for the next execution. A repeated key fits one batch probe but exceeds the same budget when probed again on a later cursor pull. | [Mixed SQLite and collection reads](../integration/tests/seam.rs) |
| A typed SQLx builder binds a rule after a caller parameter, refuses unchecked SQLite arithmetic before changing the statement, and executes against an uncommitted transaction. | [SQLx bindings](../adapters/linqr-sqlx/tests/transaction.rs) |
| Federated field pruning, checked projections for bounded counts and sums, duplicate and composite keys, signed zero, predicate short-circuiting, and windowed right inputs | [`integration/tests/seam.rs`](../integration/tests/seam.rs), [`core/linqr/tests/join_api.rs`](../core/linqr/tests/join_api.rs) |
| Federated joins and semi-joins stop after the last window row even if a filter rejects it. Tests cover chunk boundaries, sorting and grouping. | [`integration/tests/seam.rs`](../integration/tests/seam.rs) |
| Pages of grouped observations match an independently sorted result across ties and nullable composite keys. Repeated source keys still block entity seeks. A masked key blocks a cursor even when the projection hides it. | [History](../adapters/linqr-sqlite/tests/history.rs), [grouped properties](../integration/tests/algebra.rs), [provider cases](../storage/linqr-conformance/src/suites/pagination.rs) |
| Dynamic `ScalarRow`, backward column pruning, `page`, composite & `left_join`, `Rel<A, B>` | `core/linqr/tests/join_api.rs`, `storage/linqr-store/tests/*`, `adapters/linqr-wire/tests/wire.rs` |
| Capability profiles, cursor contracts and mutation checks across managed SQLite, SQLx SQLite, PostgreSQL 17 with and without `pgvector` queries, JsonDoc, MongoDB 9.0 (sync and async), Parquet, redb and Qdrant | `storage/linqr-conformance/tests/kit.rs`, adapter test suites |
| Absent limits add no stages. Zero yields no rows. Optional limits also work after projection and on related inputs. | [Plan algebra](../core/linqr/tests/plan_algebra.rs), [related inputs](../core/linqr/tests/joins_and_seek.rs) |
| A serialized clause declaration rebuilds the parser. Text, JSON strings and JSON values preserve scope, presentation and refusals. Prepared requests cannot change budgets. | [Codec manifest](../adapters/linqr-codec/tests/codec.rs), [external questions](../integration/tests/keyed_changes.rs), [compile failures](../adapters/linqr-wire/src/exec.rs) |
| A `linqr-wire` request of any JSON shape and a cursor of any bytes stay inside the `WireLimits` and the `Permit`, compared with a reference answer written in plain Rust | `adapters/linqr-wire/tests/properties.rs` |
| A caller's expression that can fail never runs on a row a mandatory scope hides: 30 query shapes under three scopes across Vec, SQLite, JsonDoc, PostgreSQL and MongoDB | `integration/tests/scope_oracle.rs`, `adapters/linqr-sqlite/tests/checked_stages.rs` |
| Results and first errors for all 6,174 sequences of one to three stages from 18 operations across Vec, SQLite, JsonDoc and single-branch sync and async federated reads (`all`, `count`, `exists` and cursors) | `integration/tests/algebra/stage_sequences.rs` |
| Independent Rust expectations and multi-oracle property tests across Vec, SQLite, JsonDoc, Parquet, redb, PostgreSQL, MongoDB and Qdrant | `integration/tests/algebra.rs`, `integration/tests/algebra/observable.rs`, `integration/tests/algebra/composed.rs` |
| File selection, live membership and startup | `adapters/linqr-fs/tests/files.rs` |

PostgreSQL reuses uniquely named tables across pooled connections, then drops
them at fixture teardown. MongoDB reuses collections
within each suite. The product, nested, grouped and join properties also
run on Parquet and redb. Qdrant uses a private collection for nearest
neighbors, cosine errors and optional vectors. Only explicit, nonblank test URIs authorize access.
An unselected optional service receives no probes. A selected service must work.
Fixture names include a random run identifier. Cleanup errors fail the suite.
`LINQR_REQUIRE_LIVE_DATABASES=1` requires PostgreSQL, MongoDB and Qdrant
for the complete algebra run. Use `--include-ignored` for adapter
reachability checks. Run the [SQLx checks](../adapters/linqr-sqlx/tests/live_pg.rs) to measure
nested decimal SQL size separately from query execution.

### Live topologies

Run `python -B scripts/check-shards.py` with Docker to create an isolated
MongoDB router, a configuration server and two single-member shards.
The [test](../adapters/linqr-mongodb/tests/sharded.rs) checks that both
shards contain rows and the collection keeps its UUID after replacement.
It exercises ordered page resumption, scoped wildcard completion and
overflow through the router. The script closes the cluster on exit.
Use `--release` for the optimized build.

The ARM64 workflow runs the native input contract and the PostgreSQL
suite on an ARM64 Linux runner. To repeat it on an ARM host, set
`LINQR_TEST_POSTGRES_URI` to a disposable PostgreSQL database and run

```sh
cargo test --locked -p linqr-store --no-default-features --test native_input
cargo test --locked -p linqr-sqlx --test live_pg -- --include-ignored
```

### Streaming resource measurements

How much of a report must you read to see the first sample? Run
`cargo bench --locked -p linqr-integration --bench streaming` for the small
check. Append `-- --full` for 2 GiB of generated payload per complete scan.
Allow several GiB of free memory for the sort. The [benchmark](../integration/benches/streaming.rs)
prints CSV and verifies both a complete traversal and a drop after one row.

The [input driver](../integration/upgrade/adapter.rs) produces one sample
at a time. Each contains two eight-byte integers and a 1 KiB or 16 KiB
string. Every row matches. The report selects the ID, reverses its order,
requests an exact total or counts samples at 8 and 65,536 sites.

| Shape | Input before first delivery | What drives peak memory |
| --- | --- | --- |
| Source order | One sample | The current row |
| Exact total | Entire scan | Buffered projected results |
| Reverse order | Entire scan | Rows retained for sorting |
| Count by site | Entire scan | Number of distinct sites |

`first_us` includes opening the query. `peak_heap_bytes` measures live bytes
requested from the Rust allocator above the starting level. `input_bytes`
counts the generated fields handed to the evaluator. These figures exclude
allocator overhead, database memory and network framing. The test requires
the source reader to close on drop without another read. Compare timings
on the same host and build profile. CI checks results and reads without a
wall-clock threshold.

### Documentation tests

`cargo doc --locked --workspace --no-deps` builds the public API reference.
`cargo test --locked --doc -p linqr` runs the core crate's Rustdoc examples and
the examples in [its README](../core/linqr/README.md) and bundled [SKILL.md](../core/linqr/SKILL.md).

Edit the agent skill in [skills/linqr](../skills/linqr). Copy `SKILL.md` and
`references/` into `core/linqr/` so the same relative links work in the
crate. Register new playbooks in [the doctest suite](tests/src/lib.rs).
Run `cargo test --locked -p linqr-doc-tests --doc` to test just the playbooks.

`cargo test --locked -p linqr-doc-tests` checks the [disk monitor tour](wiki/From-five-numbers-to-a-live-monitor.md)
against its [source](../examples/disk_monitor/src/main.rs). CI runs that program separately.
The guide tests run the other Rust examples in `README.md`, `docs/*.md`, and `docs/wiki/*.md`,
verify printed figures and tables, and check quoted diagnostics in [Read a compiler error](DIAGNOSTICS.md). See
[CONTRIBUTING.md](../CONTRIBUTING.md#documentation-wiki-and-skill-sync) for wiki
rendering, skill syncing, and release verification commands.

## Local checks for reusable questions

Run `cargo test --locked -p linqr --test ownership` for join offsets,
optional inputs, nested captures and aggregate slots. The tests compare
results with literal rows and ordinary Rust arithmetic. The unfused and
fused evaluators share expression evaluation and accumulator code, so their
agreement checks lowering and fusion. SQLite also shares the mean accumulator.
Independent expected values check the arithmetic itself.

Run `cargo test --locked -p linqr --test grouping --test joins_and_seek`
to compare totals on rows, projected values and joined pairs. The tests
check that a missing value still counts as a row, a field named `key`
stays distinct from `key()`, and a conditional measure reports division
by zero only when a selected row takes the failing branch.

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

- [Typed questions](../integration/tests/questions.rs) compare the same saved sum on
  a collection, direct and worker-backed SQLite, and a feed. Compiler tests reject
  [implicit materialization](../core/linqr/tests/ui/query_needs_a_terminal.rs)
  and [a synchronous attempt to unwrap a future](../core/linqr/tests/ui/async_answer_requires_await.rs).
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
- `adapters/linqr-sqlite/src/driver/mod.rs` checks the 32-row batch bound over 128
  and 100,000 rows, worker reuse and prompt cancellation of a queued job.
  `checked_stages.rs` interleaves readers and nested queries at 1, 2, 31, 32,
  33, 34, 64, 65 and 97 rows. SQLite may use additional memory for sorting or window functions.
- The [rule change example](COMPATIBILITY.md#running-the-local-examples) replays a generated
  ticket through two filters and checks the Vec, SQLite and feed results against
  ordinary Rust. The [quicksheet](QUICKSHEET.md) gives the individual calls.

## Measured cost of capture

Run `cargo bench --locked -p linqr-integration --bench frontends` and
`cargo bench --locked -p linqr-integration --bench capture_allocations` to measure
plain-closure and `q!` capture latency and heap allocation counts per plan shape.
The allocation probe also asserts zero allocations across 1,000 warm Vec calls
for each of five operations. Bind a saved rule and test existence, ask
saved existence, first-row and sum questions, and find a row by key.
The fixture has one matching row.
These checks exclude capture, initialization, observers and output collections.
A separate comparison checks that 32 signal-driven refreshes of the saved Vec
search allocate no more than the initial watch and its collected answer.

The text checks compare a trimmed 4 KiB UTF-8 string with a bound parameter.
For 1,000 calls each, the native string, borrowed scalar and native text
slice must compare with zero allocations. The same check covers byte slices
and `Vec<u8>` columns. These measurements cover the evaluator with the input
already resident. They exclude retrieval, parsing and decoding the source.
Measuring the parameter's byte length must also allocate nothing. Returning the
trimmed string must allocate once per call. [Expression tests](../core/linqr/src/ir/eval/pipeline.rs)
check which buffer survives a conditional, a fallback or a trim and which
failure wins when a field and a parameter are both invalid.

For membership, the benchmark captures 1,001 independent plans before
counting allocations. It uses one for warmup and prepares the rest once
each. A list of 32 strings must cost the same number of allocations as a
single string, with at most two per plan.

The same benchmark runs a saved dynamic projection over one ticket. Returning
its numeric ID once or 64 times must take the same number of allocations,
at most one result vector and one scalar buffer per call. Repeated IDs isolate
the cost of row width from the cost of copying strings or byte arrays.

## The open-tickets benchmark

Run `cargo bench --locked -p linqr-integration --bench open_tickets -- --plan-reuse`
(and `-- --hit-positions`, `-- --questions`, or `-- --mongo`) to compare 64-row bitmask
scans, first-hit prefix seeking, saved plans, and checked server-side aggregations against
native Rust iterators and handwritten database queries.

### Local measurements

Use `cargo bench --locked -p linqr-integration --bench open_tickets -- --polling`
to measure a direct first hit, a saved sum over 100,000 rows, a watch over
one matching row with 32 signals and the size of the SQLite sum future. The SQLite portion runs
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

| Vec operation | Rust iterator | Plain closure | `q!` | Saved rule | Saved question |
| --- | ---: | ---: | ---: | ---: | ---: |
| First ticket matches | 0.6 ns | 210.3 ns | 103.2 ns | 44.0 ns | 31.9 ns |
| No ticket matches | 29.14 µs | 23.34 µs | 25.79 µs | 23.89 µs | 21.08 µs |
| Sum open points | 50.25 µs | 85.61 µs | 86.52 µs | 82.99 µs | 92.94 µs |

A saved rule still builds its terminal. A saved question includes the terminal.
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
| First artifact lookup and execution | 2.50 ms | 2.50 to 2.51 ms |
| Warm saved question | 2.47 ms | 2.41 to 2.52 ms |
| Handwritten SQL with `_linqr_sum_i64` | 2.45 ms | 2.43 to 2.49 ms |
| Built-in `SUM` on these in-range values | 2.21 ms | 2.20 to 2.28 ms |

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
and `CARGO_INCREMENTAL=0` in an [isolated target directory](../CONTRIBUTING.md#build-artifacts)
for each configuration, repeating once before cleanup.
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
the untimed oracle validation suite alone. The timing flags `--refreshes-1k`, `--refreshes-100k`
and `--warmup` leave the validation schedule unchanged.

- Toolchain and host: `rustc 1.100.1 (20ddd0171 2026-11-25)`, `x86_64-windows`, `bench` (`release`) profile.
- Balanced steady-state fixture (`--workload steady`): `Ticket { id, tenant, open, points, category, assignee, secret_note }` at `1,000` and `100,000` rows. Per 1,000 rows per tenant: 40 open rows with `points >= 12`, 10 open rows spread across `8..=11` (stable threshold band giving 50, 47, 44, 42, and 40 matches per 1,000 rows at thresholds `8..=12`), and 450 closed rows. Every refresh rotates disjoint cohorts while keeping every subscriber's matched cardinality constant:
  - Write mix (per tenant): 60% visible deltas split equally across entries (20%), modifications (20%), and exits (20%), plus 40% hidden-only writes (`secret_note` and unselected/constantly-veiled `assignee`) on matching rows.
  - Per-refresh counts: sparse writes 10 total rows (1 entry, 1 modification, 1 exit, 2 hidden-only per tenant = 3 visible deltas/subscriber). Dense writes 10% (100 rows at 1k -> 10/10/10/20 per tenant; 10,000 rows at 100k -> 1,000/1,000/1,000/2,000 per tenant).
- Validation (`--validate`) compares the ordered wire deltas and reconstructed maps from full refresh, shared acquisition, and `Router` + `KeyedView` against an independent Rust map on each validation tick. The ten profiles cover both tenants and all thresholds `8..=12`. At 1k rows the validator runs 15 sparse and 50 dense ticks. At 100k it runs seven sparse and three dense ticks. Fresh authorized `KeyedSelection` queries cross-check each 1k tick and the final tick of each 100k run. The typed smoke checks exercise two subscribers at 1k rows and check the batch mix and cardinality. SQLite runs in the measurement sweep. A 50-tick 1k dense run verifies closed-pool wraparound (50 key re-entries), and a negative check confirms a skewed `0/3/0` batch with the right total delta count (3) and unchanged cardinality (50) is rejected.
- Measurement boundaries: fixture mutations, synchronized warm-up (`1` tick default), oracle checks, and final reference checks all run outside timed intervals. A separate memory pass tracks net and peak heap allocations from the end of fixture setup and stops tracking before constructing reference maps (and pauses tracking around slow-reader burst snapshot setup/drop). CDC consumes already-available before/after pairs; update latency covers the entire subscriber group; at 7 or 15 measured samples, nearest-rank p95 equals the maximum observed latency (`max upd`), so treat maxima as workload-specific observations rather than stable tail estimates.

For the in-memory wire comparison, `wire-full` clones the entire input per subscriber. `wire-shared` filters by tenant once per revision and shares that tenant's immutable sample. Each subscriber still applies its own authorized query. The timing difference includes the cost of copying rows and the reduction in rows scanned. It does not isolate the effect of sharing alone.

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

### Wire ablation study

Run `cargo bench --locked -p linqr-integration --bench keyed_subscriptions -- --ablate`.
Use `--ablate --quick` for a 1,000-row, 10-subscriber smoke check. The full run below
uses 100,000 rows, 50 subscribers, one warm-up and seven measured revisions.
Each cell is median update time for the whole group. Every case delivered 50 baselines
and 350 measured batches. All four snapshot paths use the same watcher and authorized
selection. The validator also compares every key-only operation with its full presentation.

| Input strategy | Sparse, identical | Sparse, distinct | Dense, identical | Dense, distinct |
| --- | ---: | ---: | ---: | ---: |
| `wire-full` | 726.26 ms | 718.20 ms | 890.73 ms | 1027.45 ms |
| `wire-arc` | 285.42 ms | 268.34 ms | 446.20 ms | 509.51 ms |
| `wire-shared-all` | 291.18 ms | 281.91 ms | 463.21 ms | 448.98 ms |
| `wire-shared` | 260.53 ms | 250.45 ms | 427.18 ms | 408.40 ms |
| `wire-cdc` | 539.6 µs | 576.8 µs | 850.05 ms | 910.10 ms |
| `wire-cdc-key` | 430.4 µs | 489.3 µs | 1245.62 ms | 729.85 ms |

- **Copy cost.** `wire-full` copies all rows on each subscriber read. `wire-arc` borrows the same
  immutable revision through an `Arc`. Both record 400 reads and scan the same input. With
  identical grants, removing the copies accounts for 441 ms of the 466 ms difference between
  full and tenant-shared sparse refreshes.
- **Cache cost.** `wire-shared-all` materializes one unfiltered copy per revision inside the
  trusted host. It records eight acquisitions and retains about 9 MiB more than `wire-arc`.
  With identical grants the borrowed input was faster for both densities. Each subscriber
  still binds its own selection. A shared input never grants access to another tenant.
- **Tenant filtering.** `wire-shared` materializes only the relevant tenant's rows, halving the
  input each subscriber scans. With distinct grants the host builds two samples per revision.
  The read counter measures sample acquisitions, excluding warm-up, and says nothing about
  per-subscriber projection cost.
- **Previous values.** `wire-cdc-key` extracts only the checked schema key from an already
  matched old row. The fixture has infallible projected fields and a validated, unveiled key.
  New rows still undergo full presentation. This benchmark shortcut skips 4,000 old JSON
  projections per subscriber on a dense tick. It cannot establish equivalence for arbitrary
  fallible fields or application-defined veils.

Repeat just the CDC pair in reverse order with `--ablate-cdc`. Sparse medians were
467.9 µs versus 542.0 µs with identical grants and 466.2 µs versus 542.2 µs with
distinct grants (key-only first). Dense medians were 765.73 versus 845.06 ms
and 777.73 versus 820.69 ms, respectively. The identical-grant dense result
reversed between runs. With just seven samples, the data supports a consistent
sparse improvement on this fixture and leaves the dense benefit uncertain.
Tenant-shared refresh beat both CDC variants on both dense grant sets.

The [mixed-input property test](../integration/tests/keyed_changes.rs) checks 96 histories.
It compares direct edits with routed edits and ordered deliveries from continuous
CDC, complete reads and alternating inputs. It injects a gap, compares replacement
baselines and checks the materialized views against fresh authorized queries.
A [two-listener test](../integration/tests/keyed_changes.rs) routes the same
assignment to a clear and a veiled selection. Both advance to revision two.
Only the clear listener receives a batch. [Presentation tests](../adapters/linqr-wire/tests/wire.rs)
distinguish a hidden non-finite value from an invalid projected value. The benchmark’s `--validate` run
compares full-image and key-only deliveries against an independent map after
each revision. These inputs can stage different numbers of edits.
These checks establish correctness only. The table above excludes switching and reseeding costs.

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

- Sparse steady-state churn: given ready before/after pairs, `Router` + `KeyedView` keeps its large advantage under balanced churn at 100k x 50 subscribers: `437x` faster median on typed (`44.72 ms -> 102.3 µs`, `-22.6%` peak memory) and `1,344 to 1,408x` faster median on wire (`688 to 696 ms -> 489 to 518 µs`, `-9.6 to -10.2 MiB` lower peak).
- Dense steady-state churn (regression for CDC): when 10% of 100k rows mutate per tick at 5% selectivity (4,000 matching-row touches per tenant, including 2,000 hidden-only writes), CDC regresses behind full refresh and shared acquisition:
  - `typed-cdc` is `2.09x` slower than `typed-full` (`122.85 ms` vs `58.84 ms`) with `+56.2%` higher peak memory (`61.87 MiB` vs `39.60 MiB`).
  - `wire-cdc` is `1.62 to 4.70x` slower than `wire-shared` (`969.70 to 2213.48 ms` vs `470.70 to 600.07 ms`, and slower than unshared `wire-full` on identical grants) with `+54.3 to +61.7 MiB` higher peak memory (`424.92 to 456.06 MiB` vs `370.61 to 394.36 MiB`), because every matched `before`/`after` modification and hidden-only pair is presented twice (`8,000` presentations/sub vs `5,000` live rows in `wire-shared`) and staged into a `BTreeMap`.
- Shared acquisition trade-off: sharing one per-tenant immutable sample adds `+5.7 MiB` retained per active tenant (`+5.7 MiB` identical / `+11.5 MiB` distinct across two tenants on 100k rows, reclaimed immediately on last-subscriber drop). On 1k SQLite it loses at 1 subscriber (`237.4 µs` vs `77.2 µs` pushed-down `WHERE`), breaks even around 10 subscribers (`671.2 µs` vs `683.7 µs`), and wins at 50 subscribers (`2.87 ms` vs `3.70 ms`, `50x` fewer queries). On 100k in-memory wire subscriptions it cuts TTFA by `1.6 to 1.9x`, cuts sparse latency by `2.7 to 2.9x`, and is the fastest strategy for dense steady-state updates (`1.55 to 2.20x` faster than unshared full refresh).
- Startup baseline TTFA: routing 100k rows per row through `Router::route_into` is `3.8x` slower than `typed-full`'s vectorized scan (`286.67 ms` vs `75.06 ms`), and `wire-shared` (`433 to 562 ms`) beats both `wire-cdc` (`699 to 854 ms`) and `wire-full` (`840 to 950 ms`). Build initial baselines via vectorized collection scans or shared acquisition rather than per-row `Router`.
- Slow-reader coalescing: under 5 bursts of 32 signals arriving while refreshes yield `Pending`, keyed invalidation coalescing drops `90.6%` of redundant intermediate refreshes (`7,250` of `8,000` signals across 50 subscribers) while keeping retained memory flat (`291.85 MiB` at 50 subs) and converging to the exact final snapshot.

## Mixed subscription traces (M6.2)

How much does it cost to change inputs? The [shared-state comparison](#one-map-for-snapshots-and-cdc-m63)
runs the same switching rule with and without a private baseline rebuild
alongside three fixed approaches.

### Reproducing the comparison

```sh
cargo bench --locked -p linqr-integration --bench keyed_subscriptions -- --mixed
cargo bench --locked -p linqr-integration --bench keyed_subscriptions -- --mixed --reference
```

Use `--mixed --quick` for 1,000 rows and two subscribers. The default sweep uses
10,000 rows and 1, 10 and 50 subscribers. Override those dimensions with
`--rows` (a positive multiple of 1,000) and `--subs`. The reference run uses
100,000 rows, 50 subscribers and 5% visible. These measurements use
`rustc 1.100.1` on x86-64 Windows in the release benchmark profile.

The [host experiment](../integration/benches/keyed_subscriptions/mixed.rs)
runs five strategies over the same deterministic revisions. Both commands
print the individual trial totals. The M6.3 timings below include a stream
wrapper for snapshot-only reads. The harness now calls the same state directly
for all strategies. Compare strategies within a run.

| Strategy | Work per update |
| --- | --- |
| Borrow | Bind each authorized selection to the same borrowed slice and reconcile the complete answer. |
| Tenant | Copy one sample per active tenant, then run the same authorized selections and reconciliation. |
| CDC | Route the supplied row pairs and update `KeyedView`. Use the key-only control from the [wire study](#wire-ablation-study) on this infallible fixture. |
| Switch | Start with CDC. Use CDC when the current source write count is smaller than the previous visible row count per subscriber. Otherwise use Borrow. Rebuild the visible map on a switch. |
| Unified | Make the same choice as Switch. Keep one `KeyedView` and feed complete answers to `refresh`. |

The host makes one decision for the group using the current batch length and
the first subscriber's last delivered cardinality. All subscribers have equal
cardinality in this experiment. The decision cannot see future ticks, timing
results, or how many writes will survive authorization. On each change of
strategy, Switch copies each subscriber's own delivered map into a private
baseline at the previous revision, validates it and replaces the old map.
Both switching strategies keep the router registered while using snapshots.
The consumer sees only the next visible change.

Each trace starts with a fresh vectorized baseline. Sparse revisions change ten
rows and dense revisions change 10% of the source. The mixed traces have six of
each. Blocks runs three sparse, six dense and three sparse revisions (two switches).
Alternating starts sparse and switches eleven times. The all-sparse and all-dense
controls run twelve updates each. The stable threshold band sets visibility at
5% or 10% without changing the churn cohorts. Subscribers alternate between two
tenants, one projecting category and one projecting a veiled assignee.

Each strategy first replays the entire trace against an independent Rust map.
This checks the baseline, exact ordered deltas, suppression and reconstructed
views. A separate validation trace includes a hidden-only update and a missing
revision. A gap requires an authorized replacement baseline. The CI
`--validate` run also exercises that trace.

### Measured work

Trial totals include startup through initial delivery, followed by twelve
group updates. Timers include policy selection, in-memory acquisition, routing,
presentation, validation, reconciliation, switching and application to the
consumer maps. Both the immutable revision and its before/after pairs are ready
when timing starts. Fixture mutation, external I/O, log production, oracle
checks and final teardown are outside these totals. A separate allocator pass
measures peak live bytes above fixture setup.

Five timed trials rotate the order so each strategy occupies every position
once. Each metric is a median across trials. Component medians need not sum to
the median total. The two runs cover 26 cases and 650 timed replays.

### One map for snapshots and CDC (M6.3)

Reusing the view reduced median total time in all 14 mixed comparisons
against rebuilding. It beat the fastest fixed strategy in 11 of those cases. At 100,000
rows the advantage over fixed strategies held across all five trials in
both orders. Smaller inputs give a clear counterexample to the host rule.

The only decision that differs between Switch and Unified is how to carry
state across a change of input. Switch rebuilds the comparison map from the
listener's map. Unified calls `refresh` or `advance` on the same
state. Both still pay for validation, delivery and application to a separate
listener map. A dense snapshot can rebuild the map during reconciliation.
Unified removes the extra copy on a switch.

#### Mixed traces at 10,000 rows

Group totals in milliseconds include the initial delivery. The last column
compares Unified with the fastest fixed median in that row. Positive means slower.

| Subs | Visible | Order | Borrow | Tenant | CDC | Switch | Unified | Difference |
| ---: | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 5% | blocks | 9.31 | 13.40 | 6.45 | 6.83 | 6.10 | -5.5% |
| 1 | 5% | alternating | 9.07 | 12.59 | 6.05 | 9.75 | 5.98 | -1.1% |
| 1 | 10% | blocks | 13.21 | 16.63 | 6.54 | 9.97 | 8.15 | +24.6% |
| 1 | 10% | alternating | 13.00 | 16.70 | 6.51 | 16.93 | 8.15 | +25.1% |
| 10 | 5% | blocks | 92.68 | 91.43 | 63.08 | 66.34 | 60.19 | -4.6% |
| 10 | 5% | alternating | 91.88 | 92.79 | 63.62 | 105.46 | 58.27 | -8.4% |
| 10 | 10% | blocks | 158.95 | 155.75 | 102.00 | 118.96 | 92.88 | -8.9% |
| 10 | 10% | alternating | 207.45 | 160.51 | 93.82 | 266.15 | 112.31 | +19.7% |
| 50 | 5% | blocks | 558.74 | 504.75 | 446.70 | 430.15 | 370.05 | -17.2% |
| 50 | 5% | alternating | 499.89 | 524.48 | 491.48 | 779.57 | 382.59 | -22.2% |
| 50 | 10% | blocks | 1184.42 | 1018.50 | 694.15 | 662.99 | 499.35 | -28.1% |
| 50 | 10% | alternating | 811.11 | 834.04 | 810.01 | 1179.60 | 561.46 | -30.7% |

CDC was the fastest fixed strategy in all twelve rows. Unified led it by
median in nine, but eight of those nine trial ranges overlapped. In the
50-subscriber alternating case at 10% visibility, for example, CDC took
513 to 1,925 ms and Unified took 463 to 1,623 ms. In the all-sparse control, CDC, Switch and Unified all follow the same path.
The spread in their totals gives a sense of run-to-run variation.

With one subscriber and 10% visible, fixed CDC beat Unified in every trial
in both orders. Unified took about 25% longer and peaked at 2.03 to 2.04
MiB against CDC's 1.74 MiB. Avoiding the transfer removes one cost, but
the host can still choose the more expensive input.

#### Reference traces at 100,000 rows

50 subscribers, each seeing 5% of the rows. All times are milliseconds.
Reseed is part of Updates. Worst is the median slowest group update.

| Order | Strategy | Switches | Startup | Updates | Reseed | Worst | Total | Peak MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| blocks | Borrow | 0 | 505.51 | 4476.96 | 0.00 | 493.39 | 4965.04 | 299.69 |
| blocks | Tenant | 0 | 506.60 | 4265.74 | 0.00 | 476.50 | 4774.41 | 310.79 |
| blocks | CDC | 0 | 502.63 | 4251.67 | 0.00 | 746.47 | 4793.25 | 437.07 |
| blocks | Switch | 2 | 514.05 | 3402.58 | 525.66 | 735.70 | 3921.54 | 300.05 |
| blocks | Unified | 2 | 500.25 | 2702.34 | 0.00 | 468.08 | 3211.55 | 299.87 |
| alternating | Borrow | 0 | 478.87 | 4512.66 | 0.00 | 530.76 | 4984.80 | 299.69 |
| alternating | Tenant | 0 | 494.40 | 4312.00 | 0.00 | 512.58 | 4821.57 | 310.79 |
| alternating | CDC | 0 | 506.14 | 4224.64 | 0.00 | 770.60 | 4829.51 | 437.07 |
| alternating | Switch | 11 | 498.14 | 5633.69 | 2731.53 | 804.80 | 6131.82 | 300.38 |
| alternating | Unified | 11 | 486.42 | 2824.61 | 0.00 | 535.41 | 3300.07 | 299.87 |

Unified cut total time by 32.7% for blocks and 31.6% for alternating
against Tenant, the fastest fixed median in both cases. Across both orders,
the slowest Unified trial took 3.55 s and the fastest fixed trial took 4.55 s.
Against Switch, Unified saved 18.1% with two switches and 46.2% with eleven.
Peak heap stayed near 300 MiB for both switching strategies. Fixed CDC
peaked at 437 MiB.

A shorter total does not guarantee the fastest individual refresh. On the
alternating trace, Tenant had a lower median worst update than Unified
(513 versus 535 ms). These are synthetic, in-memory traces on one host
with both inputs already available. The results support sharing state
when inputs change. They do not establish a general switching threshold.

## Host policy (M6.4)

**Keep input selection with the host.** Two hosts can have the same update count
and visible result size yet face very different read costs. A complete answer may
already be in memory, require a full database read or come from an indexed subset.

```sh
cargo bench --locked -p linqr-integration --bench keyed_subscriptions -- --policy
```

The [experiment](../integration/benches/keyed_subscriptions/policy.rs) replays
two new traces over 10,000 tickets with 2 and 16 subscribers. Both traces have
the same write histogram. The first changes 10 rows, then 8%, 9%, 2%, 5%,
10%, 8%, 9%, 10%, 3%, 6% and finally 10 rows. The second changes 8%, 9%, 10%,
8%, 9%, 10 rows, 2%, 5%, 3%, 10%, 6% and 10 rows. At an 8% threshold the
snapshot runs last two and four revisions or five and one. Each revision uses
the same balanced entries, modifications, exits and hidden writes as the
[steady workload](#keyed-subscription-measurements-m4).

The fixed choices are a shared complete read (Borrow), one read per active
tenant (Tenant), and ordered changes (CDC). All use the same keyed state.
The host receives the current revision and write count before acquisition.
Two rules choose CDC below a threshold and Borrow otherwise.

- **First** (`Unified` in the output) uses the previous visible row count of
  the first subscriber, as in M6.3.
- **Mean** uses the average across the group. It compares total visible rows
  with writes times subscribers, without rounding.

Equal-size results expose 6% of the source to each subscriber. The asymmetric
cases pair a 4% result with a 12% result, then reverse registration order.
Each subscriber keeps its own tenant filter and projection. Reversing the
same group changes First from 4 to 12 CDC reads out of 12. Mean always uses
6. The equal-size control gives both rules the same 5 CDC reads.

### What the host pays for

| Mode | Snapshot acquisition | CDC acquisition |
| --- | --- | --- |
| Ready | Borrow the source slice or copy tenant samples | Borrow ready pairs |
| Full | Read the full revision or the two tenant partitions from SQLite | Read ordered before and after images from SQLite |
| Filtered | Use a partial SQLite index for the common predicate `open AND points >= 8`, then apply each authorized selection | Same log read as Full |

SQLite runs in memory. The fixture stores the same revisions and changes once
per independent input. Timed trials fetch and decode only the chosen input.
Startup includes the first read and delivery. Update time includes acquisition,
decision, routing, validation, reconciliation, application and disposal of the
read buffers. Read time below is the acquisition portion of updates. Source
writes, notification production, external I/O and final teardown are excluded.
Peak measures Rust heap above the fixture in a separate pass. SQLite's native
allocations are outside that counter.

Each case has an untimed rehearsal against the independent Rust map and five
timed trials per strategy in rotated order. `--validate` checks the decisions,
selected source sizes, exact log pairs, ordered changes and resulting views.
`--policy --quick` runs at 1,000 rows and two subscribers.

### Results

The release run covered 36 cases and 900 timed replays on one Windows
x86-64 host with Rust 1.100.1. CDC had the lowest fixed median in every
case. First beat that median 13 times and Mean did so five times. All
those trial ranges overlapped. First had 10 regressions and Mean had 12.
Wide-first groups always use CDC under First, so a difference there
measures run-to-run variation and decision overhead.

Each row summarizes 12 cases. The comparison for each case is the fixed
strategy with the lowest median total in that case. Wins count lower median
totals. Clear wins require all five totals below every trial of that fixed
strategy. A regression requires a median over 10% higher with non-overlapping
ranges. A single such regression rules out a default. Percentage columns
are medians of the per-case differences against that same fixed strategy.
Worst compares the median slowest update per trial. Negative values favor
switching.

| Source | Rule | Wins | Clear wins | Regressions | Total | Worst | Peak |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| ready | First | 3 | 0 | 2 | +6.5% | -0.5% | -3.9% |
| ready | Mean | 1 | 0 | 2 | +12.2% | +13.1% | -8.1% |
| full | First | 2 | 0 | 7 | +56.7% | +59.6% | 0.0% |
| full | Mean | 0 | 0 | 9 | +37.4% | +58.3% | +1.1% |
| filtered | First | 8 | 0 | 1 | -0.2% | -6.0% | -3.8% |
| filtered | Mean | 4 | 0 | 1 | +4.8% | +0.7% | -8.4% |

### One decision with three acquisition costs

Two subscribers, narrow result first, two then four dense revisions. Times
are milliseconds for the group. Peak is MiB.

| Source | Strategy | CDC reads | Read | Total | Worst | Peak | Total range |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| ready | CDC | 12 | 0.00 | 21.50 | 2.75 | 2.61 | 19.38 to 24.16 |
| ready | First | 4 | 0.00 | 31.13 | 3.71 | 2.77 | 29.35 to 32.50 |
| ready | Mean | 6 | 0.00 | 30.34 | 3.82 | 2.80 | 19.37 to 30.87 |
| full | CDC | 12 | 4.74 | 27.62 | 3.35 | 3.78 | 20.55 to 35.73 |
| full | First | 4 | 24.52 | 54.93 | 7.52 | 4.16 | 50.71 to 70.31 |
| full | Mean | 6 | 16.86 | 43.11 | 6.40 | 4.19 | 37.40 to 47.39 |
| filtered | CDC | 12 | 3.63 | 18.53 | 2.34 | 2.79 | 18.20 to 19.15 |
| filtered | First | 4 | 9.22 | 26.20 | 2.92 | 3.12 | 25.95 to 28.50 |
| filtered | Mean | 6 | 7.72 | 24.07 | 3.03 | 3.15 | 23.34 to 24.31 |

Mean makes the same six snapshot choices across all three sources.
Its update reads cost less than 0.01 ms with ready inputs, 16.86 ms
with full SQLite reads and 7.72 ms with the indexed predicate. Neither
the write count nor the previous result sizes distinguish those costs.

These holdouts use smaller groups and different write densities than the
100,000-row M6.3 reference. They show why that result alone cannot justify
an automatic threshold. They do not establish CDC as the best choice for
a source that has to produce the log on demand.
