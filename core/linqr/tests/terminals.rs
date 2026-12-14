use linqr::prelude::*;
use std::collections::BTreeSet;
use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

fn noop_waker() -> Waker {
    fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
}

fn block_on_ready<F: IntoFuture>(fut: F) -> F::Output {
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut pinned = Box::pin(fut.into_future());
    match Pin::as_mut(&mut pinned).poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("in-memory LinqR future did not resolve immediately"),
    }
}

#[derive(Queryable, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Item {
    id: u64,
    name: String,
    score: i64,
    price: i64,
    qty: i64,
    active: bool,
}

#[cfg(feature = "policy")]
#[rules]
#[allow(dead_code)]
impl Item {
    #[must("PRICE_POS")]
    pub fn positive_price(&self) -> bool {
        self.price > 0
    }
}

fn sample_items() -> Vec<Item> {
    vec![
        Item {
            id: 10,
            name: "alpha".into(),
            score: 30,
            price: 25,
            qty: 2,
            active: true,
        },
        Item {
            id: 42,
            name: "beta".into(),
            score: 90,
            price: 15,
            qty: 4,
            active: true,
        },
        Item {
            id: 20,
            name: "gamma".into(),
            score: 10,
            price: -5,
            qty: 3,
            active: false,
        },
        Item {
            id: 30,
            name: "delta".into(),
            score: 30,
            price: 40,
            qty: 1,
            active: true,
        },
        Item {
            id: 50,
            name: "epsilon".into(),
            score: 70,
            price: 20,
            qty: 5,
            active: true,
        },
    ]
}

#[test]
fn exec_sync_run_and_zero_tokio_await_agree_across_all_terminals() {
    let items = sample_items();
    let slice = items.as_slice();

    // .all()
    let all_sync = items.query(|i| i.active).all().run().unwrap();
    let all_async = block_on_ready(async { slice.query(|i| i.active).all().await }).unwrap();
    assert_eq!(all_sync, all_async);

    // .one()
    let one_sync = items
        .query(|i| i.active)
        .order_by(|i| i.id)
        .one()
        .run()
        .unwrap();
    let one_async = block_on_ready(async {
        slice
            .query(|i| i.active)
            .order_by(|i| i.id)
            .one()
            .await
    })
    .unwrap();
    assert_eq!(one_sync, one_async);
    assert_eq!(one_sync.unwrap().id, 10);

    // .collect::<BTreeSet<_>>()
    let set_sync: BTreeSet<&Item> = items.query(|i| i.score >= 30).collect().run().unwrap();
    let set_async: BTreeSet<&Item> =
        block_on_ready(async { slice.query(|i| i.score >= 30).collect::<BTreeSet<_>>().await })
            .unwrap();
    assert_eq!(set_sync, set_async);
    assert_eq!(set_sync.len(), 4);

    // .count() & .exists()
    let count_sync = items.query(|i| i.active).count().run().unwrap();
    let count_async = block_on_ready(async { slice.query(|i| i.active).count().await }).unwrap();
    assert_eq!(count_sync, count_async);
    assert_eq!(count_sync, 4);

    let exists_sync = items.query(|i| !i.active).exists().run().unwrap();
    let exists_async = block_on_ready(async { slice.query(|i| !i.active).exists().await }).unwrap();
    assert_eq!(exists_sync, exists_async);
    assert!(exists_sync);

    // .sum(..) & .summarize(..)
    let sum_sync = items.query(|i| i.active).sum(|i| i.price * i.qty).run().unwrap();
    let sum_async =
        block_on_ready(async { slice.query(|i| i.active).sum(|i| i.price * i.qty).await }).unwrap();
    assert_eq!(sum_sync, sum_async);
    assert_eq!(sum_sync, 250);

    let summary_sync = items
        .query(|i| i.active)
        .summarize(|g| (g.count(), g.sum(|i| i.score), g.max(|i| i.price)))
        .run()
        .unwrap();
    let summary_async = block_on_ready(async {
        slice
            .query(|i| i.active)
            .summarize(|g| (g.count(), g.sum(|i| i.score), g.max(|i| i.price)))
            .await
    })
    .unwrap();
    assert_eq!(summary_sync, summary_async);
    assert_eq!(summary_sync, (4, 220, Some(40)));

    // .seek_after(..)
    let seek_sync = items
        .order_by(|i| (i.score.desc(), i.id))
        .seek_after(None, 2)
        .run()
        .unwrap();
    let seek_async = block_on_ready(async {
        slice
            .order_by(|i| (i.score.desc(), i.id))
            .seek_after(None, 2)
            .await
    })
    .unwrap();
    assert_eq!(seek_sync.items, seek_async.items);
    assert_eq!(
        seek_sync.items.iter().map(|i| i.id).collect::<Vec<_>>(),
        vec![42, 50]
    );

    // .ask(&question)
    let question = Item::plan().query(|i| i.score >= 70).order_by(|i| i.id).all();
    let exec_sync = items.ask(&question).run().unwrap();
    let exec_async = block_on_ready(async { slice.ask(&question).await }).unwrap();
    assert_eq!(exec_sync, exec_async);
    assert_eq!(
        exec_sync.iter().map(|i| i.id).collect::<Vec<_>>(),
        vec![42, 50]
    );

    // Also poll IntoFuture::into_future directly
    let direct = block_on_ready(items.query(|i| i.id == 42).one().into_future()).unwrap();
    assert_eq!(direct.unwrap().name, "beta");

    #[cfg(feature = "policy")]
    {
        let policy = Item::policy();
        let audit_sync = items.audit(&policy).run().unwrap();
        let audit_async = block_on_ready(async { slice.audit(&policy).await }).unwrap();
        assert_eq!(audit_sync, audit_async);
        assert_eq!(audit_sync.len(), 1);
        assert_eq!(audit_sync[0].0.id, 20);
        assert_eq!(audit_sync[0].1[0].code, "PRICE_POS");
    }
}

#[test]
fn report_and_reusable_lifecycle_monitor_track_success_error_and_cancel() {
    let items = sample_items();

    // Exec::report() sync & async
    let (rows_sync, report_sync) = items.query(|i| i.active).all().report().run().unwrap();
    let (rows_async, report_async) =
        block_on_ready(async { items.as_slice().query(|i| i.active).all().report().await })
            .unwrap();
    assert_eq!(rows_sync, rows_async);
    assert_eq!(report_sync.progress, report_async.progress);
    assert_eq!(report_sync.progress.yielded, 4);
    assert_eq!(report_sync.progress.seen, Some(5));
    assert!(report_sync.progress.is_finished());

    // LifecycleMonitor reused across heterogeneous query output types
    let mut starts = Vec::new();
    let mut finishes = Vec::new();
    let mut mon = LifecycleMonitor::new()
        .on_start(|facts| starts.push(facts))
        .on_finish(|report| finishes.push(report.progress.yielded));
    assert_eq!(mon.last_report(), None);

    let vec_out: Vec<&Item> = items.query(|i| i.active).all().monitor(&mut mon).run().unwrap();
    assert_eq!(vec_out.len(), 4);
    assert_eq!(mon.last_report().unwrap().progress.yielded, 4);

    let count_out: usize = items.query(|i| i.active).count().monitor(&mut mon).run().unwrap();
    assert_eq!(count_out, 4);
    assert_eq!(mon.last_report().unwrap().progress.yielded, 1);

    let sum_out: i64 = block_on_ready(async {
        items
            .as_slice()
            .query(|i| i.active)
            .sum(|i| i.score)
            .monitor(&mut mon)
            .await
    })
    .unwrap();
    assert_eq!(sum_out, 220);
    assert_eq!(mon.last_report().unwrap().progress.yielded, 1);
    drop(mon);

    assert_eq!(starts.len(), 3);
    assert_eq!(finishes, vec![4, 1, 1]);

    // on_error fires on DivisionByZero without on_finish or on_cancel
    let mut error_seen = None;
    let mut finished = false;
    let mut canceled = false;
    let err = vec![2i64, 0]
        .select(q!(|n| 10 / *n))
        .all()
        .monitor(
            Monitor::new()
                .on_error(|e, p| error_seen = Some((e.to_string(), p.yielded)))
                .on_finish(|_| finished = true)
                .on_cancel(|_| canceled = true),
        )
        .run()
        .unwrap_err();
    assert_eq!(err, EvalError::DivisionByZero);
    assert!(error_seen.is_some());
    assert_eq!(error_seen.unwrap().1, 1);
    assert!(!finished);
    assert!(!canceled);

    // Mid-stream drop of Rows fires on_cancel with exact partial yielded count
    let mut canceled_at = None;
    let mut finish_called = false;
    let mut error_called = false;
    {
        let mut cursor = items
            .order_by(|i| i.id)
            .rows()
            .monitor(
                Monitor::new()
                    .on_cancel(|p| canceled_at = Some(p.yielded))
                    .on_finish(|_| finish_called = true)
                    .on_error(|_, _| error_called = true),
            );
        assert_eq!(cursor.next_sync().unwrap().unwrap().id, 10);
        assert_eq!(cursor.next_sync().unwrap().unwrap().id, 20);
        assert_eq!(cursor.position(), 2);
    }
    assert_eq!(canceled_at, Some(2));
    assert!(!finish_called);
    assert!(!error_called);
}

#[test]
fn pull_first_rows_pages_and_async_try_for_each_work_and_cancel_on_user_error() {
    let items = sample_items();

    // rows.next().await
    let seen_next = block_on_ready(async {
        let mut rows = items.as_slice().order_by(|i| i.id).rows();
        let mut ids = Vec::new();
        while let Some(item) = rows.next().await? {
            ids.push(item.id);
        }
        assert!(rows.report().is_some());
        Ok::<_, PageError<EvalError>>(ids)
    })
    .unwrap();
    assert_eq!(seen_next, vec![10, 20, 30, 42, 50]);

    // rows.pages(3).next().await
    let paged = block_on_ready(async {
        let mut pages = items.as_slice().order_by(|i| i.id).rows().pages(3);
        let p1 = pages.next().await?.unwrap();
        let p2 = pages.next().await?.unwrap();
        let p3 = pages.next().await?;
        assert!(p3.is_none());
        assert_eq!(pages.position(), 5);
        assert_eq!(pages.percent(), Some(100));
        Ok::<_, PageError<EvalError>>((
            p1.iter().map(|i| i.id).collect::<Vec<_>>(),
            p2.iter().map(|i| i.id).collect::<Vec<_>>(),
        ))
    })
    .unwrap();
    assert_eq!(paged, (vec![10, 20, 30], vec![42, 50]));

    // rows.try_for_each(async |item| ...)
    let mut visited = Vec::new();
    let report = block_on_ready(
        items
            .as_slice()
            .query(|i| i.active)
            .order_by(|i| i.id)
            .rows()
            .try_for_each(async |item| {
                visited.push(item.id);
                Ok::<(), EvalError>(())
            }),
    )
    .unwrap();
    assert_eq!(visited, vec![10, 30, 42, 50]);
    assert_eq!(report.progress.yielded, 4);

    // Mid-loop user error cancels cleanly and fires on_cancel with exact yielded count
    let mut canceled_at = None;
    let mut finished = false;
    let mut errored = false;
    let mut partial = Vec::new();
    let loop_err = block_on_ready(
        items
            .as_slice()
            .order_by(|i| i.id)
            .rows()
            .monitor(
                Monitor::new()
                    .on_cancel(|p| canceled_at = Some(p.yielded))
                    .on_finish(|_| finished = true)
                    .on_error(|_, _| errored = true),
            )
            .try_for_each(async |item| {
                partial.push(item.id);
                if partial.len() == 2 {
                    return Err(EvalError::DivisionByZero);
                }
                Ok::<(), EvalError>(())
            }),
    )
    .unwrap_err();
    assert_eq!(loop_err, PageError::Source(EvalError::DivisionByZero));
    assert_eq!(partial, vec![10, 20]);
    assert_eq!(canceled_at, Some(2));
    assert!(!finished);
    assert!(!errored);
}

#[test]
fn find_supports_u64_refs_string_keys_and_custom_key_attributes() {
    #[derive(Queryable, Debug, PartialEq)]
    struct User {
        #[linqr(key)]
        username: String,
        role: String,
    }

    #[derive(Queryable, Debug, PartialEq)]
    struct Account {
        #[linqr(key)]
        code: u64,
        tier: i64,
    }

    let items = sample_items();
    let key_ref = 42u64;
    assert_eq!(items.find(42).run().unwrap().unwrap().name, "beta");
    assert_eq!(items.find(&key_ref).run().unwrap().unwrap().name, "beta");
    assert!(items.query(|i| !i.active).find(42).run().unwrap().is_none());

    let find_q = Item::plan().find(42);
    assert_eq!(
        items.ask(&find_q).run().unwrap(),
        block_on_ready(items.as_slice().ask(&find_q)).unwrap()
    );

    let users = vec![
        User {
            username: "alice".into(),
            role: "admin".into(),
        },
        User {
            username: "bob".into(),
            role: "viewer".into(),
        },
    ];
    assert_eq!(users.find("alice").run().unwrap().unwrap().role, "admin");
    assert!(users.find("charlie").run().unwrap().is_none());

    let user_q = User::plan().find("bob");
    assert_eq!(users.ask(&user_q).run().unwrap().unwrap().role, "viewer");

    let accounts = vec![
        Account { code: 100, tier: 1 },
        Account { code: 200, tier: 3 },
    ];
    assert_eq!(accounts.find(200).run().unwrap().unwrap().tier, 3);
    assert_eq!(accounts.find(&100).run().unwrap().unwrap().tier, 1);
}

#[test]
fn every_and_none_match_frontends_vacuous_truth_short_circuit_and_null_semantics() {
    #[derive(Queryable, Debug)]
    struct ScoreRow {
        id: u64,
        score: Option<i64>,
        divisor: i64,
    }

    // Vacuous truth on empty slice (both frontends + detached Plan Questions)
    let empty: &[ScoreRow] = &[];
    let every_plain_q = ScoreRow::plan().every(|r| r.score > Some(0));
    let every_macro_q = ScoreRow::plan().every(q!(|r| r.score > Some(0)));
    assert_eq!(every_plain_q.describe(), every_macro_q.describe());
    let none_plain_q = ScoreRow::plan().none(|r| r.score > Some(0));
    let none_macro_q = ScoreRow::plan().none(q!(|r| r.score > Some(0)));
    assert_eq!(none_plain_q.describe(), none_macro_q.describe());

    assert!(empty.every(|r| r.score > Some(0)).run().unwrap());
    assert!(empty.every(q!(|r| r.score > Some(0))).run().unwrap());
    assert!(empty.ask(&every_plain_q).run().unwrap());
    assert!(empty.none(|r| r.score > Some(0)).run().unwrap());
    assert!(empty.none(q!(|r| r.score > Some(0))).run().unwrap());
    assert!(empty.ask(&none_plain_q).run().unwrap());

    // Strict two-valued Option<i64> None handling: None > Some(0) is false
    let only_none = [ScoreRow {
        id: 1,
        score: None,
        divisor: 1,
    }];
    assert!(!only_none.every(|r| r.score > Some(0)).run().unwrap());
    assert!(!only_none.every(q!(|r| r.score > Some(0))).run().unwrap());
    assert!(!only_none.ask(&every_macro_q).run().unwrap());

    assert!(only_none.none(|r| r.score > Some(0)).run().unwrap());
    assert!(only_none.none(q!(|r| r.score > Some(0))).run().unwrap());
    assert!(only_none.ask(&none_macro_q).run().unwrap());

    // Early counterexample / witness rejection before hitting a later division by zero
    let short_circuit = [
        ScoreRow {
            id: 1,
            score: Some(5),
            divisor: 2,
        },
        ScoreRow {
            id: 2,
            score: Some(10),
            divisor: 0,
        },
    ];
    assert_eq!(
        short_circuit.every(q!(|r| 10 / r.divisor > 10)).run(),
        Ok(false)
    );
    assert_eq!(
        short_circuit.none(q!(|r| 10 / r.divisor > 1)).run(),
        Ok(false)
    );
    assert_eq!(
        short_circuit
            .query(|r| r.id >= 1)
            .every(|r| r.score > Some(0))
            .run(),
        Ok(true)
    );
    assert_eq!(
        short_circuit
            .query(|r| r.id >= 1)
            .none(|r| r.score < Some(0))
            .run(),
        Ok(true)
    );
}

#[test]
fn top_and_bottom_agree_across_frontends_and_detached_plans() {
    let items = sample_items();

    // .top(3, |x| x.score) & .top(3, q!(|x| x.price * x.qty))
    let top_plain = items.top(3, |x| x.score).run().unwrap();
    let top_q = items.top(3, q!(|x| x.score)).run().unwrap();
    let top_plan = Item::plan().top(3, q!(|x| x.score));
    assert_eq!(top_plain, top_q);
    assert_eq!(top_plain, items.ask(&top_plan).run().unwrap());
    assert_eq!(
        top_plain.iter().map(|i| i.id).collect::<Vec<_>>(),
        vec![42, 50, 10]
    );

    let top_expr_plain = items.top(3, |x| x.price * x.qty).run().unwrap();
    let top_expr_q = items.top(3, q!(|x| x.price * x.qty)).run().unwrap();
    assert_eq!(top_expr_plain, top_expr_q);
    assert_eq!(
        top_expr_plain.iter().map(|i| i.id).collect::<Vec<_>>(),
        vec![50, 42, 10]
    );

    // .bottom(2, |x| (x.score, x.id))
    let bottom_plain = items.bottom(2, |x| (x.score, x.id)).run().unwrap();
    let bottom_q = items.bottom(2, q!(|x| (x.score, x.id))).run().unwrap();
    let bottom_plan = Item::plan().bottom(2, |x| (x.score, x.id));
    assert_eq!(bottom_plain, bottom_q);
    assert_eq!(bottom_plain, items.ask(&bottom_plan).run().unwrap());
    assert_eq!(
        bottom_plain.iter().map(|i| i.id).collect::<Vec<_>>(),
        vec![20, 10]
    );
}

#[test]
fn a_query_run_without_a_terminal_returns_the_rows_all_returns() {
    let items = sample_items();

    // Whole rows, after a filter and a sort.
    let named = items.query(|x| x.score >= 70).order_by(|x| x.id).all().run().unwrap();
    let direct = items.query(|x| x.score >= 70).order_by(|x| x.id).run().unwrap();
    let awaited = block_on_ready(items.query(|x| x.score >= 70).order_by(|x| x.id)).unwrap();
    assert_eq!(direct, named);
    assert_eq!(awaited, named);
    assert_eq!(direct.iter().map(|i| i.id).collect::<Vec<_>>(), vec![42, 50]);

    // A projection, from either frontend.
    let pairs = items
        .query(|x| x.score >= 70)
        .order_by(|x| x.id)
        .select(|x| (x.id, x.name))
        .run()
        .unwrap();
    let pairs_q = items
        .query(q!(|x| x.score >= 70))
        .order_by(q!(|x| x.id))
        .select(q!(|x| (x.id, x.name)))
        .run()
        .unwrap();
    assert_eq!(pairs, pairs_q);
    assert_eq!(pairs, vec![(42, "beta".to_string()), (50, "epsilon".to_string())]);

    // A computed value, and the same question saved from a detached plan.
    let prices = items.select(|x| x.price + 10).run().unwrap();
    let prices_q = block_on_ready(items.select(q!(|x| x.price + 10))).unwrap();
    let saved = Item::plan().select(q!(|x| x.price + 10)).all();
    assert_eq!(prices, prices_q);
    assert_eq!(prices, items.ask(&saved).run().unwrap());
    assert_eq!(prices, vec![35, 25, 5, 50, 30]);

    // A window is part of the query, so the direct form returns the window.
    let first_two = items.order_by(|x| x.id).take(2).run().unwrap();
    assert_eq!(first_two, items.order_by(|x| x.id).take(2).all().run().unwrap());
    assert_eq!(first_two.len(), 2);

    // A failing row is reported the same way.
    let failing = items.select(|x| x.price / (x.qty - x.qty)).run();
    assert_eq!(failing, items.select(|x| x.price / (x.qty - x.qty)).all().run());
    assert!(failing.is_err());

    // A monitor or a report attaches to the same fetch.
    let mut seen = Vec::new();
    let (ids, report) = items
        .query(|x| x.score >= 70)
        .order_by(|x| x.id)
        .select(|x| x.id)
        .monitor(Monitor::new().on_item(|id: &u64, _| seen.push(*id)))
        .report()
        .run()
        .unwrap();
    assert_eq!((ids.as_slice(), seen.as_slice()), (&[42, 50][..], &[42, 50][..]));
    let (named_ids, named_report) = items
        .query(|x| x.score >= 70)
        .order_by(|x| x.id)
        .select(|x| x.id)
        .all()
        .report()
        .run()
        .unwrap();
    let (reported_ids, direct_report) = items
        .query(|x| x.score >= 70)
        .order_by(|x| x.id)
        .select(|x| x.id)
        .report()
        .run()
        .unwrap();
    assert_eq!((&ids, &reported_ids), (&named_ids, &named_ids));
    assert_eq!(report.progress, named_report.progress);
    assert_eq!(direct_report.progress, named_report.progress);

    // Groups in memory follow the same rule.
    let groups = items.group_by(|x| x.active).run().unwrap();
    let groups_named = items.group_by(|x| x.active).all().run().unwrap();
    let groups_awaited = block_on_ready(items.group_by(|x| x.active)).unwrap();
    assert_eq!(groups, groups_named);
    assert_eq!(groups, groups_awaited);
    let counts = items.group_by(|x| x.active).select(|g| (g.key, g.count())).run().unwrap();
    assert_eq!(
        counts,
        items.group_by(|x| x.active).select(|g| (g.key, g.count())).all().run().unwrap()
    );
}
