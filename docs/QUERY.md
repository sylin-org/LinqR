# Query reference

[Run your first query](wiki/Run-the-example.md) · [Operator quicksheet](QUICKSHEET.md) · [Recipes](SCENARIOS.md) · [Provider support](PROVIDERS.md)

Read a query from left to right. `query` keeps matching rows, `select`
chooses what to return and `run()` executes the query. Operations run in
the order you write them. [See why `take(2)` can give you one ticket](wiki/Build-a-queue.md#predict-the-ids).

- [Save a filter, plan or question](#plans-filters-and-questions) and [compare two rules](#bind-and-compare-filters).
- [Order and page results](#order-windows-and-keyset-pagination), [read rows as they arrive](#reading-rows-and-pages) or [observe progress](#observe-a-run-with-monitor).
- [Project fields](#project-and-reuse-rows), [group rows](#group-members-or-compute-measures) or [join sources](#joins-and-relationships).

A terminal such as `count`, `one` or `sum` returns a lazy `Exec` handle.
Use `.await?` on any source or `.run()?` on a synchronous source. With no
terminal, `.run()?` is short for `.all().run()?`.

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

A non-nullable single-leaf field named `id` supplies the default unique key (`HasKey`).
Mark one to eight non-nullable fields with `#[linqr(key)]` to declare a custom or composite
primary key (overriding `id`); composite keys are queried with a tuple in `.find((k1, k2))`,
establish sort and `seek_after` uniqueness only once every key column is present in the sort
prefix, and emit a composite `PRIMARY KEY` in SQL DDL.
A nested struct (including `Option<Nested>`) contributes its leaf columns. For example,
`Ticket::schema().entity` is `"Ticket"` and `Ticket::schema().columns.len()` is eight.
Enums contribute one column and compare in declaration order. By default, each variant's
canonical symbol name (`QueryableEnum::VARIANTS`, used by `linqr-wire`, `explain`, cursors,
and storage adapters) is its Rust identifier. Add `#[linqr(rename_all = "...")]` on the enum
(`"lowercase"`, `"UPPERCASE"`, `"PascalCase"`, `"camelCase"`, `"snake_case"`,
`"SCREAMING_SNAKE_CASE"`, `"kebab-case"`, or `"SCREAMING-KEBAB-CASE"`, matching `serde`)
and/or per-variant `#[linqr(rename = "...")]` to customize symbol names while keeping
idiomatic `PascalCase` Rust variants and declaration-order comparison. See
[storage names and overrides](PROVIDERS.md#map-existing-data).

### Column types

| Rust type | Meaning | Compare | Notes |
| --- | --- | --- | --- |
| `bool` | Boolean flag | `==` `<` | `false < true` in both closures and `q!` |
| `i8` `i16` `i32` `i64`, `u8` `u16` `u32` `u64`, `usize` | integer | `==` `<` | Checked `+ - * /` and associative `i128` / `u128` `.sum()`. SQLite, PostgreSQL and MongoDB require stored and bound unsigned values to fit in `i64`. [Computed results](PROVIDERS.md#storage-types) have provider-specific limits. |
| `f64`, `f32` | float | `==` `<` | NaN and the infinities are refused. `-0.0` equals `0.0`; checked finite `+ - * /` |
| `Decimal` | exact base-10 fixed-point (96-bit, scale 0..=28) | `==` `<` | `linqr::Decimal` (or optional `rust_decimal::Decimal`) supports checked `+ - * /`, `sum`, `min`, `max`, `avg`, and `group_by` keys |
| `String`, `char` | text | `==` `<` | `String` supports `starts_with`, `ends_with`, `contains`, `to_lowercase`, `to_uppercase`, `istarts_with`, `iends_with`, `icontains`, `ieq`, `len`, `chars().count()` and Unicode whitespace `trim` |
| `Vec<u8>` | byte string | `==` `<` | sorts byte-wise, a prefix first |
| `Timestamp` | an instant, to the microsecond, UTC | `==` `<` | `linqr::Timestamp` (optional `chrono::DateTime<Utc>`, `time::OffsetDateTime`) |
| `Date` | a calendar day | `==` `<` | `linqr::Date` (optional `chrono::NaiveDate`, `time::Date`) |
| `Uuid` | 16 bytes | `==` `<` | `linqr::Uuid` sorts byte-wise (optional `uuid::Uuid`) |
| `Vector<N>` | fixed-dimension `f32` vector (`1 <= N <= 65535`) | `==` | Finite coordinates (`-0.0 == 0.0`). Supports exact `l2_distance`, `cosine_distance` and `inner_product` returning `f64` (orderable for exact Top-K) in both closures and `q!`. |
| a `#[derive(Queryable)]` enum | one of its variants | `==` `<` | declaration order |

### Missing values and arithmetic

LinqR predicates always yield a Boolean. Equality treats two missing values as equal.
An ordered comparison needs both operands. For two missing fields, `a == b` is true
and `a <= b` is false. Rust's own `Option` ordering would make the second test true.
When sorting, missing values come first in ascending order and last in descending order.

For a row with optional fields `have` and `want`, both queries include a row
where both are missing.

<!-- example: nullable -->
```rust
let plain = rows.query(|r| r.have == r.want);
let explicit = rows.query(q!(|r| r.have == r.want));
```

Text compares in Unicode scalar order. For example, `t.title >= "M"` works in both a
closure and `q!`. This comparison is case-sensitive and independent of locale.

`Decimal` division must be exact. Dividing 10 by 4 gives 2.5. Dividing 10 by 3
returns `EvalError::InexactDivision` because no finite decimal represents the result.
A provider that cannot enforce this rule refuses the operation. See the
[provider matrix](PROVIDERS.md#conformance-matrix) for arithmetic support.

## Capture a predicate

Use a plain closure for ordinary Rust expressions, `q!` to build an expression in a single
AST pass, or `filter!(Ticket => |t| ..)` to build a composable `Filter<Ticket>` directly (`&`, `|`, `!`).
Keep closures pure and terminating. Captured values become bound parameters.

LinqR may replay a closure to learn which branch it takes. Independent decisions can
double the number of paths. A probe allows 64 decisions and a capture allows 2,048
in total. Counting matches with `terms.iter().filter(...).count() >= 2` can fit with
eight independent terms and hit `CaptureError::TotalDecisions` with nine. Use
`t.title.contains_at_least(terms, 2)` to express the threshold directly. For a fixed
Boolean expression, `q!` lowers the syntax in one pass. Both forms still share the
arena limits of 1,024 nodes and 1,024 parameters. Use `try_filter` or `try_query`
to inspect a capture error immediately.

Use the rows supplied to the current closure. A join supplies all its rows
together, including scalar and tuple inputs. Use the key supplied by the
current group and create measures with the group or summary that returns
them. Reusing a proxy, key or measure from another builder causes
`CaptureError::ForeignCapture`. To reuse work,
save the filter, plan or question.

<!-- example: predicate -->
```rust
let min = 4;
let by_closure = tickets.query(|t| t.open && t.points >= min).run()?;
let by_macro = tickets.query(q!(|t| t.open && t.points >= min)).run()?;

let urgent = q!(Ticket => |t| t.meta.priority >= Priority::High);
let urgent_open = tickets.query(urgent).query(|t| t.open).run()?;
```

### Differences between the frontends

When a query does not compile, [Read a compiler error](DIAGNOSTICS.md) explains the
common messages.

| | Unadorned closure | `q!` / `filter!` |
| --- | --- | --- |
| How it is captured | Replays the decisions reached by the closure. Unused flags add no paths. | Rewritten at compile time and called once |
| Control flow | pure Rust over the supported proxy operations | `&&` `\|\|` `!`, comparisons, arithmetic, `if`/`else`, `match` on unit enums and literals with an `if` guard on any arm but the last, `let`, calls to helper functions |
| Joined bindings | Flat closures (`\|a, b\| ..`) for `inner_join`, `left_join`, `has`, `lacks`, `select`, `query`, and `sum` | Single- and multi-row `q!(\|a, b\| ..)` across joins and single-source stages |
| Wide entities | Direct proxy fields allow >128-column structs under default recursion limits | Single-pass AST lowering with zero replay budget |
| Rebinding values | capture a closure with current values | `q!(Ticket => \|t, min: i64\| t.points >= min)` returns a callable filter factory; `filter!(Ticket => \|t\| ..)` returns a `Filter<Ticket>` |

When `linqr-wire` parses a floating-point parameter, an integer must be
exactly representable at the field's width. For an `f32`, `16777216` is
accepted and `16777217` is refused, including `16777217.0` and `1.6777217e7`.
Fractional values such as `0.1` round directly at the target width. Nonzero
values that underflow to zero are refused.

## Plans, filters and questions

For a count and a list, save the filter. If both lists should start with
the same ten tickets, save the ordering and window in a plan. If the
dashboard always needs a count, save the complete question and ask each
source for its answer. [Try all three](wiki/Follow-a-count.md).

`Ticket::plan()` creates a source-free `Plan<Ticket>`. A `Filter<T>` (`Plan<T, T, Predicate>`)
supports `&`, `|`, `!`, `.not()`, `.or_plan(&other)`, `.except(&other)`, and single-row `.matches(&row)`,
`.classify(before, after)`, and `.transition(before, after)`. Adding order or a window widens it
to a whole-row plan. Combine detached stages with `first.then(&second)` and bind a
saved plan with `source.apply(&plan)`.

Each `query` adds a filter. The expression `query(a).query(b).or(c)` means
**a AND (b OR c)**. Only the trailing filter can accept `or`. After a sort, window
or projection, start a fresh `query`. For example, use
`tickets.select(|t| t.points).query(|p| *p > 6)`. Use `try_or` for immediate feedback.
For a whole plan, `try_not` and `try_or_plan` require filter-only inputs. Their
chainable counterparts record `CaptureError::InvalidComposition` for execution.

Calling a scalar or aggregate terminal on a detached `Plan` creates a `Question`. Execute it on any
source with `source.ask(&question)`:

<!-- example: summary -->
```rust
let summary = Ticket::plan().query(|t| t.open)
    .summarize(|g| (g.count(), g.sum(|t| t.points)));
assert_eq!(tickets.ask(&summary).run()?, (4, 29));
let mut seen = Vec::new();
tickets
    .ask(&summary)
    .monitor(Monitor::new().on_item(|&(n, total), _| seen.push((n, total))))
    .run()?;
assert_eq!(seen, [(4, 29)]);
```

The lazy handle returned by `ask(&summary)` borrows `summary`. Keep the
question in scope until the handle runs. For a one-off call, chain the terminal
directly on the query. An execution starts at `.run()` or the first poll of its
future. Creating a future and dropping it unpolled produces no access or monitor events.

A query can run a saved question over its current output. For example,
`tickets.select(|t| t.points).ask(&first)` with `first = i64::plan().take(1).all()`
evaluates the projection for the first result only. The query combines the stages
before opening the source.

`at_least(k)` counts up to `k` selected rows. It observes the same errors as
`take(k).count()`. A zero bound lets a streaming filter stop without reading
a row. An earlier sort or group can still require the entire input, and a feed
still reports an unsupported stage. A known output size describes progress.
It cannot prove that a query will succeed.

A count and a summary both evaluate the final projection's fallible expressions
on the rows they consume. For example, after `.select(|t| 12 / t.points)`,
both `.count()` and `.summarize(|g| g.count())` report division by zero if a
selected ticket has zero points. A later projection can discard an unused
expression. A window can exclude the row that would have failed.

## Reading rows and pages

`.rows()` gives you a traversal. Use `rows.next().await?` for one result,
`rows.pull(n).await?` for up to `n`, or `rows.pages(n)` for fixed-size batches.
Synchronous sources also support `next_sync()` and `pull_sync(n)`.

For a query named `ranked`, this loop delivers each batch to `render`.
It stops after the last row. A `take` on the query limits the whole traversal.

<!-- example: draw -->
```rust
let mut pages = ranked.rows();
while let Some(page) = pages.pull(20).await? {
    render(page);
}
```

A timeout can drop a pending wait. Keep the traversal and retry to resume the same
read, even if the first page was only partially filled. You can change the batch size
or take one buffered item. A monitor observes each materialized item once. Position
and percentage on the traversal count only items handed to the caller.
Dropping the traversal cancels it. A pending open retains the monitor. If you
drop the traversal before startup completes, `on_start` receives the facts known
so far and `on_cancel` follows. Dropping an unopened traversal emits no events.

Only successful exhaustion returns `Ok(None)`. A source failure returns
`PageError::Source` and subsequent reads return `PageError::Closed`. A zero-sized
request returns `PageError::ZeroSize` without advancing. If an asynchronous open is
pending, a synchronous read returns `PageError::Opening`. Resume with an async read.
`try_for_each` consumes the traversal and also reports callback errors through
`PageError::Source`. Return `Result<_, PageError<E>>` to propagate traversal
errors with `?`. Use `.map_err(PageError::map_source)` to widen the source error
while preserving `Opening`, `Closed` and `ZeroSize`.

## Bind and compare filters

With `linqr`'s `verify` feature (`linqr::verify::Verify`), compare two filters formally and
synthesize concrete counterexample witnesses without opening a database:

<!-- example: verify -->
```rust
use linqr::verify::{Proof, Verify};

let backlog = q!(Ticket => |t, min: i64| t.open && t.points >= min);
let urgent = backlog(8);
let critical = backlog(13);

assert_eq!(critical.is_subset_of(&urgent), Proof::Proven);
assert!(matches!(urgent.is_subset_of(&critical), Proof::Counterexample(_)));
```

`Verify` supports Booleans, unit enums, `InSet`, signed and unsigned integers, `Decimal`, finite
floats, `Date`, `Timestamp`, `Uuid`, `char`, `String` prefixes/suffixes and ordering, byte strings,
field-to-field inequality chains, `Witness::materialize()`, and `policy.audit_rules()`.

To measure a rule change on real data, run `after.except(&before).count()`.
Reverse the filters to count rows that leave the set. The
[rule change example](../examples/tickets/examples/rule_change.rs) runs one
question against Vec, SQLite and a feed.

To find a possible new match independently of the data, use `before.compare(&after).added`. A witness
materializes into an entity that passes the new filter and fails the old one. Required
fields of a present nested object receive type-valid defaults when unconstrained.
Independent optional fields can remain absent. Inspect the verdict before materializing
if you need to distinguish `Unsatisfiable` from `Unknown`. Both yield `Ok(None)`.

## Order, windows and keyset pagination

The last `order_by` is primary. Earlier keys break ties. When all keys tie, a
collection retains its input order. SQL can return tied rows in either order, and
MongoDB uses `_id` as a final key. For repeatable windows across providers, end the
sort tuple with a unique key such as `id`.

<!-- example: sort -->
```rust
let stacked = tickets.order_by(|t| t.id)
    .order_by(|t| t.meta.priority.desc()).run()?;
let composite = tickets.order_by(|t| (t.meta.priority.desc(), t.id)).run()?;
let cheap_then_open = tickets.order_by(|t| t.points).take(2).query(|t| t.open).run()?;
```

For stateless keyset pagination over a totally ordered query, call `.seek_after(cursor.as_ref(), limit)`
to obtain a `SeekPage<Out>` with `items` and `next_cursor: Option<Cursor>`.
On a detached plan this creates a reusable question for one page. LinqR prepares
the cursor comparison, any implicit tie-breaker and the extra lookahead row once
per complete query. With `query.ask(&page)` the page inherits the query's order.
LinqR determines the unique key after combining the stages, even when a projection
has hidden the source key.
Pass the question to `source.ask(&page)`. Each permitted source checks every key,
including keys omitted from the output, and applies its own row scope. Build a new
question for the next cursor. Treat the cursor as opaque in application code.
It encodes the ordering values in reversible form. A guard checks both projection
and cursor access for each key. Following a cursor asks for nothing more: resuming
after it is a use of the cursor, so a key that refuses a filter still serves every
page. A masked key cannot be used in a cursor. Choose a public, unique sort key when
exposing pages.

A malformed page request fails during inspection or execution before a source read.
A guard checks explicit fields even if a window prevents LinqR from preparing
the order. Once LinqR can determine the order, the guard also checks implicit
keys, including for a zero limit or an invalid cursor. A denial takes precedence
over the page error. A guarded execution reports access failures as
`GuardedError::Denied` and page errors as
`GuardedError::Source(SeekError::…)`.

On a `Vec<T>` where `T: Ord`, Rust can resolve `tickets.max(...)` to `Ord::max`.
Use `LinqSource::max(&tickets, |t| t.points)` for the whole vector or
`tickets.query(|t| t.open).max(|t| t.points)` on a query. The same applies to `min`.

## Borrow, copy or move

<!-- example: collect -->
```rust
let top: Option<&Ticket> = tickets.order_by(|t| t.points.desc()).one().run()?;
let owned: Vec<Ticket> = tickets.query(|t| !t.open).collect().run()?;
let titles: HashMap<u64, String> = tickets.query(|t| !t.open)
    .select(|t| (t.id, t.title)).collect().run()?;
let points: BTreeMap<u64, i64> = tickets.query(|t| !t.open)
    .select(|t| (t.id, t.points)).collect().run()?;
```

`retain_query` filters a `Vec`, `VecDeque` or `HashSet` in place and returns the number removed.
`into_source` moves matching rows out of an owned `Vec` or `VecDeque`:

<!-- example: retain -->
```rust
let mut working = seed();
assert_eq!(working.retain_query(|t| t.open)?, 1);
let large: Vec<Ticket> = working.into_source().query(|t| t.points >= 8).run()?;
```

## Project and reuse rows

`#[derive(Projection)]` generates a value-namespace constructor `Summary(..)` for plain closures
and supports struct literals inside `q!`, without auxiliary `*Proj` wrapper names:

<!-- example: projection -->
```rust
#[derive(Projection)]
struct Summary { id: u64, priority: Priority, weight: i64 }

let weights = tickets.order_by(|t| t.id)
    .select(q!(|t| if t.open { t.points * 2 } else { 0 })).run()?;
let summaries = tickets.query(|t| t.tenant_id == 42 && t.open)
    .order_by(|t| t.id)
    .select(|t| Summary(t.id, t.meta.priority, t.points * 2))
    .run()?;
```

## Apply a plan to different collections

<!-- example: map -->
```rust
let by_id: HashMap<u64, Ticket> = seed().into_iter().map(|t| (t.id, t)).collect();
let critical = by_id.query(|t| t.meta.priority == Priority::Critical)
    .order_by(|t| t.id).run()?;
let backlog = Ticket::plan().query(|t| t.open)
    .order_by(|t| (t.meta.priority.desc(), t.id)).take(3);
let from_vec = tickets.apply(&backlog).run()?;
let from_map = by_id.apply(&backlog).run()?;
let queue: VecDeque<u64> = tickets.apply(&backlog).select(|t| t.id).collect().run()?;
```

## Bind a plan to different providers

Here `sqlite` is a `&Table<SqliteDriver, Ticket>` and `docs` is a `&Collection<JsonDocDriver, Ticket>`:

<!-- example: sources -->
```rust
let filtered = Ticket::plan().query(|t| t.open && t.meta.reviewer.is_none())
    .order_by(|t| (t.meta.priority.desc(), t.id)).skip(1);
let in_memory = tickets.apply(&filtered).run()?;
let from_sqlite: Vec<Ticket> = sqlite.apply(&filtered).await?;
let from_docs: Vec<Ticket> = docs.apply(&filtered).await?;
```

A mandatory filter runs before the first caller stage. Collections, datasets
and filesystem handles support borrowing for `.scoped(..)`. A reusable scoped
collection can initiate a join with `orders.join(items.on(|o, i| o.id == i.order_id))`.
Base single-entity sources also support `.permit(&permit)` and `.guarded(&guard, &ctx)`
for boundary column and row rules, and `.scoped_permit(&permit)` to lift a permit's
mandatory row scope into multi-relation joins.

<!-- example: scope -->
```rust
let tenant = sqlite.scoped(|t| t.tenant_id == 42);
let widened: Vec<Ticket> = (&tenant)
    .query(|t| t.points > 100).or(|_| true).order_by(|t| t.id).await?;
let first_two: Vec<Ticket> = (&tenant)
    .order_by(|t| (t.points, SortDir::Desc)).take(2).await?;
```

## Group members or compute measures

<!-- example: groups -->
```rust
let by_tenant: Groups<u64, &Ticket> = tickets.group_by(|t| t.tenant_id).collect().run()?;
assert_eq!(by_tenant.keys().copied().collect::<Vec<_>>(), [42, 99]);
assert_eq!(by_tenant.get(&42).len(), 4);
assert!(by_tenant.get(&7).is_empty());

let open = by_tenant.get(&42).query(|t| t.open && t.points > 4)
    .order_by(|t| t.points.desc()).run()?;
assert_eq!(open.iter().map(|t| t.id).collect::<Vec<_>>(), [2, 1]);

let by_priority: Groups<Priority, &Ticket> = tickets.group_by(q!(|t| t.meta.priority)).collect().run()?;
assert_eq!(by_priority.get(&Priority::Critical).len(), 2);
```

Portable measure projections push down server-side across SQLite, PostgreSQL, JsonDoc and MongoDB:

<!-- example: measures -->
```rust
let totals: BTreeMap<u64, (u64, i64)> = tickets
    .query(|t| t.points > 1)
    .group_by(|t| t.tenant_id)
    .select(|g| (g.key, (g.count(), g.sum(|t| t.points))))
    .collect()
    .run()?;
assert_eq!(totals, BTreeMap::from([(42, (3, 16)), (99, (1, 13))]));

let busiest = tickets.group_by(|t| t.tenant_id)
    .select(|g| (g.key, g.count()))
    .order_by(|r| (r.1.desc(), r.0))
    .one()
    .run()?;
assert_eq!(busiest, Some((42, 4)));
```

## Joins and relationships

LinqR supports composite-key `inner_join` (`.join`), `left_join` (yielding `NullableRow<R>` fields
on the right), `.has` / `.lacks` (`.with` / `.without`), declared `Rel<A, B>` relationships, and
qualified `having` subqueries:

<!-- example: join -->
```rust
let large = orders
    .with(items.having(|g| g.at_least(2)).on(|o, i| o.id == i.order_id))
    .select(|o| o.id)
    .run()?;
assert_eq!(large, [1]);

let regions: Vec<String> = orders
    .has(&items, |o, i| o.id == i.order_id)
    .select(|o| o.region)
    .distinct()
    .order_by(|r| *r)
    .run()?;
assert_eq!(regions, ["NA"]);

let by_region: Vec<(String, u64, Decimal)> = orders
    .query(|o| o.status == Status::Paid)
    .inner_join(&items, |o, i| o.id == i.order_id)
    .select(|o, i| (o.region, i.qty * i.unit_price))
    .group_by(|r| r.0)
    .select(|g| (g.key, g.count(), g.sum(|r| r.1)))
    .order_by(|r| r.0)
    .run()?;
assert_eq!(by_region, [("NA".into(), 2, dec("36.00"))]);
```

## Observe a run with `Monitor`

Attach a `Monitor` at the execution leaf via `.monitor(mon)` or request `(Output, RunReport)` via
`.report()`. Plans stay free of side effects and callbacks:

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
let (_, report) = samples
    .query(|s| s.active)
    .select(|s| s.score)
    .monitor(
        Monitor::new()
            .on_start(|facts| assert_eq!(facts.input_total, Some(3)))
            .on_item(|score: &i64, _| scores.push(*score))
            .on_percent(|p| println!("{p}%")),
    )
    .report()
    .run()?;
assert_eq!(scores, [80, 95]);
assert_eq!((report.progress.seen, report.progress.yielded), (Some(3), 2));
```

## Domain rules, `Permit` guards, and standing-query routing

`#[rules]` on an `impl Entity` block lowers methods across `&T`, unadorned closures and `q!`,
and harvests `#[must]` / `#[should]` doc-comments into `Entity::policy()`. `Policy<T>`
validates batches, explains failed clauses, audits sources (`.audit(&policy)`), and checks for
redundant or contradictory rules (`policy.audit_rules()`). The report lists a rule it could
not decide in `unchecked_codes`, and `is_clean()` is true only when that list and the issues
are both empty.

Save an audit with `Ticket::plan().audit(&policy)` and run it on multiple sources
with `source.ask(&audit)`. Its plan pushes down `policy.any_violating_filter()`, selecting
every row for which `policy.explain(&row)` is non-empty (both `Must` and `Warn` rules,
preserving `RuleSeverity`). Narrow with `policy.only(RuleSeverity::Must)` or
`policy.only(RuleSeverity::Warn)` to audit and push down a single severity.

`validate`, `triage`, `compliant_filter`, and `violating_filter` enforce `Must` rules only.
`audit_slice`, `triage`, and source audits stop on the first evaluation error
in any evaluated predicate. `validate` preserves the input in either
`Rejected::Violations { value, violations }` or `Rejected::Evaluation { value, error }`.
Guard division in the predicate when a zero denominator should fail the rule,
as in `|t| t.units != 0 && t.price / t.units > 5`. `explain` is diagnostic
and can report an individual rule's error in `Violation::error`.

At a base single-entity source boundary, `.guarded(&guard, &context)` borrows a `Sync`
context and `.permit(&permit)` attaches owned column rules and a sealed row filter.
Combining them checks all applicable rules in one flat binding. Use `(&checked).count().run()?`
to reuse a cloneable handle. A grant produced by `permit.and_filter(&extra)` shares its
original checks. A column guard preserves the known length of a collection.
Adding a row filter makes its input total unknown in either attachment order.
A collected result counts the rows in scope as its input. A reader opened with
`.rows()` on a scoped or permitted collection scans the collection underneath,
so it reports no input count and `Progress::seen` stays `None`.
`permit.matches(&filter, &row)` validates capture before checking membership.
It skips the caller's row expression when the scope excludes that row.

For multi-relation joins and semi-joins, attach row visibility per input
occurrence with `.scoped(..)` or `.scoped_permit(&permit)`. The latter applies only
the row predicate. Use it for trusted joins. Two inputs of the same Rust type keep
independent row scopes.

`on_access` observes approved column uses once every grant in the binding approves.
Repeated references with the same usage count once per grant. `Guard::new()` requires
explicit permission for each column use. `Guard::allow_unclassified()` makes
unclassified columns available unless a contributor denies access. Classified
columns still require a permit. A row scope alone leaves columns unrestricted.

`GuardContributor::veil` selects a formatter for a field and context before reading
any rows. It applies to presented scalars, including wire JSON. A typed Rust value
keeps its original data. Filtering or sorting on a masked field needs an explicit
permit. Cursor keys must be unmasked. `ColumnUsage::Explain` covers diagnostics.
An audit writes the values its rules read into each explanation, so a guarded handle
asks for `Explain` on those columns and refuses the audit when one of them is masked.
Explain such a row with `policy.explain_with(&row, handle.columns())`, which writes the
masked form.

With `feature = "router"`,
`Router<T>` indexes saved filters. Use `route` for an incoming event and `route_cdc`
for a row change.
