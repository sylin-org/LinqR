# LinqR

**A native query engine for Rust.** Write a question about your data, run it on a
collection, ask a database, or follow the answer as new rows arrive.

[Try it in Rust](Run-the-example.md) · [Choose a source](../PROVIDERS.md) · [Look up an operator](../QUICKSHEET.md)

## The count is still two. Who moved?

Your team is changing how it decides which tickets need review. The dashboard
says two tickets qualify today. With the new rule, it still says two.

**Would you tell the team that nothing changed?**

Today, reviewers pick up open tickets that nobody owns. Given a `Vec<Ticket>`,
you can ask how many in one line.

<!-- example: wiki_count -->
```rust
let count = tickets.query(|t| t.open && t.assignee.is_none()).count().run()?;
```

The answer is **2**. The closure describes which tickets qualify, `count()`
says what you want back, and `run()` asks the vector for the answer.

| Ticket | Open | Assignee | Points |
| ---: | :---: | --- | ---: |
| 41 | Yes | — | 3 |
| 42 | Yes | Jo | 8 |
| 43 | Yes | — | 13 |
| 44 | No | — | 21 |

The proposal is to review every open ticket worth at least eight points,
whoever owns it. Pick the two tickets you would send for review.

## Ask what changed

Give each rule a name.

<!-- example: wiki_rules -->
```rust
let current = Ticket::filter(|t| t.open && t.assignee.is_none());
let proposed = Ticket::filter(|t| t.open && t.points >= 8);
```

Now you can ask a question about the rules themselves.

<!-- example: wiki_difference -->
```rust
let entering = proposed.except(&current);
let leaving = current.except(&proposed);
```

Read `proposed.except(&current)` as “qualifies under the proposal and doesn't
qualify today.” You have two new filters. Neither has read a ticket yet.

<!-- example: wiki_ids -->
```rust
let added = tickets.apply(&entering).select(|t| t.id).all().run()?;
let removed = tickets.apply(&leaving).select(|t| t.id).all().run()?;
```

**Ticket 42 enters. Ticket 41 leaves.** Ticket 43 stays. Ticket 44 is
closed, so even 21 points won't put it in the queue.

You can use those filters tomorrow on a larger backlog, on a different
queue or [against a database](Follow-a-count.md).

## Where to go next

- [Run the example](Run-the-example.md) and change one character in the rule.
- [Check a rule without test data](Test-a-rule.md) and generate a ticket that distinguishes two rules.
- [Build a review queue](Build-a-queue.md) and see why the order of two calls matters.
- [Follow the count](Follow-a-count.md) in memory, in SQLite and on a feed.
- [Inspect a query](Inspect-a-query.md) and see what happens when evaluation fails.

**LinqR:Prelude** covers every release before 1.0. The examples use
[revision 9c9e2b5](https://github.com/sylin-org/LinqR/tree/9c9e2b5bf0c9e6cdb6e8bc52c3cbf8571db9a4b3).
[Pin the engine and its adapters together](../COMPATIBILITY.md#upgrading).
