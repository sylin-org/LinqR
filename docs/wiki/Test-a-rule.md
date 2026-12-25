# Test a new rule

[The LinqR tour](Home.md) · 5 of 6

The team wants to review every open ticket worth at least eight points, whoever owns it. Would anyone gain or lose a place in the queue?

Add these lines before `Ok(())` in [the first program](Run-the-example.md), using the original four tickets.

<!-- example: wiki_rules -->
```rust
let current = Ticket::rule(|t| t.open && t.assignee.is_none());
let proposed = Ticket::rule(|t| t.open && t.points >= 8);

let today = tickets.query(current.test()).count()?;
// result: 2

let tomorrow = tickets.query(proposed.test()).count()?;
// result: 2

println!("Current {today}, proposed {tomorrow}");
```

Both counts are 2. Check the IDs before approving the change.

## Computing the difference

<!-- example: wiki_difference -->
```rust
let entering = proposed.except(&current);
let leaving = current.except(&proposed);
```

`proposed.except(&current)` matches rows that satisfy `proposed` and fail `current`. Run both rules against the backlog.

<!-- example: wiki_ids -->
```rust
let added = tickets.query(entering.test()).select(|t| t.id).all()?;
// result: [42]

let removed = tickets.query(leaving.test()).select(|t| t.id).all()?;
// result: [41]

println!("Entering {added:?}, leaving {removed:?}");
```

Ticket 42 enters the queue, ticket 41 leaves, and ticket 43 stays. Ticket 44 is closed, so its 21 points do not bring it in.

If you change `>= 8` to `> 8`, ticket 42 drops out because it sits right on the boundary: nobody enters, while ticket 41 still leaves. Restore `>= 8` before continuing.

## Generating a witness without data

If the queue were empty, both ID lists would be empty too. For supported expressions the verifier can generate a ticket that would enter under the proposal.

## Asking for a counterexample

In the [ticket project](Run-the-example.md), enable verification with `cargo add linqr --features verify` and add this block after defining `entering` and `leaving`.

<!-- example: wiki_proof -->
```rust
let possible = entering.is_satisfiable();
if let Some(t) = possible.materialize()? {
    assert!(!current.matches(&t)? && proposed.matches(&t)?);
    println!("An assigned, open ticket worth {} points qualifies.", t.points);
}
```

Running `cargo run` prints a ticket admitted only by `proposed`, such as an open, assigned ticket worth 8 points. The assertion verifies the generated value against both rules.

## Interpreting `None` from `materialize`

Check `possible` before drawing a conclusion.

| Result | Meaning |
| --- | --- |
| `Satisfiable` | A ticket in the domain satisfies the proposal alone. |
| `Unsatisfiable` | No ticket in the modeled domain can satisfy the proposal alone. |
| `Unknown` | The verifier could not decide. |

Both `Unsatisfiable` and `Unknown` yield `None` from `materialize()`. Check `leaving.is_satisfiable()` for the opposite direction.

See [verification limits](../QUERY.md#bind-and-compare-rules), or continue to [Build a query language](Build-a-query-language.md).
