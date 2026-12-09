# VISION.md — The Universal Set-Intent Substrate

> *"The cost of generating complexity has collapsed. The cost of understanding it has not."*

---

## 1. The Thesis: Attention Conservation in the Agentic Era

AI coding agents and modern tooling have driven the cost of generating eighty lines of data-access boilerplate close to zero—yet the cost of reading, verifying, diffing, securing, and maintaining those lines has never left.

Much of the software industry is currently reasoning backward from cheap code generation, assuming that high-level abstractions matter *less* when an agent can emit ORM builders, filter DTOs, cursor glue, and SQL/BSON translations on demand. The reality of maintaining production systems proves the exact opposite: **abstractions become *more* valuable when both human engineers and AI agents must repeatedly reason over the artifacts being generated.**

Boilerplate is **recurring cognitive debt**, even when its initial creation is free. Every low-entropy line of mechanism—conditional query-builder branches, manual row hydration, bespoke REST filter parsers, hand-rolled cache keys—competes directly with business invariants inside human working memory and transformer context windows alike.

Rust amplifies both sides of this equation. Agents and teams are adopting Rust rapidly because `rustc` acts as an uncompromising deterministic verifier: when domain rules are encoded in Rust types, whole categories of memory, nullability, and state bugs vanish before runtime. Yet Rust's current data ecosystem routinely squanders that advantage on mechanism noise, forcing developers and agents to translate one mental model—set operations over domain entities—across incompatible dialects (`Iterator`, `futures::Stream`, nested generic ORM builders, and provider-locked query strings).

**LinqR exists to collapse that mechanism tax.** Its goal is to compress set-heavy business logic back toward pure domain signal, turning Rust's type checker into a domain ally rather than a builder obstacle course.

---

## 2. The Ecosystem Pivot: From Rust Library to "LLVM for Data Intent"

While LinqR begins with hyper-terse, idiomatic Rust ergonomics, its most strategically enduring artifact may ultimately be neither the Rust fluent surface nor the concolic closure tracer—it is **`PlanIR`**, the intermediate representation underneath them.

Just as LLVM decoupled programming-language frontends from CPU instruction sets through a well-defined intermediate representation, LinqR decouples **set-intent producers** from **storage and execution backends**:

```text
  LLVM (Computation Intent)                LinqR (Set & Data Intent)
  ─────────────────────────                ─────────────────────────
  C · C++ · Rust · Swift                   Rust Closures · JSON · MCP Agents · URLs
            │                                                │
            ▼                                                ▼
         LLVM IR                                          PlanIR
  (Typed SSA Intermediate Rep)             (Typed Algebraic Set-Intent Rep + Contract)
            │                                                │
            ▼                                                ▼
  x86_64 · ARM64 · RISC-V · WASM           SQL · Document · Vector · Arrow · Edge · RAM
```

Without a shared set-intent IR, $M$ query surfaces (native Rust code, REST querystrings, saved dashboard views, MCP agent tools, live event routers) multiplied by $N$ storage engines (Postgres, MongoDB, Weaviate, Redis, Parquet, in-memory slices) require $M \times N$ bespoke integrations and security audits.

With `PlanIR` and a formal `CapabilityProfile` contract, the problem reduces to $M + N$:
- **For Storage & Database Vendors:** Implementing a single `PlanIR` adapter—declaring supported operators, sort/join capabilities, and conformance bounds—immediately unlocks native Rust query ergonomics, application frameworks (such as a Rust-native Koan), wire-protocol filtering, cryptographic capability permits, and structured AI agent interfaces, without ever touching procedural macros or closure internals.
- **For Application Architects:** Domain queries become portable, inspectable values that travel cleanly across unit-test memory, transactional databases, analytical columnar files, and network trust boundaries.

---

## 3. Three Independently Valuable Layers of Innovation

A resilient architecture never stakes its survival on a single clever trick. LinqR deliberately separates its design into three distinct innovations, **each of which delivers standalone engineering value even without the others**:

| Architectural Layer | Core Innovation | Standalone Value Delivered |
|---|---|---|
| **1. Semantic Compression** | Unadorned Rust expressions (`.query(\|p\| ...)`, composite `.order_by()`, `Copy` `Val<T>` projections) captured into `PlanIR`. | **Cognitive economy** for humans and agents: fewer tokens, fewer hallucinated builder APIs, and higher domain-signal density. *(If an exotic closure ever exceeds concolic tracing limits, thin macro or builder frontends target the exact same `PlanIR` without breaking downstream layers.)* |
| **2. Destination-Directed Demand** | Left-hand return types (`Vec<T>`, `Option<T>`, `ExactOne<T>`, `HashMap<K,V>`, `usize`, `bool`, `QueryStream<T>`) drive planner `Demand` via `IntoFuture` and RFC 2451 `From`. | **Execution tailored to actual information requested**: eliminates terminal-verb clutter while automatically pushing `LIMIT 1`, `COUNT(*)`, `EXISTS`, direct map insertion, or streaming backpressure into the execution plan. |
| **3. Universal Set-Intent IR (`PlanIR`)** | `#![no_std]`-compatible, flat-arena, canonically normalized, policy-validated relational representation. | **Producer/consumer interoperability**: powers $O(1)` AST inspection, tenant middleware rewriting, wire codecs, cryptographic `Permit<T>` attenuation, Zero-DB CI pushdown audits, and polyglot federation. |

---

## 4. Engineering Candor: What LinqR Guarantees—and What It Refuses to Fake

Ambitious infrastructure earns trust through precise boundaries rather than magical claims:

1. **Algebra Membership vs. Runtime Capability:** Rust type-checking against `T::Proxy` guarantees at compile time that queried fields exist on the schema and operations belong to `LinqR`'s set algebra (rejecting arbitrary untranslatable host functions). It does *not* magically prove closure purity against interior mutability/RNG (enforced via a runtime Determinism Canary) nor guarantee that every target storage engine supports every algebraic operator (verified offline via `PlanObserver` in CI or returned as a typed `Result<_, PushdownError>` at runtime).
2. **Portable Query Expressions, Explicit Rust Effects:** LinqR aspires to **zero query-expression rewrites** when moving domain logic across memory, relational, document, or columnar providers—not "zero schema metadata" (`#[derive(Queryable)]` defines the contract) and not hiding synchronous vs. asynchronous I/O or fallibility boundaries (`.into()` vs. `.await?` and `Result` remain intentionally explicit).
3. **Strict Pushdown by Default, Budgeted Residuals by Opt-In:** Silently falling back to client-side filtering on a 50-million-row remote table is an operational catastrophe. Remote providers enforce **`Strict` pushdown by default**; hybrid local evaluation requires explicit opt-in under a hard `ResidualBudget` (`max_scanned_rows`, `max_transferred_bytes`, `timeout`) and column-authorization masks.
4. **Formal Conformance Profiles Over Naïve "100% Equivalence":** Databases diverge on three-valued `NULL` logic, string collations, integer overflow, and `NaN` ordering. `PlanIR` defines an authoritative **two-valued Rust baseline** (requiring null-safe `IS DISTINCT FROM` SQL lowering) paired with explicit **Provider Conformance Profiles** continuously audited through differential property testing.
5. **Defined Canonicalization Contract:** Canonical `PlanIR` hashing and `Permit<T>` signing rely on a strict normalization pipeline—theory-atom normalization plus global lexicographic MDD variable reordering—under explicit bag, ordering, and nullability rules, with versioned namespaces for provider-specific extensions.

---

## 5. The Progression Ladder

What began as a straightforward question—*"Can Rust have ergonomic LINQ?"*—uncovers a deeper hierarchy of abstractions, each unlocking the next:

1. **LINQ for Rust** — Declarative set operations without stringly-typed queries.
2. **Native Collection Interoperability** — One mental model across slices, `Vec<T>`, channels, and databases.
3. **Hyper-Terse, Hyper-Semantic Syntax** — Unadorned closures and tuple composition that conserve human and agent attention.
4. **Destination-Directed Execution** — Return types that shape query planning and materialization automatically.
5. **Universal Set-Intent Representation (`PlanIR`)** — First-class, inspectable, serializable, policy-governed query values.
6. **Storage-Provider Ecosystem Contract** — A stable IR target uniting frontends, frameworks, agents, and database vendors.

**Long-Term Vision:** *The Universal Set-Intent Substrate.*
**Immediate Engineering Mandate:** *Prove initial feasibility on stable Rust with ruthless empirical rigor.*
