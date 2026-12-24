# 0057. Complete Wire Request Validation, Reusable Answers, and Keyed Snapshot Reconciliation

Date: 2026-12-21  
Status: Accepted  
Refines: [0046](0046-question-binding-run.md), [0048](0048-binding-demands-and-presentation.md), [0054](0054-movable-future-handles.md), [0056](0056-reusable-handles-federated-streaming-columnar-parquet-and-vector-search.md)

## Context

External callers submitting dynamic queries via JSON (`linqr-wire`) or text (`linqr-codec`), as
well as consumers following a live review queue or inventory (`linqr-stream`), exposed three gaps:

1. **Silently dropped request fields across delivery modes.** Row execution (`execute_*`),
   seek pagination (`execute_seek_*`), and analytical terminals (`answer_*`) only inspected the
   fields each path used. Submitting `terminal`, `summarize`, `group_by`, or `aggregates` to
   `execute_sync`, or submitting `order_by`, `skip`, `take`, `select`, `distinct`, or `cursor`
   alongside `count` / `exists` / `summarize` in `answer_sync`, silently dropped those fields and
   returned a plausible-looking answer for a different question. Similarly, host-defined clauses
   in `linqr-codec::ClauseBag` had no built-in way to reject unconsumed clauses.
2. **One-shot compilation vs. reusable preparation with live authority.** Single-answer calls
   (`answer_*`) re-parsed and re-compiled on every invocation, while keyed snapshot consumers
   needed a completeness-checked reusable selection that keeps declared `HasKey` columns visible
   and unmasked, detects cap overflow instead of truncating, and re-checks current source grants
   on every refresh.
3. **Keyed set membership changes.** `Feed::changes` folds append-only arrivals and cannot undo
   prior arrivals; `watch_on` with `Changes` compares whole answers so an unchanged count hides
   a simultaneous exit and entry. Consumers following a complete keyed inventory needed exact
   exits, entries, and modifications over visible projected columns without pulling JSON, wire
   types, clocks, or task spawning into `linqr-stream` or adding new traits/dependencies to
   `core/linqr`.

## Decision

### 1. Exhaustive Delivery Validation (`linqr-wire` & `linqr-codec`)

- `linqr-wire` defines `WireDelivery::{Rows, SeekPage, Answer, KeyedSnapshot}` and
  `WireError::{UnsupportedOperation, MissingKeyColumn, SnapshotCapacityExceeded}`.
- Every compilation and execution entry point (`compile_whole_plan`, `compile_scalar_plan`,
  `compile_seek_plan`, `compile_answer`, `compile_keyed_selection`, `execute_*`, `execute_seek_*`,
  `answer_*`) validates the request through an exhaustive destructuring of all 11 `WireQuery`
  fields (no `..` wildcard), refusing unsupported or contradictory combinations before touching
  any source. In particular, `compile_whole_plan` refuses explicit `select` and `distinct` rather
  than silently dropping selected columns. `compile_filter` remains explicitly predicate-only.
  Adding a field to `WireQuery` forces every delivery validator to handle it.
- `mcp_keyed_subscription_descriptor` derives its canonical keyed input surface (`filter` and
  `select`) from the same permit-aware column rules as `compile_keyed_selection`, sharing `filter`
  and `select` schema builders with `mcp_query_tool_descriptor`:
  - When an entity declares no keys, or any key column is denied `Project` or veiled under the
    permit, keyed delivery is advertised as unavailable (`"x-linqr-keyed-available": false`,
    `"x-linqr-key-fields": []`, and `"not": {}`) without disclosing hidden key names.
  - Otherwise, omitting `select` remains valid for implicit selection while any explicit `select`
    requires every visible key component via JSON Schema `allOf` + `contains`. Note that the
    descriptor advertises the canonical minimal subset (`filter`, `select`), while Rust
    `WireQuery` serde defaults normalize explicit defaults (`"order_by": []`, `"distinct": false`)
    identically to omission.
- `mcp_query_tool_descriptor` encodes structural delivery compatibility (`take` minimum `0`,
  `dependentRequired` for `aggregates -> group_by`, `allOf` constraints matching
  `validate_answer_delivery` and `validate_seek_delivery`, and `$defs.row_order_by` applied when
  `group_by` is absent so grouped queries may sort by dynamic `aggregates` aliases). Cross-field
  output-slot validation (referencing ungrouped fields or unselected `distinct` sort columns) is
  enforced at runtime by the query compiler rather than duplicated in JSON Schema. `outputSchema`
  uses a dedicated projection-aware row schema (`projected_row_json_schema_inner`) containing only
  projectable columns, omitting `required` so arbitrary `select` subsets validate, and allowing
  string presentation values for veiled columns (including constrained `char` fields) while keeping
  full entity metadata in `x-linqr-entity`.
- `linqr-codec::ClauseBag` adds `unconsumed(&[&str])` and `reject_unhandled(&[&str])` so hosts
  never silently ignore parsed host clauses they do not execute.

### 2. Single Authorization & Demand-Recording Pipeline (`linqr-wire`)

- Every wire compilation path uses a single `DemandRecorder` pipeline that checks caller-named
  column demands against any compile-time permit AND records every `WireColumnDemand` in exact
  request order **before** `PlanArena` IR simplification runs (covering filter predicates—even
  those later folded into constant `true`/`false`—sort keys, explicit projections, `distinct`,
  aggregate operands, group keys, and keyed snapshot identity columns).
- Every reusable artifact (`Compiled<T, Filter<T>>`, `Compiled<T, Window<T>>`, `Selection<T, K>`,
  `PreparedAnswer<T>`, and `KeyedSelection<T>`) retains that recorded `Vec<WireColumnDemand>` and
  replays `check_wire_demands` against current source grants on every bind/run before touching any
  provider, guaranteeing that preparing a query early can never drop a simplified-away filter
  demand or widen what a caller can do later.
- `WireQuery::compile_answer` returns a reusable `PreparedAnswer<T>` (`run_sync`, `run_async`,
  `plan`) preserving the complete requested mode (`Rows`, `Count`, `Exists`, `Summary`, `Groups`)
  with zero provider reads on denial. Ordinary `Rows` with implicit `select: None` late-binds and
  narrows out newly denied columns; a previously fixed `distinct` projection with `select: None`
  safely refuses if a later source denies or veils a fixed column.
- `WireQuery::compile_keyed_selection` returns a reusable `KeyedSelection<T>` accepting only
  `filter` and `select`. It checks `Project` authorization for every declared `HasKey` column
  before reporting `EmptyProjection` or `MissingKeyColumn` (never injecting hidden or unselected
  keys), probes `max_rows + 1` rows to surface `WireError::SnapshotCapacityExceeded` instead of
  silent truncation, and replays all recorded demands on every `bind(source)`.

### 3. Complete Keyed Snapshot Reconciliation (`linqr-stream`)

- `watch_on`, `watch_keyed_on` and `watch_keyed_snapshots` share the
  [`refresh_on` stream](../../adapters/linqr-stream/src/changes.rs). The pinned subscription
  holds the active read across polls without a separate allocation per refresh.
  `RefreshPolicy` determines when to read again.
  - `RefreshPolicy::EverySignal` (`watch_on`): runs one initial read on first poll plus one
    serialized read per signal item—even when an active read yields `Poll::Pending`—while
    `Changes` still suppresses consecutive equal answers.
  - `RefreshPolicy::CoalescePending` (`watch_keyed_on`, `watch_keyed_snapshots`): treats signals
    as current-state invalidations. Refreshes remain strictly serialized; when an active read
    yields `Poll::Pending`, ready signals arriving during that read coalesce (bounded per poll,
    zero unbounded internal buffering) into a single pending-dirty flag guaranteeing a follow-up
    read once the active read finishes, even if `signals` closes mid-read. Hosts must register
    their invalidation source before baseline acquisition.
- `CompleteSnapshot<K, V>` is the host's authoritative completeness assertion within its scope
  (partial reads cannot establish deletions). Its optional `revision` is a nondecreasing monotonic
  hint: regressions (`5 -> 4`) are refused with `KeyedError::StaleRevision`, equal revisions with
  changed values (`5 -> 5`) and forward gaps (`5 -> 8`) are accepted as complete current state
  (not intermediate event history), and mixed tagged/untagged sequences retain the last accepted
  revision so later regressions are still refused.
- `validate_keyed_snapshot` and `reconcile_keyed` return `KeyedError<Infallible>` (no dummy source
  error type parameter), validating capacity and key uniqueness before comparing visible values
  via `transition` and emitting `linqr::ir::Delta<(K, V)>` in deterministic order: all `Exited`
  entries first in ascending key order, then `Entered` and `Modified` entries in ascending key
  order.
- `KeyedChanges<S, K, V>` is a pull-based `Stream` and `IntoFuture` emitting one initial
  `KeyedChange::Baseline` (including empty) followed by atomic non-empty `KeyedChange::Batch`
  updates. Unchanged refreshes are suppressed after validation; duplicate keys, capacity
  overflow, stale monotonic revisions, or source failures terminate with a single `KeyedError`
  and emit zero partial changes or false exits. Poll-budget fairness and zero-poll `take(0)`
  match `Changes`.
- `watch_keyed_on` refuses plans containing `order_by`, `skip`, `take`, or `group_by` stages
  before polling upstream, and probes `max_rows + 1` rows to detect overflow. Owned one-shot
  sources and per-refresh authority binding use `watch_keyed_snapshots`.
- `adapters/linqr-fs/src/scan.rs` remains separate because its `notify`-backed directory
  reconciler performs partial-subtree recovery scans that must not delete entries outside a
  changed subtree.

### 4. Tier & Dependency Boundaries Preserved

- `core/linqr` required zero changes: `Queryable` remains the only universal entity derive, and
  existing `HasKey`, `Scalar: Ord`, `Delta`, `Permit`, `except`, and `verify` were reused as-is.
- `linqr-stream` does not depend on `serde_json` or `linqr-wire`; `linqr-wire` does not depend
  on `linqr-stream`. Composition lives in `integration/tests/keyed_changes.rs` and the
  standalone `examples/review_queue` consumer.

## Consequences

- Callers can no longer receive silently downgraded answers from mismatched wire fields or
  unhandled host clauses.
- Hosts can compile external queries once (`PreparedAnswer`, `KeyedSelection`) and re-bind per
  refresh against current authority without risking stale grants, veiled keys, or silent
  truncation masquerading as row deletions.
- Keyed subscriptions reconstruct exact visible snapshot state across replacements, hidden-field
  edits, key changes, failures, revocations, and cancellation.
- Future incremental optimizations (M4) and time windows (M5) have a clean semantic reference
  and acceptance oracle without complicating `core/linqr`.

## Verification

- `adapters/linqr-wire/tests/wire.rs`: exhaustive delivery refusal table across all 11 fields,
  direct-vs-prepared sync and async authorization parity matrix (instrumented provider boundary
  confirming zero reads on denial across `Rows`, `Count`, `Exists`, `Summary`, `Groups`,
  `distinct`, and simplified-away constant-true/constant-false/nested filter demands across all
  reusable entry points), whole-row `select` refusal, implicit/explicit/composite key
  authorization precedence, and JSON Schema vs. runtime agreement for both input descriptors and
  serialized `outputSchema` responses (full, projected, veiled, and narrowed).
- `adapters/linqr-codec/tests/codec.rs`: clause preservation and `reject_unhandled` refusals.
- `adapters/linqr-stream/tests/keyed.rs`: roadmap worked trace, empty baselines, composite keys,
  key changes, duplicate keys, capacity and revision semantics (`5 -> 4`, `5 -> 5`, `5 -> 8`,
  tagged -> untagged -> tagged), scalar `EverySignal` vs. keyed `CoalescePending` scheduling
  and read-count verification, `watch_keyed_on` stage refusals, `take(0)`, poll-budget fairness,
  mid-read signal retention/coalescing, and drop cancellation.
- `integration/tests/keyed_changes.rs`: 4-surface equivalence across in-memory and SQLite,
  mid-subscription revocation and deterministic barrier revocation races (running async provider
  after entry and already-dequeued in-hand batch), fault-injection oracle sensitivity checks, and
  128-case proptest incrementally verifying the reconstructed prefix, exact failing overflow
  refresh, absence of partial batches, and clean termination across typed plans, `linqr-codec`,
  and `linqr-wire`.
- `examples/review_queue`: standalone workspace consumer exercising all M0–M3.1 guarantees (wired
  into `.github/workflows/ci.yml` for locked execution and `cargo audit`).
