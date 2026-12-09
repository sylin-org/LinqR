# PlanIR semantic contract — initial feasibility draft v0.2

This is active design guidance for experiments, derived from the [original v2 formal contract](../../research/baselines/2026-12-09-ideation-kit-v2/docs/architecture/semantic-contract.md). It specifies candidate semantics and required invariants, not implemented guarantees. The [verification notes](v2-verification.md) identify unresolved issues. Where a rule has not been defined or demonstrated, refuse the operation or label the experiment incomplete.

## 1. Logical results, multiplicity and ordering

Represent query intent independently of provider and destination. Preserve bag multiplicity by default: filtering and projection do not deduplicate; distinct is explicit, or a documented set materializer deduplicates using its declared equality. Ordered local sequence operations preserve observable LINQ/Iterator order where applicable. An unordered remote bag has no row-order guarantee. Do not silently discard source order when converting native collections into queryable sources: distinguish ordered sequences, explicitly unordered bags, and provider-defined order.

Explicit sorting guarantees cross-provider deterministic order only under a total key order and matching comparison profile. Ties are unspecified for unordered bags, but stable sorting of ordered sequences requires preserving input order if specified. Cursor pagination requires a stable total key and defined snapshot/concurrency semantics; reject ambiguous keys. Provider-added tie-breakers must respect the public ordering contract.

Destination demand applies to the logical result after preceding operators. For example, take(0) remains empty for first, count and exists. Count includes duplicates unless distinct was already applied. First observes the defined order or explicitly unspecified order. Exact-one requires checking cardinality without widening a prior limit. Any pushdown rewrite of skip, take, projection, group, distinct, join, aggregate or sort requires a proof of equivalence for the supported algebra.

## 2. Nullable values and two-valued predicates

Proposed reference semantics: Rust-style Option and two-valued boolean predicates. None equals None; None differs from Some(x); None sorts before Some(x) in ascending order when Option ordering is supported. Specify how missing document fields differ from explicit null; do not assume all providers share a representation.

| Reference predicate | Truth on None | Example SQL lowering |
| --- | --- | --- |
| nick.is_none() | true | nick IS NULL |
| nick.is_some() | false | nick IS NOT NULL |
| nick == Some("vip") | false | nick IS NOT DISTINCT FROM :vip |
| nick != Some("vip") | true | nick IS DISTINCT FROM :vip |

Use null-safe operators or proven equivalents (including dialect-specific forms), bind values, and explicitly specify null placement in ordering. A plain equality may suffice in an isolated positive WHERE filter, but UNKNOWN is not equivalent to false in an arbitrary predicate, NOT, boolean projection or CASE. Test the full expression context. Nullable ordering, joins, outer projections, IN/NOT IN and aggregate empty-set behavior require explicit rules. A provider without a faithful lowering must reject the query or use an authorized bounded residual where allowed.

## 3. Typed scalar semantics and provider conformance

Define scalar types, widths, conversion/error semantics, nullability and equality before normalization. Candidate reference: checked integer arithmetic, binary UTF-8 string comparison, a defined floating policy, and declared locale or provider-specific extensions. Determine exact integer division, overflow, string normalization, temporal, decimal and floating-point behavior. Reject unsupported/non-finite wire inputs by default. Rejecting NaN on wire input alone does not constrain stored values or computed expressions.

A provider declares a versioned CapabilityProfile (which operations it can execute) and ConformanceProfile (their semantic meaning). Required core semantics include null behavior and faithful multiplicity; declared axes include ordering/collation, integer widths/overflow, float comparisons and sort ordering, missing values, supported operations and extension versions. A profile is not permission to silently change a query; negotiate or reject incompatible assumptions.

Use a reference evaluator plus differential tests against real databases. Compare bags as multisets and ordered sequences as sequences; generate edge cases and record unsupported cases. Provider-specific extensions must be explicit, namespaced/versioned and never falsely represented as portable. Do not claim 100% equivalence from finite tests.

## 4. Canonicalization — within a defined algebra

V2 proposes four stages: operand orientation and arithmetic normalization; negation/discrete-bound normalization; globally ordered MDD reduction; deterministic arena compaction. Treat these as experiments in a versioned canonical form, not a universal equivalence solver. The canonicalization contract belongs to the IR, not solely to concolic capture.

- Normalize only operations for which types, totality, overflow/error behavior, floating policy and evaluation order make the rewrite sound. In particular, negation of an ordering comparison is not necessarily its opposite comparison for NaN/unordered operands; checked arithmetic, division by zero and short-circuiting make arbitrary reordering or elimination unsafe. Preserve observable evaluation errors or define and enforce a total predicate subset.
- Normalize discrete bounds with explicit MIN/MAX handling; distinguish impossible intervals from overflow. Commutativity and theory-atom reduction must be tested in each supported scalar domain.
- Establish one versioned global variable key, including scope/schema-qualified field identities, operator, operand types and canonical operands. The v2 engine and semantic documents differ in key order (field-mask first vs primary-field first); reconcile and test before committing a format. A canonical MDD requires a fixed variable order and defined finite domains. Equivalent logical expressions outside the supported normalization rules need not have identical bytes.
- Validate every reference, bound arena size, reject cycles/invalid nodes, compact reachable nodes deterministically, recompute masks after transformation and distinguish in-memory layout from wire encoding. Test canonicalization idempotence and semantic preservation; do not rely on 16-bit handle overflow or unchecked field masks.

Separate shape keys from bound-value keys; include schema/semantic version, parameter types and values as appropriate, provider capabilities, policy context and relevant execution parameters. Cache and signature identities have different requirements. Do not sign raw Rust struct memory or unversioned arena layouts. A cryptographic permit scheme requires a separate threat model and review.

## 5. Strict pushdown and opt-in residual work

Strict is the default for I/O providers: reject unsupported operations before starting the query. A nonempty residual is permitted only by explicit opt-in with finite, enforced budgets for candidate rows scanned/transferred (define each metric), transferred bytes, deadline/cancellation and necessary local memory; expose metrics. A client row cap cannot guarantee a backend's physical scan cost. Use backend limits/timeouts/cancellation where available and refuse guarantees that cannot be enforced.

Never push a window, aggregation, distinct or count before a residual operation when that changes the logical result. Preserve exact sorting when required; pushing a prefix alone cannot justify a final limit. Reject cross-source or hybrid execution with no sound bounded plan. Define what a streaming consumer observes on cancellation or partial failure; do not present partial results as complete.

Required authorization/tenant scope must be enforced at the trusted source boundary and cannot be moved to residual evaluation. Do not fetch unauthorized columns/rows into an untrusted client to evaluate them. Treat user-supplied plans as untrusted data: bound decoding, validate schema/field visibility/operators/types, bind parameters, compose non-bypassable policy, and revalidate rewrites. A field mentioned by a query does not prove a required policy constraint is enforced. Capability negotiation is not authorization.

## 6. Conformance gate

Phase 1 must demonstrate semantic preservation independently of the closure capture mechanism. Run reference-evaluator and real-store differential tests, null/negation contexts, ordering and multiplicity, scalar demand after take/skip/distinct, invalid/unsupported operations, canonicalization properties, budget failures and authorization boundaries. Publish test receipts, known limitations and unresolved semantics, not broad compatibility or production claims. See [v2 verification](v2-verification.md) and [feasibility charter](../initial-feasibility.md).
