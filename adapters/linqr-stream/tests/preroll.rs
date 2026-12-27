#![forbid(unsafe_code)]
use futures_util::{Stream, StreamExt, TryStreamExt, stream};
use linqr::{prelude::*, value::Timestamp};
use linqr_stream::{
    PreRoll, PreRollInput,
    PreRollPhase::{self, PostRoll, PreRoll as History, Trigger},
    PreRollTracker, TimeWindowError as Error, TimedInput, with_signal,
};
use std::{
    cell::Cell,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, Waker},
    time::Duration,
};

#[derive(Queryable, Debug)]
struct Entry {
    id: i64,
    #[linqr(ignore)]
    payload: Arc<[u8]>,
}

fn row(id: i64) -> Entry {
    Entry {
        id,
        payload: Arc::from([1, 2, 3]),
    }
}
fn t(at: i64) -> Timestamp {
    Timestamp::from_micros(at)
}
fn input(at: i64, id: i64) -> TimedInput<Entry> {
    TimedInput::arrival(t(at), row(id))
}
const D: Duration = Duration::from_micros(5);
fn tracker(cap: usize) -> PreRollTracker<Entry> {
    PreRollTracker::new(D, D, cap, Entry::rule(|e| e.id < 0)).unwrap()
}
fn episode(
    inputs: impl IntoIterator<Item = TimedInput<Entry>>,
    cap: usize,
) -> Vec<(u64, PreRollPhase, i64, i64)> {
    let mut state = tracker(cap);
    inputs
        .into_iter()
        .flat_map(|i| state.push(i).unwrap())
        .map(|e| (e.episode, e.phase, e.at.micros(), e.row.id))
        .collect()
}

#[test]
fn half_open_history_inclusive_deadline_retrigger_and_rearm() {
    assert_eq!(
        episode(
            [
                input(0, 1),
                input(1, 2),
                input(5, 3),
                input(5, -1),
                input(6, 4),
                input(10, -2),
                input(15, 5),
                input(16, 6),
                input(17, -3),
                input(23, 7),
            ],
            8
        ),
        [
            (1, History, 1, 2),
            (1, History, 5, 3),
            (1, Trigger, 5, -1),
            (1, PostRoll, 6, 4),
            (1, Trigger, 10, -2),
            (1, PostRoll, 15, 5),
            (2, History, 16, 6),
            (2, Trigger, 17, -3),
        ]
    );
}

#[test]
fn ring_evicts_oldest_even_when_all_times_are_equal() {
    assert_eq!(
        episode((0..100).map(|i| input(1, i)).chain([input(1, -1)]), 2),
        [
            (1, History, 1, 98),
            (1, History, 1, 99),
            (1, Trigger, 1, -1)
        ]
    );
    assert_eq!(
        episode([input(1, 0), input(2, -1), input(3, 1)], 0),
        [(1, Trigger, 2, -1), (1, PostRoll, 3, 1)]
    );
}

#[test]
fn independent_trigger_flushes_only_real_rows_and_ticks_expire_history() {
    let mut rec = PreRollTracker::external(D, D, 4).unwrap();
    let first = row(1);
    let released = Arc::downgrade(&first.payload);
    assert_eq!(rec.push_arrival(t(0), first).unwrap().count(), 0);
    assert_eq!(rec.push(input(4, 2)).unwrap().count(), 0);
    assert_eq!(rec.push(TimedInput::tick(t(5))).unwrap().count(), 0);
    assert!(released.upgrade().is_none());
    assert_eq!(
        rec.trigger_at(t(5))
            .unwrap()
            .map(|e| (e.phase, e.row.id))
            .collect::<Vec<_>>(),
        [(History, 2)]
    );
    assert_eq!(rec.trigger_at(t(10)).unwrap().count(), 0);
    let event = rec.push(input(14, 3)).unwrap().next().unwrap();
    assert_eq!((event.episode, event.phase), (1, PostRoll));
}

#[test]
fn rejected_inputs_leave_history_and_time_unchanged() {
    let mut rec = PreRollTracker::new(D, D, 2, Entry::rule(|e| 10 / e.id < 0)).unwrap();
    assert_eq!(rec.push(input(3, 1)).unwrap().count(), 0);
    assert!(matches!(rec.push(input(20, 0)), Err(Error::Feed(_))));
    for bad in [
        rec.trigger_at(t(2)),
        rec.push(input(2, 2)),
        rec.push(TimedInput::tick(t(2))),
    ] {
        assert_eq!(
            bad.err(),
            Some(Error::ClockRegression {
                previous: t(3),
                observed: t(2)
            })
        );
    }
    assert_eq!(
        rec.push(input(4, -1))
            .unwrap()
            .map(|e| e.row.id)
            .collect::<Vec<_>>(),
        [1, -1]
    );
}

#[test]
fn invalid_durations_zero_spans_and_extreme_timestamps() {
    for d in [Duration::MAX, Duration::from_nanos(1)] {
        assert!(matches!(
            PreRollTracker::<Entry>::external(d, D, 1),
            Err(Error::InvalidWindow(_))
        ));
        assert!(matches!(
            PreRollTracker::<Entry>::external(D, d, 1),
            Err(Error::InvalidWindow(_))
        ));
    }
    let mut rec = PreRollTracker::external(Duration::ZERO, Duration::ZERO, 2).unwrap();
    assert_eq!(rec.push(input(1, 1)).unwrap().count(), 0);
    assert_eq!(rec.trigger_at(t(1)).unwrap().count(), 0);
    assert_eq!(rec.push(input(1, 2)).unwrap().count(), 1);
    assert_eq!(rec.push(input(2, 3)).unwrap().count(), 0);
    assert_eq!(
        episode(
            [
                input(i64::MIN, 1),
                input(i64::MAX - 1, -1),
                input(i64::MAX, 2)
            ],
            2
        ),
        [(1, Trigger, i64::MAX - 1, -1), (1, PostRoll, i64::MAX, 2)]
    );
}

#[tokio::test]
async fn flush_is_pull_driven_ordered_and_zero_copy() {
    let rows = [row(1), row(2), row(-1), row(3)];
    let buffers = rows.each_ref().map(|r| r.payload.clone());
    let polls = Cell::new(0);
    let source = stream::iter(rows.into_iter().enumerate().map(|(i, r)| {
        polls.set(polls.get() + 1);
        TimedInput::arrival(t(i as i64), r)
    }));
    let mut events = PreRoll::new(source, tracker(2));
    for (i, buffer) in buffers.iter().enumerate() {
        let e = events.try_next().await.unwrap().unwrap();
        assert_eq!(polls.get(), if i < 3 { 3 } else { 4 });
        assert_eq!(e.at, t(i as i64));
        assert!(Arc::ptr_eq(buffer, &e.row.payload));
    }
    assert!(events.next().await.is_none());
    assert!(buffers.iter().all(|b| Arc::strong_count(b) == 1));
}

#[tokio::test]
async fn boolean_signal_triggers_the_attached_row() {
    let (tx, rx) = futures_channel::mpsc::unbounded();
    let (send, signal) = futures_channel::mpsc::unbounded();
    let source = with_signal(rx, signal, false);
    let mut events = PreRoll::new(source, PreRollTracker::<Entry>::external(D, D, 4).unwrap());
    tx.unbounded_send((t(1), row(1))).unwrap();
    assert!(futures_util::poll!(events.next()).is_pending());
    send.unbounded_send(true).unwrap();
    tx.unbounded_send((t(2), row(2))).unwrap();
    assert_eq!(events.try_next().await.unwrap().unwrap().phase, History);
    assert_eq!(events.try_next().await.unwrap().unwrap().phase, Trigger);
    send.unbounded_send(false).unwrap();
    tx.unbounded_send((t(3), row(3))).unwrap();
    drop(tx);
    assert_eq!(events.try_next().await.unwrap().unwrap().phase, PostRoll);
    assert!(events.next().await.is_none());
}

#[tokio::test]
async fn explicit_trigger_and_terminal_clock_error() {
    let inputs = [
        input(1, 1).into(),
        PreRollInput::TriggerAt(t(2)),
        input(1, 2).into(),
        input(4, -1).into(),
    ];
    let mut events = PreRoll::new(stream::iter(inputs), tracker(4));
    assert_eq!(events.try_next().await.unwrap().unwrap().row.id, 1);
    assert_eq!(
        events.try_next().await.unwrap_err(),
        Error::ClockRegression {
            previous: t(2),
            observed: t(1)
        }
    );
    assert!(events.next().await.is_none());
}

#[test]
fn idle_poll_yields_and_dropping_the_stream_releases_the_ring() {
    let buffer: Arc<[u8]> = Arc::from([1]);
    let polls = Cell::new(0);
    let source = stream::poll_fn(|_| {
        polls.set(polls.get() + 1);
        assert!(polls.get() <= 64);
        Poll::Ready(Some(TimedInput::arrival(
            t(0),
            Entry {
                id: 1,
                payload: buffer.clone(),
            },
        )))
    });
    let mut events = PreRoll::new(source, tracker(2));
    assert!(
        Pin::new(&mut events)
            .poll_next(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert_eq!(Arc::strong_count(&buffer), 3);
    drop(events);
    assert_eq!(Arc::strong_count(&buffer), 1);
}
