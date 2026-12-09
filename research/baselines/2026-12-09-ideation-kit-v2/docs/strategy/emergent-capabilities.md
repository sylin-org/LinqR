# Strategic Multipliers: Emergent Capabilities Unlocked by `PlanIR`

Once a **`#![no_std]`-capable, canonically normalized, arena-allocated, serializable set-intent IR (`PlanIR`)** exists underneath Rust domain types, five high-leverage capabilities emerge across testing, caching, security, streaming, and analytics.

---

## 1. Algebraic Solver Powers: Contradiction Short-Circuiting, Subsumption Caching & Fixture Synthesis

Because the Four-Stage Canonicalizer (`docs/architecture/semantic-contract.md` §3) normalizes theory atoms and orders MDD variables deterministically, every `QueryPlan<T>` is an inspectable constraint formula:

- **Zero-I/O Contradiction Short-Circuiting:**
  When composed middleware, feature flags, and client filters create a contradiction (e.g., `p.price >= 500` combined with `p.price <= 200`, or disjoint `Tier` predicates), canonical reduction collapses the filter root to `ExprNode::ConstBool(false)` in nanoseconds—returning an empty result without touching a connection pool.
- **Semantic Cache Subsumption (`Q_new ⊆ Q_cached`):**
  When an edge worker or WASM client holds a complete, untruncated result set for `p.available && p.category == "GPU"` (`Q_cached`), and a subsequent query requests `p.available && p.category == "GPU" && p.price <= 800` (`Q_new`) under matching collation/conformance rules, `LinqR` proves `Q_new ∧ ¬Q_cached == false` and serves the exact subset from RAM in sub-microsecond time.
- **Inverse Test-Fixture Synthesis (`plan.synthesize(n)`):**
  Walking satisfying paths of the canonical MDD backward lets `LinqR` synthesize valid Rust structs `T` satisfying complex business predicates—plus single-clause boundary counter-examples mutated by 1 unit—cutting brittle mock-builder boilerplate in unit tests.

---

## 2. "Zero-DB" CI Pushdown Audits & Workload-Driven Index Synthesis

Because executing a `LinqR` query against an in-memory `Vec<T>` constructs the **exact same `PlanIR`** (tagged with `#[track_caller]` location metadata) as running against Postgres or MongoDB:

1. **Millisecond Offline Pushdown Verification:**
   Registering a `PlanObserver` during `cargo test` validates every `PlanIR` constructed across unit tests against `PostgresProfile::STRICT` or `MongoProfile::STRICT`—failing CI in milliseconds with exact `file:line` diagnostics whenever a code path introduces an operator or residual scan that violates production pushdown rules, with **zero Docker containers required**.
2. **Automated Minimal Composite Index Synthesis:**
   Aggregating `(equality_fields, sort_fields, range_fields, projected_fields)` across all observed `PlanIR`s lets `LinqR` compute a minimal covering set of ESR (Equality, Sort, Range) composite indexes and flag unindexed high-cardinality sorts during code review.

---

## 3. Continuous Differential Queries (`LiveSet<T>`) & Stream Percolation

Because `PlanIR` evaluates identically against storage engines and single records (`plan.matches(&record)`):

- **Inverted Stream Percolation:** Persisted alert rules and subscriptions deserialize from BSON/JSON into `QueryPlan<Event>` instances indexed by `field_mask` and interval trees, routing incoming Kafka/WebSocket/channel events in microseconds.
- **Differential `LiveSet<T>` Materialization:** Changing the destination type from `Vec<Ticket>` to `LiveSet<Ticket>` attaches to Postgres logical replication, MongoDB Change Streams, or repository write hooks—evaluating `plan` over `(before, after)` pairs to emit exact `SetDelta::{Entered, Updated, Exited, Reordered}` events for local-first sync.

---

## 4. Zero-Copy OLAP Bridge (Arrow / Parquet SIMD) & `#![no_std]` Edge Pushdown

- **Late-Materialization Arrow & Parquet Provider:**
  Running a domain query against an Apache Arrow `RecordBatch` or Parquet file uses `plan.mask` to read **only** referenced columns, evaluates predicates via vectorized Arrow SIMD bitmasks, and hydrates Rust structs strictly for the surviving rows.
- **Hardware-Source Telemetry Filtering (`#![no_std]`):**
  Because `linqr-ir` depends only on `core` + `alloc`, control planes can serialize a diagnostic filter into ~45 bytes of canonical binary `PlanIR` and push it to edge/embedded nodes—filtering high-rate telemetry at the hardware source before bytes hit the network.

---

## 5. Structured, Conformance-Checked AI Agent & MCP Interfaces

Instead of exposing raw SQL to LLMs or maintaining dozens of narrow tool endpoints:
1. `Product::SCHEMA.to_json_schema(&QueryPolicy::AGENT_DEFAULT)` exports allowed public fields, enum variants, operators, and sort capabilities automatically.
2. Agents submit structured JSON `RawPlan` queries to a single generic query tool.
3. `SchemaBinder` validates `#[linq(internal)]` boundaries, complexity budgets, and scalar types in microseconds, intersects the query with a signed `Permit<Product>`, and executes under `PushdownMode::Strict`.
