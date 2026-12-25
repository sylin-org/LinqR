use futures_channel::mpsc;
use futures_util::{FutureExt, stream, task::noop_waker_ref};
use linqr::prelude::*;
use linqr_stream::{Feed, FeedError};
use std::future::{Future, IntoFuture};
use std::task::{Context, Poll};

#[derive(Queryable)]
struct Event {
    id: u64,
    visible: bool,
    value: f64,
}

fn matching_event(id: u64) -> Event {
    Event {
        id,
        visible: true,
        value: f64::NAN,
    }
}

#[test]
fn an_open_feed_resolves_at_the_second_match_and_disconnects() {
    for (threshold, expected) in [(false, false), (true, true)] {
        let (mut tx, rx) = mpsc::channel::<Event>(1);
        let query = Feed::new(rx)
            .query(q!(|event| event.visible))
            .select(q!(|event| event.visible));
        let mut run = Box::pin(
            if threshold {
                query.at_least(2)
            } else {
                query.exactly(1)
            }
            .into_future(),
        );
        let mut cx = Context::from_waker(noop_waker_ref());

        tx.try_send(matching_event(1)).unwrap();
        assert!(run.as_mut().poll(&mut cx).is_pending());
        assert!(!tx.is_closed());
        tx.try_send(Event {
            id: 2,
            visible: false,
            value: 0.0,
        })
        .unwrap();
        assert!(run.as_mut().poll(&mut cx).is_pending());
        tx.try_send(matching_event(3)).unwrap();
        let Poll::Ready(Ok(answer)) = run.as_mut().poll(&mut cx) else {
            panic!("the second match should decide the result");
        };
        assert_eq!(answer, expected);
        assert!(tx.is_closed());
    }
}

#[test]
fn cardinality_checks_only_the_projected_arrivals_it_consumes() {
    let open = || Feed::new(stream::iter([0_i64, i64::MAX])).select(|n| *n + 1);
    let overflow = FeedError::Evaluation(EvalError::ArithmeticOverflow);

    assert_eq!(
        open().count().into_future().now_or_never(),
        Some(Err(overflow.clone()))
    );
    assert_eq!(open().exists().into_future().now_or_never(), Some(Ok(true)));
    assert_eq!(
        open().exactly(1).into_future().now_or_never(),
        Some(Err(overflow.clone()))
    );
    assert_eq!(
        open().at_least(1).into_future().now_or_never(),
        Some(Ok(true))
    );
    assert_eq!(
        open().at_least(0).into_future().now_or_never(),
        Some(Ok(true))
    );

    let invalid = Feed::new(stream::iter([matching_event(1)])).select(q!(|event| event.value));
    assert_eq!(
        invalid.exists().into_future().now_or_never(),
        Some(Err(FeedError::Evaluation(EvalError::NonFiniteFloat)))
    );

    let feed = Feed::new(stream::iter([i64::MAX]));
    assert_eq!(
        feed.select(|n| *n + 1)
            .exists()
            .into_future()
            .now_or_never(),
        Some(Err(overflow))
    );
}

#[test]
fn uniqueness_waits_for_a_second_match_or_exhaustion() {
    let (mut tx, rx) = mpsc::channel::<Event>(1);
    let mut run = Box::pin(
        Feed::new(rx)
            .query(|event| event.visible)
            .exactly(1)
            .into_future(),
    );
    let mut cx = Context::from_waker(noop_waker_ref());
    tx.try_send(matching_event(1)).unwrap();
    assert!(run.as_mut().poll(&mut cx).is_pending());
    drop(tx);
    assert!(matches!(run.as_mut().poll(&mut cx), Poll::Ready(Ok(true))));
}

#[test]
fn a_window_can_exhaust_the_feed_and_zero_needs_no_input() {
    let feed = Feed::new(stream::iter([matching_event(1), matching_event(2)]));
    assert!(matches!(
        feed.take(1)
            .query(|event| event.visible)
            .exactly(1)
            .into_future()
            .now_or_never(),
        Some(Ok(true))
    ));

    let empty_demand = || {
        Feed::new(stream::poll_fn(|_| -> Poll<Option<Event>> {
            panic!("a zero threshold needs no arrivals");
        }))
    };
    assert_eq!(
        empty_demand().at_least(0).into_future().now_or_never(),
        Some(Ok(true))
    );
    let feed = empty_demand();
    assert!(matches!(
        feed.order_by(|event| event.id)
            .at_least(0)
            .into_future()
            .now_or_never(),
        Some(Err(FeedError::UnsupportedSort))
    ));
}

#[test]
fn a_checked_filter_error_releases_the_input() {
    let (mut tx, rx) = mpsc::channel::<Event>(1);
    tx.try_send(matching_event(1)).unwrap();
    let run = Feed::new(rx)
        .query(|event| event.value > 0.0)
        .exactly(1)
        .into_future();
    assert!(matches!(
        run.now_or_never(),
        Some(Err(FeedError::Evaluation(EvalError::NonFiniteFloat)))
    ));
    assert!(tx.is_closed());
}
