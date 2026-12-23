use futures_channel::{mpsc, oneshot};
use futures_util::{stream, FutureExt, Stream, StreamExt, TryStreamExt};
use linqr::ir::Delta;
use linqr::prelude::*;
use linqr_stream::{
    reconcile_keyed, watch_keyed_on, watch_keyed_snapshots, watch_on, CompleteSnapshot,
    KeyedCdcOp, KeyedCdcOutcome, KeyedCdcState, KeyedChange, KeyedChanges, KeyedError, WatchOnExt,
};
use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

#[derive(Queryable, Clone, Debug, PartialEq)]
struct Ticket {
    #[linqr(key)]
    id: u64,
    open: bool,
    points: i64,
    assignee: String,
}

#[derive(Clone)]
struct SnapshotStore {
    snapshots: Arc<Mutex<Vec<Result<Vec<Ticket>, &'static str>>>>,
    cursor: Arc<AtomicUsize>,
    reads: Arc<AtomicUsize>,
}

impl SnapshotStore {
    fn new(snapshots: Vec<Result<Vec<Ticket>, &'static str>>) -> Self {
        Self {
            snapshots: Arc::new(Mutex::new(snapshots)),
            cursor: Arc::new(AtomicUsize::new(0)),
            reads: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn current(&self) -> Result<Vec<Ticket>, &'static str> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let guard = self.snapshots.lock().unwrap();
        let idx = self.cursor.load(Ordering::SeqCst).min(guard.len() - 1);
        guard[idx].clone()
    }

    fn advance(&self) {
        self.cursor.fetch_add(1, Ordering::SeqCst);
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

#[tokio::test]
async fn roadmap_worked_trace_keyed_reconciliation_vs_scalar_count() {
    let t = |id, open, points, assignee: &str| Ticket {
        id,
        open,
        points,
        assignee: assignee.into(),
    };

    // Exact worked trace from docs/ROADMAP.md:
    // 0: Initial: ticket 42 open points=8 (ada), ticket 43 open points=13 (grace), ticket 41 open points=5 (linus)
    // 1: Hidden assignee change on 42 (ada -> ken) -> visible (id, points) unchanged -> None
    // 2: 42 closes, 41 reaches 9 points -> Exit 42, Enter 41 in one atomic batch
    // 3: 43 reaches 21 points -> Modify 43 (13 -> 21)
    // 4: Half-failed source read -> one error, zero false exits
    let store = SnapshotStore::new(vec![
        Ok(vec![
            t(42, true, 8, "ada"),
            t(43, true, 13, "grace"),
            t(41, true, 5, "linus"),
        ]),
        Ok(vec![
            t(42, true, 8, "ken"),
            t(43, true, 13, "grace"),
            t(41, true, 5, "linus"),
        ]),
        Ok(vec![
            t(42, false, 8, "ken"),
            t(43, true, 13, "grace"),
            t(41, true, 9, "linus"),
        ]),
        Ok(vec![
            t(42, false, 8, "ken"),
            t(43, true, 21, "grace"),
            t(41, true, 9, "linus"),
        ]),
        Err("snapshot read aborted mid-page"),
    ]);

    let review_plan = Ticket::plan()
        .query(|t| t.open && t.points >= 8)
        .select(|t| (t.id, t.points));
    let count_question = Ticket::plan().query(|t| t.open && t.points >= 8).count();

    let (mut sig_tx, sig_rx) = mpsc::channel::<()>(8);
    let store_ref = store.clone();
    let plan_ref = review_plan.clone();
    let mut keyed = watch_keyed_snapshots(sig_rx, 16, move || {
        let store = store_ref.clone();
        let plan = plan_ref.clone();
        async move {
            let rows = store.current()?;
            let projected: Vec<(u64, i64)> = rows
                .apply(&plan)
                .take(17)
                .all()
                .run()
                .map_err(|_| "eval error")?;
            Ok::<_, &'static str>(CompleteSnapshot::new(
                projected.into_iter().map(|(id, pts)| (id, (id, pts))).collect(),
            ))
        }
    });

    // Also observe the scalar count on the same 4 valid snapshots to show why count stays silent
    // across the replacement (42 exits, 41 enters -> count stays 2!).
    let mut scalar_counts = Vec::new();
    for idx in 0..4 {
        let rows = store.snapshots.lock().unwrap()[idx].as_ref().unwrap().clone();
        let c = rows.ask(&count_question).run().unwrap();
        if scalar_counts.last() != Some(&c) {
            scalar_counts.push(c);
        }
    }
    assert_eq!(
        scalar_counts,
        vec![2],
        "scalar count suppresses the 42->41 replacement because count stays 2"
    );

    let mut materialized = BTreeMap::new();

    // Step 0: Initial baseline (ascending key order).
    let item0 = keyed.next().await.unwrap().unwrap();
    assert_eq!(
        item0,
        KeyedChange::Baseline(vec![(42, (42, 8)), (43, (43, 13))])
    );
    item0.apply(&mut materialized);
    assert_eq!(materialized.len(), 2);

    // Step 1: Hidden assignee change -> suppressed (no delivery until next visible change).
    store.advance();
    sig_tx.try_send(()).unwrap();
    assert!(keyed.next().now_or_never().is_none());
    assert_eq!(store.reads(), 2);

    // Step 2: 42 closes, 41 reaches 9 -> Exit 42 first, then Enter 41 in ONE atomic batch.
    store.advance();
    sig_tx.try_send(()).unwrap();
    let item2 = keyed.next().await.unwrap().unwrap();
    assert_eq!(
        item2,
        KeyedChange::Batch(vec![
            Delta::Exited((42, (42, 8))),
            Delta::Entered((41, (41, 9))),
        ])
    );
    item2.apply(&mut materialized);
    assert_eq!(materialized.get(&41), Some(&(41, 9)));
    assert_eq!(materialized.get(&42), None);
    assert_eq!(materialized.get(&43), Some(&(43, 13)));

    // Step 3: 43 reaches 21 -> Modify 43.
    store.advance();
    sig_tx.try_send(()).unwrap();
    let item3 = keyed.next().await.unwrap().unwrap();
    assert_eq!(
        item3,
        KeyedChange::Batch(vec![Delta::Modified {
            before: (43, (43, 13)),
            after: (43, (43, 21)),
        }])
    );
    item3.apply(&mut materialized);
    assert_eq!(materialized.get(&43), Some(&(43, 21)));

    // Step 4: Half-failed source read -> single error, zero partial batches or false exits,
    // then stream terminates cleanly.
    store.advance();
    sig_tx.try_send(()).unwrap();
    let item4 = keyed.next().await.unwrap();
    assert_eq!(item4, Err(KeyedError::Source("snapshot read aborted mid-page")));
    assert_eq!(keyed.next().await, None);
    // Consumer's materialized state was untouched by the failed refresh.
    assert_eq!(
        materialized.into_iter().collect::<Vec<_>>(),
        vec![(41, (41, 9)), (43, (43, 21))]
    );
}

#[tokio::test]
async fn empty_baseline_composite_keys_key_change_duplicates_capacity_and_revisions() {
    // 1. Pure synchronous `reconcile_keyed`: exits before entries/modifications, ascending order,
    //    composite keys, and key change emitting Exited(old) + Entered(new) in one batch.
    let prev: BTreeMap<(u64, u64), &str> = BTreeMap::from([
        ((1, 20), "b"),
        ((1, 10), "a"),
        ((2, 5), "stay"),
    ]);
    let (next, deltas) = reconcile_keyed(
        &prev,
        vec![
            ((2, 5), "stay"),
            ((1, 10), "a_updated"),
            ((1, 21), "b"), // key changed from (1, 20) -> (1, 21)
            ((1, 1), "early"),
        ],
        8,
    )
    .unwrap();
    assert_eq!(
        deltas,
        vec![
            Delta::Exited(((1, 20), "b")),
            Delta::Entered(((1, 1), "early")),
            Delta::Modified {
                before: ((1, 10), "a"),
                after: ((1, 10), "a_updated"),
            },
            Delta::Entered(((1, 21), "b")),
        ]
    );
    assert_eq!(next.len(), 4);

    // 2. Empty initial baseline, then growth, then back to empty, all via IntoFuture.
    let finite: Vec<Result<CompleteSnapshot<u64, i64>, ()>> = vec![
        Ok(CompleteSnapshot::with_revision(vec![], 1)),
        Ok(CompleteSnapshot::with_revision(vec![], 2)), // unchanged -> suppressed
        Ok(CompleteSnapshot::with_revision(vec![(2, 20), (1, 10)], 3)),
        Ok(CompleteSnapshot::with_revision(vec![], 4)),
    ];
    let changes = KeyedChanges::new(stream::iter(finite), 4).await.unwrap();
    assert_eq!(
        changes,
        vec![
            KeyedChange::Baseline(vec![]),
            KeyedChange::Batch(vec![
                Delta::Entered((1, 10)),
                Delta::Entered((2, 20)),
            ]),
            KeyedChange::Batch(vec![
                Delta::Exited((1, 10)),
                Delta::Exited((2, 20)),
            ]),
        ]
    );

    // 3. Duplicate key refused on baseline and on refresh (no partial delivery).
    let dup_base: Vec<Result<CompleteSnapshot<u64, i64>, ()>> =
        vec![Ok(CompleteSnapshot::new(vec![(1, 10), (1, 20)]))];
    assert_eq!(
        KeyedChanges::new(stream::iter(dup_base), 8).await,
        Err(KeyedError::DuplicateKey)
    );

    let dup_refresh: Vec<Result<CompleteSnapshot<u64, i64>, ()>> = vec![
        Ok(CompleteSnapshot::new(vec![(1, 10)])),
        Ok(CompleteSnapshot::new(vec![(1, 10), (1, 10)])),
    ];
    let mut dup_stream = KeyedChanges::new(stream::iter(dup_refresh), 8);
    assert_eq!(
        dup_stream.next().await,
        Some(Ok(KeyedChange::Baseline(vec![(1, 10)])))
    );
    assert_eq!(dup_stream.next().await, Some(Err(KeyedError::DuplicateKey)));
    assert_eq!(dup_stream.next().await, None);

    // 4. Capacity limit: `max_rows` succeeds, `max_rows + 1` fails with zero false exits.
    let cap_exceed: Vec<Result<CompleteSnapshot<u64, i64>, ()>> = vec![
        Ok(CompleteSnapshot::new(vec![(1, 10), (2, 20)])),
        Ok(CompleteSnapshot::new(vec![(1, 10), (2, 20), (3, 30)])),
    ];
    let mut cap_stream = KeyedChanges::new(stream::iter(cap_exceed), 2);
    assert_eq!(
        cap_stream.next().await,
        Some(Ok(KeyedChange::Baseline(vec![(1, 10), (2, 20)])))
    );
    assert_eq!(
        cap_stream.next().await,
        Some(Err(KeyedError::CapacityExceeded { max_rows: 2 }))
    );
    assert_eq!(cap_stream.next().await, None);

    // Capacity 0 allows empty snapshots and refuses 1 row.
    let cap_zero: Vec<Result<CompleteSnapshot<u64, i64>, ()>> = vec![
        Ok(CompleteSnapshot::new(vec![])),
        Ok(CompleteSnapshot::new(vec![(1, 1)])),
    ];
    let mut cap_zero_stream = KeyedChanges::new(stream::iter(cap_zero), 0);
    assert_eq!(
        cap_zero_stream.next().await,
        Some(Ok(KeyedChange::Baseline(vec![])))
    );
    assert_eq!(
        cap_zero_stream.next().await,
        Some(Err(KeyedError::CapacityExceeded { max_rows: 0 }))
    );

    // 5. Monotonic revision regression is refused immediately without partial changes.
    let stale: Vec<Result<CompleteSnapshot<u64, i64>, ()>> = vec![
        Ok(CompleteSnapshot::with_revision(vec![(1, 10)], 5)),
        Ok(CompleteSnapshot::with_revision(vec![(1, 10)], 5)), // equal revision ok, suppressed
        Ok(CompleteSnapshot::with_revision(vec![(2, 20)], 4)), // backward -> refused!
    ];
    let mut stale_stream = KeyedChanges::new(stream::iter(stale), 8);
    assert_eq!(
        stale_stream.next().await,
        Some(Ok(KeyedChange::Baseline(vec![(1, 10)])))
    );
    assert_eq!(
        stale_stream.next().await,
        Some(Err(KeyedError::StaleRevision {
            previous: 5,
            observed: 4,
        }))
    );
    assert_eq!(stale_stream.next().await, None);
}

#[tokio::test]
async fn watch_keyed_on_refuses_unsupported_stages_with_zero_reads_and_detects_overflow() {
    let rows = vec![
        Ticket {
            id: 1,
            open: true,
            points: 10,
            assignee: "ada".into(),
        },
        Ticket {
            id: 2,
            open: true,
            points: 20,
            assignee: "grace".into(),
        },
        Ticket {
            id: 3,
            open: true,
            points: 30,
            assignee: "linus".into(),
        },
    ];

    let sig_polls = Arc::new(AtomicUsize::new(0));
    let counted_signals = || {
        let p = sig_polls.clone();
        stream::poll_fn(move |_| {
            p.fetch_add(1, Ordering::SeqCst);
            Poll::<Option<()>>::Pending
        })
    };

    // 1. Refuse `order_by`, `skip`, `take`, and `group_by` upfront with zero signal polls.
    let ordered = Ticket::plan().order_by(|t| t.id);
    assert_eq!(
        watch_keyed_on(&rows, &ordered, |t: &&Ticket| t.id, counted_signals(), 16)
            .next()
            .await,
        Some(Err(KeyedError::UnsupportedPlan("order_by")))
    );

    let skipped = Ticket::plan().skip(1);
    assert_eq!(
        watch_keyed_on(&rows, &skipped, |t: &&Ticket| t.id, counted_signals(), 16)
            .next()
            .await,
        Some(Err(KeyedError::UnsupportedPlan("skip")))
    );

    let taken = Ticket::plan().take(1);
    assert_eq!(
        watch_keyed_on(&rows, &taken, |t: &&Ticket| t.id, counted_signals(), 16)
            .next()
            .await,
        Some(Err(KeyedError::UnsupportedPlan("take")))
    );

    let grouped = Ticket::plan()
        .group_by(|t| t.open)
        .select(|g| (g.key, g.count()));
    assert_eq!(
        watch_keyed_on(
            &rows,
            &grouped,
            |row: &(bool, u64)| row.0,
            counted_signals(),
            16,
        )
        .next()
        .await,
        Some(Err(KeyedError::UnsupportedPlan("group_by")))
    );

    assert_eq!(
        sig_polls.load(Ordering::SeqCst),
        0,
        "refused plans must drop signals without polling"
    );

    // 2. Valid projected plan with `WatchOnExt::watch_keyed_on`:
    //    `max_rows = 3` succeeds, `max_rows = 2` refuses overflow with `CapacityExceeded`.
    let plan = Ticket::plan()
        .query(|t| t.open)
        .select(|t| (t.id, t.points));
    let ok = (&rows)
        .watch_keyed_on(&plan, |r: &(u64, i64)| r.0, stream::empty::<()>(), 3)
        .await
        .unwrap();
    assert_eq!(
        ok,
        vec![KeyedChange::Baseline(vec![
            (1, (1, 10)),
            (2, (2, 20)),
            (3, (3, 30)),
        ])]
    );

    let overflow = (&rows)
        .watch_keyed_on(&plan, |r: &(u64, i64)| r.0, stream::empty::<()>(), 2)
        .await;
    assert_eq!(overflow, Err(KeyedError::CapacityExceeded { max_rows: 2 }));
}

#[test]
fn take_zero_poll_budget_fairness_mid_read_signal_retention_and_cancellation() {
    fn assert_send(_: &impl Send) {}

    // 1. `take(0)` never polls upstream at all.
    let polls = Arc::new(AtomicUsize::new(0));
    let polls_clone = polls.clone();
    let never_polled = stream::poll_fn(move |_| {
        polls_clone.fetch_add(1, Ordering::SeqCst);
        Poll::Ready(Some(Ok::<CompleteSnapshot<u64, i64>, ()>(
            CompleteSnapshot::new(vec![(1, 1)]),
        )))
    });
    let mut zero = KeyedChanges::new(never_polled, 8).take(0);
    assert_send(&zero);
    assert_eq!(zero.next().now_or_never(), Some(None));
    assert_eq!(polls.load(Ordering::SeqCst), 0);

    // 2. Poll-budget fairness: an infinite always-ready stream of unchanged snapshots yields
    //    `Poll::Pending` after bounded work instead of starving the executor.
    let repeat_polls = Arc::new(AtomicUsize::new(0));
    let rp = repeat_polls.clone();
    let infinite_unchanged = stream::poll_fn(move |_| {
        rp.fetch_add(1, Ordering::SeqCst);
        Poll::Ready(Some(Ok::<CompleteSnapshot<u64, i64>, ()>(
            CompleteSnapshot::new(vec![(1, 42)]),
        )))
    });
    let mut kc = KeyedChanges::new(infinite_unchanged, 8);
    assert_eq!(
        kc.next().now_or_never(),
        Some(Some(Ok(KeyedChange::Baseline(vec![(1, 42)]))))
    );
    repeat_polls.store(0, Ordering::SeqCst);
    let mut cx = Context::from_waker(Waker::noop());
    let next_poll = Pin::new(&mut kc).poll_next(&mut cx);
    assert!(
        matches!(next_poll, Poll::Pending),
        "always-ready unchanged stream must yield once poll budget expires"
    );
    assert!(
        repeat_polls.load(Ordering::SeqCst) <= 64,
        "must bound polls per tick, got {}",
        repeat_polls.load(Ordering::SeqCst)
    );

    // 3. Signal arriving WHILE an async refresh is in flight is retained and coalesced into one
    //    serialized follow-up refresh once the active read finishes (never overlapping two reads).
    let active_reads = Arc::new(AtomicUsize::new(0));
    let max_concurrent = Arc::new(AtomicUsize::new(0));
    let started_reads = Arc::new(AtomicUsize::new(0));
    let gates: Arc<Mutex<Vec<oneshot::Receiver<Vec<(u64, i64)>>>>> = Arc::new(Mutex::new(vec![]));
    let (tx1, rx1) = oneshot::channel();
    let (tx2, rx2) = oneshot::channel();
    gates.lock().unwrap().push(rx2);
    gates.lock().unwrap().push(rx1);

    let (mut sig_tx, sig_rx) = mpsc::channel::<()>(8);
    let ar = active_reads.clone();
    let mc = max_concurrent.clone();
    let sr = started_reads.clone();
    let g = gates.clone();

    let mut sub = watch_keyed_snapshots(sig_rx, 16, move || {
        sr.fetch_add(1, Ordering::SeqCst);
        let now_active = ar.fetch_add(1, Ordering::SeqCst) + 1;
        mc.fetch_max(now_active, Ordering::SeqCst);
        let rx = g.lock().unwrap().pop().expect("gate");
        let ar_done = ar.clone();
        async move {
            let rows = rx.await.unwrap();
            ar_done.fetch_sub(1, Ordering::SeqCst);
            Ok::<_, ()>(CompleteSnapshot::new(rows))
        }
    });
    assert_send(&sub);

    // Poll 1: starts read #1, which is Pending.
    assert!(sub.next().now_or_never().is_none());
    assert_eq!(started_reads.load(Ordering::SeqCst), 1);
    assert_eq!(active_reads.load(Ordering::SeqCst), 1);

    // Burst of 3 signals arrives while read #1 is still in flight, then signal stream closes!
    sig_tx.try_send(()).unwrap();
    sig_tx.try_send(()).unwrap();
    sig_tx.try_send(()).unwrap();
    drop(sig_tx);

    // Poll while read #1 is still pending: signals are drained and retained (`dirty = true`),
    // while read #2 does NOT start concurrently.
    assert!(sub.next().now_or_never().is_none());
    assert_eq!(started_reads.load(Ordering::SeqCst), 1);
    assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);

    // Complete read #1 -> delivers Baseline.
    tx1.send(vec![(1, 10)]).unwrap();
    assert_eq!(
        sub.next().now_or_never(),
        Some(Some(Ok(KeyedChange::Baseline(vec![(1, 10)]))))
    );

    // Next poll starts the single coalesced follow-up read #2 (even though `sig_tx` was closed!).
    assert!(sub.next().now_or_never().is_none());
    assert_eq!(started_reads.load(Ordering::SeqCst), 2);
    assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);

    // Complete read #2 -> delivers Batch, then stream terminates cleanly because `sig_tx` closed.
    tx2.send(vec![(1, 20)]).unwrap();
    assert_eq!(
        sub.next().now_or_never(),
        Some(Some(Ok(KeyedChange::Batch(vec![Delta::Modified {
            before: (1, 10),
            after: (1, 20),
        }]))))
    );
    assert_eq!(sub.next().now_or_never(), Some(None));

    // 4. Drop cancellation: dropping `KeyedChanges` immediately drops both in-flight read and
    //    the signal receiver.
    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let dropped_fut = Arc::new(AtomicBool::new(false));
    let (sig_tx2, sig_rx2) = mpsc::channel::<()>(2);
    let df = dropped_fut.clone();
    let mut sub2 = watch_keyed_snapshots(sig_rx2, 8, move || {
        let _flag = DropFlag(df.clone());
        async move {
            let _keep = _flag;
            std::future::pending::<Result<CompleteSnapshot<u64, i64>, ()>>().await
        }
    });
    assert!(sub2.next().now_or_never().is_none());
    assert!(!dropped_fut.load(Ordering::SeqCst));
    assert!(!sig_tx2.is_closed());
    drop(sub2);
    assert!(
        dropped_fut.load(Ordering::SeqCst),
        "dropping KeyedChanges must drop in-flight refresh future immediately"
    );
    assert!(
        sig_tx2.is_closed(),
        "dropping KeyedChanges must drop signal receiver immediately"
    );

    // Also verify `watch_on` still works and stays `Send`.
    let items = vec![Ticket {
        id: 1,
        open: true,
        points: 10,
        assignee: "ada".into(),
    }];
    let w = watch_on(&items, &Ticket::plan().count(), stream::empty::<()>());
    assert_send(&w);
    let collected: Vec<usize> = w.try_collect().now_or_never().unwrap().unwrap();
    assert_eq!(collected, vec![1]);
}

#[tokio::test]
async fn scalar_every_signal_vs_keyed_coalesce_pending_schedules() {
    use linqr::exec::AsyncAdapter;
    use linqr::ir::LogicalPlan;
    use linqr::query::{AsyncExecutor, Fetch, LinqSource};
    use linqr::question::{Measures, Question};
    use std::future::Future;

    #[derive(Clone)]
    struct YieldingCounterSource {
        reads: Arc<AtomicUsize>,
        yield_once: bool,
        constant_answer: Option<usize>,
    }

    impl LinqSource for YieldingCounterSource {
        type Entity = Ticket;
        type Family = AsyncAdapter;
    }

    impl AsyncExecutor for YieldingCounterSource {
        type Error = linqr::EvalError;
        type FetchFuture<Out: linqr::FromRow> =
            Pin<Box<dyn Future<Output = Result<Vec<Out>, linqr::EvalError>> + Send>>;
        type CountFuture = Pin<Box<dyn Future<Output = Result<usize, linqr::EvalError>> + Send>>;
        type AggregateFuture<Out: linqr::FromRow> =
            Pin<Box<dyn Future<Output = Result<Out, linqr::EvalError>> + Send>>;

        fn fetch_async<Out: linqr::FromRow>(
            self,
            _plan: LogicalPlan<Ticket>,
            _fetch: Fetch,
        ) -> Self::FetchFuture<Out> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn count_async(self, _plan: LogicalPlan<Ticket>) -> Self::CountFuture {
            Box::pin(async move {
                let n = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
                if self.yield_once {
                    tokio::task::yield_now().await;
                }
                Ok(self.constant_answer.unwrap_or(n))
            })
        }

        fn aggregate_async<Out: linqr::FromRow>(
            self,
            _question: Question<Ticket, Measures<Out>>,
        ) -> Self::AggregateFuture<Out> {
            Box::pin(async { unreachable!() })
        }
    }

    let q = Ticket::plan().count();

    // 1. Scalar `watch_on` with 3 ready signals + changing answer:
    //    ALWAYS performs 4 reads (1 initial + 1 per signal) whether immediately ready OR yielding!
    for yield_once in [false, true] {
        let reads = Arc::new(AtomicUsize::new(0));
        let src = YieldingCounterSource {
            reads: reads.clone(),
            yield_once,
            constant_answer: None,
        };
        let emitted = watch_on(src, &q, stream::iter([(), (), ()])).await.unwrap();
        assert_eq!(
            reads.load(Ordering::SeqCst),
            4,
            "watch_on must read 4 times (1 initial + 3 signals), yield_once={yield_once}"
        );
        assert_eq!(emitted, vec![1, 2, 3, 4]);
    }

    // 2. Scalar `watch_on` with equal answers still reads 4 times but suppresses to 1 emission!
    for yield_once in [false, true] {
        let reads = Arc::new(AtomicUsize::new(0));
        let src = YieldingCounterSource {
            reads: reads.clone(),
            yield_once,
            constant_answer: Some(7),
        };
        let emitted = watch_on(src, &q, stream::iter([(), (), ()])).await.unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 4);
        assert_eq!(emitted, vec![7]);
    }

    // 3. Keyed `watch_keyed_snapshots` with 3 ready signals:
    //    - Immediately ready futures: 4 reads, 4 emissions.
    //    - Yielding futures: signals arriving while active read is Pending coalesce into 1 follow-up
    //      read -> 2 reads, 2 emissions, observing the final state!
    let immediate_reads = Arc::new(AtomicUsize::new(0));
    let ir = immediate_reads.clone();
    let immediate_changes = watch_keyed_snapshots(stream::iter([(), (), ()]), 8, move || {
        let n = ir.fetch_add(1, Ordering::SeqCst) as i64 + 1;
        async move { Ok::<_, ()>(CompleteSnapshot::new(vec![(1u64, n)])) }
    })
    .await
    .unwrap();
    assert_eq!(immediate_reads.load(Ordering::SeqCst), 4);
    assert_eq!(immediate_changes.len(), 4);

    let pending_reads = Arc::new(AtomicUsize::new(0));
    let pr = pending_reads.clone();
    let pending_changes = watch_keyed_snapshots(stream::iter([(), (), ()]), 8, move || {
        let pr = pr.clone();
        async move {
            let n = pr.fetch_add(1, Ordering::SeqCst) as i64 + 1;
            tokio::task::yield_now().await;
            Ok::<_, ()>(CompleteSnapshot::new(vec![(1u64, n)]))
        }
    })
    .await
    .unwrap();
    assert_eq!(pending_reads.load(Ordering::SeqCst), 2);
    assert_eq!(
        pending_changes,
        vec![
            KeyedChange::Baseline(vec![(1, 1)]),
            KeyedChange::Batch(vec![Delta::Modified {
                before: (1, 1),
                after: (1, 2),
            }]),
        ]
    );
}

#[tokio::test]
async fn revision_semantics_regression_equal_gap_and_mixed_untagged() {
    // 1. 5 -> 5 with changed values is accepted; 5 -> 8 gap is accepted as complete current state;
    //    tagged(8) -> untagged(None) -> tagged(9) is accepted.
    let valid: Vec<Result<CompleteSnapshot<u64, i64>, ()>> = vec![
        Ok(CompleteSnapshot::with_revision(vec![(1, 10)], 5)),
        Ok(CompleteSnapshot::with_revision(vec![(1, 20)], 5)), // equal rev, changed value -> ok
        Ok(CompleteSnapshot::with_revision(vec![(1, 30)], 8)), // forward gap -> ok
        Ok(CompleteSnapshot::new(vec![(1, 40)])),              // untagged -> ok (keeps last rev 8)
        Ok(CompleteSnapshot::with_revision(vec![(1, 50)], 9)), // >= 8 -> ok
    ];
    let changes = KeyedChanges::new(stream::iter(valid), 8).await.unwrap();
    assert_eq!(changes.len(), 5);

    // 2. tagged(5) -> untagged(None) -> tagged(4) still refuses regression against last known 5!
    let mixed_regress: Vec<Result<CompleteSnapshot<u64, i64>, ()>> = vec![
        Ok(CompleteSnapshot::with_revision(vec![(1, 10)], 5)),
        Ok(CompleteSnapshot::new(vec![(1, 20)])),
        Ok(CompleteSnapshot::with_revision(vec![(1, 30)], 4)),
    ];
    let mut s = KeyedChanges::new(stream::iter(mixed_regress), 8);
    assert_eq!(s.next().await, Some(Ok(KeyedChange::Baseline(vec![(1, 10)]))));
    assert_eq!(
        s.next().await,
        Some(Ok(KeyedChange::Batch(vec![Delta::Modified {
            before: (1, 10),
            after: (1, 20),
        }])))
    );
    assert_eq!(
        s.next().await,
        Some(Err(KeyedError::StaleRevision {
            previous: 5,
            observed: 4,
        }))
    );
    assert_eq!(s.next().await, None);
}

#[test]
fn keyed_cdc_state_reconciles_suppresses_hidden_detects_gaps_and_enforces_limits() {
    let mut cdc = KeyedCdcState::<u64, i64>::new(3);
    assert!(!cdc.has_baseline());
    assert_eq!(cdc.last_revision(), None);

    // Calling apply_cdc_batch before any baseline reports HistoryLost explicitly.
    assert_eq!(
        cdc.apply_cdc_batch(1, [KeyedCdcOp::Entered(1, 10)]).unwrap(),
        KeyedCdcOutcome::HistoryLost {
            expected: 0,
            observed: 1,
        }
    );

    // Install baseline at revision 1.
    let base = cdc
        .reset_baseline(CompleteSnapshot::with_revision(vec![(42, 8), (43, 13)], 1))
        .unwrap();
    assert_eq!(base, KeyedChange::Baseline(vec![(42, 8), (43, 13)]));
    assert!(cdc.has_baseline());
    assert_eq!(cdc.len(), 2);

    // Hidden-field / no-op modification is suppressed while advancing revision.
    assert_eq!(
        cdc.apply_cdc_batch(
            2,
            [KeyedCdcOp::Modified {
                before_key: 42,
                after_key: 42,
                after_value: 8,
            }],
        )
        .unwrap(),
        KeyedCdcOutcome::Unchanged
    );
    assert_eq!(cdc.last_revision(), Some(2));

    // Enter + exit of same key in one batch cancels cleanly.
    assert_eq!(
        cdc.apply_cdc_batch(
            3,
            [KeyedCdcOp::Entered(99, 100), KeyedCdcOp::Exited(99)],
        )
        .unwrap(),
        KeyedCdcOutcome::Unchanged
    );

    // Key change emits Exited(old) before Entered(new) in deterministic order.
    let batch = cdc
        .apply_cdc_batch(
            4,
            [KeyedCdcOp::Modified {
                before_key: 42,
                after_key: 41,
                after_value: 9,
            }],
        )
        .unwrap();
    assert_eq!(
        batch,
        KeyedCdcOutcome::Batch(KeyedChange::Batch(vec![
            Delta::Exited((42, 8)),
            Delta::Entered((41, 9)),
        ]))
    );

    // Revision gap (4 -> 7) discards incremental state and explicitly reports HistoryLost.
    assert_eq!(
        cdc.apply_cdc_batch(7, [KeyedCdcOp::Entered(50, 20)]).unwrap(),
        KeyedCdcOutcome::HistoryLost {
            expected: 5,
            observed: 7,
        }
    );
    assert!(!cdc.has_baseline());
    assert_eq!(cdc.last_revision(), None);

    // Host recovers by installing a fresh complete baseline at revision 7.
    let recovered = cdc
        .reset_baseline(CompleteSnapshot::with_revision(vec![(41, 9), (43, 13)], 7))
        .unwrap();
    assert_eq!(recovered, KeyedChange::Baseline(vec![(41, 9), (43, 13)]));

    // Stale revision (7 -> 6) fails with StaleRevision and clears state.
    assert_eq!(
        cdc.apply_cdc_batch(6, []),
        Err(KeyedError::StaleRevision {
            previous: 7,
            observed: 6,
        })
    );
    assert!(!cdc.has_baseline());

    // Duplicate key refusal is atomic and clears state.
    cdc.reset_baseline(CompleteSnapshot::with_revision(vec![(1, 10)], 10))
        .unwrap();
    assert_eq!(
        cdc.apply_cdc_batch(11, [KeyedCdcOp::Entered(1, 20)]),
        Err(KeyedError::DuplicateKey)
    );
    assert!(!cdc.has_baseline());

    // Capacity overflow (max_rows = 3) is atomic and clears state.
    cdc.reset_baseline(CompleteSnapshot::with_revision(vec![(1, 10), (2, 20)], 12))
        .unwrap();
    assert_eq!(
        cdc.apply_cdc_batch(
            13,
            [KeyedCdcOp::Entered(3, 30), KeyedCdcOp::Entered(4, 40)],
        ),
        Err(KeyedError::CapacityExceeded { max_rows: 3 })
    );
    assert!(!cdc.has_baseline());
}

#[test]
fn snapshots_and_cdc_continue_one_ordered_view() {
    let mut state = KeyedCdcState::new(3);
    let snapshot = CompleteSnapshot::with_revision;
    assert_eq!(
        state.apply_snapshot(snapshot(vec![(3, 30), (1, 10)], 1)),
        Ok(Some(KeyedChange::Baseline(vec![(1, 10), (3, 30)])))
    );
    assert_eq!(
        state.apply_cdc_batch(2, [KeyedCdcOp::Entered(4, 40)]),
        Ok(KeyedCdcOutcome::Batch(KeyedChange::Batch(vec![
            Delta::Entered((4, 40))
        ])))
    );
    // A complete answer bridges revisions 3..6 and sees the preceding log edit.
    assert_eq!(
        state.apply_snapshot(snapshot(vec![(3, 33), (2, 20)], 7)),
        Ok(Some(KeyedChange::Batch(vec![
            Delta::Exited((1, 10)),
            Delta::Exited((4, 40)),
            Delta::Entered((2, 20)),
            Delta::Modified {
                before: (3, 30),
                after: (3, 33)
            },
        ])))
    );
    for revision in [7, 8] {
        assert_eq!(
            state.apply_snapshot(snapshot(vec![(2, 20), (3, 33)], revision)),
            Ok(None)
        );
        assert_eq!(state.last_revision(), Some(revision));
    }
    assert_eq!(
        state.apply_cdc_batch(9, [KeyedCdcOp::Exited(3)]),
        Ok(KeyedCdcOutcome::Batch(KeyedChange::Batch(vec![
            Delta::Exited((3, 33))
        ])))
    );
    assert_eq!(
        state.reset_baseline(snapshot(vec![(2, 20)], 9)),
        Ok(KeyedChange::Baseline(vec![(2, 20)]))
    );
}

#[test]
fn untagged_refresh_keeps_stale_check_but_cannot_anchor_cdc() {
    let mut state = KeyedCdcState::new(1);
    let tagged = |rev| CompleteSnapshot::with_revision(vec![(1, 10)], rev);
    state.reset_baseline(tagged(7)).unwrap();
    assert_eq!(
        state.apply_snapshot(CompleteSnapshot::new(vec![(1, 10)])),
        Ok(None)
    );
    assert!(state.has_baseline());
    assert_eq!(state.last_revision(), None);
    let mut stale = state.clone();
    assert_eq!(
        stale.apply_snapshot(tagged(6)),
        Err(KeyedError::StaleRevision {
            previous: 7,
            observed: 6
        })
    );
    assert!(!stale.has_baseline());
    let mut resumed = state.clone();
    assert_eq!(resumed.apply_snapshot(tagged(10)), Ok(None));
    assert_eq!(
        resumed.apply_cdc_batch(11, []),
        Ok(KeyedCdcOutcome::Unchanged)
    );
    for observed in [6, 8] {
        let mut untagged = state.clone();
        assert_eq!(
            untagged.apply_cdc_batch(observed, []),
            Ok(KeyedCdcOutcome::HistoryLost {
                expected: 0,
                observed
            })
        );
        assert!(!untagged.has_baseline());
    }
}

#[test]
fn invalid_complete_answers_after_cdc_discard_state_and_require_a_new_baseline() {
    let mut state = KeyedCdcState::new(2);
    let snapshot = CompleteSnapshot::with_revision;
    for (bad, error) in [
        (
            snapshot(vec![(1, 11), (1, 12)], 3),
            KeyedError::DuplicateKey,
        ),
        (
            snapshot(vec![(1, 11), (2, 20), (3, 30)], 3),
            KeyedError::CapacityExceeded { max_rows: 2 },
        ),
        (
            snapshot(vec![], 1),
            KeyedError::StaleRevision {
                previous: 2,
                observed: 1,
            },
        ),
    ] {
        assert_eq!(
            state.apply_snapshot(snapshot(vec![], 1)),
            Ok(Some(KeyedChange::Baseline(vec![])))
        );
        state
            .apply_cdc_batch(2, [KeyedCdcOp::Entered(1, 10)])
            .unwrap();
        assert_eq!(state.apply_snapshot(bad), Err(error));
        assert!(!state.has_baseline());
        assert!(state.is_empty());
        assert_eq!(state.last_revision(), None);
        assert_eq!(
            state.apply_cdc_batch(3, []),
            Ok(KeyedCdcOutcome::HistoryLost {
                expected: 0,
                observed: 3
            })
        );
    }
}

#[tokio::test]
async fn one_shot_baselines_and_unchanged_refreshes_do_not_clone_values() {
    #[derive(Debug, PartialEq)]
    struct Counted<'a>(&'a std::cell::Cell<usize>, u8);
    impl Clone for Counted<'_> {
        fn clone(&self) -> Self {
            self.0.set(self.0.get() + 1);
            Self(self.0, self.1)
        }
    }

    let clones = std::cell::Cell::new(0);
    let snapshot = |rev| CompleteSnapshot::with_revision(vec![(1, Counted(&clones, 1))], rev);
    let input = stream::iter([Ok::<_, ()>(snapshot(1))]);
    let changes = KeyedChanges::new(input, 1).take(1).await.unwrap();
    assert!(changes[0].is_baseline());
    assert_eq!(clones.get(), 0);
    let mut state = KeyedCdcState::new(1);
    state.reset_baseline(snapshot(1)).unwrap();
    assert_eq!(clones.get(), 1);
    assert_eq!(state.apply_snapshot(snapshot(2)), Ok(None));
    assert_eq!(clones.get(), 1);

    let update = |v| KeyedCdcOp::Modified {
        before_key: 1,
        after_key: 1,
        after_value: Counted(&clones, v),
    };
    assert_eq!(
        state.apply_cdc_batch(3, [update(1)]).unwrap(),
        KeyedCdcOutcome::Unchanged
    );
    assert_eq!(clones.get(), 1);
    state.apply_cdc_batch(4, [update(2)]).unwrap();
    assert_eq!(clones.get(), 2, "only the new value needs a second owner");
    state.apply_cdc_batch(5, [KeyedCdcOp::Exited(1)]).unwrap();
    assert_eq!(clones.get(), 2, "an exit moves the previous value");
}

#[test]
fn sparse_snapshot_moves_multiple_rows_and_keeps_the_next_log_consistent() {
    // Three upserts interleaved with retained rows, plus a final exit.
    // Four changes out of 24 exercise the sparse commit path.
    let rows: Vec<_> = (0..24).map(|k| (k, k)).collect();
    let mut state = KeyedCdcState::new(24);
    let mut view = BTreeMap::new();
    state
        .reset_baseline(CompleteSnapshot::with_revision(rows, 1))
        .unwrap()
        .apply(&mut view);
    let mut next: Vec<_> = (0..23).map(|k| (k, k)).collect();
    next[0].1 = 100;
    next[11].1 = 111;
    next.push((25, 125));
    next.reverse();
    let (expected, deltas) = reconcile_keyed(&view, next.clone(), 24).unwrap();
    let change = state
        .apply_snapshot(CompleteSnapshot::with_revision(next, 2))
        .unwrap()
        .unwrap();
    assert_eq!(change, KeyedChange::Batch(deltas));
    change.apply(&mut view);
    assert_eq!(view, expected);
    assert_eq!(
        state.apply_cdc_batch(3, [25, 11, 0].map(KeyedCdcOp::Exited)),
        Ok(KeyedCdcOutcome::Batch(KeyedChange::Batch(vec![
            Delta::Exited((0, 100)),
            Delta::Exited((11, 111)),
            Delta::Exited((25, 125)),
        ])))
    );
    assert_eq!(state.len(), 21);
    assert_eq!(
        state.apply_snapshot(CompleteSnapshot::with_revision(
            (1..23).filter(|k| *k != 11).map(|k| (k, k)).collect(),
            4,
        )),
        Ok(None)
    );
}

#[test]
fn cdc_capacity_and_collisions_follow_staged_membership() {
    use KeyedCdcOp::{Entered, Exited, Modified};
    let mut state = KeyedCdcState::new(2);
    state
        .reset_baseline(CompleteSnapshot::with_revision(vec![(1, 10), (2, 20)], 1))
        .unwrap();
    // Temporarily over capacity. A move can enter a key vacated earlier in this batch.
    let ops = [
        Entered(3, 30),
        Exited(2),
        Modified {
            before_key: 3,
            after_key: 2,
            after_value: 21,
        },
        Exited(1),
        Entered(1, 10),
    ];
    assert_eq!(
        state.apply_cdc_batch(2, ops),
        Ok(KeyedCdcOutcome::Batch(KeyedChange::Batch(vec![
            Delta::Modified {
                before: (2, 20),
                after: (2, 21)
            }
        ])))
    );
    let mut overflow = state.clone();
    assert_eq!(
        overflow.apply_cdc_batch(3, [Exited(1), Entered(3, 30), Entered(1, 11)]),
        Err(KeyedError::CapacityExceeded { max_rows: 2 })
    );
    assert!(!overflow.has_baseline());
    assert_eq!(
        state.apply_cdc_batch(
            3,
            [
                Exited(2),
                Entered(2, 22),
                Modified {
                    before_key: 1,
                    after_key: 2,
                    after_value: 11
                },
            ]
        ),
        Err(KeyedError::DuplicateKey)
    );
    assert!(!state.has_baseline());
}
