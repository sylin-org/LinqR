#![forbid(unsafe_code)]
use futures_core::Stream;
use linqr::{
    ir::{Plan, Rule},
    prelude::*,
    value::Timestamp as Ts,
};
use linqr_stream::{Feed, SustainedTracker, TimeWindowError as E, TimedInput as Input};
use std::{
    pin::Pin,
    task::{Context, Poll, Waker},
    time::Duration,
};
#[derive(Clone, Debug, PartialEq, Eq, Queryable)]
struct Metric {
    #[linqr(key)]
    id: i64,
    value: i64,
}
const D: Duration = Duration::from_micros(5);
fn rule() -> Rule<Metric> {
    Metric::rule(|m| m.value > 0)
}
fn t(at: i64) -> Ts {
    Ts::from_micros(at)
}
fn a(at: i64, id: i64, value: i64) -> Input<Metric> {
    Input::arrival(t(at), Metric { id, value })
}
fn tick(at: i64) -> Input<Metric> {
    Input::tick(t(at))
}
#[tokio::test]
async fn ordered_once_per_episode_live_and_replayed() {
    let events = vec![
        a(0, 2, 1),
        a(0, 1, 2),
        tick(4),
        a(5, 1, 7),
        tick(5),
        tick(5),
        a(6, 2, 9),
        tick(10),
        a(11, 2, 0),
        a(12, 2, 1),
        tick(16),
        tick(17),
    ];
    let live = Feed::new(futures_util::stream::iter(events.clone()))
        .sustained(D, 2, |m| m.id)
        .stream(rule())
        .await
        .unwrap();
    let replay = Feed::replay(events)
        .sustained_by_key(D, 2)
        .stream(rule())
        .await
        .unwrap();
    assert_eq!(live, replay);
    assert_eq!(
        live.iter()
            .map(|m| (
                m.key,
                m.started_at.micros(),
                m.triggered_at.micros(),
                m.row.value
            ))
            .collect::<Vec<_>>(),
        [(1, 0, 5, 7), (2, 0, 5, 1), (2, 12, 17, 1)]
    );
}
#[test]
fn absence_resets_and_releases_capacity() {
    let mut state = SustainedTracker::new(D, 1, rule()).unwrap();
    let row = Metric { id: 1, value: 1 };
    state.push_arrival(t(i64::MIN), 1, row.clone()).unwrap();
    state.mark_absent(t(4), &1).unwrap();
    state.push_arrival(t(5), 1, row).unwrap();
    assert!(state.advance_tick(t(9)).unwrap().is_empty());
    assert_eq!(state.advance_tick(t(i64::MAX)).unwrap()[0].started_at, t(5));
    state.finish().unwrap();
}
#[tokio::test]
async fn refusals() {
    let err = |events: Vec<Input<Metric>>| async move {
        Feed::replay(events)
            .sustained_by_key(D, 1)
            .stream(rule())
            .await
            .unwrap_err()
    };
    assert!(matches!(
        err(vec![a(0, 1, 1), a(0, 2, 2)]).await,
        E::CapacityExceeded { max_rows: 1 }
    ));
    assert!(matches!(
        err(vec![a(1, 1, 1), tick(0)]).await,
        E::ClockRegression { .. }
    ));
    assert!(matches!(
        err(vec![a(1, 1, 1), a(0, 1, 1)]).await,
        E::ClockRegression { .. }
    ));
    assert!(matches!(
        err(vec![tick(0), a(0, 1, 1)]).await,
        E::LateArrival { .. }
    ));
    assert!(matches!(
        err(vec![tick(0), a(1, 1, 1)]).await,
        E::MissingFinalTick { .. }
    ));
    assert!(matches!(err(vec![]).await, E::MissingFinalTick { .. }));
    let failed = Feed::replay([a(0, 1, 0)])
        .sustained_by_key(D, 1)
        .stream(Metric::rule(|m| 10 / m.value > 0))
        .await;
    assert!(matches!(failed, Err(E::Feed(_))));
}
#[tokio::test]
async fn startup_does_not_poll() {
    let feed = || {
        Feed::new(futures_util::stream::poll_fn(
            |_| -> Poll<Option<Input<Metric>>> { panic!() },
        ))
    };
    assert!(matches!(
        feed()
            .sustained_by_key(Duration::from_nanos(1), 1)
            .stream(rule())
            .await,
        Err(E::InvalidWindow(_))
    ));
    assert!(matches!(
        feed()
            .sustained_by_key(D, 1)
            .stream(Plan::<Metric>::new().take(1))
            .await,
        Err(E::ExpectedRule)
    ));
    assert!(
        feed()
            .sustained_by_key(D, 1)
            .stream(rule())
            .take(0)
            .await
            .unwrap()
            .is_empty()
    );
}
#[test]
fn fair_and_cancellable() {
    let guard = std::rc::Rc::new(());
    let held = guard.clone();
    let mut count = 0;
    let source = futures_util::stream::poll_fn(move |_| {
        let _ = &held;
        count += 1;
        Poll::Ready(Some(a(count, 1, 1)))
    });
    let mut alerts = Feed::new(source).sustained_by_key(D, 1).stream(rule());
    assert!(
        Pin::new(&mut alerts)
            .poll_next(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(alerts);
    assert_eq!(std::rc::Rc::strong_count(&guard), 1);
}

#[tokio::test]
async fn sliding_and_sustained_share_the_first_time_error_on_live_and_replay() {
    use futures_util::stream;
    let late = E::LateArrival {
        completed_tick: t(2),
        arrival: t(2),
    };
    let regression = E::ClockRegression {
        previous: t(4),
        observed: t(3),
    };
    for (events, expected) in [
        (vec![], Some(E::MissingFinalTick { last_arrival: None })),
        (vec![a(1, 1, 1), a(1, 1, 1), tick(1), tick(1)], None),
        (vec![tick(2), a(4, 1, 1), a(2, 2, 1), tick(1)], Some(late)),
        (
            vec![a(4, 1, 1), a(3, 2, 1), tick(4)],
            Some(regression.clone()),
        ),
        (vec![tick(2), a(4, 1, 1), tick(3)], Some(regression.clone())),
        (vec![a(2, 1, 1), tick(4), tick(3)], Some(regression)),
        (
            vec![tick(2), a(4, 1, 0)],
            Some(E::MissingFinalTick {
                last_arrival: Some(t(4)),
            }),
        ),
        (
            vec![a(i64::MIN, 1, 1), tick(i64::MIN), tick(i64::MAX)],
            None,
        ),
    ] {
        let count = rule().count();
        let replay = Feed::replay(events.clone()).window(D, 4).ask(&count).await;
        let live = Feed::new(stream::iter(events.clone()))
            .window(D, 4)
            .ask(&count)
            .await;
        assert_eq!(live, replay);
        assert_eq!(live.err(), expected);
        let replay = Feed::replay(events.clone())
            .sustained_by_key(D, 4)
            .stream(rule())
            .await;
        let live = Feed::new(stream::iter(events))
            .sustained_by_key(D, 4)
            .stream(rule())
            .await;
        assert_eq!(live, replay);
        assert_eq!(live.err(), expected);
    }
}

#[test]
fn rejected_business_transitions_do_not_advance_the_clock() {
    let mut state = SustainedTracker::new(D, 1, Metric::rule(|m| 10 / m.value > 0)).unwrap();
    let row = |id, value| Metric { id, value };
    state.push_arrival(t(1), 1, row(1, 1)).unwrap();
    state.advance_tick(t(2)).unwrap();
    assert!(matches!(
        state.push_arrival(t(9), 2, row(2, 1)),
        Err(E::CapacityExceeded { .. })
    ));
    assert!(matches!(
        state.push_arrival(t(8), 1, row(1, 0)),
        Err(E::Feed(_))
    ));
    state.finish().unwrap();
    assert_eq!(state.advance_tick(t(6)).unwrap()[0].started_at, t(1));
    assert!(matches!(
        state.mark_absent(t(6), &1),
        Err(E::LateArrival { .. })
    ));
    state.mark_absent(t(7), &1).unwrap();
    assert_eq!(
        state.finish(),
        Err(E::MissingFinalTick {
            last_arrival: Some(t(7))
        })
    );
    state.advance_tick(t(7)).unwrap();
    state.finish().unwrap();
}
