# LinqR by example

Use `linqr::prelude::*` and derive `Queryable` on the row types. The ticket examples use this Vec in the order shown. [Operator cheat sheet](QUICKSHEET.md)

| id | owner | open | points |
| ---: | ---: | :---: | ---: |
| 1 | 7 | false | 13 |
| 2 | 7 | true | 5 |
| 3 | 9 | true | 8 |
| 4 | 7 | true | 8 |

## 1. Is any ticket open?

```rust
let any_open = tickets.query(|t| t.open).exists();
```

**Result** · `true`. The second ticket is the first match. Vec can answer as soon as it finds it.

## 2. How many points are open?

```rust
let open = tickets.query(|t| t.open);
let points = open.sum(|t| t.points)?;
```

**Result** · `21`. Binding `open` describes a query. The sum scans the Vec once and adds 5, 8 and 8. If the caller also needs the rows, an explicit Vec binding inside `#[linqr::queries]` requests them immediately.

```rust
let open: Vec<_> = tickets.query(|t| t.open);
let points = open.sum(|t| t.points)?;
```

Here `open` holds three `&Ticket` references and the sum reads those three rows. In plain Rust, `.to_vec()` makes the same request.

## 3. Which tickets go on the first page?

```rust
let first_page = tickets.query(|t| t.open)
    .order_by(|t| (t.points.desc(), t.id))
    .take(2)
    .select(|t| t.id)
    .to_vec();
```

**Result** · `[3, 4]`. The closed 13-point ticket is filtered out before ranking. Descending points put the two 8-point tickets first, and ascending ID breaks the tie. To get the next page, insert `.skip(2)` before `.take(2)`.

## 4. Does this rule apply to another queue?

```rust
let priority_backlog = q!(Ticket => |t| t.open && t.points >= 8);
let here = tickets.query(&priority_backlog).count();
let elsewhere = other_queue.query(&priority_backlog).exists();
```

**Result** · `here` is `2`. If the other queue contains only a closed 8-point ticket, `elsewhere` is `false`. Both sources use the same named predicate. To save the ordering and window as well, build a full plan.

```rust
let top_open = Ticket::plan().query(&priority_backlog)
    .order_by(|t| (t.points.desc(), t.id)).take(1);
let next_id = tickets.apply(&top_open).select(|t| t.id).first();
```

The result is `Some(3)`. The plan selects one ticket before the caller asks for its ID.

## 5. How is open work split between owners?

```rust
let workload = tickets.query(|t| t.open)
    .group_by(|t| t.owner)
    .select(|g| (g.key, (g.count(), g.sum(|t| t.points))))
    .try_to_vec()?;
```

**Result** · `[(7, (2, 13)), (9, (1, 8))]`. Each output row contains an owner, a ticket count, and a point total. Groups appear in the order their keys first occur among the open tickets. This is an in-memory query.

## 6. What is the value of all paid order items?

```rust
let paid_total = orders.query(|o| o.status == Status::Paid)
    .join(items.on(|o, i| o.id == i.order_id))
    .sum(|_, i| i.item_value * i.item_count)?;
```

A paid order has two items, two units at 10 and three at 5. A pending order has one item worth 100. **The total is 35.** The filter admits the paid order, the join emits its two matching items, and the sum checks each `i64` product and running total. A second copy of the first item raises the total to 55. With no matching items the total is zero.

To run the same expression on MongoDB, bind the two collections, then use the query above unchanged.

```rust
let db = MongoDatabase::connect(uri, "shop")?;
let orders = db.collection::<Order>("orders");
let items = db.collection::<OrderItem>("items");
```

Both handles come from one `linqr_mongodb::MongoDatabase`. MongoDB performs the join and checked sum in one aggregation and sends back the scalar. [Supported join shapes](../README.md#joined-sums-on-vec-and-mongodb)

## 7. How do I watch open tickets as they arrive?

Save the projection once. Each execution supplies its own facts and delivers each matching ID to the callback.

```rust
let open_ids = Ticket::plan().query(|t| t.open).select(|t| t.id);
let show_id = |id| println!("open ticket {id}");
let show_percent = |p| println!("{p}%");

let local = tickets.apply(&open_ids).on_each(show_id).on_percent(show_percent).run()?;

let sqlite = sqlite.with_exact_output_total();
let from_sqlite = sqlite.apply(&open_ids).on_each(show_id).on_percent(show_percent).await?;

let collection = linqr_mongodb::AsyncMongoCollection::<Ticket>::new(collection)
    .with_exact_output_total();
let remote = collection.apply(&open_ids).on_each(show_id).on_percent(show_percent).await?;

let live = linqr_stream::Feed::new(incoming);
let streamed = live.apply(&open_ids).on_each(show_id).on_percent(show_percent).await?;
```

With the four tickets above, Vec examines four rows and delivers three IDs. SQLite and MongoDB
count three results, so each delivered ID advances their percentage. An open feed delivers IDs
as tickets arrive. Its percentage callback stays silent. Closing the feed completes the watch
and returns the arrival and result counts. Use `take(n)` to finish after `n` matches while the
sender is still open.

## 8. Pull the next page when the caller asks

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

```rust
let (count, points) = tickets.query(|t| t.open)
    .summarize(|g| (g.count(), g.sum(|t| t.points)))?;
assert_eq!((count, points), (3, 21));
```

Both values describe the same selected rows. An empty result yields `(0, 0)`.
A checked overflow fails the summary. Vec uses one scan and MongoDB can answer with
one ordered aggregation.

## 10. Find paid orders waiting for their first item

```rust
let waiting = orders.query(|o| o.status == Status::Paid)
    .without(items.on(|o, i| o.id == i.order_id))
    .select(|o| o.id)
    .to_vec();
```

`without` keeps each paid order that has no matching item. `with` keeps each paid order
that has a match, including an order with several matching items exactly once per left
occurrence. Vec and MongoDB both support this relationship filter. The MongoDB inputs
share a database binding and accept the same key and input-stage restrictions as joined
sums. [Joined-sum restrictions](../README.md#joined-sums-on-vec-and-mongodb)

For repeated in-memory checks over the same right rows, keep a shared indexed view:

```rust
let indexed = items.indexed();
let supplied = orders.with(indexed.on(|o, i| o.id == i.order_id)).count();
let waiting = orders.without(indexed.on(|o, i| o.id == i.order_id)).count();
```

The first execution builds the key set on demand. The next execution reuses it and
evaluates its left input again. Keep the borrowed right values fixed for the view's
lifetime. To reuse a filtered or windowed right input, materialize that selection first
and call `indexed()` on the result. Floating-point keys use the regular checked comparison.

## 11. Give a calculation a name

```rust
let line_value = |i: &ProxyOf<OrderItem>| i.item_value * i.item_count;
let values = items.select(&line_value).to_vec();
let total = items.sum(&line_value)?;
```

The same closure selects each line value or feeds the checked sum. A named `q!` closure
works in both positions as well. [Capture and rebinding tests](../integration/tests/named_scalar.rs)
