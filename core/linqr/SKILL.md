---
name: linqr
description: >-
  Build, review or debug Rust applications using LinqR. Choose reusable queries,
  providers, live streams, platform snapshots, policies, tenant/column guards,
  and caller-facing query languages. Use when a task involves LinqR or its
  adapter crates.
metadata:
  linqr-version: "0.4.2"
---

# Build with LinqR

How many open tickets need an owner? Start with the tickets and ask for the count.

```rust
use linqr::prelude::*;

#[derive(Queryable)]
struct Ticket { id: i64, open: bool, assignee: Option<String> }

fn main() -> Result<(), EvalError> {
    let tickets = vec![Ticket { id: 41, open: true, assignee: None }];
    let waiting = tickets.query(|t| t.open && t.assignee.is_none()).count()?;
    assert_eq!(waiting, 1);
    Ok(())
}
```

For a collection, `cargo add linqr` includes `policy` and `guard` by
default. Keep storage names in the adapter. Open the playbook that
matches the task. CI runs the examples against `linqr 0.4.2`.

## Playbooks

| Task | Reference |
| --- | --- |
| Reuse a predicate, apply tenant row scopes, or run a policy audit | [Save a rule, plan or question](references/queries.md) |
| Move a query to a table, file, or another backend (`StorageError`, `.stream()`) | [Choose a provider and check execution](references/providers.md) |
| Query OS observations across machines with different units and capabilities | [Normalize platform data](references/platform.md) |
| Handle arrivals or route one event to several listeners with `router` | [Consume and route arrivals](references/arrivals.md) |
| Follow current state, refresh on signals, or detect additions, edits, and removals | [Choose a watch and reconcile snapshots](references/snapshots.md) |
| Compare rules or generate a counterexample with `verify` | [Test a rule change](references/rules.md) |
| Enforce column grants/veiling or expose a bounded CLI, JSON, or MCP query language | [Build a bounded query language](references/console.md) |

## Before you write code

- Check the resolved version and features with `cargo tree -p linqr`.
  Keep all LinqR dependencies on one source and release or Git revision.
  Use `cargo doc --no-deps` for the local API.
- Reusing a condition? Name it once with `let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());`
  and bind it with `waiting.on(&tickets)` or pass `waiting.test()` to
  `tickets.query(...)`, `tickets.every(...)`, or `Policy::must`.
  To repeat a count across sources, save `let count = waiting.count();`.
- Use `tickets.ask(&count)?` on a collection or `table.ask(&count).await?`
  on an async table. For several measures, use
  `waiting.aggregate(|t| (t.count(), t.points.sum()))`. Count rows and
  sum values. A grouped projection can also return `t.key()`.
  Keep closures pure and terminating. Capture can replay them. Use `q!`
  for branch-heavy expressions or explicit multi-row capture.
- Count arrivals with `feed.running().ask(&count)`. For a current total
  use `table.follow(signals).ask(&count)`. Follow keys when a swap matters.
  If the input could mean an event, an edit or a full snapshot, check
  the source contract first.
- Derive the permit from the authenticated session. Use the same
  `permit.answers(limits)` for tool discovery and input checks. A complete
  keyed read needs `AllOrError { max_rows }` and visible keys.
- Check IDs as well as counts on a small fixture and the target provider.
  Surface unsupported operations. Keep side effects in the consumer.

[Operator lookup](https://github.com/sylin-org/LinqR/blob/main/docs/QUICKSHEET.md) ·
[Compiler diagnostics](https://github.com/sylin-org/LinqR/blob/main/docs/DIAGNOSTICS.md) ·
[Query semantics](https://github.com/sylin-org/LinqR/blob/main/docs/QUERY.md) ·
[Worked examples](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md)
