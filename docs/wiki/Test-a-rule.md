# The count is still two. Who moved?

[The LinqR tour](Home.md) · 5 of 6

Return to the original four tickets, before Jo picked up ticket 41.
The team proposes reviewing every open ticket worth at least eight
points, whoever owns it.

Add these lines before `Ok(())` in [the first program](Run-the-example.md).

<!-- example: wiki_rules -->
```rust
let current = Ticket::filter(|t| t.open && t.assignee.is_none());
let proposed = Ticket::filter(|t| t.open && t.points >= 8);

let today = tickets.apply(&current).count().run()?;
// result: 2

let tomorrow = tickets.apply(&proposed).count().run()?;
// result: 2

println!("Current {today}, proposed {tomorrow}");
```

Both counts are **2**. Would you tell the team nothing changed?

## Ask what changed

<!-- example: wiki_difference -->
```rust
let entering = proposed.except(&current);
let leaving = current.except(&proposed);
```

`proposed.except(&current)` means “qualifies under the proposal and
doesn't qualify today.” Both results are filters. Apply them to the backlog.

<!-- example: wiki_ids -->
```rust
let added = tickets.apply(&entering).select(|t| t.id).run()?;
// result: [42]

let removed = tickets.apply(&leaving).select(|t| t.id).run()?;
// result: [41]

println!("Entering {added:?}, leaving {removed:?}");
```

**Ticket 42 enters. Ticket 41 leaves.** Ticket 43 stays. Ticket 44 is
closed, so even 21 points won't put it in the queue.

Try changing `>= 8` to `> 8`. Ticket 42 sits exactly on the boundary.
Now nobody enters and ticket 41 still leaves. Restore `>= 8` before continuing.

## What if the queue is empty?

The difference between two empty lists tells you little about tomorrow.
For supported expressions, LinqR can construct a ticket that distinguishes
the rules even when you have no data.

## Ask for a counterexample

In the [ticket project](Run-the-example.md), run `cargo add linqr --features verify`.
Insert this block just after the definitions of `current` and `proposed`.

<!-- example: wiki_proof -->
```rust
let change = current.compare(&proposed);
if let Some(t) = change.added.materialize()? {
    assert!(!current.matches(&t)? && proposed.matches(&t)?);
    println!("An assigned, open ticket worth {} points qualifies.", t.points);
}
```

Run `cargo run`. LinqR prints a ticket that only the proposed rule admits,
such as an **open, assigned ticket worth 8 points**. The assertion tests the generated ticket against
both original filters. Any ticket passing that assertion establishes that
the two rules can disagree.

## What if there is no example?

Check `change.added` before drawing a conclusion.

| Result | What you know |
| --- | --- |
| `Satisfiable` | A possible ticket qualifies under the proposal alone. |
| `Unsatisfiable` | No ticket in the modeled domain can qualify under the proposal alone. |
| `Unknown` | The verifier couldn't decide. |

The last two cases can both yield `None` from `materialize`. Check
`change.removed` for the other direction.

[Read about verification limits](../QUERY.md#bind-and-compare-filters) or
[let the support team write its own queries →](Build-a-query-language.md)
