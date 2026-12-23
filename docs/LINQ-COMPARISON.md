# You came for LINQ. Here's why you might stay for LinqR.

Miss LINQ? Take the four tickets from the [README](../README.md).
Here's the first question in C#, then in Rust.

**How many open tickets need an owner?**

```csharp
var count = tickets.Count(t => t.Open && t.Assignee == null);
```

<!-- example: net_count -->
```rust
let count = tickets.query(|t| t.open && t.assignee.is_none()).count().run()?;
```

Both give you **2**. Tickets **41** and **43** are waiting for someone
to pick them up.

| Ticket | Open | Assignee | Points |
| ---: | :---: | --- | ---: |
| 41 | Yes | — | 3 |
| 42 | Yes | Jo | 8 |
| 43 | Yes | — | 13 |
| 44 | No | — | 21 |

[Run the example](wiki/Run-the-example.md) · [Compare query models](#query-model-and-developer-experience) · [Look up an operator](#sequence-operators) · [Migration notes](#semantic-differences-that-matter-in-a-port)

## Which open tickets are worth the most points?

Filter, sort, take the first two and give me their IDs.

```csharp
var open = tickets.Where(t => t.Open);
var ids = open.OrderByDescending(t => t.Points).Take(2).Select(t => t.Id).ToList();
```

<!-- example: net_ids -->
```rust
let open = tickets.query(|t| t.open);
let ids = open.order_by(|t| t.points.desc()).take(2).select(|t| t.id).run()?;
```

**43, then 42.** Ticket 44 has the most points, but it's closed.
You get deferred execution in both versions. `Where` and `query` build
the query. `ToList()` and `run()` read the tickets.

## How much work is still open?

Group the tickets by status and add up the points in each group.

```csharp
var totals = tickets.GroupBy(t => t.Open).Select(g => (g.Key, g.Sum(t => t.Points))).ToList();
```

<!-- example: net_totals -->
```rust
let totals = tickets.group_by(|t| t.open).select(|g| (g.key, g.sum(|t| t.points))).run()?;
```

That's **24 points open** and **21 closed**.

## Has anyone replied to the open tickets?

Suppose ticket 41 has two replies and ticket 44 has one. Join the
open tickets to their replies by ticket ID.

```csharp
var repliesToOpen = open.Join(replies, t => t.Id, r => r.TicketId, (t, r) => r).Count();
```

<!-- example: net_replies -->
```rust
let open = tickets.query(|t| t.open);
let replies_to_open = open.join(replies.on(|t, r| t.id == r.ticket_id)).count().run()?;
```

**Two replies**, both on ticket 41. A ticket can have a conversation
going and still need an owner.

## Feeling at home yet?

Back to the review queue. You need a badge with the count and a list
that opens when someone clicks it. In C# you can reuse the same `Where`.

```csharp
var waiting = tickets.Where(t => t.Open && t.Assignee == null);

var badge = waiting.Count();
// result: 2

var queue = waiting.ToList();
// result: tickets 41 and 43
```

In Rust, give the rule a name before choosing a collection.

<!-- example: net_waiting -->
```rust
let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());

let badge = tickets.apply(&waiting).count().run()?;
// result: 2

let queue = tickets.apply(&waiting).run()?;
// result: tickets 41 and 43
```

Now let's take that idea a little further.

## What if you could save the question, too?

With EF Core you'd ask the database for the count asynchronously.

```csharp
var stored = await db.Tickets.CountAsync(t => t.Open && t.Assignee == null);
```

In LinqR, even the count can be part of the question you save.
You can decide later which source will answer it.

<!-- example: net_ask -->
```rust
let reviews = waiting.clone().count();

let local = tickets.ask(&reviews).run()?;
// result: 2

let stored = table.ask(&reviews).await?;
// result: 2
```

The first line saves a question you can ask both a vector and a
[SQLite table](wiki/Follow-a-count.md). Cloning the filter keeps
`waiting` available for the list.

## Can the badge update itself?

Your application sends a signal whenever someone edits a ticket.
Use those signals to [follow the answer](SCENARIOS.md#19-render-a-total-and-follow-updates).

<!-- example: net_watch -->
```rust
use futures_util::TryStreamExt;
use linqr_stream::WatchOnExt;

let mut counts = table.watch_on(&reviews, signals);
while let Some(n) = counts.try_next().await? {
    show_badge(n);
}
```

The badge starts at **2**. Jo picks up ticket 41. On the next signal
the badge drops to **1**. Another edit that leaves the count at 1
doesn't redraw it.

## Which ticket left the queue?

If the edit event carries both versions of ticket 41, ask the original
filter what happened to that one ticket.

<!-- example: net_exit -->
```rust
let change = waiting.classify(Some(&before), Some(&after))?;
// result: Transition::Exited
```

Ticket 41 is still open. Giving it an owner took it out of the queue.
Swap `before` and `after` and you'll see `Transition::Entered`.

## What if the rule changes instead?

Go back to the original four tickets, before Jo picked up 41. The team
wants to review every open ticket worth at least eight points, even if
it already has an owner.

```csharp
var proposed = open.Where(t => t.Points >= 8);
var added = proposed.Select(t => t.Id).Except(waiting.Select(t => t.Id)).ToList();
```

LINQ's `Except` tells you which IDs appear only in the new list.
With LinqR you can take the difference between the **rules** themselves.

<!-- example: net_diff -->
```rust
let proposed = Ticket::filter(|t| t.open && t.points >= 8);
let joining = proposed.except(&waiting);
let leaving = waiting.except(&proposed);
```

You now have two more filters. Try them on the original backlog.

<!-- example: net_moves -->
```rust
let added = tickets.apply(&joining).select(|t| t.id).run()?;
// result: [42]

let removed = tickets.apply(&leaving).select(|t| t.id).run()?;
// result: [41]
```

**The badge still says 2.** Ticket 42 comes in, 41 goes out and 43 stays.
Watching the count alone would have missed the swap.

## What about a ticket we haven't seen yet?

Try lowering the threshold from eight points to seven. Both rules
pick 42 and 43 today. Could they disagree tomorrow?

With the optional [`verify` feature](wiki/Test-a-rule.md#ask-for-a-counterexample),
you can ask LinqR to construct one.

<!-- example: net_witness -->
```rust
let broader = Ticket::filter(|t| t.open && t.points >= 7);
let difference = proposed.compare(&broader);
if let Some(t) = difference.added.materialize()? {
    assert!(t.open && t.points == 7);
}
```

An **open, seven-point ticket** gets in under the new rule alone.
LinqR found it without reading the backlog. For other rules, check
[the verifier's result](wiki/Test-a-rule.md#what-if-there-is-no-example)
before drawing a conclusion. It can return `Unknown`.

## Can the support team ask the question themselves?

Give them a [query language in your application](wiki/Build-a-query-language.md).
Register `Ticket` as `tickets` and they can type the very first question
into a support console.

```text
tickets where open = true and assignee is null count
```

**2** again. Same four tickets, same question. This time the person
picking up the next ticket asked it.

## Query model and developer experience

| Capability | .NET LINQ 11 | LinqR 0.2.0 |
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
