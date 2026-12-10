# ADR 0005: Value-free physical template and domain semantics

## Status

Accepted.

## Context

A provider should compile a query shape once and reuse the result. The cache key decides whether
that is safe. Keying on the call site (`#[track_caller]`) is wrong whenever one call site produces
more than one shape: a captured `bool` changes the tree, two equal captured values merge into one
parameter, `.when(cond, ..)` adds a stage, and two calls expanded from one macro share a location.
A wrong hit runs the wrong query with the caller's parameters.

Separately, "the same query on every engine" requires that the places engines disagree are
decided once: enum order, string length, value ranges, nested data and row authorization.

## Decision

1. **`PhysicalTemplate` contains no runtime value** and is the cache key. It holds the schema,
   expression nodes, parameter kinds, blocks and demand, and is `Eq + Hash`. Values travel
   separately as `&[Scalar]`. `ArtifactCache<A>` maps template to artifact.

2. **Enums order by declaration.** A `QueryableEnum` value compares by variant position.
   Providers store the variant name and rank it wherever order matters: a `CASE` expression in
   SQLite, a rank node in the document pipeline.

3. **Two string lengths.** `len()` is `ByteLen` (UTF-8 bytes); `chars().count()` is `CharCount`
   (Unicode scalar values). `"Café 🦀"` is 10 and 6.

4. **Predicates are two-valued.** `x != Some(v)` is true when `x` is `None`. Nullable equality
   has its own nodes (`EqNullable`, `NeNullable`), so a provider cannot fall into three-valued
   logic by rendering `=`.

5. **Out-of-domain values are refused, not coerced.** SQLite cannot hold a `u64` above
   `i64::MAX` or a string with an embedded NUL; the provider returns `DataDomainError`. The
   document provider holds both and answers.

6. **A nested value struct is one schema with two addresses.** Each leaf column has a flattened
   name and a path. `#[linq(nested)]` maps to flattened columns in SQLite and to a nested object
   in documents. Expressions refer to the leaf by `FieldId` only.

7. **Row authorization is applied before stage 0.** `db.scoped(f)` returns a handle holding a
   private scope plan. The handle passes it to `lower_to_physical`, which places its filters ahead
   of every user stage. User code cannot read it, and `.or(..)` combines only with the user's own
   trailing filter.

## Consequences and evidence

- One call site with changing, colliding and shape-changing captures returns correct rows every
  time (`same_call_site_survives_changing_and_colliding_captures`,
  `same_call_site_survives_shape_change` in `integration/tests/frontends.rs`).
- Two templates built with different values are equal, hit one cache entry in each provider
  (`Arc::ptr_eq`), and the rendered SQL and pipeline contain no value
  (`document_artifacts_are_value_free_and_cached_by_template` in
  `integration/tests/portability.rs`).
- Commuted, De Morgan and mirrored forms of one predicate lower to equal templates
  (`canonicalizes_commuted_and_demorgan_equivalent_closures` in `crates/linqr/tests/capture.rs`).
- Enum order: `enum_order_is_rust_declaration_order_on_every_engine`; conformance capabilities
  `EnumDeclarationOrderSort` and `EnumOrderedComparison`; `LexicalEnumSortDriver` fails exactly
  those two on both providers.
- String lengths and the NUL guard: `Utf8ByteLen`, `UnicodeCharCount`, `EmbeddedNulDomainGuard`
  (SQLite verifies by refusing, documents by executing).
- Nested mapping: `nested_struct_is_flat_in_sqlite_and_nested_in_documents`; `NestedValuePath`.
- Scoping: `sealed_row_scope_defeats_or_broadening_and_take_slot_leakage` in
  `crates/linqr-sqlite/tests/provider.rs` shows that `.or(|_| true)` stays inside the tenant and
  that `take(2)` selects among the tenant's rows, not the table's.
- Node types (kind, nullability, enum variant table) are carried on every node; see
  [ADR 0007](0007-typed-ir-native-collections-and-mongodb-lowering.md).
- Cost: the SQL rank expression may prevent use of an index on an enum column. Not measured.
- Gap: checked integer arithmetic is defined by the reference evaluators and implemented by the
  document provider. SQLite's behavior at overflow and division by zero is not yet verified.
  MongoDB raises an error on division by zero and continues in floating point on overflow
  (`arithmetic_at_the_limits_is_an_error_or_a_recorded_gap`).
