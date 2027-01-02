# Query reference

[Run your first query](wiki/Run-the-example.md) · [Operator quicksheet](QUICKSHEET.md) · [Recipes](SCENARIOS.md) · [Provider support](PROVIDERS.md)

Stages run in the order you write them. Use `query` to filter rows. Write the condition inline or give it a name and pass `&ready`. Use `select` to choose the output for each row. See [why stage order matters](wiki/Build-a-queue.md#why-stage-order-matters) for an example with `take(2)`.

- [Save a rule, plan or question](#rules-plans-and-questions) and [compare two rules](#bind-and-compare-rules)
- [Order and page results](#order-windows-and-keyset-pagination), [stream rows incrementally](#reading-rows-and-pages), or [observe progress](#observe-a-run-with-monitor)
- [Project fields](#project-and-reuse-rows), [group rows](#group-members-or-compute-measures), or [join sources](#joins-and-relationships)

A terminal asks for an answer. Use `.count()?` on a collection or synchronous
store and `.count().await?` on an asynchronous source. Choose `.all()` to
materialize rows, `.first()` for an optional first match or `.stream()` for a
cursor. Directly awaiting an asynchronous bound query materializes the same
answer as `.all().await`. Building the query does no work at the source.

With the prelude imported, vectors, arrays and slices keep Rust’s `.first()`
returning `Option<&T>`. For a fallible query use `tickets.query(|t| t.open).first()?`
or `tickets.ask(&Ticket::plan().first())?`. LinqR handles implementing `FirstRow`
can answer directly, for example `table.first().await?` on an async table.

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
establish sort and `page` uniqueness only once every key column is present in the sort
prefix, and emit a composite `PRIMARY KEY` in SQL DDL.
A nested struct (including `Option<Nested>`) contributes its leaf columns. Mark non-persisted
runtime fields such as caches or handles with `#[linqr(skip)]` or `#[linqr(ignore)]`.
Both exclude the field from the schema, proxy, wire rows and deltas. A whole row
moved through a feed keeps the field intact. Decoding from columns initializes it
with `Default` or a supplied expression such as `#[linqr(ignore, default = "17")]`.
For example,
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
| `Timestamp` | an instant, to the microsecond, UTC | `==` `<` | `linqr::Timestamp` (optional `chrono::DateTime<Utc>`, `time::OffsetDateTime`, `jiff::Timestamp`). Supports checked `Timestamp +/- Duration -> Timestamp` and `Timestamp - Timestamp -> Duration`. |
| `Duration` | signed microsecond span (`i64`) | `==` `<` | `linqr::Duration` (`ISO-8601` display). Supports checked `Duration +/- Duration`, unary `-Duration`, `.sum()`, `.min()`, `.max()`, `group_by` keys, and `Vec<Duration>`. |
| `Date` | a calendar day | `==` `<` | `linqr::Date` (optional `chrono::NaiveDate`, `time::Date`, `jiff::civil::Date`) |
| `Uuid` | 16 bytes | `==` `<` | `linqr::Uuid` sorts byte-wise (optional `uuid::Uuid`) |
| `Vector<N>` | fixed-dimension `f32` vector (`1 <= N <= 65535`) | `==` | Finite coordinates (`-0.0 == 0.0`). Supports exact `l2_distance`, `cosine_distance` and `inner_product` returning `f64` (orderable for exact Top-K) in both closures and `q!`. |
| `Vec<T>` (`T: ArrayElem`) | homogeneous array of non-null scalar values | `==` | Keeps `Vec<u8>` as `Bytes`. Supports `contains`, `len`, `is_empty`, `any`, and `all` in both closures and `q!`, plus `Option<Vec<T>>`. |
| `#[linqr(transparent)]` newtype | single-field tuple struct wrapping a column type | inherits inner | Derives `ColumnType`, `Field`, `OptionalField`, `Argument`, ordering, arithmetic (for numeric inners), and `ArrayElem` transparently. |
| a `#[derive(Queryable)]` enum | one of its variants | `==` `<` | declaration order |

### Missing values and arithmetic

LinqR predicates are two-valued Booleans. Equality treats two missing values as equal, while ordered comparisons return `false` whenever either operand is missing: for two `None` fields, `a == b` is `true` and `a <= b` is `false` (unlike Rust's `Option::cmp`, where `None <= None` is `true`). In sorts, missing values come first when ascending and last when descending.

For a row with optional fields `have` and `want`, both frontends include rows where both fields are `None`:

<!-- example: nullable -->
```rust
let plain = rows.query(|r| r.have == r.want);
let explicit = rows.query(q!(|r| r.have == r.want));
```

Both frontends also support `is_some`, `is_none`, `is_some_and`, `is_none_or`, `unwrap_or` (with a literal or another column), `unwrap_or_default`, `map`, and `and_then` on `Option<T>`, as well as `is_some_and` and `is_none_or` on `Option<NestedStruct>` passing the unwrapped nested proxy. `between` and vector distance methods (`l2_distance`, `cosine_distance`, `inner_product`) also accept either literals or columns across both frontends.

Text compares in Unicode scalar order (`t.title >= "M"` works in both closures and `q!`), case-sensitively and independent of locale.

`Decimal` division must be exact: `10 / 4` yields `2.5`, whereas `10 / 3` returns `EvalError::InexactDivision` because no finite decimal represents the quotient. Providers that cannot enforce exact decimal division refuse it; see the [provider matrix](PROVIDERS.md#conformance-matrix).

## Capture a predicate

`#[derive(Queryable)]` generates a proxy struct whose fields are typed `Val<T>` handles rather than plain Rust values, so Rust checks field names and operator types at compile time. Use a plain closure for ordinary expressions (`|t| t.open && t.id.is_in(&ids)`). Use `q!` for single-pass capture. `Ticket::rule` accepts either form. Keep closures pure and terminating. Captured Rust values become bound parameters. After a scalar `.select(...)`, dereference the scalar proxy with `*p` (for example, `.query(|p| *p > 6)`). Compare `Option<T>` fields to concrete values with `Some(...)` (for example, `t.assignee == Some("Jo")`).

LinqR may replay a plain closure to trace which branches it takes, so independent Boolean decisions can double the number of explored paths (a probe caps at 64 decisions, and a capture caps at 2,048 total). Counting matches with `terms.iter().filter(...).count() >= 2` fits at eight terms and hits `CaptureError::TotalDecisions` at nine; use `t.title.contains_at_least(terms, 2)` to express that threshold directly, or `q!` to lower a fixed Boolean expression in one pass. Both frontends share the arena limits of 1,024 nodes and 1,024 parameters. Call `try_rule` or `try_query` when you want capture errors immediately.

Only reference proxies, group keys, and measures created by the current closure. Reusing a handle from another builder produces `CaptureError::ForeignCapture`; to share logic across queries, save a rule, plan or question.

<!-- example: predicate -->
```rust
let min = 4;
let by_closure = tickets.query(|t| t.open && t.points >= min).all()?;
let by_macro = tickets.query(q!(|t| t.open && t.points >= min)).all()?;

let urgent = Ticket::rule(q!(|t| t.meta.priority >= Priority::High));
let urgent_open = tickets.query(urgent.and(|t| t.open).test()).all()?;
```

### Differences between the frontends

When a query does not compile, [Read a compiler error](DIAGNOSTICS.md) explains the
common messages.

| | Unadorned closure | `q!` |
| --- | --- | --- |
| How it is captured | Replays the decisions reached by the closure. Unused flags add no paths. | Rewritten at compile time and called once |
| Control flow | pure Rust over the supported proxy operations | `&&` `\|\|` `!`, comparisons, arithmetic, `if`/`else`, `match` on unit enums and literals with an `if` guard on any arm but the last, `let`, calls to predicate helpers taking the row (`#[rules]` methods) |
| Joined bindings | Flat closures (`\|a, b\| ..`) for `join`, `left_join`, `with`, `without`, `select`, `query`, and `sum` | Single- and multi-row `q!(\|a, b\| ..)` across joins and single-source stages |
| Inside `aggregate` or a group projection | `t.points.sum()` or `(t.points * 2).sum()` | `t.value(q!(\|r\| r.points * 2)).sum()` captures the operand explicitly |
| Wide entities | Direct proxy fields allow >128-column structs under default recursion limits | Single-pass AST lowering with zero replay budget |
| Rebinding values | capture a closure with current values | `q!(Ticket => \|t, min: i64\| t.points >= min)` returns a function that builds a rule for each threshold; `Ticket::rule(q!(\|t\| ..))` names an explicit rule |

## Rules, plans and questions

Use `Ticket::rule` to name a reusable condition once. Bind it at the start
of a query with `urgent.on(&tickets)`, or lend `urgent.test()` to any
predicate position (after `take`, `under`, or inside `every` / `Policy::must`).
Use `Ticket::value` to name a reusable value calculation for projections and
measures (`let price = Ticket::value(|t| t.points * 2);`).

<!-- example: named_condition -->
```rust
let urgent = Ticket::rule(|t| t.open && t.points >= 8);
let count = urgent.on(&tickets).count()?;
let everyone = tickets.every(urgent.test())?;
let nobody = tickets.none(urgent.test())?;
assert_eq!(nobody, count == 0);
let first_qualifies = urgent.matches(&tickets[0])?;

let total = urgent.count();
assert_eq!(tickets.ask(&total)?, count);
assert_eq!(urgent.matches(&tickets[0])?, first_qualifies);
```

A **rule** decides whether one row qualifies. Check it with
`urgent.matches(&ticket)?`. To use the rule inside a query stage or predicate
position, pass `urgent.test()` wherever you would write the closure.

- `urgent.on(&tickets).all()?` returns the urgent tickets.
- `tickets.every(urgent.test())?` checks the whole queue.
- `urgent.and(|t| t.id > 7)` narrows the rule. `urgent.or(|t| t.id == 7)`
  admits ticket 7 as well. Both leave `urgent` available.
- Combine rules with `&urgent & &large`, `&urgent | &large`, `!&urgent`
  or `urgent.except(&large)`.
- A `T::value` calculation returns a column value: with `let price = Ticket::value(|t| t.points * 2);`
  both `tickets.select(&price).all()?` and `tickets.sum(&price)?` infer the row type.
  Note that a plain closure helper works inside unadorned closures, while `rule.test()`
  and `q!` helpers compose inside `q!` expressions.

A **plan** can also contain ordering, windows or projections. For example,
`let top = urgent.order_by(|t| (t.points.desc(), t.id)).take(2);`
describes a selection whose membership depends on other rows. It cannot test
one ticket. Use `top.on(&tickets)`, or append a saved selection after a stage
with `then(&next)`. Later predicates see the surviving rows in the current shape.
Bind a one-shot feed by value, as in `feed.query(&qualifies)`. A bound query consumes that input when you ask for an answer.

When the input and delivery policy implement `Clone`, you can branch a bound
query. For example, `let page = tickets.order_by(|t| t.id).take(10);`
lets you ask `page.clone().count()?` and then `page.all()?`. Each branch
retains its source restrictions and runs separately. Cloning does not read
the source or pin a snapshot. Attach stateful observers to individual branches.

A **question** fixes the answer shape. Save `let count = urgent.count();`
and reuse `tickets.ask(&count)?` or `table.ask(&count).await?`.
Borrowing the rule or selection to build another question shares its plan.
Neither a rule nor a question caches results.

<!-- example: summary -->
```rust
let summary = Ticket::rule(|t| t.open)
    .aggregate(|t| (t.count(), t.points.sum()));
assert_eq!(tickets.ask(&summary)?, (4, 29));
let mut seen = Vec::new();
tickets
    .observe(Monitor::new().on_item(|&(n, total), _| seen.push((n, total))))
    .ask(&summary)?;
assert_eq!(seen, [(4, 29)]);
```

`ask` borrows the question. A synchronous call returns its answer immediately.
An async read starts on the first poll. Dropping an unpolled future performs
no read and emits no monitor events.

A query can also apply a saved question to its current output. For instance, `tickets.select(|t| t.points).ask(&first)` with `first = i64::plan().first()` merges the stages before opening the source and evaluates the projection only for the first row.

`at_least(k)` counts up to `k` selected rows and observes the same errors as `take(k).count()`. With `k == 0`, a streaming filter can finish without reading a row, although an earlier sort or group still reads its input and a feed still refuses unsupported stages. A known output length reports progress without guaranteeing the query will succeed.

Both `count()` and `aggregate(...)` evaluate fallible expressions in the final projection on every row they consume: after `.select(|t| 12 / t.points)`, both report division by zero if a selected ticket has zero points, unless a later projection drops that expression or a window excludes the failing row.

## Ordered lookups

Suppose an inbox requests tickets 7, 2, 7 and 4. The source returns tickets
4 and 7. Use `let found = Lookup::try_new([7, 2, 7, 4], rows)?;` to reconcile
the authorized rows with the request. The result contains three entries in
order, with a gap at 2. Duplicate or unexpected returned identities fail
construction. A hidden ticket and an absent ticket both leave a gap.

| Question | Expression | Answer |
| --- | --- | --- |
| Was 2 requested? | `found.contains_key(2)` | `true` |
| Was 2 visible? | `found.get(2)` | `None` |
| Was 9 requested? | `found.entry(9)` | `None` |
| Which tickets are missing? | `found.query(\|e\| e.value.is_none()).select(\|e\| e.key).all()?` | `[2]` |
| Which tickets are visible? | `found.into_values().map(\|t\| t.id).collect::<Vec<_>>()` | `[7, 4]` |

Use `found.try_entry(key)?` to distinguish invalid keys from unrequested ones.
Keys use the same conversions as `find`, including borrowed text, byte slices
and composite tuples. Identity uses validated scalar values. A hash set supplies
its own iteration order, which can differ across runs.

Borrowing a lookup lends entries. `found.into_entries()` moves them into a
vector. `found.into_source()` moves them into an owned query source. Both
release the index without cloning the model. Querying the optional value
requires a non-null column that distinguishes presence from absence.

A framework can accept `A: linqr::lookup::KeyRequest<K, C>` and call
`arg.dispatch(single, batch)`. Let the entity fix `K` and Rust infer `C`.
The callbacks choose the result types. A byte vector is a single binary key
for `K = Vec<u8>` and a batch for `K = u8`. Give an empty batch a type,
such as `Vec::<u64>::new()`. The host should return an empty result before
opening the source.

## Reading rows and pages

Choose how to receive the selected rows before the first read. The source
determines whether a read returns immediately or needs `.await`.

| Intent | Collection or blocking handle | Async table or feed |
| --- | --- | --- |
| Read one | `rows.next()?` | `rows.next().await?` |
| Choose the next batch size | `rows.pull(n)?` | `rows.pull(n).await?` |
| Read a fixed chunk | `chunks.next()?` | `chunks.next().await?` |
| Visit each item | `query.for_each(show)?` | `query.for_each(show).await?` |
| Stop on a failed write | `query.try_for_each(save)?` | `query.try_for_each(save).await?` |

Create `rows` with `query.stream()` or `chunks` with `query.chunks(n)?`. Each owns
one traversal. A zero chunk size fails before the source opens. Chunks do no
lookahead. On a vector or slice, native `chunks` still returns slices. Start
with a query for LinqR batches, for example `Ticket::plan().on(&tickets).chunks(20)?`.
For independent requests, use [stateless pages](#order-windows-and-keyset-pagination).

This loop passes batches from `ranked` to `render` until exhaustion (a `take` on the query caps the full traversal):

<!-- example: draw -->
```rust
let mut pages = ranked.stream();
while let Some(page) = pages.pull(20).await? {
    render(page);
}
```

If a timeout drops a pending `next` or `pull` future, the traversal still owns
the open operation, cursor and partial batch. A subsequent read can use another
size. A monitor observes each delivered item once. A source can recheck delivery
even when the traversal already holds all requested rows. Refusal discards
undelivered rows, leaves the output position unchanged and reports one source
error before closing the traversal. Dropping an unopened traversal
emits no events. Dropping one during startup reports the initial facts and cancellation.

Once started, a traversal reports one terminal event. Dropping it before
completion calls `on_cancel` with the number of delivered rows. A partially
filled page contributes nothing until delivery. After finish or failure,
dropping the traversal emits no further event. Cancellation ends local
delivery. [Resource release](PROVIDERS.md#cursor-lifetime) depends on the
source and a remote statement may continue running.

Only normal exhaustion returns `Ok(None)`. After a source failure, the first
read reports `PageError::Source` and later reads report `PageError::Closed`.
A zero-sized pull returns `PageError::ZeroSize` without advancing.

`for_each` and `try_for_each` return a `RunReport` on success. A handler runs
to completion before LinqR requests the next item. A failed read triggers
`on_error`. A failed handler returns its own error and cancels the remaining
traversal, triggering `on_cancel`. The failing item counts as delivered.

## Bind and compare rules

With `linqr`'s `verify` feature, compare two rules formally and
synthesize concrete counterexample witnesses without opening a database:

<!-- example: verify -->
```rust
use linqr::verify::Proof;

let backlog = q!(Ticket => |t, min: i64| t.open && t.points >= min);
let urgent = backlog(8);
let critical = backlog(13);

assert_eq!(critical.implies(&urgent), Proof::Proven);
assert!(matches!(urgent.implies(&critical), Proof::Counterexample(_)));
```

The verifier supports Booleans, unit enums, `InSet`, signed and unsigned integers, `Decimal`, finite
floats, `Date`, `Timestamp`, `Uuid`, `char`, `String` prefixes/suffixes and ordering, byte strings,
field-to-field inequality chains, `Witness::materialize()`, and `policy.audit_rules()`.

Define `let added = after.except(&before);` once. Count newly admitted rows with `tickets.query(added.test()).count()?`. Reverse the operands for rows leaving the set. The [rule change example](../examples/tickets/examples/rule_change.rs) runs one question across `Vec`, SQLite, and a `Feed`.

To search for a distinguishing row without data, use `added.is_satisfiable()`. Calling `materialize()` constructs an entity that satisfies `after` and fails `before`, filling unconstrained required fields of nested structs with valid defaults while leaving independent optional fields `None`. Inspect the verdict before calling `materialize()` if you need to tell `Unsatisfiable` apart from `Unknown`, since both return `Ok(None)`.

## Order, windows and keyset pagination

The last `order_by` is primary and earlier keys break ties. When all sort keys tie, collections keep input order, SQL engines may return tied rows in any order, and MongoDB falls back to `_id`. End the sort tuple with a unique key such as `id` for reproducible windows across providers.

<!-- example: sort -->
```rust
let stacked = tickets.order_by(|t| t.id)
    .order_by(|t| t.meta.priority.desc()).all()?;
let composite = tickets.order_by(|t| (t.meta.priority.desc(), t.id)).all()?;
let cheap_then_open = tickets.order_by(|t| t.points).take(2).query(|t| t.open).all()?;
```

Call `ranked.page(20).run()?` on a collection or blocking table. Use
`ranked.page(20).await?` on an async table. Each request reads up to 21
ordered results. The extra row determines `has_more` and stays out of
`items`. If there is more, `next` points at the last item delivered.
Following `next` on unchanged input returns the ordered result exactly once.

- Resume with `ranked.page(20).after(previous.next)`. Pass an owned or
  borrowed `Cursor`, token text (`String` or `&str`), or an option of either.
  Omit `after` for page one. A typed `None` also starts there, so stop
  iterating when `next` is absent.
- Jump with `ranked.page(20).number(3)`. This skips 40 rows and can be
  slower than resuming from a cursor. The returned `next` works normally.
  Zero, overflowing windows, prior `skip` or `take`, and combining positions
  are invalid. A bound request allows one position at compile time.
- Request `ranked.page(20).number(3).with_total()` for a `CountedPage`
  with `total: usize`. This counts the matching population before **both**
  offset and cursor, even on an empty last page. Ordinary pages never count.

In memory both passes share one input. Scoped or one-shot inputs may buffer
visible rows. SQL and document adapters run a separate count followed by a
bounded read. Async adapters need a cloneable handle. For one consistent view
use a handle that pins the same snapshot for both operations, such as a
transaction with suitable isolation. With independent reads, concurrent writes
can change the answer between operations. Always use `has_more` from the page
read. Separate page requests also have no implicit snapshot.

Choose an order that distinguishes every row in the result.

- For individual tickets, LinqR fills in missing parts of the declared entity
  key as ascending tie-breakers. The key can be hidden by a projection. A
  history that allows the same ticket to appear twice cannot use that key.
- For a report grouped by tenant and priority, two groups might have the same
  count. Sort by count and both parts of the group key, for example
  `order_by(|r| (r.1.desc(), r.0.0, r.0.1))` after
  `select(|g| (g.key(), g.count()))`. The groups are unique even when tickets
  repeat. Sorting by count and tenant alone returns
  `SeekError::RequiresUniqueSortKey`.

On a detached plan, `page` builds a reusable question for one page.
`query.ask(&page)` inherits the query's order. LinqR prepares the comparison,
tie-breakers and one-row lookahead once for the complete query. Build a fresh
question for each subsequent cursor.

`source.ask(&page)` applies the source's row scope. Treat cursors as opaque
in application code. Their order values are reversible, so guards check
projection and cursor access even for hidden keys. A masked key cannot be
used in a cursor. Following the cursor does not require filter permission
on those keys.

Malformed page requests fail before reading from the source. Guards check explicit fields even when a window prevents preparing the order, and check implicit keys once the order is known (including for zero limits or invalid cursors), with access denials taking precedence over `SeekError` (`GuardedError::Denied` vs `GuardedError::Source(SeekError::…)`).

On a `Vec<T>` where `T: Ord`, Rust resolves `tickets.max(...)` to `Ord::max`. Call `LinqSource::max(&tickets, |t| t.points)` on the vector or `.max(|t| t.points)` after a query stage (the same applies to `min`).

## Borrow, copy or move

<!-- example: collect -->
```rust
let top: Option<&Ticket> = tickets.order_by(|t| t.points.desc()).first()?;
let owned: Vec<Ticket> = tickets.query(|t| !t.open).collect()?;
let titles: HashMap<u64, String> = tickets.query(|t| !t.open)
    .select(|t| (t.id, t.title)).collect()?;
let points: BTreeMap<u64, i64> = tickets.query(|t| !t.open)
    .select(|t| (t.id, t.points)).collect()?;
```

Choose a map when the last value for each key should win. Supply a total order
if duplicate keys are possible. To keep every value, collect pairs into a
vector or use [groups](#group-members-or-compute-measures) to retain the members of each key.

`retain_matching` filters a `Vec`, `VecDeque` or `HashSet` in place and returns the number removed.
`into_source` moves matching rows out of an owned `Vec` or `VecDeque`:

<!-- example: retain -->
```rust
let mut working = seed();
assert_eq!(working.retain_matching(|t| t.open)?, 1);
let large: Vec<Ticket> = working.into_source().query(|t| t.points >= 8).all()?;
```

## Project and reuse rows

`#[derive(Projection)]` generates a value-namespace constructor `Summary(..)` for plain closures
and supports struct literals inside `q!`, without auxiliary `*Proj` wrapper names:

<!-- example: projection -->
```rust
#[derive(Projection)]
struct Summary { id: u64, priority: Priority, weight: i64 }

let weights = tickets.order_by(|t| t.id)
    .select(q!(|t| if t.open { t.points * 2 } else { 0 })).all()?;
let summaries = tickets.query(|t| t.tenant_id == 42 && t.open)
    .order_by(|t| t.id)
    .select(|t| Summary(t.id, t.meta.priority, t.points * 2)).all()?;
```

On a saved plan, `plan.projection_origins()` walks explicit output slots in
declaration order. For the selection above, `id` and `priority` yield
`linqr::ir::ColumnOrigin::Direct { schema, field }`. Read `schema.col(field).notes`
for the original leaf, including a leaf reached through an optional nested row.
The same output type can forward different fields in another query.

`weight` yields `ColumnOrigin::Derived`. Call
`plan.visit_projection_sources(2, |schema, field| ...)` to inspect the inputs
to that calculation. A literal has no input leaves. Array element definitions
retain the notes attached to the array column.

## Apply a plan to different collections

<!-- example: map -->
```rust
let by_id: HashMap<u64, Ticket> = seed().into_iter().map(|t| (t.id, t)).collect();
let critical = by_id.query(|t| t.meta.priority == Priority::Critical)
    .order_by(|t| t.id).all()?;
let backlog = Ticket::rule(|t| t.open)
    .order_by(|t| (t.meta.priority.desc(), t.id)).take(3);
let from_vec = backlog.on(&tickets).all()?;
let from_map = backlog.on(&by_id).all()?;
let queue: VecDeque<u64> = backlog.on(&tickets).select(|t| t.id).collect()?;
```

## Bind a plan to different providers

Here `sqlite` is a `&Table<SqliteDriver, Ticket>` and `docs` is a `&Collection<JsonDocDriver, Ticket>`:

<!-- example: sources -->
```rust
let filtered = Ticket::rule(|t| t.open && t.meta.reviewer.is_none())
    .order_by(|t| (t.meta.priority.desc(), t.id)).skip(1);
let in_memory = filtered.on(&tickets).all()?;
let from_sqlite: Vec<Ticket> = filtered.on(sqlite).all().await?;
let from_docs: Vec<Ticket> = filtered.on(docs).all()?;
```

A mandatory filter runs before the first caller stage. Collections, datasets
and filesystem handles support borrowing for `.scoped(..)`. A reusable scoped
collection can initiate a join with `orders.join(items.on(|o, i| o.id == i.order_id))`.
Use `source.under(&rule)` for a named row restriction or `source.under(&permit)`
to enforce both row and column grants. Give each join input its own row rule.
A source carrying column checks cannot become a join input.

<!-- example: scope -->
```rust
let tenant = sqlite.scoped(|t| t.tenant_id == 42);
let any_status = Ticket::rule(|t| t.open).or(|t| !t.open);
let widened: Vec<Ticket> = tenant.query(any_status.test())
    .order_by(|t| t.id).all().await?;
let first_two: Vec<Ticket> = (&tenant)
    .order_by(|t| (t.points, SortDir::Desc)).take(2).all().await?;
```

## Group members or compute measures

Count rows with `t.count()`. Put `sum()`, `min()`, `max()` or `avg()` on
the value you want to measure. A missing estimate still counts as a
ticket. It contributes nothing to the sum or the average. `min` and `max`
return an `Option` even for required fields. An empty selection has no extrema.

For double credit on estimates of eight points or more, use an ordinary `if`.

<!-- example: measure_inputs -->
```rust
let open = Ticket::rule(|t| t.open);
let credit = tickets.query(open.test()).aggregate(|t| {
    let earned = if t.points >= 8 { t.points * 2 } else { t.points };
    (t.points.sum(), earned.sum())
})?;
assert_eq!(credit, (29, 50));
assert_eq!(tickets.take(0).max(|t| t.points)?, None);

let missing = [None::<i64>, None];
let estimates = missing.aggregate(|n| (n.count(), n.sum(), n.max()))?;
assert_eq!(estimates, (2, 0, None));

let workload = open.aggregate(|t| (t.count(), t.points.sum()));
let points = open.select(|t| t.points);
let totals = points.aggregate(|n| (n.count(), n.sum()));
assert_eq!(tickets.ask(&workload)?, (4, 29));
assert_eq!(tickets.ask(&totals)?, (4, 29));

let doubled = Ticket::value(|t| t.points * 2);
let estimates = open.aggregate(|t| (t.value(&doubled).sum(), (t.points * 2).max()));
assert_eq!(tickets.ask(&estimates)?, (58, Some(26)));
```

Use `value` for a saved selector, a `q!` expression or a plain Boolean
field, such as `t.value(|row| row.open).max()`. The outer closure may run
more than once as LinqR traces branches. Choose the value inside the
branch and apply the measure to the result.

After `group_by`, `g.key()` returns the grouping key. A column named `key`
remains `g.key`. On a collection, `g.rows()` keeps the members of a group.
To get all the members without computing measures, collect into `Groups`.

<!-- example: groups -->
```rust
let by_tenant: Groups<u64, &Ticket> = tickets.group_by(|t| t.tenant_id).collect()?;
assert_eq!(by_tenant.keys().copied().collect::<Vec<_>>(), [42, 99]);
assert_eq!(by_tenant.get(&42).len(), 4);
assert!(by_tenant.get(&7).is_empty());

let open = by_tenant.get(&42).query(|t| t.open && t.points > 4)
    .order_by(|t| t.points.desc()).all()?;
assert_eq!(open.iter().map(|t| t.id).collect::<Vec<_>>(), [2, 1]);

let by_priority: Groups<Priority, &Ticket> = tickets.group_by(q!(|t| t.meta.priority)).collect()?;
assert_eq!(by_priority.get(&Priority::Critical).len(), 2);
```

Portable measure projections push down server-side across SQLite, PostgreSQL, JsonDoc and MongoDB:

<!-- example: measures -->
```rust
let totals: BTreeMap<u64, (u64, i64)> = tickets
    .query(|t| t.points > 1)
    .group_by(|t| t.tenant_id)
    .select(|g| (g.key(), (g.count(), g.points.sum())))
    .collect()?;
assert_eq!(totals, BTreeMap::from([(42, (3, 16)), (99, (1, 13))]));

let busiest = tickets.group_by(|t| t.tenant_id)
    .select(|g| (g.key(), g.count()))
    .order_by(|r| (r.1.desc(), r.0))
    .first()?;
assert_eq!(busiest, Some((42, 4)));
```

To keep the top or bottom `n` rows *within each group* (per-group Top-K / SQL `ROW_NUMBER() OVER (PARTITION BY ...)`), chain `.top(n, key)`, `.bottom(n, key)`, or `.order_by(key).skip(s).take(t)` after `group_by`:

<!-- example: group_window -->
```rust
let top_per_tenant = tickets
    .group_by(|t| t.tenant_id)
    .top(2, |t| (t.points, t.id))
    .order_by(|t| t.id)
    .all()?;
```

Per-group windows emit rows in unspecified cross-partition order (like `group_by`), so append `.order_by(..)` when a total delivery order is needed. They push down across SQLite, PostgreSQL, JsonDoc, MongoDB, Parquet, Redb, and Qdrant.

### Row-preserving analytic windows

Unlike `group_by(..).select(..)`, which collapses each group into one summary row, `.window()` and `.window_by(|t| key)` preserve every surviving row and attach window columns: `row_number()`, `rank()`, `dense_rank()`, `lag(val, offset)`, `lead(val, offset)`, running aggregates (`running_count()`, `running_sum(val)`, `running_min(val)`, `running_max(val)`, `running_avg(val)`), full-partition frames (`partition().sum(val)`), and explicit row frames (`rows(FrameBound::Preceding(1), FrameBound::CurrentRow).sum(val)`).

<!-- example: analytic_window -->
```rust
let ranked = tickets
    .window_by(|t| t.tenant_id)
    .order_by(|t| (t.points, t.id))
    .select(|w| (w.id, w.row_number(), w.lag(w.points, 1), w.running_sum(w.points)))
    .order_by(|r| r.0)
    .all()?;
```

The row that makes a decision matters. To use the **previous row's flag**,
choose the input with `w.lag(w.value(|t| if t.open { t.points } else { 0.into() }), 1)`.
The same selector can use `w.value(q!(|t| if t.open { t.points } else { 0 }))`.

To use the **current row's flag**, select the flag and both window results,
then choose in a following `select`. For example,
`.select(|w| (w.open, w.running_count(), w.partition().count()))`
followed by `.select(|r| if r.0.is_true() { r.1 } else { r.2 })`
returns the running count for open rows and the full count for closed rows.
Choosing a window function, frame, offset or operand by branching in the
outer window selector fails capture. A branch with no row expression to
carry its check also fails capture.

Use `query`, `order_by`, `skip` and `take` on the results as usual. SQL providers
use `OVER` and document providers use `$setWindowFields` for supported
[window operations](PROVIDERS.md#conformance-matrix).

## Joins and relationships

Name the two roles once. `join` emits each matching pair. `left_join` also
keeps unmatched parents, with optional right fields. `with` and `without`
keep each qualifying parent occurrence once. Combine equalities with `&&`
for a composite key, or write arbitrary cross-entity non-equijoin (theta)
predicates (`o.id == i.order_id && i.qty > o.min_qty`, range checks, or pure
inequalities), which evaluate before `left_join` null-padding across all tiers.

For one use, write `orders.join(items.on(|o, i| o.id == i.order_id))`.
The enclosing join supplies the row types. Inline keys are noncapturing.
Use `Rel::<Order, OrderItem>::new(...)` to capture a local choice of key,
reuse a condition or apply a per-parent test. The declaration holds no data
source. Each `lines.on(&items)` supplies the child rows for that use.

<!-- example: join -->
```rust
let lines = Rel::<Order, OrderItem>::new(|o, i| o.id == i.order_id);
let large = orders.with(lines.on(&items).at_least(2))
    .select(|o| o.id).all()?;
assert_eq!(large, [1]);

let amounts = orders.left_join(lines.on(&items))
    .select(|o, i| (o.id, i.qty)).all()?;
assert_eq!(amounts, [(1, Some(dec("2"))), (1, Some(dec("3"))),
                     (2, Some(dec("1"))), (3, None)]);

let regions: Vec<String> = orders.with(lines.on(&items))
    .select(|o| o.region)
    .distinct()
    .order_by(|r| *r).all()?;
assert_eq!(regions, ["NA"]);

let by_region: Vec<(String, u64, Decimal)> = orders
    .query(|o| o.status == Status::Paid)
    .join(lines.on(&items))
    .select(|o, i| (o.region, i.qty * i.unit_price))
    .group_by(|r| r.0)
    .select(|g| (g.key(), g.count(), g.1.sum()))
    .order_by(|r| r.0).all()?;
assert_eq!(by_region, [("NA".into(), 2, dec("36.00"))]);
```

`lines.on(items.query(&shipped))` limits the children **before**
counting or summing. Quantifiers include `at_least(n)`, `at_most(n)`,
`exactly(n)`, `every(rule.test())`, `every_with(|o, i| ...)`, and
`sum(value).{above, at_least, below, at_most}(threshold)`. Semi-join `on`
predicates can also carry correlated cross-entity residuals alongside equijoin
keys (for example, `o.id == i.order_id && i.unit_price * o.tax_rate >= threshold`).
`every` and `every_with` hold vacuously for an empty set, and `at_least(0)`,
`at_most(n)`, and `sum(value).above(-1)` admit a parent with no matching children.
See [per-parent tests](SCENARIOS.md#20-which-orders-have-enough-qualifying-items).

To save a question before either source exists, start with a parent rule.
With `let ids = paid.without(&lines).select(|o| o.id).all();`, ask for
missing orders using `(&orders, &items).ask(&ids)?`. The first input
supplies the parent role even when both inputs have the same row type.

## Observe a run with `Monitor`

Use `.measure()` before a terminal to receive `(answer, report)`.
Use `.observe(monitor)` for the same report with item or lifecycle callbacks.
Use `query.observe(monitor).stream()` or `query.observe(monitor).chunks(n)?` to
observe a traversal. For a progress callback alone, use `query.on_progress(render)`.
A monitor without item callbacks can observe different answer types across runs.
Plans contain no callbacks.

`position()` counts rows delivered to the caller. `total()` and `percent()` on
a cursor describe selected output only. Request `with_total()` before the
terminal to let a supporting source compute that total. This can delay the
first delivery. Without a request, a source may still know the total for free.
`Progress::output_percent()` stays unknown without a selected total, while
`Progress::percent()` and `Monitor::on_percent` can also report known input
progress. An open feed has neither denominator.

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
    .observe(
        Monitor::new()
            .on_start(|facts| assert_eq!(facts.input_total, Some(3)))
            .on_item(|score: &i64, _| scores.push(*score))
            .on_percent(|p| println!("{p}%")),
    )
    .all()?;
assert_eq!(scores, [80, 95]);
assert_eq!((report.progress.seen, report.progress.yielded), (Some(3), 2));
```

For a prepared wire answer, use `rows.measure().ask(&question)?` for a
report or `rows.observe(monitor).ask(&question)?` for lifecycle callbacks.
A filter prefix is checked against the combined grants. Other prefix stages
are refused. If errors may contain sensitive values, configure
`TracingMonitor::new("read").with_error_kinds_only(true).monitor()`.

## Domain rules, `Permit` guards, and standing-query routing

`#[rules]` on an `impl Entity` block lowers methods across `&T`, unadorned closures and `q!`,
and harvests `#[must]` / `#[should]` doc-comments into `Entity::declared_policy()?`.
Bare attributes use the method name as the code. For a code that survives method
renames use `#[must("CAPACITY")]` or `#[should("SIZE", "Split large tickets")]`.
An explicit description takes precedence over doc comments, then `Rule CODE`.
Private predicates work without separate row callers. Registrations follow
the predicates' `cfg` conditions. A block with all invariants disabled still
provides an empty declaration.
Use `T: DeclaredPolicy` for generic retrieval. A named struct can opt into an empty
declaration with `#[linqr(no_policy)]` instead of declaring invariants. For an
independent set of checks, start with `Policy::<T>::new()`. `Policy<T>`
validates batches, explains failed clauses, audits sources (`.audit(&policy)`), and checks for
redundant or contradictory rules (`policy.audit_rules()`). The report lists a rule it could
not decide in `unchecked_codes`, and `is_clean()` is true only when that list and the issues
are both empty.

The macros default to `::linqr`. When a facade re-exports LinqR at `facade::api`,
use `#[linqr(crate = facade::api)]` on types deriving `Queryable` or `Projection`,
`#[rules(crate = facade::api)]` on each impl, and
`q!(crate = facade::api; |t| t.points > 0)` for explicit expressions.
An impl passes its path through to its generated expressions. A quoted module
path such as `"facade::api"` works too.

`policy.rule(code)` borrows the ordinary `Rule<T>` behind a declaration.
It returns `None` for an unknown code. A finding names a condition that
**failed**. Given that condition, `rule.failing()` selects other rows
with the same problem. This also works for warnings. A warning never
changes which rows pass the policy.

Declarations are checked individually. Combining their predicates has
the same expression limit as ordinary rule composition. To check a large
scope before sharing it, use `let scope = policy.passing(); scope.prepare()?;`.
A refused scope fails even on empty input.

Save an audit with `Ticket::plan().audit(&policy)` and run it on multiple sources
with `source.ask(&audit)`. The audit pushes down a single condition, selecting
every row for which `policy.explain(&row)` is non-empty (both `Must` and `Warn` rules,
preserving `RuleSeverity`). Narrow with `policy.only(RuleSeverity::Must)` or
`policy.only(RuleSeverity::Warn)` to audit and push down a single severity.

`policy.passing()` and `policy.failing()` are rules over required checks.
`rule.failing()` also works on a single rule. Use `policy.validate(value)`
for one submission, `policy.validate_batch(batch)` for all-or-nothing
acceptance, and `policy.triage(&rows)` to separate accepted and rejected rows.
Validation and triage finish each rejected row’s required checks before
evaluating the next row. A source audit first fetches the selected rows,
then explains each of them. Either step can fail. A failed check can
short-circuit selection, but independent checks still run for a diagnosis. `validate` preserves the input in either
`Rejected::Violations { value, violations }` or `Rejected::Evaluation { value, error }`.
Guard division in the predicate when a zero denominator should fail the rule,
as in `|t| t.units != 0 && t.price / t.units > 5`. `explain` is diagnostic
and can report an individual rule's error in `Violation::error`.

Use `source.under(&permit)` to attach a sealed row rule and column checks.
`let grant = guard.on(&context);` borrows a request context. Attach it with
`source.under(&grant)`. `Permit::from(rule)` grants row access without column
restrictions. `Permit::new(rule, guard, context)` owns both. Repeated grants
intersect, and `permit.and(&extra)` combines them before binding.

A column guard preserves the known length of a collection. A row rule hides
the input total. Collected results report the in-scope count, while `stream()`
leaves `Progress::seen` unset on scoped collections. `permit.matches(&rule, &row)`
checks column access and skips the caller predicate on excluded rows.

A reusable business rule becomes a mandatory restriction only when the
host seals it on a source or in a grant. `tickets.under(&policy.passing())`
restricts rows. `tickets.query(policy.passing().test())` is a caller selection.
Keep the unrestricted source with the host.

To review a saved question, use `let checked = question.under(&permit)?;`.
`checked.describe()` redacts parameters. `table.ask(&checked).await?` runs
with the same permit, checking current grants before reading. Review alone
publishes no access events. For joins, `orders.under(&buyer)` and
`items.under(&seller)` each take a row rule, even in a self-join.

At execution, `on_access` fires once per grant for each approved column use after every grant in the binding approves. `Guard::new()` requires explicit grants for all column uses, whereas `Guard::allow_unclassified()` allows unclassified columns unless a contributor denies them (classified columns still need a grant, and a row scope alone does not restrict columns).

`GuardContributor::veil` chooses a formatter for a field and context before reading rows, applying to presented scalars including wire JSON while leaving typed Rust values intact. Filtering or sorting on a masked field requires an explicit permit, and cursor keys must be unmasked. `ColumnUsage::Explain` governs diagnostics: because an audit embeds the values its rules read into each explanation, a guarded handle requires both `Filter` and `Explain` for each tested field, even when an earlier check selects every row. A masked field cannot appear in a cleartext audit. To explain rows with masked values, call `policy.explain_with(&row, handle.columns())`. See [`linqr-wire`'s column-grant and veiling example](../adapters/linqr-wire/README.md#column-grants-and-veiling) for a complete runnable implementation of `GuardContributor` and `Permit::new`.

With `feature = "router"`, `Router<T>` indexes saved rules. Call `route` for incoming events and `route_cdc` for whole-row changes. For projected answers, `router.route_pair(before, after)?` returns `(id, was, now)` for each rule matching either side. Pass those sides to `selection.change(was, now)?` so the listener compares only its own visible fields.
