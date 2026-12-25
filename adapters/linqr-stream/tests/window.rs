use futures_channel::mpsc;
use futures_util::{Stream, StreamExt, stream};
use linqr::prelude::*;
use linqr::value::Timestamp;
use linqr_stream::{Feed, FeedError, TimeWindowError, TimedInput, WindowCount};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

#[derive(Queryable, Clone, Debug, PartialEq)]
struct Event {
    id: u64,
    open: bool,
    points: i64,
    divisor: i64,
}

fn ts(secs: i64) -> Timestamp {
    Timestamp::from_secs(secs).unwrap()
}

fn ts_us(micros: i64) -> Timestamp {
    Timestamp::from_micros(micros)
}

fn ev(id: u64, open: bool, points: i64) -> Event {
    Event {
        id,
        open,
        points,
        divisor: 1,
    }
}

#[tokio::test]
async fn preceding_minute_boundaries_equal_timestamps_and_tick_only_expiry() {
    let filter = Event::rule(|e| e.open && e.points >= 8);
    let one_min = Duration::from_secs(60);

    let inputs = vec![
        // Exact boundary test around t = 100s: window is (40.000000s, 100.000000s].
        TimedInput::arrival(ts(40), ev(1, true, 8)), // exact t - 60s -> expires at t=100s
        TimedInput::arrival(ts_us(40_000_001), ev(2, true, 10)), // t - 60s + 1us -> included at t=100s
        TimedInput::arrival(ts_us(40_000_001), ev(3, false, 99)), // same ts, non-qualifying
        TimedInput::arrival(ts_us(40_000_001), ev(4, true, 12)), // same ts, qualifying
        TimedInput::tick(ts(50)),                                // ( -10s, 50s ]: ids 1, 2, 4 -> 3
        TimedInput::arrival(ts(100), ev(5, true, 8)), // exact right boundary t=100s -> included
        TimedInput::tick(ts(100)), // ( 40s, 100s ]: ids 2, 4, 5 -> 3 (id 1 expired!)
        TimedInput::tick(ts_us(100_000_001)), // ( 40.000001s, 100.000001s ]: ids 2, 4 expired -> 1
        TimedInput::tick(ts(160)), // ( 100s, 160s ]: id 5 expired without arrival -> 0
    ];

    let expected = vec![
        WindowCount {
            at: ts(50),
            count: 3,
        },
        WindowCount {
            at: ts(100),
            count: 3,
        },
        WindowCount {
            at: ts_us(100_000_001),
            count: 1,
        },
        WindowCount {
            at: ts(160),
            count: 0,
        },
    ];

    // 1. Replay through Feed::replay.
    let replayed = Feed::replay(inputs.clone())
        .window(one_min, 16)
        .ask(&filter.count())
        .await
        .unwrap();
    assert_eq!(replayed, expected);

    // 2. Live asynchronous channel stream through Feed::new must match identically.
    let (tx, rx) = mpsc::unbounded();
    let feeder = tokio::spawn(async move {
        for item in inputs {
            tx.unbounded_send(item).unwrap();
            tokio::task::yield_now().await;
        }
    });
    let live = Feed::new(rx)
        .window(one_min, 16)
        .ask(&filter.count())
        .await
        .unwrap();
    feeder.await.unwrap();
    assert_eq!(live, expected);
}

#[tokio::test]
async fn refuses_late_arrivals_clock_regression_capacity_and_missing_final_tick() {
    let filter = Event::rule(|e| e.open);
    let one_min = Duration::from_secs(60);

    // 1. Late arrival strictly behind completed tick (arrival < completed_tick).
    let mut s = Feed::replay(vec![
        TimedInput::arrival(ts(10), ev(1, true, 8)),
        TimedInput::tick(ts(20)),
        TimedInput::arrival(ts(19), ev(2, true, 8)),
        TimedInput::tick(ts(30)),
    ])
    .window(one_min, 16)
    .ask(&filter.count());
    assert_eq!(
        s.next().await,
        Some(Ok(WindowCount {
            at: ts(20),
            count: 1
        }))
    );
    assert_eq!(
        s.next().await,
        Some(Err(TimeWindowError::LateArrival {
            completed_tick: ts(20),
            arrival: ts(19),
        }))
    );
    assert_eq!(s.next().await, None);

    // 2. Late arrival AT completed tick timestamp (arrival == completed_tick) after tick already closed.
    let mut s_eq = Feed::replay(vec![
        TimedInput::tick(ts(20)),
        TimedInput::arrival(ts(20), ev(1, true, 8)),
        TimedInput::tick(ts(25)),
    ])
    .window(one_min, 16)
    .ask(&filter.count());
    assert_eq!(
        s_eq.next().await,
        Some(Ok(WindowCount {
            at: ts(20),
            count: 0
        }))
    );
    assert_eq!(
        s_eq.next().await,
        Some(Err(TimeWindowError::LateArrival {
            completed_tick: ts(20),
            arrival: ts(20),
        }))
    );
    assert_eq!(s_eq.next().await, None);

    // 3. Arrival clock regression (between ticks).
    let err = Feed::replay(vec![
        TimedInput::tick(ts(10)),
        TimedInput::arrival(ts(30), ev(1, true, 8)),
        TimedInput::arrival(ts(25), ev(2, true, 8)),
        TimedInput::tick(ts(40)),
    ])
    .window(one_min, 16)
    .ask(&filter.count())
    .await;
    assert_eq!(
        err,
        Err(TimeWindowError::ClockRegression {
            previous: ts(30),
            observed: ts(25),
        })
    );

    // 4. Tick clock regression behind previous tick.
    let err = Feed::replay(vec![TimedInput::tick(ts(50)), TimedInput::tick(ts(49))])
        .window(one_min, 16)
        .ask(&filter.count())
        .await;
    assert_eq!(
        err,
        Err(TimeWindowError::ClockRegression {
            previous: ts(50),
            observed: ts(49),
        })
    );

    // 5. Tick clock regression behind previous arrival.
    let err = Feed::replay(vec![
        TimedInput::arrival(ts(50), ev(1, true, 8)),
        TimedInput::tick(ts(49)),
    ])
    .window(one_min, 16)
    .ask(&filter.count())
    .await;
    assert_eq!(
        err,
        Err(TimeWindowError::ClockRegression {
            previous: ts(50),
            observed: ts(49),
        })
    );

    // 6. Capacity budget: non-qualifying rows do not consume budget; expired rows free budget;
    //    exceeding max_rows active qualifying arrivals fails cleanly.
    let ok_budget = Feed::replay(vec![
        TimedInput::arrival(ts(10), ev(1, true, 8)),
        TimedInput::arrival(ts(20), ev(2, false, 8)), // non-qualifying
        TimedInput::arrival(ts(30), ev(3, true, 8)),
        TimedInput::tick(ts(30)),                    // 2 active (at cap)
        TimedInput::arrival(ts(70), ev(4, true, 8)), // ts(10) expired -> active is [30, 70] (len 2)
        TimedInput::tick(ts(70)),
    ])
    .window(one_min, 2)
    .ask(&filter.count())
    .await
    .unwrap();
    assert_eq!(
        ok_budget,
        vec![
            WindowCount {
                at: ts(30),
                count: 2
            },
            WindowCount {
                at: ts(70),
                count: 2
            },
        ]
    );

    let overflow = Feed::replay(vec![
        TimedInput::arrival(ts(10), ev(1, true, 8)),
        TimedInput::arrival(ts(20), ev(2, true, 8)),
        TimedInput::arrival(ts(30), ev(3, true, 8)),
        TimedInput::tick(ts(30)),
    ])
    .window(one_min, 2)
    .ask(&filter.count())
    .await;
    assert_eq!(
        overflow,
        Err(TimeWindowError::CapacityExceeded { max_rows: 2 })
    );

    // 7. Missing explicit final tick: empty stream, arrivals with no tick, or trailing arrival after tick.
    assert_eq!(
        Feed::replay(Vec::<TimedInput<Event>>::new())
            .window(one_min, 16)
            .ask(&filter.count())
            .await,
        Err(TimeWindowError::MissingFinalTick { last_arrival: None })
    );
    assert_eq!(
        Feed::replay(vec![TimedInput::arrival(ts(10), ev(1, true, 8))])
            .window(one_min, 16)
            .ask(&filter.count())
            .await,
        Err(TimeWindowError::MissingFinalTick {
            last_arrival: Some(ts(10)),
        })
    );
    let mut trailing = Feed::replay(vec![
        TimedInput::arrival(ts(10), ev(1, true, 8)),
        TimedInput::tick(ts(10)),
        TimedInput::arrival(ts(20), ev(2, true, 8)),
    ])
    .window(one_min, 16)
    .ask(&filter.count());
    assert_eq!(
        trailing.next().await,
        Some(Ok(WindowCount {
            at: ts(10),
            count: 1
        }))
    );
    assert_eq!(
        trailing.next().await,
        Some(Err(TimeWindowError::MissingFinalTick {
            last_arrival: Some(ts(20)),
        }))
    );
    assert_eq!(trailing.next().await, None);
}

#[tokio::test]
async fn startup_refusals_take_zero_input_order_errors_fairness_and_cancellation() {
    let polls = Arc::new(AtomicUsize::new(0));
    let counted = || {
        let p = Arc::clone(&polls);
        stream::poll_fn(move |_| {
            p.fetch_add(1, Ordering::SeqCst);
            Poll::<Option<TimedInput<Event>>>::Pending
        })
    };

    let valid_filter = Event::rule(|e| e.open);

    // A bounded prefix would silently count a different population.
    assert_eq!(
        Feed::new(counted())
            .window(Duration::from_secs(1), 16)
            .take(1)
            .count()
            .next()
            .await,
        Some(Err(TimeWindowError::ExpectedRule))
    );

    let mut zero = Feed::new(counted())
        .window(Duration::ZERO, 16)
        .count()
        .take(0);
    assert_eq!(
        zero.next().await,
        Some(Err(TimeWindowError::InvalidWindow(Duration::ZERO)))
    );
    assert_eq!(zero.next().await, None);
    let mut staged = Feed::new(counted())
        .window(Duration::from_secs(1), 16)
        .take(1)
        .count()
        .take(0);
    assert_eq!(
        staged.next().await,
        Some(Err(TimeWindowError::ExpectedRule))
    );
    assert_eq!(staged.next().await, None);

    // Zero duration & sub-microsecond duration fail with zero upstream polls.
    assert_eq!(
        Feed::new(counted())
            .window(Duration::ZERO, 16)
            .ask(&valid_filter.count())
            .next()
            .await,
        Some(Err(TimeWindowError::InvalidWindow(Duration::ZERO)))
    );
    assert_eq!(
        Feed::new(counted())
            .window(Duration::from_nanos(500), 16)
            .ask(&valid_filter.count())
            .next()
            .await,
        Some(Err(TimeWindowError::InvalidWindow(Duration::from_nanos(
            500
        ))))
    );

    // take(0) completes immediately without polling upstream.
    assert_eq!(
        Feed::new(counted())
            .window(Duration::from_secs(60), 16)
            .ask(&valid_filter.count())
            .take(0)
            .next()
            .await,
        None
    );
    assert_eq!(polls.load(Ordering::SeqCst), 0);

    // Equal timestamps preserve input order for checked evaluation errors.
    let div_filter = Event::rule(|e| 100 / e.divisor > 0);
    let err = Feed::replay(vec![
        TimedInput::arrival(
            ts(10),
            Event {
                id: 1,
                open: true,
                points: 8,
                divisor: 2,
            },
        ),
        TimedInput::arrival(
            ts(10),
            Event {
                id: 2,
                open: true,
                points: 8,
                divisor: 0,
            },
        ),
        TimedInput::tick(ts(10)),
    ])
    .window(Duration::from_secs(60), 16)
    .ask(&div_filter.count())
    .await;
    assert_eq!(
        err,
        Err(TimeWindowError::Feed(FeedError::Evaluation(
            EvalError::DivisionByZero
        )))
    );

    // Poll-budget fairness: >64 always-ready arrivals before first tick must yield Pending once.
    let mut many: Vec<TimedInput<Event>> = (0..100)
        .map(|i| TimedInput::arrival(ts_us(1_000_000 + i), ev(i as u64, true, 8)))
        .collect();
    many.push(TimedInput::tick(ts_us(2_000_000)));
    let mut fair = Feed::replay(many)
        .window(Duration::from_secs(60), 200)
        .ask(&valid_filter.count());
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    assert!(
        Pin::new(&mut fair).poll_next(&mut cx).is_pending(),
        "poll budget must yield after 64 consecutive arrivals"
    );
    assert_eq!(
        Pin::new(&mut fair).poll_next(&mut cx),
        Poll::Ready(Some(Ok(WindowCount {
            at: ts_us(2_000_000),
            count: 100,
        })))
    );

    // Dropping a live sliding window immediately disconnects the sender channel.
    let (tx, rx) = mpsc::unbounded::<TimedInput<Event>>();
    let win = Feed::new(rx)
        .window(Duration::from_secs(60), 16)
        .ask(&valid_filter.count());
    drop(win);
    assert!(tx.unbounded_send(TimedInput::tick(ts(1))).is_err());
}
