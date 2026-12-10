# ADR 0011: Column types and their meaning

## Status

Accepted. Implemented for the types listed; the rest is on the roadmap.

## Context

Entities could hold `bool`, `u64`, `i64`, `String` and unit enums. That proves the design and
models no real application. The goal is every primitive type applications ordinarily store.

Adding a type is mostly a question of meaning. Each one has to compare, sort and round-trip the
same way in memory and on every engine, or be refused where an engine cannot do that.

Three types (instants, calendar days, UUIDs) have no portable form in the standard library, and
`linqr` depends on nothing but its own macros.

## Decision

1. **Storage classes, not one class per Rust type.** `i8`..`i32` and `u8`..`u32` are stored and
   compared as `i64`; `f32` as `f64`; `char` as a one-character string. The Rust type decides
   what is accepted and returned, the class decides how it is stored and compared.

2. **Floats have a total order and no non-finite values.** They compare by numeric value, and
   `-0.0` equals `0.0`. NaN and the infinities are not column values: a query that reads one is
   an error, in the data or as a bound value, in memory and on every adapter. The alternative,
   giving NaN a place in the order, has no agreement among engines (SQLite stores NaN as NULL,
   JSON has neither NaN nor infinity).

3. **Byte strings and UUIDs order byte-wise.** A prefix sorts before a longer string. A UUID's
   order is therefore the order of its canonical text.

4. **An instant is microseconds since the Unix epoch, UTC.** It has no time zone. A calendar day
   is a separate type, a count of days, and is not an instant.

5. **The core defines `Timestamp`, `Date` and `Uuid` itself.** They are small values with total
   encodings and no dependency. Types from date and UUID crates are to be mapped onto them by
   optional features, not by replacing them.

6. **An engine that cannot keep the meaning refuses.** MongoDB orders binary data by length
   before content, so its adapter refuses a sort by a byte string; its dates hold milliseconds,
   so it refuses a finer instant. Neither is approximated.

7. **Extension is by trait, not by a list in the derive.** `Timestamp`, `Date` and `Uuid` are
   columns because they implement `Field` and `ColumnType`. The derive's list of names covers
   only the standard library's scalar types.

8. **Not column types:** `usize` and `isize` (their width depends on the machine), `i128` and
   `u128` (no engine here stores them).

## Consequences

- Evidence: ten conformance capabilities over three new fixture entities, run on SQLite, the
  document engine and live MongoDB, with the filter-dropping and sort-reversing mutants required
  to fail them; `core/linqr/tests/types.rs` for both frontends, grouping and the value types.
- The `BytesOrder` case found that the reference evaluator did not order byte strings. The kit
  is what caught it.
- Decoding became typed in the MongoDB adapter: a double is refused where the value is not a
  float. Without that, accepting doubles would have hidden the integer overflow the adapter
  detects on projected values.
- The conformance kit compares rows by their column values, so a fixture entity needs no `Ord`.
  No type holding a float has one.
- `ColumnType::to_scalar` cannot fail, so a type with values that have no exact stored form
  cannot be a column yet. That excludes `std::time::Duration`, `SystemTime` and the nanosecond
  date-times of `chrono` and `time` until conversion can refuse a value.
- A stored value out of range for its Rust type panics when decoded. It should be an error.
- Arithmetic exists for `i64` only. Ordered comparison is not offered for text or bytes in a
  predicate, as before for `String`.
- The property tests do not generate these types.
