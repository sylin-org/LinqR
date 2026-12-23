# Jo picks up ticket 41

[The LinqR tour](Home.md) · 4 of 6

Two tickets arrived needing review. Jo takes the first one.
The arrivals counter still reads **2**. The queue should now show
**1**. Which update can your application send?

## You have the ticket before and after the edit

Add these lines before `Ok(())` in the [first program](Run-the-example.md).
The first ticket in the original vector is 41.

<!-- example: wiki_edit -->
```rust
let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());
let before = &tickets[0];
let after = Ticket { id: 41, open: true, assignee: Some("Jo".into()), points: 3 };

let change = waiting.classify(Some(before), Some(&after))?;
assert_eq!(change, Transition::Exited);
```

Ticket 41 is still open. It left the waiting queue because it now has an
owner. Reversing the edit would give `Transition::Entered`. For a creation,
pass `None` as the previous value. For a deletion, pass `None` as the new one.

## Several teams follow the same events

The review team follows unassigned tickets. Jo follows tickets assigned
to her. Register each filter once, then send the edit to both with one call.

Enable the router with `cargo add linqr --features router` and continue
in the same function.

<!-- example: wiki_router -->
```rust
let mut router = Router::new();
let queue = router.subscribe(waiting)?;
let jo = router.subscribe(Ticket::filter(|t| t.assignee == Some("Jo")))?;

let changes = router.route_cdc(Some(before), Some(&after))?;
assert!(matches!(changes[0], (id, Delta::Exited(_)) if id == queue));
assert!(matches!(changes[1], (id, Delta::Entered(_)) if id == jo));
```

The queue receives an exit. Jo receives an entry. Each pair in `changes`
contains the subscription ID (`queue` or `jo`) and the change for that
subscriber.

## You only know that something changed

If the database sends a signal without the old and new rows, ask it again.
In the [SQLite example](Follow-a-count.md), add `futures-util` with
`cargo add futures-util`. Insert this block after the cursor loop.
One signal stands in for a notification after the edit.

<!-- example: wiki_refresh -->
```rust
use futures_util::TryStreamExt;
use linqr_stream::WatchOnExt;

let signals = futures_util::stream::iter([()]);
let mut counts = table.watch_on(&reviews, signals);
assert_eq!(counts.try_next().await?, Some(2));

let mut edited = backlog();
edited[0].assignee = Some("Jo".into());
db.driver().replace_rows(&edited)?;
assert_eq!(counts.try_next().await?, Some(1));
```

The first answer is the current count. A signal after Jo's edit brings
it down to **1**. Equal consecutive answers are suppressed. If one ticket
leaves while another joins, the number can stay the same. To see which
IDs changed, [compare complete snapshots by key](../../examples/review_queue/src/main.rs).

[Next, change the rule and keep the data fixed →](Test-a-rule.md)
