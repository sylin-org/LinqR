# ADR 0058: Incremental keyed CDC reconciliation and sealed router subscriptions (M4)

## Context

[ADR 0057](0057-complete-wire-validation-and-keyed-snapshot-reconciliation.md) established complete
wire request validation, reusable prepared answers, and M2 full-refresh keyed snapshot
reconciliation (`KeyedChanges`, `watch_keyed_snapshots`, `watch_keyed_on`).

Measuring the M2 full-refresh baseline in
[`integration/benches/keyed_subscriptions.rs`](../../integration/benches/keyed_subscriptions.rs)
at 1, 10, and 50 subscriptions over 1,000 and 100,000 rows (~5% matching selectivity) revealed
three distinct bottlenecks:

1. **Snapshot map rebuilds:** `KeyedChanges` allocated a fresh `BTreeMap` and executed `O(M log M)`
   lookups on every refresh—even when zero or a handful of rows changed.
2. **Per-subscription acquisition:** Independent full-refresh subscriptions performed `N` full source
   reads (and `N` SQLite queries or full collection clones) per refresh tick.
3. **Full-table re-matching on sparse updates:** Even with zero-copy `Arc<Vec<T>>` sharing, 50
   subscriptions over 100,000 rows scanned 5,000,000 row evaluations per refresh when only 5 rows
   mutated (`52–90 ms` typed; `300–777 ms` wire).

## Decisions

### 1. In-place linear-time keyed reconciliation (`linqr-stream`)

- `reconcile_keyed` replaces its two `O(M log M)` map-lookup passes with a single `O(M)` two-pointer
  merge over both ascending maps.
- `KeyedChanges::poll_next` validates capacity and duplicate keys on a sorted incoming slice before
  mutating state, suppresses unchanged refreshes with zero `BTreeMap` allocations, and mutates the
  retained `BTreeMap` in place on sparse changes (rebuilding only on dense changes).

### 2. Sealed-scope router subscriptions (`core/linqr` + `linqr-wire`)

- `Permit::and_permit` narrows two permits by intersecting their sealed row scopes and concatenating
  their column guards and veils without exposing either scope publicly.
- `Router::subscribe_permitted(&mut self, permit, filter)` (gated on `feature = "guard"` inside
  `feature = "router"`) checks column access on the user filter and prepends `permit`'s sealed
  mandatory scope ahead of user filter stages inside `core/linqr`. Mandatory scopes remain private
  (Invariant 4) and short-circuit before fallible user expressions can evaluate on out-of-scope rows.
- `KeyedSelection::subscribe_router(&self, router, extra_permit)` replays all recorded
  `DemandRecorder` column and unmasked-key checks against the combined `Permit`, registers the
  effective filter into `router`, and returns `(SubId, KeyedRowPresenter<T>)`.
- `KeyedRowPresenter::present_row` reads only permitted projected `FieldId`s and applies veils,
  avoiding whole-entity scalar extraction on denied or unselected columns.

### 3. Per-subscription incremental CDC state with explicit gap reporting (`linqr-stream`)

- `KeyedCdcState<K, V>` (`KeyedCdcOp`, `KeyedCdcOutcome::{Unchanged, Batch, HistoryLost}`)
  maintains one subscription's visible keyed map across trusted, ordered `(before, after)` CDC
  batches.
- Visible-only equality suppresses hidden-field updates and self-cancelling within-batch
  transitions. Key changes emit `Delta::Exited(old)` before `Delta::Entered(new)`.
- Duplicate keys and `max_rows` overflows fail atomically before mutating committed state and clear
  incremental state.
- Any revision gap (`observed > previous + 1`) or missing revisioned baseline discards incremental
  state and returns `KeyedCdcOutcome::HistoryLost { expected, observed }` explicitly so the host
  requests a fresh complete baseline via `reset_baseline`.
- Stale revisions (`observed < previous`) fail with `KeyedError::StaleRevision` and clear state.

### 4. Host-owned shared immutable samples; ordered windows and aggregate retractions deferred

- Sharing one immutable sample per compatible source, revision, and scope stays host-owned (tested
  with verified `Weak` last-subscriber teardown in `integration/tests/keyed_changes.rs` and
  measured in `integration/benches/keyed_subscriptions.rs`), keeping per-subscription `Permit`s,
  queues, and comparison state strictly isolated.
- Streaming ordered windows and incremental aggregate retractions remain refused / full-refresh
  until stable tie-breaking, boundary replacements, and checked-error retraction laws are specified.

## Trade-offs and measured regressions

Full raw numbers, toolchain, and fixture details are published in
[VERIFICATION.md](../VERIFICATION.md#keyed-subscription-measurements-m4).

- **Shared immutable samples** cut source reads `50×` (`200 -> 4` on 100k rows; `300 -> 6` on
  SQLite) and reduce 50-subscriber wire update latency `2.5–2.8×`, at the cost of retaining one
  shared `Arc<Vec<T>>` sample (`+9.1 MiB` on 100k rows) while subscribers are live and adding
  per-row materialization overhead for single-subscriber SQLite queries where pushed-down `WHERE`
  is cheaper.
- **Incremental `Router` CDC** cuts 100k × 50-subscriber sparse update latency from `52.10 ms` to
  `3.1 µs` p50 / `256.4 µs` p95 (typed) and from `748–780 ms` to `3–425 µs` p50 / `471–623 µs`
  p95 (wire, identical and distinct grants) while lowering sparse peak memory. Two regressions are
  recorded alongside those gains:
  1. Using per-row `Router::route_into` for the initial 100k typed baseline is `4.5×` slower than a
     vectorized collection scan (`347.3 ms` vs `76.4 ms`); hosts should build initial baselines via
     ordinary collection/provider execution and switch to `Router` for incremental updates.
  2. Dense CDC batches (10% of 100k rows mutated in one tick) temporarily retain a larger staging
     delta map (`+13.7%` peak memory on 50 wire subscribers) even though p95 latency still improves
     `2.0×`.

## Consequences

- `core/linqr` keeps zero external dependencies and keeps `Permit` mandatory scopes sealed.
- `linqr-stream` remains free of `serde_json` and `linqr-wire`; `linqr-wire` remains free of
  `linqr-stream`.
- Every incremental optimization is cross-checked against fresh query evaluation and M2 full-refresh
  reconciliation in `integration/tests/keyed_changes.rs`.
