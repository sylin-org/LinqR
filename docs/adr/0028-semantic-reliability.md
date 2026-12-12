# ADR 0028 — Semantic reliability and ownership by capability

Accepted for Epic 08.

## Context

A saved relationship query once exposed only its final row plan. A caller could reapply
that fragment to a single collection and receive all three tickets where only one had
no matching work. A joined aggregate could block even on an asynchronous source. Local
materialization and arithmetic also had paths where data could cause a panic or a
silently different answer.

## Decision

Make the complete expression the unit of reuse. Use the Rust type system for facts we
know when the caller constructs a query. Use a recoverable result for facts that depend
on the data or the chosen execution engine.

1. A single input retains its ordinary `Plan`. A multi-input query separates typed input
   branches from concrete source handles. A saved `JoinPlan` or `MultiPlan` retains input
   stages, relationship predicates, joined filters and the applicable output stages.
   `bind` requires every input occurrence. Single-source execution cannot accept a partial
   graph. A handle supplies its own mandatory scope, data and execution state. Neither a
   saved plan nor its description exports those facts. Descriptions redact captured values.
2. In-memory terminals return `Result`. `to_vec` preserves the source item type and
   `collect_into` can request an owned destination. Decoders use `try_from_row`.
   A bounded decision only observes rows needed to answer it. In-place selection
   determines the entire keep set before mutating the collection. Requesting the same
   owned group members twice fails during type checking.
3. `JoinBackend::Sum<V>` lets the source choose an immediate result or a future. Stored
   joins dispatch through `AggregateSource` and the same checked selector used by other
   sums. A streaming provider unable to perform a join may reject it without polling.
   Blocking drivers keep their execution off the polling thread.
4. Fixed-point division returns only exactly representable quotients. Zero divisors,
   inexact division and overflow have distinct evaluation errors. A compiler that
   cannot preserve the semantics rejects the request before execution. A caller can
   choose its own rounding policy outside this operation.

## Where shared work lives

| Owner | Shared behavior | Kept outside |
| --- | --- | --- |
| `linqr` | Typed expressions, input order, plan composition, value semantics, in-memory evaluation, observation and paging contracts | Drivers, storage naming, application policy |
| `linqr-storage` | Physical lowering, ordered relation slots, borrowed join traversal, common scalar-to-row decoding, artifact caching | SQL, document syntax, provider handles |
| `linqr-relational` | SQL table bindings, scoped and joined preparation, bounded SQL counts, dialect-aware SQL and parameter recipes | Connections, transaction ownership, runtime scheduling |
| `linqr-document` | Document stages, projected field layout, terminal result shape and empty aggregate defaults | JSON evaluation, BSON conversion, cursor I/O |
| Adapters | Database identity, concrete values, connection lifetime, I/O and provider errors | A second logical planner |
| `linqr-conformance` | One test suite and a borrowed driver with interchangeable mutations | Production execution |

Use the narrowest owner that serves all consumers. A database binding defines identity.
Storage visits the leaves once and checks that identity while lowering, without copying
the tree into an intermediate tree of storage relations. Terminal decoding remains
specific to the expected result. Document consumers read a compiler-issued result shape
instead of matching the text of a final operator.

## Consequences

These changes break implicit local collection conversions and callers expecting an
infallible decision. A normal call adds `?`, and asynchronous work uses `.await?`.
Saving a join takes a clone of its source-independent description. Ordinary one-input
execution carries no handle tuple, registry or dynamically dispatched graph. For repeated
row types the tuple preserves occurrence order, though Rust cannot detect two same-typed
handles supplied in the wrong order.

The API does not guarantee that every expression is portable to every provider. The
capability kit checks exact answers, errors and explicit refusals. A valid expression
can still depend on provider ordering, so order-sensitive windows and checked sums
need an explicit order when the source has no contractual order.

## Evidence

- [Cross-engine plan reuse and repeated inputs](../../integration/tests/semantic_plans.rs)
- [Expression and arithmetic tests](../../core/linqr/tests/epic07_core.rs)
- [In-memory relationship tests](../../core/linqr/tests/relationship.rs)
- [Conformance kit](../../storage/linqr-conformance/src/lib.rs) and [multi-oracle properties](../../integration/tests/algebra.rs)
