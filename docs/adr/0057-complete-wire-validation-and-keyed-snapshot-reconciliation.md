# 0057. Complete Wire Request Validation, Reusable Answers, and Keyed Snapshot Reconciliation

Date: 2026-12-21  
Status: Accepted  
Refines: [0046](0046-question-binding-run.md), [0048](0048-binding-demands-and-presentation.md), [0054](0054-movable-future-handles.md), [0056](0056-reusable-handles-federated-streaming-columnar-parquet-and-vector-search.md)

## Context

A JSON tool or console command must have the same meaning on each source.
A complete inventory additionally needs stable, visible identities. A truncated
result would turn missing rows into false exits during reconciliation.

## Decision

### 1. Exhaustive delivery validation

`WireDelivery` distinguishes a rule, an answer and a keyed snapshot. One
exhaustive match on `WireQuery` rejects unconsumed clauses. A rule accepts a
filter. A keyed snapshot can also select columns. An answer can ask for rows,
a page, a count, existence, a summary or grouped rows. The selected terminal
owns its question, including any cursor keys and deferred seek errors.

`codec.parse(text)?` rejects unclaimed host clauses. Hosts implementing extra
verbs use `decode` and `ClauseBag::reject_unhandled` for the clauses they
actually handle. The host maps the canonical entity to a source.

`permit.answers(limits)` and `permit.answers(AllOrError { max_rows })` each supply `describe_tool`
and `compile`. Discovery advertises projectable columns and allowed operations.
An unavailable key produces a rejecting schema without naming hidden keys.
The compiler checks cross-field references such as aggregate aliases and
distinct sort slots. Each output object includes its kind and presented data.
A page preserves its cursor and `has_more` flag.

### 2. Authorization and presentation

The compiling grant checks each requested use before its operand is read.
A demand recorder retains those uses across simplification. Each ask replays
them against the combined grants before reading. Implicit projections shrink
under additional restrictions. Explicit selections and distinct tuples retain
their exact field requirements. A veiled field cannot serve as a group key,
aggregate operand, distinct component or keyed identity.

`KeyedSelection` requires all key components, checks capacity with one extra
row, and returns only complete `(key, visible_value)` pairs. The snapshot and
the checked insert presenter use the same key order and column veils.

### 3. Complete Keyed Snapshot Reconciliation (`linqr-stream`)

- [`follow`](../../adapters/linqr-stream/src/changes.rs) reads on first poll.
  Whole answers run one serialized read per signal. `Changes` suppresses
  consecutive equal answers after the read.
- A keyed view needs the latest complete answer. While a read is pending,
  ready invalidations coalesce into one follow-up, even if the signal stream
  closes mid-read. Register invalidations before acquiring the baseline.
- `CompleteSnapshot<K, V>` is the host's authoritative completeness assertion within its scope
  (partial reads cannot establish deletions). Its optional `revision` is a nondecreasing monotonic
  hint: regressions (`5 -> 4`) are refused with `KeyedError::StaleRevision`, equal revisions with
  changed values (`5 -> 5`) and forward gaps (`5 -> 8`) are accepted as complete current state
  (not intermediate event history), and mixed tagged/untagged sequences retain the last accepted
  revision so later regressions are still refused.
- `KeyedView::refresh` validates capacity and key uniqueness before comparing
  visible values. It emits exits in key order, then entries and modifications
  together in key order. An unchanged answer yields `Ok(None)`.
- `Changes<S, KeyedView<K, V>>` is a pull-based `Stream` and `IntoFuture` emitting one initial
  `KeyedChange::Baseline` (including empty) followed by atomic non-empty `KeyedChange::Batch`
  updates. Unchanged refreshes are suppressed after validation; duplicate keys, capacity
  overflow, stale monotonic revisions, or source failures terminate with a single `KeyedError`
  and emit zero partial changes or false exits. Poll-budget fairness and zero-poll `take(0)`
  match `Changes`.
- `changes(capacity)?` refuses plans containing `order_by`, `skip`, `take`, or `group_by` stages
  before polling upstream, and probes `max_rows + 1` rows to detect overflow. Owned one-shot
  sources and per-refresh authority binding use `KeyedView::follow`.
- `adapters/linqr-fs/src/scan.rs` remains separate because its `notify`-backed directory
  reconciler performs partial-subtree recovery scans that must not delete entries outside a
  changed subtree.

### 4. Tier & Dependency Boundaries Preserved

- Core `ask` dispatches a borrowed question through the existing execution family.
  Only the adapter depends on the request grammar, JSON and presentation.
- `linqr-stream` has no dependency on `serde_json` or `linqr-wire`. The wire adapter
  has no dependency on `linqr-stream`. Composition lives in `integration/tests/keyed_changes.rs` and the
  standalone `examples/review_queue` consumer.

## Consequences

- Mismatched fields and unclaimed host clauses fail before execution.
- Hosts can compile external queries once (`PreparedAnswer`, `KeyedSelection`) and re-bind per
  refresh against current authority without risking stale grants, veiled keys, or silent
  truncation masquerading as row deletions.
- Keyed subscriptions reconstruct exact visible snapshot state across replacements, hidden-field
  edits, key changes, failures, revocations, and cancellation.

## Verification

- [Wire tests](../../adapters/linqr-wire/tests/wire.rs) cover all delivery shapes,
  zero provider reads on refusal, implicit and composite keys, folded filters
  and schema agreement for presented responses.
- `adapters/linqr-codec/tests/codec.rs`: clause preservation and `reject_unhandled` refusals.
- `adapters/linqr-stream/tests/keyed.rs`: roadmap worked trace, empty baselines, composite keys,
  key changes, duplicate keys, capacity and revision semantics (`5 -> 4`, `5 -> 5`, `5 -> 8`,
  tagged -> untagged -> tagged), scalar `EverySignal` vs. keyed `CoalescePending` scheduling
  and read-count verification, `changes(capacity)?` stage refusals, `take(0)`, poll-budget fairness,
  mid-read signal retention/coalescing, and drop cancellation.
- `integration/tests/keyed_changes.rs`: 4-surface equivalence across in-memory and SQLite,
  mid-subscription revocation and deterministic barrier revocation races (running async provider
  after entry and already-dequeued in-hand batch), fault-injection oracle sensitivity checks, and
  128-case proptest incrementally verifying the reconstructed prefix, exact failing overflow
  refresh, absence of partial batches, and clean termination across typed plans, `linqr-codec`,
  and `linqr-wire`.
- `examples/review_queue`: standalone workspace consumer exercising all M0–M3.1 guarantees (wired
  into `.github/workflows/ci.yml` for locked execution and `cargo audit`).
