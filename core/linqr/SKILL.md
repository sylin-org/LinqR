---
name: linqr
description: >-
  Build, review or debug Rust applications using LinqR. Choose reusable queries,
  providers, live streams, platform snapshots, policies, tenant/column guards,
  and caller-facing query languages. Use when a task involves LinqR or its
  adapter crates.
metadata:
  linqr-version: "0.2.0"
---

# Build with LinqR

These playbooks are CI-tested against `linqr 0.2.0`. Start with the answer the application needs, inspect the workspace's `Cargo.toml`, resolved LinqR version, and enabled features, then open the playbook that fits the input and answer (follow a second link only if the task needs it).

## Playbooks

| Task | Reference |
| --- | --- |
| Reuse a predicate, apply tenant row scopes, or run a policy audit | [Save a rule, plan or question](references/queries.md) |
| Move a query to a table, file, or another backend (`StorageError`, `.rows()`) | [Choose a provider and check execution](references/providers.md) |
| Query OS observations across machines with different units and capabilities | [Normalize platform data](references/platform.md) |
| React to each new item or let several handlers match one event | [Consume and route arrivals](references/arrivals.md) |
| Follow current state, refresh on signals, or detect additions, edits, and removals | [Choose a watch and reconcile snapshots](references/snapshots.md) |
| Compare rules, validate rows, or materialize a counterexample witness | [Test a rule change](references/rules.md) |
| Enforce column grants/veiling or expose a bounded CLI, JSON, or MCP query language | [Build a bounded query language](references/console.md) |

## Start small

For a single collection, `cargo add linqr` is enough. Derive `Queryable`
on the application's row type. Keep storage names in the adapter.
Default features include `policy` and `guard`. Add `router` for standing
queries or `verify` to reason about a rule without data.

```rust
use linqr::prelude::*;

#[derive(Queryable)]
struct Ticket { id: i64, open: bool, assignee: Option<String> }

fn main() -> Result<(), EvalError> {
    let tickets = vec![Ticket { id: 41, open: true, assignee: None }];
    let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
    let count = waiting.on(&tickets).count()?;
    assert_eq!(count, 1);
    Ok(())
}
```

## Before implementing

- Keep all LinqR crates on one release and source. For Git dependencies,
  use the same URL and revision. Verify APIs against the resolved local crate
  (`cargo tree -p linqr` or `cargo doc --no-deps`), especially before 1.0 or
  in offline environments. Enable only the features the task needs.
- Keep query closures pure and terminating. LinqR can run a proxy closure
  several times during capture. Use `q!` for branch-heavy expressions or
  explicit multi-row capture. Run side effects in the consumer.
- Decide what an item means. A new event, an edit and a complete list of
  current rows call for different handling. Ask if this changes the answer
  and the source contract is unclear.
- Use `?` directly on synchronous answers and `.await?` for asynchronous answers. Choose `.all()` to materialize the selection.
  For an open stream, drive `.rows()` or read changes incrementally.
- Test the answer on a small fixture and the intended provider. Check
  membership as well as counts. If a stage is refused, surface the error
  or agree on a different execution strategy with the caller.

[Operator lookup](https://github.com/sylin-org/LinqR/blob/main/docs/QUICKSHEET.md) ·
[Compiler diagnostics](https://github.com/sylin-org/LinqR/blob/main/docs/DIAGNOSTICS.md) ·
[Query semantics](https://github.com/sylin-org/LinqR/blob/main/docs/QUERY.md) ·
[Worked examples](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md)
