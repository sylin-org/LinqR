# LinqR operator cheat sheet

[First query](wiki/Run-the-example.md) · [Build a query](#build-a-query) · [Execute it](#execute-a-terminal-exec) · [Read rows](QUERY.md#reading-rows-and-pages) · [Recipes](SCENARIOS.md)

Import `linqr::prelude::*` and derive `Queryable` on your row type. The examples below assume `tickets: Vec<Ticket>` inside a function returning `Result`.

## Save a rule and use it

These snippets follow the [waiting queue](wiki/Home.md) from an in-memory list to a live count:

| Goal | Example |
| --- | --- |
| List IDs | `let ids = tickets.select(\|t\| t.id).run()?;` |
| Keep open tickets | `let open = tickets.query(\|t\| t.open).run()?;` |
| Name a filter | `let waiting = Ticket::filter(\|t\| t.open && t.assignee.is_none());` |
| Get the list | `let queue = tickets.apply(&waiting).run()?;` |
| Count the same rows | `let count = tickets.apply(&waiting).count().run()?;` |
| Save the count as a question | `let reviews = waiting.clone().count();` |
| Ask a vector | `let count = tickets.ask(&reviews).run()?;` |
| Ask [a database](PROVIDERS.md#try-the-ticket-queries) | `let count = table.ask(&reviews).await?;` |
| Follow [arrivals](wiki/Follow-a-count.md) | `let updates = feed.changes(&reviews);` |
| Refresh after [an edit](wiki/Watch-a-queue.md) | `let counts = table.watch_on(&reviews, signals);` |
| Classify the edit | `let change = waiting.classify(Some(&before), Some(&after))?;` |

For an optional assignee, `None` means unassigned, while `Some("")` is still a present value. To [compare two filters](wiki/Test-a-rule.md), use `proposed.except(&current)` on data or `current.compare(&proposed)` with the `verify` feature to look for a counterexample.

## Build a query

In the remaining tables, `open` stands for `tickets.query(|t| t.open)` and each row is independent.

| Operator | What it does | Example |
| --- | --- | --- |
| `query` | Keep rows that satisfy an inline closure, `q!`, or named predicate. Compare optional columns with `Some(...)` and check list membership with `is_in(&values)`. | `tickets.query(\|t\| t.open && t.id.is_in(&ids))` |
| `or` / `try_or` | Add an alternative to the last filter. Use `query` to start a filter after a projection or window. | `open.or(\|t\| t.points >= 8)` |
| `then` / `apply` | Compose two detached plans or bind a plan to a source. | `let work = backlog.then(&ranked);` then `tickets.apply(&work)` |
| `contains_at_least` | Require a minimum number of matching search terms. | `tickets.query(\|t\| t.title.contains_at_least(terms, 2))` |
| `l2_distance` / `cosine_distance` / `inner_product` | Compute exact `f64` similarity or distance on `Vector<N>` columns for pre-filtered Top-K ranking. | `docs.query(\|d\| d.tenant_id == 1).order_by(\|d\| (d.embedding.l2_distance(q), d.id)).take(5)` |
| `unless` | Exclude rows that satisfy a predicate. | `open.unless(\|t\| t.points == 0)` |
| `when` / `when_some` | Conditionally add a filter when a flag is true or an `Option` is `Some`. | `tickets.when_some(min, \|t, m\| t.points >= m)` |
| `order_by` | Stable sort (`asc()` default, `desc()` per key; a second `.order_by` becomes primary, so pass a tuple `(a, b)` for primary-then-secondary). | `open.order_by(\|t\| (t.points.desc(), t.id))` |
| `skip` / `take` / `skip_opt` / `take_opt` | Apply offset and limit windows in stage order. | `open.skip(10).take(5)` |
| `select` | Project a field, tuple, computed value, or `#[derive(Projection)]` struct. | `open.select(\|t\| (t.id, t.points))` |
| `select_fields` | Project a runtime-chosen list of column paths into `ScalarRow`s. | `Ticket::plan().select_fields(&["id", "title"])?` |
| `distinct` | Deduplicate rows or projected values. | `open.select(\|t\| t.owner).distinct()` |
| `scoped` / `scoped_filter` / `scoped_permit` | Seal a mandatory row filter ahead of caller stages on a base source (including join inputs). | `table.scoped(\|t\| t.tenant_id == tenant)` |
| `permit` | Attach a sealed row filter and column rules at a base single-entity source boundary. | `table.permit(&permit)` |
| `guarded` | Attach a column guard with borrowed context at a base single-entity source boundary. | `tickets.guarded(&guard, &ctx)` |

## Execute a terminal (`Exec`)

Every terminal on a bound query returns a lazy `Exec`. Call `.await?` on any source (collections, sync stores, async databases, or streams) or `.run()?` on synchronous sources (`Vec`, slices, `Sqlite`, `JsonDoc`, `MongoSync`, `Parquet`, `Redb`, `Qdrant`). A query with no terminal runs the same way and returns all matching rows.

Tables and collections are queried by borrow, so `table.query(..)` does not consume them. Handles created with `scoped`, `permit`, or `guarded` are values; borrow them (`(&tenant).query(..)`) when reusing them across queries.

| Terminal | What it returns | Example |
| --- | --- | --- |
| `all` | All surviving rows (`Vec<&T>` on borrowed slices, `Vec<T>` on database `Dataset`s and `Feed`). The answer when no terminal is named. | `open.run()?`, `open.all().run()?` or `table.query(\|t\| t.open).await?` |
| `one` | First surviving row as `Option`, or `None`. | `open.order_by(\|t\| t.id).one().run()?` |
| `collect::<Dest>()` | Materialize into `Vec<T>`, `VecDeque<T>`, `HashSet`, `BTreeSet`, `HashMap<K, V>`, `BTreeMap<K, V>`, or `Groups`. | `open.collect::<Vec<Ticket>>().run()?` |
| `find(key)` | First output row whose key (`#[linqr(key)]`, single or composite tuple, or `id`) matches, or `None`. | `table.find(42).await?` or `table.find((tenant, id)).await?` |
| `exists` / `every` / `none` | Existential and universal Boolean quantifiers. | `open.every(\|t\| t.points > 0).run()?` |
| `at_least(n)` / `is_unique` | Test whether at least `n` rows or exactly one row survives. Earlier sorts and groups still run. | `open.at_least(2).await?` |
| `count` | Surviving row count after filters and windows. | `open.take(3).count().run()?` |
| `top(n, key)` / `bottom(n, key)` | Highest or lowest `n` rows by `key`. | `table.top(5, \|t\| (t.points, t.id)).await?` |
| `sum` / `avg` / `min` / `max` | Checked single-measure reductions (associative `i128`/`u128` for integer `sum`). | `open.sum(\|t\| t.points).await?` |
| `summarize` | Fold multiple measures (`count`, `sum`, `min`, `max`, `avg`) in one pass or server query. | `open.summarize(\|g\| (g.count(), g.sum(\|t\| t.points))).await?` |
| `seek_after(cursor, n)` | Return `SeekPage<Out>`. The next cursor encodes order keys and requires unmasked fields. | `ranked.seek_after(cursor.as_ref(), 20).await?` |
| `audit(&policy)` | Explain rows violating any rule (`Must` or `Warn`), pushed down to the source. Narrow with `policy.only(RuleSeverity::Must)`. | `tickets.audit(&policy).run()?` |
| `ask(&question)` | Ask any source a saved detached `Question`. | `table.ask(&workload).await?` |
| `into_source` / `retain_query` | Move owned rows from `Vec`/`VecDeque` or filter collections in place. | `tickets.retain_query(\|t\| t.open)?` |

On vectors whose elements implement `Ord`, call `LinqSource::max(&tickets, |t| t.points)` and `LinqSource::min(&tickets, |t| t.points)` to disambiguate from `Iterator::max`/`min`.

## Stream rows (`Rows` / `Pages`) and observe (`Monitor`)

| Operator | What it does | Example |
| --- | --- | --- |
| `rows()` | Create a lazy `Rows` cursor over any source. Add `.uncounted()` on large database tables when you do not need exact totals (`COUNT(*) OVER ()`). | `let mut cursor = table.apply(&plan).rows().uncounted();` |
| `next` / `pull` / `pull_sync` | Read one item or up to `n`. [Resume after a timeout](QUERY.md#reading-rows-and-pages). | `while let Some(page) = cursor.pull(20).await? { process(page); }` |
| `pages(n)` | Adapt a `Rows` cursor into fixed-size `Pages` batches. | `let mut pages = table.apply(&plan).pages(20);` |
| `try_for_each` | Drain a `Rows` cursor through an async closure and return `RunReport`. | `cursor.try_for_each::<StorageError, _>(async \|row\| Ok(())).await?` |
| `position` / `total` / `percent` | Read delivered count, exact output total (when known), and whole percentage synchronously. | `(cursor.position(), cursor.total(), cursor.percent())` |
| `Monitor::new()` | Build a reusable observer with `on_start`, `on_item`, `on_progress`, `on_percent`, `on_finish`, `on_error`, `on_cancel`. | `Monitor::new().on_percent(\|p\| show_percent(p))` |
| `.monitor(mon)` / `.report()` | Attach a `Monitor` to `Exec` or `Rows`, or return `(Output, RunReport)` from `Exec`. | `let (rows, report) = open.report().run()?;` |
| `feed.changes(&q)` / `watch_on` | Fold a stream's running answer or refresh a saved `Question` on explicit invalidation signals (`linqr-stream`). | `feed.changes(&points)` or `table.watch_on(&points, signals)` |

## Compose filters, joins, policies, proofs, and routers

| Operator | What it does | Example |
| --- | --- | --- |
| `filter!(T => \|x\| ..)` | Build a `Filter<T>` directly; combine with `&`, `\|`, `!`. | `let active = filter!(Ticket => \|t\| t.open) & !archived;` |
| `except(&other)` | Keep rows accepted by this filter and rejected by the other. | `let newly_eligible = after.except(&before).count();` |
| `Filter::{matches, classify, transition}` | Evaluate a `Filter<T>` on one row or classify `(before, after)` into a `Delta`. | `active.transition(Some(&old), Some(&new))?` |
| `join` / `inner_join` / `left_join` | Inner and left outer joins within one database (`NullableRow<R>` on the right of `left_join`, multi-row `q!(\|a, b\| ..)` supported). | `orders.join(items.on(\|o, i\| o.id == i.order_id))` |
| `seam` / `seam_async` | Explicit cross-source federated join across heterogeneous backends with sealed per-branch scopes, column pruning, and batched `IN` pushdown. | `pg_orders.seam_async().inner_join(mongo_tiers.seam_async(), \|o, t\| o.tier_id == t.id)` |
| `verify` | Verify live SQLite or PostgreSQL table schema, nullability, unique keys, and `COLLATE "C"` (`SchemaDrift`). | `table.verify().await?` or `db.verify::<Ticket>().run()?` |
| `has` / `lacks` / `with` / `without` | Semi-joins and anti-joins (plus `has_qualified` / `having` and `Rel<A, B>` `has_rel` / `lacks_rel`). | `orders.has(&items, \|o, i\| o.id == i.order_id)` |
| `#[rules]` with `#[must]` and `#[should]` | Collect required (`Must`) and advisory (`Warn`) checks; slice with `policy.only(severity)`. | `let policy = Ticket::policy();` |
| `Verify` (`feature = "verify"`) | Prove `is_satisfiable`, `is_subset_of`, `is_disjoint`, `compare`, materialize concrete `T` counterexamples, and `policy.audit_rules()`. | `critical.is_subset_of(&urgent)` |
| `Router<T>` (`feature = "router"`) | Find matching subscriptions for an event or a change to a row. | `router.route(&event)` or `router.route_cdc(Some(&old), Some(&new))` |
| `sql::advise_indexes` | Suggest indexes from logical plans with the `linqr-store` feature `sql`. | `advise_indexes(IndexDialect::Postgres, [&*plan])` |

## Defining a rule and asking for index advice

The `policy` feature enables rule collections, and `linqr-store`'s `sql` feature generates index suggestions to review against your workload:

<!-- example: policy_and_indexes -->
```rust
use linqr::prelude::*;
use linqr_store::sql::{advise_indexes, IndexDialect};

#[derive(Queryable)]
struct Ticket { id: u64, points: i64 }

#[rules]
impl Ticket {
    /// Estimates cannot be negative.
    #[must("ESTIMATE")]
    fn estimated(&self) -> bool { self.points >= 0 }
}

let policy = Ticket::policy();
let plan = Ticket::plan().query(|t| t.estimated()).order_by(|t| t.id);
let advice = advise_indexes(IndexDialect::Postgres, [&*plan]);
```
