# ADR 0023: Unified column protocol and single-pass rule lowering

> [Current API](../QUICKSHEET.md) · Use `T::value(|row| row.field)` to name a calculation. See [the query reference](../QUERY.md) for field types and capture limits.
>
> The decision below retains its original terminology.

## Status

Accepted.

## Context

Adding or composing a column type currently touches up to twelve traits across `entity`, `capture`, `explicit`, `group`, and `linqr-rules`, while `#[derive(Queryable)]` classifies struct fields by matching Rust type names as strings (`"bool"`, `"i64"`, `"Vec"`, `"Option"`). String classification forces type aliases (`type Cents = i64`) and custom `ColumnType` newtypes to carry `#[linqr(val)]`, and prevents external types (`uuid::Uuid`, `chrono`, `time`) from behaving identically to built-in columns behind optional Cargo features. At the same time, `ColumnType::to_scalar` is infallible, leaving types with finer precision than `Scalar` (such as nanosecond timestamps) unable to refuse unrepresentable values cleanly.

In `linqr-rules`, `#[rules]` lowers each domain method twice: once against `Val<T>` proxy fields for unadorned closures and once through `q!`. The `Val<T>` expansion requires `IntoRuleProxy` conversion glue, rejects plain literals in `if` and `match` value branches (`if self.vip { 0 } else { self.fee }`), and replays the rule's internal branches on every outer concolic probe.

## Decision

1. **Trait-driven field dispatch and fallible scalar encoding.**
   - Add `EncodeError` and `ColumnType::try_to_scalar(&self) -> Result<Scalar, EncodeError>` (defaulting to `Ok(self.to_scalar())`) symmetric with `DecodeError` and `try_from_scalar`.
   - Implement `Field` for every built-in column type (`bool` as a two-state native dimension, all scalar and `Option<T>` columns as single-leaf `Val<Self>` fields, and `AsVal<T>` for `#[linqr(val)]`).
   - Remove type-name string classification from `#[derive(Queryable)]`: every struct field delegates through `<FieldTy as Field>`, and `ConcolicEntity` is gated by a const-evaluated `{ <Self as Queryable>::STATIC_STATES <= MAX_STATIC_BRANCH_STATES }` bound covering both boolean and enum dimensions.
   - Implement `std::ops::Not` on `Val<bool>` so `!p.flag` behaves identically across native Rust, unadorned closures, and `q!`.
   - Expose optional, off-by-default Cargo features on `linqr` (`uuid`, `chrono`, `time`) mapping `uuid::Uuid`, `chrono::NaiveDate`, `chrono::DateTime<Utc>`, `time::Date`, and `time::OffsetDateTime` onto `ColType::Uuid`, `ColType::Date`, and `ColType::Timestamp`, refusing sub-microsecond instants via `try_to_scalar`. Default builds keep `linqr` depending on `linqr-macros` alone.

2. **Single-pass AST lowering for `#[rules]`.**
   - `#[rules]` already has the method's syntax tree and emits `__linqr_q_<method>` through `q!`.
   - The proxy method for unadorned closures lowers through that same `q!` helper, importing the resulting `ExprId` into the active concolic `PlanArena` (`Val::new(id)` for value columns, `driver_decide(id)` for `bool`, or enum projection).
   - Remove `IntoRuleProxy`. Multi-branch `if` and `match` value methods with plain literals compile once and contribute a single expression node rather than multiplying outer concolic replay paths.

## Consequences

- Type aliases, custom `ColumnType` implementations, and feature-gated ecosystem value types work as ordinary fields in `#[derive(Queryable)]` without special attributes.
- Domain methods under `#[rules]` accept idiomatic multi-branch Rust expressions across `&T`, unadorned closures, and `q!` with one lowering path and lower capture cost.
- `cargo tree -p linqr -e normal` with default features remains `linqr-macros` only.
