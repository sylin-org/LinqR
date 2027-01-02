# Changelog

## 0.4.3

- Sources can implement `AsyncCursor::check_delivery` to recheck access before observers or callers receive a row or batch, including after an interrupted pull.
- Clone a bound query when its input and delivery handles support cloning. Each branch runs separately and retains its source restrictions.
- Await an asynchronous bound query directly to collect the same answer as `.all().await`. Inspect a stored handle with `source()` and apply source-defined choices with `refine(choice)`, including through consuming permit wrappers.
- Dispatch a single key or a batch with `linqr::lookup::KeyRequest`. Borrowed byte slices, composite keys and batches of borrowed text reuse `KeyArg`.
- Reconcile visible rows in first-request order with `Lookup::try_new`. Query missing and present entries with ordinary closures and `q!`, including tuple key components. Import `linqr::lookup::Entry` explicitly.
- Stream rows with `.stream()` or fixed batches with `.chunks(n)?`. Resume a stateless page with `.page(n).after(token)`, jump with `.number(i)` and request an explicit pre-window count with `.with_total()`.

### Upgrading from 0.4.2

**Breaking Prelude change.** Migrate `.rows()`, `.pages(n)` and `.seek_after(cursor, n)` using the [migration table](https://github.com/sylin-org/LinqR/blob/v0.4.3/docs/ROADMAP.md#prelude-migration-for-043). The Rust cursor field is now `next`. Serialized tokens and the wire field `next_cursor` are unchanged.

Update LinqR crates together. Existing `.all()` calls retain their behavior.
Keep a positional result if repeated requests must produce repeated answers.
See the [ordered lookup guide](https://github.com/sylin-org/LinqR/blob/v0.4.3/docs/QUERY.md#ordered-lookups).

## 0.4.2

- Retrieve declared rules with `T::declared_policy()?` and a `T: DeclaredPolicy` bound. Duplicate codes, duplicate predicates and capture failures return `RuleError`. Named structs can explicitly declare an empty policy with `#[linqr(no_policy)]`.
- Bare `#[must]` and `#[should]` use the method name as the rule code. Private predicates need no separate caller, and registrations respect conditional compilation. Derives, `#[rules]` and `q!` can use a renamed dependency or a facade re-export.
- Grouped queries can page by the complete group key even when the input contains repeated observations. Analytic windows preserve row choices and reject ambiguous replay. PostgreSQL checks partition sums after evaluation and preserves exact decimal division.

### Upgrading from 0.4.1

Update LinqR crates together. Import `linqr::prelude::*` or bring `linqr::policy::DeclaredPolicy` into scope. Both legacy `policy()` constructors are deprecated. Use `Policy::<T>::new()` to start empty and `T::declared_policy()?` to load declared checks. Keep explicit codes for rules whose identifiers must survive method renames. See the [domain rules guide](https://github.com/sylin-org/LinqR/blob/v0.4.2/docs/QUERY.md#domain-rules-permit-guards-and-standing-query-routing).

## 0.4.1

- Use `plan.projection_origins()` to find the source schema and field of a forwarded column, including optional nested fields and joined inputs. For computed columns, `visit_projection_sources()` visits the input leaves. Array elements retain their column notes.
- On SQLite, PostgreSQL, MongoDB and JSON document sources, `dataset.locally(max_candidates)` lets a single-relation query finish unsupported operations locally. Queries without a budget keep strict pushdown. Mandatory scopes must run in the store.
- Mark transformed columns with `opaque()` and restore their values with `decode_with()` before local evaluation. `explain()` shows the store prefix and local residual. Run reports distinguish candidates examined from results delivered.

### Upgrading from 0.4.0

Update LinqR crates together. Existing queries need no changes. When you opt into local completion, the budget counts candidates before local filtering. Reading one beyond the cap stops the cursor with `StorageError::Unsupported`. Inspect `error.reason::<linqr_store::CandidateLimit>()` to identify this case. See [bounded local completion](https://github.com/sylin-org/LinqR/blob/v0.4.1/docs/PROVIDERS.md#bounded-local-completion) for a worked example.

## 0.4.0

- SQLite and SQLx reject incomplete unique indexes as evidence for a key. SQLite also checks that keys cannot be null. SQLite history preserves secondary ordering and refuses seeks on repeated keys.
- Managed SQLite, redb and Parquet reads check logical schemas before scanning. Parquet protects files behind external registrations. Use `unregister_named` to detach a registration before changing the underlying dataset.
- Qdrant applies mandatory scopes before ranking and paging, keeps sealed filters out of read errors and retries only eligible reads. MongoDB validates the whole batch before replacement. Both remote replacement helpers can still expose partial writes.
- The review queue checks shard completeness, current grants and delivery identity across revocation and restart. Live tests require explicit disposable service URIs. Provider certification now checks evidence for every capability.

### Upgrading from 0.3.1

The 0.3.2 tag did not reach crates.io. This release includes its API and storage changes.
Update all LinqR crates together. Handle the optional result of `Date::start()` and the
`Result` from Parquet clears. For keyed reads, use `answer.snapshot(source, epoch, revision)`
and retain the selection identity for incremental changes. Export legacy SQLite histories
with their original mapping before rebuilding. See the [migration notes](https://github.com/sylin-org/LinqR/blob/v0.4.0/docs/ROADMAP.md#invariant-hardening)
for schema migration, custom compilers and keyed subscriptions.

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
