#![forbid(unsafe_code)]
use futures_channel::mpsc;
use futures_util::{StreamExt, stream};
use linqr::{prelude::*, value::Timestamp};
use linqr_stream::{
    Feed, SignalLatch, Signaled, TimeWindowError, TimedInput, with_latest, with_signal,
};
use std::{cell::Cell, task::Poll, time::Duration};

#[test]
fn replay_uses_caller_order_and_rejects_regression_on_both_inputs() {
    let t = Timestamp::from_micros;
    let mut latch = SignalLatch::new(false);
    assert_eq!(
        latch.attach(t(-1), 1).unwrap(),
        Signaled {
            item: 1,
            signal: false
        }
    );
    latch.update(t(-1), true).unwrap();
    assert!(latch.attach(t(-1), 2).unwrap().signal);
    latch.update(t(1), false).unwrap();
    let error = TimeWindowError::ClockRegression {
        previous: t(1),
        observed: t(0),
    };
    assert_eq!(latch.attach(t(0), 3), Err(error.clone()));
    assert_eq!(latch.update(t(0), true), Err(error));
    assert!(!latch.attach(t(2), 4).unwrap().signal);
    assert!(latch.update(t(1), true).is_err());
}

#[tokio::test]
async fn latest_is_optional_and_coalesces_bursts_before_delivery() {
    let (tx, rx) = mpsc::unbounded();
    let mut joined = with_latest(stream::iter(1..=4), rx);
    assert_eq!(joined.next().await.unwrap().signal, None);
    tx.unbounded_send(10).unwrap();
    tx.unbounded_send(20).unwrap();
    assert_eq!(
        joined.next().await.unwrap(),
        Signaled {
            item: 2,
            signal: Some(20)
        }
    );
    drop(tx);
    for item in 3..=4 {
        assert_eq!(
            joined.next().await.unwrap(),
            Signaled {
                item,
                signal: Some(20)
            }
        );
    }
    assert_eq!(joined.next().await, None);
}

#[tokio::test]
async fn primary_end_cancels_a_pending_signal_and_fuses_output() {
    let (tx, rx) = mpsc::unbounded();
    let mut joined = with_signal(stream::iter(["item"]), rx, 42);
    assert_eq!(joined.next().await.unwrap().signal, 42);
    assert!(!tx.is_closed());
    assert_eq!(joined.next().await, None);
    assert!(tx.is_closed());
    assert_eq!(joined.next().await, None);
}

#[tokio::test]
async fn perpetual_updates_are_bounded_and_never_starve_primary() {
    let polls = Cell::new(0);
    let noisy = stream::poll_fn(|_| {
        polls.set(polls.get() + 1);
        assert!(polls.get() <= 128);
        Poll::Ready(Some(polls.get()))
    });
    let mut joined = with_signal(stream::iter([1, 2]), noisy, 0);
    for item in [1, 2] {
        let before = polls.get();
        let result = joined.next().await.unwrap();
        assert!((1..=64).contains(&(polls.get() - before)));
        assert_eq!(
            result,
            Signaled {
                item,
                signal: polls.get()
            }
        );
    }
    let before = polls.get();
    assert_eq!(joined.next().await, None);
    assert_eq!(polls.get(), before);
}

#[tokio::test]
async fn sustained_alerts_can_drive_a_boolean_signal() {
    #[derive(Queryable, Clone)]
    struct Sensor {
        id: i64,
        hot: bool,
    }

    let (tx, rx) = mpsc::unbounded();
    let alerts = Feed::new(rx)
        .sustained(Duration::from_micros(5), 1, |s: &Sensor| s.id)
        .stream(Sensor::rule(|s| s.hot))
        .map(|alert| alert.unwrap().row.hot);
    let mut joined = with_signal(stream::iter([1, 2, 3]), alerts, false);
    let t = Timestamp::from_micros;
    tx.unbounded_send(TimedInput::arrival(t(0), Sensor { id: 1, hot: true }))
        .unwrap();
    tx.unbounded_send(TimedInput::tick(t(4))).unwrap();
    assert!(!joined.next().await.unwrap().signal);
    tx.unbounded_send(TimedInput::tick(t(5))).unwrap();
    assert!(joined.next().await.unwrap().signal);
    drop(tx);
    assert!(joined.next().await.unwrap().signal);
}
