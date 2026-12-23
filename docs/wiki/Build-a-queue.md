# Which ticket comes first?

[The LinqR tour](Home.md) · 2 of 6

The team wants to pick up the biggest unassigned ticket first.
In [your ticket project](Run-the-example.md), add these lines before
`Ok(())` in `main`. Each lesson starts with the original four tickets.

<!-- example: wiki_first -->
```rust
let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());
let first = tickets.apply(&waiting).order_by(|t| t.points.desc()).take(1).run()?;
println!("Next ticket: {}", first[0].id);
```

Ticket **43** has 13 points. Ticket 41 has only three.

## Save an ordering

The team also wants to rank tickets that already have owners. Save the
ordering separately so you can use it on either list.

<!-- example: wiki_rank -->
```rust
let ranked = Ticket::plan().order_by(|t| (t.points.desc(), t.id));
```

The plan puts the biggest estimates first and uses the ID to break ties.
It holds no tickets. You can apply it to any queue of this type.

## Predict the IDs

You have room for two reviews. Do you want the open tickets among the
two biggest, or the two biggest open tickets?

<!-- example: wiki_windows -->
```rust
let biggest = tickets.apply(&ranked).take(2);
let open_in_top_two = biggest.query(|t| t.open).select(|t| t.id).run()?;

let open = tickets.apply(&ranked).query(|t| t.open);
let top_two_open = open.take(2).select(|t| t.id).run()?;
println!("{open_in_top_two:?} versus {top_two_open:?}");
```

| Operation | Take two, then filter | Filter, then take two |
| --- | --- | --- |
| Ranked IDs | 44, 43, 42, 41 | 44, 43, 42, 41 |
| First operation | 44, 43 | 43, 42, 41 |
| Second operation | **43** | **43, 42** |

Ticket 44 has the biggest estimate and is closed. It uses one of the two
places only in the first query. LinqR preserves the order you write, even
when a database has a faster way to answer a slightly different question.

## How much work is that?

<!-- example: wiki_workload -->
```rust
let next_two = tickets.apply(&ranked).query(|t| t.open).take(2);
let (jobs, points) = next_two.summarize(|g| (g.count(), g.sum(|t| t.points))).run()?;
println!("{jobs} tickets, {points} points");
```

The two tickets add up to **21 points**. `summarize` returns both numbers
in one result. For a longer queue, [pull pages on demand](../SCENARIOS.md#8-pull-the-next-page-when-the-caller-asks)
or [group tickets by owner](../SCENARIOS.md#5-how-is-open-work-split-between-owners).

[Next, move the count to a database →](Follow-a-count.md)
