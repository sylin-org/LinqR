# .NET LINQ and LinqR capability matrix

LinqR is a native query engine for Rust. This comparison follows a query
from the expression a developer writes to the work each source performs.
For a port, start with [one query in both APIs](#one-query-in-both-apis)
and check the [semantic differences](#semantic-differences-that-matter-in-a-port).

## Query model and developer experience

| Capability | .NET LINQ 11 | LinqR 0.2.0-rc.1 |
| --- | --- | --- |
| Declare a row | Any CLR element type in local LINQ. Providers map supported types and members. | `#[derive(Queryable)]` on row structs (including >128-column structs and `Option<Nested>`) and unit enums. Storage names belong to the adapter. |
| Author a query | Extension methods or C# query syntax. | Rust method chains with ordinary proxy closures or the explicit `q!` / `filter!` macros, including multi-row `q!(\|a, b\| ..)` joins. |
| Named predicate | Save a `Func<T,bool>` or `Expression<Func<T,bool>>`. | `filter!(T => \|x\| ..)` returns a composable `Filter<T>` (`&`, `\|`, `!`); `q!(T => \|x, arg: V\| ..)` builds a reusable filter factory. |
| Reuse a complete query | `IQueryable<T>` retains its source; compiled queries cache shapes. | `T::plan()` describes stages without a source. `.apply(&plan)` binds it to any compatible collection, database `Dataset`, or `Feed`. |
| Scope & govern a source | Compose a prefiltered source or EF Core model-level query filters. | `.scoped(..)` restricts rows before user stages. `.permit(&permit)` can also restrict how a query uses columns. |
| Unified execution & observation | Sync `Enumerable` vs async `AsyncEnumerable` / EF Core `*Async` methods. | Every terminal returns a lazy `Exec`: `.await` works across all sources (zero Tokio in core), `.run()` executes synchronously on sync sources, and `.monitor(mon)` attaches a `Monitor`. |

## Sequence operators

| Capability | `Enumerable` / `AsyncEnumerable` | `Queryable` and provider examples | LinqR |
| --- | --- | --- | --- |
| Filter & Boolean algebra | `Where` | `Where` commonly translates. | `query`, `or`, `unless`, `when`, `when_some`, plus `Filter<T>` `&`, `\|`, `!` and single-row `matches` / `classify` / `transition`. |
| Project fields, calculations or dynamic subsets | `Select` | Scalar, tuple and record projections. | `select` into fields, tuples, computed scalars, `#[derive(Projection)]` structs, `.pluck(..)`, or runtime `ScalarRow` (`select_fields`). |
| Sort, windows & keyset seek | `OrderBy`, `ThenBy`, `Skip`, `Take` | Basic paging commonly translates. | `order_by`, `skip`, `take`, `top(n, ..)`, `bottom(n, ..)`, and stateless keyset `.seek_after(cursor, limit)`. |
| Distinct | `Distinct`, `DistinctBy` | Common SQL/MongoDB translations. | `.distinct()` across collections, SQLite, PostgreSQL, JsonDoc, and MongoDB (`Feed` refuses upfront). |
| Quantifiers & key lookup | `Any`, `All`, `Count`, `FirstOrDefault`, `Find` | Translate subject to provider. | `exists`, `every`, `none`, `at_least(n)`, `is_unique`, `count`, `one`, and `HasKey` `.find(key)`. |
| Numeric and multi-measure reduction | `Sum`, `Average`, `Min`, `Max` | Fixed aggregates translate. | `sum` (associative `i128`/`u128` for ints; checked `Decimal` & `f64`), `avg`, `min`, `max`, and single-pass `summarize` across collections, `Feed`, and all database providers. |
| Group | `GroupBy`, `ToLookup` | Common grouped scalar aggregates translate. | Portable `group_by(..).select(..)` pushes down server-side across SQLite, PostgreSQL, JsonDoc, and MongoDB; member-retaining `Groups` / `g.rows()` run in memory. |
| Inner, left & semi-joins | `Join`, `LeftJoin`, `Any` subqueries | Equijoins and `LEFT JOIN` translate. | Composite-key `inner_join` / `.join`, `left_join` (`NullableRow<R>`), `.with` / `.without` / `.has` / `.lacks` (plus `Rel<A, B>` `has_rel` / `lacks_rel` and qualified `having`) across collections, SQLite, PostgreSQL, JsonDoc, and MongoDB. |

## One query in both APIs

For a local collection, both APIs can express an open-ticket search in one line.

```csharp
bool anyOpen = tickets.Any(t => t.Open);
```

<!-- example: any -->
```rust
let any_open = tickets.query(|t| t.open).exists().run()?;
```

For the first ten open IDs, LinqR makes the reusable shape a typed plan value and observes delivery through `Monitor`:

```csharp
static IQueryable<long> FirstOpenIds(IQueryable<Ticket> source) =>
    source.Where(t => t.Open).OrderBy(t => t.Id).Take(10).Select(t => t.Id);

var ids = await FirstOpenIds(db.Tickets).ToListAsync();
```

<!-- example: first_ids -->
```rust
let first_open_ids = Ticket::plan().query(|t| t.open)
    .order_by(|t| t.id).take(10).select(|t| t.id);
let ids = tickets.apply(&first_open_ids).all().run()?;
(&sqlite)
    .apply(&first_open_ids)
    .all()
    .monitor(Monitor::new().on_item(|id: &i64, _| show_id(*id)))
    .await?;
```

The SQLite execution and the Vec collection return the same ordered IDs for equivalent data.

## Semantic differences that matter in a port

- **Getting one row.** `one()` returns the first match, if any. Use `is_unique()` to ask whether exactly one row matches. For a repeatable first row, order by a key that breaks ties.
- **Missing values.** Two missing values compare equal. Ordered comparisons involving a missing value return false, even for `<=`. Ascending sorts place missing values first.
- **Composition.** A filter after `take(n)` sees only those `n` rows. In `query(a).query(b).or(c)`, the last two predicates form a single stage, giving `a && (b || c)`.
- **Capture.** An ordinary closure may run several times as LinqR explores its decisions. Use `q!` for a predicate with many independent branches. The [query guide](QUERY.md) explains the capture budget.
- **Pushdown.** A provider can refuse a calculation it cannot implement faithfully. For example, headless SQLite refuses Unicode case conversion and checked arithmetic. Check the [provider matrix](PROVIDERS.md) before choosing a source.
