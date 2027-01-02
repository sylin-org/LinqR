use futures_util::{StreamExt, TryStreamExt, stream};
use linqr::prelude::*;
use linqr::rows::{AsyncCursor, RowSource};
use linqr_jsondoc::JsonDoc;
use linqr_sqlite::Sqlite;
use linqr_stream::{Changes, Feed, Follow, KeyedChange, Track};
use std::convert::Infallible;
use std::future::Ready;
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

    let open = Ticket::rule(|t| t.open);
    let dashboard = open.aggregate(|g| (g.count(), g.points.sum(), g.points.avg()));
    let cost = open.sum(q!(|t| t.points));
    let threshold = q!(Ticket => |t, n: i64| t.points >= n);
    let amount = Ticket::value(|t| t.points + 1);
    let explicit = Ticket::value(q!(|t| t.points + 1));
    for n in [8, 0, 3, 9, 8] {
        let urgent = &open & threshold(n);
        let inline = Ticket::rule(|t| t.open).and(|t| t.points >= n);
        assert_eq!(urgent.to_string(), inline.to_string());
        assert_eq!(urgent.params_unredacted(), inline.params_unredacted());
        let ranked = urgent.order_by(|t| t.id).take(2);
        let values = ranked.select(amount).all();
        let total = ranked.sum(explicit);
        let expected: Vec<_> = rows
            .iter()
            .filter(|t| t.open && t.points >= n)
            .take(2)
            .map(|t| t.points + 1)
            .collect();
        assert_eq!(rows.ask(&values)?, expected);
        assert_eq!(table.ask(&values).await?, expected);
        assert_eq!(table.ask(&total).await?, expected.iter().sum::<i64>());
        assert_eq!(ranked.on(&rows).sum(amount)?, rows.ask(&total)?);
        assert_eq!(
            table.query(urgent.test()).count().await?,
            rows.query(urgent.test()).count()?
        );
    }
    assert_eq!(rows.ask(&cost)?, 11);
    assert_eq!(db.blocking().table::<Ticket>().ask(&cost)?, 11);
    assert_eq!(table.ask(&cost).await?, 11);
    assert_eq!((&table.scoped(|t| t.id < 2)).ask(&cost).await?, 8);
    assert_eq!(table.ask(&dashboard).await?, (4, 11, Some(2.75)));
    assert_eq!(rows.ask(&dashboard)?, table.ask(&dashboard).await?);
    assert_eq!(Feed::new(stream::iter(tickets())).ask(&cost).await?, 11);
    assert_eq!(table.ask(&open.count()).await?, 4);
    assert!(table.ask(&open.exists()).await?);
    assert!(rows.ask(&open.at_least(4))?);
    assert!(!table.ask(&open.exactly(1)).await?);
    assert_eq!(rows.ask(&open.min(|t| t.points))?, Some(0));
    assert_eq!(rows.ask(&open.max(|t| t.points))?, Some(8));

    let unique = open.take(4).exactly(1);
    assert_eq!(table.explain(&unique).await?.logical, unique.describe());
    let enough = open.at_least(2);
    assert_eq!(table.explain(&enough).await?.logical, enough.describe());
    let explanation = table.explain(&cost).await?;
    assert!(
        explanation.logical.contains("sum(points)"),
        "{}",
        explanation.logical
    );
    assert_eq!(
        table.explain(&open.count()).await?.logical,
        open.count().describe()
    );
    assert_eq!(
        table.explain(&open.exists()).await?.logical,
        open.exists().describe()
    );
    let checked = Ticket::plan().select(|t| t.points / t.id).count();
    assert_eq!(rows.ask(&checked), Err(EvalError::DivisionByZero));
    assert!(table.ask(&checked).await.is_err());
    Ok(())
}

#[tokio::test]
async fn running_answers_use_one_fold_and_a_local_baseline() -> anyhow::Result<()> {
    let cost = Ticket::plan().query(|t| t.open).sum(|t| t.points);
    let seen: Vec<i64> = Feed::new(stream::iter(tickets()))
        .running()
        .ask(&cost)
        .try_collect()
        .await?;
    assert_eq!(seen, [0, 8, 11]);

    let scoped = Feed::new(stream::iter(tickets())).scoped(|t| t.id >= 2);
    assert_eq!(
        scoped.running().ask(&cost).try_collect::<Vec<_>>().await?,
        [0, 3]
    );
    let empty = Feed::new(stream::empty::<Ticket>());
    assert_eq!(
        empty.running().ask(&cost).try_collect::<Vec<_>>().await?,
        [0]
    );
    let q = Ticket::plan().sum(|t| t.points / t.id);
    let mut broken = Feed::new(stream::iter(tickets())).running().ask(&q);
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
async fn one_question_over_arrivals_and_replacements() -> anyhow::Result<()> {
    let open = Ticket::rule(|t| t.open);
    let cost = open.sum(|t| t.points);
    let edit = |id, points| Ticket {
        id,
        points,
        open: true,
    };
    let arrivals = || Feed::replay([edit(1, 8), edit(1, 8), edit(2, 13)]);
    assert_eq!(arrivals().running().ask(&cost).await?, [8, 16, 29]);
    assert_eq!(
        arrivals().running().query(open.test()).count().await?,
        [1, 2, 3]
    );

    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Ticket>()?;
    let first = [edit(1, 8), edit(2, 13)];
    let replacement = [edit(3, 8), edit(2, 13)];
    let last = [edit(2, 13)];
    let edits = std::cell::Cell::new(0);
    let signals = || {
        stream::iter([replacement.as_slice(), &last]).map(|rows| {
            db.driver().replace_rows(rows).unwrap();
            edits.set(edits.get() + 1);
        })
    };

    db.insert(&first)?;
    let totals = (&table)
        .follow(signals())
        .query(open.test())
        .sum(|t| t.points);
    assert_eq!(edits.get(), 0);
    assert_eq!(totals.await?, [21, 13]);
    assert_eq!(edits.get(), 2);
    assert_eq!(table.ask(&cost).await?, 13);

    // Review once. Both a direct read and each refresh keep the same scope.
    let permit = Permit::from(Ticket::rule(|t| t.id != 2));
    let checked = cost.under(&permit)?;
    db.driver().replace_rows(&first)?;
    assert_eq!(first.ask(&checked)?, 8);
    assert_eq!(db.blocking().table::<Ticket>().ask(&checked)?, 8);
    assert_eq!(table.ask(&checked).await?, 8);
    let totals = (&table).follow(signals()).ask(&checked);
    assert_eq!(edits.get(), 2);
    assert_eq!(totals.await?, [8, 0]);
    assert_eq!(edits.get(), 4);

    db.driver().replace_rows(&first)?;
    // Wait for each delivery before the next write. A burst of invalidations
    // during a pending read may coalesce and skip the intermediate snapshot.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let signals = stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut watch = (&table)
        .follow(signals)
        .query(open.test())
        .select(|t| (t.id, t.points))
        .changes_by(2, |t| t.0)?;
    let mut changes = vec![watch.try_next().await?.unwrap()];
    for rows in [replacement.as_slice(), &last] {
        db.driver().replace_rows(rows)?;
        tx.send(())?;
        changes.push(watch.try_next().await?.unwrap());
    }
    drop(tx);
    assert!(watch.try_next().await?.is_none());
    assert_eq!(
        changes,
        [
            KeyedChange::Baseline(vec![(1, (1, 8)), (2, (2, 13))]),
            KeyedChange::Batch(vec![
                Delta::Exited((1, (1, 8))),
                Delta::Entered((3, (3, 8)))
            ]),
            KeyedChange::Batch(vec![Delta::Exited((3, (3, 8)))]),
        ]
    );
    let mut visible = std::collections::BTreeMap::new();
    for (rows, change) in [first.as_slice(), &replacement, &last]
        .into_iter()
        .zip(changes)
    {
        change.apply(&mut visible);
        let expected = rows
            .query(open.test())
            .order_by(|t| t.id)
            .select(|t| (t.id, t.points))
            .all()?;
        assert_eq!(visible.values().copied().collect::<Vec<_>>(), expected);
    }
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
    let mut changes = table.follow(signals).ask(&cost);
    assert_eq!(changes.next().await.transpose()?, Some(11));
    assert!(changes.next().await.is_none());
    assert_eq!(table.ask(&cost).await?, 11);
    Ok(())
}

#[tokio::test]
async fn arguments_are_independent_of_literals_and_other_bindings() -> anyhow::Result<()> {
    let rows = tickets();
    let db = Sqlite::in_memory()?;
    let table_owned = db.create_table::<Ticket>()?;
    db.insert(&rows)?;
    let table = &table_owned;

    let between = q!(Ticket => |t, lo: i64, hi: i64| t.points >= lo && t.points <= hi && t.id != 0);
    let minimum = q!(Ticket => |t, min: i64| t.points >= min);
    fn nonzero(t: &ProxyOf<Ticket>) -> Pred {
        q!(Ticket => |r| r.points != 0)(t)
    }
    let helper = q!(Ticket => |t, floor: i64| nonzero(t) && t.points >= floor);
    assert_eq!(rows.ask(&helper(8).count())?, 2);
    assert_eq!(rows.ask(&helper(0).count())?, 3);
    let original = between(0, 0);
    for (lo, hi) in [(0, 0), (0, 8), (8, 3), (2, 4), (8, 8), (0, 0)] {
        let expected = rows
            .iter()
            .filter(|t| t.points >= lo && t.points <= hi && t.id != 0)
            .count();
        let question = between(lo, hi).count();
        assert_eq!(rows.ask(&question)?, expected);
        assert_eq!(table.ask(&question).await?, expected);
        assert_eq!(
            rows.query(minimum(lo).test()).count()?,
            rows.iter().filter(|t| t.points >= lo).count()
        );
    }
    assert_eq!(rows.query(original.test()).count()?, 1);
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
            assert_eq!(query.all()?, $expected);
            assert_eq!(plan.on((&left, &right)).all().await?, $expected);
            assert_eq!(plan.on((&a, &b)).all()?, $expected);
        }};
    }
    let lines = Rel::<Ticket, Item>::new(|t, i| t.id == i.ticket);
    let qty = Item::value(|i| i.qty);
    check!(rows.with(lines.on(&items).at_least(2)), [1]);
    check!(rows.with(lines.on(&items).at_least(0)), [0, 1, 2, 3, 4]);
    check!(rows.with(lines.on(&items).every(|i| i.ready)), [0, 2, 3, 4]);
    check!(rows.without(lines.on(&items).every(q!(|i| i.ready))), [1]);
    let ready = Item::rule(|i| i.ready);
    assert_eq!(
        rows.with(lines.on(&items))
            .with(lines.on(&items).every(ready.test()))
            .select(|t| t.id)
            .all()?,
        [2]
    );
    // Apply the window before looking for a failing child.
    check!(
        rows.with(
            lines
                .on(items.order_by(|i| i.id).take(1))
                .every(ready.test())
        ),
        [0, 1, 2, 3, 4]
    );
    check!(rows.with(lines.on(&items).sum(qty).above(5)), [2]);
    check!(
        rows.with(lines.on(&items).sum(q!(|i| i.qty)).above(4)),
        [1, 2]
    );
    check!(
        rows.with(lines.on(&items).sum(qty).above(-1)),
        [0, 1, 2, 3, 4]
    );
    check!(
        rows.without(lines.on(&items).sum(qty).above(-1)),
        Vec::<i64>::new()
    );
    // Ticket 1 totals -5, ticket 2 totals 2, and missing groups total zero.
    let margin = Item::value(|i| i.qty - 5);
    check!(
        rows.with(lines.on(&items).sum(margin).above(-5)),
        [0, 2, 3, 4]
    );
    check!(rows.without(lines.on(&items).sum(margin).above(-5)), [1]);
    check!(
        rows.with(lines.on(items.query(ready.test())).sum(qty).above(2)),
        [2]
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
        .observe(
            Monitor::new()
                .on_item(|n: &i64, _| seen.lock().unwrap().push(*n))
                .on_percent(|n| percents.lock().unwrap().push(n)),
        )
        .ask(&cost)?;
    assert_eq!(report.progress.facts.output_total, Some(1));
    assert_eq!(report.progress.output_percent(), Some(100));
    assert_eq!(*percents.lock().unwrap(), [0, 100]);

    let _ = table
        .observe(Monitor::new().on_item(|n: &i64, _| seen.lock().unwrap().push(*n)))
        .ask(&cost)
        .await?;
    let _ = Feed::new(stream::empty::<Ticket>())
        .observe(Monitor::new().on_item(|n: &i64, _| seen.lock().unwrap().push(*n)))
        .ask(&cost)
        .await?;
    assert_eq!(*seen.lock().unwrap(), [0, 0, 0]);

    let fail = Ticket::plan().sum(|t| t.points / t.id);
    assert!(
        tickets()
            .observe(Monitor::new().on_finish(|_| panic!("failed execution")))
            .ask(&fail)
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn first_render_and_later_updates_share_one_observation() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Ticket>()?;
    let writable = table.scoped(|t| t.id >= 0);
    let q = Ticket::plan().query(|t| t.open).sum(|t| t.points);
    let signals = stream::iter([(), (), ()]);
    let mut subscription = (&writable).follow(signals).ask(&q);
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
    assert_eq!((&writable).ask(&q).await?, 7);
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
            .running()
            .ask(&open.count())
            .try_collect::<Vec<_>>()
            .await?,
        [1, 2, 3, 4]
    );
    assert_eq!(
        feed()
            .running()
            .ask(&open.exists())
            .try_collect::<Vec<_>>()
            .await?,
        [true]
    );
    assert_eq!(
        feed()
            .running()
            .ask(&open.exactly(1))
            .try_collect::<Vec<_>>()
            .await?,
        [true, false]
    );
    assert_eq!(
        feed()
            .running()
            .ask(&open.at_least(2))
            .try_collect::<Vec<_>>()
            .await?,
        [false, true]
    );
    assert_eq!(
        feed()
            .running()
            .ask(&open.take(0).exists())
            .try_collect::<Vec<_>>()
            .await?,
        [false]
    );
    let summary = Ticket::plan().aggregate(|g| (g.count(), g.points.sum()));
    assert_eq!(
        feed()
            .running()
            .ask(&summary)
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

type Extrema = (Option<i64>, Option<i64>, Option<f64>);

fn extrema(rows: &Vec<Wide>) -> Result<Extrema, EvalError> {
    Ok((
        rows.ask(&Wide::plan().query(|t| t.a && t.g).min(|t| t.points))?,
        rows.ask(&Wide::plan().max(|t| t.points))?,
        rows.ask(&Wide::plan().avg(|t| t.points))?,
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
    let test = q!(Wide => |w, min: i64| w.a && w.points >= w.limit && w.points > min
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
        let expected = rows.count();
        assert_eq!(sample.query(q.test()).count()?, expected);
        assert_eq!(sample.query(q.test()).exists()?, expected != 0);
    }
    assert_eq!(sample.query(q!(|w| w.owner.is_none())).count()?, 65);
    assert_eq!(
        sample.query(q!(|w| w.owner != w.reviewer)).count()?,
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
            assert_eq!(p.on(&values).select(|p| p.x).all()?, expected);
            assert_eq!(p.on(&borrowed).count()?, expected.len());
            assert_eq!(p.on(&borrowed).exists()?, !expected.is_empty());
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
    struct LateTotalCursor(u64);
    impl AsyncCursor for LateTotalCursor {
        type Item = i64;
        type Error = Infallible;

        fn output_total(&self) -> Option<u64> {
            (self.0 >= 2).then_some(4)
        }

        fn poll_next_item(
            &mut self,
            _: &mut Context<'_>,
        ) -> Poll<Result<Option<Self::Item>, Self::Error>> {
            self.0 += 1;
            Poll::Ready(Ok((self.0 <= 4).then_some(self.0 as i64)))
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

        fn open_rows<'a>(self, _: Plan<Ticket, i64, Projected>, _: bool) -> Self::OpenFuture<'a> {
            std::future::ready(Ok((RunFacts::unknown(), LateTotalCursor(0))))
        }
    }

    let plan = Ticket::plan().select(|t| t.id);
    let mut rows = plan.on(LateTotalSource).stream();
    assert_eq!(rows.pull(1).await.unwrap(), Some(vec![1]));
    assert_eq!(rows.percent(), None);
    assert_eq!(rows.pull(1).await.unwrap(), Some(vec![2]));
    assert_eq!(
        (rows.position(), rows.total(), rows.percent()),
        (2, Some(4), Some(50))
    );
    assert_eq!(rows.pull(3).await.unwrap(), Some(vec![3, 4]));
    assert_eq!(rows.percent(), Some(100));

    let report = plan
        .on(LateTotalSource)
        .for_each(async |_| {})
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
    let accepted = Ticket::plan()
        .query(|t| t.open)
        .query(|t| 10 / t.points > 0);
    let decision = accepted.exists();
    assert_eq!(input().ask(&decision), Ok(true));
    let arrivals = stream::iter(input()).chain(stream::pending());
    assert_eq!(
        Feed::new(arrivals)
            .ask(&decision)
            .into_future()
            .now_or_never(),
        Some(Ok(true))
    );
    assert!(
        Feed::new(stream::iter(input()))
            .ask(&accepted.count())
            .await
            .is_err()
    );
    assert_eq!(
        input().ask(&Ticket::plan().query(|t| 10 / t.points > 0).count()),
        Err(EvalError::DivisionByZero)
    );
}
