# Coming from .NET LINQ

This guide compares C# LINQ and LinqR side by side using the four tickets from the [README](../README.md).

Here is the opening count of open, unassigned tickets in C# and in Rust:

```csharp
var count = tickets.Count(t => t.Open && t.Assignee == null);
```

<!-- example: net_count -->
```rust
let count = tickets.query(|t| t.open && t.assignee.is_none()).count()?;
```

Both return 2 (tickets 41 and 43):

| Ticket | Open | Assignee | Points |
| ---: | :---: | --- | ---: |
| 41 | Yes | — | 3 |
| 42 | Yes | Jo | 8 |
| 43 | Yes | — | 13 |
| 44 | No | — | 21 |

[Run the example](wiki/Run-the-example.md) · [Compare query models](#query-model-and-developer-experience) · [Look up an operator](#sequence-operators) · [Migration notes](#semantic-differences-that-matter-in-a-port)

## How LinqR replaces `Expression<Func<T, bool>>` (and what it is not)

In .NET, `IQueryable<T>` captures a lambda as a runtime `Expression` tree and translates it inside the provider, which can fail at runtime or silently fall back to client evaluation if you call an unsupported C# method.

LinqR takes a different approach in Rust:

- `#[derive(Queryable)]` generates a typed proxy whose fields are `Val<T>` handles rather than plain Rust values. Ordinary closures (`|t| t.open && t.points >= 8`) are type-checked at compile time against supported proxy operations (unsupported methods fail to compile rather than failing at runtime), and LinqR traces closure branches into a logical plan while binding captured Rust variables as parameters.
- For predicates with many independent branches or compile-time single-pass AST lowering without closure replay, use `q!(|t| ...)`.
- LinqR is a typed query, verification, and streaming engine, not a change-tracking ORM: there is no `DbContext`, `Add`/`Update`/`SaveChanges`, or migrations. You keep your own pools, transactions, and writes (`sqlx`, `rusqlite`, `mongodb`), and attach a handle such as `Postgres::pool(&pool).table_named::<Ticket>("tickets")` or `Sqlite::in_memory()?.create_table::<Ticket>()?`.

A few Rust-specific conventions to expect upfront:

- `Where` is named `query` because `where` is a Rust keyword.
- Collection queries return `Vec<&T>` (borrowing from the slice/`Vec`), while database and stream queries return owned `Vec<T>`. Call `.collect::<Vec<Ticket>>()` or `.into_source()` when you need owned values from a collection.
- Synchronous terminals return a typed `Result` directly and asynchronous terminals yield one on `.await` (`EvalError` for collections, `StorageError` for databases); in examples or `main()`, `Result<(), Box<dyn std::error::Error>>` accepts both.
- Base collections and tables are queried by borrow (`table.query(..)`), whereas handles returned by `.scoped(..)`, `.under(..)`, or `.under(&guard.on(&ctx))` are values; borrow them as `(&tenant).query(..)` to run more than one query on the same handle.

## Filtering, sorting, and taking rows

Filter for open tickets, sort by points descending, take the first two, and return their IDs:

```csharp
var open = tickets.Where(t => t.Open);
var ids = open.OrderByDescending(t => t.Points).Take(2).Select(t => t.Id).ToList();
```

<!-- example: net_ids -->
```rust
let open = tickets.query(|t| t.open);
let ids = open.order_by(|t| t.points.desc()).take(2).select(|t| t.id).all()?;
```

Both return `[43, 42]` (ticket 44 has 21 points, but it is closed). Execution is deferred in both: `Where` and `query` build the query, and `ToList()` or `all()` executes it.

## Grouping and summing

Group tickets by `open` and sum the points in each group:

```csharp
var totals = tickets.GroupBy(t => t.Open).Select(g => (g.Key, g.Sum(t => t.Points))).ToList();
```

<!-- example: net_totals -->
```rust
let totals = tickets.group_by(|t| t.open).select(|g| (g.key(), g.points.sum())).all()?;
```

This produces 24 points for open tickets and 21 for closed tickets.

## Joining two collections

Suppose ticket 41 has two replies and ticket 44 has one. Joining open tickets to replies by ticket ID counts the two replies on ticket 41:

```csharp
var repliesToOpen = open.Join(replies, t => t.Id, r => r.TicketId, (t, r) => r).Count();
```

<!-- example: net_replies -->
```rust
let open = tickets.query(|t| t.open);
let replies_to_open = open.join(replies.on(|t, r| t.id == r.ticket_id)).count()?;
```

## Reusing a rule across queries

When you need both a badge count and the matching list, C# reuses a `Where` sequence bound to `tickets`:

```csharp
var waiting = tickets.Where(t => t.Open && t.Assignee == null);

var badge = waiting.Count();
// result: 2

var queue = waiting.ToList();
// result: tickets 41 and 43
```

Use `Ticket::rule` to name the condition. Bind it with `on` for either answer.

<!-- example: net_waiting -->
```rust
let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());

let badge = waiting.on(&tickets).count()?;
// result: 2

let queue = waiting.on(&tickets).all()?;
// result: tickets 41 and 43
```

## Saving a complete question

With EF Core, querying a database means calling an async terminal on a `DbSet`:

```csharp
var stored = await db.Tickets.CountAsync(t => t.Open && t.Assignee == null);
```

In LinqR, you can call `count()` on a rule to build a reusable question, then pass it to both a `Vec` and a [SQLite table](wiki/Follow-a-count.md):

<!-- example: net_ask -->
```rust
let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
let reviews = waiting.count();

let local = tickets.ask(&reviews)?;
// result: 2

let stored = table.ask(&reviews).await?;
// result: 2
```

`Ticket::rule` freezes the current inputs. `waiting.count()` borrows the rule, so you can still use `waiting.matches(&ticket)?` to test a single ticket.

## Refreshing a saved query on change signals

If your application emits a signal whenever a ticket changes, `follow` re-runs the saved question on each signal and suppresses unchanged values ([full recipe](SCENARIOS.md#19-render-a-total-and-follow-updates)):

<!-- example: net_watch -->
```rust
use futures_util::TryStreamExt;
use linqr_stream::Follow;

let mut counts = table.follow(signals).ask(&reviews);
while let Some(n) = counts.try_next().await? {
    show_badge(n);
}
```

The stream emits 2 initially, emits 1 after Jo picks up ticket 41, and stays quiet on later edits that leave the count at 1.

## Classifying a single row edit

When an update carries both the old and new versions of a row, `Delta::matching` reports whether the edit moved the row into or out of a rule:

<!-- example: net_exit -->
```rust
let change = Delta::matching(&waiting, Some(&before), Some(&after))?;
// result: Some(Delta::Exited(&before))
```

Giving ticket 41 an owner removes it from `waiting`. Swapping `before` and `after` returns `Some(Delta::Entered(_))`.

## Diffing two rules

Back on the original four tickets (before Jo picked up 41), suppose the team proposes reviewing every open ticket worth at least 8 points, regardless of assignee. In C#, `Except` compares the resulting IDs:

```csharp
var proposed = open.Where(t => t.Points >= 8);
var added = proposed.Select(t => t.Id).Except(waiting.Select(t => t.Id)).ToList();
```

In LinqR, `except` computes the difference between the filters themselves:

<!-- example: net_diff -->
```rust
let proposed = Ticket::rule(|t| t.open && t.points >= 8);
let joining = proposed.except(&waiting);
let leaving = waiting.except(&proposed);
```

Applying those derived rules to the backlog shows which tickets move:

<!-- example: net_moves -->
```rust
let added = tickets.query(joining.test()).select(|t| t.id).all()?;
// result: [42]

let removed = tickets.query(leaving.test()).select(|t| t.id).all()?;
// result: [41]
```

The count remains 2 even though ticket 42 enters and ticket 41 leaves.

## Synthesizing a counterexample without data

If you lower the threshold from 8 points to 7, both rules select tickets 42 and 43 on the current backlog. With the optional [`verify` feature](wiki/Test-a-rule.md#asking-for-a-counterexample), LinqR can synthesize a row that separates the two filters without reading any data:

<!-- example: net_witness -->
```rust
let broader = Ticket::rule(|t| t.open && t.points >= 7);
let difference = broader.except(&proposed);
if let Some(t) = difference.is_satisfiable().materialize()? {
    assert!(t.open && t.points == 7);
}
```

`materialize()` produces an open, 7-point ticket that only `broader` admits. Check [the verifier outcome](wiki/Test-a-rule.md#interpreting-none-from-materialize) when `materialize()` returns `None`, because unsupported expressions return `Unknown`.

## Exposing a text query console

With `linqr-codec` and `linqr-wire`, you can [register `Ticket` as `tickets`](wiki/Build-a-query-language.md) and accept the same count query as console text:

```text
tickets where open = true and assignee is null count
```

Evaluated against the four tickets, this returns `Count(2)`.

## Query model and developer experience

| Capability | .NET LINQ / EF Core | LinqR 0.3.0 |
| --- | --- | --- |
| Declare a row | Any CLR element type in local LINQ. Providers map supported types and members. | `#[derive(Queryable)]` on row structs (including >128-column structs and `Option<Nested>`) and unit enums. Storage names belong to the adapter (`#[relational(..)]`). |
| Author a query | Extension methods or C# query syntax. | Rust method chains with ordinary proxy closures or the explicit `q!` macro, including multi-row `q!(\|a, b\| ..)` joins. |
| Named predicate | Save a `Func<T,bool>` or `Expression<Func<T,bool>>`. | `Ticket::rule(\|t\| ..)` returns a composable `Rule<T>` (`&`, `\|`, `!`); `q!(T => \|x, arg: V\| ..)` builds a function that builds a rule per argument. |
| Reuse a complete query | `IQueryable<T>` retains its source; compiled queries cache shapes. | `T::plan()` describes stages without a source. `plan.on(source)` binds it to any compatible collection, database `Dataset`, or `Feed`. |
| Scope & govern a source | Compose a prefiltered source or EF Core model-level query filters. | `.scoped(..)` restricts rows before user stages. `.under(&permit)` also restricts how a query filters, sorts, and projects columns (including veiling). |
| Unified execution & streaming | Sync `Enumerable`, `IAsyncEnumerable` / `AsAsyncEnumerable()`, and EF Core `*Async` methods. | Collections return a `Result`. Async stores return a future. `.stream()` and `.chunks(n)` stream incrementally. |

## Sequence operators

| Capability | `Enumerable` / `AsyncEnumerable` | `Queryable` / EF Core | LinqR |
| --- | --- | --- | --- |
| Filter & Boolean algebra | `Where` | `Where` | `query`, `unless`, `when`, `when_some`, plus `Rule<T>` `and`, `or`, `&`, `\|`, `!` and single-row `matches`. Use `Delta::matching` for a pair. |
| Set membership (`IN`) & case-insensitive text | `ids.Contains(t.Id)`, `OrdinalIgnoreCase` | SQL `IN (...)`, `ILike` | `t.id.is_in(&ids)`, plus `ieq`, `icontains`, `istarts_with`, `iends_with`. |
| Project fields, calculations or dynamic subsets | `Select` | Scalar, tuple and record projections | `select` into fields, tuples, computed scalars, `#[derive(Projection)]` structs (replacing anonymous types), or runtime `ScalarRow` (`select_fields`). |
| Sort, windows & keyset seek | `OrderBy`, `ThenBy`, `Skip`, `Take` | Basic paging | `order_by(\|t\| (t.a, t.b.desc()))` (see multi-sort warning below), `skip`, `take`, `top(n, ..)`, `bottom(n, ..)`, and stateless keyset `.page(limit).after(cursor)`. |
| Distinct | `Distinct`, `DistinctBy` | SQL/MongoDB distinct | `.distinct()` across collections, SQLite, PostgreSQL, JsonDoc, MongoDB, Parquet, Redb, and Qdrant (`Feed` refuses upfront). |
| Materialize into maps & sets | `ToList`, `ToDictionary`, `ToHashSet` | `ToListAsync`, `ToDictionaryAsync` | `all` and `.collect::<Dest>()` into `Vec`, `VecDeque`, `HashSet`, `BTreeSet`, `HashMap`, `BTreeMap`, or `Groups`. |
| Quantifiers & key lookup | `Any`, `All`, `Count`, `FirstOrDefault`, `Find` | Translate subject to provider | `query(&ready).exists()`, `every(&ready)`, `none(&ready)`, `query(&ready).count()`, `at_least(n)`, `exactly(n)`, `first()` and `find(key)` for rows with `HasKey`. |
| Numeric and multi-measure reduction | `Sum`, `Average`, `Min`, `Max` | Fixed aggregates | `sum` (associative `i128`/`u128` for ints; checked `Decimal` & `f64`), `avg`, `min`, `max`, and single-pass `aggregate` across collections, `Feed`, and all database providers. |
| Group | `GroupBy`, `ToLookup` | Grouped scalar aggregates | Portable `group_by(..).select(..)` pushes down server-side across SQLite, PostgreSQL, JsonDoc, and MongoDB; member-retaining `Groups` / `g.rows()` run in memory. |
| Inner, left & semi-joins | `Join`, `LeftJoin`, `Any` subqueries | Equijoins and `LEFT JOIN` | Composite-key `join`, `left_join` (`NullableRow<R>`), `.with` / `.without` and per-parent `at_least`, `every` and `sum(value).above(n)` on a named `Rel<A, B>`. No `SelectMany` or EF `Include` graph loading; use explicit joins or separate queries. |

## Semantic differences that matter in a port

- Chained `order_by` reverses `OrderBy().ThenBy()`: in C#, `OrderBy(a).ThenBy(b)` makes `a` primary and `b` secondary. In LinqR, each `.order_by` is a stable sort over the previous stream, so `order_by(a).order_by(b)` makes `b` primary and `a` the tie-breaker. To match `OrderBy(a).ThenByDescending(b)`, pass a tuple in a single call: `.order_by(|t| (t.a, t.b.desc()))`.
- Two-valued missing values everywhere (including SQL): unlike raw SQL's three-valued `NULL` logic, LinqR matches C# LINQ to Objects across every backend: `None == None` is `true`, `None != Some(x)` is `true`, ordered comparisons involving `None` return `false` (including `<=`), and ascending sorts place `None` first. Compare optional columns to concrete values with `Some(...)` (e.g., `t.assignee == Some("Jo")`).
- `FirstOrDefault` vs `SingleOrDefault` / `First` / `Last`: `first()` matches `FirstOrDefault` (returns `Option`, never errors on >1 row). Use `exactly(1)` to check whether exactly one row matches, `.order_by(...).first()` for `Last` (reverse sort), or `take(2)` when you need to distinguish 0, 1, and >1 rows explicitly.
- A filter after `take(n)` sees only those `n` rows. Write alternatives together in `query(|t| a(t) || b(t))` or combine two saved rules with `&a | &b`.
- Closure capture and `q!`: LinqR may replay a plain closure to explore branches. Use `q!` for predicates with many independent branches; see the [query guide](QUERY.md#capture-a-predicate) for the capture budget.
- Strict provider pushdown: providers never silently pull rows to finish unsupported work in memory; instead they return `StorageError::Unsupported` (for example, `SqlxSqlite` without `linqr-sqlite`'s custom SQLite functions refuses Unicode case conversion and checked arithmetic). Check the [provider matrix](PROVIDERS.md#conformance-matrix) before moving a query to a database.
