# Watch the queue

[The LinqR tour](Home.md) · 4 of 6

Two unassigned tickets arrived, and Jo picks up ticket 41. The arrival counter still reads 2, while the live waiting queue is now 1. How you update listeners depends on what your source gives you when a row changes.

## When you have the row before and after an edit

Add these lines before `Ok(())` in the [first program](Run-the-example.md), where `tickets[0]` is ticket 41:

<!-- example: wiki_edit -->
```rust
let waiting = Ticket::filter(|t| t.open && t.assignee.is_none());
let before = &tickets[0];
let after = Ticket { id: 41, open: true, assignee: Some("Jo".into()), points: 3 };

let change = waiting.classify(Some(before), Some(&after))?;
assert_eq!(change, Transition::Exited);
```

Ticket 41 is still open, so it leaves the waiting queue because it gained an assignee. Reversing the edit returns `Transition::Entered`. Pass `None` as the first argument for an insert, or `None` as the second argument for a delete.

## Routing one edit to multiple subscribers

Suppose the review team tracks unassigned tickets and Jo tracks tickets assigned to her. `Router` evaluates one edit against all registered filters in a single call.

Enable the `router` feature with `cargo add linqr --features router` and continue in the same function:

<!-- example: wiki_router -->
```rust
let mut router = Router::new();
let queue = router.subscribe(waiting)?;
let jo = router.subscribe(Ticket::filter(|t| t.assignee == Some("Jo")))?;

let changes = router.route_cdc(Some(before), Some(&after))?;
assert!(matches!(changes[0], (id, Delta::Exited(_)) if id == queue));
assert!(matches!(changes[1], (id, Delta::Entered(_)) if id == jo));
```

Each entry in `changes` pairs a subscription ID (`queue` or `jo`) with its `Delta`: `queue` gets an exit and `jo` gets an entry.

## You only know that something changed

If a database only emits a change notification without the old and new rows, `watch_on` re-runs the query whenever a signal arrives. In the [SQLite example](Follow-a-count.md), add `futures-util` (`cargo add futures-util`) and insert this block after the cursor loop (here a one-item stream stands in for a database notification):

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

`watch_on` yields the initial count first, then re-queries after the signal and yields 1 (here `db.driver().replace_rows(&edited)` is a convenience helper on the in-memory SQLite fixture that stands in for an external `UPDATE`). Consecutive identical answers are suppressed, so if one ticket leaves while another joins, a count watch stays quiet. To track which specific IDs entered or left, use [`watch_keyed_on` / `watch_keyed_snapshots`](../../adapters/linqr-stream/README.md#tracking-mutable-state) or see the full [review queue example](../../examples/review_queue/src/main.rs).

Next: [Test a new rule](Test-a-rule.md)
