# Query reference

[First query](../README.md) · [Operator quicksheet](QUICKSHEET.md) · [Worked scenarios](SCENARIOS.md) · [Provider support](PROVIDERS.md)

A query describes a sequence of operations on rows. The engine preserves the
order you write them in. A terminal such as `count`, `first` or `sum` asks the
source for an answer. A [detached plan](#plans-filters-and-questions) lets you
save the work before choosing a source.

## Declaring entities

Derive `Queryable` on each struct and unit enum, including nested value types.
The engine needs neither `Clone` nor `serde`. The examples use five tickets.

<!-- example: entity -->
```rust
use linqr::prelude::*;

#[derive(Queryable, Clone, Copy)]
enum Priority { Low, Medium, High, Critical }

#[derive(Queryable)]
struct Audit { updated_at: i64, priority: Priority, reviewer: Option<String> }

#[derive(Queryable)]
struct Ticket { id: u64, tenant_id: u64, title: String, open: bool, points: i64, meta: Audit }
```

| ID | Tenant | Title | Open | Points | Priority |
| ---: | ---: | --- | --- | ---: | --- |
| 1 | 42 | rotate keys | yes | 5 | Medium |
| 2 | 42 | fix login | yes | 8 | Critical |
| 3 | 42 | update docs | no | 1 | Low |
| 4 | 42 | patch cache | yes | 3 | High |
| 5 | 99 | other tenant | yes | 13 | Critical |

A field named `id` supplies the unique key. Mark a different field with `#[linqr(key)]`.
A nested struct contributes its leaf columns. For example, `Ticket::schema().entity`
is `"Ticket"` and `Ticket::schema().columns.len()` is eight. One level of nesting is
supported. Optional nested structs, nested keys and nested collections are unsupported.
Enums contribute one column and compare in declaration order. See
[storage names and overrides](PROVIDERS.md#map-existing-data).

### Column types

| Rust type | Meaning | Compare | Notes |
| --- | --- | --- | --- |
| `bool` | | `==` | |
| `i8` `i16` `i32` `i64`, `u8` `u16` `u32` `u64` | integer | `==` `<` | `i64` also has `+ - * /`. A `u64` above `i64::MAX` is refused by SQLite and MongoDB |
| `f64`, `f32` | float | `==` `<` | NaN and the infinities are refused. `-0.0` equals `0.0` and arithmetic is unsupported |
| `Decimal` | exact base-10 fixed-point (96-bit, scale 0..=28) | `==` `<` | `linqr::Decimal` supports checked `+ - * /`, `sum`, `min`, `max`, `avg`, and `group_by` keys |
| `String`, `char` | text | `==` | sorts in code point order. `String` has `starts_with`, `contains`, `len`, `chars().count()` and Unicode whitespace `trim` |
| `Vec<u8>` | byte string | `==` | sorts byte-wise, a prefix first |
| `Timestamp` | an instant, to the microsecond, UTC | `==` `<` | `linqr::Timestamp` |
| `Date` | a calendar day | `==` `<` | `linqr::Date` |
| `Uuid` | 16 bytes | `==` `<` | `linqr::Uuid` sorts as its bytes |
| a `#[derive(Queryable)]` enum | one of its variants | `==` `<` | declaration order |

Each type supports sorting, grouping, `.distinct()` and projection, including inside `Option`.
`Decimal`, `Timestamp`, `Date` and `Uuid` are small value types defined by
`linqr`, because the standard library has no portable form for them. By default `linqr` depends on
no decimal, date or UUID crate. Enabling the optional `rust_decimal`, `uuid`, `chrono`, or `time`
Cargo features on `linqr` implements the column protocol directly for `rust_decimal::Decimal`,
`uuid::Uuid`, `chrono::DateTime<Utc>`, `chrono::NaiveDate`, `time::OffsetDateTime`, and `time::Date`
(encoding rejects instants finer than one microsecond). User-defined
newtypes that implement `ColumnType` and `Field` work in `#[derive(Queryable)]` without macro
changes. `usize`, `isize`, `i128` and `u128` are not column types.

Use `#[linqr(val)]` on a `bool` when you want a symbolic handle such as `p.open.is_true()`.
Enum fields are symbolic by default. Declaration position determines query order
even when explicit discriminants or a custom Rust comparison use a different order.

## Capture a predicate

Use a plain closure for ordinary Rust expressions. For a predicate with many
independent branches, `q!` can build the expression in a single pass.
Both spellings use the same expression operations.
Keep closures pure and terminating. Captured values become bound parameters.

Each closure owns its proxy fields. An independent query can run inside a closure.
Passing an outer field to an inner capture returns `CaptureError::ForeignCapture`.
For a relationship, write `orders.with(items.on(|o, i| o.id == i.order_id))` to
keep matching orders, or `orders.join(items.on(|o, i| o.id == i.order_id))`
to work with each pair. Both inputs then belong to one capture.

<!-- example: predicate -->
```rust
let min = 4;
let by_closure: Vec<&Ticket> = tickets.query(|t| t.open && t.points >= min).to_vec()?;
let by_macro: Vec<&Ticket> = tickets.query(q!(|t| t.open && t.points >= min)).to_vec()?;

let urgent = q!(Ticket => |t| t.meta.priority >= Priority::High);
let urgent_open: Vec<&Ticket> = tickets.query(&urgent).query(|t| t.open).to_vec()?;
```

Both filters return tickets 1, 2 and 5. The named priority predicate selects tickets
2, 4 and 5 after the open filter. `ProxyOf<Ticket>` names the argument type when you
[extract a helper](SCENARIOS.md#11-give-a-calculation-a-name).

### Differences between the frontends

| | Unadorned closure | `q!` |
| --- | --- | --- |
| How it is captured | Replays the decisions reached by the closure. Unused flags add no paths. | Rewritten at compile time and called once |
| Control flow | pure Rust over the supported proxy operations | `&&` `||` `!`, comparisons, arithmetic, `if`/`else`, `match` on unit enums and literals, `let`, calls to helper functions |
| Multiplying two `i64` or `Decimal` columns | `\|r\| r.unit_price * r.quantity` | `q!(\|r\| r.unit_price * r.quantity)` |
| Literal in one branch of a computed value | needs `.into()` in direct closures (both branches must have one Rust type). works as written inside `#[rules]` methods | as written |
| Closure body side effects | may run repeatedly. Detected drift returns `CaptureError::ReplayDrift` | observed once. captured expressions are evaluated eagerly |
| Enum values | Compare fields or variants directly, or use `.is_in(&variants)`. No `Copy` or `PartialEq` required | also supports `match` and `matches!` on variants |
| Joined bindings | Flat closures for `.join`, `.query`, `.select`, and `.sum` | Single-source closures, including pre-join input stages and post-join stages after `.select(\|a, b\| ..)` |
| Capture limits | 64 decisions per call and 2,048 across replays | No replay budget. Both paths share the expression arena limits. |
| Rebinding values | capture a closure with the current values | `q!(Ticket => \|t, min: i64\| t.points >= min)` captures once and returns a callable filter factory |
| Membership | `p.price.is_in(&values)` or `(p.price + 1).is_in(&values)` | same, including native Boolean columns |
| String lengths | `p.name.len()` in UTF-8 bytes, `p.name.chars().count()` in Unicode scalar values | same |

Suppose `high` divides by a quantity and `valid` tests that the quantity is
nonzero. Both `|f| f.valid && f.high` and `q!(|f| f.valid && f.high)` check
`valid` first, including in a saved plan applied to a projection. Reversing the
operands can raise `DivisionByZero`. The declaration order of the fields is irrelevant.

A row can have dozens of flags. Reading only the last one takes two calls to the
closure. Combining twelve with `&&` takes thirteen. Reading many independent
flags unconditionally can still require exponentially many paths. Use `q!`
for those expressions or `try_query` to handle a capture error up front.

Very wide structs can reach Rust's recursion limit during field lookup. On
Rust 1.98.1 a 128-flag struct compiled with defaults. A 129-flag struct compiled
with `#![recursion_limit = "256"]` at the crate root. This applies to the derive,
even if you use `q!`.

In a function marked `#[linqr::queries]`, a supported predicate on a typed
source can also use `matches!(r.priority, Priority::High | Priority::Critical)`.
Use `q!` for a full `match` with arms and guards.

Use `tickets.query(&is_urgent)` for a named callable such as
`let is_urgent = q!(Ticket => |t| t.points >= 8);`. For a saved predicate,
`let urgent = Ticket::filter(|t| t.points >= 8);` captures the plan once and
`tickets.apply(&urgent)` reuses it. The compiler infers `t` from the callable signature.

A query whose capture exceeds its budget returns `EvalError::Capture` when executed.
`Ticket::try_filter` and `try_query` also allow an immediate check. Keep closures pure
and terminating. For dynamic keyword searches use
`tickets.query(|t| t.title.contains_at_least(terms, 2))` with a borrowed list of terms.
It counts each input substring once if present. Empty strings match, and repeated inputs
contribute separately. The [capture budgets](ARCHITECTURE.md#2-capture) still apply.

Ordinary closures and `q!` both recognize direct fields and integer comparisons.
For example, `tickets.query(|t| t.points < limit)` captures the current `limit`
each time you build the query. The Vec reader can use the field directly, as it
can for `tickets.query(|t| t.open)` and `.sum(|t| t.points)`. A plain closure for either
single predicate runs twice during capture to establish both outcomes. With `q!`, or
when `#[linqr::queries]` recognizes the expression, the syntax supplies that
information in one pass.

A predicate can compare fields on the same row. For example, two `i64` or `Decimal` fields support
`lines.query(|l| l.shipped >= l.ordered)`. A selector such as
`.sum(|l| l.unit_price * l.quantity)` checks both the product and the
running total. A joined selector can also combine fields from separate bindings.
[Projected joins](#joins-and-relationships)

## Plans, filters and questions

`Ticket::plan()` creates a source-free `Plan<Ticket>`. A `Filter<T>` is a
`Plan<T, T, Predicate>` built with `T::filter(...)`. It supports infallible `.not()`
and `.or_plan(&other)`. Adding order or a window widens it to a whole-row plan.
A projection changes the output shape. Use `source.apply(&plan)` to supply data and
keep composing. `when_some(minimum, |t, min| t.points >= min)` omits a filter when
the value is `None`.

A count, existence check, cardinality test, measure or summary on a detached
plan creates a `Question`. Call `source.run(&question)` for the typed answer or
`source.observe(&question)` to attach callbacks for that execution.
The source supplies its scope. For the five tickets above, a single
summary returns four open tickets worth 29 points.

<!-- example: summary -->
```rust
let summary = Ticket::plan().query(|t| t.open)
    .summarize(|g| (g.count(), g.sum(|t| t.points)));
assert_eq!(tickets.run(&summary)?, (4, 29));
tickets.observe(&summary).on_each(|(n, total)| println!("{n} open, {total} points")).run()?;
```

`table.observe(&summary).on_each(show).await?` delivers the same single answer
on an async table. For a changing answer, see [subscriptions](SCENARIOS.md#19-render-a-total-and-follow-updates).

## Bind and compare filters

Use typed arguments when the values vary and the expression stays the same.
Each call returns an independent filter. With `linqr_verify::Verify` you can
also ask how the accepted rows differ without opening a source.

<!-- example: verify -->
```rust
use linqr_verify::{Proof, Verify};

let backlog = q!(Ticket => |t, min: i64| t.open && t.points >= min);
let urgent = backlog(8);
let critical = backlog(13);

assert_eq!(critical.is_subset_of(&urgent), Proof::Proven);
assert!(matches!(urgent.is_subset_of(&critical), Proof::Counterexample(_)));
```

`urgent.compare(&critical)` reports a witness for each nonempty difference.
An open ticket worth eight points, for example, leaves the selection.
The verifier handles boolean combinations, null tests and direct comparisons
of boolean or integer columns with constants. Unsupported expressions and
searches above 65,536 combinations yield `Unknown`. Witnesses contain actual
field values, so treat them as potentially sensitive.

## Order and windows

Each stage consumes the previous stage's output. Sorting is stable. The last
`order_by` is primary and earlier calls break ties. A tuple lists up to three keys
in priority order. Both sorts below return IDs 2, 5, 4, 1, 3. Taking the two
cheapest tickets **before** filtering yields just ticket 4.

<!-- example: sort -->
```rust
let stacked = tickets.order_by(|t| t.id)
    .order_by(|t| t.meta.priority.desc()).to_vec()?;
let composite = tickets.order_by(|t| (t.meta.priority.desc(), t.id)).to_vec()?;
let cheap_then_open = tickets.order_by(|t| t.points).take(2).query(|t| t.open).to_vec()?;
```

Hash-based sources have no stable starting order. For repeatable windows, order by
keys ending in the unique key. `Plan::has_nondeterministic_window` flags an
under-specified window. See [paging](SCENARIOS.md#8-pull-the-next-page-when-the-caller-asks).

## Borrow, copy or move

A borrowed slice, array, `Vec`, `VecDeque`, `HashSet`, `BTreeSet` or the values
of a `HashMap` or `BTreeMap` can supply rows. `.first()?` returns an optional
element of the same type as `.to_vec()?`. A `Vec<&T>` remains a source over `T`.

<!-- example: collect -->
```rust
let top: Option<&Ticket> = tickets.order_by(|t| t.points.desc()).first()?;
let owned: Vec<Ticket> = tickets.query(|t| !t.open).collect_into()?;
let titles: HashMap<u64, String> = tickets.query(|t| !t.open)
    .select(|t| (t.id, t.title)).collect_into()?;
let points: BTreeMap<u64, i64> = tickets.query(|t| !t.open)
    .select(|t| (t.id, t.points)).collect_into()?;
```

A projected row contains computed values. The destination type of `collect_into` selects `Vec`, `VecDeque`, `Option`, a set
or a map. Borrowing whole rows avoids copies. Asking for owned rows on a borrowed
source copies the surviving columns once without calling `Clone`. In a function
marked `#[linqr::queries]`, `let open: Result<Vec<_>, _> = tickets.query(|t| t.open);`
also requests materialization.

`retain_query` filters a `Vec`, `VecDeque` or `HashSet` in place and returns the
number removed. A `Vec` or `VecDeque` passed through `into_source` moves matching rows.

<!-- example: retain -->
```rust
let mut working = seed();
assert_eq!(working.retain_query(|t| t.open)?, 1);
let large: Vec<Ticket> = working.into_source().query(|t| t.points >= 8).to_vec()?;
```

## Project and reuse rows

A projection can return a scalar, a tuple of up to six columns or a named
`Projection`. Subsequent stages use `|n| *n >= 30` on numbers, `|r| r.1.desc()`
on pairs or field names on named rows. Named rows expose fields directly. Use a declared `bool` in a normal Rust conditional.

<!-- example: projection -->
```rust
#[derive(Projection)]
struct Summary { id: u64, priority: Priority, weight: i64 }

let weights = tickets.order_by(|t| t.id)
    .select(q!(|t| if t.open { t.points * 2 } else { 0 })).to_vec()?;
let summaries = tickets.query(|t| t.tenant_id == 42 && t.open)
    .order_by(|t| t.id)
    .select(q!(|t| Summary { id: t.id, priority: t.meta.priority, weight: t.points * 2 }))
    .to_vec()?;
```

Use `SummaryProj { .. }` for the corresponding plain closure. The weights are
`[10, 16, 0, 6, 26]`. Iterate the summaries directly with `for row in summaries`.

## Apply a plan to different collections

The five-row fixture comes from `seed()`. A map query visits values. The saved
plan supplies an explicit order, so a vector and a map yield IDs 2, 5, 4.

<!-- example: map -->
```rust
let by_id: HashMap<u64, Ticket> = seed().into_iter().map(|t| (t.id, t)).collect();
let critical = by_id.query(|t| t.meta.priority == Priority::Critical)
    .order_by(|t| t.id).to_vec()?;
let backlog = Ticket::plan().query(|t| t.open)
    .order_by(|t| (t.meta.priority.desc(), t.id)).take(3);
let from_vec = tickets.apply(&backlog).to_vec()?;
let from_map = by_id.apply(&backlog).to_vec()?;
let queue: VecDeque<u64> = tickets.apply(&backlog).select(|t| t.id).collect_into()?;
```

## Bind a plan to different providers

Here `sqlite` is an `AsyncSqliteDb<Ticket>` and `docs` is an `AsyncJsonDocDb<Ticket>`.
All reviewers are absent in the sample data. Each source returns IDs 5, 4 and 1.

<!-- example: sources -->
```rust
let filtered = Ticket::plan().query(|t| t.open && t.meta.reviewer.is_none())
    .order_by(|t| (t.meta.priority.desc(), t.id)).skip(1);
let in_memory = tickets.apply(&filtered).to_vec()?;
let from_sqlite: Vec<Ticket> = sqlite.apply(&filtered).await?;
let from_docs: Vec<Ticket> = docs.apply(&filtered).await?;
```

`.scoped(..)` and `.scoped_filter(&filter)` apply a mandatory filter before the
first caller stage on collections, feeds and database handles. Even an unconditional
`or` stays within the scope. Here `widened` contains only IDs 1 through 4.

<!-- example: scope -->
```rust
let tenant = sqlite.scoped(|t| t.tenant_id == 42);
let widened: Vec<Ticket> = tenant.query(|t| t.points > 100).or(|_| true).order_by(|t| t.id).await?;
let first_two: Vec<Ticket> = tenant.order_by(|t| (t.points, SortDir::Desc)).take(2).await?;
```

## Group members or compute measures

To inspect the members of a group, keep it in memory. Groups appear in the
order of their first matching row. Members retain input order and can be
borrowed. A missing key yields an empty slice. A bare enum key needs no
`Eq`, `Hash` or `Ord`. With the five tickets above, tenant 42 has four
tickets. Its two open tickets above four points are 2 and 1.

<!-- example: groups -->
```rust
let by_tenant: Groups<u64, &Ticket> = tickets.group_by(|t| t.tenant_id).collect_into()?;
assert_eq!(by_tenant.keys().copied().collect::<Vec<_>>(), [42, 99]);
assert_eq!(by_tenant.get(&42).len(), 4);
assert!(by_tenant.get(&7).is_empty());

let open = by_tenant.get(&42).query(|t| t.open && t.points > 4)
    .order_by(|t| t.points.desc()).to_vec()?;
assert_eq!(open.iter().map(|t| t.id).collect::<Vec<_>>(), [2, 1]);

let by_priority: Groups<Priority, &Ticket> = tickets.group_by(q!(|t| t.meta.priority)).collect_into()?;
assert_eq!(by_priority.get(&Priority::Critical).len(), 2);
```

A projection folds each group into one row. Request `g.rows()` to keep its members.

<!-- example: measures -->
```rust
let totals: BTreeMap<u64, (u64, i64)> = tickets
    .query(|t| t.points > 1)
    .group_by(|t| t.tenant_id)
    .select(|g| (g.key, (g.count(), g.sum(|t| t.points))))
    .collect_into()?;
assert_eq!(totals, BTreeMap::from([(42, (3, 16)), (99, (1, 13))]));

let busiest = tickets.group_by(|t| t.tenant_id)
    .select(|g| (g.key, g.count()))
    .order_by(|r| (r.1.desc(), r.0))
    .first()?;
assert_eq!(busiest, Some((42, 4)));
```

Whole-query measures (`sum`, `min`, `max`, `avg`, and multi-measure `summarize`) accept
either frontend and execute across collections, `Feed`, SQLite, PostgreSQL, MongoDB, and `JsonDocStore` through
`AggregateSource`. See [grouping by provider](PROVIDERS.md#grouping-and-joins).

`sum` skips nulls and yields zero for empty or all-null inputs. `avg`, `min` and
`max` yield `None` in those cases, and enum extremes follow Rust declaration order on every supported source.
Integer averages use a widened total before floating conversion. Floating and decimal averages
return approximate `f64` values. Checked group keys and measures consume the group input even
when a later filter, window or count discards the result. To exclude invalid input from an
aggregate, filter **before** grouping. The same rule applies to checked `distinct` keys.
For a source that also implements Rust's `Ord`, `Aggregates::min(&numbers, |n| *n)` and
`Aggregates::max(&numbers, |n| *n)` disambiguate the source methods. On a query, use
`.min(..)` or `.max(..)` directly.

Groups can also go into a `HashMap<K, Vec<&T>>`, `BTreeMap<K, Vec<&T>>` or
`Vec<(K, Vec<&T>)>`. Use a `for` loop over `.to_vec()?` to visit the groups in order.

## Joins and relationships

`.join(items.on(...))` emits each matching pair. On borrowed slices, `.pairs()?`
returns a zero-copy `Vec<(&A, &B)>`. A projected join accepts filters, ordering,
`distinct`, grouping, summaries, watchers and paging. `with` and `without` test
membership while preserving the multiplicity of the left input. On collections,
`distinct` keeps the first occurrence of each value.

Here order 1 is paid and has two lines worth 21.00 and 15.00. Order 2 is pending.
Order 3 is paid and has no items. `qty` and `unit_price` use `Decimal`.

<!-- example: join -->
```rust
let large = orders
    .with(items.having(|g| g.at_least(2)).on(|o, i| o.id == i.order_id))
    .select(|o| o.id)
    .to_vec()?;
assert_eq!(large, [1]);

let regions: Vec<String> = orders
    .with((&items).on(|o, i| o.id == i.order_id))
    .select(|o| o.region)
    .distinct()
    .order_by(|r| *r)
    .to_vec()?;
assert_eq!(regions, ["NA"]);

let by_region: Vec<(String, u64, Decimal)> = orders
    .query(|o| o.status == Status::Paid)
    .join((&items).on(|o, i| o.id == i.order_id))
    .select(|o, i| (o.region, i.qty * i.unit_price))
    .group_by(|r| r.0)
    .select(|g| (g.key, g.count(), g.sum(|r| r.1)))
    .order_by(|r| r.0)
    .to_vec()?;
assert_eq!(by_region, [("NA".into(), 2, dec("36.00"))]);
```

`having` qualifies nonempty groups on the right. See [qualified relationships](SCENARIOS.md#20-which-orders-have-enough-qualifying-items)
and [binding another pair of sources](SCENARIOS.md#10-find-paid-orders-waiting-for-their-first-item).

## Observe a run

`.on_each()` takes ownership of each result in query order. Finish with `.run()?`
or `.await?`. To inspect results and keep them, use `.on_tap()` followed by a
collection terminal. A second owner is a compile-time error.
`.on_start()` receives the facts for this execution. `.on_percent()` receives integer
percentages only when the source has an exact total for the quantity being measured. Multiple
tap callbacks compose in registration order, and a tapped query can either finish for its
progress report (`.run()?` or `.await?`) or collect the rows (`.to_vec()?` for synchronous
queries, `.all().await?` or `.one().await?` for async queries). The watcher pre-allocates when
`RunFacts::output_total` is known.

<!-- example: watch -->
```rust
#[derive(Queryable)]
struct Sample { active: bool, score: i64 }

let samples = vec![
    Sample { active: false, score: 10 },
    Sample { active: true, score: 80 },
    Sample { active: true, score: 95 },
];
let mut scores = Vec::new();
let progress = samples.query(|s| s.active)
    .select(|s| s.score)
    .on_start(|facts| assert_eq!(facts.input_total, Some(3)))
    .on_each(|score| scores.push(score))
    .on_percent(|p| println!("{p}%"))
    .run()?;
assert_eq!(scores, [80, 95]);
assert_eq!((progress.seen, progress.yielded), (Some(3), 2));
```

An exact **output** total measures rows delivered. Otherwise an exact **input** total measures
rows examined. Known runs announce 0 at startup, then each new observed integer percentage.
A successful empty run with a known zero total announces 100 at completion. A short-circuiting
query can finish having examined only part of its input. Completion and percentage are separate.

Callbacks run inline and can borrow local state for the duration of the watch.

The [startup facts](PROVIDERS.md#progress-and-counts) describe what the source knows
when the run opens. If a cursor learns an exact total later, progress uses the rows
already delivered. A batch size alone never supplies a percentage.
For a stream of changing answers, see [live totals](SCENARIOS.md#19-render-a-total-and-follow-updates).

## Domain rules and guarded plans

Domain code can put plain Rust methods on an entity in a `#[linqr_rules::rules]` impl.
Single-pass AST lowering lets the same body (including multi-branch `if` / `match` literals)
run on real `&T` rows, in an unadorned query closure, and in `q!`. A `Policy<T>` interns
named required and advisory rules into one shared expression arena, supports `Policy::merge`,
validates owned batches, explains all failed clauses with human-formatted values and
structural `&ColumnDef` paths, and audits in-memory or async database/stream sources via
`audit_slice` / `audit_async` or `policy.violating_filter()`.

`linqr-guard` is a separate dependency. `Guard<Ctx>` checks a plan's filter, sort, and
projection column usages against the terminal's `GuardDemand` (`Rows` vs `ScalarAggregate`),
wraps any source in a flow-enforced `Guarded<S, Ctx>` (`source.guarded(&guard, &ctx)`), and
supplies a contributor-driven `ScalarPresenter` for logs and rule explanations.
Apply any trusted row scope to the source before attaching the guard. Every measure
computed inside a group requires project access to its inputs, including when a
later stage keeps only the key or counts the groups.

See [validation and audits](SCENARIOS.md#12-validate-a-batch-and-audit-stored-rows),
[guarding a plan](SCENARIOS.md#13-check-a-plan-before-sending-it-to-a-provider)
and [external integrations](PROVIDERS.md#use-an-existing-connection).

## Errors and limits

Collection terminals such as `.count()`, `.first()` and `.exists()` return `Result`.
Use `?` for synchronous execution and `.await?` on an async provider.
Filters run in order for each row the question needs. If the first ticket matches,
`exists()` succeeds even if a later ticket would fail a calculation. `count()` needs
every match and reaches that error. `is_unique()` stops at the second match.
A sort or group consumes its input before delivering its results. Put a window before
that operation to limit its input.

A collection query reports evaluation errors through `EvalError`, including integer
overflow, division by zero, a non-finite float, or an unsupported join predicate.

`i64` and `Decimal` have checked arithmetic. Decimal division must be exact
within the supported scale and coefficient. A zero divisor, an inexact result
and an overflow produce distinct errors. Other integer types and floats have
no arithmetic operators. `String`, `char` and bytes can be sorted but do not
support `<` predicates. `std::time::Duration` and list fields other than `Vec<u8>`
are unsupported. See [provider errors](PROVIDERS.md#errors) for value and database limits.
