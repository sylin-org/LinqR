# LinqR by example

Try the [observatory exercise](#can-you-predict-the-observatorys-answers) to test your intuition.

Each recipe below stands on its own. For a step-by-step introduction, see the [ticket tour](wiki/Home.md); for operator signatures, see the [cheat sheet](QUICKSHEET.md).

- Basics and queues: [Any open?](#1-is-any-ticket-open) · [Open points](#2-how-many-points-are-open) · [First page](#3-which-tickets-go-on-the-first-page) · [Reuse a rule](#4-does-this-rule-apply-to-another-queue) · [Group by owner](#5-how-is-open-work-split-between-owners) · [Count + sum](#9-count-the-backlog-and-its-points-in-one-result) · [Named calculation](#11-give-a-calculation-a-name)
- Live data and observation: [Watch arrivals](#7-how-do-i-watch-open-tickets-as-they-arrive) · [Pull pages](#8-pull-the-next-page-when-the-caller-asks) · [Watch files](#16-which-rust-files-change) · [Inspect a plan](#17-will-this-ranked-search-use-an-index) · [Refresh a total](#19-render-a-total-and-follow-updates)
- Joins and relationships: [Total paid items](#6-what-is-the-value-of-all-paid-order-items) · [Orders missing items](#10-find-paid-orders-waiting-for-their-first-item) · [Qualifying groups](#20-which-orders-have-enough-qualifying-items)
- Rules, guards, and bridges: [Validate & audit](#12-validate-a-batch-and-audit-stored-rows) · [Check a plan with a guard](#13-check-a-plan-before-sending-it-to-a-provider) · [SQLx transaction](#14-add-a-rule-audit-to-a-caller-owned-sqlx-transaction) · [Cedar policy](#15-reuse-a-rule-at-a-policy-boundary) · [Division in rules](#18-which-rows-fail-a-rule-with-division)

Import `linqr::prelude::*` and derive `Queryable` on your row types. These recipes use a four-ticket fixture with numeric owner IDs:

| id | owner | open | points |
| ---: | ---: | :---: | ---: |
| 1 | 7 | false | 13 |
| 2 | 7 | true | 5 |
| 3 | 9 | true | 8 |
| 4 | 7 | true | 8 |

## Rules, Questions and Answers

Which open tickets need attention? Say eight points is the cutoff. The
**rule** decides whether a ticket qualifies. The **question** asks how many
qualify. Ask a collection for the **answer** now, or follow that same
question on a table as the application signals edits.

<!-- example: rule_question_answers -->
```rust
use futures_util::TryStreamExt;
use linqr_stream::Follow;

let urgent = Ticket::rule(|t| t.open && t.points >= 8);
let count = urgent.count();

let now = tickets.ask(&count)?;
let mut updates = db.follow(signals).ask(&count);
let first = updates.try_next().await?;
```

With the same four tickets in both sources, `now` is `2` and `first` is
`Some(2)`. The first poll reads the table. Each signal requests another
read. Raise ticket 2 to eight points and the next total is three. Now
close ticket 3 and reopen ticket 1 before the next signal. The total
stays at three and the stream stays silent. To see **which** tickets
changed, [follow the queue by key](wiki/Watch-a-queue.md).

## 1. Is any ticket open?

<!-- example: exists -->
```rust
let any_open = tickets.query(|t| t.open).exists()?;
```

Returns `true`, stopping at the second ticket without scanning the rest of the collection.

## 2. How many points are open?

<!-- example: sum -->
```rust
let points = tickets.query(|t| t.open).sum(|t| t.points)?;
```

Returns `21`. If you also need the matching rows, collect them once and sum the result:

<!-- example: materialized -->
```rust
let open = tickets.query(|t| t.open).all()?;
let points = open.sum(|t| t.points)?;
```

## 3. Which tickets go on the first page?

<!-- example: first_page -->
```rust
let first_page = tickets.query(|t| t.open)
    .order_by(|t| (t.points.desc(), t.id))
    .take(2)
    .select(|t| t.id).all()?;
```

Returns `[3, 4]`: descending points put the two 8-point tickets first, and ascending ID breaks the tie.

## 4. Does this rule apply to another queue?

<!-- example: queue -->
```rust
let open = Ticket::rule(|t| t.open);
let priority_backlog = open.and(|t| t.points >= 8);
let here = priority_backlog.on(&tickets).count()?;
let elsewhere = priority_backlog.on(&other_queue).exists()?;
```

Two tickets qualify here. None qualify in the other queue. Save the ordering
and window too if you always want the biggest ticket first.

<!-- example: next_id -->
```rust
let top_open = priority_backlog.order_by(|t| (t.points.desc(), t.id)).take(1);
let next_id = top_open.on(&tickets).select(|t| t.id).first()?;
```

### Which tickets would a lower cutoff add?

Suppose we lower the cutoff from eight points to five. Could that admit
a new ticket? How many would it add here? How many could a reviewer for
owner 9 see? Enable `verify` for the first question.

<!-- example: cutoff_impact -->
```rust
let proposed = open.and(|t| t.points >= 5);
let added = proposed.except(&priority_backlog);

let possible = added.is_satisfiable();
let count = added.count();
let here = tickets.ask(&count)?;
let owner_nine = Ticket::rule(|t| t.owner == 9);
let visible = tickets.under(&owner_nine).ask(&count)?;
```

The difference between two rules is itself a rule. Here `possible` holds
a [witness](wiki/Test-a-rule.md#interpreting-none-from-materialize) even
without stored tickets. In the backlog only ticket 2 qualifies, so `here`
is 1. It belongs to owner 7, so `visible` is 0. A zero in either count
cannot prove the rules equivalent.

In a `revised` copy of the backlog, raise ticket 2 from five points to
eight. Does it enter or leave?

<!-- example: cutoff_edit -->
```rust
let before = Some(&tickets[1]);
let after = Some(&revised[1]);
let queue_change = priority_backlog.change(before, after)?;
let impact_change = added.change(before, after)?;
```

It **enters** the current queue and **leaves** the set that needs a lower
cutoff. It qualifies under both rules now.

Use the same count over time. Suppose a feed delivers the five-point
version twice, then the eight-point version. The table holds one row per
ticket and signals a refresh after the edit.

<!-- example: cutoff_time -->
```rust
use linqr_stream::{Feed, Follow};

let arrivals = Feed::replay(deliveries).running().ask(&count).await?;
let mut outstanding = table.follow(signals).ask(&count);
```

`arrivals` is `[1, 2]`. The first two deliveries qualify.
Polling `outstanding` before and after the edit yields `1` then `0`.
The revised ticket no longer needs the change.

## 5. How is open work split between owners?

<!-- example: workload -->
```rust
let workload = tickets.query(|t| t.open)
    .group_by(|t| t.owner)
    .select(|g| (g.key, g.count(), g.sum(|t| t.points))).all()?;
```

Returns `[(7, 2, 13), (9, 1, 8)]`.

## 6. What is the value of all paid order items?

<!-- example: paid -->
```rust
let paid_total = orders
    .query(|o| o.status == Status::Paid)
    .join(items.on(|o, i| o.id == i.order_id))
    .sum(|_, i| i.item_value * i.item_count)?;
```

Returns `35`. On synchronous MongoDB, bind both collections with `MongoSync` and run the same query unchanged:

<!-- example: mongo_orders -->
```rust
let db = MongoSync::connect(uri, database_name)?;
let orders = db.collection_named::<Order>("orders");
let items = db.collection_named::<OrderItem>("items");
```

## 7. How do I watch open tickets as they arrive?

Use [a cursor](wiki/Follow-a-count.md#streaming-rows-with-a-cursor) to choose when to read.
Use `for_each` to process each row as it arrives. A feed can deliver the same ID
twice. Progress counts both deliveries even when the final total is unknown.

<!-- example: watch_ids -->
```rust
let open_ids = Ticket::rule(|t| t.open).select(|t| t.id);
let show = |id| println!("open ticket {id}");
let report = |p: Progress| println!("delivered {}", p.yielded);

let local = open_ids.on(&tickets).for_each(show)?;
let from_sqlite = open_ids.on(&sqlite)
    .with_total()
    .on_progress(|p| {
        if let Some(percent) = p.output_percent() {
            println!("{percent}%");
        }
    })
    .for_each(async |id| show(id))
    .await?;

let live = linqr_stream::Feed::new(incoming);
let streamed = open_ids.on(live)
    .on_progress(report)
    .for_each(async |id| show(id))
    .await?;
```

Use `with_total()` when an exact percentage is worth counting the selected rows.
For asynchronous MongoDB (`linqr-mongodb`), the count runs in the same aggregation.
A monitor can observe both the item and changes in whole percentage.

<!-- example: mongo_watch -->
```rust
let mongo = linqr_mongodb::Mongo::db(&raw_async_db);
let collection = mongo.collection_named::<Ticket>("tickets");
let remote = open_ids.on(&collection)
    .with_total()
    .observe(Monitor::new().on_item(show_id).on_percent(show_percent))
    .for_each(async |_| {})
    .await?;
```

Use `try_for_each(save)` for a fallible handler. Its error type must accept
the source error. The first failed write stops consumption and cancels the run.

## 8. Pull the next page when the caller asks

<!-- example: pages -->
```rust
let mut pages = tickets.query(|t| t.open)
    .order_by(|t| (t.points.desc(), t.id))
    .take(3)
    .select(|t| t.id)
    .pages(2)?;

assert_eq!(pages.next()?, Some(vec![3, 4]));
assert_eq!(pages.position(), 2);
assert_eq!(pages.next()?, Some(vec![2]));
assert_eq!(pages.next()?, None);
```

## 9. Count the backlog and its points in one result

<!-- example: backlog -->
```rust
let backlog = Ticket::rule(|t| t.open);
let workload = backlog.summarize(|g| (g.count(), g.sum(|t| t.points)));
let (count, points) = tickets.ask(&workload)?;
assert_eq!((count, points), (3, 21));
```

Ask SQLite, PostgreSQL or MongoDB for the same summary.

<!-- example: totals -->
```rust
let totals = db.ask(&workload).await?;
```

## 10. Find paid orders waiting for their first item

Use `without` to keep paid orders that have no matching item.

<!-- example: waiting -->
```rust
let waiting = orders.query(|o| o.status == Status::Paid)
    .without(items.on(|o, i| o.id == i.order_id))
    .select(|o| o.id).all()?;
```

To ask the same question of two stores, save the rule and the relationship
without either source. Supply the parent and child inputs in that order.

<!-- example: bind -->
```rust
let paid = Order::rule(|o| o.status == Status::Paid);
let lines = Rel::<Order, OrderItem>::new(|o, i| o.id == i.order_id);
let missing = paid.without(&lines).select(|o| o.id);
let any = (&orders, &items).ask(&missing.exists())?;
let ids = missing.all();
let local = (&orders, &items).ask(&ids)?;
let remote = (&db_orders, &db_items).ask(&ids).await?;
```

Reuse a shared in-memory key index across repeated checks:

<!-- example: index -->
```rust
let indexed = items.indexed();
let supplied = orders.with(indexed.on(|o, i| o.id == i.order_id)).count()?;
let waiting = orders.without(indexed.on(|o, i| o.id == i.order_id)).count()?;
```

## 11. Give a calculation a name

The entity supplies the input type. Borrow the same calculation for the list and its sum.

<!-- example: values -->
```rust
let line_value = OrderItem::value(|i| i.item_value * i.item_count);
let values = items.select(&line_value).all()?;
let total = items.sum(&line_value)?;
```

## 12. Validate a batch and audit stored rows

A required failure rejects a ticket. A warning appears in the audit and
leaves the ticket eligible. `validate` returns the submitted value on success
and preserves it on rejection or evaluation error.

<!-- example: rules -->
```rust
use linqr::policy::PolicyExt;

let rules = Ticket::policy()
    .must("active", "Ticket must be open", |t| t.open)?
    .warn("sized", "Estimate points before dispatch", |t| t.points > 0)?;

let triage = rules.triage(&tickets)?;
let audit = db.audit(&rules).await?;
let archived = rules.failing().on(&db).all().await?;
```

## 13. Check a plan before sending it to a provider

Check the complete question, including the fields its answer will expose.
A denied question fails before a read. The preview hides literal values.
Execution retains the permit and checks any additional source restrictions.

<!-- example: guard -->
```rust
let permit = Permit::from_guard(guard, context);
let question = Ticket::rule(|t| t.open).select(|t| t.id).all();
let checked = question.under(&permit)?;
let summary = checked.describe();
let ids = db.ask(&checked).await?;
```

## 14. Add a rule audit to a caller-owned SQLx transaction

<!-- example: transaction -->
```rust
use linqr_sqlx::PushFilter;
use sqlx::{QueryBuilder, Sqlite as SqlxSqlite};

let mut query = QueryBuilder::<SqlxSqlite>::new("SELECT id FROM tickets WHERE ");
query.push_filter(&rules.failing())?;
let violations: Vec<i64> = query.build_query_scalar().fetch_all(&mut *transaction).await?;
```

## 15. Reuse a rule at a policy boundary

Requires `linqr-cedar`. Given a Cedar `Authorizer::is_authorized_partial` response (`partial_response`) for an unknown resource:

<!-- example: cedar -->
```rust
let condition = linqr_cedar::when(&rules.passing())?;
let authorized: Rule<Ticket> = linqr_cedar::authorized(&partial_response)?;
let ids = db.under(&authorized).select(|t| t.id).all().await?;
```

## 16. Which Rust files change?

Requires `linqr-fs` (`use linqr_fs::prelude::*` brings the `fs` entry point into scope). These three selectors build the same path predicate. Calling a terminal computes an aggregate over the current inventory, while `changes()` yields the matching inventory followed by live updates (pulling on an initially empty directory waits for the first matching change):

<!-- example: inventory -->
```rust
use linqr_fs::prelude::*;

let by_path = fs.files(root).query(|f| f.path.matches("**/*.rs"));
let by_file = fs.files(root).query(|f| f.matches("**/*.rs"));
let rust = fs.files(root).matching("**/*.rs");

let bytes = by_path.sum(|f| f.size)?;
let count = by_file.count()?;
let mut changes = rust.changes().rows();
let next = changes.pull(1).await?;
```

To reuse the selection, save it as a plan. The consumer below prints the first
ten changes involving nonempty Rust files.

<!-- example: files -->
```rust
use linqr_fs::prelude::*;

let rust = fs.files(root).matching("**/*.rs").plan();
let bytes = rust.on(&fs.files(root)).sum(|f| f.size)?;

rust.on(&fs.files(root))
    .query(|f| f.size > 0)
    .changes()
    .take(10)
    .for_each(async |c| println!("{:?} {}", c.kind, c.file.path))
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

let evidence = ranked.explain().await?;
println!("{evidence}");
let (rows, _) = ranked
    .observe(Monitor::new().on_finish(|run| {
        println!("Tickets delivered = {} in {:?}", run.progress.yielded, run.elapsed)
    }))
    .all().await?;
```

## 18. Which rows fail a rule with division?

<!-- example: rate -->
```rust
let rate = Invoice::rule(|i| i.quantity > 0 && i.total / i.quantity > 0);
let rejected_ids = rate.failing().on(&invoices).select(|i| i.id).all()?;
let rules = Invoice::policy().must("rate", "Unit price must be positive", rate.test())?;
let violations = db.audit(&rules).await?;
```

## 19. Render a total and follow updates

`follow` answers on the first poll and again after each signal. If one eight-point
ticket replaces another, the sum stays equal and the stream stays quiet.
A saved question works here too, with `db.follow(signals).ask(&points)`.
For a running count of arrivals, use a [feed](wiki/Follow-a-count.md).

<!-- example: changes -->
```rust
use futures_util::TryStreamExt;
use linqr_stream::Follow;

let mut answers = db.follow(signals).query(|t| t.open).sum(|t| t.points);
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
let lines = Rel::<Order, OrderItem>::new(|o, i| o.id == i.order_id);
let value = OrderItem::value(|i| i.item_value * i.item_count);
let shipped = OrderItem::rule(|i| i.shipped);
let large = orders.with(lines.on(&items).query(shipped.test()).sum(value).above(30));
let ready = orders.with(lines.on(&items).every(|i| i.ready));
let packed = orders.with(lines.on(&items)).with(lines.on(&items).every(|i| i.ready));
```

Only shipped items contribute to `large`. Exactly 30 fails the strict threshold.
An order with no items has a sum of zero and satisfies `every` because no item
fails the rule. `packed` also requires at least one item.

## Can you predict the observatory's answers?

Read the calls first. Try writing the two missing questions before opening
the answers. [The quicksheet](QUICKSHEET.md) is the only reference you need.

<!-- example: observatory -->
```rust
use linqr::prelude::*;

#[derive(Queryable)]
struct Frame {
    id: i64,
    site: i64,
    seconds: i64,
}

let frames: Vec<Frame> = [(9, 2, 90), (7, 1, 60), (3, 1, 60), (5, 1, 20)]
    .into_iter()
    .map(|(id, site, seconds)| Frame { id, site, seconds })
    .collect();
let west = Frame::rule(|f| f.site == 1);
```

### 1. Pick an exposure

<!-- example: exposure_pick -->
```rust
let long = Frame::rule(|f| f.seconds >= 60);
let pick = long.order_by(|f| (f.seconds.desc(), f.id))
    .take(1).select(|f| f.id).all();
let result = frames.under(&west).ask(&pick)?;
```

Which IDs come back? When are frames read? What if no West exposure qualifies?
Now write **one question** for both the count and total duration of long
exposures. Ask it across all sites, then at West.

### 2. Accept an operator command

The permit allows West only. The key is `id`.

<!-- example: exposure_console -->
```rust
use linqr_codec::Console;
use linqr_wire::{AllOrError, Questions, WireLimits, WirePermit};

let permit = Permit::from(west.clone());
let watch = permit.answers(AllOrError { max_rows: 1 });
let console = Console::new("frames", &watch)?;
let q = console.parse("frames where seconds >= 60 select id")?;
let visible = frames.ask(&q);
```

What succeeds? What fails, and when? Separately, compare frame 7 at 60 seconds
with the same frame at 61, then compare 60 with 59. What would `q.change` report?

Now give an agent a tool named `search` for bounded reads. Given the same
`permit`, `limits: WireLimits` and an untrusted JSON value `request`,
describe the tool, check the request and obtain the answer. The agent asks
for a count of long exposures. Both the default and maximum row limits are one.

<details>
<summary>Check your answers</summary>

**Pick.** `ask` reads the vector. West excludes frame 9 before ranking.
The tie goes to the lower ID, so `result` is `vec![3]`. With no match it is
an empty vector. `take(1)` bounds the length. `all()` chooses a vector.
To request an optional ID, finish with `first()` instead.

<!-- example: exposure_totals -->
```rust
let totals = long.summarize(|g| (g.count(), g.sum(|f| f.seconds)));
let overall = frames.ask(&totals)?;
let western = frames.under(&west).ask(&totals)?;
```

The answers are `(3, 210)` and `(2, 120)`. An empty selection gives `(0, 0)`.
Each `ask` obtains both measures together.

**Complete snapshot.** The command parses. The question carries West's
restriction even to `frames.ask(&q)`. Two West frames qualify, so `visible`
is an error (`SnapshotCapacityExceeded`). No partial snapshot escapes.
A single read starts no subscription.

<!-- example: exposure_edit -->
```rust
let before = &frames[1];
let edited = |seconds| Frame { seconds, ..*before };
let longer = q.change(Some(before), Some(&edited(61)))?;
let shorter = q.change(Some(before), Some(&edited(59)))?;
```

The 61-second edit leaves the selected ID unchanged and returns `None`.
The 59-second edit returns an exit for ID 7. Comparing two versions of one
frame needs neither a read nor a count of all the other frames.

<!-- example: exposure_search -->
```rust
let answers = permit.answers(limits);
let tool = answers.describe_tool("search");
let question = answers.json(request)?;
let answer = frames.ask(&question)?;
```

**Bounded read.** The tool describes permitted requests. `json` checks
the actual request. A request for two rows would fail here, before reading.
The count is `2` because the limit applies to rows returned, not rows counted.

</details>
