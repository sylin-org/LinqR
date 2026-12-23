# The LinqR tour

**LinqR makes Rust domains queryable across sources, interfaces and time.**

Start with four support tickets and a dashboard that needs one number.
**How many open tickets are waiting for an owner?**

<!-- example: wiki_count -->
```rust
let count = tickets.query(|t| t.open && t.assignee.is_none()).count().run()?;
// result: 2
```

| Ticket | Open | Assignee | Points |
| ---: | :---: | --- | ---: |
| 41 | Yes | — | 3 |
| 42 | Yes | Jo | 8 |
| 43 | Yes | — | 13 |
| 44 | No | — | 21 |

Tickets **41 and 43** need owners. You’ll ask the same question of
a database, see what happens when Jo picks up ticket 41 and give
the team a console where they can follow the queue themselves.

1. [Run your first query](Run-the-example.md). Use one filter for the dashboard, the queue and a handoff check.
2. [Build a queue](Build-a-queue.md). Choose the next ticket and see why the order of two calls matters.
3. [Follow the count](Follow-a-count.md). Ask SQLite, read one row at a time, then switch to a stream.
4. [Watch the queue](Watch-a-queue.md). Jo picks up a ticket. Who needs to know?
5. [Test a new rule](Test-a-rule.md). The count stays at two, but the people doing the work see a different list.
6. [Build a query language](Build-a-query-language.md). Let the team ask for a count and add a `watch` command.

For a closer look at execution, [inspect a query](Inspect-a-query.md).
Working with a coding assistant? [Teach your agent LinqR](../AGENT-SKILL.md).
If you already have a problem in mind, [browse the recipes](../SCENARIOS.md)
or [look up an operator](../QUICKSHEET.md).
