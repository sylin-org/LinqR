# LinqR operator cheat sheet

Import `linqr::prelude::*` and derive `Queryable` on your row type.
Here `tickets` is a `Vec<Ticket>` and `open` stands for `tickets.query(|t| t.open)`.
Read each row independently. The engine applies stages in the order written.

[Worked examples](SCENARIOS.md) · [Query semantics](QUERY.md) · [Choose a source](PROVIDERS.md)

## Save a rule and use it

Use `linqr::prelude::*`. The `verify` feature includes `Verify` in the prelude.
The examples assume `tickets: Vec<Ticket>` and a function returning `Result`.

| Intent | Example |
| --- | --- |
| Name a predicate | `let open = Ticket::filter(\|t\| t.open);` |
| Test an optional field | `Ticket::filter(\|t\| t.open && t.assignee.is_none())` requires `None`. An empty string inside `Some` is present. |
| Ask once | `let points = open.sum(\|t\| t.points);` |
| Execute on a vector | `let total = tickets.exec(&points).run()?;` |
| Create an in-memory SQLite fixture | `let db = linqr_sqlite::Sqlite::in_memory()?; let table = db.create_table::<Ticket>()?; db.insert(&tickets)?;` |
| Execute on SQLite | `let total = (&table).exec(&points).await?;` Use `db.table::<Ticket>()` to open an existing table. |
| Follow arrivals | `let feed = linqr_stream::Feed::new(incoming);` Use `futures_util::stream::iter(tickets)` for a finite input. |
| Collect changes on a finite feed | `use futures_util::TryStreamExt; let values: Vec<_> = feed.changes(&points).try_collect().await?;` Equal consecutive answers are suppressed. |
| Find a newly accepted row | `let change = before.compare(&after); let example = change.added.materialize::<Ticket>()?;` Use `removed` for the converse. |
| Replay a witness | `if let Some(t) = example { assert!(!before.matches(&t)? && after.matches(&t)?); }` Both `Unknown` and `Unsatisfiable` return `None`. |

## Build a query

| Operator | What it does | Example |
| --- | --- | --- |
| `query` | Keep rows that satisfy an inline closure, `q!`, or named predicate. | `tickets.query(\|t\| t.open)` |
| `and` / `or` / `try_or` | Conjoin or disjoin with the trailing filter stage. | `open.or(\|t\| t.points >= 8)` |
| `unless` | Exclude rows that satisfy a predicate. | `open.unless(\|t\| t.points == 0)` |
| `when` / `when_some` | Conditionally add a filter when a flag is true or an `Option` is `Some`. | `tickets.when_some(min, \|t, m\| t.points >= m)` |
| `order_by` | Stable sort (`asc()` default, `desc()` per key; later `order_by` becomes primary). | `open.order_by(\|t\| (t.points.desc(), t.id))` |
| `skip` / `take` / `skip_opt` / `take_opt` | Apply offset and limit windows in stage order. | `open.skip(10).take(5)` |
| `select` | Project a field, tuple, computed value, or `#[derive(Projection)]` struct. | `open.select(\|t\| (t.id, t.points))` |
| `select_fields` | Project a runtime-chosen list of column paths into `ScalarRow`s. | `Ticket::plan().select_fields(&["id", "title"])?` |
| `distinct` | Deduplicate rows or projected values. | `open.select(\|t\| t.owner).distinct()` |
| `scoped` / `scoped_filter` / `scoped_permit` | Seal a mandatory row filter ahead of caller stages on a base source (including join inputs). | `table.scoped(\|t\| t.tenant_id == tenant)` |
| `permit` | Attach a sealed row filter and column rules at a base single-entity source boundary. | `table.permit(&permit)` |
| `guarded` | Attach a column guard with borrowed context at a base single-entity source boundary. | `(&tickets).guarded(&guard, &ctx)` |

## Execute a terminal (`Exec`)

Every terminal returns a lazy `Exec`: call `.await?` on **any** source (collections, sync stores,
async databases, streams) or `.run()?` on synchronous sources (`Vec`, slices, `Sqlite`, `JsonDoc`,
`MongoSync`).

| Terminal | What it returns | Example |
| --- | --- | --- |
| `all` | All surviving rows (`Vec<&T>` on borrowed slices, `Vec<T>` on database `Dataset`s and `Feed`). | `open.all().run()?` or `(&table).query(\|t\| t.open).all().await?` |
| `one` | First surviving row as `Option`, or `None`. | `open.order_by(\|t\| t.id).one().run()?` |
| `collect::<Dest>()` | Materialize into `Vec<T>`, `VecDeque<T>`, `HashSet`, `BTreeSet`, `HashMap<K, V>`, `BTreeMap<K, V>`, or `Groups`. | `open.collect::<Vec<Ticket>>().run()?` |
| `find(key)` | First output row whose key (`#[linqr(key)]` or `id`) matches, or `None`. | `(&table).find(42).await?` |
| `exists` / `every` / `none` | Existential and universal Boolean quantifiers. | `open.every(\|t\| t.points > 0).run()?` |
| `at_least(n)` / `is_unique` | Count up to `n` or two rows. Earlier sorts and groups still run. | `open.at_least(2).await?` |
| `count` | Surviving row count after filters and windows. | `open.take(3).count().run()?` |
| `top(n, key)` / `bottom(n, key)` | Highest or lowest `n` rows by `key`. | `(&table).top(5, \|t\| (t.points, t.id)).await?` |
| `pluck(f)` | Shorthand for `.select(f).all()`. | `open.pluck(\|t\| t.id).run()?` |
| `sum` / `avg` / `min` / `max` | Checked single-measure reductions (associative `i128`/`u128` for integer `sum`). | `open.sum(\|t\| t.points).await?` |
| `summarize` | Fold multiple measures (`count`, `sum`, `min`, `max`, `avg`) in one pass or server query. | `open.summarize(\|g\| (g.count(), g.sum(\|t\| t.points))).await?` |
| `seek_after(cursor, n)` | Stateless keyset pagination returning `SeekPage<Out>` with an opaque next `Cursor`. | `ranked.seek_after(cursor.as_ref(), 20).await?` |
| `audit(&policy)` | Explain violating rows. A required predicate error stops the audit. | `Ticket::plan().audit(&policy)` |
| `exec(&question)` | Execute a saved detached `Question` against any source. | `(&table).exec(&workload).await?` |
| `into_source` / `retain_query` | Move owned rows from `Vec`/`VecDeque` or filter collections in place. | `tickets.retain_query(\|t\| t.open)?` |

## Stream rows (`Rows` / `Pages`) and observe (`Monitor`)

| Operator | What it does | Example |
| --- | --- | --- |
| `rows()` | Create a lazy `Rows` cursor over any source. | `let mut cursor = (&table).apply(&plan).rows();` |
| `next` / `pull` / `pull_sync` | Read one item or up to `n`. [Resume after a timeout](QUERY.md#reading-rows-and-pages). | `while let Some(page) = cursor.pull(20).await? { .. }` |
| `pages(n)` | Adapt a `Rows` cursor into fixed-size `Pages` batches. | `let mut pages = (&table).apply(&plan).pages(20);` |
| `try_for_each` | Drain a `Rows` cursor through an async closure and return `RunReport`. | `cursor.try_for_each::<StorageError, _>(async \|row\| Ok(())).await?` |
| `position` / `total` / `percent` | Read delivered count, exact output total (when known), and whole percentage synchronously. | `(cursor.position(), cursor.total(), cursor.percent())` |
| `Monitor::new()` | Build a reusable observer with `on_start`, `on_item`, `on_progress`, `on_percent`, `on_finish`, `on_error`, `on_cancel`. | `Monitor::new().on_item(\|id, _\| ..).on_percent(\|p\| ..)` |
| `.monitor(mon)` / `.report()` | Attach a `Monitor` to `Exec` or `Rows`, or return `(Output, RunReport)` from `Exec`. | `let (rows, report) = open.all().report().run()?;` |
| `feed.changes(&q)` / `watch_on` | Fold a stream's running answer or refresh a saved `Question` on explicit invalidation signals (`linqr-stream`). | `feed.changes(&points)` or `(&table).watch_on(&points, signals)` |

## Compose filters, joins, policies, proofs and routers

| Operator | What it does | Example |
| --- | --- | --- |
| `filter!(T => \|x\| ..)` | Build a `Filter<T>` directly; combine with `&`, `\|`, `!`. | `let active = filter!(Ticket => \|t\| t.open) & !archived;` |
| `except(&other)` | Keep rows accepted by this filter and rejected by the other. | `let newly_eligible = after.except(&before).count();` |
| `Filter::{matches, classify, transition}` | Evaluate a `Filter<T>` on one row or classify `(before, after)` into a `Delta`. | `active.transition(Some(&old), Some(&new))?` |
| `inner_join` / `left_join` | Flat composite-key inner and left outer joins (`NullableRow<R>` on the right of `left_join`, multi-row `q!(\|a, b\| ..)` supported). | `orders.left_join(&items, q!(\|o, i\| o.id == i.order_id))` |
| `has` / `lacks` / `with` / `without` | Semi-joins and anti-joins (plus `has_qualified` / `having` and `Rel<A, B>` `has_rel` / `lacks_rel`). | `orders.has(&items, \|o, i\| o.id == i.order_id)` |
| `#[rules]` (`#[must]` / `#[should]`) | Lower `&self` methods across Rust, closures and `q!`, and harvest doc-comments into `Entity::rules_policy()`. | `#[rules] impl Ticket { /// Must be open #[must] fn active(&self) -> bool { self.open } }` |
| `Verify` (`feature = "verify"`) | Prove `is_satisfiable`, `is_subset_of`, `is_disjoint`, `compare`, materialize concrete `T` counterexamples, and `policy.audit_rules()`. | `critical.is_subset_of(&urgent)` |
| `Router<T>` (`feature = "router"`) | Sub-linear inverted standing-query & CDC delta router over thousands of `Filter<T>` subscriptions. | `router.route(&event)` or `router.route_cdc(Some(&old), Some(&new))` |
| `sql::advise_indexes` | Recommend `CREATE INDEX` DDL from one or more plans/templates (`linqr-store` `sql` feature). | `linqr_store::sql::advise_indexes(Dialect::Postgres, &[tpl])` |
