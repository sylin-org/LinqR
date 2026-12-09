# Wire Serialization, Two-Stage Schema Binding & Cryptographic Query Permits

---

## 1. Why `LinqR` Queries Serialize Safely (Unlike .NET `Expression` Trees)

In .NET, serializing `System.Linq.Expressions` across processes has historically suffered from brittle assembly coupling and remote-code-execution (RCE) vulnerabilities because C# expression trees embed live `System.Reflection.MethodInfo` and `Type` handles.

`LinqR`'s Concolic MDD frontend strips away closures at query-construction time, leaving a **pure algebraic `PlanIR`** containing only field identifiers, closed `ExprNode` enum tags, and concrete `Scalar` values. Zero function pointers, trait objects, or reflection handles ever enter `PlanIR`.

---

## 2. One `PlanIR`, Four Wire Codecs (`linqr-wire`)

### A. Structured JSON (`to_json` / `from_json`)
Human-inspectable, tagged AST format tailored for REST POST payloads, WASM frontends, persisted dashboard views, and MCP / AI agent tool calls:

```json
{
  "v": 1,
  "filter": {
    "and": [
      { "eq": ["available", true] },
      { "in": ["tier", ["Clearance", "Vip"]] },
      { "ge": [{ "sub": ["price", "discount"] }, 400] }
    ]
  },
  "sort": [["category", "asc"], ["price", "desc"]],
  "take": 25
}
```

### B. Lossless Binary BSON (`to_bson` / `from_bson`)
JSON lacks native types for `Uuid`, `DateTime`, `Decimal128`, and full-precision `i64`. BSON preserves binary `Subtype::Uuid`, UTC `DateTime`, `Decimal128`, and 64-bit integers losslessly without string parsing, and supports direct storage as saved rule documents inside MongoDB or Postgres `BYTEA`/`JSONB`.

### C. Compact URL Querystring (`to_query_string` / `from_query_string`)
A concise, deterministic grammar for HTTP `GET` endpoints that compiles into the **exact same `RawPlan`** as JSON and BSON:

```text
?filter=available and tier in ('Clearance','Vip') and (price - discount) >= 400&sort=category,-price&take=25
```

### D. `#![no_std]` Canonical Binary (`to_bytes` / `from_bytes`)
Compact varint/postcard encoding (~30–60 bytes per query) designed for bare-metal edge telemetry pushdown, deterministic `blake3` cache keys, and cryptographic `Permit<T>` signing.

---

## 3. Hardening Untrusted Deserialization: The Two-Stage Pipeline

Accepting an expression tree over HTTP or from an LLM agent turns query parsing into a security boundary. `linqr-wire` enforces safety by construction through a strict two-stage pipeline:

```text
Wire Bytes (JSON / BSON / URL / Binary)
   │
   ▼  Stage 1: Structural Parser + `QueryPolicy` Gate (No Schema Access Yet)
`RawPlan`  ──► Rejects if depth > max_depth, nodes > max_nodes, disallowed op, or take > max_take
   │
   ▼  Stage 2: Generated `T::SCHEMA` Binder
`QueryPlan<T>` ──► Rejects unknown fields, rejects `#[linq(internal)]` / `#[linq(skip)]`,
                   coerces JSON strings ("550e8400-...") into typed `Scalar::Uuid` / `DateTime` / `Decimal`
```

### `QueryPolicy` Defaults (`QueryPolicy::PUBLIC_DEFAULT`)
- `max_depth: 6` (prevents stack/recursion exhaustion and deeply nested boolean bombs).
- `max_nodes: 32` (caps total predicate and arithmetic complexity).
- `max_sort_keys: 4` (prevents multi-column unindexed sort DoS).
- `max_take: 100` (clamps or rejects unbounded page requests).
- `allow_internal_fields: false` (blocks external callers from filtering or probing `#[linq(internal)]` fields like `tenant_id` or `cost_basis`).
- `allowed_str_ops: PrefixOnly` (permits index-friendly `.starts_with()` while disabling leading-wildcard `.contains()` scans unless explicitly enabled).

---

## 4. Server-Side Security Envelopes & Cryptographic Query Macaroons (`Permit<T>`)

### A. Algebraic Security Envelope Merging
When combining a server-side authorization scope with a deserialized client query, `server_scope.merge(client_query)` joins their roots under `ExprNode::And`:

```rust
let client = QueryPlan::<Product>::from_query_string(req.query(), &QueryPolicy::PUBLIC_DEFAULT)?;

// Resulting filter is strictly `(tenant_id == auth.tenant && !deleted) AND (client_filter)`.
// Even if client_filter is `true` or `A OR B`, parentheses/arena structure make tenant escape impossible.
let rows: Vec<ProductCard> = db.products
    .query(|p| p.tenant_id == auth.tenant_id && !p.deleted)
    .merge(client)
    .await?;
```

### B. Signed Query Macaroons (`Permit<T>`)
Because canonical MDD reduction + sorted `FieldId` normalization produce a **unique byte sequence for logically equivalent predicates**, a `QueryPlan<T>` paired with an allowed column `projection_mask` and expiration timestamp forms a zero-trust **data capability token**:

1. **Minting:** An authorization service signs `(canonical_plan_bytes, allowed_projection_mask, expires_at)` using Ed25519 or chained HMAC-SHA256 (`Permit<Document>`).
2. **Offline Attenuation:** An orchestrator or service delegates the `Permit<Document>` to a sub-agent or edge worker after narrowing it offline (`permit.attenuate(|d| d.project_id == current_project)`) via chained HMAC—requiring zero round-trips to a central auth server.
3. **Storage Enforcement:** `store.documents.with_permit(&permit)` verifies the signature chain, asserts `requested_projection_mask & !permit.allowed_projection_mask == 0`, and algebraically `AND`s every attenuation layer into the executed `PlanIR`.
