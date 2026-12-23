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

## Following a versioned change log

If the database supplies an ordered log, install the complete waiting queue at a known revision. For each following revision, give `KeyedCdcState` the changes affecting this queue. It remembers the values that listeners saw, so an exit needs only the old key.

Add `linqr-stream` with `cargo add linqr-stream`. Continue the ticket example using ticket IDs as keys and points as the visible values. The queue contains 41 and 43 at revision 10. Jo takes 41 at revision 11.

<!-- example: wiki_queue_cdc -->
```rust
use linqr_stream::{CompleteSnapshot, KeyedCdcOp, KeyedCdcOutcome, KeyedCdcState, KeyedChange};

let mut state = KeyedCdcState::new(64);
let baseline = CompleteSnapshot::with_revision(vec![(41_i64, 3), (43, 13)], 10);
let mut visible = std::collections::BTreeMap::new();
state.reset_baseline(baseline)?.apply(&mut visible);

let KeyedCdcOutcome::Batch(batch) =
    state.apply_cdc_batch(11, [KeyedCdcOp::Exited(before.id)])?
else {
    panic!("expected ticket 41 to leave");
};
assert_eq!(batch, KeyedChange::Batch(vec![Delta::Exited((41, 3))]));
batch.apply(&mut visible);
assert_eq!(visible.into_keys().collect::<Vec<_>>(), [43]);
```

Submit an empty batch when a revision contains no relevant changes. If revision 13 arrives before 12, `HistoryLost` tells you to read a fresh complete queue and install it with `reset_baseline`. Replace the listener's old view with that baseline. Never treat a failed read as an empty queue. A change of permissions also requires a fresh authorized baseline.

If the source also supplies complete reads, [`apply_snapshot`](../../adapters/linqr-stream/README.md#continuing-a-change-log-with-a-complete-answer) lets you refresh the queue without sending a second baseline. For example, a complete answer at 15 can follow revision 11. Send its visible changes, then resume the log at 16. Use this only when the listener needs the current queue and can skip intermediate events.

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
