# LinqR — The Universal Set-Intent Substrate

> The cost of generating complexity has collapsed. The cost of understanding it has not.

**Long-term vision; immediate scope: initial feasibility.** Adapted from the [original v2 vision manifesto](research/baselines/2026-12-09-ideation-kit-v2/VISION.md), preserved unmodified in the research baseline.

## 1. Attention conservation in the agentic era

Cheap code generation does not make code cheap to read, verify, secure, diff or maintain. Boilerplate is recurring cognitive debt. Low-entropy mechanism tokens compete with domain invariants for attention, whether the reader is a person or an AI agent.

LinqR aims to reduce that tax by representing data intent in native Rust syntax and supplying disciplined abstractions for query composition, execution and interoperability. Rust's compiler is an ally: use it to enforce domain types and safe boundaries, not force developers to reason over incidental generic machinery. We will measure cognitive economy rather than assume that shorter source is easier to understand.

## 2. The ecosystem opportunity: an LLVM-like contract for data intent

A query representation can be useful independently of its originating language or storage engine. The candidate PlanIR separates query frontends from provider execution, with a semantic contract, capability negotiation and explicit trust boundaries.

```text
   Rust closures       JSON / URL         MCP tools
          \                 |                 /
            +---------------+---------------+
                            |
                     Validated PlanIR
                  Typed set-intent contract
                            |
           +----------------+----------------+
           |                |                |
      SQL engines     Document/KV      Arrow / memory
```

A shared IR could reduce the integration surface from M-by-N frontend/backend translations toward M+N adapters for the common supported algebra. It does not remove per-provider conformance, schema mapping, security or extension work. The LLVM comparison is a design analogy, not a claim that LinqR is the first query IR or will achieve equivalent adoption. Study and reuse existing standards and engines when justified.

## 3. Three independently valuable innovations

| Layer | Candidate | Standalone value |
| --- | --- | --- |
| Semantic compression | Idiomatic closures/proxies, explicit fallback frontends | Domain signal, fewer incidental tokens, native collection interoperability |
| Destination-directed demand | From/Into and IntoFuture; typed terminal demand | Request the information needed, not needless rows or object hydration |
| Universal set-intent IR | Typed, inspectable, versioned logical plans and conformance profiles | Provider independence, policy validation, reuse, potential transport and analysis |

None requires the others to succeed. Explicit capture can target the same IR if concolic tracing is unsuitable. Native local query bridges can be useful without remote providers. The IR should not depend on Rust closure internals.

## 4. Engineering candor

- Type-checking against a proxy helps validate field and operation types; arbitrary Rust host code can still type-check. A replay canary may reject some nondeterminism but cannot prove purity or translation soundness.
- Aim for unchanged query intent across compatible sources; preserve ownership, failure and asynchronous effect boundaries. No universal zero-rewrite promise.
- Strict remote pushdown is the default; explicitly authorized residual work must be bounded by rows, bytes and time and preserve operator order and security scope.
- Conformance is defined relative to a versioned semantic contract and provider profile. Differential tests establish evidence, not absolute equivalence.
- Canonical bytes, cryptographic permits, portable wire formats and no_std support are proposed capabilities, not shipped guarantees. Keep the IR contract independent of any particular capture algorithm or in-memory arena layout.

## 5. Progression

LINQ for Rust → native interoperability → hyper-terse, hyper-semantic syntax → destination-directed demand → universal set-intent representation → storage-provider ecosystem contract.

**One query. Any compatible provider. Maximum domain signal, minimal scaffolding.**

Read the [initial feasibility charter](docs/initial-feasibility.md), [semantic contract](docs/architecture/semantic-contract.md), and [agent mandate](AGENTS.md). The next decision depends on reproducible feasibility evidence.
