use futures_channel::mpsc;
use futures_util::{FutureExt, StreamExt, TryStreamExt, stream, task::noop_waker_ref};
use linqr::prelude::*;
use linqr_stream::{Feed, FeedError, Follow};
use std::future::{Future, IntoFuture};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
struct Event {
    id: u64,
    visible: bool,
}

#[tokio::test]
async fn first_on_a_feed_stops_at_the_first_permitted_arrival() {
    let feed = || {
        Feed::new(
            stream::iter([
                Event {
                    id: 1,
                    visible: false,
                },
                Event {
                    id: 2,
                    visible: true,
                },
            ])
            .chain(stream::poll_fn(|_| panic!("read past the first match"))),
        )
    };
    assert_eq!(feed().first().await.unwrap().unwrap().id, 1);
    assert_eq!(
        feed()
            .scoped(|e| e.visible)
            .first()
            .await
            .unwrap()
            .unwrap()
            .id,
        2
    );
}

#[test]
fn callback_failure_stops_at_the_delivered_row_and_cancels_once() {
    #[derive(Debug)]
    enum SaveError {
        Read,
        Write,
    }
    impl From<FeedError> for SaveError {
        fn from(_: FeedError) -> Self {
            Self::Read
        }
    }

    let reads = AtomicUsize::new(0);
    let delivered = Mutex::new(Vec::new());
    let cancelled = Mutex::new(Vec::new());
    let incoming = stream::poll_fn(|_| {
        let index = reads.fetch_add(1, Ordering::Relaxed);
        assert!(index < 3, "polled past the failed write");
        Poll::Ready(Some(Event {
            id: 7,
            visible: index != 1,
        }))
    });
    let query = Feed::new(incoming)
        .query(Event::rule(|e| e.visible).test())
        .select(|e| e.id);
    let handler = query.with_total().observe(
        Monitor::new()
            .on_progress(|p| assert_eq!(p.output_percent(), None))
            .on_finish(|_| panic!("a failed write is not exhaustion"))
            .on_error(|_, _| panic!("the source did not fail"))
            .on_cancel(|p| cancelled.lock().unwrap().push(p.yielded)),
    );
    let run = handler.try_for_each(async |id| {
        let mut ids = delivered.lock().unwrap();
        ids.push(id);
        if ids.len() == 2 {
            return Err(SaveError::Write);
        }
        Ok(())
    });
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    assert!(matches!(run.now_or_never(), Some(Err(SaveError::Write))));
    assert_eq!(reads.load(Ordering::Relaxed), 3);
    assert_eq!(delivered.into_inner().unwrap(), [7, 7]);
    assert_eq!(cancelled.into_inner().unwrap(), [2]);
}

#[test]
fn a_page_does_not_prefetch_and_an_unopened_consumer_does_not_poll() {
    fn assert_send<T: Send>(_: T) {}
    let reads = Arc::new(AtomicUsize::new(0));
    let arrivals = || {
        let reads = reads.clone();
        Feed::new(stream::poll_fn(move |_| {
            let id = reads.fetch_add(1, Ordering::Relaxed) as u64;
            Poll::Ready(Some(Event { id, visible: true }))
        }))
    };
    let ids = Event::plan().select(|e| e.id);
    let observed = AtomicUsize::new(0);
    assert_send(
        ids.on(arrivals())
            .on_progress(|_| {
                observed.fetch_add(1, Ordering::Relaxed);
            })
            .for_each(async |_| {}),
    );
    assert_eq!(observed.load(Ordering::Relaxed), 0);
    assert!(matches!(
        ids.on(arrivals()).chunks(0),
        Err(PageError::ZeroSize)
    ));
    let mut pages = ids.on(arrivals()).chunks(2).unwrap();
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    assert_eq!(
        pages.next().now_or_never().unwrap().unwrap(),
        Some(vec![0, 1])
    );
    drop(pages);
    assert_eq!(reads.load(Ordering::Relaxed), 2);
}

#[test]
fn capture_refusal_never_opens_or_polls_a_feed() {
    let never_poll = || stream::poll_fn(|_| -> Poll<Option<Event>> { panic!("unexpected poll") });
    let predicate = |event: &EventProxy| {
        (0..=linqr::ir::MAX_DECISIONS_PER_PROBE)
            .filter(|_| event.id >= 1)
            .count()
            > 2
    };
    let plan = Event::rule(predicate);
    let refused = FeedError::Evaluation(EvalError::Capture(CaptureError::DecisionsPerProbe));
    // A failed capture can have no stages. Applying it to an existing scope
    // must refuse the run before asking the stream for even its first row.
    let permit = Permit::from(plan.clone());
    let scoped = || {
        Feed::new(never_poll())
            .scoped(|event| event.visible)
            .under(&permit)
    };
    let layered = Feed::new(never_poll())
        .under(&Permit::unrestricted())
        .under(&permit);
    for result in [
        layered
            .count()
            .into_future()
            .now_or_never()
            .unwrap()
            .map(|_| ()),
        scoped()
            .count()
            .into_future()
            .now_or_never()
            .unwrap()
            .map(|_| ()),
        scoped()
            .all()
            .into_future()
            .now_or_never()
            .unwrap()
            .map(|_| ()),
    ] {
        assert!(matches!(result, Err(linqr::guard::GuardedError::Source(e)) if e == refused));
    }
    assert_eq!(
        Feed::new(never_poll())
            .query(plan.test())
            .take(0)
            .count()
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(refused.clone())
    );
    assert_eq!(
        Feed::new(never_poll())
            .query(plan.test())
            .at_least(0)
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(refused.clone())
    );
    assert_eq!(
        Feed::new(never_poll())
            .under(&plan)
            .count()
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(refused.clone())
    );
    assert_eq!(
        Feed::new(stream::empty())
            .query(plan.test())
            .exists()
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(refused.clone())
    );
    assert_eq!(
        Feed::new(never_poll())
            .query(plan.test())
            .sum(|event| event.id)
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(refused.clone())
    );

    let errored = std::sync::atomic::AtomicBool::new(false);
    let mon = Monitor::new()
        .on_item(|_: &Event, _| panic!("a refused query never yields items"))
        .on_finish(|_| panic!("a refused query never finishes"))
        .on_error(|_, _| errored.store(true, std::sync::atomic::Ordering::Relaxed));
    let mut rows = Feed::new(never_poll())
        .query(plan.test())
        .observe(mon)
        .stream();
    assert_eq!(
        rows.next().now_or_never().unwrap(),
        Err(linqr::PageError::Source(refused.clone()))
    );
    assert!(errored.load(std::sync::atomic::Ordering::Relaxed));

    let mut pages = Feed::new(never_poll())
        .query(plan.test())
        .select(|event| event.id)
        .chunks(1)
        .unwrap();
    assert!(matches!(
        pages.next().now_or_never().unwrap(),
        Err(PageError::Source(error)) if error == refused
    ));
}

#[test]
fn channel_delivers_while_open_and_detaches_on_a_limit_before_a_filter() {
    fn assert_send<F: Send>(future: F) -> F {
        future
    }

    let (mut tx, rx) = mpsc::channel::<Event>(1);
    let items = Mutex::new(Vec::new());
    let percents = Mutex::new(Vec::new());
    let starts = Mutex::new(Vec::new());
    let rows = Feed::new(rx)
        .take(3)
        .query(|event| event.visible)
        .select(q!(|event| event.id))
        .observe(
            Monitor::new()
                .on_start(|facts| starts.lock().unwrap().push(facts))
                .on_item(|id, _| items.lock().unwrap().push(*id))
                .on_percent(|percent| percents.lock().unwrap().push(percent)),
        );

    let mut run = Box::pin(assert_send(
        rows.try_for_each(async |_| Ok::<_, FeedError>(())),
    ));
    let mut cx = Context::from_waker(noop_waker_ref());
    assert!(starts.lock().unwrap().is_empty());
    assert!(run.as_mut().poll(&mut cx).is_pending());
    tx.try_send(Event {
        id: 17,
        visible: true,
    })
    .unwrap();
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert_eq!(*items.lock().unwrap(), [17]);
    assert!(!tx.is_closed());

    tx.try_send(Event {
        id: 4,
        visible: true,
    })
    .unwrap();
    assert!(run.as_mut().poll(&mut cx).is_pending());
    assert_eq!(*items.lock().unwrap(), [17, 4]);

    tx.try_send(Event {
        id: 9,
        visible: false,
    })
    .unwrap();
    let Poll::Ready(Ok(report)) = run.as_mut().poll(&mut cx) else {
        panic!("the feed should finish after three arrivals");
    };
    assert!(tx.is_closed());
    assert_eq!(*items.lock().unwrap(), [17, 4]);
    assert_eq!(*starts.lock().unwrap(), [RunFacts::stream()]);
    assert_eq!(report.progress.facts, RunFacts::stream());
    assert_eq!(report.progress.seen, Some(3));
    assert_eq!(report.progress.yielded, 2);
    assert_eq!(report.progress.percent(), None);
    assert!(percents.lock().unwrap().is_empty());
}

#[test]
fn moving_a_pending_handle_preserves_a_non_unpin_observer_and_its_lifecycle() {
    use std::cell::RefCell;
    use std::marker::PhantomPinned;
    use std::pin::Pin;

    struct Log<'a>(&'a RefCell<Vec<&'static str>>, PhantomPinned);
    impl Observe<usize> for Log<'_> {
        fn on_start(&mut self, _: RunFacts) {
            self.0.borrow_mut().push("start");
        }
        fn on_finish(&mut self, _: RunReport) {
            self.0.borrow_mut().push("finish");
        }
        fn on_cancel(&mut self, _: Progress) {
            self.0.borrow_mut().push("cancel");
        }
    }

    let events = RefCell::new(Vec::new());
    let start = || {
        let (tx, rx) = mpsc::channel::<Event>(1);
        let run = Feed::new(rx)
            .observe(Log(&events, PhantomPinned))
            .count()
            .into_future();
        (tx, run)
    };
    drop(start());
    assert!(events.borrow().is_empty());

    let mut cx = Context::from_waker(Waker::noop());
    let (tx, mut run) = start();
    assert!(Pin::new(&mut run).poll(&mut cx).is_pending());
    let mut moved = run;
    assert!(Pin::new(&mut moved).poll(&mut cx).is_pending());
    drop(tx);
    assert!(matches!(
        Pin::new(&mut moved).poll(&mut cx),
        Poll::Ready(Ok((0, _)))
    ));
    drop(moved);
    assert_eq!(*events.borrow(), ["start", "finish"]);

    let (tx, mut run) = start();
    assert!(Pin::new(&mut run).poll(&mut cx).is_pending());
    drop(run);
    assert!(tx.is_closed());
    assert_eq!(*events.borrow(), ["start", "finish", "start", "cancel"]);
}

#[test]
fn dropping_a_pending_cursor_disconnects_a_live_sender_and_cancels_monitor() {
    let (tx, rx) = mpsc::channel::<Event>(1);
    let mut canceled = false;
    {
        let mut rows = Feed::new(rx)
            .take(1)
            .observe(Monitor::new().on_cancel(|_| canceled = true))
            .stream();
        let mut run = Box::pin(rows.next());
        assert!(
            run.as_mut()
                .poll(&mut Context::from_waker(noop_waker_ref()))
                .is_pending()
        );
        assert!(!tx.is_closed());
    }
    assert!(canceled);
    assert!(tx.is_closed());
}

#[test]
fn natural_close_completes_after_delivering_queued_events() {
    let (mut tx, rx) = mpsc::channel(1);
    tx.try_send(Event {
        id: 12,
        visible: true,
    })
    .unwrap();
    drop(tx);
    let mut ids = Vec::new();
    let run = Feed::new(rx)
        .query(q!(|event| event.visible))
        .observe(Monitor::new().on_item(|event: &Event, _| ids.push(event.id)))
        .for_each(async |_| {});
    assert!(run.now_or_never().unwrap().is_ok());
    assert_eq!(ids, [12]);
}

#[test]
fn zero_limit_and_sort_do_not_poll_upstream() {
    let never_poll = || {
        stream::poll_fn(|_| -> Poll<Option<Event>> {
            panic!("the stream should be detached without polling")
        })
    };
    let zero = Feed::new(never_poll())
        .query(q!(|event| event.visible))
        .take(0)
        .for_each(async |_| {});
    assert!(zero.now_or_never().unwrap().is_ok());

    let sorted = Feed::new(never_poll())
        .take(2)
        .order_by(|event| event.id)
        .all()
        .into_future();
    assert!(matches!(
        sorted.now_or_never(),
        Some(Err(FeedError::UnsupportedSort))
    ));
}

#[test]
fn evaluation_error_disconnects_a_live_sender() {
    #[derive(Queryable)]
    struct Measurement {
        value: f64,
    }

    let (mut tx, rx) = mpsc::channel::<Measurement>(1);
    tx.try_send(Measurement { value: f64::NAN }).unwrap();
    let mut rows = Feed::new(rx)
        .select(q!(|reading| reading.value))
        .observe(Monitor::new().on_item(|_, _| panic!("invalid data reached the callback")))
        .stream();
    assert!(matches!(
        rows.next().now_or_never(),
        Some(Err(linqr::PageError::Source(FeedError::Evaluation(
            EvalError::NonFiniteFloat
        ))))
    ));
    drop(rows);
    assert!(tx.is_closed());
}

#[test]
fn named_plan_matches_the_collection_oracle_through_both_frontends() {
    let rows = vec![
        Event {
            id: 7,
            visible: false,
        },
        Event {
            id: 6,
            visible: true,
        },
        Event {
            id: 5,
            visible: false,
        },
        Event {
            id: 3,
            visible: true,
        },
        Event {
            id: 2,
            visible: true,
        },
        Event {
            id: 8,
            visible: true,
        },
    ];
    let inline = Plan::<Event>::new()
        .query(|event| event.visible)
        .skip(1)
        .take(2)
        .select(|event| event.id);
    let explicit = Plan::<Event>::new()
        .query(q!(|event| event.visible))
        .skip(1)
        .take(2)
        .select(q!(|event| event.id));
    let expected = inline.on(&rows).all().unwrap();
    assert_eq!(expected, [3, 2]);
    assert_eq!(inline.on(&rows).count().unwrap(), 2);

    for plan in [inline, explicit] {
        let results = plan
            .on(Feed::new(stream::iter(
                rows.iter().map(|row| row.duplicate()),
            )))
            .all()
            .into_future()
            .now_or_never()
            .unwrap()
            .unwrap();
        assert_eq!(results, expected);
    }
}

#[test]
fn collection_decodes_each_arrival_before_asking_for_more() {
    use linqr::{AsyncExecutor, Fetch};

    // A destination can reject a valid scalar. A second poll would hide the
    // decode error behind an unrelated upstream failure or an infinite wait.
    struct Reject;
    impl FromRow for Reject {
        const WIDTH: usize = 1;
        fn try_from_row(_: &mut dyn Iterator<Item = Scalar>) -> Result<Self, DecodeError> {
            Err(DecodeError::new("rejected first row"))
        }
    }
    for fetch in [Fetch::All, Fetch::First] {
        let first = stream::iter([Event {
            id: 7,
            visible: true,
        }]);
        let feed = Feed::new(first.chain(stream::pending()));
        let plan = Event::plan().select(|e| e.id);
        let result = feed
            .fetch_async::<Reject>(plan.into(), fetch)
            .now_or_never();
        assert!(
            matches!(result, Some(Err(FeedError::Evaluation(EvalError::Decode(e))))
            if e == DecodeError::new("rejected first row"))
        );
    }
}

#[test]
fn collecting_selected_rows_yields_and_keeps_the_partial_result() {
    let input = (0..257).map(|id| Event { id, visible: true });
    let fetch = Feed::new(stream::iter(input))
        .select(|e| e.id)
        .all()
        .into_future();
    fn assert_send(_: &impl Send) {}
    assert_send(&fetch);
    let mut pending = std::pin::pin!(fetch);
    assert!(pending.as_mut().now_or_never().is_none());
    let rows = (0..=257)
        .find_map(|_| pending.as_mut().now_or_never())
        .expect("a ready finite feed must make progress")
        .unwrap();
    assert_eq!(rows, (0..257).collect::<Vec<_>>());
}

#[test]
fn continuously_ready_local_stream_yields_and_wakes_the_runner() {
    #[derive(Default)]
    struct WakeCount(AtomicUsize);
    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let seen = std::rc::Rc::new(std::cell::Cell::new(0));
    let producer = seen.clone();
    let source = stream::poll_fn(move |_| {
        assert!(
            producer.get() < 10_000,
            "the future should yield during a burst"
        );
        producer.set(producer.get() + 1);
        Poll::Ready(Some(Event {
            id: 0,
            visible: false,
        }))
    });
    let mut run = Box::pin(
        Feed::new(source)
            .query(|event| event.visible)
            .all()
            .into_future(),
    );
    let wake = Arc::new(WakeCount::default());
    let waker = Waker::from(wake.clone());
    assert!(
        run.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    assert!(seen.get() > 0);
    assert_eq!(wake.0.load(Ordering::Relaxed), 1);
}

#[test]
fn feed_supports_scoped_async_terminals_sums_and_micro_batch_paging() {
    #[derive(Queryable, Debug, PartialEq, Eq)]
    struct OrderEvent {
        id: u64,
        tenant: u64,
        amount: i64,
    }

    let events = [
        OrderEvent {
            id: 1,
            tenant: 99,
            amount: 500,
        },
        OrderEvent {
            id: 2,
            tenant: 42,
            amount: 10,
        },
        OrderEvent {
            id: 3,
            tenant: 42,
            amount: 25,
        },
        OrderEvent {
            id: 4,
            tenant: 99,
            amount: 900,
        },
        OrderEvent {
            id: 5,
            tenant: 42,
            amount: 40,
        },
    ];
    let make_stream = || {
        stream::iter(events.iter().map(|e| OrderEvent {
            id: e.id,
            tenant: e.tenant,
            amount: e.amount,
        }))
    };

    let allowed = Permit::from(OrderEvent::rule(|e| e.tenant == 42));
    let narrowed = allowed.and(&Permit::from(OrderEvent::rule(|e| e.amount >= 25)));
    let total = Feed::new(make_stream())
        .under(&allowed)
        .under(&narrowed)
        .take(1)
        .sum(|e| e.amount * 2)
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(total, 50);

    // 1. Scoped `.all()`, `.query(|_| true)` isolation, `.count()`, `.sum()`, `.aggregate()`:
    let scoped_ids: Vec<u64> = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .query(|_| true)
        .take(2)
        .select(|e| e.id)
        .all()
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(scoped_ids, vec![2, 3]);

    let count = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .query(|e| e.amount >= 25)
        .count()
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(count, 2);

    let sum = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .sum(|e| e.amount)
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(sum, 75);

    let summary = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .aggregate(|g| (g.count(), g.amount.sum()))
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(summary, (3, 75));

    // 2. `.first()` and `.exists()` short-circuit on an unbounded stream after 1 match:
    let infinite = stream::iter((1u64..).map(|id| OrderEvent {
        id,
        tenant: if id % 3 == 0 { 42 } else { 99 },
        amount: id as i64 * 10,
    }));
    let first: Option<OrderEvent> = Feed::new(infinite)
        .scoped(|e| e.tenant == 42)
        .ask(&OrderEvent::plan().first())
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(first.unwrap().id, 3);

    let infinite_exists = stream::iter((1u64..).map(|id| OrderEvent {
        id,
        tenant: 42,
        amount: id as i64,
    }));
    assert!(
        Feed::new(infinite_exists)
            .query(|e| e.id == 5)
            .exists()
            .into_future()
            .now_or_never()
            .unwrap()
            .unwrap()
    );

    // 3. Live stream micro-batch `.chunks(2)`:
    let mut pages = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .select(|e| (e.id, e.amount))
        .chunks(2)
        .unwrap();
    assert_eq!(
        pages.next().now_or_never().unwrap().unwrap(),
        Some(vec![(2, 10), (3, 25)])
    );
    assert_eq!(pages.position(), 2);
    assert_eq!(
        pages.next().now_or_never().unwrap().unwrap(),
        Some(vec![(5, 40)])
    );
    assert_eq!(pages.position(), 3);
    assert_eq!(pages.next().now_or_never().unwrap().unwrap(), None);

    // 4. Unified whole-stream aggregates (`min`, `max`, `avg`, 5-measure `aggregate`) and zero-poll `UnsupportedGroup` refusal:
    let min_amt = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .min(|e| e.amount)
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    let max_amt = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .max(|e| e.amount)
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    let avg_amt = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .avg(|e| e.amount)
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(min_amt, Some(10));
    assert_eq!(max_amt, Some(40));
    assert_eq!(avg_amt, Some(25.0));

    let five = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .aggregate(|g| {
            (
                g.count(),
                g.amount.sum(),
                g.amount.min(),
                g.amount.max(),
                g.amount.avg(),
            )
        })
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(five, (3, 75, Some(10), Some(40), Some(25.0)));

    let polls = Arc::new(AtomicUsize::new(0));
    let polls_probe = polls.clone();
    let unpolled = stream::poll_fn(move |_| {
        polls_probe.fetch_add(1, Ordering::SeqCst);
        Poll::Ready(Some(OrderEvent {
            id: 1,
            tenant: 42,
            amount: 10,
        }))
    });
    let grouped_err: Result<Vec<(u64, u64)>, FeedError> = Feed::new(unpolled)
        .group_by(|e| e.tenant)
        .select(|g| (g.key(), g.count()))
        .all()
        .into_future()
        .now_or_never()
        .unwrap();
    assert_eq!(grouped_err, Err(FeedError::UnsupportedGroup));
    assert_eq!(polls.load(Ordering::SeqCst), 0);
}

#[test]
fn distinct_and_joins_refuse_without_polling_upstream() {
    #[derive(Queryable, Debug, PartialEq)]
    struct LeftRow {
        id: u64,
        amount: i64,
    }

    #[derive(Queryable, Debug)]
    struct RightRow {
        left_id: u64,
        qty: i64,
    }

    let polls = Arc::new(AtomicUsize::new(0));
    let counted_left = || {
        let p = polls.clone();
        stream::poll_fn(move |_| {
            p.fetch_add(1, Ordering::SeqCst);
            Poll::Ready(Some(LeftRow { id: 1, amount: 10 }))
        })
    };
    let counted_right = || {
        let p = polls.clone();
        stream::poll_fn(move |_| {
            p.fetch_add(1, Ordering::SeqCst);
            Poll::Ready(Some(RightRow { left_id: 1, qty: 2 }))
        })
    };

    // 1. `.distinct()` returns `UnsupportedDistinct` (distinct from `UnsupportedGroup`) on 0 polls:
    assert_eq!(
        Feed::new(counted_left())
            .select(|r| r.id)
            .distinct()
            .all()
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(FeedError::UnsupportedDistinct)
    );
    assert_eq!(
        Feed::new(counted_left())
            .scoped(|r| r.amount > 0)
            .distinct()
            .count()
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(FeedError::UnsupportedDistinct)
    );
    assert_eq!(
        Feed::new(counted_left())
            .select(|r| r.id)
            .distinct()
            .observe(Monitor::new().on_item(|_, _| panic!("distinct must refuse before polling")))
            .for_each(async |_| {})
            .now_or_never()
            .unwrap(),
        Err(FeedError::UnsupportedDistinct)
    );
    let mut distinct_pages = Feed::new(counted_left())
        .select(|r| r.id)
        .distinct()
        .chunks(4)
        .unwrap();
    assert_eq!(
        distinct_pages.next().now_or_never().unwrap(),
        Err(PageError::Source(FeedError::UnsupportedDistinct))
    );
    assert!(
        FeedError::UnsupportedDistinct
            .to_string()
            .contains("distinct")
    );

    // Terminal dispatch drops both inputs and returns an immediate refusal.
    let (tx_l, rx_l) = mpsc::channel::<LeftRow>(1);
    let (tx_r, rx_r) = mpsc::channel::<RightRow>(1);
    let joined = Feed::new(rx_l).join(Feed::new(rx_r).on(|l, r| l.id == r.left_id));
    assert!(!tx_l.is_closed());
    assert!(!tx_r.is_closed());
    let sum = joined.sum(|l, _| l.amount);
    assert!(
        tx_l.is_closed(),
        "sum must release the left stream at dispatch"
    );
    assert!(
        tx_r.is_closed(),
        "sum must release the right stream at dispatch"
    );
    assert_eq!(
        sum.into_future().now_or_never(),
        Some(Err(FeedError::UnsupportedJoin))
    );

    let refused = async {
        Feed::new(counted_left())
            .join(Feed::new(counted_right()).on(|l, r| l.id == r.left_id))
            .sum(|l, _| l.amount)
            .await
    };
    assert_eq!(
        refused.now_or_never(),
        Some(Err(FeedError::UnsupportedJoin))
    );
    assert_eq!(
        Feed::new(counted_left())
            .join(Feed::new(counted_right()).on(|l, r| l.id == r.left_id))
            .count()
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(FeedError::UnsupportedJoin)
    );
    assert_eq!(
        Feed::new(counted_left())
            .join(Feed::new(counted_right()).on(|l, r| l.id == r.left_id))
            .exists()
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(FeedError::UnsupportedJoin)
    );

    // Projected `FeedJoined<Pair<..>>` across all terminal families:
    let make_joined = || {
        Feed::new(counted_left())
            .scoped(|l| l.amount > 0)
            .join(Feed::new(counted_right()).on(|l, r| l.id == r.left_id))
            .select(|l, r| (l.id, l.amount, r.qty))
    };
    assert_eq!(
        make_joined().all().into_future().now_or_never().unwrap(),
        Err(FeedError::UnsupportedJoin)
    );
    assert_eq!(
        make_joined().first().into_future().now_or_never().unwrap(),
        Err(FeedError::UnsupportedJoin)
    );
    assert_eq!(
        make_joined().count().into_future().now_or_never().unwrap(),
        Err(FeedError::UnsupportedJoin)
    );
    assert_eq!(
        make_joined().exists().into_future().now_or_never().unwrap(),
        Err(FeedError::UnsupportedJoin)
    );
    assert_eq!(
        make_joined()
            .at_least(1)
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(FeedError::UnsupportedJoin)
    );
    assert_eq!(
        make_joined()
            .exactly(1)
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(FeedError::UnsupportedJoin)
    );
    assert_eq!(
        make_joined()
            .sum(|row| row.1)
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(FeedError::UnsupportedJoin)
    );
    assert_eq!(
        make_joined()
            .aggregate(|g| (g.count(), g.1.sum()))
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(FeedError::UnsupportedJoin)
    );
    assert_eq!(
        make_joined()
            .observe(Monitor::new().on_item(|_, _| panic!("join must refuse before polling")))
            .for_each(async |_| {})
            .now_or_never()
            .unwrap(),
        Err(FeedError::UnsupportedJoin)
    );
    let mut joined_pages = make_joined().chunks(4).unwrap();
    assert_eq!(
        joined_pages.next().now_or_never().unwrap(),
        Err(PageError::Source(FeedError::UnsupportedJoin))
    );

    // Relationship-filtered feeds also release both inputs when the terminal is dispatched.
    let (tx_wl, rx_wl) = mpsc::channel::<LeftRow>(1);
    let (tx_wr, rx_wr) = mpsc::channel::<RightRow>(1);
    let rel = Feed::new(rx_wl).with(Feed::new(rx_wr).on(|l, r| l.id == r.left_id));
    assert!(!tx_wl.is_closed());
    assert!(!tx_wr.is_closed());
    let rows = rel.all().into_future();
    assert!(
        tx_wl.is_closed(),
        "collection must release the left stream at dispatch"
    );
    assert!(
        tx_wr.is_closed(),
        "collection must release the right stream at dispatch"
    );
    assert_eq!(
        rows.now_or_never().unwrap(),
        Err(FeedError::UnsupportedJoin)
    );

    let make_without = || {
        Feed::new(counted_left()).scoped(|l| l.id > 0).without(
            Feed::new(counted_right())
                .scoped(|r| r.qty > 0)
                .on(|l, r| l.id == r.left_id),
        )
    };
    assert_eq!(
        make_without().count().into_future().now_or_never().unwrap(),
        Err(FeedError::UnsupportedJoin)
    );
    assert_eq!(
        make_without()
            .exists()
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(FeedError::UnsupportedJoin)
    );
    assert_eq!(
        make_without()
            .at_least(1)
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(FeedError::UnsupportedJoin)
    );
    assert_eq!(
        make_without()
            .sum(|l| l.amount)
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(FeedError::UnsupportedJoin)
    );
    assert_eq!(
        make_without()
            .observe(Monitor::new().on_item(|_, _| panic!("without must refuse before polling")))
            .for_each(async |_| {})
            .now_or_never()
            .unwrap(),
        Err(FeedError::UnsupportedJoin)
    );
    let mut rel_pages = make_without().chunks(4).unwrap();
    assert_eq!(
        rel_pages.next().now_or_never().unwrap(),
        Err(PageError::Source(FeedError::UnsupportedJoin))
    );

    assert!(FeedError::UnsupportedJoin.to_string().contains("join"));
    assert_eq!(polls.load(Ordering::SeqCst), 0);
}

#[test]
fn feed_supports_decimal_aggregates_overflow_and_string_contains() {
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct InvoiceEvent {
        id: u64,
        memo: String,
        tag: Option<String>,
        amount: Decimal,
    }

    let events = vec![
        InvoiceEvent {
            id: 1,
            memo: "RUSH: café order".into(),
            tag: Some("vip-west".into()),
            amount: Decimal::new(1250, 2), // 12.5
        },
        InvoiceEvent {
            id: 2,
            memo: "standard shipment".into(),
            tag: None,
            amount: Decimal::new(750, 2), // 7.5
        },
        InvoiceEvent {
            id: 3,
            memo: "RUSH: priority".into(),
            tag: Some("vip-east".into()),
            amount: Decimal::new(2000, 2), // 20
        },
    ];
    let make_stream = || stream::iter(events.clone());

    // `.contains(..)` in streaming filters & projections (both unadorned and `q!`):
    let rush_ids_inline: Vec<u64> = Feed::new(make_stream())
        .query(|e| e.memo.contains("RUSH"))
        .select(|e| e.id)
        .all()
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    let rush_ids_q: Vec<u64> = Feed::new(make_stream())
        .query(q!(|e| e.memo.contains("RUSH")))
        .select(q!(|e| e.id))
        .all()
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(rush_ids_inline, vec![1, 3]);
    assert_eq!(rush_ids_q, vec![1, 3]);

    let contains_proj: Vec<(u64, bool)> = Feed::new(make_stream())
        .select(q!(|e| (e.id, e.memo.contains("café"))))
        .all()
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(contains_proj, vec![(1, true), (2, false), (3, false)]);

    // Single-pass O(1)-memory Decimal aggregates: sum, min, max, avg, aggregate
    let total = Feed::new(make_stream())
        .sum(|e| e.amount)
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(total, Decimal::new(40, 0));

    let min_val = Feed::new(make_stream())
        .min(q!(|e| e.amount))
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    let max_val = Feed::new(make_stream())
        .max(|e| e.amount)
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    let avg_val = Feed::new(make_stream())
        .query(|e| e.memo.contains("RUSH"))
        .avg(|e| e.amount)
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(min_val, Some(Decimal::new(75, 1)));
    assert_eq!(max_val, Some(Decimal::new(20, 0)));
    assert_eq!(avg_val, Some(16.25));

    let summary = Feed::new(make_stream())
        .scoped(|e| e.memo.contains("RUSH"))
        .aggregate(|g| {
            (
                g.count(),
                g.amount.sum(),
                g.amount.min(),
                g.amount.max(),
                g.amount.avg(),
            )
        })
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(
        summary,
        (
            2,
            Decimal::new(325, 1),
            Some(Decimal::new(125, 1)),
            Some(Decimal::new(20, 0)),
            Some(16.25),
        )
    );

    // Decimal sum overflow returns `FeedError::Evaluation(EvalError::ArithmeticOverflow)` and drops sender:
    let max_dec = Decimal::try_new(Decimal::MAX_MANTISSA, 0).unwrap();
    let (mut tx, rx) = mpsc::channel::<InvoiceEvent>(2);
    tx.try_send(InvoiceEvent {
        id: 1,
        memo: "a".into(),
        tag: None,
        amount: max_dec,
    })
    .unwrap();
    tx.try_send(InvoiceEvent {
        id: 2,
        memo: "b".into(),
        tag: None,
        amount: Decimal::ONE,
    })
    .unwrap();
    let overflow = Feed::new(rx)
        .sum(|e| e.amount)
        .into_future()
        .now_or_never()
        .unwrap();
    assert_eq!(
        overflow,
        Err(FeedError::Evaluation(EvalError::ArithmeticOverflow))
    );
    assert!(tx.is_closed());
}

#[test]
fn signed_and_unsigned_associative_sum_finalization_checks_range() {
    #[derive(Queryable, Clone)]
    struct Balance {
        signed: i64,
        unsigned: u64,
    }

    // Canceling `i64::MAX + i64::MAX + (-i64::MAX)` fits in `i64` via `i128` accumulation,
    // whereas `i64::MAX + 1` overflows on `AggregateAcc::finish()`.
    let canceling = vec![
        Balance {
            signed: i64::MAX,
            unsigned: 1,
        },
        Balance {
            signed: i64::MAX,
            unsigned: 2,
        },
        Balance {
            signed: -i64::MAX,
            unsigned: 3,
        },
    ];
    let signed_total = Feed::new(stream::iter(canceling.clone()))
        .sum(|b| b.signed)
        .into_future()
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(signed_total, i64::MAX);
    assert_eq!(canceling.sum(|b| b.signed).unwrap(), signed_total);

    let signed_overflow = vec![
        Balance {
            signed: i64::MAX,
            unsigned: 0,
        },
        Balance {
            signed: 1,
            unsigned: 0,
        },
    ];
    assert_eq!(
        Feed::new(stream::iter(signed_overflow))
            .sum(|b| b.signed)
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(FeedError::Evaluation(EvalError::ArithmeticOverflow))
    );

    let unsigned_overflow = vec![
        Balance {
            signed: 0,
            unsigned: u64::MAX,
        },
        Balance {
            signed: 0,
            unsigned: 1,
        },
    ];
    assert_eq!(
        Feed::new(stream::iter(unsigned_overflow))
            .sum(|b| b.unsigned)
            .into_future()
            .now_or_never()
            .unwrap(),
        Err(FeedError::Evaluation(EvalError::ArithmeticOverflow))
    );
}

#[test]
fn watch_owns_its_question_and_accepts_a_pinned_signal_stream() {
    fn assert_send(_: &impl Send) {}

    let items = vec![Event {
        id: 1,
        visible: true,
    }];
    let polls = AtomicUsize::new(0);
    let (tx, rx) = futures_channel::oneshot::channel::<()>();
    let signals = stream::once(async {
        polls.fetch_add(1, Ordering::Relaxed);
        rx.await.unwrap()
    });
    let mut answers = (&items).follow(signals).count();
    assert_send(&answers);
    assert_eq!(answers.next().now_or_never(), Some(Some(Ok(1))));
    assert_eq!(polls.load(Ordering::Relaxed), 0);
    assert!(answers.next().now_or_never().is_none());

    // Moving the subscription between polls leaves the signal future in place.
    let mut moved = answers;
    tx.send(()).unwrap();
    assert_eq!(moved.next().now_or_never(), Some(None));
    assert_eq!(polls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn rolling_changes_and_signal_driven_follow_deliver_distinct_answers() {
    let items = vec![
        Event {
            id: 1,
            visible: true,
        },
        Event {
            id: 2,
            visible: false,
        },
        Event {
            id: 3,
            visible: true,
        },
    ];
    let count_q = Event::plan().query(|e| e.visible).count();
    assert_eq!(items.ask(&count_q).unwrap(), 2);

    // 1. Rolling answers from a single pass through a Feed:
    let rolling: Vec<usize> = Feed::new(stream::iter(items.clone()))
        .running()
        .ask(&count_q)
        .try_collect()
        .await
        .unwrap();
    assert_eq!(rolling, vec![1, 2]);

    // Awaiting the changes of a replayed feed collects the same answers, with no stream import.
    assert_eq!(
        Feed::replay(items.clone()).running().ask(&count_q).await,
        Ok(rolling.clone())
    );
    assert_eq!(
        Feed::replay(items.clone())
            .running()
            .ask(&count_q)
            .take(1)
            .await,
        Ok(vec![1])
    );
    let failing = Event::plan().sum(|e| e.id - 2);
    assert!(
        Feed::replay(items.clone())
            .running()
            .ask(&failing)
            .await
            .is_err()
    );

    // 2. Signal-driven `follow` only re-evaluates on initial subscription + explicit signal:
    let (mut sig_tx, sig_rx) = mpsc::channel::<()>(4);
    let mut watched = (&items).follow(sig_rx).ask(&count_q);
    assert_eq!(watched.next().await, Some(Ok(2)));
    // Still pending until an explicit invalidation signal arrives:
    assert!(watched.next().now_or_never().is_none());
    // Send a signal; answer is still `2`, so `Changes` suppresses the duplicate and waits again:
    sig_tx.try_send(()).unwrap();
    assert!(watched.next().now_or_never().is_none());
    drop(sig_tx);
    assert_eq!(watched.next().await, None);

    // 3. `Follow::follow` on a cloneable sync source with pre-queued signals:
    let all_q = Event::plan().query(|e| e.visible).all();
    let answers: Vec<Vec<&Event>> = (&items)
        .follow(stream::iter([(), ()]))
        .ask(&all_q)
        .try_collect()
        .await
        .unwrap();
    assert_eq!(
        answers,
        vec![vec![
            &Event {
                id: 1,
                visible: true
            },
            &Event {
                id: 3,
                visible: true
            },
        ]]
    );
}

#[test]
fn dropping_waits_preserves_filtered_input_and_partial_pages() {
    let input = stream::iter((1..=65).map(|id| Event {
        id,
        visible: id == 65,
    }));
    let mut rows = Feed::new(input)
        .query(|e| e.visible)
        .select(|e| e.id)
        .stream();
    assert!(rows.next().now_or_never().is_none());
    assert_eq!(rows.next().now_or_never(), Some(Ok(Some(65))));
    assert_eq!(rows.next().now_or_never(), Some(Ok(None)));
    assert_eq!(rows.report().unwrap().progress.seen, Some(65));

    let (mut tx, rx) = mpsc::channel::<Event>(4);
    let mut rows = Feed::new(rx).select(|e| e.id).stream();
    for id in 1..=3 {
        tx.try_send(Event { id, visible: true }).unwrap();
    }
    assert!(rows.pull(4).now_or_never().is_none());
    assert_eq!(rows.position(), 0);
    assert_eq!(rows.pull(2).now_or_never(), Some(Ok(Some(vec![1, 2]))));
    assert_eq!(rows.next().now_or_never(), Some(Ok(Some(3))));
    assert_eq!(rows.position(), 3);
    drop(rows);
    assert!(tx.is_closed());
}
