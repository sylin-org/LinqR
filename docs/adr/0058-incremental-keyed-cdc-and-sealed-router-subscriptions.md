# ADR 0058: Incremental keyed CDC reconciliation and sealed router subscriptions (M4)

## Context

[ADR 0057](0057-complete-wire-validation-and-keyed-snapshot-reconciliation.md) established complete
wire request validation, reusable prepared answers, and M2 full-refresh keyed snapshot
reconciliation (`Changes`, `KeyedView::follow`, `changes(capacity)?`).

Measuring the M2 full-refresh baseline in
[`integration/benches/keyed_subscriptions.rs`](../../integration/benches/keyed_subscriptions.rs)
at 1, 10, and 50 subscriptions over 1,000 and 100,000 rows (~5% matching selectivity) revealed
three distinct bottlenecks:

1. **Snapshot map rebuilds:** `Changes` allocated a fresh `BTreeMap` and executed `O(M log M)`
   lookups on every refresh—even when zero or a handful of rows changed.
2. **Per-subscription acquisition:** Independent full-refresh subscriptions performed `N` full source
   reads (and `N` SQLite queries or full collection clones) per refresh tick.
3. **Full-table re-matching on sparse updates:** Even with zero-copy `Arc<Vec<T>>` sharing, 50
   subscriptions over 100,000 rows require 5,000,000 row evaluations per full refresh even
   when only 10 source rows change.

## Decisions

### 1. In-place linear-time keyed reconciliation (`linqr-stream`)

- `KeyedView::refresh` uses a single `O(M)` two-pointer
  merge over both ascending maps.
- `KeyedView::refresh` validates capacity and duplicate keys on a sorted incoming slice before
  mutating state, suppresses unchanged refreshes with zero `BTreeMap` allocations, and mutates the
  retained `BTreeMap` in place on sparse changes (rebuilding only on dense changes).

### 2. Sealed-scope router subscriptions (`core/linqr` + `linqr-wire`)

- `Permit::and` narrows two permits by intersecting their sealed row scopes and concatenating
  their column guards and veils without exposing either scope publicly.
- `router.subscribe_permitted(&permit, &filter)` (gated on `feature = "guard"` inside
  `feature = "router"`) checks column access on the user filter and prepends `permit`'s sealed
  mandatory scope ahead of user filter stages inside `core/linqr`. Mandatory scopes remain private
  (Invariant 4) and short-circuit before fallible user expressions can evaluate on out-of-scope rows.
- `selection.under(&source_permit)?` prepends mandatory source scope and
  checks the projection before any snapshot, direct edit or registration.
- `selection.change(before, after)?` compares the two permitted presentations.
  With `linqr-wire/router`, `selection.subscribe(&mut router)?` returns the routing
  ID. `router.route_pair(before, after)?` returns the matching sides for
  each ID. Equality belongs to the selection. Whole-entity `route_cdc`
  can report a modification to a field this listener never sees.
  `selection.present(&row)?` checks the actual row against the scope and
  filter before reading projected fields. A match yields the same masked pair
  as a snapshot. A miss returns `None`.

### 3. Per-subscription incremental CDC state with explicit gap reporting (`linqr-stream`)

- `KeyedView<K, V>` (`KeyedEdit`, `KeyedChange`)
  maintains one subscription's visible keyed map across trusted, ordered `(before, after)` CDC
  batches and complete answers. `Changes` uses the same state for snapshot streams.
  A sparse refresh moves just the changed rows into the existing map.
  CDC stages only touched keys. `advance` accepts the selection’s deltas
  directly or `KeyedEdit` when the old value is unavailable. Both paths
  compare net values with the retained answer via `Delta::between`.
  `refresh` reconciles a complete answer against the current view. A tagged answer
  establishes the revision for further CDC even when the visible result is unchanged.
  An untagged answer preserves the lower bound for future snapshots and suspends CDC.
  A change of authority requires a new state and a fresh authorized baseline.
- Visible-only equality suppresses hidden-field updates and self-cancelling within-batch
  transitions. Key changes emit `Delta::Exited(old)` before `Delta::Entered(new)`.
- Each staged write updates the visible row count against the previous staged
  value for that key, or its committed membership on first touch. Only the final
  count must fit. After validation, deletions and replacements move the previous
  values into their deltas. A suppressed edit needs no delivery copy.
- Duplicate keys and `max_rows` overflows fail atomically before mutating committed state and clear
  incremental state.
- Any CDC revision gap (`observed > previous + 1`) or missing revisioned baseline discards incremental
  state and returns `KeyedError::HistoryLost { expected, observed }` explicitly so the host
  requests a fresh complete baseline via `reset`.
- Repeated or older log revisions (`observed <= previous`) fail with `KeyedError::StaleRevision` and clear state.

### 4. Host-owned shared immutable samples; ordered windows and aggregate retractions deferred

- Sharing one immutable sample per compatible source, revision, and scope stays host-owned (tested
  with verified `Weak` last-subscriber teardown in `integration/tests/keyed_changes.rs` and
  measured in `integration/benches/keyed_subscriptions.rs`), keeping per-subscription `Permit`s,
  queues, and comparison state strictly isolated.
- Streaming ordered windows and incremental aggregate retractions remain refused / full-refresh
  until stable tie-breaking, boundary replacements, and checked-error retraction laws are specified.

## Trade-offs and measured regressions

Selected timings, toolchain, oracle validation, and fixture details for both the balanced
steady-state churn workload (`--workload steady`) and the historical growth workload
(`--workload growth`) are published in
[VERIFICATION.md](../VERIFICATION.md#keyed-subscription-measurements-m4).

- **Shared immutable samples** (keyed per compatible tenant scope) cut source reads `50×` for
  identical grants (`400 -> 8` on 100k rows; `800 -> 16` on 1k SQLite) and `25×` for two-tenant
  distinct grants (`400 -> 16`). On 100k × 50 steady-state wire subscriptions, shared acquisition
  cuts TTFA `1.6–1.9×`, cuts sparse median latency `2.7–2.9×`, and is the fastest option for 10%
  dense steady-state updates (`470.7–600.1 ms` vs `929.1–1035.4 ms` unshared full refresh and
  `969.7–2213.5 ms` CDC), at the cost of `+5.7 MiB` retained per active tenant (`+11.5 MiB` for two
  tenants, reclaimed on last-subscriber drop). On 1k SQLite it loses at 1 subscriber (`237.4 µs` vs
  `77.2 µs` pushed-down `WHERE`) and breaks even near 10 subscribers.
- **Incremental `Router` CDC.** Under balanced steady-state churn (60% visible split equally across
  entries, modifications, and exits; 40% hidden-only suppression; constant matched cardinality):
  - **Sparse updates (10 source rows/tick, 100k × 50 subscribers):** Given ready before/after
    pairs, CDC cuts median latency `437×` on typed (`44.72 ms -> 102.3 µs`, `151.6 µs` max) and
    `1,344–1,408×` on wire (`688–696 ms -> 489–518 µs`, `638–681 µs` max) while lowering peak
    memory (`-8.9 to -10.2 MiB`).
  - **Regressions recorded:**
    1. **Startup TTFA:** Per-row `Router::route_into` baseline building on 100k typed rows is
       `3.8×` slower than a vectorized collection scan (`286.7 ms` vs `75.1 ms`), and `wire-shared`
       (`433–562 ms`) beats `wire-cdc` (`699–854 ms`). Hosts should acquire initial baselines with
       ordinary vectorized/shared execution and reserve `Router` for incremental updates.
    2. **Dense steady-state churn (10% of 100k rows/tick at 5% selectivity):** CDC regresses behind
       full refresh / shared acquisition on both latency and peak memory (`typed-cdc`: `122.85 ms`
       vs `58.84 ms`, `+56.2%` peak; `wire-cdc`: `969.7–2213.5 ms` vs `470.7–600.1 ms` for
       `wire-shared`, `+54.3 to +61.7 MiB` peak) because matched modification and hidden-only pairs
       present both `before` and `after` (`8,000` JSON presentations/subscriber vs `5,000` live
       rows in `wire-shared`) and stage 4,000 keys per subscriber into a `BTreeMap`. At seven
       measured samples, nearest-rank p95 equals the maximum observed latency.

The [wire ablation study](../VERIFICATION.md#wire-ablation-study) separates per-subscriber
copies from tenant filtering. When an immutable revision is already available, borrowing
it removes most of the sparse refresh cost attributed to shared acquisition. Skipping
old-value JSON presentation reduced sparse CDC latency in both test orders. Dense results
varied with test order. Both controls stay in the integration benchmark.

## Consequences

- `core/linqr` keeps zero external dependencies and keeps `Permit` mandatory scopes sealed.
- `linqr-stream` remains free of `serde_json` and `linqr-wire`; `linqr-wire` remains free of
  `linqr-stream`.
- Every incremental optimization is cross-checked against fresh query evaluation and M2 full-refresh
  reconciliation in `integration/tests/keyed_changes.rs`.
