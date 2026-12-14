# Could anyone qualify under the new rule alone?

[Home](Home.md) · [Run the example](Run-the-example.md) · **Check a rule** · [Build a queue](Build-a-queue.md) · [Follow the count](Follow-a-count.md) · [Inspect a query](Inspect-a-query.md)

Suppose the queue is empty. Running `proposed.except(&current)` over it
finds nobody. Would that still be true tomorrow?

For supported expressions, LinqR can construct a ticket that distinguishes
two rules. You can do this before connecting a database or writing a fixture.

## Ask for a counterexample

In the [ticket project](Run-the-example.md), add `features = ["verify"]` inside
the braces of the `linqr` dependency, after the revision and a comma.
Insert this block just after the definitions of `current` and `proposed`.

<!-- example: wiki_proof -->
```rust
let change = current.compare(&proposed);
if let Some(t) = change.added.materialize()? {
    assert!(!current.matches(&t)? && proposed.matches(&t)?);
    println!("An assigned, open ticket worth {} points qualifies.", t.points);
}
```

Run `cargo run`. On the example revision, LinqR found an **open, assigned
ticket worth 8 points**. The assertion tests the generated ticket against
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

Use `compare` to reason about possible rows. Run [the difference](Home.md#ask-what-changed)
on your own tickets to find the actual impact.

**Next:** [Build a queue](Build-a-queue.md) · Reference: [Verification semantics](../QUERY.md#bind-and-compare-filters)
