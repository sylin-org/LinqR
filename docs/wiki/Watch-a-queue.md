# Watch the queue

[The LinqR tour](Home.md) · Back to [Follow the count](Follow-a-count.md)

Jo takes ticket 41. The queue shrinks to one, but the arrival count
stays at two. What does your source tell you about the edit?

| Input | How to update the queue |
| --- | --- |
| Old and new rows | [Check the change](#when-you-have-the-row-before-and-after-an-edit) or [route it](#routing-one-edit-to-multiple-subscribers) |
| Ordered revisions | [Advance by key](#following-a-versioned-change-log) |
| A notification | [Read again](#you-only-know-that-something-changed) |

## When you have the row before and after an edit

Add these lines before `Ok(())` in the [first program](Run-the-example.md), where `tickets[0]` is ticket 41.

<!-- example: wiki_edit -->
```rust
let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
let before = &tickets[0];
let after = Ticket { id: 41, open: true, assignee: Some("Jo".into()), points: 3 };

let change = Delta::matching(&waiting, Some(before), Some(&after))?;
assert!(matches!(change, Some(Delta::Exited(_))));
```

Ticket 41 is still open, so it leaves the waiting queue because it gained an assignee. Reversing the edit returns `Some(Delta::Entered(_))`. Pass `None` for `before` on insert or for `after` on delete.

This compares every queryable field. If the caller can see only the ticket ID,
use `selection.change(Some(before), Some(&after))?` on their permitted
selection. Rebuilding the projection by hand can report an exit for a ticket
the caller could never see.

## Routing one edit to multiple subscribers

Suppose the review team tracks unassigned tickets and Jo tracks tickets assigned to her. `Router` evaluates one edit against all registered rules in a single call.

Enable the `router` feature with `cargo add linqr --features router` and continue in the same function.

<!-- example: wiki_router -->
```rust
let mut router = Router::new();
let queue = router.subscribe(waiting)?;
let jo = router.subscribe(Ticket::rule(|t| t.assignee == Some("Jo")))?;

let changes = router.route_cdc(Some(before), Some(&after))?;
assert!(matches!(changes[0], (id, Delta::Exited(_)) if id == queue));
assert!(matches!(changes[1], (id, Delta::Entered(_)) if id == jo));
```

Each entry pairs a subscription ID with its `Delta`. The queue gets an exit and Jo gets an entry.

Suppose the queue shows just IDs and points. Ask which sides matched, then compare only those fields. The router returns matches in registration order, so the queue comes first here.

<!-- example: wiki_visible_edit -->
```rust
let hits = router.route_pair(Some(before), Some(&after))?;
let (id, was, now) = hits[0];
assert_eq!(id, queue);
let visible = |t: &Ticket| (t.id, t.points);
let edit = Delta::between(was.map(visible), now.map(visible));
assert_eq!(edit, Some(Delta::Exited((41, 3))));
```

In a host with access controls, keep the matching source rows private. For each `(id, was, now)`, call that listener’s `selection.change(was, now)?` to apply its grant and projection. Both sides can match even when the visible answer stays the same.

## Following a versioned change log

If the database supplies an ordered log, install the complete waiting queue at a known revision. For each following revision, give `KeyedView` the changes affecting this queue. It remembers the values that listeners saw, so an exit needs only the old key.

Add `linqr-stream` with `cargo add linqr-stream`. Continue the ticket example using ticket IDs as keys and points as the visible values. The queue contains 41 and 43 at revision 10. Jo takes 41 at revision 11.

<!-- example: wiki_queue_cdc -->
```rust
use linqr_stream::{SnapshotIdentity, KeyedView, KeyedChange};

let mut state = KeyedView::new(64);
let identity = SnapshotIdentity::new(1, 1);
let baseline = identity.assert_complete(vec![(41_i64, 3), (43, 13)], Some(10));
let mut visible = std::collections::BTreeMap::new();
state.reset(baseline)?.apply(&mut visible);

let Some(batch) = state.advance(&identity, 11, edit)? else {
    panic!("expected ticket 41 to leave");
};
assert_eq!(batch, KeyedChange::Batch(vec![Delta::Exited((41, 3))]));
batch.apply(&mut visible);
assert_eq!(visible.into_keys().collect::<Vec<_>>(), [43]);
```

If the log supplies just the previous key, use `state.advance(&identity, 11, [linqr_stream::KeyedEdit::Exited(41)])?` in place of the full edit. For one edit in a revision, pass the [selection’s answer](../../examples/review_queue/examples/follow.rs) straight to `state.advance(&identity, rev, selection.change(before, after)?)?`. For several, collect all the visible edits for that listener first. If the listener has no edits for a known revision, call `state.unchanged(&identity, rev)?`.

If revision 13 arrives before 12, `HistoryLost` tells you to read a fresh complete queue. `state.refresh(snapshot)?` now returns a replacement baseline. Replace the listener's old view with that baseline. Never treat a failed read as an empty queue. A change of permissions also requires a fresh authorized baseline.

If the source also supplies complete reads, [`refresh`](../../adapters/linqr-stream/README.md#continuing-a-change-log-with-a-complete-answer) lets you refresh the queue without sending a second baseline. For example, a complete answer at 15 can follow revision 11. Send its visible changes, then resume the log at 16. Use this only when the listener needs the current queue and can skip intermediate events.

## You only know that something changed

When all you have is a notification, `follow` reads the table again.
In the [SQLite program](Follow-a-count.md), run `cargo add futures-util`
and insert this block after the cursor loop. One signal stands in for
a database notification.

<!-- example: wiki_refresh -->
```rust
use futures_util::TryStreamExt;
use linqr_stream::Follow;

let signals = futures_util::stream::iter([()]);
let mut counts = table.follow(signals).ask(&reviews);
assert_eq!(counts.try_next().await?, Some(2));

let mut edited = backlog();
edited[0].assignee = Some("Jo".into());
db.driver().replace_rows(&edited)?;
assert_eq!(counts.try_next().await?, Some(1));
```

The first poll gives `2`. After Jo takes 41, the next poll gives `1`.
Here `replace_rows` simulates an external update. If one ticket replaces
another between reads, the count stays quiet. To see the swap,
[track changes by key](../../adapters/linqr-stream/README.md#tracking-mutable-state)
or run the [review queue](../../examples/review_queue/src/main.rs).

Continue to [Test a new rule](Test-a-rule.md).
