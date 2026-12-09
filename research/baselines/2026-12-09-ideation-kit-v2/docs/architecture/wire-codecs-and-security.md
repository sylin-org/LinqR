# Wire Serialization, Two-Stage Schema Binding & Cryptographic Query Permits

---

## 1. Pure Algebraic Serialization (Avoiding .NET's Reflection RCE Trap)

In .NET, serializing `System.Linq.Expressions` across processes is brittle and hazardous because C# expression trees embed live `System.Reflection.MethodInfo` and `Type` handles.

`LinqR` strips closures away at construction time, producing a **pure algebraic `PlanIR`** containing only field identifiers, closed `ExprNode` enum tags, and concrete `Scalar` values—never function pointers, trait objects, or reflection handles.

---

## 2. One `PlanIR`, Four Wire Codecs (`linqr-wire`)

1. **Structured JSON (`to_json` / `from_json`):** Human-readable tagged AST format suited for REST POST payloads, WASM frontends, persisted dashboard views, and MCP / AI agent tool calls.
2. **Lossless Binary BSON (`to_bson` / `from_bson`):** Preserves `Uuid`, `DateTime`, `Decimal128`, and 64-bit integer widths without lossy string conversion; storable directly inside MongoDB or Postgres `BYTEA`/`JSONB`.
3. **Compact URL Querystring (`to_query_string` / `from_query_string`):** Concise grammar (`?filter=available and tier in ('Clearance','Vip') and (price - discount) >= 400&sort=category,-price&take=25`) lowering to the exact same `RawPlan`.
4. **`#![no_std]` Canonical Binary (`to_bytes` / `from_bytes`):** Compact varint/postcard encoding (~30–60 bytes) emitted **strictly after the Four-Stage Canonicalization Pipeline** (`docs/architecture/semantic-contract.md` §3) for edge hardware pushdown, `blake3` cache keys, and cryptographic `Permit<T>` signing.

---

## 3. Hardening Untrusted Deserialization: The Two-Stage Pipeline

External bytes never deserialize directly into an executable `QueryPlan<T>`:

```text
Wire Bytes (JSON / BSON / URL / Binary)
   │
   ▼  Stage 1: Structural Parser + `QueryPolicy` Gate (No Schema Access Yet)
`RawPlan`  ──► Rejects if depth > max_depth, nodes > max_nodes, non-finite float,
               disallowed operator, or take > max_take
   │
   ▼  Stage 2: Generated `T::SCHEMA` Binder + Four-Stage Canonicalizer
`QueryPlan<T>` ──► Rejects unknown fields, rejects `#[linq(internal)]` / `#[linq(skip)]`,
                   coerces JSON strings ("550e8400-...") into typed `Scalar::Uuid` / `DateTime`,
                   and normalizes into canonical `PlanIR`
```

### `QueryPolicy::PUBLIC_DEFAULT` Guardrails
- `max_depth: 6` & `max_nodes: 32` (defeats deeply nested AST / boolean-bomb DoS payloads).
- `max_sort_keys: 4` & `max_take: 100` (prevents unbounded pagination and multi-sort memory spikes).
- `allow_internal_fields: false` (blocks external probing of `#[linq(internal)]` columns such as `tenant_id`).
- `allow_non_finite_floats: false` (rejects `NaN` / `±Inf` at the boundary so IEEE-754 vs SQL `NaN` ordering divergences cannot be exploited).
- `allowed_str_ops: PrefixOnly` (permits indexable `.starts_with()` while blocking unanchored `.contains()` substring scans unless explicitly enabled).

---

## 4. Security Envelopes & Cryptographic Query Macaroons (`Permit<T>`)

### A. Algebraic Security Envelope Merging
`server_scope.merge(client_query)` joins both predicates under a root `ExprNode::And`:

```rust
let client = QueryPlan::<Product>::from_query_string(req.query(), &QueryPolicy::PUBLIC_DEFAULT)?;

// Effective predicate is strictly `(tenant_id == auth.tenant && !deleted) AND (client_filter)`.
// No client `OR true` clause can escape the outer conjunction.
let rows: Vec<ProductCard> = db.products
    .query(|p| p.tenant_id == auth.tenant_id && !p.deleted)
    .merge(client)
    .await?;
```

### B. Signed Query Macaroons (`Permit<T>`)
Because the Four-Stage Canonicalizer (`semantic-contract.md` §3) guarantees identical canonical bytes for logically equivalent predicates:
1. **Minting:** An authority signs `(canonical_plan_bytes, allowed_projection_mask, expires_at)` via Ed25519 or HMAC-SHA256 (`Permit<Document>`).
2. **Offline Attenuation:** Services or orchestrators narrow permits offline (`permit.attenuate(|d| d.project_id == proj)`) via chained HMAC without contacting a central auth server.
3. **Storage & Residual Enforcement:** `store.documents.with_permit(&permit)` verifies the cryptographic chain, asserts `requested_projection_mask & !permit.allowed_projection_mask == 0`, rejects any `ResidualPlan` referencing unpermitted columns, and `AND`s every attenuation layer into the executed `PlanIR`.
