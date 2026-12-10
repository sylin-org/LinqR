# ADR 0008: An entity is declared with one derive

## Status

Accepted.

## Context

Declaring an entity took a row of derives and attributes: `QueryableEnum` on enums, `Clone` on
every entity, `Copy` and `Eq` on every enum, `Serialize` and `Deserialize` for the document
providers, `#[linq(nested)]` on nested structs, and `#[linq(table = "..")]` wherever the default
name was wrong. None of it said anything about the domain. Rust has no reflection, so some marker
is unavoidable; the question was how small it can be.

## Decision

1. **One derive.** `#[derive(Queryable)]` applies to structs and to unit enums. The
   `QueryableEnum` derive is removed; the trait of that name remains.

2. **No supertraits.** `Queryable` no longer requires `Clone`, and `QueryableEnum` no longer
   requires `Copy + Eq`. The derive generates `Queryable::duplicate` (a row rebuilt column by
   column) and `QueryableEnum::from_index`, and the engine uses those wherever it copied.
   Generating `Clone` or `Copy` impls instead was rejected: a type that already derives them, as
   most domain types do, would fail to compile with conflicting implementations.

3. **Nesting is inferred.** A field whose type is not a built-in column type is handled through
   the `Field` trait, which the derive implements for both enums and structs. The containing
   struct needs no attribute.

4. **Providers use the schema.** The document and MongoDB providers build and read documents
   from the column paths and scalars the derive already exposes. `serde` is no longer a
   dependency of any provider or of the conformance kit.

5. **Defaults, with overrides.** The key is the field `id`. `#[linqr(key)]` and `#[linqr(val)]`
   remain as overrides (the table name was a third; [ADR 0012](0012-storage-names-belong-to-adapters.md)
   moved it to the adapter); the attribute namespace is the crate's name.

## Consequences

- Evidence: `an_entity_needs_no_trait_but_queryable` (`core/linqr/tests/collections.rs`) and
  `integration/tests/minimal.rs` declare entities with the one derive and run them in memory, on
  SQLite, on the document provider and on live MongoDB, with a nested struct, an enum and an
  `Option` read back from each engine.
- A `serde(rename)` can no longer make stored names and schema paths disagree. A field-level
  rename does not exist yet (roadmap).
- Cost: in an unadorned closure an enum proxy field is the enum itself. Using it by value (a sort
  key or a projection slot) moves it out of a borrow, so the enum must be `Copy`; `==` needs
  `PartialEq`. `match`, `matches!` and everything in `q!` need neither. A blanket
  implementation for `&Enum` is ruled out by coherence.
- Cost: `duplicate` goes through `ColumnType::dup` per column, not through a user's `Clone`.
- Cost: plural inference is a three-rule heuristic.
