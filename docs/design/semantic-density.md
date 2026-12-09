# Design specification — hyper-terse, hyper-semantic

Status: v0.1 · December 9, 2026 · Initial feasibility

This specification establishes design intent, not a frozen API or an implementation mandate. It supplements the [initial feasibility charter](initial-feasibility.md). All LinqR API examples are uncompiled hypotheses. Investigate alternatives and document failures.

## 1. Cognitive compression, not code compression

**Hyper-terse, hyper-semantic syntax.** Every token should express meaningful intent, not infrastructural ceremony. A query should read as the domain operation it represents.

The ideal expression:

```rust
let available: Vec<Product> = products.where_(|p| p.available);
```

The source communicates where; the predicate communicates what; the destination communicates the desired representation. This is an aspirational stretch goal, not valid ordinary Rust assignment from an arbitrary query value.

The closest native-first candidate:

```rust
use linqr::prelude::*;

let available: Vec<Product> = products.where_(|p| p.available).collect();
```

Do not remove a token at the cost of concealing a meaningful effect, creating ambiguous semantics, or undermining Rust's safety guarantees. Prefer understandable diagnostics and tooling to clever syntax. Preserve the semantics of standard LINQ where applicable, not literal C# spelling.

## 2. Source-directed execution

The source type should supply the relevant execution model. Users should not have to repeat information the type system already knows.

| Source | Candidate interpretation |
| --- | --- |
| Vec<T>, arrays, collections | Native local sequence, with explicit ownership contract |
| &[T], borrowed collections | Borrowed local sequence |
| Iterator | Lazy, potentially single-pass local source |
| Stream | Asynchronous, potentially fallible and single-pass sequence |
| Queryable<T> | Compose an existing inspectable logical query |
| Provider-backed source | Construct a deferred query under that provider's capabilities |

An extension trait can make a first operator an implicit entry into LinqR:

```rust
let available = products.where_(|p| p.available).to_vec();
```

No mandatory explicit conversion, app handle, or provider selector when the source supplies it. Explicit conversions must remain available for advanced use. Native collections should require no procedural macro merely to evaluate ordinary Rust closures.

The source establishes the initial execution model, not permission to do arbitrary I/O or to change providers. Cross-source composition, fallback, source rebinding and provider selection must be explicit or governed by a documented, verifiable policy. Unsupported operations may be rejected.

## 3. Native interoperability over ecosystem replacement

LinqR must be adoptable incrementally by existing Rust programs. It should coexist with native collection, iterator and async stream APIs rather than force a parallel ecosystem.

Candidate round trip:

```rust
let results = products
    .into_iter()
    .into_queryable()
    .where_(|p| p.available)
    .order_by(|p| p.priority)
    .into_iter()
    .map(process)
    .collect::<Vec<_>>();
```

Evaluate this with ordinary local closures and with explicitly captured query expressions as separate cases. A local-only adapter may carry opaque operations; an arbitrary existing iterator or closure cannot be retroactively converted to an inspectable, portable expression tree. Only the supported captured operations can be translated. Do not advertise an opaque local pipeline as universally portable.

Where appropriate, distinguish borrowed (as_/iter), consuming (into_), and producing (to_) operations. Candidate vocabulary:

| Operation | Intended role |
| --- | --- |
| as_queryable() | Borrow or view a suitable source as queryable |
| into_queryable() | Consume a source to form a queryable value |
| iter() / into_iter() | Local synchronous enumeration when supported |
| into_stream() | Asynchronous enumeration, preserving fallibility |
| collect() | Rust-native destination-directed collection |
| to_vec(), into_vec() | Convenience materialization with documented ownership |
| to_hash_map(), to_hash_set() | Optional convenience materializers, with explicit equality and duplicate-key behavior |

Naming is provisional: choose the standard Rust convention and trait contracts that fit actual ownership. For example, consuming a query may naturally use collect or into_vec rather than a borrowing to_vec. Do not assume all queries support all conversions. Arrays may require a checked length or const generic; maps/sets have key, hash and equality requirements. Never make a remote or fallible source look like an infallible synchronous iterator.

## 4. Destination-directed materialization

The destination type can supply result representation, without restating it at the terminal.

```rust
let available: Vec<Product> = products.where_(|p| p.available).collect();
let ids: HashSet<ProductId> = products
    .where_(|p| p.available)
    .select(|p| p.id)
    .collect();
```

These examples are independent; exact borrowing and move behavior must be established by prototypes. Investigate standard Iterator / IntoIterator / FromIterator, generic terminals, type inference, and fallible or asynchronous collection where appropriate. Reuse the standard library where it fits. A remote example must retain an explicit terminal and its effects:

```rust
let available: Vec<Product> = repository
    .where_(|p| p.available)
    .collect().await?;
```

Remote predicate capture and async collection are unimplemented. Compare competing implementations without committing to the method spelling.

Explore an optional enclosing macro that rewrites an explicitly typed assignment into an appropriate terminal:

```rust
#[linqr::queries]
fn example(/* source */) {
    let available: Vec<Product> = products.where_(|p| p.available);
}
```

This is a stretch goal. Stable Rust has no general assignment-based implicit conversion, and procedural macros do not have access to resolved compiler types or inferred destination types. A macro may recognize a supported syntactic pattern and emit a generic terminal whose type is subsequently inferred; it cannot simply ask the compiler which conversion to perform. Test aliases, generic destinations, unannotated bindings, inference, type mismatches, accidental rewrites, and scope boundaries. Prefer explicit collect() if the stretch goal adds significant fragility or ambiguity. Do not inject hidden await, error suppression, blocking I/O or unrestricted remote execution.

## 4a. Leading candidate: native terminal inference and demand

The December 9 baseline ideation kit supplies a promising stable-Rust candidate that may avoid assignment rewriting altogether: a concrete BoundQuery carrying destination type information, inferred at the explicit effect boundary using IntoFuture for asynchronous sources or From/Into for synchronous ones.

```rust
// Unverified proposed surface.
let available: Vec<Product> = catalog.query(|p| p.available).into();
let available: Vec<Product> = db.products.query(|p| p.available).await?;
let first: Option<Product> = db.products.query(|p| p.available).await?;
let count: usize = db.products.query(|p| p.available).await?;
let exists: bool = db.products.query(|p| p.available).await?;
```

This extends destination-directed materialization into destination-directed **demand**: a provider may use a collection projection, first-element plan, count or existence operation rather than fetching and hydrating unnecessary rows. Demand must preserve every preceding operation, including filters, skip/take, ordering, distinctness, grouping and cardinality. A take(0) plan must remain empty for every destination. Scalar destinations must not change query semantics. Fallible local conversions must retain an explicit error path; From is infallible. Detached plans must remain independently composable and inspectable without execution or an unnecessarily early destination commitment.

The kit proposes concolic multi-probe evaluation to capture unadorned proxy closures. This is a testable alternative to call-site syntax rewriting, not arbitrary closure reflection or a proven purity mechanism. See the [baseline architecture and verification mandate](../architecture/baseline-ideation.md). Keep native Iterator and Stream interoperability, direct collect(), explicit expression capture and other credible alternatives in the feasibility comparisons.

## 4b. V2: three separable layers, one semantic contract

V2 refines the concolic frontend with a replay canary, probe budgets, canonical decision ordering and an explicit capture escape hatch. These are candidate mechanisms; a matching replay cannot prove purity or full capture coverage. Read the [active semantic contract](../architecture/semantic-contract.md) and the [v2 design proposal](../../research/baselines/2026-12-09-ideation-kit-v2/docs/design/semantic-density.md).

Treat semantic compression, destination-directed demand, and portable PlanIR as separate layers, not a single all-or-nothing implementation. Demand is an explicit logical terminal meaning, not permission to alter the result of prior operators. Vec preserves multiplicity; a set destination deduplicates only under a documented equality contract; first, count, exists and exact-one consume the same logical result. Native local iteration must preserve its observable sequence semantics. Remote execution must remain explicitly fallible and asynchronous. An infallible From bridge must not swallow capture, conversion or evaluation errors.

## 5. Implicit entry, explicit effects, seamless exit

Query operators compose intent; execution boundaries must remain predictable.

- Implicit local entry must not eagerly clone, collect, allocate a full intermediate collection, consume a borrowed source or perform I/O.
- Preserve laziness where operator semantics permit. Sorting, grouping, certain joins and other inherently buffering operations may require materialization; document when and why.
- Preserve ownership, lifetimes, fallibility, ordering guarantees and single-pass versus repeatable behavior. A one-shot iterator cannot be made repeatable without a deliberate buffering or recreation strategy.
- Queryable plans must be inspectable without executing them. Distinguish a typed portable plan from a local closure pipeline. Refuse unsupported translation; never silently substitute unbounded client-side execution.
- Preserve explicit asynchronous and fallible execution, cancellation, resource limits and provider diagnostics. Assignment-directed local materialization is only acceptable when its evaluation boundary is unambiguous under a documented opt-in contract.
- Provide explicit conversion and provider controls as progressive disclosure, not mandatory ceremony in the common case.
- Query expressions must remain typed and safe; ergonomic syntax is not permission to weaken authorization or predicate pushdown requirements.

## 6. Feasibility investigation

Add these dimensions to F02, F03, F04 and F05 in the charter; they are not a separate production milestone.

1. Compile native collection and iterator extension traits with an imported prelude. Compare concrete collection impls, blanket impls, sealed traits or adapters; test coherence, overlapping impls, method resolution, name collisions, type inference and third-party extensibility.
2. Prove a standard-library round trip (native collection -> iterator -> query -> iterator -> native collection) with owned, borrowed and non-Clone data. Measure unexpected allocations, copies and buffering. Test partially consumed and single-pass iterators, repeated enumeration and errors.
3. Compare explicit entry and implicit first-operator entry; verify equivalent supported semantics and no premature I/O. Demonstrate the boundary between native closures and captured query plans.
4. Compare destination-inferred collect(), named terminals and optional typed-assignment rewriting. Use Vec, a set, an appropriate map projection, and at least one fallible or async case. Test useful compile failures and ambiguous types.
5. Demonstrate provider-backed execution with the same vocabulary where semantically possible; verify explicit async/failure boundaries, parameter binding, and refusal when translation is unsupported.
6. Evaluate developer and agent ergonomics against equivalent idiomatic Rust and .NET LINQ examples. Record semantic tokens, required scaffolding, readability, diagnostics, tool support, and task outcomes. Do not conflate shortest source with lowest cognitive load.

The acceptance criterion is that the simplest sound approach is identified, its limitations are documented, and interoperability claims are backed by reproducible tests. Do not require an implicit-assignment implementation if the evidence favors native collection inference.

## 7. Design north star

**LINQ semantics. Rust idioms. Native interoperability.**

**Source-directed execution. Destination-directed materialization. Implicit composition, explicit effects.**

LinqR should feel like an extension of the Rust ecosystem, not a replacement for it. A dependency, an import, and an ordinary query should be enough to begin adopting it where feasible. Preserve all of Rust's meaningful guarantees. Compress the cognitive burden, not the safety or meaning.
