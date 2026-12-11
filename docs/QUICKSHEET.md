# LinqR operator cheat sheet

Import `linqr::prelude::*` and derive `Queryable` on your row type. In the tables, `tickets` is a Vec and `open` stands for `tickets.query(|t| t.open)`. Read each row independently. Stages run in the order written.

[Worked scenarios, from a Vec search to a MongoDB join](SCENARIOS.md)

## Build a query

| Operator | What it does | Example |
| --- | --- | --- |
| `query` | Keep rows that satisfy an inline or named predicate. | `tickets.query(\|t\| t.open)` or `tickets.query(&urgent)` |
| `and` | Add another required condition. | `open.and(\|t\| t.points >= 5)` |
| `or` | Add an alternative to the trailing filter. Use it directly after that filter. | `open.or(\|t\| t.points >= 8)` |
| `unless` | Exclude rows that satisfy a predicate. | `open.unless(\|t\| t.points == 0)` |
| `when` | Add a filter when the caller’s flag is true. | `open.when(large_only, \|t\| t.points >= 8)` |
| `when_some` | Add a filter when the caller supplies a value. | `tickets.when_some(min_points, \|t, min\| t.points >= min)` |
| `order_by` | Stable sort. In a tuple the first key is primary. A later `order_by` becomes primary. | `open.order_by(\|t\| (t.points.desc(), t.id))` |
| `asc` / `desc` | Choose direction per key. Ascending is the default. | `open.order_by(\|t\| (t.points.desc(), t.id.asc()))` |
| `skip` | Discard the first *n* rows. | `open.skip(10)` |
| `take` | Keep at most *n* rows. | `open.take(5)` |
| `select` | Return a field, tuple, computed value, or named projection. | `open.select(\|t\| (t.id, t.points))` |
| `scoped` | On a provider handle, seal a mandatory filter ahead of caller stages. | `db.scoped(\|t\| t.tenant_id == tenant)` |

## Get a result

| Operator | What it does | Example |
| --- | --- | --- |
| `exists` | Whether any row survives. Vec can stop at the first hit. | `open.exists()` |
| `at_least` | Whether at least the requested number of rows survive. | `open.at_least(2)` |
| `is_unique` | Whether exactly one row survives. Duplicate projected values still represent separate rows. | `tickets.query(\|t\| t.id == id).is_unique()` |
| `count` | Number of surviving rows, including the effect of a window. | `open.take(3).count()` |
| `first` | First result in query order, or `None`. | `open.order_by(\|t\| t.id).first()` |
| `to_vec` | Collect results. A borrowed Vec yields row references by default. | `open.to_vec()` |
| `into` | Collect into the requested destination type. | `let rows: Vec<&Ticket> = open.into();` |
| `for … in` | Visit each in-memory result in query order. | `for ticket in open { visit(ticket); }` |
| `sum` | Checked total on collections and MongoDB. Skips nulls and totals zero on empty input. | `open.sum(\|t\| t.points)?` |
| `summarize` | Return the count and checked sum of one population on collections and MongoDB. | `open.summarize(\|g\| (g.count(), g.sum(\|t\| t.points)))?` |
| `min` | Smallest present value in memory, or `None`. | `open.min(\|t\| t.points)?` |
| `max` | Largest present value in memory, or `None`. | `open.max(\|t\| t.points)?` |
| `avg` | Mean of present values in memory as `Option<f64>`. | `open.avg(\|t\| t.points)?` |
| `all` | Request all provider rows as a Vec. | `db.query(\|t\| t.open).all().await?` |
| `one` | Request the first provider row as an `Option`. | `db.query(\|t\| t.open).one().await?` |
| `await` | Fetch a provider result. Provider counts and existence checks also use `.await?`. MongoDB’s checked sum uses `?` directly. | `let rows: Vec<Ticket> = db.query(\|t\| t.open).await?;` |
| `#[linqr::queries]` | Inside an annotated function, an explicit Vec binding collects immediately. | `let rows: Vec<_> = tickets.query(\|t\| t.open);` |
| `into_source` | Consume an owned Vec or VecDeque and move whole rows into the result. | `tickets.into_source().query(\|t\| t.open).to_vec()` |
| `retain_query` | Keep matches in place and return the number removed. Supports Vec, VecDeque and HashSet. | `tickets.retain_query(\|t\| t.open)` |

## Watch a run

| Operator | What it does | Example |
| --- | --- | --- |
| `on_start` | Read the source's startup facts once for this execution. | `open.on_start(\|f\| println!("{:?}", f.input_total)).run()?` |
| `on_each` | Receive each materialized result. A projection gives the callback its projected type. | `open.select(\|t\| t.id).on_each(\|id\| ids.push(id)).run()?` |
| `on_percent` | Report changes against an exact input or output total. Unknown totals produce no events. | `open.on_percent(\|p\| println!("{p}%")).run()?` |
| `watch` | Run for its counters alone. Vec uses `.run()?`. SQLite, MongoDB and live feeds use `.await?`. | `let progress = feed.query(\|t\| t.open).watch().await?;` |
| `with_batch_size` | Request a MongoDB cursor batch size and expose it in the startup facts. | `let source = db.with_batch_size(NonZeroU32::new(100).unwrap());` |
| `with_exact_output_total` | Ask a SQLite or MongoDB async handle to count this watch's result before delivering rows. | `let counted = db.with_exact_output_total();` |

## Pull pages

| Operator | What it does | Example |
| --- | --- | --- |
| `paging` | Keep one traversal open over a Vec, SQLite, or MongoDB query. | `let mut pages = open.order_by(\|t\| t.id).paging();` |
| `pull` | Deliver up to the requested number of rows, or `None` at exhaustion. | `pages.pull(20)?` on Vec, `pages.pull(20).await?` on SQLite and MongoDB |
| `position` / `total` / `percent` | Read delivered rows, exact selected count when available, and percent of that count delivered. | `(pages.position(), pages.total(), pages.percent())` |

Cardinality decisions return a Boolean on collections. Await them on feeds and database
handles, where errors can be returned. An open feed answers when it reaches a decisive bound
or when its input closes.

## Name and combine queries

| Operator | What it does | Example |
| --- | --- | --- |
| `Entity::plan()` | Start a reusable query independent of a source. | `let backlog = Ticket::plan().query(\|t\| t.open);` |
| `apply` | Bind a saved plan to a source, or append it to a query. A terminal requests the result. | `tickets.apply(&backlog).exists()` |
| `then` | Append a saved plan written for the first plan’s output. | `backlog.then(&highest_points)` |
| `or_plan` | Combine two filter-only plans by logical OR. | `backlog.or_plan(&urgent)` |
| `plan()` | Inspect the plan attached to a query. | `open.plan().stages()` |
| `q!` | Write an explicit single-source expression, or name a reusable predicate. | `let urgent = q!(Ticket => \|t\| t.points >= 8);` |
| Named scalar | Reuse a function or closure over the entity proxy in a projection or aggregate. | `let points = \|t: &ProxyOf<Ticket>\| t.points * rate; tickets.sum(&points)?` |

## Groups and joins

For the lookup examples, collect the groups with `let groups: Groups<u64, &Ticket> = by_owner.into();`.

| Operator | What it does | Example |
| --- | --- | --- |
| `group_by` | In memory, partition rows by key in order of first appearance. | `let by_owner = tickets.group_by(\|t\| t.owner);` |
| `select` | Produce one result per group. Group measures include `count`, `sum`, `avg`, `min` and `max`. | `by_owner.select(\|g\| (g.key, g.sum(\|t\| t.points)))` |
| `key` / `rows` | Read a group’s key or request its members in encounter order. | `by_owner.select(\|g\| (g.key, g.rows()))` |
| `try_to_vec` | Collect a grouped projection and propagate evaluation errors. | `by_owner.select(\|g\| g.sum(\|t\| t.points)).try_to_vec()?` |
| `get` / `as_slice` | Look up the members for a key. An absent key yields an empty slice. | `groups.get(&owner).as_slice()` |
| `contains_key` | Test whether a group exists. | `groups.contains_key(&owner)` |
| `keys` / `iter` | Visit the keys or the key/member pairs in encounter order. | `groups.keys()` or `groups.iter()` |
| `len` / `is_empty` | Count groups or check whether there are any. | `groups.len()` or `groups.is_empty()` |
| `join` / `on` | Inner join on equality across two non-null keys. Every matching pair contributes. Available on Vec and MongoDB. | `orders.join(items.on(\|o, i\| o.id == i.order_id))` |
| `with` / `without` | Keep each left row that has a match or has no match. Available on Vec and MongoDB. | `orders.without(items.on(\|o, i\| o.id == i.order_id))` |
| `indexed` | Borrow a fixed in-memory right input and reuse its relationship key index across calls. | `let keys = items.indexed(); orders.with(keys.on(\|o, i\| o.id == i.order_id))` |
| `query` / `sum` | Filter joined bindings or compute a checked total across matches. | `joined.query(\|_, i\| i.item_count > 0).sum(\|_, i\| i.item_value * i.item_count)?` |

## Inside a row expression

| Operator | What it does | Example |
| --- | --- | --- |
| `==` / `!=` | Equality and inequality. Optional equality treats two absent values as equal. | `t.estimate != Some(5)` |
| `<` / `<=` / `>` / `>=` | Compare ordered values, including compatible fields on the same row. | `t.points >= t.budget` |
| `&&` / `\|\|` / `!` | Combine or negate predicates. | `t.open && (t.points >= 5 \|\| !t.flagged)` |
| `is_true` / `is_false` | Read a symbolic Boolean field marked `#[linqr(val)]` in an ordinary closure. | `t.reviewed.is_true()` |
| `+` / `-` / `*` / `/` | Compute an `i64` expression. Use `q!` for a field divisor. | `q!(\|t\| (t.points + t.budget) * 2 / t.budget - 1)` |
| `starts_with` | Test a text prefix. | `t.title.starts_with("fix")` |
| `trim` / `is_empty` | Trim whitespace or test for an empty string. | `t.title.trim().is_empty()` |
| `len` / `chars().count()` | Measure UTF-8 bytes or Unicode scalar values in an ordinary closure. | `t.title.len() > 8 && t.title.chars().count() <= 8` |
| `is_none` / `is_some` | Test an optional field for absence or presence. | `t.estimate.is_some()` |
| `is_some_and` | Test a present value in an ordinary closure. | `t.estimate.is_some_and(\|n\| n > 0)` |
| `unwrap_or` | Substitute a value for an absent field. | `t.estimate.unwrap_or(0)` |
| `if` / `match` / `matches!` | Branch on the row or match a unit enum. | `q!(\|t\| if t.open { t.points } else { 0 })` |

[Column types](../README.md#column-types) · [Frontend differences](../README.md#differences-between-the-frontends) · [Adapter capabilities](../README.md#conformance-matrix)
