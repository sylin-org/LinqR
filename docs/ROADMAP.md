# Implementation roadmap

## Prelude migration for 0.4.3

Previously a smaller resumed pull could deliver retained rows without another
source poll. Sources can now implement `AsyncCursor::check_delivery` to validate
each nonempty delivery. Existing implementations accept delivery by default.

| Before | Now | Lifetime |
| --- | --- | --- |
| `query.rows()` | `query.stream()` | One traversal, `next()` or `pull(n)` |
| `query.pages(n)?` | `query.chunks(n)?` | One traversal, fixed batches |
| `query.seek_after(None, n)?` | `query.page(n).run()?` | One blocking page |
| `query.seek_after(cursor.as_ref(), n).await?` | `query.page(n).after(cursor).await?` | One async page |
| `plan.seek_after(cursor.as_ref(), n)` | `plan.page(n).after(cursor)` | A detached question |
| `page.next_cursor` | `page.next` | Opaque token for the next request |

The Rust batch type is now `Chunks`. The wire format retains `next_cursor`.
For one-based jumps use `.page(n).number(i)`. Request the full count with
`.page(n).with_total()`. See [ADR 0064](adr/0064-traversal-and-pages.md).

## M15 priorities

[Implemented work](#shipped-milestones) · [Deferred work](#deferred-work) · [Known verification gaps](#known-verification-gaps) · [Path to 1.0.0](#path-to-100)

Use the [quicksheet](QUICKSHEET.md) as the working API during [Prelude](../VISION.md#prelude).
Earlier milestones record design choices and migrations. The [query reference](QUERY.md)
and [provider matrix](PROVIDERS.md#conformance-matrix) describe what callers can rely on.

M15 asks whether two ways of requesting the same answer agree on the rows,
the first error and the work a reader can observe. The references below
identify defects (D), risks (R) and opportunities (O) from the architecture
review of [23ca288](https://github.com/sylin-org/LinqR/tree/23ca288).
Each milestone starts with a small answer calculated independently of LinqR.
Exercise both frontends, the relevant provider capabilities and a deliberately
wrong implementation before trusting agreement between evaluators.

### M15.1 Analytic window results

**Implemented.** Which previous price should a report show? A flag on today's row can
choose between yesterday's prices. A flag on yesterday's row can instead
choose which price enters the history. Those requests give different answers.

- **D1** Window functions, frames, offsets and inputs stay fixed across capture.
  A row-dependent choice used to keep the last replay's function or move the
  condition inside the window. Ambiguous choices now fail capture with
  `InvalidOperands`. [Choose the input](QUERY.md#row-preserving-analytic-windows)
  with `w.value(...)` or the result in a following `select`. A checked condition
  must run even when the two outcomes are identical.
- **D2, D6** For units 1, 2, 3, PostgreSQL used to return each unsigned
  input as its own sum. It now returns running totals 1, 3, 6 and partition
  totals 6, 6, 6. It checks every prefix of running and full-partition
  Decimal sums and refuses other Decimal sum frames on strict reads.
  Boolean extrema ignore nulls. JsonDoc uses the shared mean for floating
  values and preserves exact addition for integer inputs.

[Provider certification](../storage/linqr-conformance/src/suites/analytic.rs)
detects sums evaluated over one row. [Generated reports](../integration/tests/algebra.rs)
check both ways of choosing a price against an independent calculation.
[PostgreSQL](../adapters/linqr-sqlx/tests/live_pg.rs) and
[JsonDoc](../adapters/linqr-jsondoc/tests/conformance.rs) exercise overflow,
nulls and precision at the storage boundary.

### M15.2 Which rows survive

Choose one result per team after sorting by descending ID, then by score
within each team. Tied scores must retain the earlier order.

- **D3, R2** Carry inherited tie breakers into group windows. Keep peer
  ranking separate. Establish where bindings can promise unique keys and use
  repeated-key mode for history. Check continuation with repeated IDs.
- **D4** Extract join keys only across safe predicates. With mismatched IDs
  and a zero divisor, a leading division fails and a leading equality guards
  it. Check ordinary joins, membership and federation.
- Use the existing partial-order comparator in generated tests whenever the
  output reveals the keys. Swapping ties is legal. Reversing two keys fails.

### M15.3 Evaluation and type guarantees

The first accepted row overflows. The next row fails its filter. Return the
overflow unless a real barrier has to consume the filter first.

- **D5, D11** Deliver selected rows directly to checked consumers. Verify
  local batches, the independent first-group oracle, document stages and
  SQLite sums. Retain required checks on shifted operands, discarded
  partition keys and redundant sort keys.
- **D7, D8** Preserve row ownership through prepared seeks and composition.
  Keep computed rows out of the borrowing executor. Align typed and dynamic
  measure eligibility, including nullable extrema. Duration sums stay valid.
- **D10, R6** Check endpoint meaning and provider widths before execution,
  including large shifts, empty frames and constant document ranks. Define
  how to judge floating means under cancellation before changing rounding.

### M15.4 Streaming and recovery

A reader can cancel while a filter is still rejecting inputs. Report every
inspected candidate once and only the outputs actually delivered.

- **D9, D12, R7** Carry the feed allowance across ready rows, flush input
  progress on suspension and bound tally arithmetic. Test ready callbacks,
  interrupted pulls, resumption and exhaustion at the counter limit.
- **R1, R3** Pin each in-memory Parquet dataset once per request. Interleave
  replacement with a self-join and require the aliases to agree. Release cache
  locks before disposing of evicted artifacts that may inspect the cache.
- **R5, O3** Separate atomic listeners from independent recovery. Preserve
  identity and revision floors through lost baselines. Represent only reachable
  keyed states if that removes duplicated recovery decisions.

### M15.5 Work proportional to the request

Measure visits, transfers and accumulator steps on fixed answers. Keep an
optimization only when it removes work without changing checks or delivery.

- **R4** Import a shared expression once per field mapping and generation.
  Doubling the same expression repeatedly should grow visits linearly.
- **O1** Reuse fixed right inputs for membership within a traversal. Charge
  every actual transfer and preserve keyed probes.
- **O2** Count clipped frames by length and reuse full-partition answers.
  Compare a single large partition with many small ones. Keep ordered checks
  on running and sliding totals.

## M14 priorities

### M14.1 Result order and pagination

**Implemented.** A report counts observations by site and sensor. Several
sensors have the same count, and some readings have no sensor. Ordering by
count, site and sensor lets the reader page through every group exactly once
on unchanged input.

Storage used to require unique entity keys for every cursor. It now asks
for that guarantee only when the page relies on it. A complete group key
identifies each summary even if the observations repeat. A count alone or
a partial group key still fails. The [call and cursor format](QUERY.md#order-windows-and-keyset-pagination)
stay the same.

[Generated reports](../integration/tests/algebra.rs) compare both frontends
with independently ordered pages. [History tests](../adapters/linqr-sqlite/tests/history.rs)
cover hidden keys, permissions and candidate limits. [Provider certification](PROVIDERS.md#conformance-matrix)
checks that a resumed page filters the completed groups and respects null order.

### M14.2 Bounded local execution conformance

**Implemented.** Four authorized products reach a wildcard filter. Two
match. An allowance of four returns both. At three, the reader can receive
the first match before the fourth candidate closes the cursor with an error.
Dropping the cursor after one match reports a cancellation instead.

These checks used to live in the SQLite adapter. The [shared contract](../storage/linqr-conformance/src/local.rs)
runs on both timing families. It checks native refusals, store-enforced
scopes, opaque decoding, the first observable error, and the work reported
by `explain()` and `Monitor`. [Generated queries](../integration/tests/algebra.rs)
compare windowed results and candidate counts with a Rust iterator.

Query syntax and execution are unchanged. Synchronous fixtures that support
splits implement `SplitStoreFixture` once in place of `StoreFixture`.
[Certification](ADAPTERS.md#verify-before-claiming-support) keeps native and
budgeted reports separate. Code constructing a `TckReport` directly supplies
`local_budget` (`None` for native runs).

### M14.3 Streaming resource benchmarks

**Implemented.** A reader opens a report for one sample ID and can close it
after the first delivery. The [streaming benchmark](VERIFICATION.md#streaming-resource-measurements)
checks how much input that costs. An ordinary read consumes one row.
A reverse sort, grouping and an exact total all read the entire generated
source before the first delivery. Sorting 2 GiB of payload took over 2 GiB
of live heap even though the reader requested only IDs. Grouping costs
grew with the number of sites.

### M14.4 Provider parity

**Implemented.** What is the exact charge per unit? PostgreSQL and its
pgvector profile used to refuse decimal division. Both now return 2.5 for
10 divided by 4 and report `InexactDivision` for 10 divided by 3. The
[shared cases](../storage/linqr-conformance/src/suites/decimal.rs) check a
zero divisor, overflow and precision. [Generated invoices](../integration/tests/algebra.rs)
compare both frontends with integer arithmetic.

[Topology tests](VERIFICATION.md#live-topologies) cover a collection with
rows on two MongoDB shards and PostgreSQL on ARM64. The [provider matrix](PROVIDERS.md#conformance-matrix)
keeps the remaining refusals visible, including SQLx SQLite checked arithmetic
and MongoDB Unicode case folding.

### M14.5 Upgrade compatibility

**Implemented.** A reader saves a page cursor and updates its dependencies
before finishing the report. The [upgrade check](COMPATIBILITY.md#upgrading)
builds one application and one external input driver against the released
baseline and this checkout. Both directions preserve the managed SQLite
file, cursor, authorized results, error kinds and observed work.

Keep the tested calls, cursor round trip and `InputDriver` interface as
candidates for stabilization. The grouped pagination extension in M14.1,
`TckReport` field in M14.2 and native PostgreSQL operation in M14.4 are
intentional differences. This exercise covers one schema and one external
driver. Broader version and provider coverage remains part of the
[path to 1.0](#path-to-100).

## Invariant hardening

- [Ordered lookup results](adr/0063-key-requests-and-ordered-lookups.md) preserve
  the first position of each requested key and expose gaps to both frontends.
  A membership filter alone loses this information. The existing `find`
  terminal still returns the first matching row. `KeyRequest` lets a caller
  select separate single and batch results without new derive output.

- [Awaiting and refining bound queries](adr/0062-awaiting-and-refining-bound-queries.md)
  lets asynchronous callers write `query.await?` wherever they used
  `query.all().await?`. Synchronous queries still require a terminal.
  Sources can now accept choices on a bound query through `Refine` without
  reconstructing the plan or losing observers and permits.

- [Branching a bound query](adr/0061-reusing-bound-selections.md) requires
  cloneable input and delivery handles. [Core tests](../core/linqr/tests/query_clone.rs)
  cover deferred resolution, capture failures and scopes on both inputs.
  [Consumer tests](../integration/tests/bound_selections.rs) run one projection
  on SQLite and on a borrowed winner. They check both frontends, an unreadable
  unused field, composite key order, a changed title, deletion, revocation and
  a denied sort column in the original query. The consumer must compare the
  current score inputs and decide whether to deliver the row.

- [Provider fixtures](../integration/tests/relation_bindings.rs) use relation
  metadata to bind restricted inputs before the first stage. SQLite covers
  membership, retention, a global table, inner and left joins and both
  relationship filters. MongoDB covers one collection. Giving the reference
  evaluator unrestricted rows changes the answer. The fixtures rely on
  trusted mappings and globally unique IDs. They establish no enforcement
  guarantee for other drivers, nested document lookups or local completion.

- The blanket `PolicyExt::policy()` starts empty even when the concrete model
  declares rules. Use `T: DeclaredPolicy` and `T::declared_policy()?` to check
  the same declarations as a concrete caller. Duplicate codes now return
  `RuleError::DuplicateCode` at construction, including in one block.
  `#[linqr(no_policy)]` explicitly supplies an empty implementation.
  Both legacy `policy()` constructors are deprecated. Replace the blanket
  constructor with `Policy::<T>::new()` and the generated inherent constructor
  with `T::declared_policy()?`. The latter legacy constructor still panics on
  invalid declarations. Bare `#[must]` and `#[should]` use method-name codes.
  Derives, rules and `q!` accept a [library path](QUERY.md#domain-rules-permit-guards-and-standing-query-routing)
  for consumers using a renamed dependency or facade.

- Array element definitions used to lose column notes, and projection schemas
  alone could not identify the source of a renamed field. Elements retain their
  notes. Bound plans expose each forwarded leaf and the inputs of computed slots.
- A single unsupported operation used to prevent a native query from running.
  The default remains strict. On one relation, `dataset.locally(max_candidates)`
  lets a native prefix feed the shared input evaluator. Mandatory scopes stay
  with the provider, and exceeding the allowance fails the run.

- Keep the public columnar `dataset_name` fallback for `parquet.dataset`.
  The Parquet adapter re-exports this helper and uses it for default reads,
  writes and clears. Moving the spelling into the adapter would change direct
  callers' bindings. The generic `columnar.dataset` note always wins.

- `TckReport::is_compliant()` previously checked failures and the mandatory baseline. It now also requires evidence for every optional capability and checks the reported verified set against the outcomes.

- Managed SQLite, Parquet and Redb datasets now retain versioned logical schemas. Shared physical types alone no longer establish compatibility. Export legacy SQLite histories with their original mapping before rebuilding. Register untagged Parquet inputs with an explicit entity type and use `assert_schema::<T>` for independently verified legacy Redb buckets.

- A keyed wire read returns `KeyedAnswer`. Replace `CompleteSnapshot::with_revision(rows, rev)` with `answer.snapshot(source, epoch, Some(rev))`. Pass `&selection.identity(source, epoch)` before the revision to `advance` and `unchanged`. Manual reads use a retained `SnapshotIdentity` and `identity.assert_complete(rows, revision)`. A new source, selection or policy epoch requires a new baseline in a new view.

- `Date::start()` now returns `Option<Timestamp>`. Handle `None` for midnight outside the microsecond range. Wire timestamps apply the offset before checking this range.
- A failed measure update preserves the previous snapshot. A keyed view that loses its baseline retains its revision floor. Start a new view to change streams.

- History inputs preserve secondary ordering and refuse seeks that depend on a unique entity key. Mark other such datasets with `without_unique_keys()`.
- Parquet `clear` and `clear_named` now return `Result`. Propagate deletion failures with `?`.
- Parquet clear and replacement could delete or overwrite a file behind a registration. They now refuse on a collision. Call `unregister_named(name)` to expose the managed dataset before deliberately changing it.
- Qdrant refuses mandatory filters it cannot send exactly. Only authorized internal hosts may opt into `allow_host_scope_filtering()`. Approximate ranking could consume a limit before a local mandatory check. Such queries now scroll and apply scope before ranking.
- Cached compilers now require `'static` identity so two compilers with the same output type cannot share an entry.

- Use `PreparedAnswer::merge` for typed federation with the compiled take limit. The schema-free merger now preserves first encounter order for group ties. Wire sums accept durations.
- Conformance checks with known partial sort keys now use `rows_match_partial_order` to distinguish equal-key permutations from reversed key order.

## Shipped milestones

The records below link each milestone to its implementation or measurements.

| Milestone | Scope | Status | Record |
| --- | --- | --- | --- |
| M0 | Exhaustive `WireQuery` validation by answer shape | Implemented | [ADR 0057](adr/0057-complete-wire-validation-and-keyed-snapshot-reconciliation.md) |
| M1 | Reusable checked wire selections (`PreparedAnswer`, `KeyedSelection`) | Implemented | [ADR 0057](adr/0057-complete-wire-validation-and-keyed-snapshot-reconciliation.md) |
| M2 | Complete keyed snapshot reconciliation (`KeyedView`, keyed updates) | Implemented | [ADR 0057](adr/0057-complete-wire-validation-and-keyed-snapshot-reconciliation.md) |
| M3 | Standalone embeddable console & rule-review consumer | Implemented | [`examples/review_queue`](../examples/review_queue/) |
| M4 | Incremental keyed CDC (`KeyedView`), sealed `Router` subscriptions, shared acquisition benchmarks | Implemented | [ADR 0058](adr/0058-incremental-keyed-cdc-and-sealed-router-subscriptions.md), [measurements](VERIFICATION.md#keyed-subscription-measurements-m4) |
| M5 | Explicit-time sliding window counts (`Feed::window`) with live/replay parity | Implemented | [ADR 0059](adr/0059-explicit-time-sliding-windows-and-replay.md) |
| M6 | One visible state for snapshots and ordered changes. The host chooses acquisition. | Implemented | [Mixed traces](VERIFICATION.md#mixed-subscription-traces-m62), [host policy](VERIFICATION.md#host-policy-m64) |
| M7.1–M7.17 | Demand-driven selection, decoding, join multiplicity, result ownership and borrowed native fields | Implemented | [Execution](ARCHITECTURE.md#ordering-and-selecting-buffered-rows), [allocation checks](VERIFICATION.md#measured-cost-of-capture) |
| M8 | Shared execution for synchronous native readers and a provider with no compiler features | Implemented | [Decisions and checks](#m8--thin-adapters) |
| M9 | One permitted selection across snapshots, routed inserts and recovery | Reference example | [Integration walkthrough](#m9--integration-simplicity) |
| M10.1 | Typed answers on collections, synchronous stores, asynchronous stores and feeds | Implemented | [Asking](#m101--asking), [examples](SCENARIOS.md) |
| M10.2 | Named rules and calculations, reusable selections and questions | Implemented | [Naming](#m102--naming), [query guide](QUERY.md#rules-plans-and-questions) |
| M10.3 | Pairs, membership and per-parent tests from one relationship | Implemented | [Relationships](#m103--relationships), [query guide](QUERY.md#joins-and-relationships) |
| M10.4 | Validation, audits, evidence and access through rules and questions | Implemented | [Trust](#m104--trust), [examples](SCENARIOS.md#12-validate-a-batch-and-audit-stored-rows) |
| M10.5 | Source-directed pulls, pages, callbacks and progress | Implemented | [Execution](#m105--execution), [read examples](QUERY.md#reading-rows-and-pages) |
| M10.6 | Ask once, follow changes or count arrivals | Implemented | [Time](#m106--time) |
| M10.7 | Discover, compile and present permitted requests | Implemented | [Requests](#m107--requests) |
| M10.8 | Bounded local joins, mapped schema checks, SQL rules and shared provider execution | Implemented | [Providers](#m108--providers), [source guide](PROVIDERS.md) |
| M10.9 | Permission-aware discovery, parsing and keyed updates | Implemented | [Integration](#m109--integration), [review queue](../examples/review_queue/examples/follow.rs) |
| M11.0 | Smallest vocabulary across 79 consumer scenarios | Design study | [Name what travels](#m110--name-what-travels) |
| M11.1 | Reuse conditions, ask reviewed questions and compare visible edits directly | Implemented | [Semantic continuity](#m111--semantic-continuity) |
| M11.2 | Reuse named rules for selection, evidence and verification under sealed grants | Implemented | [Rules and authority](#m112--rules-and-authority) |
| M11.3 | Compare visible answers across direct edits, routed edits and complete reads | Implemented | [Time](#m113--time), [follow a queue](../examples/review_queue/examples/follow.rs) |
| M11.4 | Describe, parse and present the same permitted questions | Implemented | [External questions](#m114--external-questions), [console](wiki/Build-a-query-language.md) |
| M11.5 | Predict answers and write questions in an unfamiliar domain | Agent pass complete | [Independent use](#m115--independent-use), [observatory exercise](SCENARIOS.md#can-you-predict-the-observatorys-answers) |
| M11.6 | Remove duplicate ways to express limits, authority, JSON input and console clauses | Implemented | [Ablation](#m116--ablation), [quicksheet](QUICKSHEET.md) |
| M12.0 | Teach rules, questions and answers through a changing queue | Implemented | [Public documentation](#m120--public-documentation), [ticket tour](wiki/Home.md) |
| M12.1 | Give each operation one owner across totals, edits and rule differences | Implemented | [Semantic ownership](#m121--semantic-ownership), [reader study](#what-the-parcel-exercise-revealed) |
| M12.2 | Count rows and reduce values in totals and groups | Implemented | [Measures on values](#m122--measures-on-values), [query guide](QUERY.md#group-members-or-compute-measures) |
| M12.3 | Start with the business request and add concepts as the request grows | Implemented | [Business workflows](#m123--business-workflows), [20 requests](../integration/tests/business_flows.rs) |
| M12.4 | Select rows with one verb and keep untyped Rust closures | Implemented | [One predicate vocabulary](#m124--one-predicate-vocabulary), [conditions](QUERY.md#rules-plans-and-questions) |
| M13.1 | Non-equijoin inner and left outer joins across SQL, document, columnar, KV, and vector tiers | Implemented | [Joins](QUERY.md#joins-and-relationships), [provider matrix](PROVIDERS.md#conformance-matrix) |
| M13.2 | Signed microsecond `Duration` column type, checked temporal arithmetic, and `Vec<Duration>` | Implemented | [Column types](QUERY.md#column-types), [provider matrix](PROVIDERS.md#conformance-matrix) |
| M13.3 | Row-preserving analytic windows (`.window()` / `.window_by(..)`: ranking, `lag`/`lead`, running & row-framed aggregates) | Implemented | [Analytic windows](QUERY.md#row-preserving-analytic-windows), [provider matrix](PROVIDERS.md#conformance-matrix) |
| M13.4 | Multi-version PG 16/17, MongoDB `rs0` replica-set & non-default collation verification, 64-column & 10k-group resource limits | Implemented | [`resource_limits.rs`](../integration/tests/resource_limits.rs), [`live_pg.rs`](../adapters/linqr-sqlx/tests/live_pg.rs), [`live.rs`](../adapters/linqr-mongodb/tests/live.rs) |

<a id="m5-give-time-an-explicit-meaning"></a>

## Adapter additions for v0.3

- `linqr-codec` supports bare collection framing. `linqr-wire` exposes observed
  prepared answers and bounded typed join keys. `linqr-tracing` can omit error text.
- Complete snapshots accept opt-in ordering and host-supplied key columns.
  `KeyedView` can preserve baseline order while reconciling changes by key.
- `linqr-fs` follows a literal file through replacement. `linqr-stream` detects
  sustained episodes and `linqr-sqlite` retains repeated observations under
  an independent sequence. See [ADR 0060](adr/0060-sustained-streams-and-managed-history.md).

## Execution and integration

The [design test](../VISION.md#what-should-a-new-source-inherit) is how much
a new source inherits. Start with a working query, remove a duplicate
decision and compare answers, first errors, resources and caller code.
Retain an experiment only when it improves the system as a whole.

### M7.17 — Native values

**Implemented.** [Field values](ARCHITECTURE.md#borrowing-expression-inputs)
let one evaluator compare and hash text and bytes borrowed from typed
entities, scalar cells and native readers. The source owns the lifetime
and any required conversion. [Allocation controls](VERIFICATION.md#measured-cost-of-capture)
separate borrowed comparisons from owned output.

### M8 — Thin adapters

**Implemented for synchronous native candidates.** Keep the shared path where
the driver supplies candidates for local evaluation. Drivers that execute a
complete database query still own their native cursors and result decoding.

| Step | Decision | Evidence |
| --- | --- | --- |
| M8.1 | Separate native access and buffer lifetime from portable query operations. | [Source inventory](ARCHITECTURE.md#native-access-and-local-work) |
| M8.2 | Check binding counts, validate parameters and align enums before opening inputs. Cache the template alone. | [Request preparation](../storage/linqr-store/src/plan/eval.rs), [binding tests](../storage/linqr-store/tests/native_input.rs) |
| M8.3 | Resolve native access with the current bindings. Consume an offset and limit only after successful native ranking. | [Exact and approximate Qdrant search, secondary ordering and offsets](../adapters/linqr-qdrant/tests/live.rs) |
| M8.4 | Derive structural explanation from the same access decisions and local barriers. Keep observed reads separate. | [Bound key lookups](../adapters/linqr-redb/tests/provider.rs), [batch and file plans](../adapters/linqr-parquet/tests/provider.rs), [network requests](../adapters/linqr-qdrant/tests/scroll.rs) |
| M8.5 | Let `InputDriver` inherit short reads, counts, typed decoding and cursor totals. | [Shared implementation](../storage/linqr-store/src/plan/eval.rs), [provider checks](VERIFICATION.md) |
| M8.6 | Require no storage compiler for native scans or field demand. | [Public single-relation provider](../storage/linqr-store/tests/native_input.rs), [adapter guide](ADAPTERS.md#supplying-native-rows) |

The small provider is an integration test. Full certification, multi-relation
support and native indexing remain separate claims. Before extending this
interface to asynchronous drivers, demonstrate a second source with the same
resource lifetime, cancellation and error requirements.

### M9 — Integration simplicity

**Reference application implemented.** The [short walkthrough](../examples/review_queue/examples/follow.rs)
registers one ticket schema, defines one permit and states the business rule
once. Discovery and compilation both receive the permit and capacity.
A single checked selection serves inspection, the initial snapshot, routed
inserts and recovery. A hidden edit advances the revision silently. After a
history gap the host supplies a fresh complete snapshot. One client map
applies both batches and baselines.

Snapshot reads and checked inserts return the same keyed pairs. The host
chooses when to read a complete answer. The example emits inserts only.
Use the [mixed traces](VERIFICATION.md#mixed-subscription-traces-m62) for
edits, exits and key changes. Keep acquisition
and grant changes explicit.

## M10 — Rules, Questions and Answers

### M10.1 — Asking

**Implemented for typed queries.** A terminal names the answer. A bound
source determines when it arrives. A detached terminal saves the question.
The [same sum](../integration/tests/questions.rs) works on a vector, both
SQLite handles and a finite feed.

| Previous call | Current call | What changes |
| --- | --- | --- |
| `tickets.query(…).count().run()?` | `tickets.query(…).count()?` | The synchronous terminal returns the result directly. |
| `table.query(…).await?` | `table.query(…).all().await?` | Request a list explicitly. Without a terminal the query stays inert. |
| `tickets.ask(&count).run()?` | `tickets.ask(&count)?` | Borrow a saved question. An async source uses `table.ask(&count).await?`. |
| `queue.one()` or `queue.collect::<Option<_>>()` | `queue.first()` | Return an optional row in the given order. Vectors, arrays and slices keep their standard `first` method. |
| `queue.is_unique()` | `queue.exactly(1)` | Count qualifying rows, including duplicates. Stop at the second match when the plan allows it. |
| `tickets.retain_query(…)` | `tickets.retain_matching(…)` | Mutate only after successful evaluation. Return the number removed. |
| `table.count().run()?` on managed SQLite | `db.blocking().table::<Ticket>().count()?` | Choose direct access at the connection. The default handle uses a worker on first poll. |

Use `queue.measure().count()?` for the answer and report or
`queue.observe(monitor).all()?` for callbacks and the report. A cursor
still observes reads as they happen. The [terminal tests](../core/linqr/tests/terminals.rs)
cover ownership, duplicate rows and the first required error. The
[SQLite checks](../adapters/linqr-sqlite/tests/cardinality.rs) place the
count bound after the sealed scope, window and final predicate.

Wire requests and schema checks have their own entry points. The changes
above apply to typed query answers.

### M10.2 — Naming

**Implemented.** Start with a condition, give it a source when you need rows,
or save a question when you know which answer you want.

<!-- example: named_rule_answers -->
```rust
let open = Ticket::rule(|t| t.open);
let urgent = open.and(|t| t.points >= 8);
let qualifies = urgent.matches(&ticket)?;
let count = urgent.count();
let here = tickets.ask(&count)?;
let there = table.ask(&count).await?;
let next = tickets.query(urgent.test()).order_by(|t| (t.points.desc(), t.id)).take(5).all()?;
```

| Previous call | Current call | What changes |
| --- | --- | --- |
| `Ticket::filter(…)` or `filter!(Ticket => …)` | `Ticket::rule(…)` | One constructor accepts an ordinary closure or `q!(…)`. Use `try_rule` for immediate capture errors. |
| `tickets.apply(&urgent)` | `tickets.query(urgent.test())` | Select rows by a saved rule. Pass a one-shot feed by value. |
| `queue.apply(&suffix)` | `queue.then(&suffix)` | Append stages at the current position. The suffix sees the current output type. |
| `tickets.query(a).or(b)` | `tickets.query(Ticket::rule(a).or(b).test())` | Alternatives belong to conditions. A window has no single-row truth value. |
| `policy.must_filter(code, text, &open)` | `policy.must(code, text, open.test())` | Lend an existing rule to a predicate position. `warn` accepts the same input. |
| `open.clone().take(2).count()` | `open.take(2).count()` | Derive another question without consuming the saved rule. Bound reads still consume their input. |

`Rule<T>` is the predicate mode of the existing plan. `test()` imports its
expression with the receiving row's field offset and current bindings.
`T::value` supplies the input type for an ordinary selector and returns that
closure unchanged. Pass `&value` to projection and aggregation. Each use
captures the calculation. No result cache or second expression model is involved.

The [predicate tests](../core/linqr/tests/frontend_parity.rs) distinguish
the two sides of a self-join. [Composition](../core/linqr/tests/composition.rs)
checks refusals and short-circuit order. [Saved questions](../integration/tests/questions.rs)
compare stages, parameters and answers at changing thresholds on local rows
and SQLite. A [compile check](../core/linqr/tests/ui/window_is_not_a_rule.rs)
keeps row tests and alternatives off windows.

### M10.3 — Relationships

Use `orders.join(items.on(|o, i| o.id == i.order_id))` for a one-off pair.
Name the key once with `let lines = Rel::<Order, OrderItem>::new(|o, i| o.id == i.order_id);`
to capture local choices, change sources or test a whole group of children.

| Ask for | Expression | No matching items |
| --- | --- | --- |
| Each matching pair | `orders.join(lines.on(&items))` | No pair |
| Every parent and any matching items | `orders.left_join(lines.on(&items))` | One row with an absent child |
| Parents with an item | `orders.with(lines.on(&items))` | Excluded |
| Parents missing items | `orders.without(lines.on(&items))` | Included |
| At least two items | `orders.with(lines.on(&items).at_least(2))` | Count is zero |
| Every item ready | `orders.with(lines.on(&items).every(ready.test()))` | Included |
| Shipped value above 30 | `orders.with(lines.on(items.query(shipped.test())).sum(value).above(30))` | Sum is zero |

Membership preserves each qualifying parent occurrence. `every` checks for the
absence of a failing child. Count and sum use the existing grouped right input.
When zero meets a threshold, the plan excludes failing groups so missing keys
still qualify. Grouping and `aggregate` keep their existing answer shapes.

`let ids = paid.without(&lines).select(|o| o.id).all();` saves both roles.
`(&orders, &items).ask(&ids)?` supplies their handles and scopes in order.
To continue a saved plan before asking, use `plan.on((&orders, &items))`.

[Self-joins](../core/linqr/tests/join_inference.rs) check independent scopes
and missing values. [Saved plans](../integration/tests/semantic_plans.rs) bind
the same question across engines. [Relationship tests](../integration/tests/questions.rs)
and the [generated oracle](../integration/tests/algebra/observable.rs) check
empty groups, duplicate children and strict thresholds.

### M10.4 — Trust

A rule decides whether a row qualifies. A policy gives rules a code, severity
and explanation. An audit asks for rows and evidence. A permit limits what
the caller may ask and see.

| Before | Now | Meaning |
| --- | --- | --- |
| `row.validate(&rules)` | `rules.validate(row)` | Return the original submission on acceptance or rejection. |
| `batch.validate(&rules)` or `#[derive(Validatable)]` | `rules.validate_batch(batch)` | Accept a batch implementing `AsRef<[T]>`. For a deque, pass `deque.make_contiguous()`. |
| `rules.violating_plan()` or `violating_filter()` | `rules.failing()` | Select required failures. `passing()` selects the complement. |
| `rules.audit_slice(&rows)` | `rows.audit(&rules)?` | Return rows and diagnostics, including warnings. Use `triage` for original rejection indices. |
| `a.is_subset_of(&b)` or `verify::implies(&a, &b)` | `a.implies(&b)` | Proven, refuted with a witness, or unknown. `a.equivalent(&b)` checks both directions. |
| `source.scoped_filter(&rule)` | `source.under(&rule)` | Seal a row constraint before caller stages, independently on each join role. |
| `source.permit(&permit)` or `source.guarded(&guard, &ctx)` | `source.under(&permit)` or `source.under(&guard.on(&ctx))` | Borrowed and owned contexts use the same grant checks. |
| `source.scoped_permit(&permit)` | Removed | A full grant cannot be converted to a row-only join input. Supply a separately authorized row rule or refuse the join. |
| `guard.check(&plan, &ctx)` before an unrelated execution | `let checked = question.under(&permit)?;` | Review terminal demand and retain the permit through `table.ask(&checked).await?`. |
| Compile a WHERE fragment and append it | `sql.push_filter(&rules.failing())?` | SQLx selects the dialect and binds values on the caller's statement. |
| `emit_when` and `lift_authorization` | `linqr_cedar::when(&rule)` and `linqr_cedar::authorized::<Ticket>(&partial)` | Emit only a rule. Lift only supported residuals. Wrap the rule in `Permit::new` when column checks are needed. |

A failed advisory check never rejects an otherwise valid submission. An
[explanation](../core/linqr/src/policy.rs) can retain an evaluation error
and its field paths for a form. An [audit](../integration/tests/semantic_laws.rs)
returns an error even if another rule already selected the row.
[Guard tests](../core/linqr/src/guard/tests.rs) cover redaction, denied reads,
repeated grants and narrower sources. [Proof tests](../core/linqr/src/verify/mod.rs)
keep an undecided policy audit from reporting a clean result.

### M10.5 — Execution

The source decides when a read can answer. The bound query selects one
consumer. The traversal owns an in-flight open, any partial batch and a
single run. `ActiveRun` counts delivery. A saved question carries none of
that state and can be asked again.

| Before | Now | Meaning |
| --- | --- | --- |
| `query.stream().next_sync()?` | `query.stream().next()?` | Sync sources answer directly. Async sources use `next().await?`. Choose `db.blocking()` for a synchronous SQLite handle. |
| `query.stream().pull_sync(n)?` | `query.stream().pull(n)?` | Change the batch size between reads. A zero-sized request leaves the position unchanged. |
| `query.stream().chunks(n)` | `query.chunks(n)?` | Check the size before opening. A page owns the same traversal state as a single-row read. |
| `query.stream().uncounted()` | `query.stream()` | No extra count by default. A source can report an exact total it already knows. |
| `query.stream()` when a count is needed | `query.with_total().stream()` | Request an exact selected count where supported. An open feed still has no denominator. |
| `query.stream().monitor(m)` | `query.observe(m).stream()` | Configure observation before execution. For progress alone, use `query.on_progress(render)`. |
| `Monitor::lifecycle()` or `LifecycleMonitor::new()` | `Monitor::new()` | Reuse one monitor across answer types until an item callback fixes its type. |
| `query.stream().try_for_each(save)` | `query.try_for_each(save)` | The first source or handler error returns directly. Only manual reads need `PageError`. |
| `try_for_each` with an always-successful callback | `query.for_each(show)` | Consume each item once. The result is the completed run report. |
| Separate default and options methods on row sources | `open_rows(plan, with_total)` and `open_rows_sync(plan, with_total)` | Forward one demand flag per endpoint. Guards check the plan before opening. |

An interrupted wait can resume without losing rows. A failed handler
cancels the traversal, including any unread rows. Fixed pages leave the
next item untouched. Across requests use `page` and its opaque token
instead of keeping a live traversal. `explain()` predicts access while
`measure().all()` reports what a completed read delivered.

[Cursor tests](../core/linqr/src/rows.rs) cover interrupted batches and errors.
[Feed tests](../adapters/linqr-stream/tests/feed.rs) count upstream polls,
repeated deliveries and cancellation. [Driver tests](../storage/linqr-store/src/driver/mod.rs)
check denied opens and explicit totals. [Federated joins](../core/linqr/src/seam/mod.rs)
reuse the same bounded pull for branch reads.

### M10.6 — Time

Ask one question about different populations. With `let count = open.count()`,
`table.ask(&count)` reads once. `feed.running().ask(&count)` counts each matching
arrival, even a repeated ticket. `table.follow(signals).ask(&count)` reads
again after each signal. Replacing one open ticket with another keeps that
count equal. A keyed view delivers the exit and entry together.

| Before | Now | Meaning |
| --- | --- | --- |
| `feed.changes(&count)` | `feed.running().ask(&count)` | The same fold answers inline questions such as `feed.running().query(open.test()).count()`. |
| `feed.sliding_window_count(&open, minute, capacity)` | `feed.window(minute, capacity).ask(&count)` | Explicit ticks count matches in `(t − minute, t]`. Capacity limits retained timestamps. A page cannot define membership. |
| `table.watch_on(&points, signals)` | `table.follow(signals).ask(&points)` | One initial read plus one serialized read per signal. Suppress equal answers after reading. |
| `rule.classify(before, after)` or `rule.transition(before, after)` | `Delta::matching(&rule, before, after)?` | Match `Some(Delta::Entered(row))`, `Modified`, `Exited` or `None` directly. The router uses the same operation. |
| `watch_keyed_on(table, &plan, key, signals, n)` | `plan.on(table.follow(signals)).changes(n)?` | Whole entities use `HasKey::key` in declaration order. Implement it for manual keys. For projections use `changes_by(n, key)`. Incomplete plans fail at construction. |
| `KeyedChanges::new(input, n)` or `watch_keyed_snapshots(signals, n, read)` | `KeyedView::new(n).snapshots(input)` or `view.follow(signals, read)` | One subscription owns its visible state. Ready invalidations during a pending keyed read coalesce into one follow-up. |
| `reconcile_keyed`, `validate_keyed_snapshot` and `KeyedCdcState::apply_snapshot` | `view.refresh(snapshot)?` | Validate and reconcile a complete answer. Use `view.reset(snapshot)?` to force replacement. |
| `state.apply_cdc_batch(rev, ops)` and `KeyedCdcOutcome` | `view.advance(rev, edits)?` | Both inputs return `Option<KeyedChange>` on success. `KeyedEdit` carries the permitted edits. A duplicate log revision is stale. A gap returns `Err(KeyedError::HistoryLost { .. })`. |
| `rows.into_iter().map(\|r\| (r.key, r.value)).collect()` | `CompleteSnapshot::with_revision(rows, rev)` | The wire result and presenter already produce `(key, visible_value)` pairs. |
| `linqr_stream::ChangeKind` | `linqr_fs::ChangeKind` | File notifications own this queryable event field. Directory scans retain their subtree recovery semantics. |

Import `Follow` and `Track` from `linqr_stream`. A complete snapshot may repeat
or skip revisions. A log batch must supply the next revision, including when
an edit is invisible. After lost history, install a fresh authorized baseline.
Discard the view when authority changes.

[Arrival and replacement tests](../integration/tests/questions.rs) check
a constant total against a changed set. [Scheduling tests](../adapters/linqr-stream/tests/keyed.rs)
count reads and exercise cancellation. [Mixed traces](../integration/tests/keyed_changes.rs)
compare projected log edits and snapshots with fresh authorized reads.
[Window tests](../integration/tests/time_window.rs) compare live ticks with replay.

### M10.7 — Requests

**Implemented.** Ask the source for a presented answer. The host decides what the
caller can ask and how much they can receive. The question fixes what is returned.
The source determines whether the call needs `.await`.

<!-- example: roadmap_requests -->
```rust
use linqr_wire::Questions;

let answers = permit.answers(limits);
let tool = answers.describe_tool("search");
let question = answers.compile(&request)?;
let answer = table.ask(&question).await?;
format.write(&answer, sink)?;
```

| Before | Now | Meaning |
| --- | --- | --- |
| `query.compile_filter::<Reading>(None)?` | `query.compile::<Reading>()?` | Trusted predicate only. Even `take: 1` is refused. |
| `query.compile_filter(Some(&permit))?` | `permit.compile(&query)?` | A match includes the mandatory row scope. |
| `request.answer_sync(&rows, Some(&permit), limits)?` | `let q = permit.answers(limits).compile(&request)?; rows.ask(&q)?` | The grant checks operands before execution. Additional source restrictions apply on every ask. |
| `compile_whole_plan` or `compile_scalar_plan` for a dynamic projection | `rows.under(&permit).select_fields(&names)?.all()?` | Import `SelectFields`. Untrusted requests never produce an editable whole-row plan. |
| `execute_seek_async` | `"page": true` on the first request, then `"cursor": "…"` | The answer keeps its items, continuation and completion flag. |
| `compile_keyed_selection` and `mcp_keyed_subscription_descriptor` | `let watch = permit.answers(AllOrError { max_rows }); watch.describe_tool("watch"); watch.compile(&request)?` | The same policy describes and checks complete membership. Overflow refuses the snapshot. |
| `codec.decode(text)?.clauses.reject_unhandled(&[])?` | `let command = codec.parse(text)?;` | Dispatch by `command.entity` and compile `&command.query`. Hosts implementing extensions explicitly decode and claim their clauses. |
| `codec.encode_rows(entity, &rows, format)?` | `format.write(&answer, sink)?` | One complete answer per JSON, NDJSON, SSE or CBOR record. Schema-specific Protobuf rows use `wire::protobuf::encode_protobuf_rows`. |
| `selection.subscribe_router(&mut router, None)?` | `let id = selection.subscribe(&mut router)?; selection.present(&row)?` | Check the actual row before projecting. Prepend additional source authority with `selection.under(&extra)?`. |

[Request tests](../adapters/linqr-wire/tests/wire.rs) count provider reads on refusal.
[Boundary tests](../integration/tests/keyed_changes.rs) compare console, JSON, discovery,
sync and async sources, routed inserts, overflow and cancellation. The [consumer
example](../examples/review_queue/examples/follow.rs) uses one selection for both
refresh and insert delivery.

### M10.8 — Providers

**Implemented.** Ask the same question wherever its inputs live. A source
chooses its timing and owns its storage types. Explicitly name the sources
that may send rows to a local join. Use the ordinary relationship after that.

| Before | Now | Meaning |
| --- | --- | --- |
| `db.verify_named::<Ticket>("backlog").run()?` | `let tickets = db.blocking().table_named::<Ticket>("backlog"); tickets.verify()?;` | D1–D2. Mapping is infallible and does no I/O. Verification checks the mapped name. A worker or SQLx table uses `tickets.verify().await?`. |
| `advise_indexes(IndexDialect::Postgres, [&*plan])` | `IndexDialect::Postgres.advise_indexes([&question])` | D3. Offline suggestions need a target dialect. Use `advisor.observe(&rule).observe(&question)` for mixed workloads. No database or DDL execution required. |
| `let p = compile_postgres_where(&rule)?; push_postgres(&mut sql, &p);` | `sql.push_filter(&rule)?;` | A SQLx builder supplies the dialect and bind position. A window cannot become a predicate. For standalone headless SQLite use `SqliteStatement::predicate(&rule)?`. |
| `orders.seam_async().join(tiers.seam_async().on(by_tier))` | `let (o, t) = locally((&orders, &tiers), 500); o.join(t.on(by_tier))` | D6. Declare movement once for two to six inputs, including scoped or windowed branches. The same inputs support pairs and membership. Any deferred input makes the answer deferred. |
| `req.prepare_inputs(invalid)?` inside a native reader | Read `req.template` in `inputs`. Use `req.prepare_inputs::<Self>()?` in explanations. | D9. The store checks bindings before acquisition. The driver can classify invalid parameters. |
| Six physical execution methods per synchronous test target | `StoreFixture::seed` and `linqr_conformance::certify(&fixture)` | D10. A fixture returns the mapped dataset for a schema and slot. The kit supplies request binding and checks aggregate cardinality. Use `AsyncStoreFixture` and `certify_async` for an asynchronous driver. |

The [local join limit](PROVIDERS.md#joining-different-sources) counts source
rows across the execution. A repeated probe spends budget again. Results
already delivered by a cursor stand if a later pull fails. Join expansion,
encoded bytes and work inside an engine are separate costs. A mandatory
scope stays on its own input. No refusal triggers an automatic local read.

D4, D5, D7 and D8 already use the appropriate mechanisms. Text matching and
exact vector ordering stay in the question. Approximation requires a source
choice. A secondary ordering key can rule out native top-k search. An index
belongs to its caller and replay belongs to the feed. Neither needs a new
provider endpoint.

Provider authors implement one timing per driver handle. `VerifySchema`
replaces the two verifier traits and the deferred `VerifyExec` wrapper.
JSON and BSON use `DocPipeline::decode_rows` for result shape, field order
and empty aggregates. The JSON-only `DocOutput` and `run_pipeline` helpers
and the two buffered cursor types are gone. Ask a mapped source for rows,
or use `FusedCursor::buffered` for an already completed batch.
See [adapter contracts](ADAPTERS.md), [cross-source tests](../integration/tests/seam.rs)
and [live SQL binding tests](../adapters/linqr-sqlx/tests/transaction.rs).

### M10.9 — Integration

The [review queue](../examples/review_queue/examples/follow.rs) uses one
permission check to decide what a caller can discover. The grant still
authorizes each request. A keyed selection keeps the same fields, identity
and capacity across the initial answer, updates and recovery.

| Caller goal | API | What to check |
| --- | --- | --- |
| Offer only visible fields | `Codec::builder().questions("tickets", &[], &answers).build()?` | Parser errors, suggestions and help expose the same fields. Rebuild when permissions change. |
| Accept a relational question | `codec.parse_for("tickets", text)?` or `cache.parse_hot("tickets", text, epoch)?` | Reject host clauses even after a permissive cache hit. Use `decode` for host extensions. |
| Describe an authorized watch | `let watch = permit.answers(AllOrError { max_rows });` then `watch.describe_tool_with(name, description)` | The tool and `watch.compile(&request.query)?` use the same budget and grants. Explicit selections include every key. |
| Present one subscriber’s edit | `selection.change(before, after)?` | A hidden edit produces no visible delta. A gap requires a fresh complete snapshot. |

See the [command example](../examples/review_queue/src/main.rs) for host clauses
and the [artifact watcher](../examples/artifact_watch/README.md) for subscription tests.

### M10.0 — Consumer design

These original design sketches are acceptance cases. The milestone sections above record the final spellings and explain where the design changed.
For code you can run today, see [Scenarios](SCENARIOS.md). The numbers
below follow that cookbook. The [scenario index](#scenario-index) covers
all 20 recipes plus 59 cases across the rest of the public surface.
Read the code first and predict the outcome before reading the right column.

A **rule** says what qualifies. A **question** says what you want to know.
An **answer** is the value, rows or updates you receive. These words describe
what a reader sees. They require zero new public types.

```text
let open   = Ticket::rule(|t| t.open);
let urgent = open.and(|t| t.points >= 8);

let qualifies = urgent.matches(&ticket)?;
let count     = table.query(urgent.test()).count().await?;
let next      = table.query(urgent.test()).top(5, |t| t.points).await?;
let proof     = urgent.implies(&open);
```

Read down the page. One condition checks a ticket, defines the queue and
supports a proof. The queue can answer two independent questions. Each read
sees the source at execution time. No implied snapshot, result cache or
clone of a ticket. When the answers must agree, ask once as in **09**.

```text
let urgent_count = urgent.count();
let here  = inbox.ask(&urgent_count)?;
let there = archive.ask(&urgent_count).await?;
```

Naming the question fixes the answer shape. Giving it to a source supplies
the data. In these sketches local answers use `?`, async answers use `.await?`
and building a question performs no I/O. The source determines how you wait.
Keep the extra name only when the question travels.

```text
let rule = query.compile::<Reading>()?;
if rule.matches(&reading)? { publish(reading); }
```

The host wants to recognize one reading. Compile once. A sort, a limit or
a projection makes this request invalid **at compilation**. A host serving a
complete question declares the allowed fields and answer shape.
Neither spelling can silently discard a clause.

### One subscription from discovery to recovery

```text
let watch = permit.answers(AllOrError { max_rows });
let tool = watch.describe_tool("watch");
let console = Console::new("tickets", &watch)?;
let queue = console.parse(text)?;

let mut view = KeyedView::new(queue.max_rows());
let rows = source.ask(&queue)?;
view.reset(CompleteSnapshot::with_revision(rows, revision))?.apply(&mut visible);
if let Some(change) = view.advance(next_revision, edits)? {
    change.apply(&mut visible);
}
```

The host binds the grant and capacity **once**. The same contract describes
the tool and checks the request. The source must supply a complete answer at
the declared revision. The edits here are checked, projected changes for this
selection. An empty batch can advance the revision. A gap stops delivery until
the host supplies a new baseline with `view.reset(snapshot)?`. The host
chooses when and how to read. Discovery needs no separate list of grants.

Try this trace with a capacity of two. Start with ticket 3, admit 4, edit a
hidden field on 3, then miss revision 4. At revision 5 the authoritative set
is just 4. The client should see `{3} → {3, 4} → {4}`, with the final change
delivered as a replacement. A third simultaneous match must fail explicitly.
A capacity is never a `take`.

### Scenario index

[Rows](#questions-about-rows) · [Time](#reading-over-time) ·
[Trust](#trust-and-evidence) · [Reuse](#rules-and-reusable-questions) ·
[Shape](#answer-shape-and-ownership) · [Permissions](#permissions-and-diagnostics) ·
[Observation](#reading-observing-and-following) · [Requests](#dynamic-requests-and-delivery) ·
[Providers](#providers-and-extensions) · [Deletion decisions](#what-disappears) ·
[Delivery](#delivery-order)

Each row is a separate example. For the numbered ticket cases, use the
[four tickets](SCENARIOS.md) in fixture order.
Here `tickets` is local, `table` is async, `open = Ticket::value(|t| t.open)`, `queue = tickets.query(&open)`
and `ordered_ids` is the ordering and projection in **03** without the limit.
`paid` is the local paid order selection. `paid_rule` is its saved rule.
`lines` is the [order relationship](#m103--relationships). `ranked` is the async text search in
**17** of the cookbook. Where a source has no defined order, supply one
before relying on a particular first row.

#### Questions about rows

| Case | Intent | Proposed Rust | Expected outcome |
| --- | --- | --- | --- |
| 01 | Any open tickets? | `tickets.query(\|t\| t.open).exists()?` | True at ticket 2. Stop there. False on empty input. |
| 02 | Open points | `tickets.query(&open).sum(\|t\| t.points)?` | 21. An empty sum is zero. |
| 03 | First two IDs by priority | `queue.order_by(\|t\| (t.points.desc(), t.id)).take(2).select(\|t\| t.id).all()?` | [3, 4]. Ascending ID breaks the tie. Ranking by points alone makes a weaker promise. |
| 04 | Same priority rule elsewhere | `other.query(urgent.test()).exists()?` | False there. Here, `tickets.query(urgent.test()).count()?` gives 2. Neither read consumes the rule. |
| 05 | Work per owner | `queue.group_by(\|t\| t.owner).select(\|g\| (g.key(), g.count(), g.points.sum())).all()?` | Owner 7 has two tickets worth 13. Owner 9 has one worth 8. |
| 06 | Paid item value | `paid.join(items.on(\|o, i\| o.id == i.order_id)).sum(\|_, i\| i.item_value * i.item_count)?` | 35. Every matching pair contributes, including duplicate items. |
| 09 | One consistent total | `queue.aggregate(\|g\| (g.count(), g.points.sum()))?` | (3, 21) in one answer. No second read. |
| 10 | Paid orders awaiting items | `paid.without(items.on(\|o, i\| o.id == i.order_id)).select(\|o\| o.id).all()?` | Each qualifying parent ID once per parent, regardless of other parents’ item counts. |
| 11 | Name a calculation | `let value = OrderItem::value(\|i\| i.item_value * i.item_count);` | Use `items.select(&value).all()?` or `items.sum(&value)?`. No proxy type. |
| 20 | Shipped value above 30 | `orders.with(lines.on(items.query(shipped.test())).sum(&value).above(30)).all()?` | Only shipped value counts. Exactly 30 and no items both fail. Group by the declared relationship. |

#### Reading over time

| Case | Intent | Proposed Rust | Expected outcome |
| --- | --- | --- | --- |
| 07 | Watch open IDs arrive | `arrivals.query(&open).select(\|t\| t.id).on_progress(report).for_each(show).await?` | Each matching arrival, even a repeated ID. Report delivery even when the total is unknown. |
| 08 | Pull two IDs at a time | `let mut pages = ordered_ids.chunks(2)?;` | `pages.next()?` gives [3, 4], then [2], then end. No automatic drain. |
| 16 | Watch Rust files | `fs.files(root).query(\|f\| f.matches("**/*.rs")).changes().for_each(show).await?` | Initial matching inventory, then file changes. An empty directory waits. |
| 19 | Keep open points current | `let mut totals = table.follow(signals).query(&open).sum(\|t\| t.points);` | First poll reads 21. A signal yielding 21 stays silent. The next changed sum is delivered. |

#### Trust and evidence

| Case | Intent | Proposed Rust | Expected outcome |
| --- | --- | --- | --- |
| 12 | Validate now and later | `let split = rules.triage(&batch)?; let rejected = saved.query(rules.failing().test()).all().await?;` | Only mandatory failures reject. `saved.audit(&rules).await?` also explains warnings. |
| 13 | Review before sending | `let checked = question.under(&permit)?; let preview = checked.describe(); let ids = table.ask(&checked).await?;` | Deny forbidden fields locally. Describe the allowed shape without literals. Execute the checked question. |
| 14 | Audit inside my SQLx statement | `sql.push_filter(&rules.failing())?;` | Append a bound predicate to the caller’s builder. The caller supplies the transaction and owns commit. |
| 15 | Bridge to Cedar | `let condition = linqr_cedar::when(&rules.passing())?; let allowed = linqr_cedar::authorized::<Ticket>(&partial)?;` | Emit a condition. Independently lift a partial authorization response. Refuse unsupported residuals. |
| 17 | Will this search use an index? | `let plan = ranked.explain().await?; let (rows, run) = ranked.measure().all().await?;` | Predict access before the read. Only a measurement can report deliveries and elapsed time. |
| 18 | Which invoices fail? | `invoices.query(rate.failing().test()).select(\|i\| i.id).all()?` | Guarded zero quantity fails the rule. Unguarded division by zero stops with an evaluation error. |

#### Rules and reusable questions

| Case | Intent | Proposed Rust | Expected outcome |
| --- | --- | --- | --- |
| R1 | Combine and exclude | `let newly_urgent = urgent.except(&old);` | An 8-point ticket newly admitted by a lower threshold matches. A previously admitted ticket does not. |
| R2 | Optional input | `tickets.when_some(min, \|t, n\| t.points >= n).all()?` | Missing minimum adds no test. Zero is a real minimum. |
| R3 | Missing and allowed values | `tickets.query(\|t\| t.assignee.is_none() && t.id.is_in(&ids)).all()?` | An empty name is present. An empty list matches nothing. |
| R4 | Reuse a domain decision | `tickets.query(\|t\| t.ready()).count()?` | The same rule works on one ticket and in a provider. A captured threshold must use its current value. |
| R5 | Change shape mid-query | `queue.take(2).select(\|t\| t.points).query(\|p\| *p >= 8).all()?` | [8] in fixture order. Filtering before the window would give [8, 8]. |
| R6 | Ask two sources | `let ids = urgent.select(\|t\| t.id).all();` | `tickets.ask(&ids)?` and `table.ask(&ids).await?` agree on membership. A saved question contains no source. |
| R7 | Prove a rule | `urgent.implies(&open)` | Proven. The reverse direction admits ticket 2 as a counterexample. Return undecided for unsupported reasoning. |
| R8 | Check one policy for conflicts | `rules.audit_rules()` | Show contradictions, redundancies and undecided clauses. Never label an incomplete audit clean. |

#### Answer shape and ownership

| Case | Intent | Proposed Rust | Expected outcome |
| --- | --- | --- | --- |
| A1 | First in this order | `queue.order_by(\|t\| t.id).first()?` | Some(ticket 2). With zero rows return None. Never claim there was only one match. |
| A2 | Exactly one match? | `queue.exactly(1)?` | False for zero or two rows. Two equal values still count twice. Stop once a second survives. |
| A3 | Enough matches? | `queue.at_least(2)?` | True after two matches. Preserve errors required by prior stages. |
| A4 | Different owners | `queue.select(\|t\| t.owner).distinct().all()?` | 7 and 9. Duplicate values disappear after projection. |
| A5 | Look up an entity | `tenant_tickets.find((tenant, id)).await?` | Optional row by the declared composite key. A hidden row is absent. |
| A6 | Are all items ready? | `orders.with(lines.on(&items).every(\|i\| i.ready)).all()?` | An empty set satisfies every. Also require `with(lines.on(&items))` for nonempty orders. |
| A7 | No measurements | `samples.aggregate(\|g\| (g.reading.min(), g.reading.max(), g.reading.avg()))?` | Three absent values on empty input. No fabricated zero. |
| A8 | Keep rows or move them | `let rows = tickets.query(&open).all()?;` | Borrowed tickets stay borrowed. `tickets.into_source().query(&open).all()?` moves owned matches. |
| A9 | Edit this collection | `tickets.retain_matching(&open)?;` | An explicit mutation. The caller keeps the same collection. On error leave it unchanged. |
| A10 | Collect a set | `queue.select(\|t\| t.owner).collect::<BTreeSet<_>>()?` | The caller chooses the destination and its ordering. Choose a map for the last value per key in the requested order, or groups to retain all members. |
| A11 | Keep the unmatched left row | `orders.left_join(lines.on(&items)).select(\|o, i\| (o.id, i.item_value)).all()?` | One absent right side for a parent with no items. A present zero is distinct. |
| A12 | Reuse a two-source question | `let missing = paid_rule.without(&lines).select(\|o\| o.id).all();` | `(&orders, &items).ask(&missing)?` binds both roles. Keep per-role scopes separate even in a self-join. |
| A13 | Page across requests | `ranked.page(20).after(cursor).await?` | Items and an optional next cursor. Reject unusable or masked tie-breakers before any read. |

#### Permissions and diagnostics

| Case | Intent | Proposed Rust | Expected outcome |
| --- | --- | --- | --- |
| P1 | Declare required and advisory rules | `let rules = Policy::<Ticket>::new().must("active", "Open the ticket", open.test())?.warn("size", "Estimate it", sized.test())?;` | Stable codes and severity survive every audit. A duplicate code fails at construction. |
| P2 | Accept one submitted value | `rules.validate(ticket)` | Return the value on success. Preserve the submission with violations or the first evaluation error on failure. |
| P3 | Restrict both inputs | `orders.under(&buyer).join(items.under(&seller).on(\|o, i\| o.id == i.order_id)).select(\|o, i\| (o.id, i.item_value)).all().await?` | Check each role independently before any caller stage. Reject an unsupported grant instead of dropping column checks. |
| P4 | Present the allowed fields | `table.under(&permit).select(\|t\| (t.id, t.title)).all().await?` | Project typed fields only when allowed. Apply veils at presentation. Display permission alone cannot authorize filtering or sorting on a masked field. |
| P5 | Find a concrete exception | `open.implies(&urgent).counterexample()` | An actual open ticket below 8 if refuted. Distinguish absence of proof from proof of absence. |
| P6 | Use an external validator | `#[garde(custom(rules.as_garde()))]` | Return field diagnostics at the form boundary. Reuse eligible domain rules without translating arbitrary host code. |

#### Reading, observing and following

| Case | Intent | Proposed Rust | Expected outcome |
| --- | --- | --- | --- |
| E1 | Read one more row | `let mut rows = table.query(&open).stream(); let row = rows.next().await?;` | A cancelled wait can resume. Only exhaustion means end. A failed source cannot look empty. |
| E2 | Pay for a percentage | `table.query(&open).with_total().on_progress(render).for_each(show).await?` | Compute the exact selected total only on request where supported. Unknown totals give no invented percentage. |
| E3 | Stop on a write failure | `table.query(&open).try_for_each(save).await?` | Return the first failure. Release the cursor and distinguish cancellation from success. |
| E4 | Observe without retaining | `table.query(&open).observe(&mut observer).for_each(send).await?` | One lifecycle per execution. Observe progress and the final outcome without collecting rows. |
| L1 | Count arrivals so far | `feed.running().query(&open).count()` | A repeated match increments twice. No rescan or assumed initial table. |
| L2 | Count the last minute | `feed.window(minute, capacity).count()` | At time t include (t − minute, t]. Replay uses the same supplied time. Refuse a backwards clock. |
| L3 | Classify a change | `Delta::matching(&urgent, Some(&old), Some(&new))?` | An edit from 5 to 8 on an open ticket enters. Closing it exits. |
| L4 | Find interested subscribers | `router.route(&event)?` | Return matching subscriptions. A routed insert is still subject to its checked presentation. |
| L5 | Observe a complete selection | `table.follow(signals).query(urgent.test()).changes(capacity)?` | Initial keyed baseline, then visible differences after each refresh. Require a stable key and a complete result. |
| L6 | Compare complete snapshots | `view.refresh(snapshot)?` | A missing key exits. An unchanged projected value stays silent. A page cannot stand in for a snapshot. |
| L7 | Continue an ordered log | `view.advance(revision, edits)?` | Apply a whole consecutive batch atomically. Hidden-only edits advance the revision without delivery. |
| L8 | Recover after loss | `view.reset(snapshot)?` | After 3 → 5 request a fresh baseline at 5. Never publish a partial diff. New authority requires a new view. |
| L9 | Update the client | `change.apply(&mut visible);` | Replace on a baseline and patch on a delta. Never ask the client to infer which it received. |

#### Dynamic requests and delivery

| Case | Intent | Proposed Rust | Expected outcome |
| --- | --- | --- | --- |
| W1 | Match trusted local input | `let rule = query.compile::<Reading>()?;` | `rule.matches(&reading)?` yields a Boolean or error. No authority argument filled with None. |
| W2 | Match for this caller | `let rule = permit.compile(&query)?;` | Infer the entity from the grant. Validate field uses before touching a row. Never detach the scope. |
| W3 | Read a dynamic answer | `let question = permit.answers(limits).compile(&request)?;` | `table.ask(&question).await?` preserves the requested fields, aggregate or page. No caller dispatch by result encoding. |
| W4 | Choose columns at runtime | `table.under(&permit).select_fields(&names)?.all().await?` | Check each requested path and present only permitted output. A misspelling fails before I/O. |
| W5 | Subscribe by identity | `let selection = watch.compile(&request)?;` | Require complete membership and an accessible unmasked key. Reject sorting, windows and overflow. No truncation. |
| W6 | Tell an agent what it can ask | `let tool = permit.answers(AllOrError { max_rows }).describe_tool("watch");` | Discovery and execution share the same restrictions. A hidden field is neither offered nor accepted. |
| W7 | Read a console command | `let question = console.parse(text)?;` | JSON and parsed commands converge on the same question. Unknown or unconsumed host clauses fail closed. |
| W8 | Choose an output format | `format.write(&answer, sink)?;` | One permitted answer can be encoded for different transports. Never re-read hidden fields or repeat the query. |
| W9 | Route checked inserts | `let id = selection.subscribe(&mut router)?;` | Only matching, permitted inserts reach the keyed presenter. A raw routing hit alone grants no access. |

#### Providers and extensions

| Case | Intent | Proposed Rust | Expected outcome |
| --- | --- | --- | --- |
| D1 | Map a domain type | `let table = db.table::<Ticket>("tickets")?;` | Keep keys and domain types on the entity. Put column mappings and storage names at the storage boundary. |
| D2 | Check drift | `table.verify().await?` | Report incompatible nullability, keys or collation before accepting traffic. No implicit schema changes. |
| D3 | Review index suggestions | `postgres.advise_indexes(&workload)?` | Suggestions only. No DDL, promise of use or measured speedup. |
| D4 | Search by text | `tickets.query(\|t\| t.title.contains_at_least(terms, 2)).all()?` | Two matching terms suffice with or without an index. Apply other filters before ranking. |
| D5 | Nearest neighbours | `docs.query(visible.test()).order_by(\|d\| (d.embedding.l2_distance(q), d.id)).take(5).all().await?` | Exact nearest five in scope. Approximation needs explicit consent. Keep secondary ordering and the limit. |
| D6 | Cross a database boundary | `orders.join_locally(tiers.on(by_tier), budget).all().await?` | Make data movement and its bound visible. Preserve both grants. Refuse when the limit would be exceeded. |
| D7 | Reuse a key index | `let by_order = items.index_by(\|i\| i.order_id)?;` | Repeated membership checks share the caller’s chosen index. Never build an implicit global cache. |
| D8 | Replay recorded data | `Feed::replay(events).running().query(&open).count()` | Same delivered sequence as live input. No wall clock or runtime supplied by core. |
| D9 | Expose a native reader | `source.query(&open).select(\|t\| t.id).first()?` | The driver supplies native rows. Borrow only fields read. Stop after the first match when ordering allows. |
| D10 | Certify an adapter | `linqr_conformance::certify(&driver)?` | Exercise supported answers, first errors and explicit refusals through public calls. A passed scan alone proves no other operation. |

### What disappears

The sketches above start from the job. Compare them with the
[public operators](QUICKSHEET.md), [capture rules](QUERY.md#differences-between-the-frontends),
[stream choices](../adapters/linqr-stream/README.md#choosing-what-to-follow)
and [wire boundary](../adapters/linqr-wire/src/exec.rs) only after predicting
the result. These are **replacement decisions to test**. No new spelling
earns a place by being shorter alone.

| Today | Proposed deletion | Distinction that must survive |
| --- | --- | --- |
| `one()`, `is_unique()` | Remove both. Use `first()` for an optional row and `exactly(n)` for a Boolean. | For [7, 7], first is 7, exactly one is false and distinct yields [7]. Check slice method resolution. |
| `.run()?`, implicit row execution, `.all()` | Make the terminal the sole request to execute on a bound source. Remove implicit collection and the public execution step. | `all` materializes, `rows` pulls, `count` counts. A question without a source remains data. Keep lazy cursor opening and fallible projection semantics. |
| `Ticket::filter`, `filter!`, `Ticket::plan().query`, `apply` | Start with `Ticket::rule`. Remove the empty plan prefix, duplicate predicate constructors and the separate binding verb for a named condition. | A condition can match one row. An ordered or projected selection cannot. Use `ask` only for a complete question. |
| `q!` and closure capture, `ProxyOf` annotations | Remove proxy annotations and duplicate everyday examples. Challenge the second frontend with a single set of capture tests. | Keep explicit capture only for a demonstrated capability such as single-pass lowering beyond replay limits. Preserve short-circuiting, multi-row inference and parameter rebinding. |
| `then`, `or`, `unless`, conditional windows and operator aliases | Use ordinary rule composition for alternatives and exclusions. Delete aliases that add no meaning. Keep window position explicit. | Compare **R5** to its reversed stages, including a failing projected expression. A scoped source cannot widen its grant through an alternative. |
| `inner_join` / `join`, `has` / `with`, `lacks` / `without` and qualified variants | Use one relationship with `join`, `left_join`, `with` or `without`. Delete spelling families for inline, named and grouped variants. | Pairs preserve multiplicity. Membership preserves parents. With no children, **06** contributes zero, **10** and **A6** include the parent and **20** excludes it. |
| `violating_plan`, `violating_filter`, `any_violating_filter` and slice helpers | Expose mandatory failure as a rule usable anywhere. Reuse the same clauses for diagnostic audits. Remove public plan conversions. | A warning passes validation and appears in an audit. An evaluation error stops the audit. |
| Separate scope and guard binding chains | Use one public restriction operation. Remove paths that require the caller to remember which part of a grant was applied. | Preserve a row-only scope as a deliberate input. Never downgrade an actual column grant on either join input. |
| `rows().monitor(...).try_for_each::<E, _>(async … Ok(()))` | Replace the empty consumer with the actual action. Remove error annotations for infallible consumers and redundant sync suffixes where the source fixes the mode. | An observer cannot acknowledge a write. A fallible consumer can stop the run. A request for a total can cost a database count. |
| `classify` and `transition`, separate watch constructors | Expose the classification on the change itself. Share refresh and log application for a single visible selection. Remove caller conversions between equivalent keyed results. | A router can observe a whole-row edit while the permitted view stays silent. Arrival folds, invalidation and revision gaps retain separate contracts. |
| `compile_filter(None)`, `compile_*_plan`, `execute_*`, `answer_*` | Remove optional authority placeholders and public dispatch by internal plan or sync mode. Let the host select matching, bounded answers or complete keyed membership. | A row test rejects `take`. A page can honor it. A complete subscription rejects it. A denied field stays denied at both preparation and binding. |
| Codec clause checks, tool descriptors and keyed compilation with repeated grants | Use the same bound contract for discovery, compilation and presentation. Remove manual restatement of the budget and unconditional “no clauses left” boilerplate. | The host still declares and handles extensions. Reject unclaimed input. Keep parsing, authorization and encoding in their adapters. |
| Dialect-specific predicate helpers, `seam` / `seam_async` and driver glue | Let the typed builder supply the dialect. Name local movement once. Cut duplicated portable selection and decoding from adapters. | Native parameter binding, ownership of a transaction, network bounds, lifetime of a row and provider refusal are real differences. |

**Inference decided M10.2.** The original `tickets.query(&urgent)` sketch
required changing the closure argument bound. The [closure regression](../core/linqr/tests/ui/naive_arg_trait_loses_closure_inference.rs)
shows why the blanket argument trait loses inference for `|t| t.open`.
Use `urgent.on(&tickets)` to bind a rule at the start of a query, and
`urgent.test()` when a predicate position expects a closure (after another
stage or inside a larger expression). Inline calls retain the direct `Fn` bound.

**Ablation is mandatory.** Start each change by deleting the competing path.
Rebuild the smallest implementation against the examples. No aliases, deprecated
forwarders, feature switches, dual parsers for old syntax or migration layers.
Update all affected crates, tests, examples and documentation in the same change.
Give external consumers a before/after call and the behavioral difference.
Never carry two APIs while they migrate. If the existing call wins, delete the
experiment and record the distinguishing case. A rename alone earns no milestone.
No deferred cleanup. If a slice needs a temporary bridge, change the slice
boundary so both ends can move together.

### Delivery order

| Step | Start here | Evidence required before keeping the change |
| --- | --- | --- |
| [M10.1 · Asking](#m101--asking) · implemented | 01–04, A1–A5, A7–A10 | Compile local, synchronous store and async store calls. Test empty, singleton, duplicate and tied rows, first error, ownership and accidental materialization. |
| [M10.2 · Naming](#m102--naming) · implemented | 04, 11, R1–R6 | Reuse a rule, value, window and question. Compare the logical stages and current bound values. No proxy annotation, clone requirement or new capture engine. |
| [M10.3 · Relationships](#m103--relationships) · implemented | 05, 06, 09, 10, 20, A6, A11–A12 | One relationship declaration across pairs, existence, absence and per-parent measures. Check duplicates, unmatched rows, self-joins and empty groups. |
| [M10.4 · Trust](#m104--trust) · implemented | 12–15, 18, R7–R8, P1–P6 | Check required failures, warnings, witnesses, unknown proofs, hidden fields and denial before reads. Test both bridge directions independently. |
| [M10.5 · Execution](#m105--execution) · implemented | 07, 08, 17, A13, E1–E4 | Count opens, reads, callback invocations and cancellations. Demonstrate a single consumer and no implicit drain. Distinguish an opaque page token from cursor state. |
| [M10.6 · Time](#m106--time) · implemented | 16, 19, L1–L9 | Replay repeated arrivals, replacements with equal totals, hidden edits, deletes, gaps and recovery. Compare emitted batches and read counts with complete recomputation. |
| [M10.7 · Requests](#m107--requests) · implemented | W1–W9 | Submit the same request through console, JSON and tool discovery. Vary one forbidden clause, permission, key or limit at a time. Refuse invalid requests before reading. Detect overflow during execution without publishing partial state. |
| [M10.8 · Providers](#m108--providers) · implemented | 14, 15, 17, D1–D10 | Compare local, SQLite, SQLx/PostgreSQL, MongoDB, JSON documents, redb, Parquet and Qdrant where supported. Test actual bindings, first errors, read counts and deliberate refusals. |
| [M10.9 · Integration](#m109--integration) · implemented | All cases, especially W5–W9 and L6–L9 | Exercise discovery, cached parsing, bounded subscriptions and recovery in the [review queue](../examples/review_queue/examples/follow.rs). |

**Review each slice twice.** Give a human and an agent the call site with its
inputs, hiding the answer column. Ask what qualifies, what comes back, when
work happens, which authority applies and what can fail. Then give them only
the task and ask them to write the call. If either needs to know an internal
type, guesses a different answer or finds a second equivalent path, revisit
the design. [M11.5](#m115--independent-use) records the agent pass.

For the implementation review, show the removed public entry points and
internal branches beside the surviving code. Compare compile diagnostics,
allocations, reads and first errors where affected. Moving the same work into
macros, traits or an adapter counts against the change. Convert the winning
calls into [executable examples](tests/cases.rs) and replace these sketches
as each slice lands.

## M11 — How few concepts do we need?

### M11.0 — Name what travels

**Ask a source a question. Use the answer.** If the whole job is
“how many tickets are open?”, start and finish with
`tickets.query(|t| t.open).count()?`.

Name a **rule** when the condition stays the same and the questions
change. Name a **question** when the answer you want stays the same and
the inputs change.

Now the team wants to lower the review cutoff from eight points to five.
**Who would that help?** A reviewer wants a count, a developer wants an
example and the UI needs to know when the count changes.

```text
let open     = Ticket::rule(|t| t.open);
let current  = open.and(|t| t.points >= 8);
let proposed = open.and(|t| t.points >= 5);
let added    = proposed.except(&current);

let possible = added.is_satisfiable();
let count    = added.count();
let here     = tickets.ask(&count)?;
let visible  = tickets.under(&owner_nine).ask(&count)?;
let incoming = feed.running().ask(&count);
let pending  = table.follow(signals).ask(&count);
```

[Run the example](SCENARIOS.md#which-tickets-would-a-lower-cutoff-add)
with the [guide tests](tests/cases.rs). A witness exists. One ticket
qualifies. Owner 9 sees zero. Deliver ticket 2 twice at five points, then
raise it to eight. The arrival count goes from 1 to 2. The current count
goes from 1 to 0. The very same edit **enters** `current` and **exits**
`added`. The row alone cannot tell us which event happened.

| What needs to travel? | Name it | What the next caller can still decide |
| --- | --- | --- |
| Which tickets qualify | **Rule** · `added` | Test one, combine it with another rule, seek a witness, count, list or track matches. |
| How many qualify | **Question** · `count` | Supply the data, narrow access, ask once or follow the result where supported. |

An **answer** is what the caller gets. A number can go straight to a badge.
A list can be input to another question. A witness can go straight back to
`matches`. No conversion to a universal answer type. The application already
has a source, whether that is a slice, a table, a feed or two inputs to a join.
A proof needs no invented table of all possible tickets.

### What survives attempts to simplify it?

- **Keep rules.** Knowing that two tickets qualify tells us nothing
  about which ones a new cutoff would add. A Boolean about ticket 2
  cannot be applied to ticket 3. A rule can.
- **Keep questions.** `added` alone leaves the answer open. Even `bool`
  leaves a choice between “any?” and “exactly one?” Two matching copies
  give different answers. An ordered, unfinished selection can still be reused
  before choosing a terminal. Nobody needs to learn a plan type to do that.
- **Keep the source visible.** A repeated arrival, an updated row and a
  progress callback have different meanings. Only the first adds another
  occurrence. The endpoint also determines whether the caller waits.
- **Keep authority independent.** A caller can replace `current` with
  `proposed`. They cannot replace `owner_nine` on a restricted source.
  Filtering by owner after taking the first row can lose the first allowed
  row. Presenting a masked field grants no right to filter by its raw value.

**The composition test.** If someone wants to keep asking, return something
the next call already understands. Both `proposed.except(&current)` and
`policy.failing()` give back a rule. Both inherit counting, proofs and
edit classification without a single operation specific to either case.

**The deletion test.** Remove a choice and try the smallest input that
could make two readings disagree. Keep a distinction when it changes the
answer, first error, authority or work the caller agreed to.

### Check the whole surface

Each row groups jobs from the [scenario index](#scenario-index) by the
decision a caller makes. The examples above exercise one path through these
jobs. The table is a design review of all 79 cases, independent of method
names and crate boundaries.

| Caller’s decision | Reuse | Case that forces a distinction | Cases |
| --- | --- | --- | --- |
| Which inputs qualify? | Combine conditions, parameterize them or take their difference. | Zero is a threshold. A missing threshold adds no test. A window fixes where the next test applies. | 04, R1–R5 |
| What should come back? | Finish a selection with a value, row, list or summary. | One summary sees one population. Separate reads can disagree. Order, ties, missing values, borrowing, moving and editing matter to the caller. | 01–03, 09, 11, R6, A1–A5, A7–A10, D4–D5 |
| What counts as one? | Name the relationship once for pairs, existence or a measure per parent. | Two children give two pairs and one matching parent. A parent with no children passes “every” and fails “at least one”. Both inputs keep their scopes. | 05–06, 10, 20, A6, A11–A12, P3, D6–D7 |
| Why did it qualify? Could it ever qualify? | Reuse conditions in validation, audits, proofs and host integrations. | A warning can accompany success. An evaluation error, a failed rule and an undecided proof require different responses. | 12, 14–15, 18, R7–R8, P1–P2, P5–P6 |
| What may this caller ask or receive? | Carry the grant through discovery, checking, execution and presentation. | A predicate must refuse a requested page. A bounded read can return it. A complete keyed answer must refuse it. Encoding an answer needs no second read. | 13, P4, W1–W8 |
| How do I consume this run? | Pull rows, request batches, call a consumer or observe progress. | A stopped cursor, a failed write and exhausted input differ. A continuation across requests needs stable order. | 07–08, A13, E1–E4 |
| What changed? | Apply the same question to arrivals or refreshed state. Compare visible answers by identity when needed. | A swap preserves a count. A hidden edit can advance a revision silently. A gap requires recovery. Routing finds interested listeners. | 16, 19, L1–L9, W9, D8 |
| Can this source do the work? | Bind, inspect, run and compare against the same reference answer. | Index advice cannot tell you how many rows a run delivered. An unsupported operation must fail before an implicit unbounded transfer. | 17, D1–D3, D9–D10 |

### M11.1 — Semantic continuity

**Implemented.** Change one thing at a time. Name a condition, keep its
current inputs, choose the answer, review access and follow that answer.

```text
let qualifies = Ticket::value(|t| t.open && t.points >= minimum);
let here      = tickets.query(&qualifies).count()?;
let urgent    = Ticket::rule(&qualifies);
let count     = urgent.count();
let checked   = count.under(&permit)?;

let local     = tickets.ask(&checked)?;
let stored    = table.ask(&checked).await?;
let updates   = table.follow(signals).ask(&checked);
```

**Naming.** The [Boolean calculation](QUERY.md#rules-plans-and-questions)
uses the same closure as `select`, `every` and a policy clause. Capture it
as a rule when its inputs must stay fixed. If the minimum rises from
five to six, a five-point ticket can still pass the saved rule and fail
the next use of the calculation. Use `urgent.on(&tickets)` at the start of a pipeline, and `urgent.test()`
after another stage or inside a larger expression.
Keep those meanings distinct. A blanket argument trait for `query(&rule)`
[loses untyped closure inference](../core/linqr/tests/ui/naive_arg_trait_loses_closure_inference.rs).
The [frontend tests](../core/linqr/tests/frontend_parity.rs) cover the
capture point, stage order and self-join roles.

**Review.** The [checked handle](../core/linqr/src/guard/restricted.rs)
binds its permit to the source at execution and delegates to the ordinary
question. It never exposes the unrestricted question. Two small forwarding
implementations cover synchronous and asynchronous sources.
[Refresh](../adapters/linqr-stream/src/changes.rs) repeats an async read
without unpacking the question. A [reviewed sum](../integration/tests/questions.rs)
survives a replacement with the same total, then falls to zero.
A [compiled page](../integration/tests/keyed_changes.rs) is read twice
and delivered once. The source still checks narrower grants before reading.

**Edits.** A [keyed selection](../adapters/linqr-wire/src/exec.rs) owns one
rule and projection across the baseline and each edit. It compares visible
pairs, including their keys. A single listener needs no registration.
For fan-out, the router owns the index and returns an ID. The selection
still checks the actual row. The [review queue](../examples/review_queue/examples/follow.rs)
builds without the router feature.

| Before | Now | Meaning |
| --- | --- | --- |
| `checked.on(&table).await?` | `table.ask(&checked).await?` | Review once. Intersect the grant with source restrictions on every read. |
| `table.follow(signals).ask(&make_question())` | `let q = make_question(); table.follow(signals).ask(&q)` | A saved question stays borrowed for the stream lifetime. Inline terminals own their question. |
| `selection.under(&extra)` | `selection.under(&extra)?` | Check demands immediately. Bind the same source restrictions before both the snapshot and the edits. |
| `subscription.present_change(before, after)?` | `selection.change(before, after)?` | Advance even a silent revision. Both `change` and `present` report `WireExecError<EvalError>` so authorization and row errors remain distinct. |
| `subscription.id()` and `subscription.present(&row)?` | `let id = selection.subscribe(&mut router)?; selection.present(&row)?` | Enable `linqr-wire/router` only for routing. Direct core registration borrows the filter with `router.subscribe_permitted(&permit, &rule)?`. |

### M11.2 — Rules and authority

**Implemented.** A finding gives the caller a code. Ask which other
eligible tickets have the same problem. The [handoff example](../README.md#checking-a-queue-handoff)
finds ticket 43. It passes every requirement and still needs attention.

```text
let size     = rules.rule("large").expect("declared above");
let review   = size.failing().select(|t| t.id).all();
let eligible = tickets.under(&permit);
let flagged  = eligible.ask(&review)?;
```

**What the policy adds.** A [declaration](../core/linqr/src/policy.rs)
gives an ordinary rule a code, severity and explanation. Composition and
severity selection share the declarations. Structural comparison reads
each rule’s own bindings, so thresholds of five and eight remain distinct.
[Static verification](../core/linqr/src/verify/mod.rs) borrows the same rules.
Required checks combine with `&`. An audit combines all selected checks
and uses the policy itself to explain the rows. This removes the policy
arena, both cached predicates, the custom conjunction builder and `AuditOp`.
Save the resulting rule or question for repeated execution.

**What the rule cannot decide.** A warning does not reject a submission.
One failed requirement can settle membership. An independent requirement
can still raise an error while explaining that rejection. [Checked scans](../core/linqr/src/collections/prepared.rs)
yield a row before inspecting the next one. [A first-row division by zero](../integration/tests/semantic_laws.rs)
therefore reaches batch validation and triage before a second-row overflow.
Infallible scans keep their 64-row blocks.

**What stays sealed.** The host can use a rule to narrow a source. A
caller can change their own condition, never that restriction. Grant
intersection applies the same restrictions in the same order before and
after binding. A [constant failure](../core/linqr/src/guard/tests.rs)
can select every row with no field reads, yet the remaining diagnostics
can test a protected field. Check all plan and terminal uses before
publishing access or opening the source. An [explicitly presented diagnostic](../integration/tests/guard.rs)
also checks all grants before reporting access to a value.

| Before | Now | Meaning |
| --- | --- | --- |
| Recreate a predicate from a finding’s code | `policy.rule(&finding.code)` | Borrow the captured condition for passing. A missing code returns `None`. |
| `Question<T, AuditOp<T>>` and `audit.terminal().policy()` | `Question<T, Policy<T>>` and `audit.terminal()` | The terminal owns the declarations used for explanations. |
| `policy.visit_fields(visit)` or `terminal.explained(visit)` | `terminal.visit_columns(&mut visit)` with `linqr::question::Terminal` in scope | The callback receives a field and its use. Review the complete question with `under`. |
| `arena.cmp_structural(a, b)` | `arena.cmp_canonical(a, b)` | Compare expressions in one arena by canonical order. Cross-capture structural comparison is internal. |
| Assume a full mask before the next input block | Use the start index yielded by `selection_masks` | A fallible filter yields one row at a time. |

Each declaration must capture successfully. The combined rule has its
own expression budget. Check `rule.prepare()?` before distributing a
large rule. A refused rule remains a refusal, including as a scope.

### M11.3 — Time

**What changed for this listener?** Ask the same selection for a complete
answer or the effect of one edit. Give each revision to one view.

```text
let rows = source.ask(&selection)?;
view.reset(CompleteSnapshot::with_revision(rows, 10))?.apply(&mut queue);

if let Some(batch) = view.advance(11, selection.change(before, after)?)? {
    batch.apply(&mut queue);
}
```

**Where equality belongs.** [`Delta::between`](../core/linqr/src/ir/plan.rs)
compares two visible answers. A rule compares checked leaf values. A
[selection](../adapters/linqr-wire/src/exec.rs) compares a permitted key
and the presented row, including any veils. A private field can contain an
invalid float without affecting that comparison. A [router](../core/linqr/src/router.rs)
can identify both matching sides without making a decision about equality.

**What still requires state.** Two changes to one key can cancel. An
edit can move a row to another key. A log can supply only the previous
key. The [view](../adapters/linqr-stream/src/keyed.rs) compares the final
value for each affected key with the listener’s last answer. A refresh
borrows that previous value and a log can move it into the delivery.
Only a complete answer proves that an omitted key left. After lost history
the same `refresh` operation yields a replacement baseline.

| Before | Now |
| --- | --- |
| Merge two lists of subscription IDs or compare whole rows before projection | `for (id, was, now) in router.route_pair(before, after)?` and pass the matching sides to the listener’s selection. Use `route_cdc` for whole entities. |
| `view.advance(rev, change.map(KeyedEdit::from))?` | `view.advance(rev, change)?`. Collect all edits for the revision before advancing when there are several. |
| `view.advance(rev, [])?` | `view.unchanged(rev)?` for a known empty revision. A typed empty iterator or a selection’s `None` also works with `advance`. |

[Generated histories](../integration/tests/keyed_changes.rs) compare ordered
deliveries and fresh answers across input switches and recovery. The
[benchmark](../integration/benches/keyed_subscriptions.rs) checks both full
images and key-only updates against a separate map. Its consumers no longer
merge hits or track a second list of subscriptions to advance.

### M11.4 — External questions

**Which questions may this caller ask?** The host supplies a permit and
chooses an answer. A [console](../adapters/linqr-codec/src/lib.rs) names
the entity once. Tool descriptions, text help and compilation share the
[allowed uses of each field](../adapters/linqr-wire/src/schema.rs).

```text
let answers = permit.answers(limits);
let console = Console::new("tickets", &answers)?;
let tool = answers.describe_tool("search");

let question = console.parse("tickets where open=true count")?;
let answer = tickets.ask(&question)?;
format.write(&answer, sink)?;
```

Use `answers.json(value)?` for an agent request or
`console.parse_tokens(&args)?` for a CLI. Both return the same
`PreparedAnswer`. An ordered page retains its cursor when written to
another sink. [The integration test](../integration/tests/keyed_changes.rs)
compares text, CLI and JSON against the same masked answer and counts
provider reads during presentation.

**One grant, three uses.** A predicate offers filter fields alone.
A bounded answer can also order and project. A complete watch needs
an unmasked key and has no sorting. A field granted solely for sorting
therefore disappears from a watch, including from suggestions and tool
metadata. A key denied for projection disables the entire watch.

**What the host still owns.** Choose the caller and source, bind additional
restrictions before discovery, rebuild indexed names after a grant change,
and explicitly handle custom clauses. Compilation checks the request again.
The source can narrow the grant on every read. A tool schema or cached
parse cannot confer access.

| Before | Now |
| --- | --- |
| `use linqr_wire::WirePermit;` for compilation | Import `linqr_wire::Questions`. `Questions` owns compilation, JSON input and tool descriptions. |
| Register an entity, repeat the allowed column uses in `build_allowed`, check its name and compile the decoded query | `Console::new("tickets", &answers)?.parse(input)?`. Keep the console for repeated input. `CodecError::Refused` preserves the wire error. |
| `answers.compile(&WireQuery::from_json_value(value)?)?` | `answers.json(value)?`. Use `compile` for an already decoded request. |
| A custom dialect with `build_allowed` | `Codec::builder().questions("tickets", &["t"], &answers).clause(Clause::flag("watch")).build()?`. Decode, claim the extension and compile under the chosen authority. |
| All registered keywords and column names in help | `console.describe()` lists relevant keywords and each column’s `usages`. A restricted catalog with a non-projectable field withholds the full schema. |

### M11.5 — Independent use

**Agent exercise.** At M11.4 (`010fbf8`), three independent Codex sessions
read the same four [observatory frames](SCENARIOS.md#can-you-predict-the-observatorys-answers)
without a repository or documentation lookup. Each predicted a result,
then wrote a new question. A second task tested a permitted console and
JSON tool. Only after recording both attempts could each reader consult
the [quicksheet](QUICKSHEET.md). The runs share a model. They test
repeatability on these prompts. Human usability remains unmeasured.

| Task | First prediction or draft | What resolved it |
| --- | --- | --- |
| Pick the longest West exposure | All three chose ID 3 and an empty vector when nothing qualified. They expected `ask` to read the source. Two were unsure whether `under` filtered eagerly. | The mandatory scope applies before ranking. `all` chooses the result shape. `ask` reads the vector. |
| Count and sum together | All three wrote `long.aggregate(…)` with the right tuple and measures. | All found `summarize` under terminals. The checked answers are `(3, 210)` overall and `(2, 120)` at West. |
| Read `permit.keyed(1)` | Readers considered a key value, key width, truncation and capacity. None confidently predicted the point of failure. | All inferred overflow at `ask` after lookup, but the guide left that timing implicit. They correctly distinguished a filter-only edit from an exit. |
| Offer a bounded JSON tool | Two invented `Tool::new` and one guessed `permit.tool`. | All three found `answers.describe_tool` and `answers.json`. The same prepared question works on the plain vector. |

The guessed method and constructor names failed Rust compilation.
The corrected calls run in the [guide tests](tests/cases.rs), including
an empty selection, the tie, a longer exposure outside the grant, one allowed
row, overflow, edits and a request refused before reading.

**Countercheck.** A separate Claude run found `summarize` unaided but
read `keyed(1)` as a key value and questioned whether the permit survived.
In separate prompts, `CompleteByKey { max_rows: 1 }` still suggested
truncation. `complete_within(1)` and `all_or_error(1)` left the unit
unclear or missed the failure. With `AllOrError { max_rows: 1 }` the
reader predicted an error at `ask`. An additional run reproduced that
prediction but remained unsure about authority. A reference-only attempt
also guessed SQL clause order. After adding a full command and its
authority to the quicksheet, a fresh run got the grammar, grant and
overflow right. Its snippets omitted the `Questions` import and passed
bare references to `change`. Both failed compilation. The sheet now
names the trait and shows the optional sides of an edit.

**Transfer check.** A fresh Claude session saw just the revised external
questions section and a parcel task, without the observatory example.
The draft compiled and ran against `(id, depot, grams)` inputs
`(1, 8, 900), (2, 4, 600), (3, 4, 700)`. A depot 4 grant returned IDs
2 and 3. A complete selection of IDs weighing at least 500 grams exceeded
a one-row budget. Changing parcel 2 from 600 to 800 grams produced no
visible edit. All three outcomes agreed with the predictions. The draft
redeclared the two supplied versions and expressed uncertainty about
whether `answers` consumed the permit. It borrows the permit. These are
qualitative observations.

**Decision at M11.5.** We kept `summarize` and indexed it under aggregates.
[The parcel exercise](#what-the-parcel-exercise-revealed) led us to revisit that choice. Keep tool discovery and JSON checking on the
same questions. A second tool builder would duplicate authority and limits.
Remove the separate keyed constructor and the unlabelled integer that
represented a complete snapshot. One `answers` method accepts either
budget. The same `AllOrError` value reaches the overflow check. The
generated tool schema also explains the failure.

| Before | Now |
| --- | --- |
| `permit.keyed(n)` | Import `linqr_wire::AllOrError` and use `permit.answers(AllOrError { max_rows: n })`. Every key must be visible and selected. Overflow still fails the entire read. |
| `Requests<T, usize>` | `Requests<T, AllOrError>`. A bare integer is refused at compile time. |
| `permit.answers(Default::default())` | `permit.answers(WireLimits::default())` selects ordinary bounded reads explicitly. |

### M11.6 — Ablation

A caller should choose what the answer means. The representation of an
input rarely deserves another verb. Repeat the
[observatory exercise](SCENARIOS.md#can-you-predict-the-observatorys-answers)
with the limit taken from an optional command-line argument, or the
request taken directly from a JSON body. Neither change needs a new
question or a new import.

| Caller decision | What carries it |
| --- | --- |
| How many rows? | `skip(offset).take(limit)` accepts integers and optional integers. `None` adds no logical stage. `Some(0)` is a real bound. The staged type still prevents a window from becoming a permission rule. |
| Which rows and columns? | `Permit` carries the scope and column decisions. A borrowed context stays borrowed. A stored permit owns its context. Reviewed questions and wire requests use the same `source.under(&permit)` as a direct read. A narrower source still wins. |
| Which answer may the caller request? | Import `linqr_wire::Questions` once. The permit chooses the budget. A prepared family can describe and check requests but cannot replace its budget. `answers.json(input)?` accepts `&str` or `serde_json::Value`. |
| What belongs to the host language? | Attach syntax, aliases, help and validation to one `Clause`. The same declaration can be serialized for discovery and reused to build the parser. The host still handles its extensions explicitly. |

**What disappeared.** The adapter no longer needs a second trait for
restricting a source. The console no longer queues edits to look up by
name, copies each clause into a different descriptor type or supports two
ways to declare a space-separated value. Host and entity aliases share
one validation pass over each namespace.

| Earlier spelling | Current spelling |
| --- | --- |
| `skip_opt(n)`, `take_opt(n)` | `skip(n)`, `take(n)`, also on joined inputs |
| `rule.into_plan().count()` | `rule.count()`. At a typed conversion boundary use `Plan::from(rule)` or `Rule::try_from(plan)?` for a whole-row plan. |
| `Grant<'a, T>` and the stored alias `Permit<T>` | `Permit<'a, T>`. Use `Permit<'static, T>` for a stored field. Local calls usually infer both. |
| `WirePermit` plus `Questions`, separate JSON constructors | `Questions`. To keep a decoded request use `WireQuery::try_from(input)?` and `answers.compile(&request)?`. |
| `CodecBuilder::new()` and named clause edits | `Codec::builder().clause(Clause::flag("watch").doc("Refresh until stopped"))`. Import `linqr_codec::{Clause, Codec}`. |
| `ClauseSpec`, `ClauseDescriptor` and `allow_space_sep` | `Clause::key_value("width")` requires `width=256`. `Clause::keyword("mode")` accepts `mode=gray` and `mode gray` and formats both as `mode gray`. Use `Clause::nested` for a nested query. |
| Raw entity registration with or without aliases | Prefer `.questions("tickets", &[], &answers)`. Reserve `.schema("tickets", &[], Ticket::schema())` for trusted full-schema use. |

**Where deletion cost more.** In a Rust inference probe, implementing the
same `Under` trait for closures and rule references made
`rows.under(|t| t.open)` fail with E0282. Keep the direct closure bound
on `scoped` and use `under` for a rule or permit. Likewise `rule.test()`
lends a predicate to a closure position. Keep `AllOrError { max_rows }`
explicit because truncation changes the meaning of an exit.

## M12.0 — Public documentation

The [README](../README.md), [crate guide](../core/linqr/README.md)
and [tour](wiki/Home.md) start with tickets 41 and 43. A dashboard needs
their count. A reviewer needs their IDs. Both questions use the same rule.

The [guide tests](tests/cases.rs) check what happens when Jo takes 41
and when a second edit swaps the remaining ticket. The count changes
only once. The [agent playbooks](AGENT-SKILL.md) and
[quicksheet](QUICKSHEET.md) distinguish arrivals, current totals and
membership changes.

Use the [observatory exercise](SCENARIOS.md#can-you-predict-the-observatorys-answers)
to test whether a new reader can transfer those choices to another domain.
Running the examples verifies the answers. It cannot establish how easily
someone will find them.

### What the parcel exercise revealed

At `8545bcf`, three independent agents (Codex, Claude Haiku 5.5 and GLM 5.3)
worked through a parcel depot with two docks. They predicted an ordered
result, an empty answer and the read at `ask` correctly. All three guessed
`aggregate` for count and weight, as the readers at M11.5 had. None got
both measures from the README alone.

With public guides and no compiler feedback, 10 of 15 first attempts met
the full request. Each reader tried all five tasks.

| Task | Passed | What mattered |
| --- | ---: | --- |
| Reuse one question for the depot and dock 1 | 3/3 | The answers were `(3, 150)` and `(2, 60)`. |
| Consume arrivals and leave a SQLite watch unpolled | 1/3 | Two readers drained the finite watch. A live watch could keep them waiting. |
| Describe and run a bounded JSON tool | 3/3 | A one-row limit let the caller count four rows and refused a request for two rows. |
| Refuse a partial snapshot and compare visible IDs | 2/3 | A whole-row comparison reported a weight change even though the ID stayed the same. |
| Find new matches and generate a possible example | 1/3 | One reader queried a proof result. Another asked a rule for a witness directly. |

The most revealing mistake compiled. A reader fixed the weight edit by
matching and projecting each row manually. Moving the fixture to dock 2
exposed a false exit for a listener confined to dock 1. The permitted
selection stayed silent on both versions of that test.

Six fresh sessions tried two README edits. Naming the method in a link
helped one of three write the aggregate. A worked expression gave all
three the right measures, but only one reused the question across scopes.
The other two tried to combine rules with `local.and(&bulky)`. The README
now shows the same question asked twice. These small, agent-only trials
suggest where to look. They do not measure human usability or establish
that the revised API is easier to discover.

## M12.1 — Semantic ownership

A question names the measures. The source supplies the scope. A selection
knows what the listener can see. A rule describes a set of possible rows,
so one difference works both on stored data and in the verifier.

| Before | Now |
| --- | --- |
| `plan.summarize(build)`, `summarize_fields` | `plan.aggregate(build)`, `aggregate_fields`. Use the same verb on bound sources and joins. |
| JSON `summarize` or grouped `aggregates` | One `aggregate` map. Add `group_by` to get one answer per key. Without measures, `group_by` still returns the keys. |
| `rule.change(before, after)?` | For a listener, call `selection.change(before, after)?`. For complete source rows, use `Delta::matching(&rule, before, after)?`. |
| `current.compare(&proposed).added` | `let added = proposed.except(&current);` then `added.is_satisfiable()`. Ask `added.count()` to measure actual impact. Reverse the operands for removals. |

The [README tests](tests/cases.rs) check both totals under different
scopes. The [wire tests](../adapters/linqr-wire/tests/wire.rs) add keys
to the same measures and check discovery against execution. The
[listener test](../integration/tests/keyed_changes.rs) distinguishes an
invisible edit, a visible exit and a row outside the grant. The
[ticket example](../examples/tickets/examples/rule_change.rs) generates
a newly eligible ticket and runs the same rule against three sources.

**Replay.** All three original cold attempts still failed to compile.
Two tried to read fields from the group. One called `sum()` without a
selector after projecting a weight. The verb alone solves only part of
the problem. [M12.2](#m122--measures-on-values) revisits these attempts.

The original whole-row listener mistake now fails at compile time.
After applying the changes above to the readers’ code for totals, visible
edits and rule differences, all nine cases passed the parcel assertions.
That checks the migration. Discoverability still needs a fresh trial.

## M12.2 — Measures on values

Read fields the same way in a filter, a projection or a total. Count rows
with `p.count()`. Reduce a value with `p.kg.sum()`. Add a grouping key
when you need separate answers.

**Migration**

| Before | Now |
| --- | --- |
| `g.sum(\|p\| p.kg)` | `g.kg.sum()`. Use the same form for `min`, `max` and `avg`. |
| `g.sum(\|p\| p.qty * p.price)` | `(g.qty * g.price).sum()` |
| `g.sum(&weight)` | `g.value(&weight).sum()`. The selector can also be a `q!` expression. |
| `g.key` for the group key | `g.key()`. A field named `key` remains accessible as `g.key`. |

A bare field still needs a reduction to appear in the answer. Only a
keyed group has a key, and only a group in memory can retain `g.rows()`.
Counting includes rows with absent fields. Value measures skip nulls.
For one total, `parcels.sum(|p| p.kg)?` still works.

Aggregate and group closures take a `Group` by value and must implement
`Fn`. Keep them pure. Capture can visit the closure again to trace each
branch of a row expression. Choose the value inside a branch and keep
the operation fixed. For example, sum the result of
`if p.cleared { p.kg } else { 0.into() }`.

The row proxy supplies the fields. The existing projection tracer captures
the operands together. `PortableGroupShape` replaces the separate `Summary`
builder and `SummaryShape` contract for totals. Keys, counts and retained
rows have no operand. The plan still carries the same measures to the
evaluator and providers.

Joins now supply the row roles to the ordinary filter, projection and sum.
For explicit bounds, replace `IntoJoinFilter` with `IntoFilter` and
`IntoJoinSelect` with `IntoSelect`. A joined sum uses the same `IntoSelect`
and numeric output bounds as a single source. `IntoJoinMeasure` is gone.
The [join tests](../core/linqr/tests/joins_and_seek.rs) compare sums before
and after projection, including division by zero.

**Replay.** Two of the three original parcel attempts passed unchanged.
The third passed after replacing `p.id.count()` with `p.count()`. All
three returned `(3, 150)` for the depot and `(2, 60)` for dock 1. This
reuses the original code, so it tests those guesses once they were known.
A fresh trial would tell us what readers try next. The
[grouping tests](../core/linqr/tests/grouping.rs) cover both forms,
empty input, fields named `key` and conditional operands.

## M12.3 — Business workflows

Start with the question someone asks at work. A new reader should be
able to recover that question just by reading the call. The
[design principle](../VISION.md#principles) applies to the everyday API,
the first example and the tests that keep them honest.

| What the order desk needs | M12.3 spelling |
| --- | --- |
| How many orders are open? | `orders.query(\|o\| o.open).count()?` |
| Does this invoice qualify? | `overdue.matches(&invoice)?` |
| What do customers owe on overdue invoices? | `invoices.matching(&overdue).sum(\|i\| i.balance)?` |
| How many can this manager see? | `invoices.under(&access).matching(&overdue).count()?` |
| What did we have outstanding at each close? | `let exposure = overdue.sum(\|i\| i.balance);` then `march.ask(&exposure)?` and `april.ask(&exposure)?` |
| When does the stockout count change? | `stock.follow(signals).matching(&out_of_stock).count()` |

The [20 requests](../integration/tests/business_flows.rs) started as
business examples before the API review. They include the cases where a
shorter call could hide a different answer. Two unpaid bills count twice
toward debt and once toward the number of customers. A reminder policy
can admit a possible invoice even when no such invoice is on file.
A repeat delivery changes a running count and can leave a snapshot unchanged.

### What the dive exercise showed

At `f7899e8`, Codex, Claude and GLM each attempted six tasks without
example calls. All three predicted the underlying numbers and IDs. None
of the 18 submissions compiled. In fresh sessions with self-directed
access to public documentation, all 18 passed unchanged on four datasets.
Neither group had compiler feedback. These were three model families
attempting related tasks, with no human participants.

Every reader who used the docs reached for `q!` to award conditional
credit and expressed uncertainty about optional extrema. The
[guide](QUERY.md#group-members-or-compute-measures) now shows an ordinary
`if` and the result of a count, sum and maximum when both estimates
are missing. The exercise predates this change. A fresh first-read test
would measure how much readers can infer from a single working count.

### Migrating saved conditions at M12.3

[M12.4](#m124--one-predicate-vocabulary) supersedes this spelling.

| Before | Now |
| --- | --- |
| `overdue.on(&invoices)` | `invoices.matching(&overdue)` |
| `overdue.on(feed)` | `feed.matching(&overdue)` |
| `lines.on(&items).query(shipped.test())` | `lines.on(items.matching(&shipped))` |
| `files.query(\|f\| f.matching(pattern))` | `files.matching(pattern)` or `files.query(\|f\| f.matches(pattern))` |

`matching` accepts a borrowed rule or consumes an owned one. On a source
it starts an ordinary whole-row query. After a window or projection it
applies the rule to the rows at that point. A mandatory `under` scope
still runs first. Inline closures keep `query` and their inferred types.
Use `rule.test()` where a predicate is needed, such as `every` or `must`.

A saved ordering, window or projection still binds with `plan.on(source)`.
Generic code accepting both rules and staged plans can save the answer
shape and use `source.ask(&plan.count())`. Code that needs `on` on a
generic plan requires `M: StagedMode<Staged = M>`.

The separate relationship filter and `linqr_fs::Matching` are gone.
A file pattern supplies a `Rule<FileEntry>` through `linqr::query::IntoRule`.
The [composition tests](../core/linqr/tests/composition.rs) and
[file tests](../adapters/linqr-fs/tests/files.rs) check stage order,
bound values and matching results through the existing plan.

## M12.4 — One predicate vocabulary

Name a reusable condition once with `Rule`:
`let ready = Batch::rule(|b| b.sealed && b.kg >= 30);`

| What do we want to know? | Write |
| --- | --- |
| How many weigh less than 35 kg? | `batches.query(\|b\| b.kg < 35).count()?` |
| What do the ready batches weigh? | `ready.on(&batches).sum(\|b\| b.kg)?` |
| Is this batch ready? | `ready.matches(&batch)?` |
| Is every batch ready? | `batches.every(ready.test())?` |
| How many ready batches can this mill see? | `ready.on(&batches.under(&local)).count()?` |

**Decision after review.** The M12.4 draft tried pairing `T::value` (for live
reusable Boolean closures) with `T::rule` (for frozen rules), which brought
back a two-variable README dance and a per-call re-capture trap in
`Matches::matches`. Removing `Matches` on closures, restoring `Plan::on` on
`Rule<T>` (lifting the `StagedMode` restriction), and keeping `T::value` for
value calculations gives users one condition concept (`Rule<T>`):

- Bind a saved rule directly at the start of any pipeline with `ready.on(&source)`.
- Lend `ready.test()` into `query(...)`, `every(...)`, `none(...)`, `unless(...)`,
  `Policy::must`/`warn`, or `q!` expressions; empty-plan entry points share the
  rule's `Arc<PlanData>` with zero allocations.
- Reserve `T::value` for reusable value calculations such as
  `OrderItem::value(|i| i.price * i.qty)`.

**Why the distinction matters.** A `Rule<T>` holds a plan. It cannot
serve directly as a Rust closure. Moving the argument behind a conversion
trait [loses inference](../core/linqr/tests/ui/naive_arg_trait_loses_closure_inference.rs)
for `|b| b.kg < 35`. The closure's return type already tells LinqR how
to capture the condition. `Plan::on` avoids `.test()` at the top level while
keeping `ready.test()` fast, zero-alloc, and strictly validated against
row-dependent branching (`capture_direct`).

## Path to 1.0.0

During [LinqR:Prelude](../VISION.md#prelude), APIs and storage mappings may change without deprecation periods so misaligned designs can be replaced cleanly. Graduating to `1.0.0` requires:

1. Freezing the surviving query, execution, observation, policy and permission contracts and their errors so downstream crates can upgrade across `1.x` without source breaks.
2. Stabilizing `linqr-store`'s `PhysicalTemplate`, `DriverBase`/`SyncDriver`/`AsyncDriver`, and five compiler families (`sql`, `doc`, `columnar`, `kv`, `vector`); `linqr-conformance` and `linqr-fixture` are now publishable for out-of-tree adapter certification.
3. Closing the live-database and resource-limit verification gaps below across supported PostgreSQL, MongoDB, and Qdrant versions.

## Deferred work

### Core

Grouping, analytic windows, related-row predicates, arrays, transparent types
and durations have [implementation records](#shipped-milestones). Keep these
two performance questions open until measurements justify a change.

- Compare fresh and saved predicates over small nullable and text inputs with
  a [native loop](VERIFICATION.md#the-open-tickets-benchmark). A reused closure
  site must observe current bindings.
- Compare time to first row and retained memory for incremental traversal,
  owned sets and maps. Preserve the first observable error on short reads.

### Live subscriptions

[Stream state and capture](../adapters/linqr-stream/README.md#attach-the-latest-state)
now cover two cases that used to require caller-managed state. `with_signal`
attaches the latest observed update to each arrival. `PreRollTracker` and
`PreRoll` retain bounded history until a rule or explicit signal fires.
`#[linqr(ignore)]` uses the same field exclusion as `#[linqr(skip)]`.
Neither spelling changes whole-row ownership or decoding defaults.

**M6.4 complete. Keep read selection with the host.** The
[shared-state study](VERIFICATION.md#one-map-for-snapshots-and-cdc-m63)
supports continuing one authorized view across changes of input. The
[host policy study](VERIFICATION.md#host-policy-m64) found repeatable
regressions with both size rules. Subscriber order changed the first
rule's choices. Averaging removed that dependency but still missed
acquisition costs. Neither rule belongs in the library.

- Revisit adaptive selection only for a concrete source that can describe the
  available reads and their costs before fetching them. Compare against that
  source's best fixed path, including log production when needed, worst
  update time and peak memory. Keep one reconciliation state per subscription.
- **Keep the [key-only projection control](VERIFICATION.md#wire-ablation-study) experimental.** Verify composite keys, veils, denied fields, key changes, and fallible projections before generalizing the shortcut.

### Adapters

Measure ordered reductions on large groups before changing execution
strategies. Compare index advice with actual plans for repeated sorts, windows,
enum ordering and document expressions. Revisit per-binding column mappings
or a `validator` bridge when a workload demonstrates the need. Track gaps in
existing provider behavior under [M14.4](#m144-provider-parity).

<a id="8-horizon"></a>
See [M8](#m8--thin-adapters) for the comparison of planned and observed work.

## Known verification gaps

| Area | Next check |
| --- | --- |
| Live databases | The [workflow](../.github/workflows/ci.yml) defines the required services. [Two populated shards and ARM64](VERIFICATION.md#live-topologies) extend the default services. Check more server versions and failover during a read. |
| Resource limits | [Wide rows, large groups, windows and cancellation](../integration/tests/resource_limits.rs) have tests. The [2 GiB benchmark](VERIFICATION.md#streaming-resource-measurements) measures generated input. Measure wire traffic and server memory separately for remote providers. |
| Optimizations | Test proposed caches against updates and changed parameter bindings. Cross-run totals require an immutable snapshot or an explicit version contract. |
| Portability | Reuse the same datasets across execution modes, comparing values, ordering, and first observable error. |

Any new capability requires an independent expected result and a sabotaged-driver mutation that fails the conformance suite. See [Verification and performance](VERIFICATION.md) and [Architecture decisions](adr/README.md).
