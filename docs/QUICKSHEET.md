# LinqR operator cheat sheet

[First query](wiki/Run-the-example.md) · [Build a query](#build-a-query) · [Execute it](#execute-a-terminal) · [Read rows](QUERY.md#reading-rows-and-pages) · [Recipes](SCENARIOS.md)

Import `linqr::prelude::*` and derive `Queryable` on your row type. The examples below assume `tickets: Vec<Ticket>` inside a function returning `Result`.

## Save a rule and use it

These snippets follow the [waiting queue](wiki/Home.md) from an in-memory list to a live count:

| Goal | Example |
| --- | --- |
| List IDs | `let ids = tickets.select(\|t\| t.id).all()?;` |
| Keep open tickets | `let open = tickets.query(\|t\| t.open).all()?;` |
| Name a Boolean calculation | `let is_open = Ticket::value(\|t\| t.open); tickets.query(&is_open).count()?` |
| Name a rule | `let waiting = Ticket::rule(\|t\| t.open && t.assignee.is_none());` |
| Check one row | `let qualifies = waiting.matches(&ticket)?;` |
| Test every row | `let all_waiting = tickets.every(waiting.test())?;` |
| Get the list | `let queue = waiting.on(&tickets).all()?;` |
| Count the same rows | `let count = waiting.on(&tickets).count()?;` |
| Save the count as a question | `let reviews = waiting.count();` |
| Ask for several aggregates together | `let totals = waiting.summarize(\|g\| (g.count(), g.sum(\|t\| t.points)));` then `tickets.ask(&totals)?` |
| Ask a vector | `let count = tickets.ask(&reviews)?;` |
| Ask [a database](PROVIDERS.md#try-the-ticket-queries) | `let count = table.ask(&reviews).await?;` |
| Follow [arrivals](wiki/Follow-a-count.md) | `let updates = feed.running().ask(&reviews);` |
| Refresh after [an edit](wiki/Watch-a-queue.md) | `let counts = table.follow(signals).ask(&reviews);` |
| Follow a keyed selection | `let changes = table.follow(signals).query(waiting.test()).changes(64)?;` |
| Compare visible fields | `selection.change(Some(&before), Some(&after))?` on a compiled keyed selection |
| Classify the edit | `let change = waiting.change(Some(&before), Some(&after))?;` |

Import `linqr_stream::{Follow, Track}` for signals and keyed changes.

For an optional assignee, `None` means unassigned, while `Some("")` is still a present value. To [compare two rules](wiki/Test-a-rule.md), use `proposed.except(&current)` on data or `current.compare(&proposed)` with the `verify` feature to look for a counterexample.

## Build a query

In the remaining tables, `open` stands for `tickets.query(|t| t.open)` and each row is independent.

| Operator | What it does | Example |
| --- | --- | --- |
| `query` | Keep rows that satisfy a closure, `q!` or `rule.test()`. Compare optional columns with `Some(...)` and check list membership with `is_in(&values)`. | `tickets.query(\|t\| t.open && t.id.is_in(&ids))` |
| `and` / `or` | Require an additional condition or allow an alternative to a saved rule. | `waiting.and(\|t\| t.points >= 8)` |
| `then` / `on` | Compose two detached plans or bind a plan to a source. | `let work = backlog.then(&ranked);` then `work.on(&tickets)` |
| `contains_at_least` | Require a minimum number of matching search terms. | `tickets.query(\|t\| t.title.contains_at_least(terms, 2))` |
| `l2_distance` / `cosine_distance` / `inner_product` | Compute exact `f64` similarity or distance on `Vector<N>` columns for pre-filtered Top-K ranking. | `docs.query(\|d\| d.tenant_id == 1).order_by(\|d\| (d.embedding.l2_distance(q), d.id)).take(5)` |
| `unless` | Exclude rows that satisfy a predicate. | `open.unless(\|t\| t.points == 0)` |
| `when` / `when_some` | Conditionally add a filter when a flag is true or an `Option` is `Some`. | `tickets.when_some(min, \|t, m\| t.points >= m)` |
| `order_by` | Stable sort (`asc()` default, `desc()` per key; a second `.order_by` becomes primary, so pass a tuple `(a, b)` for primary-then-secondary). | `open.order_by(\|t\| (t.points.desc(), t.id))` |
| `skip` / `take` | Accept a count or `Option<usize>` in stage order. `None` adds no window. `take(0)` selects no rows. | `open.skip(10).take(5)` |
| `select` | Project a field, tuple, computed value, or `#[derive(Projection)]` struct. | `open.select(\|t\| (t.id, t.points))` |
| `select_fields` | Import `linqr_wire::SelectFields` to present permitted paths as JSON. A trusted plan takes `&[FieldId]` for `ScalarRow` output. | `table.under(&permit).select_fields(&["id", "title"])?.all()?` |
| `distinct` | Deduplicate rows or projected values. | `open.select(\|t\| t.owner).distinct()` |
| `scoped` / `under` | Seal a mandatory row rule ahead of caller stages, including on a join input. | `table.under(&tenant)` |
| `under` with a grant | Enforce a row scope and column checks. Borrow a request context with `guard.on(&ctx)`. | `table.under(&permit)` |
| `under` on a question | Review a question without reading rows. The reviewed question retains the permit. | `let checked = question.under(&permit)?; tickets.ask(&checked)?` |

## Execute a terminal

A terminal on a collection or a synchronous store returns a `Result` directly. For async sources, await the terminal. Use `all` for a vector of rows, `collect` for a chosen collection and `rows` for a cursor. A detached terminal builds a reusable question.

Tables and collections are queried by borrow, so `table.query(..)` does not consume them. Handles created with `scoped` or `under` are values. Borrow them (`(&tenant).query(..)`) when reusing them across queries.

| Terminal | What it returns | Example |
| --- | --- | --- |
| `all` | All surviving rows (`Vec<&T>` on borrowed slices, `Vec<T>` on database `Dataset`s and `Feed`). | `open.all()?` or `table.query(\|t\| t.open).all().await?` |
| `first` | First matching row as `Option`. Vectors, arrays and slices keep Rust’s `first`. | `open.order_by(\|t\| t.id).first()?` |
| `collect::<Dest>()` | Materialize into `Vec<T>`, `VecDeque<T>`, `HashSet`, `BTreeSet`, `HashMap<K, V>`, `BTreeMap<K, V>`, or `Groups`. | `open.collect::<Vec<Ticket>>()?` |
| `find(key)` | First output row whose key (`#[linqr(key)]`, single or composite tuple, or `id`) matches, or `None`. | `table.find(42).await?` or `table.find((tenant, id)).await?` |
| `exists` / `every` / `none` | Existential and universal Boolean quantifiers. | `open.every(\|t\| t.points > 0)?` |
| `at_least(n)` / `exactly(n)` | Test whether at least `n` rows or exactly `n` rows survive. Earlier sorts and groups still run. | `open.at_least(2)?` |
| `count` | Surviving row count after filters and windows. | `open.take(3).count()?` |
| `top(n, key)` / `bottom(n, key)` | Highest or lowest `n` rows by `key`. | `table.top(5, \|t\| (t.points, t.id)).await?` |
| `sum` / `avg` / `min` / `max` | Checked single-measure reductions (associative `i128`/`u128` for integer `sum`). | `open.sum(\|t\| t.points)?` |
| `summarize` | Fold multiple measures in one pass or server query. On empty input `count` and `sum` give zero, `min`, `max` and `avg` give `None`. | `open.summarize(\|g\| (g.count(), g.sum(\|t\| t.points)))?` |
| `seek_after(cursor, n)` | Return `SeekPage<Out>`. The next cursor encodes order keys and requires unmasked fields. | `ranked.seek_after(cursor.as_ref(), 20).await?` |
| `policy.rule(code)` | Borrow the condition that passes a named check. A missing code gives `None`. | `policy.rule("size").map(|rule| rule.failing())` |
| `passing` / `failing` | Select rows meeting all required checks or failing at least one. | `policy.failing().on(&tickets).count()?` |
| `validate` / `validate_batch` | Accept the original input or return it with violations or an evaluation error. | `policy.validate(ticket)?` |
| `triage` | Split a batch into accepted and rejected rows with rejection indices. | `policy.triage(&tickets)?` |
| `audit(&policy)` | Explain rows violating any rule (`Must` or `Warn`), pushed down to the source. Narrow with `policy.only(RuleSeverity::Must)`. | `tickets.audit(&policy)?` |
| `ask(&question)` | Ask any source a saved detached `Question`. | `table.ask(&workload).await?` |
| `into_source` / `retain_matching` | Move owned rows from `Vec`/`VecDeque` or filter collections in place. | `tickets.retain_matching(\|t\| t.open)?` |

On vectors whose elements implement `Ord`, call `LinqSource::max(&tickets, |t| t.points)` and `LinqSource::min(&tickets, |t| t.points)` to disambiguate from `Ord::max`/`min`.

## Stream rows (`Rows` / `Pages`) and observe (`Monitor`)

| Operator | What it does | Example |
| --- | --- | --- |
| `rows()` | Start a lazy traversal. Request an exact selected total only when needed. | `let mut cursor = plan.on(&table).with_total().rows();` |
| `next` / `pull` | Read one item or up to `n`. [Resume after a timeout](QUERY.md#reading-rows-and-pages). | `while let Some(page) = cursor.pull(20).await? { process(page); }` |
| `pages(n)` | Choose a positive batch size before reading. | `let mut pages = plan.on(&table).pages(20)?;` |
| `for_each` / `try_for_each` | Handle rows and receive the completed `RunReport`. A fallible callback stops on its first error. | `query.for_each(async \|row\| show(row)).await?` or `query.try_for_each(save).await?` |
| `position` / `total` / `percent` | Read delivered count, exact output total (when known), and whole percentage synchronously. | `(cursor.position(), cursor.total(), cursor.percent())` |
| `Monitor::new()` | Build a reusable observer with `on_start`, `on_item`, `on_progress`, `on_percent`, `on_finish`, `on_error`, `on_cancel`. | `Monitor::new().on_percent(\|p\| show_percent(p))` |
| `observe(mon)` / `measure()` | Return the answer with a report. Use `observe` to attach callbacks too. | `let (rows, report) = open.measure().all()?;` |
| `feed.running().ask(&q)` / `follow` | Fold a stream's running answer or refresh a saved `Question` on explicit invalidation signals (`linqr-stream`). | `feed.running().ask(&points)` or `table.follow(signals).ask(&points)` |

## Compose rules, joins, policies, proofs, and routers

| Operator | What it does | Example |
| --- | --- | --- |
| `T::value` | Give a calculation its row type and use it wherever a selector is accepted. | `let points = Ticket::value(\|t\| t.points);` |
| `except(&other)` | Keep rows accepted by this filter and rejected by the other. | `let newly_eligible = after.except(&before).count();` |
| `Rule::{matches, change}` | Evaluate a `Rule<T>` on one row or classify `(before, after)` into a `Delta`. | `active.change(Some(&old), Some(&new))?` |
| `join` / `left_join` | Inner and left outer joins within one database (`NullableRow<R>` on the right of `left_join`, multi-row `q!(\|a, b\| ..)` supported). | `orders.join(items.on(\|o, i\| o.id == i.order_id))` |
| `locally` | Join different sources under one input row budget. Each branch keeps its scope. | `let (o, t) = locally((&orders, &tiers), 500); o.join(t.on(\|o, t\| o.tier_id == t.id))` |
| `verify` | Verify live SQLite or PostgreSQL table schema, nullability, unique keys, and `COLLATE "C"` (`SchemaDrift`). | `table.verify().await?` or `db.blocking().table::<Ticket>().verify()?` |
| `with` / `without` | Keep each parent once if the relationship holds / fails. Reuse `lines.on(&items)` with `at_least(n)`, `every(rule.test())` or `sum(value).above(n)`. | `orders.with(items.on(\|o, i\| o.id == i.order_id))` |
| `#[rules]` with `#[must]` and `#[should]` | Collect required (`Must`) and advisory (`Warn`) checks; slice with `policy.only(severity)`. | `let policy = Ticket::policy();` |
| `Rule` (`feature = "verify"`) | Prove `is_satisfiable`, `implies`, `is_disjoint`, `compare`, materialize concrete `T` counterexamples, and `policy.audit_rules()`. | `critical.implies(&urgent)` |
| `Router<T>` (`feature = "router"`) | Find matching subscriptions for an event or a change to a row. | `router.route(&event)`, `router.route_pair(before, after)` for membership or `router.route_cdc(before, after)` for whole-row changes |
| `IndexDialect::advise_indexes` | Suggest indexes from logical plans with the `linqr-store` feature `sql`. | `IndexDialect::Postgres.advise_indexes([&plan])` |

## Accept external questions

Bind a console once per audience. Start the command with the entity name.
Put `where` before `select`.

<!-- example: quick_console -->
```rust
use linqr::prelude::*;
use linqr_codec::Console;
use linqr_wire::Questions;

let answers = permit.answers(limits);
let tool = answers.describe_tool("search");
let console = Console::new("tickets", &answers)?;
let question = console.parse("tickets where open=true select id")?;
let answer = tickets.ask(&question)?;
```

Import `linqr_wire::Questions` once for `answers`, `describe_tool`, `json` and `compile`.

| Input | Expression | Result |
| --- | --- | --- |
| Help | `console.describe()` or `tool` | CLI fields and keywords or a tool schema |
| Command | `console.parse(text)?` or `console.parse_tokens(&args)?` | Checked question |
| JSON text (`&str`) or `Value` | `answers.json(input)?` | Same question type |
| Decoded request | `answers.compile(&request)?` | Same compiler after host dispatch |
| Presentation | `format.write(&answer, sink)?;` | One presented answer per record |

`tickets.ask(&question)` enforces the question's permit even on a plain
vector. A source may narrow it further. A permit alone accepts predicates.
For reads, choose `linqr_wire::WireLimits` or `linqr_wire::AllOrError`.

| What the caller needs | What happens with two matches |
| --- | --- |
| `permit.answers(WireLimits { default_take: 1, max_take: 1 })` | An ordinary row request gets one row. A count gives two. Requesting `take: 2` fails before a read. |
| `permit.answers(AllOrError { max_rows: 1 })` | A complete keyed selection parses. `ask` fails with `SnapshotCapacityExceeded` and returns no partial results. |

A complete selection needs visible keys. `ask` reads one snapshot.
`selection.change(Some(&before), Some(&after))?` compares two permitted
versions of one row. Use `None` for an absent version on insert or delete.
A filter-only edit that preserves membership and the selected values gives
`None`. Losing membership gives `Some(Delta::Exited(..))`.
[Try the observatory exercise](SCENARIOS.md#can-you-predict-the-observatorys-answers)
or [build a console](wiki/Build-a-query-language.md).

## Defining a rule and asking for index advice

The `policy` feature enables rule collections, and `linqr-store`'s `sql` feature generates index suggestions to review against your workload:

<!-- example: policy_and_indexes -->
```rust
use linqr::prelude::*;
use linqr_store::sql::IndexDialect;

#[derive(Queryable)]
struct Ticket { id: u64, points: i64 }

#[rules]
impl Ticket {
    /// Estimates cannot be negative.
    #[must("ESTIMATE")]
    fn estimated(&self) -> bool { self.points >= 0 }
}

let policy = Ticket::policy();
let estimated = policy.rule("ESTIMATE").expect("declared above");
let plan = estimated.order_by(|t| t.id);
let advice = IndexDialect::Postgres.advise_indexes([&plan]);
```
