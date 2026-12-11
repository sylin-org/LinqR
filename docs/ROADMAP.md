# Roadmap

Engineering work for the next phase, organized by core and adapter. Existing capabilities
are identified where they supply the starting point for a task.

The core track is the project's progress. The adapter track is optional breadth, and a source of
findings for the core.

The [Epic 02 task index](#epic-02--portable-query-intent-and-pull-based-paging) tracks the
query-intent and paging work.

## Core

### 1. Column types

Integer widths, floats, `char`, byte strings, instants, calendar days and UUIDs exist
([ADR 0011](adr/0011-column-types.md)). Remaining:

- **A way for a conversion to fail.** `ColumnType::to_scalar` cannot refuse a value. A type whose
  values do not all have an exact stored form needs that first: `std::time::Duration` and
  `SystemTime` (nanoseconds, a wider range), and the date-time types of `chrono` and `time`.
- **Crate features.** Optional, off by default: `uuid`, `chrono`, `time`, mapping those crates'
  types onto the kinds the core already defines. A separate crate cannot do this, because of
  the orphan rule.
- **Decimals**, through a feature only: they need real arithmetic.
- **List fields** (`Vec<T>`, sets) with `len`, `contains`, `any` and `all`.
- **Float arithmetic**, and arithmetic on integers other than `i64`.
- **Decoding errors.** A stored value out of range for its Rust type panics in `from_scalar`; it
  should be an error.
- **Property tests** over the newer types.

Done when: each new type has a capability with a mutant that fails it.

### 2. An asynchronous execution seam

MongoDB uses native asynchronous I/O for watched rows. SQLite watches step through a cursor
on a blocking worker. Extend the async execution seam to container and scalar terminals on
the existing `Executor` handles.

Done when: container, count, existence and checked-sum requests can await the database
without blocking a runtime thread.

### 3. Grouping, aggregates and joins

In scope ([ADR 0010](adr/0010-groups-as-values.md)). Grouping exists for in-memory sources.
Remaining, in order:

- Grouping as a `Plan` stage with a physical template, so a grouped plan is a detached value and
  adapters can translate or refuse it through conformance capabilities.
- Queries over a group's members inside a projection (`g.rows().order_by(..).take(3)`).
- Checked `sum` for SQLite and JSON documents, and provider execution of `min`, `max` and `avg`. MongoDB executes checked `sum`.
- `distinct`.
- Broaden inner joins beyond the existing Vec and MongoDB checked-sum path. Add tuple
  descriptors, multi-binding `q!`, captured relationship predicates, composite and residual
  conditions, and projection and whole-row materialization. Borrowed fan-out can reuse a
  reference to a left row. An owned whole-row result needs an explicit duplication policy.
- `any` / `all` against another source, `left_join`, and a group join returning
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

```rust
let mut pages = ranked.paging();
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

- Text: `contains`, `ends_with`, case-insensitive comparison.
- Ordered comparison on `Option` columns in the frontends. The template already defines it (a
  null operand makes it false); only hand-built templates reach it today.
- Quantifiers over nested collections: `.any(..)` and `.all(..)`.
- `len()` and `chars().count()` in `q!`.

### 5. Cheaper capture for unadorned predicates

A filter closure costs 6 to 40 µs to capture, against 0.3 to 2.6 µs for `q!`, because every
static state builds a decision diagram. Sort keys and projections that do not branch already skip
the diagram. States that record identical comparison sequences could share one sub-diagram.

Done when: the `filter` rows of the benchmark improve and the property tests pass.

The [open-tickets benchmark](../README.md#the-open-tickets-benchmark) exercises shared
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

- **Fallible in-memory execution.** An in-memory row conversion through `.into()` can panic on a
  fallible filter or projection. A fallible row destination could return `Result`, as
  whole-query measures and grouped `.try_to_vec()` already do.
- Owned sources for sets and maps, and `retain_query` for `BTreeSet` and the map types.
- Lazy filtering for in-memory queries without a sort: stages run when the iterator is created.

### 8. Horizon

- Wire codecs for plans.
- Cryptographic query permits.

Both depend on a stable plan format and are not scheduled.

## Epic 02 — Portable query intent and pull-based paging

**Status:** implemented. **Starting implementation:** [`25dc455`](https://github.com/sylin-org/LinqR/commit/25dc45521526eaf0ae39657b31b95b6474dbb831).
Workers start from the coordinator's current integration revision, including this epic.

**Execution decisions.** A zero-sized pull returns `PageError::ZeroSize` before opening or
advancing the source. An asynchronous pager reports unknown total and percentage before its
first successful open. Failure or interruption during a pull closes that traversal and
keeps the delivered position. For repeatable ranking, specify a total order. An unordered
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
| `at_least(n)` and `is_unique()` | Vec, after filters and windows | An open feed can answer as soon as its result is known. SQLite and MongoDB answer on the engine. |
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
| S3 | S2 | MongoDB worker, [checked sum](../adapters/linqr-mongodb/src/sum.rs). Return count and checked sum from one ordered aggregation. | Live command monitoring shows one aggregate. Match Vec on empty input, nullable measures, intermediate overflow and a scoped, windowed population. |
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

## Adapters

- **PostgreSQL** (`tokio-postgres`), including `pgvector` operators. The first adapter that
  needs the asynchronous contract (core item 2).
- **MongoDB**: replica sets and sharded clusters, native async execution for container and scalar
  terminals, and overflow detection inside predicates.
- **SQLite**: on-disk databases, and arithmetic verified at the integer limits.

An adapter is certified with `linqr-conformance` and added to the property tests before it is
listed in the README.

## Known verification gaps

Recorded so they are not mistaken for verified behavior.

Core:

- **Unique combinations.** Sort normalization knows the single-column key only.

Adapters:

- **`linqr-relational` holds naming only.** SQL rendering is still inside `linqr-sqlite`; it
  moves when a second relational adapter shows which parts are dialect. The document adapters
  share path handling in the same way and have no common crate yet.
- **Names per store.** A relational name is fixed on the type by `#[relational(..)]`. One type
  stored under two names needs a mapping given when a store is opened.
- **Arithmetic limits in SQLite.** The reference evaluators and the document interpreter use
  checked `i64` arithmetic. `linqr-sqlite` emits plain SQL operators; overflow and division by
  zero have not been compared with the reference. Generated test values stay far from the limits.
- **Arithmetic outside checked MongoDB sums.** Ordinary filter and projection pipelines rely on
  MongoDB arithmetic. The server promotes overflowing 64-bit integers, and `$divide` yields
  a double. Align these pipelines with the core's checked arithmetic. Joined sum pipelines
  refuse fallible filters.
- **MongoDB deployments.** The live suite has run against one standalone `mongod` 9.0.2. Replica
  sets, sharded clusters (where `$sort` and `$match` order guarantees differ), collations other
  than the default, and earlier server versions are untested.
- **MongoDB index use.** Predicates lowered to `$expr`, and enum sort keys ranked through
  `$addFields`, are not measured against an index.
- **MongoDB source order.** A window with no `order_by` sorts by `_id`. That is insertion order
  for `insert_ordered` and only approximately so for driver-generated `ObjectId`s.
- **SQLite index use.** The `CASE` rank used to order enums is not measured against an index.
