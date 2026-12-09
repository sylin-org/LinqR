# Formal Semantic, Canonicalization & Residual Execution Contract

Because `PlanIR` serves as an intermediate representation across heterogeneous storage engines, cryptographic `Permit<T>` tokens, and semantic caches, informal "LINQ-like" intuition is insufficient. This specification defines the exact relational, nullability, canonicalization, conformance, and residual-execution contracts of `PlanIR`.

---

## 1. Relational Algebra Baseline: Bag Semantics & Ordering Determinism

1. **Multiset (Bag) Semantics by Default:**
   - Like SQL and `Iterator`, a `QueryPlan<T>` preserves duplicate projected tuples by default when materialized into sequence containers (`Vec<T>`, `VecDeque<T>`, `QueryStream<T>`).
   - Set deduplication occurs **if and only if** `.distinct()` / `.distinct_by(...)` is present in `PlanIR` OR the destination type advertises `Demand::AllDistinct` (`HashSet<T>`, `BTreeSet<T>`).
2. **Ordering Determinism Contract:**
   - An unordered plan (`sorts.is_empty()`) makes **no row-order guarantee**; providers may return matching records in heap, index, or shard order.
   - A plan with `.order_by(...)` guarantees **total deterministic row order** across providers *only* when the sort specification forms a total order over the set (e.g., ending in a unique key such as `p.id`) and string fields operate under matching collation profiles (§5). Tie-breaking among rows equal on all specified sort keys is unspecified, and `.after(cursor)` keyset pagination statically/dynamically requires a unique trailing tie-breaker key.

---

## 2. Two-Valued Null Logic (2VL) vs. SQL Three-Valued Logic (3VL)

One of the sharpest sources of silent cross-provider bugs is SQL's three-valued `NULL` (`TRUE`, `FALSE`, `UNKNOWN`), where `WHERE nickname != 'admin'` silently **excludes** rows with `nickname IS NULL`.

**`PlanIR` establishes Rust's Two-Valued Boolean Logic (2VL) over `Option<T>` as the authoritative semantic contract:**

| Rust / `PlanIR` Expression (`nick: Option<String>`) | Authoritative 2VL Meaning | Required SQL Provider Lowering | Required MongoDB Lowering |
|---|---|---|---|
| `p.nick.is_none()` / `p.nick == None` | `true` iff `None` | `nick IS NULL` | `{ "nick": null }` (with `$type: 10` / `$exists`) |
| `p.nick.is_some()` / `p.nick != None` | `true` iff `Some(_)` | `nick IS NOT NULL` | `{ "nick": { "$ne": null, "$exists": true } }` |
| `p.nick == Some("vip")` | `true` iff `Some("vip")`, `false` if `None` | `nick = 'vip'` *(standard `=` is safe here because `UNKNOWN` filters out)* | `{ "nick": "vip" }` |
| `p.nick != Some("vip")` *(or `!(p.nick == Some("vip"))`)* | **`true` when `None`** OR `Some(x != "vip")` | **`nick IS DISTINCT FROM 'vip'`** *(or `(nick IS NULL OR nick <> 'vip')`)* | `{ "nick": { "$ne": "vip" } }` |
| Sort order on `Option<T>` | `None` orders **before** `Some(_)` in `Asc` (`NULLS FIRST` in `Asc`, `NULLS LAST` in `Desc`) | `ORDER BY nick ASC NULLS FIRST` / `DESC NULLS LAST` | Native BSON `null` lowest-rank ordering |

> **Why this matters:** Because `!(a == b)` and `a != b` are identical under 2VL—even on nullable columns—boolean MDD reduction and De Morgan negation remain 100% sound without introducing a third truth value into the algebra.

---

## 3. The Four-Stage `PlanIR` Canonicalization Pipeline

Canonical byte equality is required for `blake3` cache keys, subsumption checks, and cryptographic `Permit<T>` verification. Two plans are **canonically equivalent** under `linqr-ir` when they reduce to identical bytes after the four-stage pipeline below:

### Stage 1 — Arithmetic & Operand Orientation
- Commutative arithmetic (`Add`, `Mul`) orders operands by `(node_kind_rank, field_id, canonical_bytes)` so `p.price + 10` and `10 + p.price` intern to the same `ExprId`.
- Comparison operand orientation places fields on the left of literals (`100 <= p.price` $\rightarrow$ `p.price >= 100`) and orders column-to-column comparisons so the lower `FieldId` appears on the LHS (`F(8) < F(7)` $\rightarrow$ `F(7) > F(8)`).

### Stage 2 — Negation Pushdown & Discrete Bound Normalization
- Negations over comparisons fold immediately into their 2VL complement:
  - `!(a == b)` $\rightarrow$ `a != b`, `!(a != b)` $\rightarrow$ `a == b`
  - `!(a < b)` $\rightarrow$ `a >= b`, `!(a <= b)` $\rightarrow$ `a > b`
  - `!(a > b)` $\rightarrow$ `a <= b`, `!(a >= b)` $\rightarrow$ `a < b`
- On discrete integer types (`i8..i128`, `u8..u128`), strict inequalities normalize to inclusive bounds (provided no `MIN`/`MAX` boundary overflow):
  - `x > k` $\rightarrow$ `x >= k + 1` (e.g., `p.price > 99` $\rightarrow$ `p.price >= 100`)
  - `x < k` $\rightarrow$ `x <= k - 1` (e.g., `p.price < 101` $\rightarrow$ `p.price <= 100`)
- `InSet` literal lists are deduplicated and sorted in canonical scalar order; single-element `InSet(f, [v])` collapses to `Cmp(Eq, Field(f), Lit(v))`; empty `InSet` collapses to `ConstBool(false)`.

### Stage 3 — Global Lexicographic MDD Variable Reordering
Concolic closure replay discovers dynamic `Val<T>` comparisons in execution order. To eliminate discovery-order dependence:
1. Collect every boolean field, enum field, and Stage-2-normalized comparison atom referenced in the decision graph.
2. Sort all decision variables under a strict global total order:
   $$\text{VarKey}(v) = (\text{min\_field\_id}(v),\ \text{field\_mask}(v),\ \text{op\_rank}(v),\ \text{rhs\_canonical\_bytes}(v))$$
3. Rebuild and reduce the MDD under $\text{VarKey}$ order (merging contradictory/subsumed intervals on the same `FieldId`, such as `price >= 100 && price >= 200` $\rightarrow$ `price >= 200`, and `price >= 200 && price <= 100` $\rightarrow$ `ConstBool(false)`).

### Stage 4 — Topological Arena Compaction
Emit reachable `ExprNode`s from the canonical MDD in deterministic post-order (`ExprId(0)..ExprId(k)`), pruning all dead intermediate nodes allocated during probing.

---

## 4. Provider Conformance Profiles & Declared Divergences

Differential property testing (`proptest`) verifies each storage adapter against the reference `linqr-ir` 2VL evaluator—not under an illusory claim of "100% universal equivalence across all database engines," but against an explicit **`ConformanceProfile`** declared by each provider:

| Semantic Axis | `linqr-ir` Reference Baseline | Provider Conformance Requirement |
|---|---|---|
| **Nullability** | 2VL `Option<T>` (`None == None` is `true`; `None != Some(x)` is `true`; `None` sorts first in `Asc`) | **Mandatory (`Tier 1`):** Providers MUST emit null-safe equality (`IS DISTINCT FROM`) and explicit `NULLS FIRST/LAST`. |
| **String Collation** | UTF-8 code-point byte order (`Collation::BinaryUtf8`) | **Declared (`Collation` enum):** Providers declare `BinaryUtf8` (e.g., Postgres `C` collation) or `Locale(tag)`. Cross-provider order equivalence tests assert matching collation modes. |
| **Floating-Point (`f32`/`f64`)** | Total order following `f64::total_cmp` or strict finite-only policy (`FloatPolicy::RejectNaN` by default on wire inputs) | **Declared (`FloatSemantics`):** Wire deserializers reject `NaN`/`±Inf` by default (`QueryPolicy::allow_non_finite_floats = false`), eliminating SQL vs IEEE-754 `NaN` mismatches on untrusted queries. |
| **Integer Arithmetic** | Checked `i64` arithmetic (overflow yields evaluation error rather than silent two's-complement wrap) | **Declared:** Postgres `BIGINT` errors on overflow (matching checked semantics); SQLite/Mongo adapters document width bounds. |
| **Provider Extensions (`ExprNode::Ext`)** | Opaque namespaced operator (`namespace: "weaviate"`, `op: "near_vector"`, `version: 1`) | **Opt-In Non-Portable:** `Ext` nodes require explicit provider namespace match in `CapabilityProfile` and are never eligible for silent cross-provider equivalence claims. |

---

## 5. Residual Execution Budget & Security Contract

Whenever a provider cannot push down 100% of a `QueryPlan<T>`:

1. **`PushdownMode::Strict` is the Mandatory Default for I/O Providers:**
   Remote adapters (`linqr-postgres`, `linqr-mongo`, `linqr-weaviate`, HTTP/gRPC clients) MUST reject any plan producing a non-empty `ResidualPlan` unless the caller explicitly configures `.allow_residual(budget)`.
2. **Resource Caps (`ResidualBudget`):**
   ```rust
   pub struct ResidualBudget {
       pub max_scanned_rows: usize,        // e.g., 10_000
       pub max_transferred_bytes: usize,   // e.g., 8 * 1024 * 1024 (8 MiB)
       pub timeout: core::time::Duration,  // e.g., 2s
   }
   ```
   Exceeding any budget threshold aborts the cursor immediately with `Err(ProviderError::ResidualBudgetExceeded)`—preventing unbounded memory growth or silent table scans.
3. **Correctness Invariant (Deferred Windowing & Aggregation):**
   When `ResidualPlan` contains a filter predicate, `PushedPlan` **must strip `skip`, `take`, and `aggs`**, applying them strictly in `linqr-ir` *after* residual filtering (pushing only `PushedPlan` filters and compatible sort prefixes).
4. **Zero-Trust Column Boundary:**
   If `ResidualPlan` references a field excluded by an active cryptographic `Permit<T>` projection mask (or marked `#[linq(internal)]` across an untrusted boundary), the planner MUST reject the query with `Err(SecurityError::UnauthorizedResidualField)` rather than fetching unauthorized columns into client/edge memory to filter them locally.
