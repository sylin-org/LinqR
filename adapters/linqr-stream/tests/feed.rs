use futures_channel::mpsc;
use futures_util::{stream, task::noop_waker_ref, FutureExt};
use linqr::{prelude::*, watch::RunFacts};
use linqr_stream::{Feed, FeedError};
use std::future::{Future, IntoFuture};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

#[derive(Queryable)]
struct Event {
    id: u64,
    visible: bool,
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
    let watch = Feed::new(rx)
        .take(3)
        .query(|event| event.visible)
        .select(q!(|event| event.id))
        .on_start(|facts| starts.lock().unwrap().push(facts))
        .on_each(|id| items.lock().unwrap().push(id))
        .on_percent(|percent| percents.lock().unwrap().push(percent));

    let mut run = Box::pin(assert_send(watch.into_future()));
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
    let Poll::Ready(Ok(progress)) = run.as_mut().poll(&mut cx) else {
        panic!("the feed should finish after three arrivals");
    };
    assert!(tx.is_closed());
    assert_eq!(*items.lock().unwrap(), [17, 4]);
    assert_eq!(*starts.lock().unwrap(), [RunFacts::stream()]);
    assert_eq!(progress.facts, RunFacts::stream());
    assert_eq!(progress.seen, Some(3));
    assert_eq!(progress.yielded, 2);
    assert_eq!(progress.percent(), None);
    assert!(percents.lock().unwrap().is_empty());
}

#[test]
fn dropping_a_pending_watch_disconnects_a_live_sender() {
    let (tx, rx) = mpsc::channel::<Event>(1);
    let mut run = Box::pin(Feed::new(rx).take(1).on_each(|_| {}).into_future());
    assert!(run
        .as_mut()
        .poll(&mut Context::from_waker(noop_waker_ref()))
        .is_pending());
    assert!(!tx.is_closed());
    drop(run);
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
        .on_each(|event| ids.push(event.id));
    assert!(run.into_future().now_or_never().unwrap().is_ok());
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
        .on_each(|_| {});
    assert!(zero.into_future().now_or_never().unwrap().is_ok());

    let sorted = Feed::new(never_poll())
        .take(2)
        .order_by(|event| event.id)
        .on_each(|_| {});
    assert!(matches!(
        sorted.into_future().now_or_never(),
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
    let mut run = Box::pin(
        Feed::new(rx)
            .select(q!(|reading| reading.value))
            .on_each(|_| panic!("invalid data reached the callback"))
            .into_future(),
    );
    assert!(matches!(
        run.as_mut()
            .poll(&mut Context::from_waker(noop_waker_ref())),
        Poll::Ready(Err(FeedError::Evaluation(EvalError::NonFiniteFloat)))
    ));
    assert!(tx.is_closed());
}

#[test]
fn named_plan_matches_the_collection_oracle_through_both_frontends() {
    let rows = [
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
    let expected = rows.as_slice().apply(&inline).to_vec();
    assert_eq!(expected, [3, 2]);

    for plan in [inline, explicit] {
        let mut results = Vec::new();
        let run = Feed::new(stream::iter(rows.iter().map(|row| row.duplicate())))
            .apply(&plan)
            .on_each(|id| results.push(id));
        assert!(run.into_future().now_or_never().unwrap().is_ok());
        assert_eq!(results, expected);
    }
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
            .on_each(|_| panic!())
            .into_future(),
    );
    let wake = Arc::new(WakeCount::default());
    let waker = Waker::from(wake.clone());
    assert!(run
        .as_mut()
        .poll(&mut Context::from_waker(&waker))
        .is_pending());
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

    let events = vec![
        OrderEvent { id: 1, tenant: 99, amount: 500 },
        OrderEvent { id: 2, tenant: 42, amount: 10 },
        OrderEvent { id: 3, tenant: 42, amount: 25 },
        OrderEvent { id: 4, tenant: 99, amount: 900 },
        OrderEvent { id: 5, tenant: 42, amount: 40 },
    ];
    let make_stream = || {
        stream::iter(events.iter().map(|e| OrderEvent {
            id: e.id,
            tenant: e.tenant,
            amount: e.amount,
        }))
    };

    // 1. Scoped `.all()`, `.or(|_| true)` isolation, `.count()`, `.sum()`, `.summarize()`:
    let scoped_ids: Vec<u64> = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .query(|e| e.amount > 100)
        .or(|_| true)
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
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(count, 2);

    let sum = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .sum(|e| e.amount)
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(sum, 75);

    let summary = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .summarize(|g| (g.count(), g.sum(|e| e.amount)))
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(summary, (3, 75));

    // 2. `.one()` and `.exists()` short-circuit on an unbounded stream after 1 match:
    let infinite = stream::iter((1u64..).map(|id| OrderEvent {
        id,
        tenant: if id % 3 == 0 { 42 } else { 99 },
        amount: id as i64 * 10,
    }));
    let first: Option<OrderEvent> = Feed::new(infinite)
        .scoped(|e| e.tenant == 42)
        .one()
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
            .now_or_never()
            .unwrap()
            .unwrap()
    );

    // 3. Live stream micro-batch `.paging()`:
    let mut pager = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .select(|e| (e.id, e.amount))
        .paging();
    assert_eq!(
        pager.pull(2).now_or_never().unwrap().unwrap(),
        Some(vec![(2, 10), (3, 25)])
    );
    assert_eq!(pager.position(), 2);
    assert_eq!(
        pager.pull(2).now_or_never().unwrap().unwrap(),
        Some(vec![(5, 40)])
    );
    assert_eq!(pager.position(), 3);
    assert_eq!(pager.pull(2).now_or_never().unwrap().unwrap(), None);

    // 4. Unified whole-stream aggregates (`min`, `max`, `avg`, 5-measure `summarize`) and zero-poll `UnsupportedGroup` refusal:
    let min_amt = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .min(|e| e.amount)
        .now_or_never()
        .unwrap()
        .unwrap();
    let max_amt = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .max(|e| e.amount)
        .now_or_never()
        .unwrap()
        .unwrap();
    let avg_amt = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .avg(|e| e.amount)
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(min_amt, Some(10));
    assert_eq!(max_amt, Some(40));
    assert_eq!(avg_amt, Some(25.0));

    let five = Feed::new(make_stream())
        .scoped(|e| e.tenant == 42)
        .summarize(|g| (
            g.count(),
            g.sum(|e| e.amount),
            g.min(|e| e.amount),
            g.max(|e| e.amount),
            g.avg(|e| e.amount),
        ))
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
        .select(|g| (g.key, g.count()))
        .all()
        .into_future()
        .now_or_never()
        .unwrap();
    assert_eq!(grouped_err, Err(FeedError::UnsupportedGroup));
    assert_eq!(polls.load(Ordering::SeqCst), 0);
}
