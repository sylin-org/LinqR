//! M5 cross-tier equivalence tests: compare live `Feed::new`, deterministic `Feed::replay`,
//! and fresh bounded LinqR collection queries on every explicit-time tick boundary.

use futures_util::{StreamExt, stream};
use linqr::prelude::*;
use linqr::value::Timestamp;
use linqr_stream::{Feed, FeedError, TimeWindowError, TimedInput, WindowCount};
use proptest::prelude::*;
use std::time::Duration;

#[derive(Queryable, Clone, Debug, PartialEq)]
struct TimedTicket {
    id: u64,
    at: Timestamp,
    open: bool,
    points: i64,
    divisor: i64,
}

#[derive(Clone, Debug)]
enum StepOp {
    Arrive {
        delta_us: u64,
        open: bool,
        points: i64,
        divisor: i64,
    },
    Tick {
        delta_us: u64,
    },
}

fn step_strategy() -> impl Strategy<Value = StepOp> {
    prop_oneof![
        // Include exact 0us (equal timestamp), 1us, 30s, 60s (exact boundary), and 60s+1us deltas.
        (
            prop_oneof![
                Just(0u64),
                Just(1u64),
                Just(1_000_000u64),
                Just(30_000_000u64),
                Just(60_000_000u64),
                Just(60_000_001u64),
                0u64..=90_000_000u64,
            ],
            any::<bool>(),
            0i64..=16,
            prop_oneof![9 => Just(1i64), 1 => Just(0i64)],
        )
            .prop_map(|(delta_us, open, points, divisor)| StepOp::Arrive {
                delta_us,
                open,
                points,
                divisor,
            }),
        prop_oneof![
            Just(0u64),
            Just(1u64),
            Just(30_000_000u64),
            Just(60_000_000u64),
            Just(60_000_001u64),
            0u64..=90_000_000u64,
        ]
        .prop_map(|delta_us| StepOp::Tick { delta_us }),
    ]
}

#[test]
fn m5_live_replay_and_fresh_bounded_collection_query_agree_at_every_tick() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let window = Duration::from_secs(60);
    let window_us: i64 = 60_000_000;
    let filter = TimedTicket::rule(|t| t.open && t.points >= 8 && (100 / t.divisor) > 0);

    let mut runner = proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
        cases: 128,
        failure_persistence: None,
        ..Default::default()
    });

    runner
        .run(&prop::collection::vec(step_strategy(), 1..=30), |ops| {
            let mut now_us: i64 = 100_000_000; // 100s after epoch
            let mut last_tick_us: Option<i64> = None;
            let mut next_id = 1u64;
            let mut inputs: Vec<TimedInput<TimedTicket>> = Vec::with_capacity(ops.len() + 1);

            for op in ops {
                match op {
                    StepOp::Arrive {
                        delta_us,
                        open,
                        points,
                        divisor,
                    } => {
                        let mut candidate = now_us + (delta_us as i64);
                        // Ensure legal ordered input strictly after any completed tick.
                        if let Some(lt) = last_tick_us
                            && candidate <= lt
                        {
                            candidate = lt + 1;
                        }
                        now_us = candidate;
                        let at = Timestamp::from_micros(now_us);
                        let row = TimedTicket {
                            id: next_id,
                            at,
                            open,
                            points,
                            divisor,
                        };
                        next_id += 1;
                        inputs.push(TimedInput::arrival(at, row));
                    }
                    StepOp::Tick { delta_us } => {
                        now_us += delta_us as i64;
                        last_tick_us = Some(now_us);
                        inputs.push(TimedInput::tick(Timestamp::from_micros(now_us)));
                    }
                }
            }
            // Always close with an explicit final tick covering all arrivals.
            if last_tick_us.is_none_or(|lt| lt < now_us) {
                inputs.push(TimedInput::tick(Timestamp::from_micros(now_us)));
            }

            // Build independent expected sequence by evaluating a fresh bounded LinqR
            // collection query on the accumulated arrivals at each tick, matching stream
            // first-error semantics on arrivals in input order.
            let mut seen_rows: Vec<TimedTicket> = Vec::new();
            let mut expected_ticks: Vec<WindowCount> = Vec::new();
            let mut expected_error: Option<TimeWindowError> = None;

            for item in &inputs {
                match item {
                    TimedInput::Arrival { row, .. } => {
                        // In streaming mode, each arrival evaluates the filter in input order.
                        match filter.matches(row) {
                            Ok(_) => seen_rows.push(row.clone()),
                            Err(eval_err) => {
                                expected_error =
                                    Some(TimeWindowError::Feed(FeedError::Evaluation(eval_err)));
                                break;
                            }
                        }
                    }
                    TimedInput::Tick(tick_at) => {
                        let cutoff = Timestamp::from_micros(tick_at.micros() - window_us);
                        let tick_ts = *tick_at;
                        let fresh_count = seen_rows
                            .query(filter.test())
                            .query(move |r| r.at > cutoff && r.at <= tick_ts)
                            .count()
                            .unwrap();
                        expected_ticks.push(WindowCount {
                            at: tick_ts,
                            count: fresh_count,
                        });
                    }
                }
            }

            // 1. Replay through Feed::replay.
            let (replay_ticks, replay_err) = rt.block_on(async {
                let mut s = Feed::replay(inputs.clone())
                    .window(window, 128)
                    .ask(&filter.count());
                let mut ok = Vec::new();
                let mut err = None;
                while let Some(res) = s.next().await {
                    match res {
                        Ok(wc) => ok.push(wc),
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }
                assert_eq!(s.next().await, None);
                (ok, err)
            });

            // 2. Live async stream (yields Pending between items) through Feed::new.
            let (live_ticks, live_err) = rt.block_on(async {
                let mut idx = 0usize;
                let mut yielded = false;
                let live_stream = stream::poll_fn(move |cx| {
                    if idx >= inputs.len() {
                        return std::task::Poll::Ready(None);
                    }
                    if !yielded {
                        yielded = true;
                        cx.waker().wake_by_ref();
                        return std::task::Poll::Pending;
                    }
                    yielded = false;
                    let item = inputs[idx].clone();
                    idx += 1;
                    std::task::Poll::Ready(Some(item))
                });
                let mut s = Feed::new(live_stream)
                    .window(window, 128)
                    .ask(&filter.count());
                let mut ok = Vec::new();
                let mut err = None;
                while let Some(res) = s.next().await {
                    match res {
                        Ok(wc) => ok.push(wc),
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }
                assert_eq!(s.next().await, None);
                (ok, err)
            });

            prop_assert_eq!(&replay_ticks, &expected_ticks);
            prop_assert_eq!(&replay_err, &expected_error);
            prop_assert_eq!(&live_ticks, &expected_ticks);
            prop_assert_eq!(&live_err, &expected_error);
            Ok(())
        })
        .unwrap();
}
