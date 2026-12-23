# LinqR by example

Looking for a walk-through? [Take the ticket tour](wiki/Home.md).
The recipes here stand on their own. [Look up an operator](QUICKSHEET.md)
if you know its name.

- **Build a queue** · [First page](#3-which-tickets-go-on-the-first-page) · [Reuse a filter](#4-does-this-rule-apply-to-another-queue) · [Group by owner](#5-how-is-open-work-split-between-owners)
- **Read live data** · [Process rows](#7-how-do-i-watch-open-tickets-as-they-arrive) · [Pull a page](#8-pull-the-next-page-when-the-caller-asks) · [Refresh a total](#19-render-a-total-and-follow-updates) · [Watch files](#16-which-rust-files-change)
- **Join data** · [Total paid items](#6-what-is-the-value-of-all-paid-order-items) · [Orders missing items](#10-find-paid-orders-waiting-for-their-first-item) · [Qualifying groups](#20-which-orders-have-enough-qualifying-items)
- **Check rules** · [Validate a batch](#12-validate-a-batch-and-audit-stored-rows) · [Audit a transaction](#14-add-a-rule-audit-to-a-caller-owned-sqlx-transaction) · [Apply a policy](#15-reuse-a-filter-at-a-policy-boundary)

Import `linqr::prelude::*` and derive `Queryable` on your row types.
These recipes group tickets by numeric owner ID and use this separate fixture.

| id | owner | open | points |
| ---: | ---: | :---: | ---: |
| 1 | 7 | false | 13 |
| 2 | 7 | true | 5 |
| 3 | 9 | true | 8 |
| 4 | 7 | true | 8 |

## 1. Is any ticket open?

<!-- example: exists -->
```rust
let any_open = tickets.query(|t| t.open).exists().run()?;
```

**Result** · `true`. The second ticket is the first match. The collection executor stops there.

## 2. How many points are open?

<!-- example: sum -->
```rust
let points = tickets.query(|t| t.open).sum(|t| t.points).run()?;
```

The three open tickets add up to **21 points**. If you also need the rows, collect them first.

<!-- example: materialized -->
```rust
let open = tickets.query(|t| t.open).run()?;
let points = open.sum(|t| t.points).run()?;
```

## 3. Which tickets go on the first page?

<!-- example: first_page -->
```rust
let first_page = tickets.query(|t| t.open)
    .order_by(|t| (t.points.desc(), t.id))
    .take(2)
    .select(|t| t.id)
    .run()?;
```

**Result** · `[3, 4]`. Descending points put the two 8-point tickets first, and ascending ID breaks the tie.

## 4. Does this rule apply to another queue?

<!-- example: queue -->
```rust
let priority_backlog = Ticket::filter(|t| t.open && t.points >= 8);
let here = tickets.apply(&priority_backlog).count().run()?;
let elsewhere = other_queue.apply(&priority_backlog).exists().run()?;
```

Two tickets qualify here. None qualify in the other queue. Save the ordering
and window too if you always want the biggest ticket first.

<!-- example: next_id -->
```rust
let top_open = priority_backlog.order_by(|t| (t.points.desc(), t.id)).take(1);
let next_id = tickets.apply(&top_open).select(|t| t.id).one().run()?;
```

## 5. How is open work split between owners?

<!-- example: workload -->
```rust
let workload = tickets.query(|t| t.open)
    .group_by(|t| t.owner)
    .select(|g| (g.key, g.count(), g.sum(|t| t.points)))
    .run()?;
```

**Result** · `[(7, 2, 13), (9, 1, 8)]`.

## 6. What is the value of all paid order items?

<!-- example: paid -->
```rust
let paid_total = orders
    .query(|o| o.status == Status::Paid)
    .join(items.on(|o, i| o.id == i.order_id))
    .sum(|_, i| i.item_value * i.item_count)
    .run()?;
```

**Result** · `35`. For synchronous MongoDB, connect with `MongoSync` and bind the two collections; the query above runs unchanged:

<!-- example: mongo_orders -->
```rust
let db = MongoSync::connect(uri, database_name)?;
let orders = db.collection_named::<Order>("orders");
let items = db.collection_named::<OrderItem>("items");
```

## 7. How do I watch open tickets as they arrive?

For a [simple loop](wiki/Follow-a-count.md#show-each-ticket-as-it-arrives), call
`rows().next().await?` on the query. To display progress alongside each ID,
save the projection and attach a `Monitor` to each execution.

<!-- example: watch_ids -->
```rust
let open_ids = Ticket::plan().query(|t| t.open).select(|t| t.id);
let show_id = |id: &i64, _| println!("open ticket {id}");
let show_percent = |p: u8| println!("{p}%");

let (_, local) = tickets
    .apply(&open_ids)
    .monitor(Monitor::new().on_item(show_id).on_percent(show_percent))
    .report()
    .run()?;

let from_sqlite = sqlite
    .apply(&open_ids)
    .rows()
    .monitor(Monitor::new().on_item(show_id).on_percent(show_percent))
    .try_for_each::<linqr_store::StorageError, _>(async |_| Ok(()))
    .await?;

let live = linqr_stream::Feed::new(incoming);
let streamed = live
    .apply(&open_ids)
    .rows()
    .monitor(Monitor::new().on_item(show_id).on_percent(show_percent))
    .try_for_each::<linqr_stream::FeedError, _>(async |_| Ok(()))
    .await?;
```

For asynchronous MongoDB, obtain a `Dataset` from `Mongo::db` and request exact totals on the cursor:

<!-- example: mongo_watch -->
```rust
let mongo = linqr_mongodb::Mongo::db(&raw_async_db);
let collection = mongo.collection_named::<Ticket>("tickets");
let remote = collection
    .apply(&open_ids)
    .rows()
    .monitor(
        Monitor::new()
            .on_item(|id: &i64, _| show_id(*id))
            .on_percent(show_percent),
    )
    .try_for_each::<linqr_store::StorageError, _>(async |_| Ok(()))
    .await?;
```

## 8. Pull the next page when the caller asks

<!-- example: pages -->
```rust
let mut pages = tickets.query(|t| t.open)
    .order_by(|t| (t.points.desc(), t.id))
    .take(3)
    .select(|t| t.id)
    .rows();

assert_eq!(pages.pull_sync(2)?, Some(vec![3, 4]));
assert_eq!(pages.position(), 2);
assert_eq!(pages.pull_sync(2)?, Some(vec![2]));
assert_eq!(pages.pull_sync(2)?, None);
```

## 9. Count the backlog and its points in one result

<!-- example: backlog -->
```rust
let backlog = Ticket::plan().query(|t| t.open);
let workload = backlog.summarize(|g| (g.count(), g.sum(|t| t.points)));
let (count, points) = tickets.ask(&workload).run()?;
assert_eq!((count, points), (3, 21));
```

Ask SQLite, PostgreSQL or MongoDB for the same summary.

<!-- example: totals -->
```rust
let totals = db.ask(&workload).await?;
```

## 10. Find paid orders waiting for their first item

<!-- example: waiting -->
```rust
let waiting = orders.query(|o| o.status == Status::Paid)
    .lacks(&items, |o, i| o.id == i.order_id)
    .select(|o| o.id)
    .run()?;
```

Save both inputs in a `MultiPlan` to rebind the same relationship across collections and databases:

<!-- example: bind -->
```rust
let waiting = orders.query(|o| o.status == Status::Paid)
    .without(items.on(|o, i| o.id == i.order_id))
    .select(|o| o.id)
    .plan();

let any = waiting.bind((&orders, &items)).exists().run()?;
let local = waiting.bind((&orders, &items)).run()?;
let remote: Vec<_> = waiting.bind((&db_orders, &db_items)).await?;
```

Reuse a shared in-memory key index across repeated checks:

<!-- example: index -->
```rust
let indexed = items.indexed();
let supplied = orders.with(indexed.on(|o, i| o.id == i.order_id)).count().run()?;
let waiting = orders.without(indexed.on(|o, i| o.id == i.order_id)).count().run()?;
```

## 11. Give a calculation a name

<!-- example: values -->
```rust
let line_value = |i: &ProxyOf<OrderItem>| i.item_value * i.item_count;
let values = items.select(line_value).run()?;
let total = items.sum(line_value).run()?;
```

## 12. Validate a batch and audit stored rows

<!-- example: rules -->
```rust
use linqr::policy::PolicyExt;

let rules = Ticket::policy()
    .must("active", "Ticket must be open", |t| t.open)?
    .warn("sized", "Estimate points before dispatch", |t| t.points > 0)?;

let triage = rules.triage(&tickets)?;
let archived = db.apply(&rules.violating_plan()).await?;
```

## 13. Check a plan before sending it to a provider

<!-- example: guard -->
```rust
let visible_ids = Ticket::plan().query(|t| t.open).select(|t| t.id);
guard.check(&visible_ids, &context)?;
let summary = visible_ids.describe_presented(&guard.presenter(&context));
let ids = db.apply(&visible_ids).await?;
```

## 14. Add a rule audit to a caller-owned SQLx transaction

<!-- example: transaction -->
```rust
use linqr_sqlx::{compile_sqlite_where, push_sqlite};
use sqlx::{QueryBuilder, Sqlite as SqlxSqlite};

let predicate = compile_sqlite_where(&rules.violating_filter())?;
let mut query = QueryBuilder::<SqlxSqlite>::new("SELECT id FROM tickets WHERE ");
push_sqlite(&mut query, &predicate);
let violations: Vec<i64> = query.build_query_scalar().fetch_all(&mut *transaction).await?;
```

## 15. Reuse a filter at a policy boundary

<!-- example: cedar -->
```rust
let condition = linqr_cedar::emit_when(&rules.compliant_filter())?;
let authorized: Filter<Ticket> = linqr_cedar::lift_authorization(&partial_response)?;
let scoped = db.scoped_filter(&authorized);
let ids = (&scoped).select(|t| t.id).await?;
```

## 16. Which Rust files change?

Choose the spelling that reads best in context. These three selectors build the
same path predicate. A terminal can calculate a total or count, while `changes()`
delivers the matching inventory followed by updates. A pull on an initially empty
directory waits for the first matching change.

<!-- example: inventory -->
```rust
use linqr_fs::prelude::*;

let by_path = fs.files(root).query(|f| f.path.matches("**/*.rs"));
let by_file = fs.files(root).query(|f| f.matches("**/*.rs"));
let rust = fs.files(root).matching("**/*.rs");

let bytes = by_path.sum(|f| f.size).await?;
let count = by_file.count().await?;
let mut changes = rust.changes().rows();
let next = changes.pull(1).await?;
```

To reuse the selection, save it as a plan. The monitor below prints the first
ten changes involving nonempty Rust files.

<!-- example: files -->
```rust
use linqr_fs::prelude::*;

let rust = fs.files(root).matching("**/*.rs").plan();
let bytes = fs.files(root).apply(&rust).sum(|f| f.size).await?;

fs.files(root)
    .apply(&rust)
    .query(|f| f.size > 0)
    .changes()
    .take(10)
    .monitor(Monitor::new().on_item(|c: &Change, _| println!("{:?} {}", c.kind, c.file.path)))
    .await?;
```

## 17. Will this ranked search use an index?

<!-- example: ranked -->
```rust
let terms = ["fix", "login", "bug"];
let ranked = db
    .query(|t| t.open && t.title.contains_at_least(terms, 2))
    .order_by(|t| (t.points.desc(), t.id))
    .take(20);

let evidence = ranked.explain()?;
println!("{evidence}");
let rows = ranked
    .monitor(Monitor::new().on_finish(|run| {
        println!("Tickets delivered = {} in {:?}", run.progress.yielded, run.elapsed)
    }))
    .await?;
```

## 18. Which rows fail a rule with division?

<!-- example: rate -->
```rust
let valid_rate = Invoice::policy().must("rate", "Unit price must be positive", |i| {
    i.quantity > 0 && i.total / i.quantity > 0
})?;
let rejected_ids = invoices.apply(&valid_rate.violating_plan()).select(|i| i.id).run()?;
let violations = db.audit(&valid_rate).await?;
```

## 19. Render a total and follow updates

A dashboard needs an initial number, then a new one whenever the total
changes. Supply a stream of signals from your application. `watch_on`
refreshes the query after each signal and skips consecutive equal answers.
For a running count of arrivals, use [a feed](wiki/Follow-a-count.md) instead.

<!-- example: changes -->
```rust
use futures_util::TryStreamExt;
use linqr_stream::WatchOnExt;

let points = Ticket::plan().query(|t| t.open).sum(|t| t.points);
let mut answers = db.watch_on(&points, signals);
if let Some(first) = answers.try_next().await? {
    println!("<output>{first}</output>");
}
while let Some(n) = answers.try_next().await? {
    println!("event: points\ndata: {n}\n");
}
```

## 20. Which orders have enough qualifying items?

<!-- example: having -->
```rust
let shipped = items.query(|i| i.shipped);
let large = orders.with(shipped.having(|g| g.sum(|i| i.item_value * i.item_count).above(30))
    .on(|o, i| o.id == i.order_id));
let ready = orders.with(items.having(|g| g.every(|i| i.ready))
    .on(|o, i| o.id == i.order_id));
```
