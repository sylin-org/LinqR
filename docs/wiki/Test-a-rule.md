# Test a new rule

[The LinqR tour](Home.md) · 5 of 6

Back on the original four tickets (before Jo took ticket 41), suppose the team proposes reviewing every open ticket worth at least 8 points, regardless of who owns it.

Add these lines before `Ok(())` in [the first program](Run-the-example.md):

<!-- example: wiki_rules -->
```rust
let current = Ticket::rule(|t| t.open && t.assignee.is_none());
let proposed = Ticket::rule(|t| t.open && t.points >= 8);

let today = current.on(&tickets).count()?;
// result: 2

let tomorrow = proposed.on(&tickets).count()?;
// result: 2

println!("Current {today}, proposed {tomorrow}");
```

Both counts are 2 even though the rules select different tickets.

## Computing the difference

<!-- example: wiki_difference -->
```rust
let entering = proposed.except(&current);
let leaving = current.except(&proposed);
```

`proposed.except(&current)` matches rows that satisfy `proposed` and fail `current`. Both values are rules that you can run against the backlog:

<!-- example: wiki_ids -->
```rust
let added = entering.on(&tickets).select(|t| t.id).all()?;
// result: [42]

let removed = leaving.on(&tickets).select(|t| t.id).all()?;
// result: [41]

println!("Entering {added:?}, leaving {removed:?}");
```

Ticket 42 enters the queue, ticket 41 leaves, and ticket 43 stays. Ticket 44 is closed, so its 21 points do not bring it in.

If you change `>= 8` to `> 8`, ticket 42 drops out because it sits right on the boundary: nobody enters, while ticket 41 still leaves. Restore `>= 8` before continuing.

## Generating a witness without data

Diffing two rules against an empty table tells you nothing about future rows. For supported expressions, LinqR's verifier can synthesize a ticket that satisfies one rule and not the other without needing sample data.

## Asking for a counterexample

In the [ticket project](Run-the-example.md), enable verification with `cargo add linqr --features verify` and add this block right after defining `current` and `proposed`:

<!-- example: wiki_proof -->
```rust
let change = current.compare(&proposed);
if let Some(t) = change.added.materialize()? {
    assert!(!current.matches(&t)? && proposed.matches(&t)?);
    println!("An assigned, open ticket worth {} points qualifies.", t.points);
}
```

Running `cargo run` prints a ticket admitted only by `proposed`, such as an open, assigned ticket worth 8 points. The assertion verifies the generated value against both rules.

## Interpreting `None` from `materialize`

Check `change.added` before assuming two rules are equivalent:

| Result | Meaning |
| --- | --- |
| `Satisfiable` | A ticket in the domain satisfies the proposal alone. |
| `Unsatisfiable` | No ticket in the modeled domain can satisfy the proposal alone. |
| `Unknown` | The verifier could not decide. |

Both `Unsatisfiable` and `Unknown` yield `None` from `materialize()`. Check `change.removed` for the opposite direction.

See [verification limits](../QUERY.md#bind-and-compare-rules), or continue to [Build a query language](Build-a-query-language.md).
