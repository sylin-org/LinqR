use futures_util::{stream, StreamExt, TryStreamExt};
use linqr::prelude::*;
use linqr::rows::{AsyncCursor, RowSource};
use linqr_jsondoc::JsonDoc;
use linqr_sqlite::Sqlite;
use linqr_stream::{Changes, Feed, WatchOnExt};
use std::convert::Infallible;
use std::future::{Future, Ready};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

#[derive(Queryable)]
struct Ticket {
    id: i64,
    open: bool,
    points: i64,
}

fn tickets() -> Vec<Ticket> {
    [0, 8, 0, 3, 99]
        .into_iter()
        .enumerate()
        .map(|(id, points)| Ticket {
            id: id as i64,
            open: id != 4,
            points,
        })
        .collect()
}

#[tokio::test]
async fn detached_questions_reuse_native_terminals() -> anyhow::Result<()> {
    let rows = tickets();
    let db = Sqlite::in_memory()?;
    let table_owned = db.create_table::<Ticket>()?;
    db.insert(&rows)?;
    let table = &table_owned;

    let open = Ticket::plan().query(|t| t.open);
    let dashboard = open
        .clone()
        .summarize(|g| (g.count(), g.sum(|t| t.points), g.avg(|t| t.points)));
    let cost = open.clone().sum(q!(|t| t.points));
    assert_eq!(rows.exec(&cost).run()?, 11);
    assert_eq!(table.exec(&cost).await?, 11);
    assert_eq!((&table.scoped(|t| t.id < 2)).exec(&cost).await?, 8);
    assert_eq!(table.exec(&dashboard).await?, (4, 11, Some(2.75)));
    assert_eq!(rows.exec(&dashboard).run()?, table.exec(&dashboard).await?);
    assert_eq!(Feed::new(stream::iter(tickets())).exec(&cost).await?, 11);
    assert_eq!(table.exec(&open.clone().count()).await?, 4);
    assert!(table.exec(&open.clone().exists()).await?);
    assert!(rows.exec(&open.clone().at_least(4)).run()?);
    assert!(!table.exec(&open.clone().is_unique()).await?);
    assert_eq!(rows.exec(&open.clone().min(|t| t.points)).run()?, Some(0));
    assert_eq!(rows.exec(&open.clone().max(|t| t.points)).run()?, Some(8));

    let unique = open.clone().take(4).is_unique();
    assert_eq!(table.explain(&unique)?.logical, unique.describe());
    let enough = open.clone().at_least(2);
    assert_eq!(table.explain(&enough)?.logical, enough.describe());
    let explanation = table.explain(&cost)?;
    assert!(
        explanation.logical.contains("sum(points)"),
        "{}",
        explanation.logical
    );
    assert_eq!(
        table.explain(&open.clone().count())?.logical,
        open.clone().count().describe()
    );
    assert_eq!(
        table.explain(&open.clone().exists())?.logical,
        open.exists().describe()
    );
    let checked = Ticket::plan().select(|t| t.points / t.id).count();
    assert_eq!(rows.exec(&checked).run(), Err(EvalError::DivisionByZero));
    assert!(table.exec(&checked).await.is_err());
    Ok(())
}

#[tokio::test]
async fn running_answers_use_one_fold_and_a_local_baseline() -> anyhow::Result<()> {
    let cost = Ticket::plan().query(|t| t.open).sum(|t| t.points);
    let seen: Vec<i64> = Feed::new(stream::iter(tickets()))
        .changes(&cost)
        .try_collect()
        .await?;
    assert_eq!(seen, [0, 8, 11]);

    let scoped = Feed::new(stream::iter(tickets())).scoped(|t| t.id >= 2);
    assert_eq!(scoped.changes(&cost).try_collect::<Vec<_>>().await?, [0, 3]);
    let empty = Feed::new(stream::empty::<Ticket>());
    assert_eq!(empty.changes(&cost).try_collect::<Vec<_>>().await?, [0]);
    let q = Ticket::plan().sum(|t| t.points / t.id);
    let mut broken = Feed::new(stream::iter(tickets())).changes(&q);
    assert!(broken.next().await.unwrap().is_err());
    assert!(broken.next().await.is_none());
    let input = [
        Ok(None),
        Ok(None),
        Ok(Some(0)),
        Ok(None),
        Err("fail"),
        Ok(Some(3)),
    ];
    let output = Changes::new(stream::iter(input)).collect::<Vec<_>>().await;
    assert_eq!(output, [Ok(None), Ok(Some(0)), Ok(None), Err("fail")]);
    Ok(())
}

#[tokio::test]
async fn a_refresh_uses_the_same_bound_question_and_releases_the_reader() -> anyhow::Result<()> {
    let rows = tickets();
    let db = Sqlite::in_memory()?;
    let table_owned = db.create_table::<Ticket>()?;
    db.insert(&rows)?;
    let table = &table_owned;
    let cost = Ticket::plan().query(|t| t.open).sum(|t| t.points);
    let signals = stream::iter([(), ()]);
    let mut changes = table.watch_on(&cost, signals);
    assert_eq!(changes.next().await.transpose()?, Some(11));
    assert!(changes.next().await.is_none());
    assert_eq!(table.exec(&cost).await?, 11);
    Ok(())
}

#[tokio::test]
async fn arguments_are_independent_of_literals_and_other_bindings() -> anyhow::Result<()> {
    let rows = tickets();
    let db = Sqlite::in_memory()?;
    let table_owned = db.create_table::<Ticket>()?;
    db.insert(&rows)?;
    let table = &table_owned;

    let between = filter!(Ticket => |t, lo: i64, hi: i64| t.points >= lo && t.points <= hi && t.id != 0);
    let minimum = filter!(Ticket => |t, min: i64| t.points >= min);
    fn nonzero(t: &ProxyOf<Ticket>) -> Pred {
        q!(Ticket => |r| r.points != 0)(t)
    }
    let helper = filter!(Ticket => |t, floor: i64| nonzero(t) && t.points >= floor);
    assert_eq!(rows.exec(&helper(8).into_plan().count()).run()?, 2);
    assert_eq!(rows.exec(&helper(0).into_plan().count()).run()?, 3);
    let original = between(0, 0);
    for (lo, hi) in [(0, 0), (0, 8), (8, 3), (2, 4), (8, 8), (0, 0)] {
        let expected = rows
            .iter()
            .filter(|t| t.points >= lo && t.points <= hi && t.id != 0)
            .count();
        let question = between(lo, hi).into_plan().count();
        assert_eq!(rows.exec(&question).run()?, expected);
        assert_eq!(table.exec(&question).await?, expected);
        assert_eq!(
            rows.apply(&minimum(lo)).count().run()?,
            rows.iter().filter(|t| t.points >= lo).count()
        );
    }
    assert_eq!(rows.apply(&original).count().run()?, 1);
    Ok(())
}

#[derive(Queryable)]
struct Item {
    id: i64,
    ticket: i64,
    qty: i64,
    ready: bool,
}

#[tokio::test]
async fn groups_qualify_the_right_input_without_changing_left_multiplicity() -> anyhow::Result<()> {
    let rows = tickets();
    let items = vec![
        Item {
            id: 1,
            ticket: 1,
            qty: 2,
            ready: true,
        },
        Item {
            id: 2,
            ticket: 1,
            qty: 3,
            ready: false,
        },
        Item {
            id: 3,
            ticket: 2,
            qty: 7,
            ready: true,
        },
    ];
    let sql = Sqlite::in_memory()?;
    let left = sql.create_table::<Ticket>()?;
    sql.insert(&rows)?;
    let right = sql.create_table::<Item>()?;
    sql.insert(&items)?;

    let json = JsonDoc::new();
    json.replace_named("tickets", &rows)?;
    json.replace_named("items", &items)?;
    let a = json.collection_named::<Ticket>("tickets");
    let b = json.collection_named::<Item>("items");

    macro_rules! check {
        ($q:expr, $expected:expr) => {{
            let query = $q.order_by(|t| t.id).select(|t| t.id);
            let plan = query.plan();
            assert_eq!(query.all().run()?, $expected);
            assert_eq!(plan.bind((&left, &right)).all().await?, $expected);
            assert_eq!(plan.bind((&a, &b)).all().run()?, $expected);
        }};
    }
    check!(
        rows.with(items.having(|g| g.at_least(2)).on(|t, i| t.id == i.ticket)),
        [1]
    );
    check!(
        rows.with(items.having(|g| g.at_least(0)).on(|t, i| t.id == i.ticket)),
        [1, 2]
    );
    check!(
        rows.with(
            items
                .having(|g| g.every(|i| i.ready))
                .on(|t, i| t.id == i.ticket)
        ),
        [2]
    );
    check!(
        rows.without(
            items
                .having(|g| g.every(q!(|i| i.ready)))
                .on(|t, i| t.id == i.ticket)
        ),
        [0, 1, 3, 4]
    );
    check!(
        rows.with(
            items
                .having(|g| g.sum(|i| i.qty).above(5))
                .on(|t, i| t.id == i.ticket)
        ),
        [2]
    );
    check!(
        rows.with(
            items
                .having(|g| g.sum(q!(|i| i.qty)).above(4))
                .on(|t, i| t.id == i.ticket)
        ),
        [1, 2]
    );
    Ok(())
}

#[tokio::test]
async fn scalar_delivery_has_one_result_even_for_an_empty_population() -> anyhow::Result<()> {
    let rows = Vec::<Ticket>::new();
    let db = Sqlite::in_memory()?;
    let table_owned = db.create_table::<Ticket>()?;
    let table = &table_owned;
    let cost = Ticket::plan().query(|t| t.open).sum(|t| t.points);

    let seen = Mutex::new(Vec::new());
    let percents = Mutex::new(Vec::new());
    let (_, report) = rows
        .exec(&cost)
        .monitor(
            Monitor::new()
                .on_item(|n: &i64, _| seen.lock().unwrap().push(*n))
                .on_percent(|n| percents.lock().unwrap().push(n)),
        )
        .report()
        .run()?;
    assert_eq!(report.progress.facts.output_total, Some(1));
    assert_eq!(report.progress.output_percent(), Some(100));
    assert_eq!(*percents.lock().unwrap(), [0, 100]);

    table
        .exec(&cost)
        .monitor(Monitor::new().on_item(|n: &i64, _| seen.lock().unwrap().push(*n)))
        .await?;
    Feed::new(stream::empty::<Ticket>())
        .exec(&cost)
        .monitor(Monitor::new().on_item(|n: &i64, _| seen.lock().unwrap().push(*n)))
        .await?;
    assert_eq!(*seen.lock().unwrap(), [0, 0, 0]);

    let fail = Ticket::plan().sum(|t| t.points / t.id);
    assert!(tickets()
        .exec(&fail)
        .monitor(Monitor::new().on_finish(|_| panic!("failed execution")))
        .run()
        .is_err());
    Ok(())
}

#[tokio::test]
async fn first_render_and_later_updates_share_one_observation() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Ticket>()?;
    let writable = table.scoped(|t| t.id >= 0);
    let q = Ticket::plan().query(|t| t.open).sum(|t| t.points);
    let signals = stream::iter([(), (), ()]);
    let mut subscription = (&writable).watch_on(&q, signals);
    assert_eq!(subscription.try_next().await?, Some(0));
    db.insert_one(&Ticket {
        id: 1,
        open: true,
        points: 7,
    })?;
    assert_eq!(subscription.try_next().await?, Some(7));
    db.insert_one(&Ticket {
        id: 2,
        open: false,
        points: 1,
    })?;
    assert_eq!(subscription.try_next().await?, None);
    assert_eq!((&writable).exec(&q).await?, 7);
    Ok(())
}

#[tokio::test]
async fn bounded_or_cancelled_observation_drops_the_upstream() -> anyhow::Result<()> {
    let guard = Arc::new(());
    let held = guard.clone();
    let input = stream::poll_fn(move |_| -> Poll<Option<Result<i64, ()>>> {
        let _ = &held;
        panic!("poll after take(0)")
    });
    let mut none = Changes::new(input).take(0);
    assert!(none.next().await.is_none());
    assert_eq!(Arc::strong_count(&guard), 1);
    let held = guard.clone();
    let input = stream::repeat_with(move || {
        let _ = &held;
        Ok::<_, ()>(42)
    });
    let mut values = Changes::new(input);
    assert_eq!(values.next().await, Some(Ok(42)));
    assert!(futures_util::poll!(values.next()).is_pending());
    drop(values);
    assert_eq!(Arc::strong_count(&guard), 1);
    Ok(())
}

#[tokio::test]
async fn running_cardinality_obeys_the_same_decisive_bounds() -> anyhow::Result<()> {
    let open = Ticket::plan().query(|t| t.open);
    let feed = || Feed::new(stream::iter(tickets()));
    assert_eq!(
        feed()
            .changes(&open.clone().count())
            .try_collect::<Vec<_>>()
            .await?,
        [1, 2, 3, 4]
    );
    assert_eq!(
        feed()
            .changes(&open.clone().exists())
            .try_collect::<Vec<_>>()
            .await?,
        [true]
    );
    assert_eq!(
        feed()
            .changes(&open.clone().is_unique())
            .try_collect::<Vec<_>>()
            .await?,
        [true, false]
    );
    assert_eq!(
        feed()
            .changes(&open.clone().at_least(2))
            .try_collect::<Vec<_>>()
            .await?,
        [false, true]
    );
    assert_eq!(
        feed()
            .changes(&open.take(0).exists())
            .try_collect::<Vec<_>>()
            .await?,
        [false]
    );
    let summary = Ticket::plan().summarize(|g| (g.count(), g.sum(|t| t.points)));
    assert_eq!(
        feed()
            .changes(&summary)
            .take(2)
            .try_collect::<Vec<_>>()
            .await?,
        [(1, 0), (2, 8)]
    );
    Ok(())
}

#[derive(Queryable)]
struct Wide {
    points: i64,
    limit: i64,
    name: String,
    owner: Option<i64>,
    reviewer: Option<i64>,
    a: bool,
    b: bool,
    c: bool,
    d: bool,
    e: bool,
    f: bool,
    g: bool,
}

fn extrema(rows: &Vec<Wide>) -> Result<(Option<i64>, Option<i64>, Option<f64>), EvalError> {
    Ok((
        rows.exec(&Wide::plan().query(|t| t.a && t.g).min(|t| t.points))
            .run()?,
        rows.exec(&Wide::plan().max(|t| t.points)).run()?,
        rows.exec(&Wide::plan().avg(|t| t.points)).run()?,
    ))
}

#[test]
fn wide_queries_cross_mask_boundaries_without_probing() -> anyhow::Result<()> {
    let sample: Vec<_> = (0..131)
        .map(|v| Wide {
            points: v,
            limit: 64,
            name: if v % 3 == 0 {
                "ä中".into()
            } else {
                "beta".into()
            },
            owner: (v % 2 == 0).then_some(v),
            reviewer: (v % 5 == 0).then_some(v),
            a: v > 0,
            b: false,
            c: true,
            d: false,
            e: true,
            f: false,
            g: v >= 70,
        })
        .collect();
    assert_eq!(extrema(&sample)?, (Some(70), Some(130), Some(65.)));
    let test = filter!(Wide => |w, min: i64| w.a && w.points >= w.limit && w.points > min
        && w.name.starts_with("ä") && w.name.contains("中") && w.owner == w.reviewer);
    for n in [0, 63, 64, 125, 130] {
        let rows = sample.iter().filter(|w| {
            w.a && w.points >= w.limit
                && w.points > n
                && w.name.starts_with('ä')
                && w.name.contains('中')
                && w.owner == w.reviewer
        });
        let q = test(n);
        assert_eq!(sample.apply(&q).count().run()?, rows.clone().count());
        assert_eq!(sample.apply(&q).exists().run()?, rows.count() != 0);
    }
    assert_eq!(sample.query(q!(|w| w.owner.is_none())).count().run()?, 65);
    assert_eq!(
        sample.query(q!(|w| w.owner != w.reviewer)).count().run()?,
        sample.iter().filter(|w| w.owner != w.reviewer).count()
    );
    Ok(())
}

#[test]
fn direct_pairs_match_rust_across_integer_extremes_and_borrowed_blocks() -> anyhow::Result<()> {
    #[derive(Queryable)]
    struct Pair {
        x: i64,
        y: i64,
        a: u64,
        b: u64,
    }
    let signed = [i64::MIN, -1, 0, 1, i64::MAX];
    let unsigned = [0, 1, u64::MAX / 2, u64::MAX / 2 + 1, u64::MAX];
    let values = (0..199)
        .map(|i| Pair {
            x: signed[i % 5],
            y: signed[i / 5 % 5],
            a: unsigned[i % 5],
            b: unsigned[i / 5 % 5],
        })
        .collect::<Vec<_>>();
    let borrowed = values.iter().collect::<Vec<_>>();
    macro_rules! compare {
        ($x:ident, $op:tt, $y:ident) => {{
            let expected = values
                .iter()
                .skip(2)
                .filter(|p| p.$x $op p.$y)
                .map(|p| p.x)
                .collect::<Vec<_>>();
            let p = Pair::plan().skip(2).query(|p| p.$x $op p.$y);
            assert_eq!(values.apply(&p).select(|p| p.x).all().run()?, expected);
            assert_eq!(borrowed.apply(&p).count().run()?, expected.len());
            assert_eq!(borrowed.apply(&p).exists().run()?, !expected.is_empty());
        }};
    }
    compare!(x, <, y);
    compare!(x, >, y);
    compare!(x, ==, y);
    compare!(x, !=, y);
    compare!(x, <=, y);
    compare!(x, >=, y);
    compare!(a, <, b);
    compare!(a, >, b);
    compare!(a, ==, b);
    compare!(a, !=, b);
    compare!(a, <=, b);
    compare!(a, >=, b);
    Ok(())
}

#[tokio::test]
async fn a_cursor_can_learn_its_total_during_a_run() {
    struct StepFuture(Option<i64>);
    impl Future for StepFuture {
        type Output = Result<Option<i64>, Infallible>;
        fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            Poll::Ready(Ok(self.0.take()))
        }
    }

    struct LateTotalCursor(u64);
    impl AsyncCursor for LateTotalCursor {
        type Item = i64;
        type Error = Infallible;
        type NextFuture<'c> = StepFuture;

        fn output_total(&self) -> Option<u64> {
            (self.0 >= 2).then_some(4)
        }

        fn next_item(&mut self) -> Self::NextFuture<'_> {
            self.0 += 1;
            StepFuture((self.0 <= 4).then_some(self.0 as i64))
        }
    }

    struct LateTotalSource;
    impl LinqSource for LateTotalSource {
        type Entity = Ticket;
        type Family = linqr::AsyncAdapter;
    }
    impl RowSource<i64, Projected> for LateTotalSource {
        type Item = i64;
        type Error = Infallible;
        type Cursor<'a> = LateTotalCursor;
        type OpenFuture<'a> = Ready<Result<(RunFacts, LateTotalCursor), Infallible>>;

        fn open_rows<'a>(self, _: Plan<Ticket, i64, Projected>) -> Self::OpenFuture<'a> {
            std::future::ready(Ok((RunFacts::unknown(), LateTotalCursor(0))))
        }
    }

    let plan = Ticket::plan().select(|t| t.id);
    let mut rows = Rows::new(LateTotalSource, plan.clone());
    assert_eq!(rows.pull(1).await.unwrap(), Some(vec![1]));
    assert_eq!(rows.percent(), None);
    assert_eq!(rows.pull(1).await.unwrap(), Some(vec![2]));
    assert_eq!(
        (rows.position(), rows.total(), rows.percent()),
        (2, Some(4), Some(50))
    );
    assert_eq!(rows.pull(3).await.unwrap(), Some(vec![3, 4]));
    assert_eq!(rows.percent(), Some(100));

    let report = Rows::new(LateTotalSource, plan)
        .try_for_each::<Infallible, _>(async |_| Ok(()))
        .await
        .unwrap();
    assert_eq!(
        (report.progress.yielded, report.progress.facts.output_total),
        (4, Some(4))
    );
}

#[tokio::test]
async fn the_same_question_stops_at_its_first_answer_on_a_snapshot_and_an_open_feed() {
    use futures_util::FutureExt;
    use std::future::IntoFuture;
    let input = || {
        vec![
            Ticket {
                id: 1,
                open: true,
                points: 2,
            },
            Ticket {
                id: 2,
                open: true,
                points: 0,
            },
        ]
    };
    let accepted = Ticket::plan().query(|t| t.open).query(|t| 10 / t.points > 0);
    let decision = accepted.clone().exists();
    assert_eq!(input().exec(&decision).run(), Ok(true));
    let arrivals = stream::iter(input()).chain(stream::pending());
    assert_eq!(
        Feed::new(arrivals).exec(&decision).into_future().now_or_never(),
        Some(Ok(true))
    );
    assert!(Feed::new(stream::iter(input()))
        .exec(&accepted.count())
        .await
        .is_err());
    assert_eq!(
        input()
            .exec(&Ticket::plan().query(|t| 10 / t.points > 0).count())
            .run(),
        Err(EvalError::DivisionByZero)
    );
}
