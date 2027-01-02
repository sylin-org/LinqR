# LinqR quicksheet

[First query](wiki/Run-the-example.md) · [Pick rows](#build-a-query) · [Choose an answer](#execute-a-terminal) · [Follow changes](#follow-changes) · [Check access](#control-access) · [Accept commands](#accept-external-questions) · [Recipes](SCENARIOS.md)

Import `linqr::prelude::*` and derive `Queryable` on your row type.
For one read, `tickets.query(|t| t.open).count()?` counts every open ticket.
To reuse a question, save it before choosing a source.

## Reuse a rule

<!-- example: quick_ask -->
```rust
let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
let now = waiting.on(&tickets).count()?;
```

On the [four tickets](wiki/Home.md), `now` is `2`. An empty string still
counts as an assignee. Only `None` means unassigned.

Bind `waiting` at the start of a query with `waiting.on(&tickets)`. Pass
`waiting.test()` anywhere a predicate closure is expected, such as after
`take`, `under`, or inside `every` / `Policy::must`.

| I need to | Write |
| --- | --- |
| Check one ticket | `waiting.matches(&ticket)?` |
| List matching IDs | `waiting.on(&tickets).select(\|t\| t.id).all()?` |
| Test every row | `tickets.every(waiting.test())?` |
| Get a count and a sum | `waiting.on(&tickets).aggregate(\|t\| (t.count(), t.points.sum()))?` |
| Reuse those totals under a grant | `let totals = waiting.aggregate(\|t\| (t.count(), t.points.sum()));` then `tickets.under(&permit).ask(&totals)?` |
| Count and sum projected numbers | `waiting.select(\|t\| t.points).aggregate(\|n\| (n.count(), n.sum()))` |
| Count and sum per owner | `tickets.query(\|t\| t.open).group_by(\|t\| t.assignee).select(\|t\| (t.key(), t.count(), t.points.sum())).all()?` |
| Find newly eligible rows | `let added = proposed.except(&waiting);` then `added.on(&tickets).all()?` |
| Generate a possible new match (`verify`) | `let possible = added.is_satisfiable();` then `possible.materialize()?`. `Unknown` and `Unsatisfiable` both give `None`. |
| Ask [a database](PROVIDERS.md#try-the-ticket-queries) | `waiting.on(&table).count().await?` |
| Use a saved rule after another stage | `tickets.take(2).query(waiting.test()).count()?` |

## Follow changes

Save `let count = waiting.count();` to follow the same count across sources.
Import `linqr_stream::{Follow, Track}` for signals and keyed changes.
To hand a watch to a caller, return the stream. The first poll reads the
table. Collecting the stream waits for every signal, which can take forever.

| What the source gives you | What you want | Write |
| --- | --- | --- |
| [Arrivals](wiki/Follow-a-count.md) | Running count, including repeated deliveries | `feed.running().ask(&count)` |
| [Refresh signals](wiki/Watch-a-queue.md) | Initial count and each different total | `table.follow(signals).ask(&count)` |
| Refresh signals | Which tickets changed, even if the total stayed equal | `waiting.on(table.follow(signals)).changes(64)?` |
| Old and new row | What changed in the whole matching row | `Delta::matching(&waiting, Some(&before), Some(&after))?` |
| Old and new row | What a caller can see in a keyed selection | `selection.change(Some(&before), Some(&after))?` |

## Build a query

Read each row independently. `open` stands for `tickets.query(|t| t.open)`.

| Operator | What it does | Example |
| --- | --- | --- |
| `query` | Pass an inline closure, `q!` or `waiting.test()`. Compare optional columns with `Some(...)`, chain `is_some_and`/`is_none_or`/`map`/`and_then`/`unwrap_or_default`, and check list membership with `is_in(&values)`. | `tickets.query(\|t\| t.open && t.id.is_in(&ids))` |
| `and` / `or` | Require an additional condition or allow an alternative to a saved rule. | `waiting.and(\|t\| t.points >= 8)` |
| `then` / `on` | Compose two detached plans or bind a plan to a source. | `let work = backlog.then(&ranked);` then `work.on(&tickets)` |
| `contains_at_least` | Require a minimum number of matching search terms. | `tickets.query(\|t\| t.title.contains_at_least(terms, 2))` |
| `l2_distance` / `cosine_distance` / `inner_product` | Compute exact `f64` similarity or distance on `Vector<N>` columns for pre-filtered Top-K ranking. | `docs.query(\|d\| d.tenant_id == 1).order_by(\|d\| (d.embedding.l2_distance(q), d.id)).take(5)` |
| `contains` / `len` / `is_empty` / `any` / `all` | Query homogeneous `Vec<T>` array columns (for any `ArrayElem` `T`, keeping `Vec<u8>` as `Bytes`) and `Option<Vec<T>>`. | `tickets.query(\|t\| t.tags.contains("rust") && t.scores.all(\|s\| s > 0))` |
| `unless` | Exclude rows that satisfy a predicate. | `open.unless(\|t\| t.points == 0)` |
| `when` / `when_some` | Conditionally add a filter when a flag is true or an `Option` is `Some`. | `tickets.when_some(min, \|t, m\| t.points >= m)` |
| `order_by` | Sort stably. Ascending is the default. A second `order_by` becomes primary. Use a tuple to keep the first key primary. | `open.order_by(\|t\| (t.points.desc(), t.id))` |
| `skip` / `take` | Accept a count or `Option<usize>` in stage order. `None` adds no window. `take(0)` selects no rows. | `open.skip(10).take(5)` |
| `select` | Project a field, tuple, computed value, or `#[derive(Projection)]` struct. | `open.select(\|t\| (t.id, t.points))` |
| `projection_origins` | Inspect [forwarded leaves and calculations](QUERY.md#project-and-reuse-rows) in output order. | `plan.projection_origins()` |
| `select_fields` | Import `linqr_wire::SelectFields` to present permitted paths as JSON. A trusted plan takes `&[FieldId]` for `ScalarRow` output. | `table.under(&permit).select_fields(&["id", "title"])?.all()?` |
| `distinct` | Deduplicate rows or projected values. | `open.select(\|t\| t.owner).distinct()` |
| `group_by` + `top` / `bottom` | Keep the highest or lowest `n` rows per partition (or `.order_by(..).skip(..).take(..)`). | `tickets.group_by(\|t\| t.owner).top(3, \|t\| (t.points, t.id))` |
| `window` / `window_by` | Row-preserving analytic windows (`row_number`, `rank`, `dense_rank`, `lag`, `lead`, `running_sum`/`count`/`min`/`max`/`avg`, `rows(start, end)`, `partition()`). | `txs.window_by(\|t\| t.acct).order_by(\|t\| (t.ts, t.id)).select(\|w\| (w.id, w.row_number(), w.running_sum(w.amount)))` |
## Keep units explicit across JSON

A transfer uses mebibytes and elapsed time. `#[linqr(transparent)]` gives
`MiB` the scalar representation of its inner `u64`. A `linqr::Duration`
holds signed microseconds. A wire filter accepts an integer in those units
or an ISO-8601 string. The answer presents the duration as a string.

<!-- example: quick_units -->
```rust
use linqr::prelude::*;
use linqr_codec::WireFormat;
use linqr_wire::{Questions, WireLimits, WireResponse};

#[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[linqr(transparent)]
struct MiB(u64);

#[derive(Queryable)]
struct Transfer {
    size: MiB,
    elapsed: linqr::Duration,
}

let transfers = vec![Transfer {
    size: MiB(32),
    elapsed: linqr::Duration::from_micros(1_500_000),
}];
let permit = Permit::from(Transfer::rule(|t| t.size >= MiB(1)));
let answers = permit.answers(WireLimits::default());
let find = |literal: &str| {
    let json = format!(r#"{{"filter":{{"field":"elapsed","op":"eq","value":{literal}}}}}"#);
    answers.json(json.as_str())
};
let elapsed_us = transfers[0].elapsed.micros();
assert_eq!(elapsed_us, 1_500_000);
let answer = transfers.ask(&find(&elapsed_us.to_string())?)?;
let WireResponse::Rows(rows) = &answer else { panic!("expected rows") };
assert_eq!(rows[0]["size"], 32);
assert_eq!(rows[0]["elapsed"], "PT1.500000S");

let mut bytes = Vec::new();
WireFormat::Json.write(&answer, &mut bytes)?;
let elapsed_json = rows[0]["elapsed"].to_string();
assert!(std::str::from_utf8(&bytes)?.contains(&elapsed_json));
assert_eq!(transfers.ask(&find(&elapsed_json)?)?, answer);
```

The Serde round trip above takes the returned JSON scalar, including its
quotes, back through the filter decoder. For a separate numeric JSON contract
such as `elapsed_us`, serialize `elapsed.micros()` as an `i64` and reconstruct
it with `linqr::Duration::from_micros`. A newtype that derives Serde can use
`#[serde(transparent)]` to preserve its inner number. The LinqR attribute
controls the column mapping independently.

## Control access

| Use | What it does | Example |
| --- | --- | --- |
| `scoped` / `under` | Seal a mandatory row rule ahead of caller stages, including on a join input. Accepts borrowed or owned rules. | `table.under(&tenant)` or `table.under(Ticket::rule(\|t\| t.tenant_id == id))` |
| `under` with a grant | Enforce a row scope and column checks. Accepts borrowed or owned permits (`guard.on(&ctx)`). | `table.under(&permit)` or `table.under(guard.on(&ctx))` |
| `under` on a question | Review a question without reading rows. The reviewed question retains the permit. | `let checked = question.under(&permit)?; tickets.ask(&checked)?` |

## Execute a terminal

A collection or synchronous store returns a `Result`. Materialize with an explicit
terminal or directly await an asynchronous bound query. `query.await?` and
`query.all().await?` collect the same rows. Detached rules, plans and questions
cannot be awaited. A terminal on an unbound rule or plan saves a question.

On a query with one stored source handle, `query.source()` borrows that handle.
`query.refine(choice)` lets a source implementing `Refine` apply a choice while
keeping existing grants, stages and observers.

Queries borrow tables, collections, and reusable `scoped`/`under` handles directly.

Use [`Lookup::try_new(keys, rows)`](QUERY.md#ordered-lookups) to put visible
rows in first-request order. `found.get(key)` borrows a match and
`found.missing_keys()` iterates the gaps. Import `linqr::lookup::Entry`
explicitly when naming the row type. `linqr::lookup::KeyRequest` lets a
host dispatch single keys and batches to separate callbacks.

| Terminal | What it returns | Example |
| --- | --- | --- |
| `all` | All surviving rows (`Vec<&T>` on borrowed slices, `Vec<T>` on database `Dataset`s and `Feed`). | `open.all()?` or `table.query(\|t\| t.open).all().await?` |
| `first` | First matching row as `Option`. Vectors, arrays and slices keep Rust’s `first`. | `open.order_by(\|t\| t.id).first()?` |
| `collect::<Dest>()` | Materialize into `Vec<T>`, `VecDeque<T>`, `HashSet`, `BTreeSet`, `HashMap<K, V>`, `BTreeMap<K, V>`, or `Groups`. | `open.collect::<Vec<Ticket>>()?` |
| `find(key)` | First output row whose key (`#[linqr(key)]`, single or composite tuple, or `id`) matches, or `None`. | `table.find(42).await?` or `table.find((tenant, id)).await?` |
| `exists()` | Does any row qualify? | `waiting.on(&tickets).exists()?` |
| `every(pred)` / `none(pred)` | Do all rows qualify? Do none qualify? Both return `true` on empty input. | `tickets.every(waiting.test())?` or `tickets.none(waiting.test())?` |
| `at_least(n)` / `exactly(n)` | Test whether at least `n` rows or exactly `n` rows survive. Earlier sorts and groups still run. | `open.at_least(2)?` |
| `count` | Surviving row count after filters and windows. | `open.take(3).count()?` |
| `top(n, key)` / `bottom(n, key)` | Highest or lowest `n` rows by `key`. | `table.top(5, \|t\| (t.points, t.id)).await?` |
| `sum` / `avg` / `min` / `max` | `sum` gives zero for no values. `min`, `max` and `avg` return `Option` even for required fields. | `open.sum(\|t\| t.points)?` |
| `aggregate` | Fold multiple measures in one pass or server query. On empty input `count` and `sum` give zero, `min`, `max` and `avg` give `None`. | `open.aggregate(\|t\| (t.count(), t.points.sum()))?` |
| `page(n)` | Stateless page in unique order, including implicit entity keys. Inspect `items`, `has_more` and `next`. | `ranked.page(20).run()?` or `ranked.page(20).await?` |
| `after(token)` / `number(i)` | Resume from a token or jump to a one-based page. Both use one extra row. | `ranked.page(20).after(previous.next).await?` |
| `page(n).with_total()` | Add `total: usize` for the full filtered population. Two reads on adapters. | `ranked.page(20).number(3).with_total().run()?` |
| `ask(&question)` | Run a saved question on a compatible source. | `table.ask(&workload).await?` |
| `into_source` / `retain_matching` | Move owned rows from `Vec`/`VecDeque` or filter collections in place. | `tickets.retain_matching(\|t\| t.open)?` |

On vectors whose elements implement `Ord`, call `LinqSource::max(&tickets, |t| t.points)` and `LinqSource::min(&tickets, |t| t.points)` to disambiguate from `Ord::max`/`min`.

## Read in batches and measure a run

| Operator | What it does | Example |
| --- | --- | --- |
| `stream()` | Start a lazy traversal. Request an exact selected total only when needed. | `let mut cursor = plan.on(&table).with_total().stream();` |
| `next` / `pull` | Read one item or up to `n`. [Resume after a timeout](QUERY.md#reading-rows-and-pages). | `while let Some(page) = cursor.pull(20).await? { process(page); }` |
| `chunks(n)` | Choose a positive batch size before reading. | `let mut pages = plan.on(&table).chunks(20)?;` |
| `for_each` / `try_for_each` | Handle rows and receive the completed `RunReport`. A fallible callback stops on its first error. | `query.for_each(async \|row\| show(row)).await?` or `query.try_for_each(save).await?` |
| `position` / `total` / `percent` | Read delivered count, exact output total (when known), and whole percentage synchronously. | `(cursor.position(), cursor.total(), cursor.percent())` |
| `Monitor::new()` | Build a reusable observer with `on_start`, `on_item`, `on_progress`, `on_percent`, `on_finish`, `on_error`, `on_cancel`. | `Monitor::new().on_percent(\|p\| show_percent(p))` |
| `observe(mon)` / `measure()` | Return the answer with a report. Use `observe` to attach callbacks too. | `let (rows, report) = open.measure().all()?;` |

## Join sources

| Use | What it does | Example |
| --- | --- | --- |
| `join` / `left_join` | Inner and left outer joins within one database, supporting equijoin, composite, and non-equijoin (theta) `on` predicates (`NullableRow<R>` on the right of `left_join`, multi-row `q!(\|a, b\| ..)` supported). | `orders.left_join(items.on(\|o, i\| o.id == i.order_id && i.qty > o.min_qty))` |
| `locally` | Join different sources under one input row budget. Each branch keeps its scope. | `let (o, t) = locally((&orders, &tiers), 500); o.join(t.on(\|o, t\| o.tier_id == t.id))` |
| `with` / `without` | Keep each parent once if the relationship holds / fails. Supports correlated `on` residuals and `at_least(n)`, `at_most(n)`, `exactly(n)`, `every(rule.test())`, `every_with(\|o, i\| ...)`, or `sum(value).{above, at_least, below, at_most}(n)`. | `orders.with(items.on(\|o, i\| o.id == i.order_id && i.price > o.limit))` |

## Compare rules and audit rows

| Use | What it does | Example |
| --- | --- | --- |
| `T::value` | Name a reusable value calculation for `select`, `sum`, or `aggregate`. | `let line_value = OrderItem::value(\|i\| i.price * i.qty);` |
| `T::rule` | Name a reusable condition. Bind with `waiting.on(source)` or lend `waiting.test()` to a predicate slot. | `let waiting = Ticket::rule(\|t\| t.open && t.assignee.is_none());` |
| `except(&other)` | Keep rows accepted by this filter and rejected by the other. | `let newly_eligible = after.except(&before).count();` |
| `Rule::matches`, `Delta::matching` | Evaluate a `Rule<T>` on one row or classify `(before, after)` into a `Delta`. | `Delta::matching(&active, Some(&old), Some(&new))?` |
| `#[rules]` with `#[must]` and `#[should]` | Use method names as codes or supply a code and optional description. Slice with `policy.only(severity)`. | `let policy = Ticket::declared_policy()?;` |
| `policy.rule(code)` | Borrow the condition that passes a named check. A missing code gives `None`. | `policy.rule("size").map(\|rule\| rule.failing())` |
| `passing` / `failing` | Select rows meeting all required checks or failing at least one. | `tickets.query(policy.failing().test()).count()?` |
| `validate` / `validate_batch` | Accept the original input or return it with violations or an evaluation error. | `policy.validate(ticket)?` |
| `triage` | Split a batch into accepted and rejected rows with rejection indices. | `policy.triage(&tickets)?` |
| `audit(&policy)` | Explain rows violating any rule (`Must` or `Warn`), pushed down to the source. Narrow with `policy.only(RuleSeverity::Must)`. | `tickets.audit(&policy)?` |
| `Rule` (`feature = "verify"`) | Check `is_satisfiable`, `implies`, `is_disjoint` or `equivalent`. Inspect the verdict before materializing an example. | `critical.implies(&urgent)` |
| `Router<T>` (`feature = "router"`) | Find matching subscriptions for an event or a change to a row. | `router.route(&event)`, `router.route_pair(before, after)` for membership or `router.route_cdc(before, after)` for whole-row changes |

## Check a database

| Use | What it does | Example |
| --- | --- | --- |
| `Dataset::locally` | Allow [bounded local completion](PROVIDERS.md#bounded-local-completion) on one relation. | `table.locally(100).query(waiting.test()).count().await?` |
| `verify` | Verify live SQLite or PostgreSQL table schema, nullability, unique keys, and `COLLATE "C"` (`SchemaDrift`). | `table.verify().await?` or `db.blocking().table::<Ticket>().verify()?` |
| `IndexDialect::advise_indexes` | Suggest indexes from logical plans with the `linqr-store` feature `sql`. | `IndexDialect::Postgres.advise_indexes([&plan])` |

## Accept external questions

Bind a console once per audience. Start each command with the entity name and put `where` before `select`.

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

Use `permit.compile(&request)?.matching_keys(&rows, &["id"], cap)?` for a
bounded join on visible keys. For ordered complete reads, chain
`.with_key_columns(&["id"]).allow_ordering()` after `answers(AllOrError { max_rows })`
and use `KeyedView::preserving_baseline_order(max_rows)` for the first display.

## Defining a rule and asking for index advice

Use `policy` to define the rule and the `sql` feature of `linqr-store` for index suggestions.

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

let policy = Ticket::declared_policy()?;
let estimated = policy.rule("ESTIMATE").expect("declared above");
let plan = estimated.order_by(|t| t.id);
let advice = IndexDialect::Postgres.advise_indexes([&plan]);
```
