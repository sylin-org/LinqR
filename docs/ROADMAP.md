# Implementation roadmap

This document tracks what has landed in [LinqR:Prelude](../VISION.md#prelude), what remains open before `1.0.0`, and the verification gaps we want to close. For the current implementation, see [Architecture](ARCHITECTURE.md), [Query reference](QUERY.md), and the [provider matrix](PROVIDERS.md#conformance-matrix).

[Shipped milestones](#shipped-milestones) · [Execution and integration](#execution-and-integration) · [Path to 1.0.0](#path-to-100) · [Open core questions](#core) · [Live subscriptions](#live-subscriptions) · [Adapters](#adapters) · [Known verification gaps](#known-verification-gaps)

## Shipped milestones

The records below link each milestone to its implementation or measurements.

| Milestone | Scope | Status | Record |
| --- | --- | --- | --- |
| M0 | Exhaustive `WireQuery` validation by delivery mode (`WireDelivery`) | Implemented | [ADR 0057](adr/0057-complete-wire-validation-and-keyed-snapshot-reconciliation.md) |
| M1 | Reusable checked wire selections (`PreparedAnswer`, `KeyedSelection`) | Implemented | [ADR 0057](adr/0057-complete-wire-validation-and-keyed-snapshot-reconciliation.md) |
| M2 | Complete keyed snapshot reconciliation (`KeyedChanges`, `watch_keyed_on`, `watch_keyed_snapshots`) | Implemented | [ADR 0057](adr/0057-complete-wire-validation-and-keyed-snapshot-reconciliation.md) |
| M3 | Standalone embeddable console & rule-review consumer | Implemented | [`examples/review_queue`](../examples/review_queue/) |
| M4 | Incremental keyed CDC (`KeyedCdcState`), sealed `Router` subscriptions, shared acquisition benchmarks | Implemented | [ADR 0058](adr/0058-incremental-keyed-cdc-and-sealed-router-subscriptions.md), [measurements](VERIFICATION.md#keyed-subscription-measurements-m4) |
| M5 | Explicit-time sliding window counts (`Feed::sliding_window_count`) with live/replay parity | Implemented | [ADR 0059](adr/0059-explicit-time-sliding-windows-and-replay.md) |
| M6 | One visible state for snapshots and ordered changes. The host chooses acquisition. | Implemented | [Mixed traces](VERIFICATION.md#mixed-subscription-traces-m62), [host policy](VERIFICATION.md#host-policy-m64) |
| M7.1–M7.16 | Demand-driven selection, decoding, join multiplicity, result ownership and borrowed expressions | Implemented | [Execution](ARCHITECTURE.md#ordering-and-selecting-buffered-rows), [allocation checks](VERIFICATION.md#measured-cost-of-capture) |

<a id="m5-give-time-an-explicit-meaning"></a>

## Execution and integration

The [design test](../VISION.md#what-should-a-new-source-inherit) is how much
a new source inherits. Start with a working query, remove a duplicate
decision and compare answers, first errors, resources and caller code.
Retain an experiment only when it improves the system as a whole.

### M7.17 — Native values

Trace a field from native storage through a predicate to an owned result.
Compare `Operand`, `Key`, `ColumnVisitor`, `RowAccess` and `InputRow` by
lifetime and purpose. Try lending text directly from Arrow, redb and JSON
using the existing evaluator. Check skipped and invalid fields, repeated
reads, nulls, joins and results that outlive the reader. Measure allocations
with a wide payload and an owned-output control. Leave conversions such as
hex decoding with the source that understands the encoding.

### M8 — Thin adapters

| Step | Experiment | Evidence for keeping it |
| --- | --- | --- |
| M8.1 | Trace one request across the KV, columnar and vector families. Identify each repeated decision and its owner. | An inventory distinguishes portable work from native access, snapshot and error handling. |
| M8.2 | Share request preparation and relation binding where the same facts are available. | Rebinding parameters and relation names works without retaining either in cached artifacts. Invalid inputs fail before acquisition where possible. |
| M8.3 | Resolve native access and identify the work still due locally. | Exact and approximate searches, residual filters, ties and windows agree with their declared contracts. A pushed window applies once. |
| M8.4 | Derive explanations and execution from the same decisions. | Compare reported access with actual field reads, row groups, transfers and fallback. Distinguish estimates from observed work and protect sealed scopes. |
| M8.5 | Remove repeated decoding, cursor and output plumbing. | Short reads, totals, first failures, cancellation and resource release agree across the affected paths. |
| M8.6 | Build a provider from scratch against the public interfaces. | Record source-specific code, repeated decisions, dependencies and conformance coverage. Remove any abstraction the exercise fails to justify. |

### M9 — Integration simplicity

Use one domain rule in an application that registers a source, inspects a
query, runs a scoped answer and follows permitted changes. Exercise denied
fields, capability discovery, a refused operation and recovery after a gap.
Compare how many times a caller states the rule, supplies authority or
reconstructs an answer. Keep host choices explicit. Use the smallest
successful example as the entry point for new users.

## Path to 1.0.0

During [LinqR:Prelude](../VISION.md#prelude), APIs and storage mappings may change without deprecation periods so misaligned designs can be replaced cleanly. Graduating to `1.0.0` requires:

1. Freezing the core `linqr` query, `Plan`/`Filter`/`Question`, `Exec`/`Rows`/`Monitor`, `Policy`, and `Permit`/`Guard` traits and error types so downstream crates can upgrade across `1.x` without source breaks.
2. Stabilizing `linqr-store`'s `PhysicalTemplate`, `DriverBase`/`SyncDriver`/`AsyncDriver`, and five compiler families (`sql`, `doc`, `columnar`, `kv`, `vector`), and deciding how out-of-tree adapters certify against `linqr-conformance`.
3. Closing the live-database and resource-limit verification gaps below across supported PostgreSQL, MongoDB, and Qdrant versions.

## Core

These open questions will be prioritized as concrete workloads require them:

| Question | Evidence needed |
| --- | --- |
| Can a detached plan bind through `query(&plan)`? | Ordinary closure parameters still infer. Binding after a projection preserves output type, stage order, row ownership, and early refusals. |
| How can capture stay cheap on small inputs? | Measure fresh and saved predicates over nullable fields and text alongside the [native loop](VERIFICATION.md#the-open-tickets-benchmark). A reused closure site must observe current values. |
| Which combinations of fields establish a unique order after projection and grouping? | Composite `#[linqr(key)]` establishes entity sort and `seek_after` uniqueness; extend proof coverage to projected and grouped shapes across consecutive pages with ties and missing values. |
| How should queries over group members and related rows compose? | Define per-group windows, residual join predicates, and universal conditions. Cover missing matches, duplicate keys, empty groups, and independent scopes on both inputs. |
| Which field types merit a portable representation? | For `Duration`, `SystemTime`, and collection-valued fields, specify representable range, precision, missing values, and membership semantics (including empty-list and nested quantifier cases). |
| Which collection queries can yield earlier? | Compare time to first row and retained memory for incremental traversal, owned sets, and maps while preserving the first observable error on short reads. |

## Live subscriptions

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

## Adapters

- Exact arithmetic: extend provider support for decimal division only where exact quotients, division by zero, inexact results, and overflow stay distinct, and benchmark ordered reductions on large groups before changing execution strategies.
- Relational plans: compare index advice against actual query plans under repeated sorts, windows, and declaration-ordered enums, and check when a mapped column should vary between two bindings of the same Rust entity.
- Documents: measure index use for expressions and enum ordering, test MongoDB replica sets, sharded clusters, and non-default collations, and require a stable unique order before comparing paged results.
- Validation: evaluate a bridge for the Rust `validator` crate that keeps rule definitions, severities, and field paths in one policy.

<a id="8-horizon"></a>
See [M8](#m8--thin-adapters) for the comparison of planned and observed work.

## Known verification gaps

| Area | Next check |
| --- | --- |
| Live databases | Run required live Qdrant and `pgvector` cases in CI with explicit service checks, separating skipped tests from verified results. Extend standalone server runs to additional PostgreSQL/MongoDB versions, deployment topologies, and collations. |
| Resource limits | Vary group size, document width, and connection budgets. Cancel reads while waiting for a connection or refill and confirm subsequent reads succeed. |
| Optimizations | Test proposed caches against updates and changed parameter bindings. Cross-run totals require an immutable snapshot or an explicit version contract. |
| Portability | Reuse the same datasets across execution modes, comparing values, ordering, and first observable error. |

Any new capability requires an independent expected result and a sabotaged-driver mutation that fails the conformance suite. See [Verification and performance](VERIFICATION.md) and [Architecture decisions](adr/README.md).
