# Read a compiler error

[Query reference](QUERY.md) · [Operator quicksheet](QUICKSHEET.md) · [Run-time errors](PROVIDERS.md#errors)

LinqR checks a query when it compiles. A misspelled column, a value of the
wrong type or a terminal the source cannot run stops the build. Several of
those errors name types that the derive generates, which makes them hard to
read the first time.

This page lists the errors a new project meets most often. Each one is quoted
from a [recorded case](VERIFICATION.md#test-coverage), and each fix compiles and
runs with the documentation tests. The examples use a `Product` row with an
integer `price` and the Boolean columns `available` and `adult_only`.

| The compiler says | What happened |
| --- | --- |
| the method `run` exists … but its trait bounds were not satisfied | [The source answers only with `.await`](#the-source-answers-only-with-await) |
| a filter closure must return `bool` | [The filter returns a column](#the-filter-returns-a-column) |
| type annotations needed | [A `q!` saved in a variable has no row type](#a-q-saved-in-a-variable-has-no-row-type) |
| `linqr::explicit::Cap<'_, &str>` cannot be used as a query value of type `i64` | [A value has a different type from its column](#a-value-has-a-different-type-from-its-column) |
| no method named `prise` found for struct `ProductFields` | [A column name is misspelled](#a-column-name-is-misspelled) |
| the trait bound `OpaqueId: linqr::expression::Ordered` is not satisfied | [A type has no order](#a-type-has-no-order) |
| q!: … is not supported in a query predicate | [`q!` cannot translate the expression](#q-cannot-translate-the-expression) |
| … is not a query value | [A projection has more than eight values](#a-projection-has-more-than-eight-values) |
| mismatched types, with a tuple where you expected the row | [A saved plan changes the row type](#a-saved-plan-changes-the-row-type) |
| evaluation panicked: Option<Nested> requires … | [An optional nested struct has only optional fields](#an-optional-nested-struct-has-only-optional-fields) |
| Queryable: a struct takes no #[linqr(..)] option | [A table name was put on the entity](#a-table-name-was-put-on-the-entity) |

## The source answers only with `.await`

<!-- recorded: core/linqr/tests/ui/sync_run_without_terminal_on_async_only_source -->
```text
error[E0599]: the method `run` exists for struct `Query<AsyncTickets, Ticket>`, but its trait bounds were not satisfied
47 |     let _ = AsyncTickets.query(|t| t.open).run();
   = note: the following trait bounds were not satisfied:
           `AllOp<Ticket, WholeRow>: QuestionSync<AsyncTickets, (), linqr::AsyncAdapter>`
```

`.run()` answers on the calling thread, and this source cannot. The bound it
lacks is `QuestionSync`. A `Feed`, a SQLx handle and `Mongo` answer only
asynchronously. Use `.await?` there. Collections, `linqr-sqlite`,
`linqr-jsondoc`, `MongoSync` and directory scans accept both.

<!-- example: diagnostic_await -->
```rust
let available = Feed::replay(products).query(|p| p.available).await?;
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
let priced = Product::plan().query(|p| p.price > 0);
```

## A `q!` saved in a variable has no row type

<!-- recorded: core/linqr/tests/ui/q_bound_to_let_needs_type -->
```text
error[E0282]: type annotations needed
4 |     let cheap = q!(|p| p.price < 300);
  |                 ^^^^^^^^^^^^^^^^^^^^^ cannot infer type
```

Inside `.query(..)` the row type comes from the source. A `q!` on its own has
none. Name the type before the closure. The result is a filter you can reuse.

<!-- example: diagnostic_named -->
```rust
let cheap = q!(Product => |p| p.price < 300);
let count = products.query(&cheap).count().run()?;
```

## A value has a different type from its column

<!-- recorded: core/linqr/tests/ui/type_mismatch -->
```text
error[E0277]: `linqr::explicit::Cap<'_, &str>` cannot be used as a query value of type `i64`
4 |     let _ = Product::plan().query(q!(|p| p.price >= "cheap"));
  = note: inside `q!`, a captured Rust value must have the same type as the column it meets
```

`Cap` is a Rust value that `q!` captured. Here a string meets an integer
column. LinqR converts nothing implicitly, so compare the column with a value
of its own type.

<!-- example: diagnostic_value -->
```rust
let minimum = 100;
let at_least = Product::plan().query(q!(|p| p.price >= minimum));
```

## A column name is misspelled

<!-- recorded: core/linqr/tests/ui/unknown_column -->
```text
error[E0599]: no method named `prise` found for struct `ProductFields` in the current scope
4 |     let _ = Product::plan().query(q!(|p| p.prise >= 100));
help: there is a method `price` with a similar name
```

`ProductFields` is the accessor type that `#[derive(Queryable)]` generates
for `q!`. Each column is a method on it, which is why the compiler speaks of a
method. Take its suggestion.

## A type has no order

<!-- recorded: core/linqr/tests/ui/unordered_type -->
```text
error[E0277]: the trait bound `OpaqueId: linqr::expression::Ordered` is not satisfied
28 |     let _ = Record::plan().query(q!(|r| r.tag >= OpaqueId(1)));
```

`<`, `<=`, `>` and `>=` need a type that implements `OrdSem` (`Ordered`). A
custom column type without `OrdSem` supports only equality (`==` and `!=`).

<!-- example: diagnostic_flag -->
```rust
let adults = Product::plan().query(q!(|p| p.adult_only));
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

`q!` rewrites the expression when it compiles. It cannot see inside a function
that takes column values, and it has no `as` conversion. Write the calculation
in the predicate and compare each column in its own type. The
[frontend table](QUERY.md#differences-between-the-frontends) lists what each
form accepts.

<!-- example: diagnostic_inline -->
```rust
let half_price = Product::plan().query(q!(|p| p.price / 2 >= 100));
let above_five = Product::plan().query(q!(|p| p.price > 5));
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

let briefs = products.select(|p| Brief(p.id, p.price)).run()?;
```

## A saved plan changes the row type

<!-- recorded: core/linqr/tests/ui/detached_projection_output -->
```text
error[E0308]: mismatched types
9 |     let _: Vec<Reading> = data.apply(&reversed).all().run().unwrap();
  = note: expected struct `Vec<Reading>`
             found struct `Vec<(i64, i64)>`
```

The saved plan ends in `select`, so applying it returns what it selects.
Annotate that type, or leave the annotation out.

<!-- example: diagnostic_saved -->
```rust
let prices = Product::plan().select(|p| (p.id, p.price));
let rows: Vec<(u64, i64)> = products.apply(&prices).run()?;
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

## A table name was put on the entity

<!-- recorded: core/linqr/tests/ui/storage_name_on_entity -->
```text
error: Queryable: a struct takes no #[linqr(..)] option; where an entity is stored is decided by an adapter, through that adapter's own attribute
5 | #[linqr(table = "people")]
```

The core knows nothing about storage. A relational adapter reads
`#[relational(..)]` from `linqr-store`, written above the derive.
[Map existing data](PROVIDERS.md#map-existing-data) lists its options.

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
