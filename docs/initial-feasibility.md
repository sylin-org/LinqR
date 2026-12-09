# LinqR — initial feasibility charter

Status: v0.2 · December 9, 2026 · Initial feasibility, v2 leading candidate; research authorization, not production implementation specification.

## 1. Purpose

Investigate a native Rust counterpart to Microsoft's Language Integrated Query (LINQ), with the long-term ambition of one-to-one functional coverage of applicable standard LINQ operators and near-.NET cognitive ergonomics. Rust's ownership, borrowing, traits, macros, iterators and asynchronous model are assets, not obstacles to be hidden at all costs.

The differentiator is not a new ORM or iterator wrapper: it is the combination of LINQ to Objects and an IQueryable-like surface for constructing typed, inspectable, deferred query intent that independent providers can translate and execute.

**The desired outcomes are requirements for investigation; the proposed mechanics are hypotheses.** Everything below is potentially naive. Agents must discover and expose the pitfalls rather than defend the seed design.

Success is a defensible feasibility decision, including a negative or conditional result where warranted. Production development, stable APIs, crate publication, and the Rust Koan port are outside the initial phase.

## 2. Desired outcomes

- A standalone open-source library usable without Koan, a particular ORM, database driver or web framework.
- A familiar query vocabulary for .NET developers and coding agents; idiomatic Rust naming and behavior where the languages differ.
- Local collection queries, plus reusable typed query values that carry inspectable expressions and can be composed across function and library boundaries without I/O.
- Deferred execution through explicit scalar, materialization and streaming terminals; normal local iterator execution where suitable.
- Provider independence: one logical intent can be bound to a suitable source and evaluated locally or translated to provider-native queries. Rebinding may require schema and capability validation.
- Safe parameter binding; compile-time field/type validation where possible; truthful execution diagnostics; explicit refusal for unsupported semantics.
- Progressive disclosure of complexity: simplest common case first, optional advanced controls as needed. Avoid repeating context handles, expression markers, provider plumbing or explicit type arguments when a sound alternative exists.

No claim of productivity improvement, portability, performance or feature parity is made at this stage. These must be measured.

The companion [design specification: hyper-terse, hyper-semantic](design/semantic-density.md) expands the ergonomics and interoperability objectives. Include its native round-trip, implicit entry and destination-directed materialization experiments in F02–F05; its examples remain hypotheses.

## 2a. December 9 baseline refinement

The supplied baseline ideation kit introduces an ambitious candidate for expression capture and destination-directed execution: concolic multi-probe evaluation of generated proxies, MDD reduction, a flat PlanIR arena, associated-type-driven derives, and demand-based materialization through IntoFuture and From. It also expands the long-term research horizon to portable plans, codecs, schema-bound policy, query observers, continuous queries and set mutations.

The [baseline architecture and verification mandate](architecture/baseline-ideation.md) records the concrete scope, proposed E1–E6 spikes, original source provenance, correctness gaps and priority tests. It is the leading architecture candidate for F02–F05. Keep F01 and the original exit criteria; do not consider prior art, native iterator interoperability, actual-provider testing or security proof optional. The original kit's selected-architecture language, performance estimates and purity claims are not verified facts. Production implementation is still out of scope.

## 2b. V2 semantic and architectural refinement

The [immutable v2 snapshot](../research/baselines/2026-12-09-ideation-kit-v2/) introduces the long-term [Universal Set-Intent Substrate vision](../VISION.md) and a formal [semantic contract](architecture/semantic-contract.md). Treat three layers as independently valuable and independently falsifiable: semantic compression, destination-directed demand, and portable PlanIR. The v2 concolic candidate adds a baseline replay Determinism Canary, hard probe limits, normalized MDD variable order, and explicit capture fallback. Canary success is not a correctness certificate; neither typed proxies nor a finite probe budget establish arbitrary host-language purity or exhaustive semantic capture.

Phase 1 retains F01–F05 and the previous exit criteria, now with explicit semantic conformance: bag multiplicity, local sequence versus remote unordered semantics, nullable two-valued comparisons in all expression contexts, arithmetic boundaries, canonicalization relative to a versioned algebra, declared provider divergences, and strict-by-default pushdown with opt-in row/byte/time budgets. Compare existing portable plans (e.g. Substrait) and query engines (e.g. DataFusion) as part of prior art. Reproduce v2 before changing it, then use separate counterexample spikes; investigate the canary masking failure, scalar take(0) widening, and incomplete residual budgets before advancing. The source snapshot is evidence of a proposal, not measured conformance.

## 3. Experience targets — not approved APIs

All samples are aspirational pseudocode; none has been compiled.

### A. Local collections

```rust
use linqr::prelude::*;

let titles = todos.iter()
    .filter(|t| !t.done)
    .order_by_descending(|t| t.priority)
    .select(|t| &t.title)
    .to_list();
```

Explore whether extending standard Iterator is sufficient or a separate sequence abstraction is beneficial. Ordinary local closures need not be expression trees. Avoid reinventing the Rust standard library unless semantics or discoverability justify it. The reserved keyword where cannot be an ordinary method name: consider filter, where_, r#where, or a delimited DSL.

### B. Deferred, source-bound query

```rust
#[linqr::queries]
async fn pending(source: Query<Todo>, min: i32) -> Result<Vec<Todo>> {
    let q = source
        .filter(|t| !t.done && t.priority >= min)
        .order_by_descending(|t| t.priority)
        .then_by(|t| t.id)
        .take(25);
    q.to_list().await
}
```

The enclosing attribute is merely one candidate. No database I/O before execution. Determine capture timing, ownership, repeated enumeration, source binding and cancellation semantics. A reusable query should not accidentally retain a disposed connection, stale authorization scope, or borrowed temporary.

### C. Optional LINQ comprehension

```rust
let q = linq! {
    from t in source
    where !t.done && t.priority >= min
    orderby t.priority descending, t.id
    select t
};
let rows = q.to_list().await?;
```

Explore whether this syntax adds sufficient value. If both comprehension and fluent syntax are offered, their equivalent queries should lower to equivalent plans.

### D. Downstream consumer: Koan Rust

Current Koan .NET:

```csharp
var todos = await Todo.Query(t => !t.Done);
var count = await Todo.Count.Where(t => !t.Done);
```

Desired Rust experience:

```rust
#[derive(Entity)]
struct Todo {
    id: String,
    title: String,
    done: bool,
    priority: i32,
}

#[koan::queries]
async fn example() -> Result<()> {
    let todos = Todo::query(|t| !t.done).await?;
    let count = Todo::count().filter(|t| !t.done).execute().await?;
    Ok(())
}
```

The most ergonomic path should aspire to normal-looking Rust predicates without a per-call expr! or &app. A consuming framework may establish an explicit or scoped context at a request/application boundary. LinqR itself must not require ambient application state. Investigate the attribute approach, explicit macro fallback and other approaches. Distinguish immediate convenience queries from deferred query roots; avoid naming confusion with LINQ Select (projection).

## 4. Candidate architecture

```text
Ordinary closures / Iterator             Captured predicates / DSL
           |                                        |
   local sequence operators              typed expressions + query plan
           |                                        |
           |                             Queryable / provider contract
           |                                        |
           |                             validate / bind / plan / execute
           |                               /        |          \
           v                              v         v           v
 native iteration                    local engine  SQL    document store
                                          |         |           |
                                          +---------+-----------+
                                                    |
                                         scalar / list / stream
```

### Expression and logical plan

Investigate separating scalar expressions from sequence plans. Candidate expression nodes: field, literal, parameter, comparison, boolean, conversion, string/collection operation, projection. Candidate plan nodes: source, filter, project, order, skip/take, join, group, aggregate, distinct and set operations. Preserve operation order, types, nullability, parameter identity and source schema.

Compare typed generic trees, typed wrappers over validated type-erased nodes, arenas, immutable shared trees and other designs. Distinguish reusable parameter slots from captured values; define when values are evaluated and what can cross an async or process boundary. A stable wire format is not required initially. Do not equate arbitrary closures with serializable expressions.

### Provider contract

Study .NET IQueryable<T> and IQueryProvider as behavioral references, not literal Rust interfaces. A provider should validate its supported operations, lower plans into a native representation, bind values safely, execute and decode typed results. Investigate associated types, generic providers, object-safe erased interfaces, boxed futures/streams, static dispatch and mixed models. Native async traits, generic methods and trait objects have constraints; prove the chosen composition seam.

Compare source-bound query construction with provider-neutral plan templates and explicit rebinding. Consider schema provenance, parameter ownership, projection typing and lifetimes. Avoid committing to a driver or Tokio in the core prematurely.

Separate local lazy iteration from remote async streaming; do not hide a full materialization behind an iterator or stream API. Explore fallible streams, backpressure, cancellation/drop, connection lease ownership, stable ordering and execution errors.

### Capability negotiation and honest execution

Providers report supported operations and semantic constraints, not just method names. Explore a shared planner that can safely split pushable and residual operations. Only move operations across a plan when semantics are preserved. In particular, do not push pagination before a residual filter or ordering unless proven equivalent. Counts and aggregates must describe the actual logical result; unsupported predicates must not quietly fetch the entire dataset.

Distinguish native execution, explicitly budgeted hybrid execution, local evaluation and refusal. A result bound is not a candidate-scan bound. Require explicit finite candidate/resource limits for residual remote execution or refuse; expose execution facts and corrective errors. Test AND/OR/NOT splitting, null semantics, ordering, cardinality and actual backend behavior.

LinqR should own generic query representation and execution contracts. Koan owns entity routing, provider election, identity, lifecycle, policy, authorization, tenant isolation and operational governance. A required security predicate must be enforced at the data boundary; no generic residual evaluator can serve as an isolation backstop. Keep those policies out of LinqR core while leaving sufficient composition hooks to enforce them.

## 5. Competing implementation hypotheses

Do not select a winner before testing. At minimum compare these, or document why a different experiment is more useful:

| Approach | Strength | Risk to investigate |
|---|---|---|
| Explicit expression macro, e.g. expr!(\|t\| !t.done) | Local transformation, visible capture boundary | Repeated punctuation, inference and IDE support |
| Enclosing attribute, e.g. #[linqr::queries] | Minimal common-path ceremony | Token-based transformation cannot perform compiler name resolution; collisions, nested macros, generic functions, hygiene, diagnostics, expansion scope and imports |
| Derive-generated typed field descriptors / builder | Predictable type checking and autocomplete; no closure rewriting | Verbose syntax, complex associated types and generated metadata |
| Delimited query comprehension macro | Familiar LINQ vocabulary and arbitrary grammar within delimiters | Custom parser, IDE assistance, error spans and learning cost |
| Hybrid / other Rust-native approach | Can combine explicit and ergonomic surfaces | Too many equivalent APIs or inconsistent semantics |

A derive macro can generate metadata or impls for ordinary structs, but cannot add fields to the original struct by itself. Attribute macros can transform tokens, not inspect fully resolved Rust types or arbitrarily rewrite code elsewhere in the dependency graph. Operator overloading cannot capture ordinary Rust comparisons or short-circuit boolean operators as arbitrary expression objects. Treat any design claiming transparent closure introspection as unproven.

Explore the use of existing Rust crates, including parser/macro infrastructure, typed database drivers and query builders, before reinventing components. Make no dependency or crate-layout decision without evidence. A simpler sound design is preferable to the most visually C#-like syntax.

## 6. Research questions and pitfalls

- **Semantic parity:** pin an upstream .NET version/commit and inventory Enumerable and Queryable operators and overload families, including ordering/comparers, equality, grouping, joins, aggregation, flattening, set operations, element retrieval, quantifiers, partitioning, conversion and sequence construction. Separate expression node coverage from operator coverage and provider support.
- **Ownership and borrowing:** borrowed vs owned items and captures, non-Copy fields, Clone requirements, lifetime inference, Send/Sync, escaping queries and streams, partial moves, temporaries, ownership of projected results.
- **Closure capture:** distinguish local code from translatable expression grammar; side effects, arbitrary function calls, captures, short circuiting, evaluation timing, macro hygiene, source spans, nested closures and generics.
- **Semantics:** Option and SQL NULL/three-valued logic, missing document fields, string comparison/collation/Unicode, numeric overflow and casts, decimals, floating-point NaN, dates, enums, equality, stable ordering, duplicate and empty-sequence behavior. Document explicit adaptations rather than pretend equivalence.
- **Execution:** deferred evaluation, repeated enumeration, source mutation, ordering ties, query operation order, projection typing, parameter reuse, joins across sources, capability-dependent plan rejection, safe fallback and cancellation.
- **Security:** bound parameters (including adversarial input), identifier validation, no string-interpolation SQL generation, context isolation, policy-preserving execution seams, bounded resource use. No credentials in committed test fixtures.
- **Developer experience:** rust-analyzer/autocomplete, macro expansion, useful error messages, compilation times, token/turn burden for agents, Rust and .NET developer familiarity. Compare against idiomatic iterator and query-builder alternatives.
- **Performance:** allocation, cloning, dispatch/boxing, compile time and code size, SQL plan quality, row decoding, streaming memory. Do not promise zero overhead without measurement.
- **Portability and licensing:** investigate current Rust LINQ efforts (rust-ef, linq_rs/linq_rs_sql, chain_linq, rinq and others); verify existence, implementation, license, maintenance, dependencies, reuse opportunities, and adoption separately. Inspect current source, not merely marketing or a previous survey. Verify actual source/test licenses before copying or adapting any material.

## 7. Suggested experiments and evidence

The sequence is deliberately non-binding. Agents may reorganize, parallelize, simplify or reject experiments with documented rationale.

### F01 — landscape and reference semantics

Pin upstream reference revision, establish operator/overload matrix, inspect relevant prior art and identify reuse candidates. Use status per family: uninvestigated / specified / local verified / plan verified / provider verified / adapted / unsupported. Separate actual test evidence from hypotheses.

### F02 — capture and type feasibility

Compile at least two credible alternative capture designs. Use a plain struct, two predicates with an external captured parameter, a reusable query passed between functions, and projection/ordering. Test compile failures for nonexistent fields, type mismatches, unsupported syntax, ambiguous method names, nested expressions and borrowed temporaries. Compare ergonomics, diagnostics, implementation complexity, and tooling.

### F03 — deferred provider slice

Prove no I/O before a terminal using a recording fake provider. Execute the same supported intent over an in-memory collection and a real SQLite database with parameterized commands; compare results against a reference. Include filter, projection, ordered take/skip, exact count and collection materialization. Prove typed result decoding and parameter binding with adversarial values. Investigate whether PostgreSQL or a document store provides a useful second provider spike; do not require full production connectors.

### F04 — execution boundaries

Test capability refusal, explicitly bounded residual filtering, filter/order/page correctness, counts, async stream behavior and cancellation. Deliberately use a provider that lacks a capability and show honest refusal rather than a silent full scan. Demonstrate native/residual execution evidence. Document query plans and measured resource limits. Security-critical filters must never become residual fallbacks.

### F05 — usability and recommendation

Compare common and advanced queries for each credible design. Attempt an independent consumer and a minimal Koan-like entity facade that delegates rather than reimplements the query language. Explore how a host can own scoped execution context without global mutable state; test concurrency and scope isolation if attempted. Compare against existing idiomatic Rust patterns. Produce a recommendation with alternatives, evidence, risks, and a proposed next-phase scope.

## 8. Initial feasibility exit gate

A credible positive recommendation should be backed by reproducible evidence that:

1. A normal Rust struct can participate in typed queries without depending on an ORM.
2. A query can be composed, passed across functions, inspected and executed later; the same logical intent (with validated source bindings) gives matching supported results in memory and a real database.
3. Captured parameters, filters, projection, sorting and limits behave correctly; invalid fields/types reject at compile time and unsupported operations reject explicitly.
4. No query I/O happens before its terminal; unsafe parameters remain data; the provider does not silently fetch unbounded candidates or paginate incorrectly.
5. The simplest credible consumer syntax is identified and its costs/limits are disclosed. Where an ergonomic stretch goal fails, explain why and give a sound alternative.
6. A compatibility inventory, prior-art analysis, reproducible test receipts and decision records identify remaining unknowns and future work. No broad parity claim based on a small spike.

If an item is not feasible, report the failure and its impact. The gate is an evidence standard, not a mandate to force a positive decision. A conditional go, redesign, reuse of an existing project, or no-go is an acceptable research outcome.

## 9. Suggested outputs

- research/landscape.md — prior art, pinned versions, licenses and reuse decision.
- research/compatibility-matrix.md — upstream semantics and evidence by operator family and provider.
- research/feasibility.md — experiments, results, tradeoffs, recommendation, unknowns.
- spikes/ — isolated runnable code and minimal consumer examples.
- research/decisions/ — dated decision records, including rejected approaches.
- Test receipts: exact commands, toolchain, dependency versions, environment, test output, expected failures, plan/native query examples and reproducible data fixtures.

The executing agents may choose a better layout. Keep experiments reversible and avoid establishing a production workspace before feasibility justifies it. Do not publish packages or introduce production release commitments during this phase.

## 10. References and provenance

Starting points, not proof of current availability or correctness:

- [.NET runtime](https://github.com/dotnet/runtime): inspect System.Linq, System.Linq.Queryable, System.Linq.Expressions, licenses and test suites at a pinned revision.
- [IQueryable](https://learn.microsoft.com/dotnet/api/system.linq.iqueryable-1) and [IQueryProvider](https://learn.microsoft.com/dotnet/api/system.linq.iqueryprovider): provider execution references.
- [Rust procedural macros](https://doc.rust-lang.org/reference/procedural-macros.html), [Iterator](https://doc.rust-lang.org/std/iter/trait.Iterator.html), [Cargo features](https://doc.rust-lang.org/cargo/reference/features.html).
- [Koan Entity facade](https://github.com/sylin-org/koan-framework/blob/dev/src/Koan.Data.Core/Model/Entity.cs), [Data facade and LINQ lowering](https://github.com/sylin-org/koan-framework/blob/dev/src/Koan.Data.Core/Data.cs), [FilterPushdownCoordinator](https://github.com/sylin-org/koan-framework/blob/dev/src/Koan.Data.Core/Querying/FilterPushdownCoordinator.cs): consumer reference; recheck at a pinned revision.

Use Microsoft LINQ as an upstream behavioral oracle. Adapt applicable upstream tests only after verifying licenses and retaining notices, or write independent differential tests against a C# reference harness. Property-based testing, real-store conformance, compile-pass/fail tests and plan inspection should complement examples. Record expected Rust adaptations, rather than counting method names as full compatibility.

## 11. Decision to proceed

Proceed with initial feasibility only. Preserve the vision of a first-class query value, low cognitive load and provider independence. Treat every specific mechanism, API spelling and architecture diagram as provisional. Return a reasoned recommendation before committing to implementation or a Rust Koan integration.

This charter is adapted from the December 9, 2026 exploratory LINQ-for-Rust brief. It records hypotheses, not verified prototypes or measured results. See [AGENTS.md](../AGENTS.md) for the execution mandate.
