# ADR 0025: Structured relational chunks, dual-dialect SQLx, and checked SQLite arithmetic

## Status

Accepted.

## Context

SQL rendering currently lives inside `linqr-sqlite` and produces `(String, Vec<rusqlite::types::Value>)`. As a result:

1. `linqr-sqlx` depends on `linqr-sqlite` and `rusqlite` (pulling in bundled C SQLite) and re-lexes SQL quote literals and `?12` placeholders character-by-character at runtime, while offering no PostgreSQL support.
2. Plain SQLite expressions evaluate `1 / 0` to `NULL` and lack checked `i64` arithmetic in filters, projections, and single-measure `.sum(..)`, diverging from the reference evaluator and MongoDB checked sums.
3. `linqr-cedar` restricts emission and residual lifting to non-nullable `Bool`, `I64`, and `Str` fields, refusing unit enums, narrow/`u64` integers, `InSet` membership, and optional (`has`) attributes.

## Decision

1. **Dialect-parameterized `SqlTemplate` chunks in `linqr-relational`.**
   - Move relational SQL lowering into `linqr-relational`, emitting cached, value-free `SqlTemplate` chunks (`SqlChunk::Raw` and `SqlChunk::Param(BindSlot)`) and engine-neutral `SqlBindValue`s for `Dialect::Sqlite` and `Dialect::Postgres`.
   - Encode dialect semantics explicitly in `linqr-relational`:
     - **SQLite:** `?n` slots, `LENGTH(CAST(x AS BLOB))` vs `LENGTH(x)`, `LIKE .. ESCAPE '\'`, `json_each` set membership, and checked `i64` arithmetic hooks.
     - **PostgreSQL:** `$n` slots, explicit `ASC NULLS FIRST` / `DESC NULLS LAST` (preserving LinqR's null ordering), `OCTET_LENGTH(x)` vs `CHAR_LENGTH(x)`, exact `starts_with(x, $n)`, and typed array/membership predicates.

2. **Zero-lexer, dual-dialect `linqr-sqlx`.**
   - Rebuild `linqr-sqlx` directly on `linqr-relational` without `linqr-sqlite` or `rusqlite`.
   - Push structured chunks and typed binds directly into both `sqlx::QueryBuilder<Sqlite>` (`push_sqlite`) and `sqlx::QueryBuilder<Postgres>` (`push_postgres`) with zero SQL text re-parsing.

3. **Checked SQLite arithmetic & `SumSource`, and wider `linqr-cedar` coverage.**
   - Register deterministic checked `i64` scalar functions (`_linqr_add`, `_linqr_sub`, `_linqr_mul`, `_linqr_div`) on `SqliteStore` connections (and emit division-by-zero / overflow checks in SQLite queries and `SumSource`) so overflow and zero divisors return `StorageError::Eval(EvalError::ArithmeticOverflow | DivisionByZero)`.
   - Extend `linqr-cedar` emission and partial-evaluation lifting to support unit enums, narrow integers, in-range `u64`, `InSet`, and nullable attributes via Cedar `has` guards.

## Consequences

- `linqr-sqlx` becomes pure Rust with no bundled C driver dependency and serves both SQLite and PostgreSQL transactions from one relational compiler.
- SQLite matches the core's checked `i64` arithmetic and single-source `.sum(..)` semantics.
- Cedar ABAC policies over enums, optional fields, integer widths, and set membership round-trip cleanly into `Plan<T>`.
