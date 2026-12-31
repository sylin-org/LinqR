# Read a compiler error

[Query reference](QUERY.md) · [Operator quicksheet](QUICKSHEET.md) · [Run-time errors](PROVIDERS.md#errors)

LinqR type-checks queries at compile time, so misspelled columns, mismatched value types, or unsupported sync calls fail the build. Because several diagnostics mention generated helper types, this reference maps the most common compiler messages to their causes and fixes.

Each message is quoted from a [recorded UI test](VERIFICATION.md#test-coverage), and every fix below runs under `linqr-doc-tests`. The product examples use an integer `price` and Boolean `available` and `adult_only` fields.

| The compiler says | What happened |
| --- | --- |
| the `?` operator can only be applied to values that implement `Try` | [The source answers only with `.await`](#the-source-answers-only-with-await) |
| `Query<…>` is not a future | [Choose an answer before awaiting](#choose-an-answer-before-awaiting) |
| no method named `matches` found for struct `Plan<i64>` | [Test a row before adding a window](#test-a-row-before-adding-a-window) |
| a filter closure must return `bool` | [The filter returns a column](#the-filter-returns-a-column) |
| type annotations needed | [A `q!` saved in a variable has no row type](#a-q-saved-in-a-variable-has-no-row-type) |
| `linqr::explicit::Cap<'_, &str>` cannot be used as a query value of type `i64` | [A value has a different type from its column](#a-value-has-a-different-type-from-its-column) |
| no method named `prise` found for struct `ProductFields` | [A column name is misspelled](#a-column-name-is-misspelled) |
| the trait bound `OpaqueId: linqr::expression::Ordered` is not satisfied | [A type has no order](#a-type-has-no-order) |
| q!: … is not supported in a query predicate | [`q!` cannot translate the expression](#q-cannot-translate-the-expression) |
| … is not a query value | [A projection has more than eight values](#a-projection-has-more-than-eight-values) |
| mismatched types, with a tuple where you expected the row | [A saved plan changes the row type](#a-saved-plan-changes-the-row-type) |
| evaluation panicked: Option<Nested> requires … | [An optional nested struct has only optional fields](#an-optional-nested-struct-has-only-optional-fields) |
| duplicate `crate` option | [The library path was set twice](#the-library-path-was-set-twice) |
| unknown #[linqr(..)] struct option | [A table name was put on the entity](#a-table-name-was-put-on-the-entity) |

## The source answers only with `.await`

<!-- recorded: core/linqr/tests/ui/async_answer_requires_await -->
```text
error[E0277]: the `?` operator can only be applied to values that implement `Try`
46 |     let _ = AsyncTickets.query(|t| t.open).all()?;
note: this implements `Future` and its output type supports `?`, but the future cannot be awaited in a synchronous function
```

An async source returns a future. Await its terminal in an async function.
A synchronous caller needs an executor supplied by the application or a
synchronous source. Collections, JSON documents, directory scans and
`MongoSync` return results directly, even in an async function.

<!-- example: diagnostic_await -->
```rust
let available = Feed::replay(products).query(|p| p.available).all().await?;
```

## Choose an answer before awaiting

<!-- recorded: core/linqr/tests/ui/query_needs_a_terminal -->
```text
error[E0277]: `Query<&[i64], i64, WholeRow, &[i64]>` is not a future
4 |     let _ = rows.query(|r| *r > 0).await;
```

Choose a terminal such as `count` or `all`. A slice answers directly.
An asynchronous source returns a future from the terminal.

<!-- example: diagnostic_terminal -->
```rust
let numbers = [-1_i64, 1, 2, 3];
let rows = numbers.as_slice();
let count = rows.query(|r| *r > 0).count()?;
```

## Test a row before adding a window

<!-- recorded: core/linqr/tests/ui/window_is_not_a_rule -->
```text
error[E0599]: no method named `matches` found for struct `Plan<i64>` in the current scope
6 |     let _ = first_two.matches(&1);
```

A rule can decide whether a single number qualifies. Whether it appears
among the first two matches also depends on the other numbers and their
order. Keep the rule for `matches` and give the window a source.

<!-- example: diagnostic_window -->
```rust
let positive = i64::rule(|n| *n > 0);
let first_two = positive.take(2);
assert!(positive.matches(&3)?);
assert_eq!(first_two.on(rows).all()?, [&1, &2]);
```

## The filter returns a column

<!-- recorded: core/linqr/tests/ui/filter_returns_non_bool -->
```text
error[E0277]: a filter closure must return `bool`, or be written with `q!(|p| ..)`; this one returns `Val<i64>`
4 |     let _ = Product::plan().query(|p| p.price);
```

`Val<i64>` is how a plain closure sees an `i64` column. A filter needs a
condition on that column.

<!-- example: diagnostic_bool -->
```rust
let priced = Product::rule(|p| p.price > 0);
```

## A `q!` saved in a variable has no row type

<!-- recorded: core/linqr/tests/ui/q_bound_to_let_needs_type -->
```text
error[E0282]: type annotations needed
4 |     let cheap = q!(|p| p.price < 300);
  |                 ^^^^^^^^^^^^^^^^^^^^^ cannot infer type
```

Inside `.query(..)`, the row type comes from the source. For a reusable condition, `Product::value` supplies it.

<!-- example: diagnostic_named -->
```rust
let cheap = Product::value(q!(|p| p.price < 300));
let count = products.query(&cheap).count()?;
```

## A value has a different type from its column

<!-- recorded: core/linqr/tests/ui/type_mismatch -->
```text
error[E0277]: `linqr::explicit::Cap<'_, &str>` cannot be used as a query value of type `i64`
4 |     let _ = Product::plan().query(q!(|p| p.price >= "cheap"));
  = note: inside `q!`, a captured Rust value must have the same type as the column it meets
```

`Cap` wraps a Rust value captured by `q!`. Because LinqR does not implicitly coerce types, compare `p.price` with an `i64`:

<!-- example: diagnostic_value -->
```rust
let minimum = 100;
let at_least = Product::rule(q!(|p| p.price >= minimum));
```

## A column name is misspelled

<!-- recorded: core/linqr/tests/ui/unknown_column -->
```text
error[E0599]: no method named `prise` found for struct `ProductFields` in the current scope
4 |     let _ = Product::plan().query(q!(|p| p.prise >= 100));
help: there is a method `price` with a similar name
```

`ProductFields` is the accessor struct generated by `#[derive(Queryable)]` for `q!`, where each column becomes a method. Fix the column name as suggested.

## A type has no order

<!-- recorded: core/linqr/tests/ui/unordered_type -->
```text
error[E0277]: the trait bound `OpaqueId: linqr::expression::Ordered` is not satisfied
27 |     let _ = Record::plan().query(q!(|r| r.tag >= OpaqueId(1)));
```

`<`, `<=`, `>` and `>=` need a type that implements `OrdSem` (`Ordered`). A
custom column type without `OrdSem` supports only equality (`==` and `!=`):

<!-- example: diagnostic_flag -->
```rust
let exact = Record::rule(q!(|r| r.tag == OpaqueId(1)));
```

## `q!` cannot translate the expression

<!-- recorded: core/linqr/tests/ui/opaque_function -->
```text
error: q!: a function call on column values (pass the row itself to a predicate helper instead) is not supported in a query predicate
5 |     let _ = Product::plan().query(q!(|p| discounted(p.price) >= 100));
```

<!-- recorded: core/linqr/tests/ui/unsupported_syntax -->
```text
error: q!: this expression form is not supported in a query predicate
4 |     let _ = Product::plan().query(q!(|p| (p.price as u64) > 5));
```

`q!` translates its body at compile time, so it cannot inspect arbitrary helper functions on column values or `as` casts. Inline the arithmetic and compare each column in its own type (see the [frontend table](QUERY.md#differences-between-the-frontends) for supported syntax):

<!-- example: diagnostic_inline -->
```rust
let half_price = Product::rule(q!(|p| p.price / 2 >= 100));
let above_five = Product::rule(q!(|p| p.price > 5));
```

## A projection has more than eight values

<!-- recorded: core/linqr/tests/ui/projection_wrong_shape -->
```text
error[E0277]: `(Val<u64>, Val<u64>, Val<i64>, Val<i64>, bool, bool, Val<linqr_fixture::Tier>, Val<bool>, Val<i64>)` is not a query value
   = note: sort keys, group keys, and projections take up to eight values; for more, use a `#[derive(Projection)]` struct
```

A tuple projection, group key, or sort key holds up to eight values. Declare
a struct for a wider row and give it as many fields as you need.

<!-- example: diagnostic_projection -->
```rust
#[derive(Projection)]
struct Brief { id: u64, price: i64 }

let briefs = products.select(|p| Brief(p.id, p.price)).all()?;
```

## A saved plan changes the row type

<!-- recorded: core/linqr/tests/ui/detached_projection_output -->
```text
error[E0308]: mismatched types
9 |     let _: Vec<Reading> = reversed.on(&data).all().unwrap();
  = note: expected struct `Vec<Reading>`
             found struct `Vec<(i64, i64)>`
```

When a saved plan ends in `select`, applying it returns the projected row type rather than the source entity (here `(i64, i64)` instead of `Reading`). Match the type annotation to the projection or omit it:

<!-- example: diagnostic_saved -->
```rust
let prices = Product::plan().select(|p| (p.id, p.price));
let rows: Vec<(u64, i64)> = prices.on(&products).all()?;
```

## An optional nested struct has only optional fields

<!-- recorded: core/linqr/tests/ui/optional_all_nullable_struct -->
```text
error[E0080]: evaluation panicked: Option<Nested> requires the nested Queryable struct to contain at least one non-nullable column so None and Some(..) remain distinct
8 | #[derive(Queryable)]
```

A stored row must tell `None` from a `Some` whose fields are all `None`. Give
the nested struct one required field.

<!-- example: diagnostic_nested -->
```rust
#[derive(Queryable)]
struct Profile { verified: bool, note: Option<String> }

#[derive(Queryable)]
struct User { id: u64, profile: Option<Profile> }
```

## The library path was set twice

<!-- recorded: core/linqr/tests/ui/duplicate_crate_path -->
```text
error: duplicate `crate` option in #[linqr(..)]
5 | #[linqr(crate = "linqr")]
```

Keep one `#[linqr(crate = path)]` on each derived type. If a facade already
supplies the path, remove the additional option on the model.

## A table name was put on the entity

<!-- recorded: core/linqr/tests/ui/storage_name_on_entity -->
```text
error: unknown #[linqr(..)] struct option. Specify storage names through the adapter's own attribute
5 | #[linqr(table = "people")]
```

`linqr` itself knows nothing about storage layouts. Relational adapters read `#[relational(..)]` from `linqr-store`, placed above `#[derive(Queryable)]`; see [Map existing data](PROVIDERS.md#map-existing-data).

<!-- recorded: storage/linqr-store/tests/ui/below_the_derive -->
```text
error: #[relational] goes above `#[derive(Queryable)]` on the same struct
```

<!-- example: diagnostic_table -->
```rust
#[relational(table = "people")]
#[derive(Queryable)]
struct Person { id: u64 }
```

## When the build passes and the query is still refused

An expression that compiles can still be refused when LinqR captures it or when
a source cannot run it. Those are run-time errors with their own types. See the
[capture limits](QUERY.md#capture-a-predicate) and the
[four kinds of storage error](PROVIDERS.md#errors).
