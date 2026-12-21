# 0056. Reusable boundary handles, streaming federated seams, pure-Rust Parquet, and exact vector search

Date: 2026-12-17
Status: Accepted
Refines: 0008, 0013, 0035, 0043, 0048, and 0055

## Context

Following Epic 0055 (`0.2.0-rc.2`), four architectural opportunities and one pre-`1.0` hardening pass remain across the core, storage, and adapter tiers:

1. **Derived boundary handles consume themselves by value.** A base `Table` (`Dataset<'a, D, T, Base>`) or `Vec<T>` can be queried repeatedly (`table.query(..)`, `table.count()`) because `LinqSource` is implemented on `&Dataset` and `&Vec<T>`, causing Rust's method-call `.` operator to auto-borrow the handle. By contrast, `Scoped<S>`, `ScopedDataset<'a, D, T>`, and `Restricted<'g, S>` (`permit` / `guarded`) implement `LinqSource` by value, forcing callers to write `(&tenant).query(..)` or `tenant.clone().query(..)` to ask a derived boundary handle more than once.
2. **`.seam()` federated joins execute eagerly and lack semi-joins and streaming cursors.** Epic 0055 introduced `.seam()` and `.seam_async()` for explicit cross-source inner and left joins with column pruning and batched single-key `IN (...)` pushdown. Federated pipelines still need cross-source relationship filters (`.has`, `.lacks`, `.with`, `.without`, `.having`), pull-based `Rows` / `Pages` streaming cursors (`RowSource` / `SyncRowSource`) that do not materialize an entire unwindowed left relation when no post-join sort or group is present, composite equijoin pushdown, and `Query::seam_async()`.
3. **Analytical columnar storage has no native adapter.** Querying Apache Arrow `RecordBatch`es and Apache Parquet files with the same two-valued predicates, checked arithmetic, declaration-ordered enums, composite keys, and `.seam()` joins requires a pure-Rust columnar adapter (`linqr-parquet`) without introducing C/C++ build dependencies.
4. **Vector similarity ranking lacks a portable semantic contract.** Applications combining multi-tenant relational filters with top-$k$ embedding retrieval risk either post-filtering ANN candidates (dropping valid tenant matches) or drifting on zero-norm / non-finite float behavior across memory and PostgreSQL `pgvector`.
5. **Pre-`1.0` surface stability.** Public error and wire enums need consistent `#[non_exhaustive]` coverage and clean internal trait boundaries across all publishable crates.

## Decision

### 1. Auto-borrowed reusable `Scoped`, `ScopedDataset`, and `Restricted` handles

- Align derived handles over reusable sources with `Table` and `Vec`: implement `LinqSource` and `JoinStart` on `&Scoped<S>` (for `S: Clone`), `&Dataset<'a, D, T, Sealed>` (`ScopedDataset`), and `&Restricted<'g, S>` (for `S: Clone`), rather than by value on those reusable handles.
- One-shot owned collection handles (`Scoped<Owned<C>>` and `Restricted<'g, Owned<C>>` / `Restricted<'g, Scoped<Owned<C>>>`) retain by-value `LinqSource` implementations because executing them moves owned elements out of `C`.
- Implement `JoinInput` for both `Handle` and `&Handle` where ergonomic so derived handles work both as reusable `.` receivers (`tenant.query(..)`, `tenant.has(..)`, `tenant.seam()`) and as inline join arguments (`orders.inner_join(lines.scoped(..), ..)`), while keeping mandatory row scopes sealed ahead of stage 0 in every terminal, cursor, relationship filter, and federated seam.

### 2. `.seam()` Phase 2: relationship filters, chunked `Rows` streaming, and composite key pushdown

- Implement `RelationshipBackend` on `SeamSyncBackend` and `SeamAsyncBackend` so `.has`, `.lacks`, `.with`, `.without`, and `.having` work across heterogeneous `.seam()` / `.seam_async()` sources, probing the right branch with distinct batched `IN (...)` key queries projecting only columns needed by the relationship predicate.
- Implement `RowSource` and `SyncRowSource` on `JoinedSource<SeamSyncBackend, Shape>` and `JoinedSource<SeamAsyncBackend, Shape>`. When the post-join plan contains no `Sort` or `Group` stage, stream left rows in chunks of `SEAM_IN_BATCH` (512) and batch-probe the right source per chunk so early-stopping consumers (`take(k)`, `rows().pull(n)`) run in bounded memory.
- Extend equijoin pushdown to push `IN (...)` filters for multi-column composite equijoins when the right branch has no pre-join window, and add `Query::seam_async()` to match `Query::seam()`.

### 3. Pure-Rust columnar adapter: `adapters/linqr-parquet`

- Add publishable crate `linqr-parquet` built on pure-Rust `arrow` and `parquet` (`unsafe_code = "forbid"`), implementing `linqr_store::SyncDriver` (`ParquetStore::in_memory()`, `ParquetStore::open_dir(path)`, plus registration of external `.parquet` files and Arrow `RecordBatch`es).
- **Column pruning:** Read only leaf columns demanded by the lowered `PhysicalTemplate` via Parquet `ProjectionMask`.
- **Sound row-group pruning:** Evaluate infallible stage-0 and mandatory-scope comparison, `InSet`, and null-check predicates against Parquet row-group min/max/null statistics to skip non-matching row groups. Never skip a row group using a fallible predicate (`can_error`), preserving observable arithmetic/domain errors.
- Certify `linqr-parquet` with `linqr_conformance::certify` and include it in `.seam()` cross-engine tests.

### 4. Exact `Vector<const N: usize>` column type and PostgreSQL `pgvector`

- Introduce `Vector<const N: usize>` (`[f32; N]`, `1 <= N <= u16::MAX as usize`) in `core/linqr` with `ColType::Vector(u16)` and `Scalar::Vector(Arc<[f32]>)` (zero external dependencies in `linqr` and `linqr-store`).
- Every coordinate must be finite (`-0.0` normalized to `0.0`; `NaN` and `±Inf` rejected with `EvalError::NonFiniteFloat`).
- Provide three exact distance operators in both unadorned closures and `q!`, returning `f64` (or `Option<f64>` on `Option<Vector<N>>`):
  - `l2_distance(target)`: Euclidean distance $\sqrt{\sum_i (a_i - b_i)^2}$ (`pgvector` `<->`).
  - `cosine_distance(target)`: $1 - \frac{a \cdot b}{\|a\|\,\|b\|}$, returning `EvalError::NonFiniteFloat` when either vector has zero norm (`pgvector` `<=>`).
  - `inner_product(target)`: $\sum_i a_i b_i$ (`pgvector` `- (col <#> $1)`, with `ORDER BY (col <#> $1) ASC` optimization for descending inner-product top-$k$ queries).
- Pre-filtering (`Scoped` and `.query(..)` stages before `.order_by(..).take(k)` / `.bottom(k, ..)` / `.top(k, ..)`) is preserved strictly in stage order.
- Add `ConformanceCapability::VectorDistance` to `linqr-conformance`, support `Vector<N>` natively in `Vec`, `linqr-sqlite` (packed little-endian `f32` blob + UDFs), `linqr-jsondoc`, `linqr-parquet` (`FixedSizeList<Float32>`), and `linqr-sqlx` PostgreSQL (`feature = "pgvector"` with `vector(N)` DDL, `verify()` catalog check, and `IndexAdvisor` HNSW recommendations), and refuse unsupported vector storage cleanly in `linqr-mongodb`.

### 5. Pre-`1.0` surface hardening

- Mark extensible public error and response enums `#[non_exhaustive]`, ensure internal helper traits are `#[doc(hidden)]`, sync `README.md` and `docs/` with `linqr-doc-tests`, and verify standalone packaging across all 14 publishable crates.

## Consequences

- Derived `Scoped`, `Permitted`, and `Restricted` handles behave identically to `Table` and `Vec` handles: callers reuse `tenant.query(..)` directly while inline one-liners `table.scoped(..).query(..).await?` continue to compile and run unchanged.
- `.seam()` supports the full LinqR relational surface (inner, left, semi, and anti-joins, eager terminals, and bounded-memory `Rows` / `Pages` streaming).
- LinqR gains a certified pure-Rust columnar Arrow/Parquet adapter and compile-time dimension-checked vector similarity search across memory, SQLite, JSON documents, Parquet, and PostgreSQL `pgvector` without adding a single dependency to `linqr` or `linqr-store`.
