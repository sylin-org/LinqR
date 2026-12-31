# Use one rule for a dashboard, a list and an audit

Use when an application asks several questions over the same rows. Start with `linqr` and its default features, and attach tenant restrictions at the source so every query inherits them.

## Choose what to save

| If the caller changes... | Save | Bind |
| --- | --- | --- |
| The source of a saved rule | `let waiting = Ticket::rule(...);` | `waiting.on(source)` or `source.query(waiting.test())` after another stage |
| The source of an ordered or projected list | `Ticket::rule(...)` followed by stages | `plan.on(source)` |
| The source of a total or summary | A terminal on a detached rule or plan | `source.ask(&question)` |
| A reusable value calculation | `let total = OrderItem::value(\|i\| i.price * i.qty);` | `items.select(&total)` or `items.sum(&total)` |

For a one-off list, `tickets.query(|t| t.open).all()?` suffices. Save
the definition when another caller needs it. A saved question holds
no results. Each execution reads the source again.

## How to keep the tenant boundary intact

The fourth ticket would be first by points. The caller should never see
it. The scope applies before sorting, paging or combining predicates.

```rust
use linqr::prelude::*;

#[derive(Queryable, Clone, Copy, Debug, PartialEq)]
enum Priority { Low, High, Critical }

#[derive(Queryable, Debug, PartialEq)]
struct Ticket {
    id: u64,
    tenant_id: u64,
    open: bool,
    assignee: Option<String>,
    points: i64,
    priority: Priority,
}

#[derive(Projection, Debug, PartialEq)]
struct Summary {
    id: u64,
    points: i64,
}

#[rules]
impl Ticket {
    #[must("POINTS")]
    fn non_negative(&self) -> bool { self.points >= 0 }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let tickets = vec![
        Ticket { id: 1, tenant_id: 42, open: true, assignee: None, points: 3, priority: Priority::Low },
        Ticket { id: 2, tenant_id: 42, open: true, assignee: Some("Jo".into()), points: 8, priority: Priority::High },
        Ticket { id: 3, tenant_id: 42, open: true, assignee: None, points: 13, priority: Priority::Critical },
        Ticket { id: 4, tenant_id: 99, open: true, assignee: None, points: 21, priority: Priority::Critical },
    ];

    // Name reusable predicates and combine them with &, |, !, or .except(..).
    let open = Ticket::rule(|t| t.open);
    let unassigned = open.and(|t| t.assignee.is_none());
    let urgent = open.and(|t| t.priority >= Priority::High);
    let newly_included = urgent.except(&unassigned);

    // Borrow a rule wherever a predicate is expected.
    assert!(tickets.every(open.test())?);
    let workload = open.aggregate(|t| (t.count(), t.points.sum()));

    // Apply the tenant scope before any caller stages.
    let tenant_rule = Ticket::rule(|t| t.tenant_id == 42);
    let tenant = tickets.under(&tenant_rule);
    assert_eq!(tenant.ask(&workload)?, (3, 24));

    let summaries = tenant.query(unassigned.test())
        .order_by(|t| t.points.desc())
        .select(|t| Summary(t.id, t.points)).all()?;
    assert_eq!(summaries, vec![Summary { id: 3, points: 13 }, Summary { id: 1, points: 3 }]);

    // q! captures multi-branch expressions and struct literals in one AST pass.
    let added = tenant.query(newly_included.test())
        .select(q!(|t| Summary {
            id: t.id,
            points: if t.priority == Priority::Critical { t.points * 2 } else { t.points },
        })).all()?;
    assert_eq!(added, vec![Summary { id: 2, points: 8 }]);

    assert!(tickets[0].non_negative());
    let policy = Ticket::declared_policy()?;
    let points = policy.rule("POINTS").expect("declared above");
    assert!(!tenant.query(points.failing().test()).exists()?);
    assert!(tenant.audit(&policy)?.is_empty());
    Ok(())
}
```

## What to verify

- Exercise a caller predicate that matches everything. The out-of-scope
  row must stay out even after `or`. Use [a permit](console.md) when
  access to columns must also be restricted.
- An ordinary row needs only `Queryable`. The extra derives above
  support assertions and enum use. A named `Projection` generates a
  constructor like `Summary(t.id, t.points)`. Inside `q!`, a struct literal
  also works.
- A non-nullable `id` supplies the key for `find(key)`. Mark custom or
  composite key fields with `#[linqr(key)]`, and non-persisted runtime fields
  with `#[linqr(skip)]` or `#[linqr(ignore)]`. Both keep the field on a
  moved row and use `Default` when decoding from columns. To choose a
  different initial value, use `#[linqr(ignore, default = "expr")]`.
  Enable `uuid`, `chrono`, `time`, `jiff` or `rust_decimal` when using those
  column types.
- Check stage order with a closed ticket at the front. `take(2).query(...)`
  can yield fewer than two open tickets. `query(...).take(2)` fills the page
  if enough qualify. Add an ID tiebreaker when ordering affects membership.
  For per-group Top-K, use `group_by(..).top(n, key)` / `.bottom(n, key)` or
  `group_by(..).order_by(..).skip(..).take(..)`.
- Unprojected rows from a borrowed vector or slice are references. Use
  `into_source()` for owned items. Reusable `scoped` / `under` handles
  auto-borrow across repeated queries (`tenant.query(..)`, `tenant.ask(..)`),
  and `under` accepts borrowed or owned rules and permits.
- `first()` gives the first match if present. `exactly(1)` asks whether
  exactly one row qualifies. `None == None` is true; ordered comparisons
  with either operand missing are false. `Option` columns support
  `is_some_and`, `is_none_or`, `unwrap_or`, `unwrap_or_default`, `map`, and
  `and_then` (and `Option<NestedStruct>` supports `is_some_and`/`is_none_or`).
  Enum ordering follows declaration order even when canonical symbols use
  `#[linqr(rename_all = "snake_case")]`.

For differences between filters and counterexamples, use [rule changes](rules.md).
