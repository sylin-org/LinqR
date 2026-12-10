# ADR 0004: Container inference and explicit scalar terminals

## Status

Accepted.

## Context

A query's result can be asked for in several shapes: all rows, the first row, a keyed map, a
count, a yes/no. Rust can pick an output from the destination type (`let v: Vec<_> = q.into()`),
which removes a family of terminal methods.

Pushed all the way, that inference would also cover `let n: usize = q.await?` and
`let b: bool = q.await?`. Those read poorly, and they are not containers for the same rows: a
count is `COUNT(*)` and an existence check is `EXISTS`, different queries with different cost.

## Decision

1. **The destination type selects among containers only.**
   - `Vec<Out>`: all rows.
   - `Option<Out>`: the first row; lowering appends `Take(1)`.
   - `HashMap<K, V>`: from a two-column projection.
   - `for row in query`: direct iteration over slice sources.

   Slice sources convert with `From` / `Into`. Driver-backed sources implement `IntoFuture`; the
   future is ready on first poll and is `Send + 'static`.

2. **Scalars are spelled out.** `.count()` and `.exists()` are methods. A slice answers with
   `usize` / `bool`; a provider handle answers with a future or a `Result`, as declared by its
   `Terminals` impl.

3. **Rows are decoded through one trait.** Every element type is a `FromRow`: the entity, a
   single column value, a tuple of up to six, or a `#[derive(Projection)]` struct.

4. **Blocking terminals exist for in-process providers.** `.to_vec()` and `.first()` are defined
   for every `DriverSource`.

## Consequences and evidence

- Awaiting into a scalar does not compile, and the diagnostic points to the remedy:
  `adapters/linqr-sqlite/tests/ui/usize_destination_removed.rs` ("a query cannot be awaited into
  `usize`", with a note naming `.count()` and `.exists()`).
- A windowed count counts the window, and a windowed existence check respects the offset, on both
  providers (`WindowedCount` and `WindowedExists` conformance capabilities; the offset-ignoring
  mutant fails both).
- Container destinations, iteration and `Send` futures inside spawned tasks are exercised in
  `integration/tests/ergonomics.rs` and `integration/tests/unified.rs`; projection shapes in
  `integration/tests/portability.rs` (`select_one_value_tuples_and_named_projection_structs`).
- Cost: a destination must be nameable. `let rows = db.query(..).await?` does not compile without
  a type; `.all()` and `.one()` pin the container where an annotation is inconvenient.
- Cost: the futures are immediately ready because both providers are in-process. A networked
  provider will need a real future type; `DriverSource` is synchronous today and will change with
  the first such provider.
