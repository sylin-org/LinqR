# Roadmap

The [design principles](../VISION.md#principles) guide work on the native Rust
query engine. The core track covers the language, plan semantics and execution
on collections. The adapter track extends those operations to other sources and
tests whether each source can preserve their meaning.

Start with [the core](#core), [adapter opportunities](#adapters) or
[known verification gaps](#known-verification-gaps). For supported capabilities,
see the [provider guide](PROVIDERS.md).

| Epic | Main responsibility |
| --- | --- |
| [02](#epic-02--portable-query-intent-and-pull-based-paging) | Portable queries and pull-based paging |
| [03](#epic-03--one-summary-across-vec-sqlite-and-mongodb) | A common summary across memory and databases |
| [04](#epic-04--business-rule-substrate-and-brownfield-interop) | Domain vocabulary, validation and existing applications |
| [05](#epic-05--reductive-flow-architecture-and-production-alignment) | Column types, predicates, execution and SQL compilation |
| [06](#epic-06--unified-aggregates-and-server-side-group-pushdown-completed) | Aggregates and grouping in the database |
| [07](#epic-07--ring-shaped-topologies-core-stream-joins-and-domain-primitives-completed) | Shared adapter code, joins and domain types |
| [08](#epic-08--semantic-reliability) | Complete plans, evaluation errors and exact arithmetic |
| [09](#epic-09--filesystem-queries-and-live-changes) | Filesystem queries and live changes |
| [10](#epic-10--execution-confidence) | Adoption, diagnostics and execution evidence |
| [11](#epic-11--observable-query-semantics) | Expression fidelity and existing database schemas |
| [12](#epic-12--semantic-authority-and-provider-adherence) | Query composition and provider behavior |
| [13](#epic-13--thin-adapters-and-shared-semantics) | Shared expression semantics across both frontends |
| [14](#epic-14--complete-questions-and-live-answers) | Saved questions, reusable filters and live answers |
| [15](#epic-15--single-source-query-semantics) | Stage order, capture and provider evaluation |
| [16](#epic-16--semantic-ownership) | Safe composition, expression effects and required evaluation |
| [17](#epic-17--row-demand-and-completion) | Decisive answers, shared selection and per-run facts |
| [18](#epic-18--composition-and-observation) | Guard order, demand and progress |
| [19](#epic-19--capture-the-fields-a-closure-reads) | Ordered flag reads and shared replay |
| [20](#epic-20--single-expression-capture) | Inline fields and comparisons for both frontends |
| [21](#epic-21--ownership-and-required-work) | Capture identity, observable work, result ownership and release qualification |
| [22](#epic-22--minimalist-ddd-topology-unified-execution-and-verifiable-query-plane) | Bounded-context crate consolidation, unified `Exec`/`Rows`/`Monitor`, multi-relation DAG, DX and strategic wedges |

## Core

### 1. Column types

Integer widths, floats, `Decimal` (plus optional `rust_decimal`), `char`, byte strings, instants,
calendar days, UUIDs, and optional `uuid` / `chrono` / `time` integrations exist
([ADR 0011](adr/0011-column-types.md), [ADR 0023](adr/0023-unified-column-protocol-and-single-pass-rule-lowering.md), [ADR 0027](adr/0027-ring-topology-joins-and-domain-primitives.md)). Remaining:

- **`std::time::Duration` and `SystemTime`** mappings through fallible `try_to_scalar`.
- **List fields** (`Vec<T>`, sets) with `len`, `contains`, `any` and `all`.
- **Float arithmetic**, and arithmetic on integers other than `i64`.

Done when: each new type has a capability with a mutant that fails it.

### 2. An asynchronous execution seam

Sources choose the execution type for reads, watched results, paging and aggregates,
including joined sums. MongoDB and PostgreSQL use native asynchronous I/O. SQLite
schedules blocking work off the polling thread. Exercise cancellation while a reader
is waiting for a worker, a connection or the next batch.

Done when cancelling a pending read releases its resources and a subsequent query
on the same handle succeeds under a constrained connection budget.

### 3. Grouping, aggregates and joins

In scope ([ADR 0010](adr/0010-groups-as-values.md), [ADR 0026](adr/0026-unified-aggregates-and-group-pushdown.md), [ADR 0027](adr/0027-ring-topology-joins-and-domain-primitives.md)). Portable `group_by`, unified aggregates, `.distinct()`, `.with` / `.without` semi-joins, and projected `.join(..).select(..)` exist across collections, SQLite, PostgreSQL, JsonDoc, and MongoDB. Remaining, in order:

- Queries over a group's members inside a projection (`g.rows().order_by(..).take(3)`).
- Composite and residual join conditions, multi-binding `q!` inside join closures, and owned whole-row multi-entity materialization policies.
- `any` / `all` against another source (including universal relationship filters such as
  `orders.where_every(shipments.on(..), |_, s| s.delivered)` alongside `.with` and `.without`,
  across collections, SQLite, PostgreSQL, and MongoDB), `left_join`, and a group join returning
  `(A, Vec<B>)`, with a mandatory scope applied to both sides before matching.

### Query intents selected for design

These examples are proposed spellings. The acceptance cases define what each expression
should mean before it becomes part of the public API.

| Intent | Candidate spelling | Acceptance case |
| --- | --- | --- |
| Keep rows with or without a related match | `orders.with(invoices.on(...))` and `orders.without(invoices.on(...))` | For three orders with three, one and zero invoices respectively, presence yields the first two orders once each. Absence yields the third. A pair-producing join has four matches. Preserve the left input's multiplicity and apply each input's filters and windows before testing the relationship. The positive spelling should read clearly as a filter. |
| Ask for several measures over the same rows | `backlog.summarize(\|g\| (g.count(), g.sum(\|t\| t.points)))` | An empty backlog yields one summary with count and sum both zero. Preserve checked overflow. Verify that Vec can accumulate both in one scan and that a capable database can return the summary in one request. |
| Decide when enough rows qualify | `approvals.query(\|a\| a.valid).at_least(2)` | An open feed can establish true at the second match. A finite run that ends with one match yields false. Specify how short-circuiting interacts with fallible stages. |
| Reuse a scalar expression in different queries | `items.sum(&line_value)` and `items.select(&line_value)` | A domain crate defines the typed expression once. Both uses bind the same arithmetic. Prove Rust can infer ordinary inline closures alongside the named form. |
| Decide whether a query identifies a unique match | `users.query(\|u\| u.email == email).is_unique()` | Proposed Boolean contract after all stages: zero matches gives false, one gives true, two or more gives false. A second match disproves uniqueness regardless of projected values. This describes the observed query result. A database uniqueness constraint governs future writes. |

#### Pulling pages from one execution

An ordered query over a finite source can be pulled in pages. [Paging decision](adr/0018-pull-pages-from-one-execution.md)

<!-- example: draw -->
```rust
let mut pages = ranked.rows();
while let Some(page) = pages.pull(20).await? {
    render(page);
}
```

Each pager owns its position. For a positive request size, a successful pull yields a
nonempty page of at most that size, or `None` at exhaustion. Vec uses the synchronous
spelling `pages.pull(20)?`. With 23 rows, pulls of 10, 10 and 50 yield 10, 10 and 3
rows in order, followed by `None`. An existing `take` bounds the entire query across pulls.

Paging uses the same [run observer and startup facts](../core/linqr/src/watch.rs) as streaming.
At ingest, the source supplies the counts it already knows. After pushdown, an adapter can
supply the exact selected count when opening the result cursor. The observer begins once for
the entire traversal, including when the adapter fetches several pages or driver batches.
The pager reads that run's state synchronously, with no I/O, count query, or lookahead.

| Accessor | Meaning |
| --- | --- |
| `pages.position() -> u64` | The run's `Progress::yielded` count. Starts at zero. Dispatch rows when handing a successful page to the caller, so prefetch and partially assembled pages cannot advance it. |
| `pages.total() -> Option<u64>` | The run's `RunFacts::output_total`, covering the selected rows after filters, skips, and limits. If the source supplies no exact output total, this stays `None` through exhaustion. |
| `pages.percent() -> Option<u8>` | The observer's whole percentage when `output_total` is known, rounded down. With only an input total, the pager returns `None` because its percentage measures results delivered. A known empty result reports zero until successful exhaustion, then 100. |

For a filtered result of 25 rows from 1,000 inputs, delivering 20 gives position 20 and,
with an exact output total, 80 percent. Driver prefetch leaves the position unchanged.
An ordinary cursor with an unknown result count reports position 20 and leaves both
optional values absent. At exhaustion its position gives the final number delivered. A
requested `take(25)` alone supplies only an upper bound.

The source chooses how to advance. A Vec can retain an iterator, a database can retain a
cursor and unread batch rows, or a SQL adapter can fetch ordered windows. The requested size
controls delivery to the caller. For repeated SQL reads, a total order breaks ties and the
read consistency contract determines what happens if the underlying rows change. Test a
page boundary that falls inside a tie and an insert or deletion between reads before claiming
snapshot traversal. A continuation token for a later request is a separate design question.

### 4. Expressions

- Text: `ends_with`, case-insensitive comparison (`starts_with` and `contains` exist).
- Ordered comparison on `Option` columns in the frontends. The template already defines it (a
  null operand makes it false); only hand-built templates reach it today.
- Quantifiers over nested collections: `.any(..)` and `.all(..)`.

### 5. Capture and execution costs

[Capture measurements](VERIFICATION.md#measured-cost-of-capture) separate
the cost of finding decisions from execution. [Epic 20](#epic-20--single-expression-capture)
covers single fields and integer comparisons. For compound predicates, measure
how often replay needs a second entry and the cost of allocating it.

The [open-tickets benchmark](VERIFICATION.md#the-open-tickets-benchmark) exercises shared
field preparation, filter composition and several terminal consumers. The remaining experiments
are reducing capture cost on tiny collections and measuring additional native predicate
operations, including nullable comparisons and text, against their expression evaluator.
Repeated calls from one closure site must bind current thresholds and read current rows.

Caching MongoDB totals across executions would require an explicit immutable snapshot,
source version or staleness contract.

### 6. Declaration and frontend polish

- Let `source.query(&plan)` and `query.query(&plan)` accept a full detached plan while keeping
  `source.query(|t| t.open)` inferable in ordinary Rust. A borrowed predicate already works.
  A saved plan also carries ordering, windows, projection type and ownership. Check all four,
  including composition after a projection. The [closure inference test](../core/linqr/tests/ui/naive_arg_trait_loses_closure_inference.rs)
  captures the failure mode of moving the bound from the closure's return type to its argument.
- Enum proxy fields usable by value in an unadorned closure without `Copy` on the enum, and
  `==` without `PartialEq`. Both work in `q!` today.
- A field-level rename for stored column and document names.
- `Option<Nested>`: null-propagating paths for an optional nested struct.
- Sort tuples wider than three keys.
- `const` static schema slices in place of the schema built on first use.
- A sealed `#[diagnostic::on_unimplemented]` message for an invalid `.select()` slot in an
  unadorned closure, which is reported today against `QueryableEnum`.
### 7. Collections

- Owned sources for sets and maps, and `retain_query` for `BTreeSet` and the map types.
- An incremental, fallible row iterator for local pipelines that can produce rows without buffering.

### 8. Horizon

Satellite substrates layered over the public `LogicalPlan<T>` and `Schema` contract without
adding dependencies to `linqr` ([ADR 0021](adr/0021-satellite-substrates-over-the-public-plan-ir.md)):

- **Static policy verification (`linqr-verify`).** Decide satisfiability, rule contradiction
  (`is_disjoint`), and policy subsumption (`is_subset_of`) over canonical arenas and value
  intervals, synthesizing a concrete counterexample row when a refactored policy opens a
  loophole.
- **Inverted standing-query routing (`linqr-router`).** Index thousands of filter-only `Plan<T>`
  subscriptions by `LogicalPlan::mentions` bitmasks and value intervals to match single incoming
  events in sub-linear time ($M$ rules $\times$ 1 event) while keeping every rule executable on
  historical stores.
- **Columnar and analytical parity (`linqr-arrow`, `linqr-duckdb`).** Certify adapters over
  Apache Arrow `RecordBatch` / Parquet and DuckDB with `linqr-conformance` so business policies
  backtested over analytical datasets run unchanged in online services.
- **Wire codecs and cryptographic query permits (`linqr-wire`).** Ship versioned, value-separated
  plans from `wasm32-unknown-unknown` clients, CLIs, or agent tools to a server that enforces
  column access (`LogicalPlan::mentions`), bounded `Take` windows, deterministic ordering, and
  sealed `Scoped*` tenant isolation. Gated on freezing the wire plan schema.

## Epic 02 — Portable query intent and pull-based paging

**Status:** implemented. **Starting implementation:** [`25dc455`](https://github.com/sylin-org/LinqR/commit/25dc45521526eaf0ae39657b31b95b6474dbb831).
Workers start from the coordinator's current integration revision, including this epic.

**Execution decisions.** A zero-sized pull returns `PageError::ZeroSize` before opening or
advancing the source. An asynchronous pager reports unknown total and percentage before its
first successful open. A source failure closes the traversal. An interrupted wait
preserves the open reader, buffered items and delivered position. For repeatable ranking, specify a total order. An unordered
source can still be read through a single traversal in its execution order. Vec cardinality
decisions preserve the existing checked-filter error order. Live feeds stop when an answer
becomes decisive. The named scalar work uses the existing closure bound and `ProxyOf`.

**Outcome.** A caller can pull a ranked query a page at a time, ask whether enough rows
qualify or a match is unique, filter by the presence of related rows, request several
measures over one population, and reuse a domain calculation. The source owns execution.
The existing [intent acceptance cases](#query-intents-selected-for-design) and
[pager contract](#pulling-pages-from-one-execution) define the public behavior.

### Delivery scope

| Deliverable | First proof | Cross-source proof |
| --- | --- | --- |
| Pager with `pull`, `position`, `total` and `percent` | Ordered, finite Vec query with borrowed or owned rows and projections | SQLite and MongoDB over one execution per pager. The live feed remains a regression test for the shared observer. |
| `at_least(n)` and `is_unique()` | Vec, after filters and windows | An open feed can answer as soon as its result is known. SQLite and MongoDB compute the answer in the database. |
| Named scalar expressions | A domain helper used by both `select` and `sum` on Vec | Reuse the same definition on MongoDB. Verify binding and projection types across both capture frontends. |
| Whole-query `summarize` | Count and checked sum in one Vec scan | MongoDB returns both from one aggregation. SQLite's checked sum remains a separate roadmap capability. |
| Relationship presence and absence | Vec returns original left rows in order | MongoDB applies both input scopes and returns the qualifying left rows in one command. |

REST continuation tokens, paging an unbounded feed, `first_per`, `every`, and `distinct`
are separate design candidates. Delivery of ordinary scalar terminals with native async I/O
is tracked in [core item 2](#2-an-asynchronous-execution-seam).

### Coordinator and worker handoffs

The coordinator owns public signatures, semantic decisions, shared trait and IR changes,
and integration. Each row below is one dispatchable assignment. Give its worker the task ID,
the integrated revision containing its prerequisites, the listed code area, and its acceptance
case. A worker returns the patch, the focused test command and result, and any behavior it
could not establish. If a task needs a new contract in another layer, bring the concrete
failing example to the coordinator before implementing that contract.

For parallel work, assign one editor at a time to shared files such as `query.rs`,
`group.rs`, a provider's `lib.rs`, the conformance kit, and `integration/tests/algebra.rs`.
Adapter workers own engine-specific code and focused tests. The coordinator integrates
cross-provider fixtures and updates the public support matrix after verification.

### Foundation and paging

| ID | Depends on | Owner and deliverable | Acceptance evidence |
| --- | --- | --- | --- |
| D0 | Ready | Coordinator. Freeze public call examples, return types, source coverage, and failure behavior before assigning production changes. Use the Vec and feed error fixtures as the starting point. | Record decisions here or in an ADR for zero-sized pulls, facts before the first async pull, cancellation or error during a partial page, unordered inputs, and early decisions with fallible stages. Compile the candidate receiver syntax for both a Vec and an adapter handle. |
| P1 | D0 | Core worker, [observer](../core/linqr/src/watch.rs). Expose a read-only progress snapshot and share delivery accounting between callbacks and successful page handoffs. | A prefetched row and a failed partial page advance position by zero. Input-only progress still serves existing watch callbacks and gives the pager no result percentage. Exact empty runs go from 0 to 100 on successful exhaustion. |
| P2 | P1 | Core worker. Prove the smallest resumable source contract with a fake source and the public `paging().pull(n)` entry point. Keep the live state in the execution. | Pulls of 10, 10, and 50 over 23 rows yield 10, 10, 3, then repeated `None`. Metadata reads perform zero reads upstream. Two pagers opened from one plan have independent positions. |
| P3 | P2 | Collection worker, [prepared scans](../core/linqr/src/collections/prepared.rs) and [collection watcher](../core/linqr/src/collections/watch.rs). Resume the prepared traversal across pulls. | A sort plus query-wide `take(25)` pulled in twenties yields 20 and 5. Test ties with an explicit secondary key, projection, borrowed row identity, owned rows, and one source traversal. |
| P4 | P2 | SQLite worker, [watch reader](../adapters/linqr-sqlite/src/watch.rs). Share the statement, bounded reader and cancellation path with watched execution. | One cursor supplies several pulls. Reuse ordinary and exact-total modes. Cover filtered and scoped inputs, a nonzero offset, a page smaller than the prefetch buffer, and dropping a partially consumed pager. |
| P5 | P2 | MongoDB worker, [async cursor](../adapters/linqr-mongodb/src/watch.rs). Share the ordinary and counted cursor paths, including the counted cursor's first row. | Against live MongoDB, vary batch size independently of pull size. Command monitoring shows one aggregate per run. Check ties, scoped totals, an empty result, and no lost or duplicate row at a batch boundary. |
| P6 | P3, P4, P5 | Integration worker. Bind one saved, totally ordered plan to Vec and both databases. Run a matrix of pull schedules and count modes. | Concatenated pages equal the reference rows. Sampling after each pull verifies position, selected total and percent, including unknown through EOF. Record observed consistency under writes for each database before documenting any snapshot guarantee. |

### Cardinality decisions

| ID | Depends on | Owner and deliverable | Acceptance evidence |
| --- | --- | --- | --- |
| Q1 | D0 | Core worker, [query terminals](../core/linqr/src/query.rs) and [prepared selection](../core/linqr/src/collections/prepared.rs). Implement both Boolean questions over a single bounded row-count mechanism. | Vec cases cover 0, 1 and 2 matches, duplicate projected values, `at_least(0)`, windows, and an upstream fallible filter. Preserve the existing first-row and existence semantics. |
| Q2 | Q1 | Feed worker, [stream adapter](../adapters/linqr-stream/src/lib.rs). Apply the same decision rules as rows arrive. | One match on an open channel leaves `is_unique()` pending. The second match resolves it false and `at_least(2)` true without a third arrival. Closing after one match resolves uniqueness true. |
| Q3 | Q1 | Storage worker with coordinator review. Reuse physical windows and existing scalar demands where they preserve stage and error order. Add a bounded-count conformance case and a mutant that ignores a preceding window. | Demonstrate `take(1).is_unique()` on two qualifying rows, a filter after a window, and a scoped source. Prove the bounded probe applies to the final result. |
| Q4-S / Q4-M | Q3 | Two separate adapter assignments. SQLite owns SQL in `linqr-sqlite`. MongoDB owns the pipeline in `linqr-mongodb`. | Each engine answers both questions without fetching all matching rows to the caller. Inspect the emitted command for the qualifying-row bound and run the Q3 fixture against the real engine. |

### Expressions, measures and relationships

| ID | Depends on | Owner and deliverable | Acceptance evidence |
| --- | --- | --- | --- |
| E1 | Ready | Frontend worker. Compile a named scalar used by `sum` and `select` using the existing [`ProxyOf` helper pattern](../integration/tests/frontends.rs). Report what existing Rust function and closure bounds already express. | Show ordinary inline, named, and explicit capture call sites. Exercise a captured rate bound to two different values. Record any inference or lifetime failure with a minimal example. |
| E2 | D0, E1 | Frontend worker with coordinator review. Adopt the smallest spelling that satisfies E1, documenting an existing mechanism if it suffices. | The same definition projects line values and computes their checked sum on Vec and MongoDB. Rebinding sees current values. Existing untyped closure and projected-plan inference tests pass. |
| S1 | D0 | Measures worker, [group measures](../core/linqr/src/group.rs). Reuse the tuple accumulators over one whole-query population, with count and checked sum as the first shape. | One instrumented Vec scan, one summary for empty input, correct nullable values, and a checked overflow error for the ordered sequence `i64::MAX, 1, -1`. Grouped results keep their semantics. |
| S2 | S1 | Storage worker. Lower a typed summary demand, bind current parameters and distinguish the shape in the artifact cache. Extend the reference evaluator and conformance case. | The reference and Vec agree after filtering and paging windows. A mutant that sums before the window fails. Unsupported shapes have an explicit capability outcome. |
| S3 | S2 | MongoDB worker, [aggregation execution](../adapters/linqr-mongodb/src/lib.rs). Return count and checked sum from one ordered aggregation. | Live command monitoring shows one aggregate. Match Vec on empty input, nullable measures, intermediate overflow and a scoped, windowed population. |
| R1 | D0 | Relationship worker, [join descriptors](../core/linqr/src/join.rs). Implement both presence and absence on Vec using the existing `.on(...)` predicate and deferred input plans. The output retains the left row type. | Use the 3/1/0 invoice fixture above. Repeat a left row, apply a window to the right input, and exercise a self-relationship. Preserve left multiplicity, order and borrowed row identity. |
| R2 | R1 | MongoDB worker, [join lowering](../adapters/linqr-mongodb/src/join.rs). Lower presence and absence on compatible handles and preserve the existing predicate and scope restrictions. | One command per query. Both scopes precede matching. Duplicate right rows preserve each qualifying left occurrence exactly once. A later left-side projection or window agrees with Vec. |

### Dispatch order and definition of done

1. Start **D0 and E1** together. After D0, the observer (P1), bounded decisions (Q1),
   whole-query measures (S1), and relationships (R1) have separate starting points.
   The coordinator lands shared API changes before workers build on them.
2. After P2 lands, dispatch P3, P4 and P5 in parallel. As the other core changes land,
   dispatch their dependents from the table. Queue changes that share an adapter or storage
   entry point behind the current editor. Use separate test files for independent fixtures.
3. **V1 — coordinator, after P6, Q2, Q4-S, Q4-M, E2, S3 and R2.** Cross-check supported
   shapes through both capture frontends and saved plans. For each new semantic capability,
   exercise a distinguishing reference case, an independent property oracle, and a mutant
   where the conformance kit applies. Preserve the bare-derive domain entity test. Update
   the quicksheet, scenarios, adapter manual and LINQ comparison for verified behavior.
4. Run the four [repository verification commands](../AGENTS.md#before-you-finish),
   including 20,000 property cases and the MongoDB reachability test. Record the integrated
   revision, command outcomes and any provider refusals. Close the epic when each required
   source meets its delivery row and the public examples run against the integrated revision.

For a focused handoff, use `cargo test --locked -p linqr` for the core, the relevant
adapter package for provider work, and `cargo test --locked -p linqr-integration --test <target>`
for shared examples. The MongoDB worker also runs
`cargo test --locked -p linqr-mongodb --test live -- --include-ignored` against a reachable server.

## Epic 03 — One summary across Vec, SQLite and MongoDB

**Status:** implemented.

**Goal.** Use one saved open-ticket query as a count and checked sum. The Vec call ends in
`?` and the async SQLite and MongoDB calls end in `.await?`. The same plan and summary closure
work on all three sources.

| Task | Owner | Acceptance |
| --- | --- | --- |
| E03-1 | Core | The existing summary capture selects the source's result type. The collection uses its typed scan and returns a synchronous result. |
| E03-2 | SQLite | A blocking worker sends one signed-integer aggregate statement to SQLite. The aggregate receives rows in query order and returns a single count-and-sum row. Refuse expression shapes whose checked behavior the adapter cannot preserve. |
| E03-3 | MongoDB | An async collection sends one checked aggregation using the existing compiler and decoder. The scoped handle uses the same execution path. |
| E03-4 | Integration | A common fixture checks nulls, empty selections, windows, scopes and intermediate overflow. A current-thread runtime can make progress while each adapter waits. Verify MongoDB command count live and exercise the SQLite artifact in conformance and property tests. |
| E03-5 | Developer experience | A fresh agent writes the report and an async handler from the quicksheet alone. Compile the draft and address setup assumptions exposed by the trial. |
| E03-6 | Performance | Compare the same population and measures against a native checked fold, handwritten SQLite SQL and a handwritten MongoDB aggregation. Validate the results before timing. |

The existing [asynchronous execution item](#2-an-asynchronous-execution-seam) covers other
terminals. Portable grouping remains in the [grouping track](#3-grouping-aggregates-and-joins).
See the [summary scenario](SCENARIOS.md) for the public spelling.

### Benchmark and quicksheet trial

Run `cargo bench --locked -p linqr-integration --bench epic_02 -- --portable-summary`.
The release benchmark uses 10,000 tickets with 5,000 open, a saved plan, a warm artifact cache
and seven timed batches. Database timings include the same async boundary on both sides and
exclude seeding and connection setup. The handwritten MongoDB pipeline checks ordered prefixes
on the seeded integer data. LinqR additionally validates the input type.

| Source | Handwritten median | LinqR median |
| --- | ---: | ---: |
| Vec | 2.83 us | 11.85 us |
| SQLite | 847.48 us | 841.60 us |
| MongoDB | 15.50 ms | 14.98 ms |

The database sample ranges overlap. The fresh quicksheet reader reproduced the same summary
expression for all three sources and used inferred async closures as handlers. The draft
compiled as written and returned the expected result on Vec, SQLite and live MongoDB. They guessed
that MongoDB required Clone and Serde and looked for concrete types for named handlers.
The quicksheet gives the Tokio features, the bare derive and the named handler types.

## Epic 04 — Business-rule substrate and brownfield interop

**Status:** implemented. **Design decisions:** [ADR 0019](adr/0019-composable-business-rules-and-domain-vocabulary.md) (`linqr-rules`), [ADR 0020](adr/0020-headless-artifact-emission-and-selective-inbound-lifting.md) (headless emission and selective inbound lifting), [ADR 0022](adr/0022-contributor-driven-data-guard.md) (`linqr-guard`).

**Goal.** Let a domain crate express business rules once in plain Rust, without storage types,
proxy plumbing, or `#[linqr(val)]` scaffolding. Use the same definition to validate and
explain single records or batches in memory (`orders.validate(&policy)?.save()`), govern
classified columns and veil values through pluggable contributors (`linqr-guard`), enforce
drift-free single-item and list authorization, audit databases or live streams for violations,
and plug incrementally into existing `sqlx`, `mongodb`, `garde`, and `cedar-policy` stacks.

### Delivery scope

| Deliverable | First proof | Cross-source / ecosystem proof |
| --- | --- | --- |
| Core rule seams & DX quick wins (re-entrant `DRIVER`, ordered flag reads, `#[queries]` lowering, `Plan::not`, `.is_in`, `.between`, `q!` parity, optional stages, `describe`, >64-leaf `mentions`, schema `proptest` generator) | Wide entity (>64 columns, including many Boolean fields) derives `Queryable` cleanly; `.is_in(&ids)` caches one template across slice lengths; `describe()` renders redacted stages | `Plan::not`, `.is_in`, and `.between` agree across Vec, SQLite, JSON documents, and MongoDB in property tests using schema-generated rows |
| Shared domain vocabulary (`#[linqr_rules::rules]`) | `impl Product` methods callable on `&Product`, in unadorned closures (`\|p\| p.purchasable()`), and in `q!` | Same domain method filters and sums identically across Vec, SQLite, and live MongoDB |
| `Policy<T>`, `Validate<T>`, `triage`, and `explain` (`linqr-rules`) | Pass-through `orders.validate(&billing)?.validate(&compliance)?` preserves caller type and returns `Rejected<Self>` on failure; `triage` uses 64-row masks and explains failing rows | `policy.compliant_plan()` and `policy.violating_plan()` execute unchanged on SQLite, MongoDB, and `linqr-stream`; DB anomaly audit matches local `triage` |
| Contributor-driven restricted-data governance (`linqr-guard`) | `#[guard("pii.phone")]` + `GuardContributor<Ctx>` blocks unauthorized filter/sort side-channel probes, veils values in `explain` and `describe`, and emits access audit events | Swapping contributors switches between API redaction, support-desk partial masking (`***-6789`), and auditor cleartext + telemetry with zero changes to entities or policies |
| Symmetric authorization & scoped write checks | One `visible_to(actor) -> Plan<T>` gates single-item `validate` and `Scoped*` list queries | `Scoped*` write helper rejects out-of-scope inserts (`WITH CHECK OPTION`) on SQLite and MongoDB |
| Headless outbound emission (`sqlx`, `mongodb`, `garde`, `Cedar`) | Bound `WHERE` / query fragments pushed to `sqlx::QueryBuilder` inside a caller-owned transaction with zero text interpolation | Public `MongoArtifact` bound `Vec<Document>` runs inside a caller session and exports a collection `validator` `$expr`; `Policy<T>` plugs into `#[garde(custom(..))]` and emits Cedar `when` |
| Selective inbound lifting (`linqr-cedar`) | Lift `cedar-policy` Partial Evaluation residuals over unknown `resource` into `Plan<T>`, refusing unsupported operators | Lifted residual plan returns identical authorized rows across Vec, SQLite, and MongoDB |

Parsing arbitrary SQL, `diesel` expressions, recursive `Rego`, or opaque validation closures
into `Plan<T>` is explicitly out of scope ([ADR 0020](adr/0020-headless-artifact-emission-and-selective-inbound-lifting.md)).
Cross-record uniqueness and foreign-key presence under concurrent writes stay on database
execution paths rather than pre-write memory gates ([ADR 0019](adr/0019-composable-business-rules-and-domain-vocabulary.md)).

### Foundation and core seams

| ID | Depends on | Owner and deliverable | Acceptance evidence |
| --- | --- | --- | --- |
| C1 | Ready | Core worker, [`capture.rs`](../core/linqr/src/capture.rs). Guard thread-local `DriverCtx` with save-and-restore on scope exit across `trace_mdds` and `capture_uniform`, including panic unwinding. | An unadorned filter closure whose body computes a bound parameter via an inner unadorned `.query(..).count()` produces the expected outer and inner plans without clobbering `arena`, `prefix`, or decision counts. |
| C2 | Ready | Macros & core worker, [`derive.rs`](../core/linqr-macros/src/derive.rs) and [`lib.rs`](../core/linqr-macros/src/lib.rs). Teach `#[linqr::queries]` to rewrite compatible unadorned closures onto the single-run `q!` path; route `p.method(args)` on the row binding in `q!`. | A struct with 10 booleans and 3 four-variant enums derives `Queryable` without `#[linqr(val)]` and executes through ordinary closures, `q!` and `#[linqr::queries]`. UI stderr diffs reviewed. |
| C3 | Ready | Core worker, [`ir.rs`](../core/linqr/src/ir.rs) and [`query.rs`](../core/linqr/src/query.rs). Expose `Plan::not(self)` over filter-only plans using `PlanArena::mk_negated`, replace runtime stage-barrier panics on `.or` / `.or_plan` / `.not` with a typestate bound or typed error, widen `LogicalPlan::mentions` past 64 leaves, and add value-redacted `Display` / `describe` plus `.take_opt` / `.skip_opt`. | `plan.not()` satisfies De Morgan laws across all six algebra oracles. `mentions(FieldId(70))` succeeds without shift overflow. `plan.to_string()` prints schema paths and redacted parameter slots. |
| C4 | Ready | Expressions & conformance worker, [`capture.rs`](../core/linqr/src/capture.rs), [`explicit.rs`](../core/linqr/src/explicit.rs), and [`linqr-conformance`](../storage/linqr-conformance/src/lib.rs). Expose `.is_in(values)` over `ExprNode::InSet`, `.between(lo, hi)`, `q!` string `len()` / `chars().count()` / `is_empty()`, and a schema-driven `proptest` row generator for any `T: Queryable`. | `.is_in` produces one cached `PhysicalTemplate` for 0, 3, and 200 items and passes mutant-backed conformance on SQLite, JSON documents, and MongoDB. Bare `#[derive(Queryable)]` structs generate arbitrary rows in property tests. |

### `linqr-rules`, `linqr-guard`, and domain vocabulary

| ID | Depends on | Owner and deliverable | Acceptance evidence |
| --- | --- | --- | --- |
| R0 | C2, C3 | Coordinator. Scaffold `rules/linqr-rules`, `rules/linqr-rules-macros`, `guard/linqr-guard`, and `guard/linqr-guard-macros`, each depending only on `linqr`. Freeze public signatures for `Policy<T>`, `Violation`, `Rejected<S>`, `Validate<T>`, the shared value-presenter trait, `Guard<Ctx>`, `GuardContributor<Ctx>`, `#[rules]`, `#[rule(label)]`, and `#[guard(..)]`. | `cargo tree -p linqr-rules` and `cargo tree -p linqr-guard` depend on `linqr` (and their own macro crate) only, with no dependency between `linqr-rules` and `linqr-guard`. |
| R1 | R0 | Macros worker, `linqr-rules-macros`. Implement `#[rules]` on `impl Entity` (emitting native `&self`, proxy, and `q!` helper methods) and `#[rule(label = "..")]` rewriting to `Note { owner: "rules", .. }`. | One `#[rules] impl Order` block supports `order.net_total()` in Rust, `orders.query(\|o\| o.is_eligible() && o.net_total() >= min)` in both frontends, and pushes down to SQLite and MongoDB with no `ProxyOf` or `Val` in user code. |
| R2 | R0 | Rules worker, `linqr-rules`. Implement unfused rule storage in `Policy<T>`, duplicate detection via `cmp_canonical`, AST `explain` / `explain_with` using `Note` labels and the value-presenter hook, `compliant_plan()`, and `violating_plan()`. | `explain` reports exact rule codes, severities, and leaf expectations. `compliant_plan()` and `violating_plan()` partition every dataset in `linqr-fixture` into exact complements across Vec, SQLite, and MongoDB. |
| R3 | R2 | Rules worker, `linqr-rules`. Implement `Validate<T>` (`Self -> Result<Self, Rejected<Self>>` over `&T`, `T`, `&[T]`, `Vec<T>`, and custom `AsRef<[T]>` wrappers) and bitmask-accelerated `triage(&policy)`. | Caller-defined `OrderBatch::save(self)` chains directly after `batch.validate(&p1)?.validate(&p2)?`. On failure, `Rejected<OrderBatch>::into_parts()` returns the uncloned batch and violations. Benchmark confirms 100k-row happy-path validation runs at bitmask scan speed. |
| G1 | R0, R2 | Guard worker, `linqr-guard` and `linqr-guard-macros`. Implement `#[guard(..)]` notes, `Guard<Ctx>` contributor pipeline (`check_column` per `Filter`/`Sort`/`Project` usage, `veil_scalar`, `on_access`), and the value-presenter integration for `explain_with` and `describe_with`. | Filter or sort probing on a restricted column without clearance is refused before adapter execution. Composing contributors switches between full redaction, last-4 partial veiling, and cleartext + audit callbacks across `explain_with` and `describe_with`. |
| R4 | R2 | Adapter worker, `linqr-sqlite` and `linqr-mongodb`. Add `scoped_plan(&Plan<T>)` for single-source authorization parity and optional scoped write validation (`WITH CHECK OPTION`). | One `visible_to(actor)` plan enforces identical access on single-item `validate` and `Scoped*` database reads, and blocks out-of-scope row inserts on scoped handles. |

### Brownfield emission and ecosystem bridges

| ID | Depends on | Owner and deliverable | Acceptance evidence |
| --- | --- | --- | --- |
| B1 | C3 | Relational worker, `linqr-relational`, `linqr-sqlite`, and `adapters/linqr-sqlx` (or feature-gated bridge). Expose headless SQL / `WHERE`-fragment compilation with ordered `BindRecipe` slots and a `sqlx::QueryBuilder` binder. | Execute a multi-stage `Plan<T>` and a `Policy<T>::violating_plan()` fragment inside a caller-owned `sqlx` transaction with bound parameters (`push_bind`) and zero interpolated parameter literals. |
| B2 | C3 | MongoDB worker, [`adapters/linqr-mongodb`](../adapters/linqr-mongodb/src/lib.rs). Expose public bound `Vec<bson::Document>` pipeline emission and pure-filter `$expr` validator document emission. | Caller executes emitted pipeline on a raw `mongodb::Collection` session; server collection configured with the emitted `validator` document rejects invalid BSON inserts matching `Policy<T>::violating_plan()` and accepts compliant ones. |
| B3 | R3 | Bridges worker, `adapters/linqr-garde` (or `linqr-rules` optional feature) and Cedar emitter. Bridge `Policy<T>` into `garde` custom validation and render supported predicates as Cedar `when` clauses. | Struct annotated with `#[garde(custom(policy.as_garde()))]` reports field-mapped errors; emitted Cedar condition agrees with `Policy<T>` on generated test entities. |
| B4 | R2 | Cedar worker, `adapters/linqr-cedar`. Lift `cedar-policy` Partial Evaluation residuals over unknown `resource` into `Result<Plan<T>, CedarLiftRefusal>`. | Partially evaluating a Cedar RBAC + attribute policy for `(principal, action, resource = unknown)` lifts into `Plan<T>` and returns identical authorized rows on Vec, SQLite, and live MongoDB; unsupported Cedar operators return `CedarLiftRefusal`. |

### Dispatch order and definition of done

1. Dispatch **C1, C2, C3, and C4** in parallel across isolated files.
2. Land **R0** once C2 and C3 merge, then dispatch **R1, R2, B1, and B2** in parallel.
3. After R2 lands, dispatch **R3, G1, R4, and B4** in parallel; dispatch **B3** after R3.
4. **Verification gate:** Run the four workspace verification commands in [`AGENTS.md`](../AGENTS.md#before-you-finish) (including 20,000 property cases, zero compiler warnings, and live MongoDB tests), verify `cargo tree -p linqr` remains dependency-free, and confirm `wasm32-unknown-unknown` check builds pass for `linqr`, `linqr-rules`, and `linqr-guard`. Update `README.md`, `ARCHITECTURE.md`, `QUICKSHEET.md`, and `SCENARIOS.md` only as each deliverable lands in code.

### Policy validation benchmark

Run `cargo bench -p linqr-rules --bench policy`. One release run on 100,000 rows
that satisfy both required rules measured 47.7 us for a native Rust check, 89.5 us for
a LinqR count over the saved compliant plan, and 92.9 us for policy validation. Times
are medians across seven repeated samples. The validation path returns the input
unchanged on success and evaluates explanations only for rejected rows.


Verification passed for the workspace tests, all targets without compiler warnings, 18
live MongoDB tests, and the three existing 20,000-case algebra properties. The Epic 04
nullable-complement property passed 20,000 local cases and 24 live MongoDB cases.
Core, rules, and guard build for `wasm32-unknown-unknown`. MongoDB caller-owned sessions
were verified on a standalone server. Replica-set transactions still need a replica-set test.

## Epic 05 — Reductive Flow Architecture and Production Alignment

**Status:** implemented. **Design decisions:** [ADR 0023](adr/0023-unified-column-protocol-and-single-pass-rule-lowering.md) (unified column protocol and single-pass rule lowering), [ADR 0024](adr/0024-typed-predicates-demand-pruning-and-flow-execution.md) (typed predicates, demand pruning, and flow execution), [ADR 0025](adr/0025-structured-relational-chunks-and-checked-sql-execution.md) (structured relational chunks and checked SQL execution).

Consolidate parallel traits, runtime shape checks, and stringified interop boundaries into one
two-pass item-flow pipeline.

| ID | Area | Deliverable | Acceptance evidence |
| --- | --- | --- | --- |
| F1 | Column protocol (`core/`) | Trait-driven `Field` dispatch for all column types (deleting string classification in `#[derive(Queryable)]`), fallible `try_to_scalar`, `Not` on `Val<bool>`, and optional `uuid` / `chrono` / `time` features. | Type aliases, custom `ColumnType`s, and feature-gated `uuid` / `chrono` / `time` fields derive `Queryable` directly; sub-microsecond timestamps fail cleanly via `try_to_scalar`; `cargo tree -p linqr` stays `linqr-macros` only. |
| F2 | Typed predicates & pruning (`core/`, `storage/`) | First-class `Filter<T> = Plan<T, T, Predicate>` mode widening to `WholeRow` / `Projected`, and demand-driven pruning of dead projections and trailing unwindowed infallible `Sort` stages on `Count` / `Exists` / `Cardinality`. | `Filter<T>::not` and `or_plan` are infallible at compile time; `lower_to_physical` strips dead projections and trailing unwindowed infallible sorts while passing 20,000 six-oracle property cases. |
| F3 | Flow contributors & async execution (`core/`, `linqr-stream`, `linqr-sqlite`, `linqr-mongodb`) | Universal `Scoped<S>` in `core`, composable `on_start` / `on_each` / `on_percent` tap contributors on container/paged/discard materializers, `RunFacts`-driven capacity pre-allocation, and real `core::future::Future` terminal parity on `AsyncMongoCollection`, `AsyncSqliteDb`, and `Feed`. | `AsyncMongoCollection`, `AsyncSqliteDb`, and `Feed` execute `.all().await`, `.one().await`, `.count().await`, `.exists().await`, `.sum(..).await`, `.paging()`, and tapped collection flows without blocking runtime worker threads. |
| F4 | Shared-arena rules & flow guard (`rules/`, `guard/`, `linqr-garde`) | Single-pass AST lowering in `#[rules]` (deleting `IntoRuleProxy`), shared-arena `Policy<T>` with `Policy::merge`, full-conjunct structured `&ColumnDef` clause tracing, human scalar formatting, streaming `audit(&policy)`, demand-aware `Guard::check_for`, and `Restricted<'g, S>`. | Multi-branch `if`/`match` value rules compile across `&T`, unadorned closures, and `q!`; `validate_garde` reports all broken fields in one pass; `Restricted` permits `.count()` over entities with restricted columns while enforcing `Filter`/`Sort`/`Project` policies; benchmarks record shared-arena throughput. |
| F5 | Structured relational chunks & dual-dialect SQLx (`linqr-relational`, `linqr-sqlx`) | Dialect-aware `SqlTemplate` chunks (`Dialect::Sqlite` and `Dialect::Postgres`, including `NULLS FIRST`/`LAST`, `OCTET_LENGTH`, and `starts_with`) in `linqr-relational`; pure-Rust `linqr-sqlx` supporting `QueryBuilder<Sqlite>` and `QueryBuilder<Postgres>` without `rusqlite` or SQL re-lexing. | `cargo tree -p linqr-sqlx` contains no `rusqlite`; compiled statements and `WHERE` predicates bind and execute cleanly on `sqlx::Sqlite` and emit verified PostgreSQL SQL and parameter binds. |
| F6 | Checked SQLite arithmetic & Cedar expansion (`linqr-sqlite`, `linqr-cedar`) | Deterministic checked `i64` arithmetic (`+`, `-`, `*`, `/`) and single-measure `SumSource` in `linqr-sqlite`; `linqr-cedar` emission and partial-evaluation lifting for unit enums, narrow/`u64` integers, `InSet`, and optional (`has`) attributes. | SQLite returns `StorageError::Eval(DivisionByZero \| ArithmeticOverflow)` on `1 / 0` and overflow across filters, projections, and `.sum(..)`; Cedar round-trips enum, `u64`, `InSet`, and optional policies across Vec, SQLite, and live MongoDB. |

### Epic 05 release benchmarks

Medians of seven timed release batches on Windows (standalone `mongod` 9.0.2 for live MongoDB):

| Benchmark | Workload | Measured median |
| --- | --- | ---: |
| `linqr-rules --bench policy` | 100,000 accepted rows (`native all` / `LinqR count` / `policy validate`) | `31.88 µs` / `62.59 µs` / `63.54 µs` |
| `open_tickets -- --plan-reuse` | 100,000 tickets, saved filter `exists` (first match / full miss) | `33.3 ns` / `16.11 µs` (`Rust any`: `0.8 ns` / `26.13 µs`) |
| `open_tickets -- --plan-reuse` | 100,000 tickets, checked open-ticket `sum` (saved / `#[queries]` / plain / `q!`) | `79.48 µs` / `79.17 µs` / `80.30 µs` / `86.26 µs` (`Rust checked`: `37.84 µs`) |
| `epic_02 -- --portable-summary` | 10,000 nullable tickets (`Vec` / `AsyncSqliteDb` / `AsyncMongoCollection`) | `8.36 µs` / `802.11 µs` / `15.12 ms` (handwritten: `2.61 µs` / `783.53 µs` / `14.85 ms`) |
| `open_tickets -- --mongo` | 100,000 tickets on live `mongod` 9.0.2 (checked LinqR sum / same pipeline via driver / native `$sum`) | `143.87 ms` / `131.59 ms` / `31.12 ms` |

## Epic 06 — Unified Aggregates and Server-Side Group Pushdown (Completed)

**Design decision:** [ADR 0026](adr/0026-unified-aggregates-and-group-pushdown.md).

Ablated the split `SumSource` / `SummarySource` traits into a single `AggregateSource` contract and
promoted `group_by(..).select(..)` into `LogicalPlan` (`LogicalStage::Group(GroupSpec)`,
`ExprNode::GroupSlot`) and `PhysicalTemplate` (`GroupSegment`) so whole-query
aggregates (`sum`, `min`, `max`, `avg`, multi-measure `summarize`) and grouped pipelines push down
server-side across `Vec`, slices, `Feed`, SQLite (`linqr-sqlite` and `linqr-sqlx` SQLite/Postgres),
`linqr-jsondoc`, and MongoDB.

| ID | Area | Deliverable | Acceptance evidence |
| --- | --- | --- | --- |
| A1 (Done) | Core IR & `AggregateSource` (`core/`, `guard/`) | Added `AggregateOp`, `GroupSlot`, `GroupSpec`, `ExprNode::GroupSlot`, `LogicalStage::Group`, recursive tuple `FlatProxy`/`FlatRow`, `#[derive(Projection)]` group/summary shapes, unified `AggregateSource`, and `PortableKind` / `RowsKind` `group_by` dispatch on `LinqSource` and `Plan<T>`. | Detached grouped `Plan<T, Out, Projected>` supports post-group `.query`, `.order_by`, `.skip`, `.take`, `.select`, `.then` (shifted generations), `describe`, and `linqr-guard`; `g.rows()` remains compile-time restricted to `MemSource`; `Vec` single-field `sum` retains its `SumRead` register fast path. |
| A2 (Done) | Storage lowering & conformance (`storage/`) | Replaced `TerminalDemand::Sum` / `Summary` with `TerminalDemand::Aggregate(Vec<AggregateOp>)`, lowered `GroupSegment` + post-group `QueryBlock`s (`UniqueDomain::Group`), added `eval_fused_projected` / `eval_fused_aggregate`, and expanded `linqr-conformance` to 29 capabilities (`WholeQueryExtremesAndAvg`, `GroupByAggregate`) + 7 sabotage mutants (`HavingDroppingDriver`). | `eval_unfused_*` and `eval_fused_*` agree across grouped multi-block pipelines; all 7 sabotage mutants fail certification when capabilities are claimed. |
| A3 (Done) | Streaming & document adapters (`linqr-stream`, `linqr-jsondoc`) | Implemented single-pass $O(1)$-memory `AggregateSource` on `Feed` / `ScopedFeed` and zero-poll `FeedError::UnsupportedGroup` refusal on `group_by`; implemented `DocStage::Group` and `DocStage::Aggregate` in `linqr-jsondoc`. | `Feed` streams multi-measure summaries and rejects `group_by` with 0 upstream polls; `linqr-jsondoc` certifies all 29/29 capabilities + 7 mutants. |
| A4 (Done) | Relational, SQLite & SQLx (`linqr-relational`, `linqr-sqlite`, `linqr-sqlx`) | Compiled `TerminalDemand::Aggregate` and `GroupSegment`s (including `NULL` keys, computed `__gk*` pre-projection, declaration-order `CASE` enum `MIN`/`MAX`, `_linqr_sum_u64`, `_linqr_avg`, and post-group `WHERE`/`ORDER BY`/`LIMIT`) across `SqliteChecked`, `SqliteHeadless`, and `Postgres`. | `AsyncSqliteDb`, `ScopedSqliteDb`, and `linqr-sqlx` execute server-side `GROUP BY` and aggregates; `linqr-sqlite` certifies all 29/29 conformance capabilities + 7 mutants. |
| A5 (Done) | MongoDB server pushdown (`linqr-mongodb`) | Compiled `TerminalDemand::Aggregate` and `GroupSegment`s (`$setWindowFields` with `partitionBy: "$__gk"` checked integer prefix sums, ordered `$push` + `$reduce` for float/fallible sums and overflow-safe `Avg`, declaration-order enum `Min`/`Max`, `Bytes` refusal, and post-group pipeline stages) on sync and async MongoDB handles. | Single server `aggregate` command executes grouped and whole-query aggregates on live `mongod` 9.0.2; 27/29 capabilities (all except `BytesOrder` and `SubMillisecondTimestamps`) + 7 mutants pass. |
| A6 (Done) | Cross-surface verification (`integration/`, `docs/`) | Exercised `Vec`, `&[T]` slices, `Feed`, `AsyncSqliteDb`, and live `MongoCollection` / `AsyncMongoCollection` in `integration/tests/epic06_surfaces.rs` and `integration/tests/algebra.rs`; synchronized workspace documentation. | All five surfaces agree on empty, nullable, enum-ordered, overflow, Welford `avg`, and post-group watched/paged cases; 20,000-case property suite and zero-warning workspace build pass. |

## Epic 07 — Ring-Shaped Topologies, Core Stream Joins, and Domain Primitives (Completed)

**Status:** implemented. **Design decision:** [ADR 0027](adr/0027-ring-topology-joins-and-domain-primitives.md).

Establish the four-ring topology architecture (`core` → `linqr-storage` → `linqr-{topology}` →
`linqr-{engine}`), promote projected equijoins and `.with` / `.without` relationship filters into
stream-producing query stages across collections, relational engines, and document engines, extract
`storage/linqr-document` to ablate duplicated document lowering in `linqr-mongodb` and
`linqr-jsondoc`, add native zero-dependency `linqr::Decimal`, `.contains(..)`, and `.distinct()`,
unify sync/async terminal symmetry and in-flow `Restricted` aggregates, and certify live PostgreSQL
alongside SQLite, JsonDoc, and live MongoDB.

| ID | Ring / Area | Deliverable | Acceptance evidence |
| --- | --- | --- | --- |
| R1 | Ring 0 — Core Primitives & Stream Joins (`core/linqr*`) | Native normalized `linqr::Decimal` (`(i128, u8)`, checked `+`/`-`/`*`/`/`, optional `rust_decimal` feature), string `.contains(..)`, `LogicalStage::Distinct`, projected `.join(rhs.on(..)).select(\|a, b\| ..)` producing a stream composable into `group_by` / `summarize` / `order_by` / `watch` / `paging` (plus zero-copy `(&A, &B)` on `MemSource`), `.with` / `.without` semi-join stages, and pure sync vs. pure async scalar terminal traits. | `cargo tree -p linqr -e normal` stays `linqr-macros` only; joining two `Vec`s or slices and chaining `.group_by(..).select(..).order_by(..)` or `.summarize(..)` passes across both frontends and `#[rules]`; zero-copy `(&A, &B)` pairs remain `MemSource`-only at compile time. |
| R2 | Ring 1 — Storage Multi-Relation Lowering & TCK (`storage/linqr-storage`, `storage/linqr-conformance`) | Extend `PhysicalTemplate` and `lower_to_physical` with value-free multi-relation join inputs, `PhysicalSemiJoin`, and `Distinct` barriers cached through `ArtifactCache`; expand `linqr-conformance` with `InnerJoinProjectAndGroup`, `SemiJoinWithWithout`, `DecimalColumnAndCheckedArith`, `StringContains`, and `DistinctStage` capabilities plus sabotage mutants. | `eval_unfused_*` and `eval_fused_*` agree on joined + grouped + distinct pipelines; every new capability has a sabotage mutant that fails `certify` when claimed. |
| R3 | Ring 2 & 3 — Relational Topology & Live PostgreSQL (`linqr-relational`, `linqr-sqlite`, `linqr-sqlx`) | Compile relational `INNER JOIN`, `EXISTS` / `NOT EXISTS`, `SELECT DISTINCT`, `INSTR` / `STRPOS` `.contains(..)`, `Decimal` (`NUMERIC` in PostgreSQL and checked decimal UDFs with canonical encoding in `SqliteStore`), and checked `NUMERIC` window sums in PostgreSQL. `PgDatabase` runs against live PostgreSQL 17 (`LINQR_TEST_POSTGRES_URI` / `127.0.0.1:5432`). | SQLite and live PostgreSQL pass `linqr_conformance::certify` across all capabilities and sabotage mutants, including multi-table joined `group_by` and `with`/`without`. |
| R4 | Ring 2 & 3 — Document Topology Extraction & MongoDB Ablation (`storage/linqr-document`, `linqr-jsondoc`, `linqr-mongodb`) | Create engine-agnostic `storage/linqr-document` owning dotted paths, two-valued null guards, enum ranking, `$lookup` joins and semi-joins, `$group`, distinct `$group`, `$indexOfBytes` `.contains(..)`, `Decimal`, and cached document templates. JsonDoc and MongoDB use this shared lowering. `MongoCollection` terminals are synchronous, and `AsyncMongoCollection` terminals use the native async driver. | MongoDB shares join traversal and pipeline preparation across sync and async terminal paths. JsonDoc certifies all TCK capabilities. Live `mongod` 9.0.2 certifies all supported capabilities, including BSON `Decimal128`, `$lookup` join → `$group`, `contains`, and `distinct`. |
| R5 | Streaming, Rules, Guard & Bridges (`linqr-stream`, `linqr-rules`, `linqr-guard`, `linqr-cedar`, `linqr-garde`) | Zero-poll upfront `FeedError::UnsupportedJoin` / `UnsupportedDistinct` on `Feed`, `Decimal` streaming `AggregateSource` on `Feed`, `Decimal` & `.contains(..)` in `#[rules]` / `Policy<T>` / `linqr-cedar` / `linqr-garde`, and in-flow `AggregateSource` + multi-relation join column checks on `Restricted<'g, S>`. | `source.guarded(&guard, &ctx).summarize(..)` works directly on sync and async sources; `Guard` blocks unauthorized columns on joined right-hand tables and semi-joins; `Feed` refuses joins/distinct with 0 upstream polls. |
| R6 | Cross-Topology Property Suite & Golden Docs (`integration/`, `README.md`, `docs/`) | Cover `Vec`, slices, `Feed`, SQLite, PostgreSQL, JsonDoc, and MongoDB in `integration/tests/algebra.rs` and verify topology boundaries in `integration/tests/epic07_rings.rs`. Examples in `README.md` and `docs/` show the shared query syntax. | The all-target build has zero compiler warnings. All six properties pass with 20,000 cases each, with PostgreSQL 17.12 and MongoDB 9.0.2 required for the cross-topology property. The `open_tickets` benchmark measures Vec and live MongoDB execution. |

## Epic 08 — Semantic reliability

**Status** Complete. See [ADR 0028](adr/0028-semantic-reliability.md).

Keep query intent complete and execution predictable across all capability rings.
Break the pre-1.0 contracts where they obscure an input, an error, or asynchronous work.

| P0 | Responsibility | Acceptance |
| --- | --- | --- |
| R1 · Complete plans | Core owns typed input plans, joins and relationship filters. Sources provide handles at execution. | Save, inspect and rebind a filtered `.without(..)` and a projected join, including grouping and windows. Preserve each input's stages and position. A single source cannot execute a two-input plan. Descriptions redact values and exclude sealed scopes. |
| R2 · Recoverable evaluation | Every in-memory terminal propagates evaluation and decoding failures through `Result`. | Count, existence, bounded decisions, rows, groups, joins and in-place selection handle failing data without unwinding. Retention is atomic on error. Preserve early termination and borrowed outputs. |
| R3 · Source-owned execution | Each backend owns the return type of its joined sum. Reuse the regular aggregate path for storage. | The same joined expression completes with `?` or `.await?` on the appropriate source, including current-thread Tokio. Unsupported feeds fail before polling. |
| R4 · Checked arithmetic | Core defines exact fixed-point division. Compilers preserve the contract or explicitly refuse the shape. | Check exact, signed, zero, inexact and overflow cases across frontends and evaluators. Exercise adapter refusals, conformance mutants and live arithmetic. |

### Verification

- The all-target workspace build completed without warnings. The workspace suite passed
  304 tests with four ignored. The separate live suites passed all 20 MongoDB and all four
  PostgreSQL tests, including the two server checks ignored by the workspace command.
- All six [algebra properties](../integration/tests/algebra.rs) passed 20,000 generated
  cases each in release mode with `PROPTEST_RNG_SEED=8208` and
  `LINQR_REQUIRE_LIVE_DATABASES=1`. Both live providers participated in the cross-topology
  property. The two collection-only properties run without a database.
- MongoDB uses five scratch collections for the randomized suite and a separate pair for
  certification. [PostgreSQL fixtures](../adapters/linqr-sqlx/src/pg.rs) use one session
  per suite and a temporary table per entity type and input position. Each case replaces
  only the rows. PostgreSQL logged two creates across all 20,000 cross-topology cases
  and released both tables on disconnect. The [live regression](../adapters/linqr-sqlx/tests/live_pg.rs)
  verifies stable table identity across an empty case and a refill with an independent second input.
- Local release timings for the six properties were 749.45 s with per-case PostgreSQL
  DDL and 455.29 s with reused tables (39.3% less elapsed time). The reference run
  overlapped other work. For a separate check, the live cross-topology property ran
  alone in 500-case batches with the same seed, in original / reuse / reuse / original
  order. The earlier release binary took 16.59 and 16.32 s, and the fixture binary took
  10.93 and 10.28 s (35.6% lower mean). These are test harness timings. The smaller
  comparison used existing builds with 24 and 32 codegen units respectively.
- A standalone consumer depending only on `linqr` checked relationship filtering, saved
  plan reuse, a sum and recoverable division by zero. [Plan tests](../integration/tests/semantic_plans.rs)
  also bind the same saved inputs to Vec, managed SQLite and JsonDoc.

### Open-ticket measurements

Two local invocations of each [benchmark mode](../integration/benches/open_tickets.rs)
on 100,000 tickets. Each range spans two medians of seven batches. Both modes assert
the same total of 412,899. The search in `--plan-reuse` tests a negative point value.

| `--plan-reuse` | Rust iterator | LinqR closure | LinqR saved plan |
| --- | ---: | ---: | ---: |
| First row matches | 0.6 ns | 1,000–1,141 ns | 29–30 ns |
| No match | 24.6–44.4 µs | 19.7–19.9 µs | 17.7–19.3 µs |
| Checked open-ticket sum | 70.1–77.1 µs | 84.8–96.9 µs | 87.6–88.3 µs |

`--mongo` measured 142–172 ms for the checked LinqR sum and 167–188 ms for the
same pipeline sent directly through the driver. The cursor examined all 100,000
documents and zero index keys. Native `$sum` took 24–30 ms on these in-range values
and has a different overflow contract. The general Vec sum in this mode measured
116–126 µs for the plain closure, 85–102 µs saved and 43–44 µs for the Rust iterator.
The variation between harnesses makes these local diagnostics unsuitable as universal
speed ratios.

## Epic 09 — Filesystem queries and live changes

**Goal.** Select files once. Use a finite result to answer a question about the tree or
subscribe to changes in the same selection. The [one intent, one plan law](../VISION.md#principles)
applies to every spelling. [ADR 0029](adr/0029-canonical-predicates-and-filesystem-changes.md)
defines the boundary between plan, source and delivery.

<!-- example: inventory -->
```rust
use linqr_fs::prelude::*;

let by_path = fs.files(root).query(|f| f.path.matches("**/*.rs"));
let by_file = fs.files(root).query(|f| f.matches("**/*.rs"));
let rust = fs.files(root).matching("**/*.rs");

let bytes = by_path.sum(|f| f.size).await?;
let count = by_file.count().await?;
let mut changes = rust.changes().rows();
let next = changes.pull(1).await?;
```

| Task | Owner | Acceptance evidence |
| --- | --- | --- |
| F1 · Canonical predicate | `linqr`, `linqr-conformance` | A bound whole-text wildcard works on ordinary strings. Both frontends agree. A mutant that discards component boundaries fails. Providers unable to preserve the meaning refuse `TextPattern`. |
| F2 · Directory source | `linqr-fs` | Literal roots supply typed descendants. The three spellings produce identical stages, nodes and parameters. The saved plan runs on another root and on an in-memory inventory. |
| F3 · Delivery | `linqr-stream` | A fallible producer uses `Feed`. Opening errors reach the terminal. Unsupported live operations and empty windows avoid opening the source. Progress uses only known totals. |
| F4 · Membership | `linqr-fs` | Establish a baseline before `on_start`. Support silent and included initial rows. Exercise edits, renames, deletion and crossings of an ordinary size predicate on real files. |
| F5 · Verification | `integration`, adapter tests | Check randomized Unicode patterns against an independent matcher, saved plans, both frontends, fused evaluation and feeds. Test finite aggregation, sorting, paging and live event queries. |

**Scope.** Changes describe the selected metadata at successive observations. A full
reconciliation costs a tree walk and space for the matching rows. Intermediate states may
coalesce. Content indexing, a lossless operation journal and incremental maintenance of
ranked or grouped views are outside this epic.

**Verification.** [Filesystem tests](../adapters/linqr-fs/tests/files.rs) exercise the
adapter against temporary directories. [Algebra properties](../integration/tests/algebra.rs)
exercise plan semantics. The storage kit checks the optional expression against each
database compiler. The filesystem exposes a fixed entry schema, so its live tests exercise
the source contract directly.

- The Windows suite passed all six filesystem tests in ten consecutive runs. Linux passed
  all seven, including the symlink and non-UTF-8 filename case. The crate example compiles
  on both platforms. A standalone application with only `linqr-fs` and Tokio selected files,
  checked the byte sum against a Rust iterator, reused the plan on Vec and pulled a live page.
- The workspace passed 314 tests with four ignored. The dedicated live suites passed
  20 MongoDB and four PostgreSQL tests with the server checks enabled.
- All seven algebra properties passed 20,000 generated cases each with seed `9209` and
  `LINQR_REQUIRE_LIVE_DATABASES=1`. The cross-topology property uses both databases.
  The wildcard property compares a dynamic programming oracle with the two frontends,
  saved plans, fused evaluation and feed execution.

## Epic 10 — Execution confidence

**Goal.** Keep one short expression from capture through execution. Give developers a
recoverable failure when it cannot be represented, evidence of how the provider plans
to run it, and observations of what the run delivered. Keep engine details in adapters.

| Priority | Owner | Task and acceptance |
| --- | --- | --- |
| P0 | Core capture | Bound replay, decision and arena growth. Exercise the seven-term search, failed plan reuse and empty inputs. Preserve user panics. Express a dynamic keyword threshold without enumerating all combinations. |
| P0 | Storage and topology rings | Bound compiled artifacts, report cache activity, and bind window sizes and offsets separately from the template. Vary 1,000 page offsets without 1,000 cached statements. Test nested windows, joins and counted runs. |
| P0 | Core frontends | Keep inline closure inference and reusable predicates consistent. Compile the quicksheet examples, including the difference between a callable and a saved plan. |
| P0 | Execution sources | `query.explain().await?` obtains engine evidence for SQLite, PostgreSQL and MongoDB using normal lowering, scope and bindings. Preserve the query and redact parameters. |
| P1 | Relational ring | Compare a 100,000-row ranked search against hand-written SQL. Exercise a composite Boolean key and both partial index predicates. Assert row equality and inspect scan and sort counters. |
| P1 | Watcher | Deliver optional run diagnostics with the existing progress counters. Measure opening, first delivery and completion without issuing another query or inventing totals. |
| P1 | Distribution | Dual MIT or Apache-2.0 terms, workspace metadata, compatibility policy, build and live CI, independent consumer examples. |
| P2 | Filesystem | Reconcile affected paths and subtrees, share compatible observation, recover on overflow, and retain per-subscription filters, backpressure and cancellation. |

**Verification.** [ADR 0030](adr/0030-execution-confidence.md) records the design and
the [SQLite comparison](../adapters/linqr-sqlite/tests/indexed.rs). On 100,000 tickets,
all three index layouts returned the same top 20 as SQL tailored to each index.
Each avoided a sort and a full scan. The [offset sweep](../adapters/linqr-sqlite/tests/provider.rs)
reused one compiled artifact for 999 of the 1,000 lookups.

- An exhaustive nine-term search returns `CaptureError::TotalDecisions`. The
  [threshold tests](../core/linqr/tests/capture.rs) compare both frontends with Rust.
  [Live PostgreSQL](../adapters/linqr-sqlx/tests/live_pg.rs) and
  [live MongoDB](../adapters/linqr-mongodb/tests/live.rs) cover scoped threshold
  search, plan inspection, join inspection and successful delivery timing.
- The [independent consumer](../examples/tickets/src/main.rs) runs with core alone
  or with SQLite. Both filters and the saved plan compile on Rust 1.98.1. The
  SQLite example also passes on Rust 1.95.0.
- The Windows workspace passed 337 tests with four ignored. Separate live runs
  passed all 20 MongoDB and four PostgreSQL tests, including the two server checks.
  The locked all-target build emitted no warnings. The filesystem crate passed
  ten checks on Windows and twelve on Linux, including doctests.
- All seven [algebra properties](../integration/tests/algebra.rs) passed 20,000
  generated cases each with `PROPTEST_RNG_SEED=1010` and
  `LINQR_REQUIRE_LIVE_DATABASES=1`. The release run took 570.50 seconds excluding
  compilation. The cross-topology property required PostgreSQL 17.12 and MongoDB 9.0.2.

## Epic 11 — Observable query semantics

A saved expression has the same observable result as its Rust specification, including
which arithmetic is reached. A provider may remove work only when the caller cannot
observe the difference. The public query vocabulary stays unchanged.

| Task | Owner | Acceptance |
| --- | --- | --- |
| 11.1 P0 | Core expression import | Membership containing `None` survives projection, distinct and grouping, including mixed sets. |
| 11.2 P0 | Capture | Inline and `q!` agree with Rust on guard-first and division-first predicates, including an otherwise decisive Boolean. |
| 11.3 P0 | Execution and topology rings | Checked keys, projections and staged predicates preserve errors through count and existence. Unreachable work stays unevaluated. |
| 11.4 P0 | Integration | Generated compositions have expectations calculated in ordinary Rust independently of either frontend, lowering and all five providers. |
| 11.5 P1 | PostgreSQL adapter | Read and bind native UUID, DATE and TIMESTAMPTZ values on a caller-created table. Reject unrepresentable values. |
| 11.6 P1 | SQLx bridge | Bind a plan in a caller-owned PostgreSQL transaction and prove visibility and rollback. |
| 11.7 P1 | Independent consumer | Exercise one eligibility policy from intake through streaming and a transactional audit. Compare results and execution against hand-written SQL. |

### Verification

- The fixed consumer checks 18 outcomes each on Vec, JsonDoc, SQLite, PostgreSQL 17.12
  and MongoDB 9.0.2. All 90 outcomes and all three native PostgreSQL reads match.
- The [independent Rust property](../integration/tests/algebra/observable.rs) and seven
  other algebra properties pass 20,000 cases each with seeds `1111` and `1112` and
  `LINQR_REQUIRE_LIVE_DATABASES=1`. The [storage tests](../storage/linqr-storage/tests/projection_checks.rs)
  also check parameter rebinding and the prefix consumed by each terminal.
- Rust 1.98.1 on Windows passes 352 workspace tests with four ignored. The explicit
  live run passes 20 MongoDB and five PostgreSQL tests including both reachability
  checks. The locked all-target build emits no warnings.
- The [rebate consumer](../examples/eligibility/) compares two minimums on a batch of
  250 invoices in a 50,000-row temporary table. At 100 and 150 cents the expected
  ordered sets contain 100 and 62 IDs respectively. Both paths use one statement
  and the same PostgreSQL batch index. Transaction rollback is verified.
- Across three local release runs of 100 warm samples per path, the median p95 for
  LinqR and hand-written SQL is 760 and 721 µs at 100 cents, then 833 and 752 µs at
  150 cents. The ranges overlap. These timings include binding and row decoding
  on one connection and exclude rule compilation and fixture setup.

## Epic 12 — Semantic authority and provider adherence

One logical rule determines which evaluations are observable. A native optimization must
preserve the same results and reachable failures. Keep application code and the public
query vocabulary unchanged.

| Task | Owner | Acceptance |
| --- | --- | --- |
| 12.1 P0 | Core | One expression walk identifies checked work. Fold and group requirements derive from their inputs and operations. |
| 12.2 P0 | Storage | Lowering preserves checked keys, aggregates and predicates across grouping, distinct, later filters and windows. |
| 12.3 P0 | Core | Integer means accumulate before floating conversion. Finite means survive intermediate floating overflow. Text trimming matches Rust whitespace. |
| 12.4 P0 | Topology compilers | SQL and document pipelines consume the same requirements. Scalar terminals preserve errors with no row download. Ordinary counts keep their fast path. |
| 12.5 P1 | Adapter kit | Certification checks typed results, equivalent selectors and failures through composed stages. Document the provider responsibilities. |
| 12.6 P1 | SQLx | Read native PostgreSQL integer widths and computed text lengths. Exercise a separate consumer using SQLx 0.8.6. |
| 12.7 P0 | Integration | Check generated compositions and equivalent expressions against independent Rust across both frontends and all five providers. |

### Verification

- [ADR 0032](adr/0032-semantic-authority.md) defines the boundaries. The
  [adapter guide](ADAPTERS.md#acceptance-conditions-for-a-capability) lists required
  evidence for implementers.
- The workspace passes 359 tests with both live servers and no ignored tests. The
  locked all-target build emits no warnings. The conformance suite catches all 13
  mutants, including skipped checked division in group and distinct cardinality.
- All eight [algebra properties](../integration/tests/algebra.rs) pass 20,000 cases
  each with seed `1213` and `LINQR_REQUIRE_LIVE_DATABASES=1`. The independent
  Rust comparison generates sequences of filters, sorting and windows before
  comparing direct and computed averages.
- The [eligibility consumer](../examples/eligibility/) resolves SQLx 0.8.6,
  matches both ordered ID sets from hand-written SQL in a caller-owned transaction,
  uses the same batch index and verifies rollback.
- A standalone SQLx 0.8.6 consumer exercises 38 comparisons across Vec, JsonDoc,
  managed SQLite, PostgreSQL 17 and MongoDB 9.0.2. The providers agree exactly on
  37 after normalizing the evaluation error wrapper. The finite floating mean
  differs by one representable step on PostgreSQL. All 400 repeated MongoDB
  grouped existence checks return the expected division error.

## Epic 13 — Thin adapters and shared semantics

Two spellings share one definition of every scalar operation. For optional fields,
both queries include the row where both values are absent.

<!-- example: nullable -->
```rust
let plain = rows.query(|r| r.have == r.want);
let explicit = rows.query(q!(|r| r.have == r.want));
```

### Responsibility boundaries

| Concern | Owner |
| --- | --- |
| Finding operands and control flow | Plain closures probe the proxy. `q!` parses syntax. `#[queries]` resolves direct fields where possible. |
| Scalar encoding and operators | `ColumnType` supplies the encoding. [Typed operations](../core/linqr/src/expression.rs) and `PlanArena` own null handling, comparison, Boolean composition, arithmetic, text and membership. Compact integer predicates use the same constructors when expanded. |
| Checked output | Storage preserves logical evaluation requirements. [Relational compilation](../storage/linqr-relational/src/chunks.rs) places the final projection after selection and counts the selected rows outside the final window. |
| Engine behavior | Adapters own driver resources and physical bindings. A managed connection can support an operation that a caller-owned connection must refuse. |

### Work and acceptance

| Task | Owner | Acceptance |
| --- | --- | --- |
| 13.1 P0 | Core and integration tests | Cover both absent, either absent, equal and unequal present values for `==` and `!=`, including a field compared with itself. Check fields, literals, direct queries and saved plans against Rust. |
| 13.2 P0 | Core and macros | Route both frontends through one typed equality operation and its negation. Remove duplicate null and comparison decisions in proxy overloads, scalar extensions and derived enums. |
| 13.3 P0 | Core and macros | Complete the same pass for ordering, arithmetic, Boolean composition, text and membership. Verify short-circuiting with a failing operand. Preserve direct-field execution and bind current values on each capture. |
| 13.4 P0 | Storage and `linqr-relational` | Reuse the existing block renderer to select the required rows before evaluating a fallible final projection. Share placement across row and scalar terminals. Preserve earlier checked work, ordering, exact totals and the direct path for infallible projections. |
| 13.5 P0 | Conformance and integration | Extend the [Rust reference cases](../integration/tests/algebra/observable.rs) across both frontends and all five providers. Prove the kit rejects an implementation that projects discarded rows. |
| 13.6 P1 | SQLx | Own the PostgreSQL worker before awaiting startup facts. Reuse the reader's drop behavior for pages and watches. With the sole connection held, cancel before startup, release it and verify zero delayed executions with totals on and off. |
| 13.7 P1 | Relational and SQLx | Preserve logical `i64` width before PostgreSQL arithmetic on narrower columns. Two `INTEGER` fields of 50,000 must yield 2,500,000,000 in projection and sum, matching a bound operand. Real `i64` overflow must still fail. |
| 13.8 P1 | SQLite and relational binding | Preserve or explicitly refuse nullable fixture keys, reuse identifier quoting for fixture columns such as `group`, and make singleton membership agree with equality for finite floats including `1e-250`. |

### Verification

- [ADR 0033](adr/0033-thin-adapters.md) records the design. The
  [capture tests](../core/linqr/tests/capture.rs) compare optional fields directly with
  Rust. The five-provider tests exercise both spellings against independent expected
  values and reachable errors. All 14 conformance mutants are detected.
- The independent consumer checks `==`, `!=`, self-comparison and ordered checked
  projection on Vec, JsonDoc, managed SQLite, PostgreSQL 17 and MongoDB 9.0.2.
  Five bindings of the same join and grouped sum agree with Rust on every provider.
- The PostgreSQL pool test counts zero delayed executions in 40 timed-out requests,
  with a successful positive control. The SQLite tests cover nullable fixture keys,
  quoted columns, subnormals, adjacent finite floats, signed zero and saved scopes.
- The workspace passes 370 tests with PostgreSQL and MongoDB live and none ignored.
  All 139 core tests pass with all features. The locked all-target build has zero warnings.
  The standalone live MongoDB suite passes all 20 tests.
- All eight [algebra properties](../integration/tests/algebra.rs) pass 20,000 cases
  each with seed `1213` and `LINQR_REQUIRE_LIVE_DATABASES=1`. The release run takes
  433.66 s using shared fixtures.

### Local measurements

[Open tickets](../integration/benches/open_tickets.rs) uses 100,000 rows. Each value is
the median of six release runs, each reporting the median of seven timed batches after
warmup. The two builds alternate which runs first. Capture measures constructing and
dropping a detached plan. Search and sum include the terminal.

| Operation | `18c935a` | Epic 13 | Change in time |
| --- | ---: | ---: | ---: |
| Capture boolean field (ns) | 457.1 | 445.3 | -2.6% |
| Capture integer comparison (ns) | 931.4 | 807.6 | -13.3% |
| Capture compound predicate (ns) | 1370.8 | 1213.6 | -11.5% |
| First hit, plain (ns) | 959.3 | 862.2 | -10.1% |
| First hit, `q!` (ns) | 354.6 | 368.9 | +4.1% |
| First hit, `#[queries]` (ns) | 366.2 | 385.4 | +5.2% |
| First hit, saved (ns) | 33.3 | 33.3 | +0.0% |
| No match, plain (µs) | 17.88 | 17.62 | -1.4% |
| No match, `q!` (µs) | 16.82 | 16.89 | +0.4% |
| No match, `#[queries]` (µs) | 16.98 | 17.62 | +3.7% |
| No match, saved (µs) | 16.25 | 16.09 | -1.0% |
| Open-ticket sum, plain (µs) | 79.61 | 78.13 | -1.9% |
| Open-ticket sum, `q!` (µs) | 79.30 | 77.27 | -2.6% |
| Open-ticket sum, `#[queries]` (µs) | 79.03 | 77.19 | -2.3% |
| Open-ticket sum, saved (µs) | 79.83 | 77.16 | -3.3% |

The native Rust controls in the same binary measure 0.6 ns for the first hit,
21.42 µs for a miss and 39.13 µs for the checked sum. Treat small differences
in full scans as local variation. Fresh capture and saved execution measure different
work. These figures exclude database execution. The unchanged native miss control
measures 25.08 µs in the baseline binary, so the scan difference cannot be attributed
to a change in LinqR alone. The `q!` and `#[queries]` first-hit increases of 14 and
19 ns respectively repeat across all six pairs.

## Epic 14 — Complete questions and live answers

**Scope** [Execution-relative observation](adr/0034-execution-relative-observation.md)
and [reusable predicates](adr/0035-reusable-predicates.md).

| Capability | Acceptance evidence |
| --- | --- |
| Detached questions | Vec, SQLite, PostgreSQL, JsonDoc, MongoDB and feeds use existing terminal contracts. Inspection plans the requested terminal and its bound. |
| Observation | One callback builder covers synchronous, asynchronous and streaming deliveries. Every subscription owns its baseline. A failed or cancelled run skips successful completion. |
| Initial state | Files enter as additions. A scalar emits its first successful answer, including zero or absence. Repeated answers stay silent. |
| Live execution | A feed folds arrivals once. A snapshot handle accepts explicit invalidations or optional timed refresh. The SQLite example renders once and forwards updates. |
| Templates and relationships | Bound arguments remain independent. Qualified memberships lower to a grouped right branch. Count, every and sum have independent Rust oracles across all five providers. |
| Verification | `linqr-verify` returns witnesses or an explicit unknown. Exhaustive `i8` thresholds check narrow-column bounds. |
| Local scans | Direct integer pairs, nullable equality and borrowed text searches share the prepared scan. Direct attributed measures work on wide entities. |

### Verification

- `integration/tests/questions.rs` covers saved answers, cancellation, repeated signals,
  checked errors, binding and signed and unsigned pairs across block boundaries.
- `integration/tests/algebra/observable.rs` compares providers against Rust. Run the
  release algebra properties with `PROPTEST_CASES=20000`, `PROPTEST_RNG_SEED=1213`
  and `LINQR_REQUIRE_LIVE_DATABASES=1`. Each live fixture reuses its input.
- `cargo run -p linqr-integration --example live_total` exercises an initial read,
  a relevant write, a filtered write and an unchanged refresh.
- The adapter certification fixture checks a qualified membership against a plain
  Rust count. Live engine tests inspect saved sums and bounded decisions.

### Local measurements

`open_tickets` measures 100,000 rows on Windows. Each reported value is the median
of three alternating build pairs, each using seven timed batches after warmup.
The `--plan-reuse` control uses the executable from `4a5e9ab`. These measurements
precede the separate pair-reader experiment.

| Saved plan | Control | Question implementation |
| --- | ---: | ---: |
| First hit | 33.1 ns | 33.2 ns |
| Miss | 15.74 µs | 16.14 µs |
| Open-ticket sum | 78.21 µs | 80.57 µs |

`--questions` measures complete terminal requests and column readers. The numeric
comparison passes an integer directly through the reader. The experimental control
passes a nullable tagged value. The database property suite was active during this
experiment, so these numbers describe this host under load.

| Query | Tagged reader | Native integer reader | Rust loop in the latter build |
| --- | ---: | ---: | ---: |
| Field comparison | 697.87 µs | 191.45 µs | 68.38 µs |
| Text prefix | 354.25 µs | 346.08 µs | 96.87 µs |
| Checked saved sum | 88.15 µs | 85.48 µs | 41.55 µs |

Binding a threshold and asking for a first hit took 402 ns in the latter build.
The native checked-sum control in `--plan-reuse` varied from 37.72 to 67.27 µs
between builds. Small differences in full scans provide weak evidence of a regression.

## Epic 15 — Single-source query semantics

[ADR 0036](adr/0036-single-source-query-semantics.md) defines ownership. A saved
question, a fresh closure and a macro expression must preserve the same values
and observable failures. An optimizer may discard work only when it cannot
change either.

| Task | Owner | Acceptance |
| --- | --- | --- |
| 15.1 Symbolic enums | Core fields and derive | Compare reversed discriminants, two fields and literals in either operand position. Enum cardinality adds no paths. |
| 15.2 Preparation | Core logical plan | A refused capture cannot bind a scan or produce a selection mask, even for empty input. |
| 15.3 Observable order | Core stages | Preserve input order through checked operations and windows. Discard unobserved trailing sorts on cardinality queries. |
| 15.4 Fusion | Storage | Keep checked stages in sequence. Carry local evaluation requirements separately from inherited ordering. |
| 15.5 Topologies | Relational and document compilers | An index, an early stop or a movable predicate cannot suppress a required key. Certification catches a driver dropping it. |
| 15.6 Adoption | SQLx and CI | Exercise decimal binds in a caller-owned SQLite table and check libraries on the declared minimum Rust version. |
| 15.7 Equivalence | Integration | Compare both capture paths with Rust across five providers, run 20,000 cases per property with live databases and measure `open_tickets` in release mode. |

## Epic 16 — Semantic ownership

[ADR 0037](adr/0037-semantic-ownership.md) defines when an expression can be
reordered. Swapping the layout of a projected row must preserve the result of
the same question. Changing the order of a guard and a checked operation can
change the result and must remain observable.

| Task | Owner | Acceptance |
| --- | --- | --- |
| 16.1 Capture refusal | Core composition | Preserve the first error through further construction, including sorting and predicate algebra. Refuse a row-dependent sort direction through `Result`. |
| 16.2 Expression operands | Core expressions | Derive checked arithmetic and input validation from the same operand edges as field discovery. Preserve computed membership across binding and every terminal. |
| 16.3 Binding | Core preparation | Keep guards in evaluation order through projections and saved plans. Equivalent infallible filters share a physical template. |
| 16.4 Required evaluation | Storage and topology rings | Preserve checks on demanded input through subsequent operations. Verify empty windows, constant predicates, contradictory predicates and empty membership lists. |
| 16.5 Evidence | Integration | Exercise 6,174 short sequences across Vec, SQLite and JsonDoc. Compare against independent Rust expectations across five providers, run 20,000 cases per property and benchmark capture and execution. |

## Epic 17 — Row demand and completion

[ADR 0038](adr/0038-demand-and-completion.md) defines row demand for finite and incremental runs.

| Task | Owner | Acceptance |
| --- | --- | --- |
| 17.1 Selection | Core | Use one selection mechanism for masks, scoped rows, feeds and grouped results. Check both sides of block boundaries. |
| 17.2 Pushdown | Storage and topology rings | Stop at the requested prefix. Preserve ordered guards and the input required by sorting and grouping. |
| 17.3 Facts | Execution | A cursor can supply a total after delivery begins. Watchers and pagers retain their positions. |
| 17.4 Evidence | Conformance and integration | Reverse the first match and the first error. Compare bounded answers separately from full results. |

## Epic 18 — Composition and observation

[ADR 0039](adr/0039-composition-and-observation.md) defines what a transformation must preserve.

| Task | Owner | Acceptance |
| --- | --- | --- |
| 18.1 Capture | Core and macros | Naming a query preserves its guard. Replay records the order of native reads. Independent projection slots retain evaluation order. |
| 18.2 Values | Topology rings | Both Boolean truth tables and grouped unsigned comparisons agree with Rust. A group total is usable by another aggregate. |
| 18.3 Demand | Core and storage | Scope, join, skip and zero take obey the same materialization boundaries. A checked measure and predicate observe input in row order. |
| 18.4 Observation | Relational and adapters | Paging and watching preserve the selected rows and errors with totals enabled or disabled. Supply the exact selected count directly. |
| 18.5 Evidence | Integration | Run the [composition checks](../integration/tests/algebra/composed.rs) across Vec, SQLite, JsonDoc, PostgreSQL and MongoDB. |

## Epic 19 — Capture the fields a closure reads

[ADR 0040](adr/0040-ordered-flag-reads.md) defines the evidence both capture paths supply.

| Task | Owner | Acceptance |
| --- | --- | --- |
| 19.1 Field access | Derive and core | Aliases, nested rows, projections and joined bindings preserve the field identity and order of ordinary Boolean reads. |
| 19.2 Replay | Core | Unused flags add no paths. Repeated tests reuse the same answer. Ten flags joined by `\|\|` take eleven calls. Bound actual work and preserve replay drift errors. |
| 19.3 Composition | Integration | A saved guard and its reverse agree with `q!` on the result or arithmetic error across all five providers. |
| 19.4 Cost | Benchmarks | [Measure capture](VERIFICATION.md#measured-cost-of-capture) separately from execution for sparse and dense reads on the same 12-flag entity. |

## Epic 20 — Single-expression capture

[ADR 0041](adr/0041-single-expression-capture.md) defines when an expression can stay inline.

| Task | Owner | Acceptance |
| --- | --- | --- |
| 20.1 Direct operands | Core and derive | A field handle requires no arena node. Both frontends agree on direct fields and on comparisons with signed and unsigned integers. |
| 20.2 Replay | Core | Preserve both outcomes, including equal results that still demand a checked test. Repeated equivalent thresholds share one answer. |
| 20.3 Composition | Core | Preserve bound values and guard order as an expression grows. Map a direct measure through any existing projection. |
| 20.4 Evidence | Integration | [Report timing, calls and allocations](VERIFICATION.md#measured-cost-of-capture) separately. Compare simple and compound plans, direct measures and provider execution. |

## Epic 21 — Ownership and required work

[ADR 0042](adr/0042-ownership-and-required-work.md) describes which facts travel with a query and its input.

| Task | Owner | Acceptance |
| --- | --- | --- |
| 21.1 Capture identity | Core and derive | Reject foreign fields, native flags and computed handles. Independent nested captures and explicit joins work. |
| 21.2 Input demand | Collections | A checked scope and the equivalent first predicate agree before a sort. Capture errors survive zero demand. |
| 21.3 Column effects | Core | Custom encoding and optional timestamp precision failures surface on each demanded row. |
| 21.4 Group access | Core and guard | One list of member computations drives folding and column access. A trusted scope belongs to the underlying source. |
| 21.5 Delivery | Watcher | Choose one consuming callback or collector. Any number of borrowing observers can participate. |
| 21.6 Verification | CI | Run the complete algebra target with both databases required, and exercise optional columns with all core features. |
| 21.7 Adoption | Examples and distribution | A standalone application runs one saved question against Vec and SQLite and checks the answer against Rust. Pin the candidate by crate version and describe the stability boundary. |

## Epic 22 — Minimalist DDD topology, unified execution and verifiable query plane

**Status:** implemented. [ADR 0043](adr/0043-minimalist-ddd-topology-and-unified-execution.md) defines the bounded-context consolidation, unified execution and observation loci, hyper-terse DX, and strategic wedges.

| ID | Area | Deliverable and acceptance |
| --- | --- | --- |
| A1 · DDD crates | Workspace, `linqr`, `linqr-store` | Fold `rules`, `guard`, and `verify` into zero-dep `linqr` (`#[rules]` default; `policy`, `guard`, `verify`, `router`, `full` features) with one `linqr-macros` crate. Fuse `linqr-storage`, `linqr-relational`, and `linqr-document` into zero-dep `linqr-store` (`sql` and `doc` features) with universal `Db<D>` and `Dataset<D, T>` handles replacing 27+ per-adapter structs. |
| A2–A3 · Frontends & proxy | `linqr`, `linqr-macros` | Remove `#[linqr::queries]`. Bypass `Deref` hops for known non-bool fields so >128-column entities compile with default recursion limits. Validate capture eagerly on `Policy` and `try_filter`; mark public IR enums `#[non_exhaustive]`. |
| A4 · Associative `.sum()` | `linqr`, `linqr-store`, adapters | Accumulate integer `.sum()` in exact `i128` range-checked at completion. Preserve strict value, two-valued `NULL`, enum-rank, finite-float, and stage-order semantics while pruning unobserved dead work without SQL window barriers or MongoDB `$toLong` crash-tag scraping. |
| A5 · Relational DAG | `linqr`, `linqr-store` | Unify single- and multi-relation plans into `Plan<Inputs, Out, Mode>` and `Question<Inputs, K>` over one relational DAG supporting composite join predicates, `left_join`, multi-binding `q!`, dynamic `ScalarRow` projection, and backward column pruning. |
| A6–A8 · `Exec`, `Rows`, `Monitor` | `linqr`, `linqr-store`, adapters | Return lazy `Exec<S, K>` from all terminals (`.await?` via `IntoFuture` across all sources including `Vec`/slices; `.run()?` on `SyncSource`). Replace push-based `WatchSource` and scattered `on_*` methods with one pull-based `Rows` cursor (`.rows()`, `.pages(n)`, `AsyncFnMut` `.try_for_each`), standalone `Monitor` / `Observe` objects (`on_start`, `on_item`, `on_progress`, `on_finish`, `on_error`/`on_cancel`), `.report()`, and explicit `Filter::transition`, `rolling`, and `watch_on`. |
| DX1–DX8 · Hyper-terse APIs | `linqr`, `linqr-sqlx`, adapters | `&`, `\|`, `!` on `Filter<T>` + `q!(T => \|x\| ..) -> Filter<T>`; `#[must]` / `#[warn]` doc-comment harvesting in `#[rules]`; flat `join` / `has` / `lacks` + declared `Rel<A, B>`; `.find(key)`, `.every`, `.none`, `.top`/`bottom`, `.pluck`; unified `.apply` & 1-word store constructors (`Sqlite::in_memory`, `Sqlite::open`, `Postgres::pool`, `Postgres::tx(&mut tx)`, `Mongo::db`); narrow-int & `f64` arithmetic, `Option<T>` ordering, `Option<Nested>` paths, `.ends_with` / `.icontains` / `.ieq` / `.to_lowercase` / `.to_uppercase`; clean `Projection` struct names without `*Proj` leak. |
| S1–S7 · Strategic wedges | `linqr`, `linqr-store`, `linqr-wire` | Stateless keyset `.seek_after(cursor, n)` pagination (`S1`); `linqr-wire` `Guard`-filtered JSON Schema / MCP descriptor + safe dynamic `ScalarRow` query plane (`S2`); unified row+column `Permit<T>` (`S3`); `Router<T>` sub-linear standing-query & CDC delta index (`S4`); `verify` v2 over enums/`InSet`/`Decimal`/prefixes/field comparisons with concrete `T` counterexample structs & `Policy` dead-rule audit (`S5`); `sql::advise_indexes` DDL advisor (`S6`); columnar-ready `PhysicalTemplate` seam (`S7`). |

## Adapters

- **Vector databases**. Explore `linqr-vector` with a Weaviate adapter and a PostgreSQL
  `pgvector` binding. Share dimensions, distance metric, top-k selection and the distinction
  between exact and approximate search. Keep index selection, wire formats, authentication and
  provider limits in the adapter. Specify whether a predicate filters candidates before or after
  ranking. A top-k result size says nothing about the size of the candidate set.
- **MongoDB**. Exercise replica sets and sharded clusters.
- **SQLite**. Exercise file-backed databases.
- **Additional validator bridges** for the Rust `validator` crate.
- **Analytical engines** ([ADR 0021](adr/0021-satellite-substrates-over-the-public-plan-ir.md)):
  Apache Arrow / Parquet (`linqr-arrow`) and DuckDB (`linqr-duckdb`) for backtesting business
  policies over historical datasets with certified semantic parity.

An adapter is certified with `linqr-conformance` and added to the property tests before it is
listed in the [provider guide](PROVIDERS.md#conformance-matrix).

## Known verification gaps

Recorded so they are not mistaken for verified behavior.

Core:

- **Unique combinations.** Sort normalization knows the single-column key (and projected `GroupSpec`
  key sets) only.

Adapters:

- **Names per store.** A relational default table name is fixed on the type by `#[relational(..)]`;
  `SqliteDatabase::create_table_named` / `table_named` and `PgDatabase::create_table_named` /
  `table_named` support per-handle table overrides, while column names remain schema-level.
- **Exact arithmetic on additional targets.** PostgreSQL and MongoDB refuse exact Decimal
  division. Headless SQLite refuses checked integer and Decimal expressions when the connection
  cannot provide LinqR's functions. Add support only with exact values and error parity.
- **MongoDB deployments.** The live suite has run against one standalone `mongod` 9.0.2. Replica
  sets, sharded clusters (where `$sort` and `$match` order guarantees differ), collations other
  than the default, and earlier server versions are untested.
- **MongoDB index use.** Predicates lowered to `$expr`, and enum sort keys ranked through
  `$addFields`, are not measured against an index.
- **MongoDB source order.** A window with no `order_by` sorts by `_id`. That is insertion order
  for `insert_ordered` and only approximately so for driver-generated `ObjectId`s.
- **SQLite index use.** The `CASE` rank used to order enums is not measured against an index.
