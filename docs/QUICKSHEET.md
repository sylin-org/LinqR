# LinqR operator cheat sheet

Import `linqr::prelude::*` and derive `Queryable` on your row type.
Here `tickets` is a `Vec<Ticket>` and `open` stands for `tickets.query(|t| t.open)`.
Read each row independently. The engine applies stages in the order written.

[Worked examples](SCENARIOS.md) · [Query semantics](QUERY.md) · [Choose a source](PROVIDERS.md)

## Build a query

| Operator | What it does | Example |
| --- | --- | --- |
| `query` | Keep rows that satisfy an inline or named predicate. | `tickets.query(\|t\| t.open)` or `tickets.query(&is_urgent)` |
| `and` | Add another required condition. | `open.and(\|t\| t.points >= 5)` |
| `or` / `try_or` | Add an alternative to the trailing filter. The checked form returns an error at a sort or window boundary. | `open.or(\|t\| t.points >= 8)` |
| `unless` | Exclude rows that satisfy a predicate. | `open.unless(\|t\| t.points == 0)` |
| `when` | Add a filter when the caller’s flag is true. | `open.when(large_only, \|t\| t.points >= 8)` |
| `when_some` | Add a filter when the caller supplies a value. | `tickets.when_some(min_points, \|t, min\| t.points >= min)` |
| `order_by` | Stable sort. In a tuple the first key is primary. A later `order_by` becomes primary. | `open.order_by(\|t\| (t.points.desc(), t.id))` |
| `asc` / `desc` | Choose direction per key. Ascending is the default. | `open.order_by(\|t\| (t.points.desc(), t.id.asc()))` |
| `skip` | Discard the first *n* rows. | `open.skip(10)` |
| `take` | Keep at most *n* rows. | `open.take(5)` |
| `take_opt` / `skip_opt` | Apply the window when the caller supplies a count. | `open.take_opt(limit).skip_opt(offset)` |
| `apply_if` / `apply_when_some` | Append a saved plan when a condition or argument is present. | `open.apply_if(flag, &urgent).apply_when_some(minimum, by_points)` |
| `select` | Return a field, tuple, computed value, or named projection. | `open.select(\|t\| (t.id, t.points))` |
| `distinct` | Deduplicate rows or projected values (preserving first-appearance order on in-memory sequences; refused before polling on `Feed`). | `open.select(\|t\| t.owner).distinct()` |
| `scoped` / `scoped_filter` | Seal a mandatory filter ahead of caller stages on any collection, stream feed, or provider handle. | `source.scoped(\|t\| t.tenant_id == tenant)` or `source.scoped_filter(&filter)` |

## Get a result

Use `?` for a collection or synchronous handle and `.await?` for an asynchronous
handle or feed. [Supported operations](PROVIDERS.md#grouping-and-joins) depend on
the source.

Collection terminals return `Result<_, EvalError>`. Use `?` to propagate evaluation errors.
Guard arithmetic in the order you mean, as in `lines.query(|l| l.units > 0 && l.cents / l.units >= 100)`.
Checked projections run for each consumed row, up to one for `exists` and all selected rows for `count`.

| Operator | What it does | Example |
| --- | --- | --- |
| `exists` | Whether any row survives. A scan can stop once it finds a match and can rule out an upstream error. | `open.exists()?` |
| `at_least` | Whether at least the requested number of rows survive. | `open.at_least(2)?` |
| `is_unique` | Whether exactly one row survives. Duplicate projected values still represent separate rows. | `tickets.query(\|t\| t.id == id).is_unique()?` |
| `count` | Number of surviving rows, including the effect of a window. | `open.take(3).count()?` |
| `first` | First result in query order, or `None`. | `open.order_by(\|t\| t.id).first()?` |
| `to_vec` | Collect results. A borrowed Vec yields row references by default. | `open.to_vec()?` |
| `collect_into` | Collect into the requested destination type. | `let rows: Vec<Ticket> = open.collect_into()?;` |
| `for … in` | Visit each in-memory result in query order. | `for ticket in open.to_vec()? { visit(ticket); }` |
| `sum` | Checked total of present values. Empty and all-null inputs yield zero. | `open.sum(\|t\| t.points)?` or `db.query(\|t\| t.open).sum(\|t\| t.points).await?` |
| `summarize` | Fold multiple measures (`count`, `sum`, `min`, `max`, `avg`) in one pass or server query into a tuple or `#[derive(Projection)]` struct. | `open.summarize(\|g\| (g.count(), g.sum(\|t\| t.points), g.avg(\|t\| t.points)))?` |
| `min` | Smallest present value (declaration order for enums), or `None`. | `open.min(\|t\| t.points)?` or `db.query(\|t\| t.open).min(\|t\| t.points).await?` |
| `max` | Largest present value (declaration order for enums), or `None`. | `open.max(\|t\| t.points)?` or `db.query(\|t\| t.open).max(\|t\| t.points).await?` |
| `avg` | Mean of present values as `Option<f64>`. Integer inputs accumulate before floating conversion. | `open.avg(\|t\| t.points)?` or `db.query(\|t\| t.open).avg(\|t\| t.points).await?` |
| `all` | Request all provider rows as a Vec. | `db.query(\|t\| t.open).all().await?` |
| `one` | Request the first provider row as an `Option`. | `db.query(\|t\| t.open).one().await?` |
| `await` | Fetch from an async source. Its row, count, existence and sum terminals use `.await?`. | `let rows: Vec<Ticket> = db.query(\|t\| t.open).await?;` |
| `#[linqr::queries]` | In an annotated function, a `Result<Vec<_>, _>` binding requests execution. | `let rows: Result<Vec<_>, _> = tickets.query(\|t\| t.open);` |
| `into_source` | Consume an owned Vec or VecDeque and move whole rows into the result. | `tickets.into_source().query(\|t\| t.open).to_vec()?` |
| `retain_query` | Keep matches in place and return the number removed. Supports Vec, VecDeque and HashSet. A predicate error leaves the collection intact. | `tickets.retain_query(\|t\| t.open)?` |

## Move a summary to a database

For `#[derive(Queryable)] struct Ticket { open: bool, points: Option<i64> }`,
save the whole question in the crate that defines `Ticket`.

`let summary = Ticket::plan().query(|t| t.open).summarize(|g| (g.count(), g.sum(|t| t.points)));`

| Source | Setup and execution |
| --- | --- |
| Vec | `let totals = tickets.run(&summary)?;` |
| SQLite | `let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&tickets)?));` Import both types from `linqr_sqlite` and `Arc` from `std::sync`. |
| PostgreSQL | `let db = linqr_sqlx::PgDatabase::new(pool).table::<Ticket>();` Use a SQLx pool and an existing `tickets` table. |
| MongoDB | `let db = AsyncMongoCollection::<Ticket>::connect(uri, database, collection).await?;` Import the type from `linqr_mongodb`. Use a populated collection with fields matching `Ticket`. |
| Any of these databases | `let totals = db.run(&summary).await?;` Run inside a Tokio runtime. |

The answer is `(u64, i64)`. A null estimate contributes to the count. Empty
input returns `(0, 0)`. Add `g.min(..)`, `g.max(..)` or `g.avg(..)` to the
same summary on [any aggregate source](QUERY.md#group-members-or-compute-measures).
Specify a total order if the order of addition can affect integer overflow.

To choose the measures later, [save just the plan](SCENARIOS.md#9-count-the-backlog-and-its-points-in-one-result).
A handler can take `&Plan<Ticket>` and `&AsyncSqliteDb<Ticket>`,
`&AsyncPgTable<Ticket>` or `&AsyncMongoCollection<Ticket>`, and return
`Result<(u64, i64), linqr_storage::StorageError>`.
Use the adapter and `linqr-storage` crates as dependencies when naming those types. For a
standalone `#[tokio::main]` example, enable Tokio's `macros` and `rt-multi-thread` features.

## Watch a run

| Operator | What it does | Example |
| --- | --- | --- |
| `on_finish` | Receive counters and elapsed times once after success. First delivery is optional. | `open.on_finish(\|r\| println!("{:?}", r.elapsed)).run()?` |
| `on_start` | Read the source's startup facts once for this execution. | `open.on_start(\|f\| println!("{:?}", f.input_total)).run()?` |
| `on_each` | Give each result to one consumer. Finish with `.run()?` or `.await?`. | `open.select(\|t\| t.id).on_each(\|id\| ids.push(id)).run()?` |
| `on_tap` | Borrow each result before delivery or collection. Taps run in registration order. | `open.select(\|t\| t.id).on_tap(\|id\| println!("{id}")).to_vec()?` |
| `on_percent` | Report changes against an exact input or output total. Unknown totals produce no events. | `open.on_percent(\|p\| println!("{p}%")).run()?` |
| `watch` | Run for its counters alone. Vec uses `.run()?`. SQLite, MongoDB and live feeds use `.await?`. | `let progress = feed.query(\|t\| t.open).watch().await?;` |
| `with_batch_size` | Request a MongoDB cursor batch size and expose it in the startup facts. | `let source = db.with_batch_size(NonZeroU32::new(100).unwrap());` |
| `with_exact_output_total` | Request the exact selected total on a SQLite, PostgreSQL or MongoDB async watch or pager. | `let counted = db.with_exact_output_total();` |

## Query files and follow changes

Import `linqr_fs::prelude::*`. Each root is a literal directory. Paths are relative, with `/` between components.

| Operator | What it does | Example |
| --- | --- | --- |
| `entries` / `files` / `directories` | Visit all descendants, regular files, or directories. Direct children have depth 1. | `fs.entries("src").query(\|f\| f.depth == 1).all().await?` |
| `path.matches` | Match the whole relative path. `*.rs` selects direct children. `**/*.rs` includes every depth. | `fs.files("src").query(\|f\| f.path.matches("**/*.rs"))` |
| `matches` / `matching` | Use the entry's path inside a composed predicate. | `fs.files("src").query(\|f\| f.matches("**/*.rs") && f.size > 0)` |
| `matching` | Apply that same predicate at this point in a chain. | `fs.files("src").matching("**/*.rs").sum(\|f\| f.size).await?` |
| `changes` | Existing matches enter as `Added`. Follow additions, updates and removals. Put event limits after `changes`. | `let mut events = fs.files("src").matching("**/*.rs").changes().paging();` |

For the whole source, `fs.files("src").count().await?` and `fs.files("src").exists().await?`
use an empty plan. The same terminals work on Vec with `tickets.count()?` and `tickets.exists()?`.

A live `pull(1).await?` waits for one event. Larger pulls wait for the requested batch.
[Live example and limits](SCENARIOS.md#16-which-rust-files-change)

## Pull pages

| Operator | What it does | Example |
| --- | --- | --- |
| `paging` | Keep one traversal open over a Vec, live `Feed`, SQLite, or MongoDB query. | `let mut pages = open.order_by(\|t\| t.id).paging();` |
| `pull` | Deliver up to the requested number of rows, or `None` at exhaustion. | `pages.pull(20)?` on Vec, `pages.pull(20).await?` on SQLite and MongoDB |
| `position` / `total` / `percent` | Read delivered rows, exact selected count when available, and percent of that count delivered. | `(pages.position(), pages.total(), pages.percent())` |

Cardinality decisions return `Result<bool, EvalError>` on collections. Await them on feeds and
async database handles. An open feed answers when it reaches a decisive bound
or when its input closes.

## Name and combine queries

Use `query(&is_urgent)` for a callable created by `q!`. Use `apply(&urgent)` for a
`Ticket::filter` or saved plan. The latter already holds its captured values.

| Operator | What it does | Example |
| --- | --- | --- |
| `Entity::plan()` / `Entity::filter(..)` | Start a reusable `Plan<Entity>` or a compile-time filter-only `Filter<Entity>` (infallible `.not()` / `.or_plan()`). | `let urgent = Ticket::filter(\|t\| t.points >= 8);` |
| `apply` | Bind a captured `Filter` or plan to a source, or append it to a query. | `tickets.apply(&urgent).exists()?` |
| `try_query` / `try_filter` | Check capture immediately. Ordinary queries report capture errors at execution. | `let urgent = Ticket::try_filter(\|t\| t.points >= 8)?;` or `tickets.try_query(\|t\| t.open)?.count()?` |
| `contains_at_least` | Match at least N case-sensitive substrings. Repeated terms count separately. | `tickets.query(\|t\| t.title.contains_at_least(["fix", "login", "bug"], 2))` |
| `then` | Append a saved plan written for the first plan’s output. | `backlog.then(&highest_points)` |
| `try_or_plan` / `try_not` | Combine filter-only plans or complement one. Return an error for a plan containing sort, window or projection stages. | `backlog.try_or_plan(&expedited)?` or `backlog.try_not()?` |
| `explain` | Ask SQLite, PostgreSQL or async MongoDB for its chosen row plan. The query stays reusable. | `let evidence = ranked.explain().await?;` |
| `describe` | Display plan stages and fields with parameter values redacted. | `backlog.describe()` |
| `or_plan` / `not` | Combine two filter-only plans by logical OR, or take a filter-only plan's complement. | `urgent.or_plan(&blocked)` or `urgent.not()` |
| `plan()` | Inspect a single source or save every branch of a relationship or join. | `let pending = orders.without(items.on(\|o, i\| o.id == i.order_id)).plan();` |
| `bind` | Supply the handles for a multi-input plan in occurrence order. | `pending.bind((&orders, &items)).exists()?` |
| `q!` | Write an explicit single-source expression, or name a reusable predicate. | `let is_urgent = q!(Ticket => \|t\| t.points >= 8);` |
| Named scalar | Reuse a function or closure over the entity proxy in a projection or aggregate. | `let points = \|t: &ProxyOf<Ticket>\| t.points * rate; tickets.sum(&points)?` |

## Save and observe an answer

`let points = Ticket::plan().query(|t| t.open).sum(|t| t.points);`

| Operator | What it does | Example |
| --- | --- | --- |
| `q!(Type => ...)` | Capture a filter once. Each call binds independent values. | `let over = q!(Ticket => \|t, n: i64\| t.points > n);` |
| `run` | Ask for a saved count, existence, cardinality, measure or summary. | `tickets.run(&over(8).count())?` or `table.run(&points).await?` |
| `describe` / `explain` | Inspect intent or the provider plan for a count, cardinality check, existence check or aggregate. | `points.describe()` or `table.explain(&points).await?` |
| `observe` | Deliver one successful terminal answer through the watcher. | `tickets.observe(&points).on_each(show).run()?` |
| `changes` | Follow a feed's running answer. Bound the number of delivered changes. | `feed.changes(&points).take(3).on_each(show).await?` |
| `changes_on` | Run once and refresh on signals. Import `linqr_stream::Observe`. | `table.changes_on(&points, signals)` |
| `changes` with `polling` | Sample an async source every second on Tokio. Sync sources answer once. | `table.changes(&points)` |

## Verify a filter

Import `linqr_verify::Verify`. Use `Ticket::filter(...)` or a bound `q!` template.

| Operator | What it does | Example |
| --- | --- | --- |
| `is_satisfiable` | Look for a concrete match. | `open.is_satisfiable()` |
| `is_subset_of` / `is_disjoint` | Prove containment or separation, or return a counterexample. | `critical.is_subset_of(&urgent)` |
| `compare` | Show a witness for rows gained and lost, where possible. | `previous.compare(&next)` |

Boolean combinations of boolean and integer columns, null tests and direct literal
comparisons are supported. Other expressions or more than 65,536 combinations
return `Unknown`. Witnesses contain values from the referenced fields.

## Groups and joins

For the lookup examples, collect the groups with `let groups: Groups<u64, &Ticket> = by_owner.collect_into()?;`.

| Operator | What it does | Example |
| --- | --- | --- |
| `group_by` | Partition rows by one or more key expressions. Portable measure projections push down server-side on SQLite, PostgreSQL/SQLx, MongoDB, and `JsonDocStore`; `Feed` refuses `group_by` upfront without polling. | `let by_owner = tickets.group_by(\|t\| t.owner);` |
| `select` | Produce one result per group (`g.key`, `g.count()`, `g.sum(..)`, `g.avg(..)`, `g.min(..)`, `g.max(..)`, or in-memory `g.rows()`) into a value, tuple, or `#[derive(Projection)]` struct. | `by_owner.select(\|g\| (g.key, g.sum(\|t\| t.points)))` |
| `key` / `rows` | Read a group’s key or request one list of its members in encounter order. | `by_owner.select(\|g\| (g.key, g.rows()))` |
| `to_vec` | Collect a grouped projection and propagate evaluation errors. | `by_owner.select(\|g\| g.sum(\|t\| t.points)).to_vec()?` |
| `get` / `as_slice` | Look up the members for a key. An absent key yields an empty slice. | `groups.get(&owner).as_slice()` |
| `contains_key` | Test whether a group exists. | `groups.contains_key(&owner)` |
| `keys` / `iter` | Visit the keys or the key/member pairs in encounter order. | `groups.keys()` or `groups.iter()` |
| `len` / `is_empty` | Count groups or check whether there are any. | `groups.len()` or `groups.is_empty()` |
| `join` / `on` | Inner equijoin across two non-null keys. Supports `.select(\|a, b\| ..)` into a query stream (`group_by`, `summarize`, `order_by`, `watch`, `paging`), `.sum(..)`, and in-memory zero-copy `.pairs()?`. Available on collections, `SqliteDatabase`, `PgDatabase`, `JsonDocDatabase`, and `MongoDatabase` / `AsyncMongoDatabase`. | `orders.join(items.on(\|o, i\| o.id == i.order_id)).select(\|o, i\| (o.region, i.qty * i.unit_price))` |
| `having` | Qualify nonempty matching groups by count, universal predicate or checked sum. | `orders.with(items.having(\|g\| g.at_least(2)).on(\|o, i\| o.id == i.order_id))` |
| `with` / `without` | Keep each left row that has a match or has no match across collections, `SqliteDatabase`, `PgDatabase`, `JsonDocDatabase`, and `MongoDatabase` / `AsyncMongoDatabase`. | `orders.without(items.on(\|o, i\| o.id == i.order_id))` |
| `indexed` | Borrow a fixed in-memory right input and reuse its relationship key index across calls. | `let keys = items.indexed(); orders.with(keys.on(\|o, i\| o.id == i.order_id))` |
| `query` / `sum` | Filter joined bindings or compute a checked total across matches. Await the sum on SQLite, PostgreSQL, and async MongoDB. | `joined.query(\|_, i\| i.item_count > 0).sum(\|_, i\| i.item_value * i.item_count)?` |

## Inside a row expression

| Operator | What it does | Example |
| --- | --- | --- |
| `==` / `!=` | Compare fields or literals. Two absent values compare equal in both plain closures and `q!`. | `r.have == r.want` or `t.estimate != Some(5)` |
| `<` / `<=` / `>` / `>=` | Compare ordered values, including compatible fields on the same row. | `t.points >= t.budget` |
| `&&` / `\|\|` / `!` | Combine or negate predicates. | `t.open && (t.points >= 5 \|\| !t.flagged)` |
| `is_true` / `is_false` | Read a symbolic Boolean field marked `#[linqr(val)]` in an ordinary closure. | `t.reviewed.is_true()` |
| `+` / `-` / `*` / `/` | Compute checked `i64` or `Decimal` expressions. Decimal division must be exact. Both frontends accept field divisors. | `lines.select(\|l\| l.total / l.quantity).to_vec()?` |
| `is_in` | Test a field or expression against a slice or array. An empty list matches nothing and still evaluates the operand. | `tickets.query(\|t\| t.id.is_in(&ids))` |
| `between` | Test an inclusive range. | `tickets.query(\|t\| t.points.between(2, 8))` |
| `starts_with` / `contains` | Test a text prefix or exact UTF-8 substring. | `t.title.starts_with("fix") && t.title.contains("auth")` |
| `matches_pattern` | Match the entire text. `?` matches one Unicode scalar and `*` matches zero or more. With a separator, only a whole `**` spans components. | `t.title.matches_pattern("fix *", None)` |
| `trim` / `is_empty` | Trim Rust Unicode whitespace or test for an empty string. | `t.title.trim().is_empty()` |
| `len` / `chars().count()` | Measure UTF-8 bytes or Unicode scalar values in either frontend. | `t.title.len() > 8 && t.title.chars().count() <= 8` |
| `is_none` / `is_some` | Test an optional field for absence or presence. | `t.estimate.is_some()` |
| `is_some_and` | Test a present value in an ordinary closure. | `t.estimate.is_some_and(\|n\| n > 0)` |
| `unwrap_or` | Substitute a value for an absent field. | `t.estimate.unwrap_or(0)` |
| `if` / `match` / `matches!` | Branch on the row or match a unit enum. | `q!(\|t\| if t.open { t.points } else { 0 })` |

[Column types](QUERY.md#column-types) · [Frontend differences](QUERY.md#differences-between-the-frontends) · [Adapter capabilities](PROVIDERS.md#conformance-matrix)


## Use a policy

| Operator | What it does | Example |
| --- | --- | --- |
| `#[rules]` | Share `&self` domain methods across plain Rust, unadorned closures and `q!`, and attach `#[rule(label = "..")]` notes. | `#[rules] impl Ticket { fn billable(&self) -> bool { self.open && self.points > 0 } }` |
| `Entity::policy()` | Start a `Policy<Entity>` (`use linqr_rules::PolicyExt;`). | `let policy = Ticket::policy();` |
| `must` / `warn` | Add a required or advisory rule directly from a predicate closure. | `Ticket::policy().must("open", "Ticket must be open", \|t\| t.open)?` |
| `must_plan` / `warn_plan` / `with_rule` | Add a rule from a saved filter-only `Plan<T>`. | `policy.must_plan("open", "Ticket must be open", backlog)?` |
| `validate` | Return the original value on success or retain it inside `Rejected<Self>` with violations on failure. | `tickets.validate(&policy)?` |
| `triage` | Borrow accepted and rejected rows and report rejection indices. | `policy.triage(&tickets)` |
| `explain` / `explain_with` | Describe failed rules and evaluated clauses, optionally veiling values through a `ScalarPresenter`. | `policy.explain_with(&ticket, &guard.presenter(&context))` |
| `merge` | Combine rules from another `Policy<T>` into one shared arena, rejecting duplicates. | `policy.merge(&compliance)?` |
| `audit_slice` / `audit_async` | Audit in-memory slices or push `violating_filter()` down to an async source and explain only returned rows. | `db.audit_async(&policy).await?` |
| `compliant_filter` / `violating_filter` | Reuse the required rules or their complement as a typed `Filter<T>` (or `Plan<T>` via `*_plan()`). | `tickets.apply(&policy.violating_filter()).count()?` |
| `Guard::check` / `source.guarded(..)` | Enforce filter, sort and projection rules (including multi-relation `guard_a.join(&guard_b)` and in-flow `sum`/`summarize`) directly in the query flow. | `db.guarded(&guard, &context).query(\|t\| t.open).count().await?` |
