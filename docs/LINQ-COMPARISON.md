# From .NET LINQ to LinqR

If you know `Where` and `Select`, start with the same question in Rust.
Then [compare operators](#sequence-operators) or check
[what changes when you port a query](#semantic-differences-that-matter-in-a-port).

## One query in both APIs

Is any ticket open?

```csharp
bool anyOpen = tickets.Any(t => t.Open);
```

<!-- example: any -->
```rust
let any_open = tickets.query(|t| t.open).exists().run()?;
```

Now take the first ten open tickets in ID order. In C#, a function can
apply the same chain to different sources.

```csharp
static IQueryable<long> FirstOpenIds(IQueryable<Ticket> source) =>
    source.Where(t => t.Open).OrderBy(t => t.Id).Take(10).Select(t => t.Id);

var ids = await FirstOpenIds(db.Tickets).ToListAsync();
```

In Rust, save the chain as a value. Apply it to a vector for a local
test and to a table for the application. Attach a monitor to display
each ID as SQLite returns it.

<!-- example: first_ids -->
```rust
let open = Ticket::filter(|t| t.open);
let first_open_ids = open.order_by(|t| t.id).take(10).select(|t| t.id);
let ids = tickets.apply(&first_open_ids).run()?;
sqlite
    .apply(&first_open_ids)
    .monitor(Monitor::new().on_item(|id: &i64, _| show_id(*id)))
    .await?;
```

For the same tickets, both runs return the same IDs in the same order.
[Run a complete example](wiki/Follow-a-count.md).

## Query model and developer experience

| Capability | .NET LINQ 11 | LinqR 0.2.0-rc.2 |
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
| Project fields, calculations or dynamic subsets | `Select` | Scalar, tuple and record projections. | `select` into fields, tuples, computed scalars, `#[derive(Projection)]` structs, or runtime `ScalarRow` (`select_fields`). |
| Sort, windows & keyset seek | `OrderBy`, `ThenBy`, `Skip`, `Take` | Basic paging commonly translates. | `order_by`, `skip`, `take`, `top(n, ..)`, `bottom(n, ..)`, and stateless keyset `.seek_after(cursor, limit)`. |
| Distinct | `Distinct`, `DistinctBy` | Common SQL/MongoDB translations. | `.distinct()` across collections, SQLite, PostgreSQL, JsonDoc, and MongoDB (`Feed` refuses upfront). |
| Quantifiers & key lookup | `Any`, `All`, `Count`, `FirstOrDefault`, `Find` | Translate subject to provider. | `exists`, `every`, `none`, `at_least(n)`, `is_unique`, `count`, `one`, and `HasKey` `.find(key)`. |
| Numeric and multi-measure reduction | `Sum`, `Average`, `Min`, `Max` | Fixed aggregates translate. | `sum` (associative `i128`/`u128` for ints; checked `Decimal` & `f64`), `avg`, `min`, `max`, and single-pass `summarize` across collections, `Feed`, and all database providers. |
| Group | `GroupBy`, `ToLookup` | Common grouped scalar aggregates translate. | Portable `group_by(..).select(..)` pushes down server-side across SQLite, PostgreSQL, JsonDoc, and MongoDB; member-retaining `Groups` / `g.rows()` run in memory. |
| Inner, left & semi-joins | `Join`, `LeftJoin`, `Any` subqueries | Equijoins and `LEFT JOIN` translate. | Composite-key `inner_join` / `.join`, `left_join` (`NullableRow<R>`), `.with` / `.without` / `.has` / `.lacks` (plus `Rel<A, B>` `has_rel` / `lacks_rel` and qualified `having`) across collections, SQLite, PostgreSQL, JsonDoc, and MongoDB. |

## Semantic differences that matter in a port

- **Getting one row.** `one()` returns the first match, if any. Use `is_unique()` to ask whether exactly one row matches. For a repeatable first row, order by a key that breaks ties.
- **Missing values.** Two missing values compare equal. Ordered comparisons involving a missing value return false, even for `<=`. Ascending sorts place missing values first.
- **Composition.** A filter after `take(n)` sees only those `n` rows. In `query(a).query(b).or(c)`, the last two predicates form a single stage, giving `a && (b || c)`.
- **Capture.** An ordinary closure may run several times as LinqR explores its decisions. Use `q!` for a predicate with many independent branches. The [query guide](QUERY.md) explains the capture budget.
- **Pushdown.** A provider can refuse a calculation it cannot implement faithfully. For example, headless SQLite refuses Unicode case conversion and checked arithmetic. Check the [provider matrix](PROVIDERS.md) before choosing a source.
