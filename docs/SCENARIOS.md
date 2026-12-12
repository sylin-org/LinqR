# LinqR by example

Start with a [yes-or-no question](#1-is-any-ticket-open), [reuse a filter](#4-does-this-rule-apply-to-another-queue),
[join orders and items](#6-what-is-the-value-of-all-paid-order-items) or
[follow a changing total](#19-render-a-total-and-follow-updates).

Import `linqr::prelude::*` and derive `Queryable` on the row types.
The ticket examples use this `Vec` in the order shown.
[Look up an operator](QUICKSHEET.md).

| id | owner | open | points |
| ---: | ---: | :---: | ---: |
| 1 | 7 | false | 13 |
| 2 | 7 | true | 5 |
| 3 | 9 | true | 8 |
| 4 | 7 | true | 8 |

## 1. Is any ticket open?

<!-- example: exists -->
```rust
let any_open = tickets.query(|t| t.open).exists()?;
```

**Result** · `true`. The second ticket is the first match. The collection executor can stop there.

## 2. How many points are open?

<!-- example: sum -->
```rust
let open = tickets.query(|t| t.open);
let points = open.sum(|t| t.points)?;
```

**Result** · `21`. Binding `open` describes a query. The engine scans the vector once and adds 5, 8 and 8. Call `.to_vec()?` when the caller also needs the rows.

<!-- example: materialized -->
```rust
let open = tickets.query(|t| t.open).to_vec()?;
let points = open.sum(|t| t.points)?;
```

Here `open` holds three `&Ticket` references and the sum reads those three rows.

## 3. Which tickets go on the first page?

<!-- example: first_page -->
```rust
let first_page = tickets.query(|t| t.open)
    .order_by(|t| (t.points.desc(), t.id))
    .take(2)
    .select(|t| t.id)
    .to_vec()?;
```

**Result** · `[3, 4]`. The closed 13-point ticket is filtered out before ranking. Descending points put the two 8-point tickets first, and ascending ID breaks the tie. To get the next page, insert `.skip(2)` before `.take(2)`.

## 4. Does this rule apply to another queue?

<!-- example: queue -->
```rust
let priority_backlog = q!(Ticket => |t| t.open && t.points >= 8);
let here = tickets.query(&priority_backlog).count()?;
let elsewhere = other_queue.query(&priority_backlog).exists()?;
```

**Result** · `here` is `2`. If the other queue contains only a closed 8-point ticket, `elsewhere` is `false`. Both sources use the same named predicate. To save the ordering and window as well, build a full plan.

<!-- example: next_id -->
```rust
let top_open = Ticket::plan().query(&priority_backlog)
    .order_by(|t| (t.points.desc(), t.id)).take(1);
let next_id = tickets.apply(&top_open).select(|t| t.id).first()?;
```

The result is `Some(3)`. The plan selects one ticket before the caller asks for its ID.

## 5. How is open work split between owners?

<!-- example: workload -->
```rust
let workload = tickets.query(|t| t.open)
    .group_by(|t| t.owner)
    .select(|g| (g.key, g.count(), g.sum(|t| t.points)))
    .to_vec()?;
```

**Result** · `[(7, 2, 13), (9, 1, 8)]`. Each output row contains an owner, a ticket count, and a point total. On collections, groups appear in the order of their first rows. For a repeatable
order on a database, append `.order_by(|r| r.0)` to the projection. SQLite,
PostgreSQL and MongoDB can [group and sum at the source](PROVIDERS.md#grouping-and-joins).

## 6. What is the value of all paid order items?

<!-- example: paid -->
```rust
let paid_total = orders.query(|o| o.status == Status::Paid)
    .join(items.on(|o, i| o.id == i.order_id))
    .sum(|_, i| i.item_value * i.item_count)?;
```

A paid order has two items, two units at 10 and three at 5. A pending order has one item worth 100. **The total is 35.** The filter admits the paid order, the join emits its two matching items, and the sum checks each `i64` product and running total. A second copy of the first item raises the total to 55. With no matching items the total is zero.

For MongoDB, import `linqr_mongodb::MongoDatabase` and bind the two collections. Run the query above unchanged.

<!-- example: mongo_orders -->
```rust
let db = MongoDatabase::connect(uri, database_name)?;
let orders = db.collection::<Order>("orders");
let items = db.collection::<OrderItem>("items");
```

Use `.sum(..).await?` on SQLite, PostgreSQL and async MongoDB. Adding `.select(|o, i| (o.region, i.item_value * i.item_count))`
turns the join into a projected stream that composes directly into `.group_by(..)`, `.order_by(..)`,
`.watch()`, or `.paging()`. [Supported join shapes](PROVIDERS.md#grouping-and-joins)

## 7. How do I watch open tickets as they arrive?

Save the projection once. Each execution supplies its own facts and delivers each matching ID to the callback.

<!-- example: watch_ids -->
```rust
let open_ids = Ticket::plan().query(|t| t.open).select(|t| t.id);
let show_id = |id| println!("open ticket {id}");
let show_percent = |p| println!("{p}%");

let local = tickets.apply(&open_ids).on_each(show_id).on_percent(show_percent).run()?;

let sqlite = sqlite.with_exact_output_total();
let from_sqlite = sqlite.apply(&open_ids).on_each(show_id).on_percent(show_percent).await?;

let live = linqr_stream::Feed::new(incoming);
let streamed = live.apply(&open_ids).on_each(show_id).on_percent(show_percent).await?;
```

For MongoDB, wrap the async driver collection and reuse the same plan and callbacks.

<!-- example: mongo_watch -->
```rust
let collection = linqr_mongodb::AsyncMongoCollection::<Ticket>::new(collection)
    .with_exact_output_total();
let remote = collection.apply(&open_ids).on_each(show_id).on_percent(show_percent).await?;
```

With the four tickets above, Vec examines four rows and delivers three IDs. SQLite and MongoDB
count three results, so each delivered ID advances their percentage. An open feed delivers IDs
as tickets arrive. Its percentage callback stays silent. Closing the feed completes the watch
and returns the arrival and result counts. Use `take(n)` to finish after `n` matches while the
sender is still open.

## 8. Pull the next page when the caller asks

<!-- example: pages -->
```rust
let mut pages = tickets.query(|t| t.open)
    .order_by(|t| (t.points.desc(), t.id))
    .take(3)
    .select(|t| t.id)
    .paging();

assert_eq!(pages.pull(2)?, Some(vec![3, 4]));
assert_eq!(pages.position(), 2);
assert_eq!(pages.pull(2)?, Some(vec![2]));
assert_eq!(pages.pull(2)?, None);
```

The filter leaves three tickets. The limit applies across the whole traversal. A SQLite or
MongoDB pager uses the same query with `.await?` on each pull. Those adapters can supply an
exact selected total through `.with_exact_output_total()`. A local filter can also leave
the total unknown even when the input length is known.

## 9. Count the backlog and its points in one result

<!-- example: backlog -->
```rust
let backlog = Ticket::plan().query(|t| t.open);
let (count, points) = tickets.apply(&backlog)
    .summarize(|g| (g.count(), g.sum(|t| t.points)))?;
assert_eq!((count, points), (3, 21));
```

An async SQLite or MongoDB handle uses the same saved plan and measure builder. Await the
terminal to receive the tuple computed by the database.

<!-- example: totals -->
```rust
let totals = db.apply(&backlog)
    .summarize(|g| (g.count(), g.sum(|t| t.points))).await?;
```

You can combine `g.count()`, `g.sum(..)`, `g.min(..)`, `g.max(..)`, and `g.avg(..)` in one `.summarize(|g| ..)` call across collections, `Feed`, SQLite, and MongoDB. Specify a total order
when intermediate integer overflow can depend on the order of addition. See the
[quicksheet](QUICKSHEET.md#move-a-summary-to-a-database) for handle setup.

Both values describe the same selected rows. An empty result yields `(0, 0)`.
A checked overflow fails the summary. Vec uses one scan, SQLite uses one SQL statement,
and MongoDB uses one ordered aggregation.

## 10. Find paid orders waiting for their first item

<!-- example: waiting -->
```rust
let waiting = orders.query(|o| o.status == Status::Paid)
    .without(items.on(|o, i| o.id == i.order_id))
    .select(|o| o.id)
    .to_vec()?;
```

`without` keeps each paid order that has no matching item. `with` keeps each paid order
that has a match, including an order with several matching items exactly once per left
occurrence. Use one database binding for both sides. [Supported join shapes](PROVIDERS.md#grouping-and-joins)

Save both inputs when you want to run the same question on another pair of sources.

<!-- example: bind -->
```rust
let waiting = orders.query(|o| o.status == Status::Paid)
    .without(items.on(|o, i| o.id == i.order_id))
    .select(|o| o.id)
    .plan();

let any = waiting.bind((&orders, &items)).exists()?;
let local = waiting.bind((&orders, &items)).to_vec()?;
let remote: Vec<_> = waiting.bind((&db_orders, &db_items)).await?;
```

`waiting.describe()` shows the paid filter, relationship and projection with captured values
redacted. Both supplied handles must agree on the backend. Each supplies its own scope.
For a saved three-way join, pass `(&orders, &items, &prices)`. A nested relationship such as
`orders.with(items.on(..)).without(refunds.on(..))` binds `((&orders, &items), &refunds)`.

For repeated in-memory checks over the same right rows, keep a shared indexed view:

<!-- example: index -->
```rust
let indexed = items.indexed();
let supplied = orders.with(indexed.on(|o, i| o.id == i.order_id)).count()?;
let waiting = orders.without(indexed.on(|o, i| o.id == i.order_id)).count()?;
```

The first execution builds the key set on demand. The next execution reuses it and
evaluates its left input again. Keep the borrowed right values fixed for the view's
lifetime. To reuse a filtered or windowed right input, materialize that selection first
and call `indexed()` on the result. Floating-point keys use the regular checked comparison.

## 11. Give a calculation a name

<!-- example: values -->
```rust
let line_value = |i: &ProxyOf<OrderItem>| i.item_value * i.item_count;
let values = items.select(&line_value).to_vec()?;
let total = items.sum(&line_value)?;
```

The same closure selects each line value or feeds the checked sum. A named `q!` closure
works in both positions as well. [Capture and rebinding tests](../integration/tests/named_scalar.rs)


## 12. Validate a batch and audit stored rows

<!-- example: rules -->
```rust
use linqr_rules::PolicyExt;

let rules = Ticket::policy()
    .must("active", "Ticket must be open", |t| t.open)?
    .warn("sized", "Estimate points before dispatch", |t| t.points > 0)?;

let triage = rules.triage(&tickets);
let archived = db.apply(&rules.violating_plan()).all().await?;
```

The policy keeps its code and description for each failed row. Required rules control
acceptance. Advisory rules appear in explanations. Import `linqr_rules::Validate` and use `tickets.validate(&rules)?` when
the next step needs ownership of the whole batch. A rejection retains the batch and
the indexed violations.

## 13. Check a plan before sending it to a provider

<!-- example: guard -->
```rust
let visible_ids = Ticket::plan().query(|t| t.open).select(|t| t.id);
guard.check(&visible_ids, &context)?;
let summary = visible_ids.describe_presented(&guard.presenter(&context));
let ids = db.apply(&visible_ids).all().await?;
```

Build the plan first and check it explicitly, or wrap the source with `db.guarded(&guard, &context)`
so every terminal checks column usage against its demand automatically (`ScalarAggregate` terminals
like `.count()` and `.exists()` authorize only projections they must evaluate, while whole-row
fetches check every leaf).

## 14. Add a rule audit to a caller-owned SQLx transaction

<!-- example: transaction -->
```rust
use linqr_sqlx::{compile_sqlite_where, push_sqlite};
use sqlx::{QueryBuilder, Sqlite};

let predicate = compile_sqlite_where(&rules.violating_filter())?;
let mut query = QueryBuilder::<Sqlite>::new("SELECT id FROM tickets WHERE ");
push_sqlite(&mut query, &predicate);
let violations: Vec<i64> = query.build_query_scalar().fetch_all(&mut *transaction).await?;
```

`linqr-sqlx` walks structured chunks from `linqr-relational` and binds typed parameters directly
into the caller's transaction (`compile_postgres` / `compile_postgres_where` and `push_postgres`
target `QueryBuilder<Postgres>` with the same call pattern). Use `compile_sqlite(&plan)` when
LinqR should also produce the `SELECT`, ordering, and windows.

The [PostgreSQL example](../examples/eligibility/) uses `push_postgres` after a caller-bound
batch ID. It checks the same eligibility rule at intake and on a stream, compares ordered IDs
with hand-written SQL and verifies rollback.


## 15. Reuse a filter at a policy boundary

<!-- example: cedar -->
```rust
let condition = linqr_cedar::emit_when(&rules.compliant_filter())?;
let authorized: Filter<Ticket> = linqr_cedar::lift_authorization(&partial_response)?;
let ids = db.scoped_filter(&authorized)?.select(|t| t.id).all().await?;
```

The outbound value is a structured Cedar `when` clause. For inbound lifting, partially
evaluate with the principal, action, and context supplied and the resource unknown.
Both directions support Boolean, signed and unsigned integer, string, and unit-enum fields,
`.is_in(..)` set membership, and `Option<T>` attributes guarded by Cedar `has` checks. Lifting
combines the permit and forbid residuals with Cedar's forbid precedence. Unsupported
residuals return a typed refusal.

## 16. Which Rust files change?

Set `root` to a directory such as `"src"`.

<!-- example: files -->
```rust
use linqr_fs::prelude::*;

let rust = fs.files(root).matching("**/*.rs").plan();
let bytes = fs.files(root).apply(&rust).sum(|f| f.size).await?;

fs.files(root).apply(&rust)
    .query(|f| f.size > 0)
    .changes()
    .take(10)
    .on_each(|c| println!("{:?} {}", c.kind, c.file.path))
    .await?;
```

The first run sums sizes in bytes. The second run observes nonempty Rust files. The plan
contains the predicate, so `fs.files("tests").apply(&rust)` can use it unchanged. For a
single run, `fs.files("src").matching("**/*.rs").changes()` needs no saved plan.

Each subscription starts with an empty inventory. Existing matches arrive as `Added`.
Writing to an empty `lib.rs` makes it enter the selection. A later size change emits
`Updated`. Truncation, deletion or renaming it to `lib.txt` emits `Removed` carrying the
last matching row. A rename between matching paths produces a removal and an addition.
`.take(10)` counts delivered changes, including initial rows. The run waits if fewer arrive.
Use `.changes().query(|c| c.kind == ChangeKind::Removed)` to filter events themselves.

Files are identified by their case-sensitive relative `path`. `FileEntry` also exposes
`name`, optional `extension`, `kind`, `depth`, `size`, optional `modified_ns` and `readonly`.
The root is excluded. Symlink entries are visible through `entries` and are skipped by
the directory walk. A symlink root or an unrepresentable UTF-8 entry path fails the run.

Only filters can define membership before `.changes()`. Use `.order_by(...)` for a finite
inventory and put event windows after `.changes()`. A live run has no total or percentage.
`.on_start()` runs once the subscription and baseline are ready. Subscriptions on the same canonical root
share an OS watcher. Notifications refresh affected paths and subtrees. Overflow or a
30-second recovery interval triggers a full walk. Several edits can coalesce, and an
edit that leaves all observed metadata unchanged is invisible.

## 17. Will this ranked search use an index?

The [standalone example](../examples/tickets/src/main.rs) adds a `title: String`
field and binds the tickets to an async SQLite handle. Here `db` can also be a
PostgreSQL table or async MongoDB collection.

<!-- example: ranked -->
```rust
let terms = ["fix", "login", "bug"];
let ranked = db
    .query(|t| t.open && t.title.contains_at_least(terms, 2))
    .order_by(|t| (t.points.desc(), t.id))
    .take(20);

let evidence = ranked.explain().await?;
println!("{evidence}");
let rows = ranked
    .on_finish(|run| println!("Tickets delivered = {} in {:?}", run.progress.yielded, run.elapsed))
    .all().await?;
```

`contains_at_least` counts the matching terms, including repeated inputs. The threshold
builds one expression with a balanced sum. Substring search can still be expensive on
the server. The leading flag and rank keys can help the database find the first 20 rows.

Check `uses_index()`, `scans_table()` and `sorts()` in the [plan report](PROVIDERS.md#inspect-a-run).
A join can use both a scan and an index. Each execution reads the source again.

`on_finish` observes the actual run. `opened_after`, `first_row_after` and `elapsed`
measure time from dispatch, including waiting on the caller. Empty runs have no first
delivery. Errors and cancellation do not trigger a success report.

For a reproducible comparison against hand-written SQL, run
`cargo test -p linqr-sqlite --test indexed -- --nocapture`. The test compares all rows
and checks sorting, full scan steps and virtual machine instructions on 100,000 tickets.

## 18. Which rows fail a rule with division?

<!-- example: rate -->
```rust
let valid_rate = Invoice::policy().must("rate", "Unit price must be positive", |i| {
    i.quantity > 0 && i.total / i.quantity > 0
})?;
let rejected_ids = invoices.apply(&valid_rate.violating_plan()).select(|i| i.id).to_vec()?;
let violations = db.audit_async(&valid_rate).await?;
```

This rule requires a positive quantity and evaluates the rate only when that
precondition holds. A zero quantity fails the rule. Without the guard, division
by zero is an evaluation error. In-memory `triage` can attach the error to an
individual rejection. Executing a query or a pushed-down audit returns the
evaluation error for the run. The application chooses which conditions make
an invoice invalid.

## 19. Render a total and follow updates

<!-- example: changes -->
```rust
use futures_util::TryStreamExt;
use linqr_stream::Observe;

let points = Ticket::plan().query(|t| t.open).sum(|t| t.points);
let mut answers = db.changes_on(&points, signals);
if let Some(first) = answers.try_next().await? {
    println!("<output>{first}</output>");
}
while let Some(n) = answers.try_next().await? {
    println!("event: points\ndata: {n}\n");
}
```

Register a notification source before the first read. The first result can render
the page. Pass the remaining stream to the application that owns the SSE connection.
The first answer counts even if it is `0`, `false` or `None`. An unchanged answer produces no event. An error ends the
stream and dropping it cancels further reads. Repeated snapshots can skip intermediate
states. The application decides whether to retry, replay or resume.

With the `linqr-stream` feature `polling`, `db.changes(&points)` refreshes an async
source one second after each read. A synchronous source answers once. Use
`changes_on` for explicit invalidations. An append-only inlet instead uses
`Feed::new(rows).changes(&points)` and folds each selected arrival once. An idle
inlet waits for data. Finite exhaustion supplies an answer even when no row qualified.

Run [the SQLite example](../integration/examples/live_total.rs) with
`cargo run --locked -p linqr-integration --example live_total`.

## 20. Which orders have enough qualifying items?

<!-- example: having -->
```rust
let shipped = items.query(|i| i.shipped);
let large = orders.with(shipped.having(|g| g.sum(|i| i.item_value * i.item_count).above(30))
    .on(|o, i| o.id == i.order_id));
let ready = orders.with(items.having(|g| g.every(|i| i.ready))
    .on(|o, i| o.id == i.order_id));
```

Filter the right input first. Group by the equality key and keep qualifying keys.
Each matching order appears once per original left row. `every` requires at least
one item. `at_least(0)` still requires a group. `without` includes orders with no
qualifying group, including orders with no items. An error while computing a
right-side group can fail the whole query, even for a key absent on the left.
