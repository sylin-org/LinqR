# Architecture proposal and implementation roadmap

**Proposed for [Prelude](../VISION.md#prelude).** This document describes
design choices and the order in which to test them. The [architecture](ARCHITECTURE.md),
[query reference](QUERY.md) and [provider matrix](PROVIDERS.md#conformance-matrix)
describe the implementation in this checkout.

[Design](#one-question-several-ways-to-answer-it) · [Delivery plan](#delivery-plan) ·
[Acceptance tests](#acceptance-tests) · [Open questions](#core)

## One question, several ways to answer it

**How can a Rust application let people and programs ask the same question
once, follow the answer and check the rule behind it?**

Take a review queue. A developer defines which tickets qualify. A reviewer
opens the queue, a dashboard follows its size and a notification service asks which
tickets just entered. A policy author wants to know who would qualify under
a proposed threshold. Each needs the same definition of eligibility. Each
also needs to know exactly what a result means.

Build on the [question, binding and run](adr/0046-question-binding-run.md)
split. Keep the rule in a `Filter`, the ordered operations in a `Plan` and the
requested result in a `Question`. Make the lifetime of the answer explicit at
binding. A subscription owns its state. An application can embed this design
without installing a server or choosing a database.

### Choose the population first

| Input and question | Answer | Mechanism |
| --- | --- | --- |
| A collection or table, once | Tickets eligible now | Existing `apply` / `ask` and ordinary execution |
| Append-only arrivals | How many qualifying tickets have arrived so far? | Existing `Feed::changes` with a count question |
| A source plus invalidations | How many qualify now, after each signal? | Existing `watch_on` and `Changes` |
| One previous and current entity | Did this ticket enter or leave? | Existing `Filter::transition` or `Router::route_cdc` for many predicates |
| Successive complete keyed answers | Which visible tickets entered, changed or left? | Implemented `KeyedChanges`, `reconcile_keyed`, `watch_keyed_on`, `watch_keyed_snapshots` in `linqr-stream` |
| Two versions of a rule | Who actually changes, and who could change? | Existing `except` on data and optional `verify` on modeled domains |

Closing a ticket can reduce the current count. Appending a closing event
cannot undo a previous arrival in an append-only count. An unchanged count
can also hide a replacement. Choose the question before choosing an
optimization.

### Ownership and reuse

```text
Rust closures / q! ─────────────────────────────┐
text → Codec → WireQuery ← JSON                 │
                  └─ checked wire compilation ──┤
                                                ▼
                              Filter → Plan → Question
                                    │              │
                  rule comparison ←─┘              ▼
                               grants + source + requested delivery
                                                   │
                                    checked binding or refusal
                                      ├─ execute once
                                      ├─ fold arrivals
                                      └─ refresh → compare visible answers
```

The arrows describe responsibilities. A predicate-only operation can stop
at a filter. A host that already has a typed question can start at binding.

| Owner | Reuse today | Proposed change and limit |
| --- | --- | --- |
| `linqr` | [Logical plans](../core/linqr/src/ir/plan.rs), field uses, checked execution, `HasKey`, `Delta`, `Permit` | Start with no new core dependency, entity bound, stage or executor. Move a rule here only when independent execution paths need the same semantics. |
| `linqr-stream` | [Changes and refresh](../adapters/linqr-stream/src/changes.rs), [stream barriers](../core/linqr/src/streaming.rs), poll budget | Own comparison of complete keyed answers and subscription state. Keep clocks, task spawning and transport outside. |
| `linqr-wire` | [Checked selection and binding](../adapters/linqr-wire/src/exec.rs), terminal dispatch, schemas, limits and presentation | Validate the complete requested operation for a delivery mode. Reuse compiled selections where all applicable grants are known. |
| `linqr-codec` | [Entity and clause registration](../adapters/linqr-codec/src/lib.rs), text decoding, formatting and descriptions | Derive help and completion from the registered grammar and permitted schema. The host interprets its own clauses. |
| `linqr-store` and providers | Physical templates, binding parameters, native compilation, explanations and conformance | Report the actual execution strategy and its limits. Keep physical decisions with the provider. |
| Embedding application | Sources, identity, permissions, deadlines, signals and output sinks | Decide when data is complete, which callers may share work, and when to stop. Own writes, history, authentication, transport and scheduling. |

Keep the current dependency directions. Stream code consumes typed answers
without knowing about JSON. Wire code can bind a source without importing a
stream runtime. Compose the two in an example and in `integration/`. Require
two independent consumers and a measurable reduction in duplicated work
before extracting another crate. In particular, try an example with a
typed dispatch function before designing a universal registry.

## Delivery plan

Each row is a reviewable increment. The first release target is **M0 through M2**.
Later work depends on evidence from actual workloads.

| Order | Deliverable | Status | Depends on | Exit condition |
| --- | --- | --- | --- | --- |
| M0 | Complete request validation | Implemented ([ADR 0057](adr/0057-complete-wire-validation-and-keyed-snapshot-reconciliation.md)) | Existing execution paths | No dropped operation, and zero reads for a known refusal |
| M1 | Reusable checked selections | Implemented ([ADR 0057](adr/0057-complete-wire-validation-and-keyed-snapshot-reconciliation.md)) | M0 | One preparation per stable binding, fresh values and grants on rebind |
| M2 | Keyed changes from complete snapshots | Implemented ([ADR 0057](adr/0057-complete-wire-validation-and-keyed-snapshot-reconciliation.md)) | M0, M1 for external queries | Applying each batch reconstructs the visible result of a fresh query |
| M3 | Embeddable query example and rule review | Implemented ([`examples/review_queue`](../examples/review_queue/)) | M1, M2 | Rust, text and JSON agree on a shared fixture, including denials |
| M4 | Incremental maintenance and shared work | Implemented ([ADR 0058](adr/0058-incremental-keyed-cdc-and-sealed-router-subscriptions.md), [measurements](VERIFICATION.md#keyed-subscription-measurements-m4)) | M2, measurements from M3 | Demonstrated savings with the same answers, errors and isolation |
| M5 | Time windows and replay experiment | Implemented ([ADR 0059](adr/0059-explicit-time-sliding-windows-and-replay.md)) | M2, explicit time contract | Live and replayed inputs produce identical results at every boundary |

### First three pull requests

1. **Validate delivery.** Start in [wire execution](../adapters/linqr-wire/src/exec.rs)
   with table-driven cases for every request field. Require a checked result
   before constructing a subscription. Add the same tests through the text
   decoder. Leave existing single-answer callers on `answer_*`.
2. **Reuse a checked operation.** Exercise the same selection over two
   successive inputs, then change a grant. Isolate any missing preparation
   step in the wire adapter. Record the number of compilations and bindings.
3. **Reconcile complete answers.** Add a pure comparison function and
   [worked trace](#worked-trace) tests in `linqr-stream`. Follow with the
   pull-based stream and an integration test against the wire binding.
   The comparison can be developed independently of the wire changes.

### M0. Preserve the complete request

Start with a failing integration test using a small ticket collection. Ask
for ordered IDs, a skipped row, then a count. Try the same requests on an
arrival feed and through a host offering only keyed changes. An unsupported
count must never become a list of records.

1. In `linqr-wire`, exhaustively destructure `WireQuery` when checking a
   requested delivery. Cover filter, order, projection, distinct, terminal,
   summary, grouping, measures, skip, take and cursor. Adding a field must
   force review. Preserve the original request through terminal dispatch.
2. Keep input semantics with their existing owners. Use `StreamingStages`
   and `FeedError` for arrival limits. Keep provider refusals in the
   adapter. Check only the additional restrictions of the requested
   delivery at its boundary. Derive discovery hints from the same checks.
3. Return the failed operation, requested delivery and a permitted alternative
   when known. Preserve existing denial precedence and typed source errors.
   Validate known barriers before polling or opening a cursor. Data-dependent
   errors still occur at the first affected row.
4. Keep three budgets separate. Plan `take(n)` limits the logical input at
   its written stage. `Changes::take(n)` bounds delivered answers. A host
   deadline limits elapsed work. A limit of zero deliveries never polls.

| Operation | Snapshot | Arrival feed | First keyed release |
| --- | --- | --- | --- |
| Filter and projection | Existing executor | Arrival order | Complete result with visible stable keys |
| Sort, distinct, group, join | Subject to provider | Refuse | Refuse |
| Skip or take in the plan | At written stage | Across arrivals | Refuse |
| Count | Scalar | Running prefix count via `changes` | Use `watch_on` for the current scalar, refuse a keyed request |
| Cursor | Subject to ordering and source | Refuse | Refuse |

The proposed boundary has three outcomes. A single answer keeps the
existing typed terminal. An accepted subscription retains the complete
checked operation plus separate delivery options. A refusal identifies
the unsupported operation. Use the checked value as the input to the
subscription constructor so a caller cannot accidentally execute an
unchecked subset.

For example, a keyed request for `tickets where open = true skip 1 select id`
must fail on `skip`. Changing it to `tickets where open = true count` must
either select a scalar delivery explicitly or fail on the row requirement.
Returning all ticket fields in response to either request is a test failure.

A wire limit can truncate an otherwise complete answer. For keyed membership
use a dedicated bounded read that detects overflow, for example by checking
one extra row within an authorized work budget. If completeness cannot be
established, refuse the refresh. Never treat a page or a default cap as a
complete inventory.

### M1. Prepare once, bind with current authority

Use [compiled filters and selections](../adapters/linqr-wire/src/exec.rs)
before adding a new prepared-query type. Measure text decoding, preparation,
binding, evaluation and presentation separately.

- **Decode.** `HotCodecCache` stores parsed requests including literal values.
  Bound its capacity and partition sensitive inputs by host context. An epoch
  selects cache entries. Only a current grant authorizes execution.
- **Prepare.** Reuse `compile_filter` and `Compiled::matches` for repeated
  predicate checks with known grants. For externally supplied operations
  on restricted sources, preserve the combined grant checks of `execute_*`
  before reading operands. A separately compiled selection sees only its
  explicit permit at compile time. Keep the combined path when a source can
  impose additional restrictions.
- **Bind.** Retain the checked question and output presentation together.
  Keep runtime values separate from storage templates. Make a fresh run
  for each evaluation. Never cache a consumed cursor or mutable scan position.
- **Revoke.** The host signals a policy or schema change. Cancel affected
  subscriptions, discard queued output and baselines, then require a fresh
  authorized binding. Check the binding generation again before delivery.

Instrument the example with preparation and source-read counters. Swap
tenants, thresholds and field grants between runs. A denied read must leave
the source untouched. Test that a cached decode cannot revive a revoked grant.

### M2. Compare successive keyed answers

Factor the initial read and sequential refresh loop out of `watch_on`
inside `linqr-stream`. Keep `Changes` as its whole-answer consumer. Feed the
same unsuppressed results into a keyed consumer with a small synchronous
comparison function. Validate keys before suppressing equal answers.
Reuse the poll budget and cancellation pattern. Begin with a trusted typed
collection. Add guarded wire output only once membership, projection and
masking agree.

**Proposed interface sketch.** These names illustrate data flow. The Rust API
is still open for review.

```text
input       Stream<Result<CompleteSnapshot<Key, VisibleRow>, SourceError>>
baseline    one complete set of (key, visible row) pairs
next batch  one or more Delta<(Key, VisibleRow)> for a single refresh
failure     source error | duplicate key | capacity exceeded | incomplete input
```

For a typed proof of concept use an ordered map with `Key: Ord + Clone`
and `VisibleRow: PartialEq + Clone`. Keep these bounds on the comparison
alone. The source entity still needs only `Queryable`. Prefer an owned
projection when the source lends rows for just one read.

Use an explicit key extractor for an already authorized result. Where a
schema supplies `HasKey::KEY_FIELDS`, reuse the declared key order. Check
the actual values for uniqueness on every refresh. For external results
require every key column to be selected, permitted and unmasked in the
first release. Refuse an ambiguous identity before emitting anything.
Two rows with identical visible non-key fields can still be distinct.

1. Subscribe to invalidations before taking the initial snapshot. Keep
   a pending signal during a read and refresh again afterward. When a
   source supplies revisions, reject stale snapshots and rescan on a gap.
   A refresh observes current state. Intermediate transitions require an
   ordered change log.
2. Evaluate the complete question through its ordinary checked binding.
   Stage the authorized, presented rows in a second bounded map. Compare
   the visible fields only. A change to a hidden field alone emits nothing
   unless it changes authorized membership.
3. Use [`transition`](../adapters/linqr-stream/src/changes.rs) for presence
   and equality on already selected values. Reuse `Delta` for payloads.
   For actual before/after entities, `Filter::transition` already classifies
   membership and compares whole rows. Calling it on unprojected entities
   would give the wrong equality rule for a projected answer.
4. Emit one initial baseline, including an empty baseline, then one batch
   per changed answer. Emit exits with the previous visible row first,
   then entries and modifications, each group in ascending key order.
   A changed key is an exit and an entry. A batch counts as one delivery.
   Keep the ordering requirement local to this operation.
5. Commit only a complete validated batch. On failure, terminate with the
   error and emit no partial changes. A new subscription starts with a
   new baseline. Keep at most the previous and next snapshots plus one
   bounded output batch. Pull the next refresh only after delivery. Dropping
   the subscription releases the signal stream, pending read and both maps.

Use the [filesystem reconciliation code](../adapters/linqr-fs/src/scan.rs)
as a second consumer. Share the comparison only if tests preserve its
relative path keys, subtree boundaries, startup behavior and recovery scan.
A missing subtree must never delete unrelated entries.

#### Worked trace

A ticket qualifies when open and worth at least eight points. The consumer
requests ID and points. The ordinary count and the keyed subscription see the
same sequence of complete snapshots.

| Refresh | Visible result as ID → points | Count | Keyed delivery |
| --- | --- | --- | --- |
| Initial | 42 → 8, 43 → 13 | 2 | Baseline with both rows |
| Assignee changes on 42 | 42 → 8, 43 → 13 | 2 | None |
| 42 closes and 41 reaches 9 | 41 → 9, 43 → 13 | 2 | Exit 42, enter 41 |
| 43 reaches 21 | 41 → 9, 43 → 21 | 2 | Modify 43 from 13 to 21 |
| Next read fails halfway | Unknown | Unknown | One error, no exits |

A scalar `watch_on` emits the initial 2 and suppresses equal counts until
the error. A consumer that needs the replacements must request keyed rows.

### M3. Embed the language and review a rule

Build one standalone `examples/review_queue` consumer beside the existing
[ticket example](../examples/tickets/). Give it a typed source factory,
a registered codec and explicit per-caller grants. Use in-memory fixtures
and a deterministic signal stream so the example needs no service.

- Run the same supported question from a Rust closure, `q!`, a text command
  and a JSON request. Compare response shape, visible values and errors.
  Test a protected field, a disallowed sort and a tenant boundary.
- Use `Codec::describe` for host grammar and the permit-aware wire schema
  for visible fields. Generate command help and a tool descriptor from
  that intersection. Apply the same checks to submitted requests.
- Let a caller ask once or follow the answer. Bind the delivery separately
  from the query. Reject unconsumed host clauses. Demonstrate cancellation,
  changing grants and one failed refresh.
- Compare the current rule with a proposal. Report actual additions and
  removals with `except`, possible witnesses with `compare`, and undecidable
  cases as `Unknown`. Verify witnesses against both original filters.
  Propagate an audit failure separately from an empty violation set.

The example should make it possible to remove a handwritten parser,
subscription comparison loop or second implementation of a rule. If
integration still needs repeated dispatch code, collect a second example
before standardizing a host API.

### M4. Optimize after measuring

Establish the M2 full-refresh baseline before optimizing. Record source
reads, preparations, time to first answer, p95 update latency, retained
bytes and dropped inputs at 1, 10 and 50 subscriptions. Use 1,000 and
100,000 rows, sparse and dense changes, identical and distinct grants,
and a slow reader. Publish fixture sizes, toolchain and raw timings.

- If acquisition dominates, let the host share one immutable sample per
  compatible source, revision, scope and cadence. Keep grants, queues and
  comparison state per subscription. Verify last-subscriber teardown.
- If matching dominates, try `Router::route_cdc` for trusted, ordered
  before/after pairs. Apply the same scope and visible equality rules as
  the reference. On a gap discard incremental state and request a complete
  baseline. Explicitly report lost history.
- For ordered windows, first specify stable tie-breaking, movement across
  the boundary and a replacement for every departing row. For aggregates,
  verify retractions against checked sums and first errors. Continue
  refreshing or refusing until those laws hold.

Keep an optimization only when it reduces measured work in its target case
and passes the reconstruction tests. Record regressions in latency and
memory alongside throughput.

### M5. Give time an explicit meaning

Start with one experiment in `linqr-stream`. Count qualifying arrivals
in the preceding minute. The caller supplies ordered UTC timestamps and
monotonic evaluation ticks. At tick `t`, include records in `(t − 60s, t]`.
Process equal timestamps in input order. A tick can expire rows without
an arrival. Refuse late data behind a completed tick, clock regression
and state beyond the configured row budget. Require an explicit final tick.

Replay the same rows and ticks through `Feed::replay`. Compare every
answer and error with a fresh bounded collection query. Only then consider
out-of-order input, sustained conditions or provider translation. Keep
history retention and wall-clock scheduling in the application.

## Acceptance tests

**Invariant.** Applying the initial baseline and all delivered batches through
a successful refresh reconstructs exactly the authorized, visible result
of running the saved question on that snapshot. Suppressed equal answers
leave the reconstruction unchanged.

| Test location | Evidence required |
| --- | --- |
| `adapters/linqr-stream/tests` | Empty initial set, duplicate and composite keys, same-count replacements, unchanged projections, key changes, interrupted pulls, cancellation and an always-ready stream of equal values |
| `adapters/linqr-wire/tests` and `adapters/linqr-codec/tests` | Exhaustive request handling, denied operands, masked keys, hidden fields, changed grants, cap overflow and scalar versus row responses |
| `integration/tests` | Generate snapshot sequences. Compare an independent Rust map, fresh queries, reconstructed batches and any incremental implementation. Record the first error and prove zero upstream reads on known refusal. |
| `storage/linqr-conformance` and `integration/tests/algebra.rs` | For a new provider capability, compare both frontends and independent oracles. Add a faulty implementation that the suite catches. Keep subscription-only cases out of the storage contract. |
| `examples/review_queue` | A clean consumer runs the worked trace, compares two rules and prints the permitted schema. Run it explicitly in CI alongside workspace tests. |

Make the suite fail deliberately when a test implementation drops a
window, mistakes a partial result for a deletion, compares hidden columns
or delivers stale output after revocation. Preserve the existing
[verification gates](VERIFICATION.md), including dependency checks for
`linqr` and `linqr-store`. Record accepted semantics in an
[architecture decision](adr/README.md) when an increment lands.

## Core

These independent questions remain open. Prioritize them when an example
or measured workload needs them.

| Question | Evidence needed |
| --- | --- |
| Can a detached plan bind through `query(&plan)`? | Ordinary closure parameters still infer. Binding after a projection preserves the output type, stage order, row ownership and early refusals. |
| How can capture stay cheap on small inputs? | Measure fresh and saved predicates over nullable fields and text alongside the [native loop](VERIFICATION.md#the-open-tickets-benchmark). A reused closure site must observe current values. |
| Which combinations of fields establish a unique order after projection and grouping? | Composite `#[linqr(key)]` establishes entity sort and `seek_after` uniqueness; extend proof coverage to projected and grouped shapes across consecutive pages with ties and missing values. |
| How should queries over group members and related rows compose? | Define per-group windows, residual join predicates and universal conditions. Cover missing matches, duplicate keys, empty groups and independent scopes on both inputs. |
| Which field types merit a portable representation? | For `Duration`, `SystemTime` and collection-valued fields, specify the representable range, precision, missing values and membership semantics. Include empty-list and nested quantifier cases. |
| Which collection queries can yield earlier? | Compare time to first row and retained memory for incremental traversal, owned sets and maps. Preserve the first observable error on short reads. |

## Adapters

- **Exact arithmetic.** Extend provider support for decimal division only when
  exact quotients, division by zero, inexact results and overflow remain distinct.
  Measure ordered reductions on large groups before choosing a different execution strategy.
- **Relational plans.** Compare index advice with actual query plans under
  repeated sorts, windows and declaration-ordered enums. Check when a mapped
  column should vary between two bindings of the same Rust entity.
- **Documents.** Measure index use for expressions and enum ordering. Exercise
  MongoDB replica sets, sharded clusters and non-default collations. Require a
  stable unique order before comparing paged results.
- **Validation.** Evaluate a bridge for the Rust `validator` crate. Keep the
  rule definition, severity and field paths in a single policy.

<a id="8-horizon"></a>
### Further directions

Compare the reported and observed work of the [vector and columnar
adapters](PROVIDERS.md). Include ties, residual filters, approximate
ranking, rows transferred, projected columns and skipped row groups.
Require the execution decision used by the provider to drive its
explanation. A top-k result size cannot establish the candidate count.
Consider another provider when it tests a new semantic or execution
constraint. Use the [adapter contract](ADAPTERS.md) for each one.

## Known verification gaps

| Area | Next check |
| --- | --- |
| Live databases | Run required live Qdrant and pgvector cases with explicit service checks. Separate skipped tests from verified results. Extend the standalone server runs to additional server versions, deployment topologies and collations. |
| Resource limits | Vary group size, document width and connection budgets. Cancel reads while waiting for a connection or a refill. Confirm that a subsequent read succeeds. |
| Optimizations | Test proposed caches against updates and changed parameter bindings. Cross-run totals need an immutable snapshot or an explicit version contract. |
| Portability | Reuse the same datasets across modes. Compare values, ordering and the first observable error. A documented refusal is appropriate when an engine lacks a required operation. |

A new capability needs an independent expected result and a test that fails
when the provider deliberately changes that operation. See
[verification](VERIFICATION.md) for the release checks and
[architecture decisions](adr/README.md) for design rationale.
