# Changelog

## 0.3.2

- Hardened managed schema safety across SQLite, Redb, and Parquet with versioned logical schema fingerprints persisted and verified across reads, writes, empty batches, `explain()`, and transactional SQLite history evolution (including nested optional-object boundaries and blocking live-table mutations on managed history tables).
- Hardened keyed snapshot completeness and subscription identity (`KeyedAnswer`, `SnapshotIdentity`, `CompleteSnapshot`) across `linqr`, `linqr-wire`, and `linqr-stream`, requiring explicit manual completeness assertions and checking subscription identity and revision floors across snapshots and CDC.
- Hardened core, store, and adapter invariants: checked `Date::start()` (`Option<Timestamp>`), savepoint rollback/taint handling, non-unique history key ordering and seek refusal (`without_unique_keys()`), strict Qdrant remote scope pushdown, `PreparedAnswer::merge` typed encounter-ordered federation, `'static` compiler cache keys, and `DeliveryState` / partial-order conformance checks.

## 0.3.1

- Added `#[linqr(ignore)]` as a parse-time synonym for `#[linqr(skip)]` in `linqr-macros`, sharing the same skipped-field mechanism while preserving zero-copy pass-through of carried payloads (`Arc<[T]>`) in `linqr-stream::Feed`, `Window`, and `Sustained`.
- Added bounded `O(1)` latest-state signal attachment (`with_signal`, `with_latest`, `Signaled`, `SignalLatch`) in `linqr-stream`, with primary-first poll-budget fairness and deterministic explicit-time replay.
- Added bounded explicit-time pre-roll ring capture (`PreRoll`, `PreRollTracker`, `PreRollInput`, `PreRollEvent`, `PreRollPhase`, zero-copy `PreRollBatch`) in `linqr-stream`, supporting rule, timestamp, and boolean signal triggers.

## 0.3.0

- SQLite history can now add trailing nullable columns on a writable reopen.
  Use [`open_history_with_policy` with `HistorySchemaPolicy::AdditiveNullable`](adapters/linqr-sqlite/README.md#add-optional-fields-to-an-existing-log).
  Older rows decode new fields as `None`. Schema changes and retention roll
  back together if the open fails. Existing open methods still require an exact match.
- The [README](README.md) and crate guide start with typed Rust queries on a
  vector and SQLite, then cover live updates, files and bounded history.
  A separate section covers untrusted input, proofs and federation.
