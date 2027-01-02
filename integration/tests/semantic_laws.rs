//! Vary how callers express one question. Keep the facts and the expected answer fixed.
use futures_util::{TryStreamExt, stream};
use linqr::ir::FieldId;
use linqr::prelude::*;
use linqr_jsondoc::JsonDoc;
use linqr_sqlite::Sqlite;
use linqr_stream::Feed;

// A key away from slot zero catches accidental references to the first field.
#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
struct Ticket {
    title: String,
    points: i64,
    id: i64,
}

fn tickets() -> Vec<Ticket> {
    [(2, 10), (5, 20), (9, 30)]
        .into_iter()
        .map(|(id, points)| Ticket {
            title: format!("item {id}"),
            points,
            id,
        })
        .collect()
}

#[tokio::test]
async fn find_means_filter_then_one_at_the_current_stage() -> anyhow::Result<()> {
    let rows = tickets();
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Ticket>()?;
    db.insert(&rows)?;
    let json = JsonDoc::new();
    json.replace(&rows)?;
    let docs = json.collection::<Ticket>();

    // Rebinding after a window, a second grouping and a saved suffix must
    // resolve the key against the same output as an ordinary predicate.
    let mut duplicates = rows.clone();
    duplicates.extend(rows.iter().cloned());
    let unique = Ticket::plan().distinct();
    let sorted = unique.order_by(|t| t.id);
    let suffix = Ticket::plan().query(|t| t.points >= 20).distinct();
    for (plan, eligible) in [
        (unique.clone(), vec![2, 5, 9]),
        (sorted.skip(1).take(1), vec![5]),
        (sorted.take(0), vec![]),
        (unique.distinct(), vec![2, 5, 9]),
        (unique.then(&suffix), vec![5, 9]),
    ] {
        for key in [2, 5, 9, 42] {
            let expected = rows
                .iter()
                .find(|t| t.id == key && eligible.contains(&key))
                .cloned();
            let lookup = plan.clone().find(key);
            let plain = plan.query(|t| t.id == key).first();
            let explicit = plan.query(q!(|t| t.id == key)).first();
            for predicate in [&plain, &explicit] {
                assert_eq!(lookup.plan().stages(), predicate.plan().stages());
                assert_eq!(lookup.plan().projections(), predicate.plan().projections());
                assert_eq!(
                    lookup.plan().arena().nodes(),
                    predicate.plan().arena().nodes()
                );
                assert_eq!(
                    lookup.plan().arena().params(),
                    predicate.plan().arena().params()
                );
            }
            for question in [&plain, &explicit, &lookup] {
                assert_eq!(rows.ask(question)?, expected);
                assert_eq!(db.blocking().table::<Ticket>().ask(question)?, expected);
                assert_eq!((&table).ask(question).await?, expected);
                assert_eq!((&docs).ask(question)?, expected);
            }
            assert_eq!(plan.on(&duplicates).find(key)?, expected);
        }
    }
    Ok(())
}

#[test]
fn identity_and_association_preserve_captured_work_even_on_refusal() {
    let rows = tickets();
    let a = Ticket::plan().query(|t| t.title.len() > 1);
    let b = Ticket::plan().query(|t| t.points > 0);
    let bad_order = |t: &TicketProxy| {
        (
            t.id,
            if t.points > 0 {
                SortDir::Asc
            } else {
                SortDir::Desc
            },
        )
    };
    let c = Ticket::plan().order_by(bad_order);
    let direct = b.order_by(bad_order);
    let expected = Err(EvalError::Capture(CaptureError::RowDependentDirection));
    for (plan, fields) in [
        (direct.clone(), vec![FieldId(1)]),
        (Ticket::plan().then(&direct), vec![FieldId(1)]),
        (direct.then(&Ticket::plan()), vec![FieldId(1)]),
        (a.then(&b).then(&c), vec![FieldId(0), FieldId(1)]),
        (a.then(&b.then(&c)), vec![FieldId(0), FieldId(1)]),
    ] {
        assert_eq!(plan.needed_fields(false), fields);
        for id in 0..Ticket::LEAVES {
            let field = FieldId(id as u16);
            assert_eq!(plan.mentions(field), fields.contains(&field));
        }
        assert_eq!(plan.on(&rows).count(), expected);
        assert_eq!(plan.on(&rows[..0]).count(), expected);
    }
}

#[tokio::test]
async fn stage_boundaries_preserve_membership_order_and_demand() -> anyhow::Result<()> {
    let mut rows = tickets();
    rows.reverse();
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Ticket>()?;
    db.insert(&rows)?;
    let json = JsonDoc::new();
    json.replace(&rows)?;
    let docs = json.collection::<Ticket>();

    // Enumerate every membership pattern, including an empty input to the window.
    for mask in 0..(1 << rows.len()) {
        let mut ids: Vec<_> = rows
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, t)| t.id)
            .collect();
        ids.sort_unstable();
        let a = Ticket::plan().query(|t| t.id.is_in(&ids));
        let b = Ticket::plan().distinct().order_by(|t| t.id);
        for skip in 0..=rows.len() {
            let c = Ticket::plan().skip(skip).take(2);
            let expected: Vec<_> = ids.iter().copied().skip(skip).take(2).collect();
            let direct = Ticket::plan()
                .query(q!(|t| t.id.is_in(&ids)))
                .distinct()
                .order_by(|t| t.id)
                .skip(skip)
                .take(2);
            for plan in [direct, a.then(&b).then(&c), a.then(&b.then(&c))] {
                let selected = plan.select(|t| t.id);
                let all = selected.all();
                let (observed, report) = rows.measure().ask(&all)?;
                assert_eq!(observed, expected);
                assert_eq!(report.progress.yielded as usize, expected.len());
                assert_eq!(selected.on(&rows).all()?, expected);
                assert_eq!((&table).ask(&all).await?, expected);
                assert_eq!((&docs).ask(&all)?, expected);
                let mut pages = selected.on(&table).chunks(1).unwrap();
                let mut paged = vec![];
                while let Some(items) = pages.next().await? {
                    paged.extend(items);
                }
                assert_eq!(paged, expected);
                assert_eq!(selected.on(&rows).exists()?, !expected.is_empty());
                assert_eq!(selected.on(&table).count().await?, expected.len());
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn scoped_summaries_keep_their_original_expressions() -> anyhow::Result<()> {
    let rows = tickets();
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Ticket>()?;
    db.insert(&rows)?;
    let json = JsonDoc::new();
    json.replace(&rows)?;
    let docs = json.collection::<Ticket>();

    // The scope reads a string and the summary reads two different integers.
    // A stale expression ID could produce a panic or a plausible, wrong total.
    let base = Ticket::plan().query(|t| t.points < 30);
    let question = base.aggregate(|g| (g.count(), (g.points * 3).sum(), (g.id + 7).sum()));
    let feed = || Feed::new(stream::iter(tickets()));
    for cutoff in [0, 5, 12] {
        let scope = Ticket::rule(|t| t.title.starts_with("item") && t.id >= cutoff);
        let mut prefixes = Vec::new();
        let mut expected = (0u64, 0i64, 0i64);
        for row in rows.iter().filter(|t| t.id >= cutoff && t.points < 30) {
            expected.0 += 1;
            expected.1 += row.points * 3;
            expected.2 += row.id + 7;
            prefixes.push(expected);
        }
        if prefixes.is_empty() {
            prefixes.push(expected);
        }
        let visible = Permit::from(scope.clone());
        let columns = Permit::from_guard(Guard::allow_unclassified(), ());
        for bound in [
            rows.under(&visible).under(&columns),
            rows.under(&columns).under(&visible),
        ] {
            assert_eq!((&bound).ask(&question)?, expected);
        }
        assert_eq!(table.under(&scope).ask(&question).await?, expected);
        assert_eq!(docs.under(&scope).ask(&question)?, expected);
        assert_eq!(feed().under(&scope).ask(&question).await?, expected);
        let answers: Vec<_> = feed()
            .under(&scope)
            .running()
            .ask(&question)
            .try_collect()
            .await?;
        assert_eq!(answers, prefixes);
        let grouped = base
            .distinct()
            .aggregate(|g| (g.count(), (g.points * 3).sum(), (g.id + 7).sum()));
        assert_eq!(rows.under(&scope).ask(&grouped)?, expected);
        assert_eq!(table.under(&scope).ask(&grouped).await?, expected);
    }
    Ok(())
}

#[test]
fn lookup_uses_the_computed_key_over_a_same_typed_column() -> anyhow::Result<()> {
    #[derive(Projection, Debug, PartialEq)]
    struct Label {
        title: String,
        id: i64,
    }
    impl linqr::HasKey for Label {
        type Key = i64;
        const KEY_FIELDS: &'static [FieldId] = &[FieldId(1)];
        fn key(&self) -> i64 {
            self.id
        }
    }

    let rows = tickets();
    let sql = Sqlite::in_memory()?.blocking();
    let table = sql.create_table::<Ticket>()?;
    sql.insert(&rows)?;
    let projection = Ticket::plan().select(q!(|t| Label {
        title: t.title,
        id: t.id + 8
    }));
    for plan in [projection.clone(), projection.distinct()] {
        for key in [10, 13, 17, 20, 30, 40] {
            let expected = rows.iter().find(|t| t.id + 8 == key).map(|t| Label {
                title: t.title.clone(),
                id: key,
            });
            let question = plan.clone().find(key);
            assert_eq!(rows.ask(&question)?, expected);
            assert_eq!((&table).ask(&question)?, expected);
            assert_eq!(plan.on(&rows).query(|t| t.id == key).first()?, expected);
        }
    }
    Ok(())
}

#[tokio::test]
async fn interrupted_page_waits_do_not_change_delivery_or_progress() -> anyhow::Result<()> {
    use futures_util::FutureExt;
    use std::task::Poll;

    for pause in 0..=3 {
        let mut source = tickets().into_iter().enumerate().peekable();
        let mut pending = true;
        let input = stream::poll_fn(move |cx| {
            if pending && source.peek().map_or(3, |(i, _)| *i) == pause {
                pending = false;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(source.next().map(|(_, row)| row))
        });
        let mut rows = Feed::new(input)
            .query(|t| t.id != 5)
            .select(|t| t.id)
            .stream();
        assert!(rows.pull(4).now_or_never().is_none());
        assert_eq!(rows.position(), 0);
        assert_eq!(rows.next().await?, Some(2));
        assert_eq!(rows.pull(3).await?, Some(vec![9]));
        assert_eq!(rows.next().await?, None);
        let progress = rows.report().unwrap().progress;
        assert_eq!(progress.seen, Some(3));
        assert_eq!(progress.yielded, 2);
    }
    Ok(())
}

#[tokio::test]
async fn only_selected_rows_contribute_errors_to_a_scoped_measure() -> anyhow::Result<()> {
    let rows = tickets();
    let sql = Sqlite::in_memory()?;
    let table = sql.create_table::<Ticket>()?;
    sql.insert(&rows)?;
    let feed = || Feed::new(stream::iter(tickets()));
    let scope = Ticket::rule(|t| t.id != 5);
    let cost = Ticket::plan().sum(|t| 12 / (t.id - 5));
    let expected = -1;
    assert_eq!(rows.under(&scope).ask(&cost)?, expected);
    assert_eq!(table.under(&scope).ask(&cost).await?, expected);
    assert_eq!(feed().under(&scope).ask(&cost).await?, expected);
    assert_eq!(rows.ask(&cost), Err(EvalError::DivisionByZero));
    assert!(matches!(
        (&table).ask(&cost).await,
        Err(linqr_store::StorageError::Eval(EvalError::DivisionByZero))
    ));
    assert!(matches!(
        feed().ask(&cost).await,
        Err(linqr_stream::FeedError::Evaluation(
            EvalError::DivisionByZero
        ))
    ));
    Ok(())
}

#[tokio::test]
async fn feed_fetch_and_cursor_share_selection_and_first_error() -> anyhow::Result<()> {
    let feed = || Feed::new(stream::iter(tickets()));
    let cost = Ticket::plan().select(|t| 12 / (t.id - 5));
    let error = linqr_stream::FeedError::Evaluation(EvalError::DivisionByZero);
    assert_eq!(cost.on(feed()).first().await?, Some(-4));
    assert_eq!(cost.on(feed()).all().await, Err(error.clone()));
    let mut cursor = cost.on(feed()).stream();
    assert_eq!(cursor.next().await?, Some(-4));
    assert!(matches!(cursor.next().await, Err(PageError::Source(e)) if e == error));
    let scope = Ticket::rule(|t| t.id != 5);
    let scoped = || feed().under(&scope);
    let expected = vec![-4, 3];
    assert_eq!(cost.on(scoped()).all().await?, expected);
    assert_eq!(cost.on(scoped()).stream().pull(3).await?, Some(expected));
    Ok(())
}

#[tokio::test]
async fn zero_output_does_not_cancel_required_work() -> anyhow::Result<()> {
    let rows = tickets();
    let sql = Sqlite::in_memory()?;
    let table = sql.create_table::<Ticket>()?;
    sql.insert(&rows)?;
    let docs = JsonDoc::new();
    docs.replace(&rows)?;
    let json = docs.collection::<Ticket>();
    let checked = Ticket::plan().query(|r| 12 / (r.id - 5) > 0);
    let sorted = Ticket::plan().order_by(|r| 12 / (r.id - 5));
    let grouped = Ticket::plan()
        .group_by(|r| r.id)
        .select(|g| (g.key(), (12 / (g.id - 5)).sum()));
    let err = EvalError::DivisionByZero;
    assert_eq!(checked.take(0).on(&rows).count(), Ok(0));
    for plan in [checked.skip(10), sorted.take(0)] {
        assert_eq!(plan.on(&rows).all(), Err(err.clone()));
        assert_eq!(
            plan.on(&rows).stream().next(),
            Err(PageError::Source(err.clone()))
        );
    }
    assert_eq!(
        grouped.take(0).on(&rows).stream().next(),
        Err(PageError::Source(err.clone()))
    );
    for q in [sorted.at_least(0), grouped.at_least(0)] {
        assert_eq!(rows.ask(&q), Err(err.clone()));
        assert!(matches!(
            (&table).ask(&q).await,
            Err(linqr_store::StorageError::Eval(EvalError::DivisionByZero))
        ));
        assert!(matches!(
            (&json).ask(&q),
            Err(linqr_store::StorageError::Eval(EvalError::DivisionByZero))
        ));
    }
    Ok(())
}

#[tokio::test]
async fn projected_sources_preserve_suffix_demand() -> anyhow::Result<()> {
    let rows = tickets();
    let prefix = || rows.select(|r| 12 / (r.id - 5));
    let one = i64::plan().take(1).all();
    assert_eq!(prefix().take(1).all(), Ok(vec![-4]));
    assert_eq!(prefix().ask(&one), Ok(vec![-4]));
    assert_eq!(prefix().ask(&i64::plan().exists()), Ok(true));
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Ticket>()?;
    db.insert(&rows)?;
    let docs = JsonDoc::new();
    docs.replace(&rows)?;
    let json = docs.collection::<Ticket>();
    let project = Ticket::plan().select(|t| 12 / (t.id - 5));
    let sum = i64::plan().take(1).sum(|x| *x * 2);
    assert_eq!(prefix().ask(&sum)?, -8);
    assert_eq!(project.on(&table).ask(&sum).await?, -8);
    assert_eq!(project.on(&json).ask(&sum)?, -8);
    assert_eq!(
        project.on(Feed::new(stream::iter(rows))).ask(&sum).await?,
        -8
    );
    Ok(())
}

#[test]
fn plans_report_only_the_consumed_output_columns() {
    let sum = Ticket::plan().sum(|t| t.points);
    assert!(sum.plan().mentions(FieldId(1)));
    assert_eq!(sum.plan().needed_fields(true), vec![FieldId(1)]);
    let pair = Ticket::plan().select(|t| (t.id, t.points));
    assert_eq!(pair.select(|p| p.0).needed_fields(false), vec![FieldId(2)]);
    assert!(pair.count().plan().needed_fields(true).is_empty());
}

#[tokio::test]
async fn zero_bound_keeps_group_column_requirements() -> anyhow::Result<()> {
    use linqr::guard::{
        AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError, Permit,
    };
    struct HidePoints;
    impl GuardContributor<()> for HidePoints {
        fn check_column(
            &self,
            c: &linqr::entity::ColumnDef,
            usage: ColumnUsage,
            _: &(),
        ) -> AccessDecision {
            if usage == ColumnUsage::Project && c.path == ["points"] {
                AccessDecision::Deny("points".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }
    let permit = Permit::from_guard(Guard::allow_unclassified().with(HidePoints), ());
    let rows = tickets();
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Ticket>()?;
    db.insert(&rows)?;
    let grouped = Ticket::plan()
        .group_by(|r| r.id)
        .select(|g| (g.key(), g.points.sum()))
        .at_least(0);
    let unused = Ticket::plan().select(|t| 12 / (t.points - 10)).at_least(0);
    assert!(matches!(
        rows.under(&permit).ask(&grouped),
        Err(GuardedError::Denied(_))
    ));
    assert!(matches!(
        (&table).under(&permit).ask(&grouped).await,
        Err(GuardedError::Denied(_))
    ));
    assert!(rows.under(&permit).ask(&unused)?);
    assert!((&table).under(&permit).ask(&unused).await?);
    Ok(())
}

#[test]
fn explaining_a_rejection_precedes_the_next_rows_arithmetic() -> anyhow::Result<()> {
    use linqr::policy::Rejected;
    let mut rows = tickets();
    rows[1].points = i64::MAX;
    let policy = Policy::<Ticket>::new()
        .must("eligible", "First row is ineligible", |t| t.id > 2)?
        .must("ratio", "Check ratio independently", |t| {
            10 / (t.id - 2) > 0
        })?
        .must("increase", "Can increase", q!(|t| t.points + 1 > 0))?;

    // The Boolean decision short-circuits. The first row's explanation still
    // reaches the division before the second row can overflow.
    assert!(!policy.passing().matches(&rows[0])?);
    assert_eq!(
        policy.passing().matches(&rows[1]),
        Err(EvalError::ArithmeticOverflow)
    );
    assert!(matches!(
        policy.validate(&rows[0]),
        Err(Rejected::Evaluation {
            error: EvalError::DivisionByZero,
            ..
        })
    ));
    assert!(matches!(
        policy.validate_batch(&rows),
        Err(Rejected::Evaluation {
            error: EvalError::DivisionByZero,
            ..
        })
    ));
    assert!(matches!(
        policy.triage(&rows),
        Err(EvalError::DivisionByZero)
    ));
    Ok(())
}

#[tokio::test]
async fn policy_decisions_propagate_the_same_first_error() -> anyhow::Result<()> {
    use linqr::policy::{Policy, Rejected};
    let rows = tickets();
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Ticket>()?;
    db.insert(&rows)?;
    let rule = Policy::<Ticket>::new().must("ratio", "positive", |t| t.points / (t.id - 5) > 0)?;
    assert!(matches!(rule.triage(&rows), Err(EvalError::DivisionByZero)));
    assert!(
        matches!(rule.validate_batch(&rows), Err(Rejected::Evaluation { value, error: EvalError::DivisionByZero }) if std::ptr::eq(value, &rows))
    );
    assert!(matches!(
        rule.validate(&rows[1]),
        Err(Rejected::Evaluation {
            error: EvalError::DivisionByZero,
            ..
        })
    ));
    assert!(matches!(
        (&rows).audit(&rule),
        Err(EvalError::DivisionByZero)
    ));
    assert!(matches!(
        (&table).audit(&rule).await,
        Err(linqr_store::StorageError::Eval(EvalError::DivisionByZero))
    ));
    let guarded = Policy::<Ticket>::new().must("ratio", "positive", |t| {
        t.id != 5 && t.points / (t.id - 5) > 0
    })?;
    assert_eq!(rows.audit(&guarded)?.len(), 2);
    assert_eq!((&table).audit(&guarded).await?.len(), 2);
    assert!(matches!(
        guarded.validate_batch(&rows),
        Err(Rejected::Violations { .. })
    ));
    Ok(())
}

#[test]
fn a_saved_seek_observes_an_earlier_window() {
    use linqr::seek::SeekError;
    let rows = tickets();
    let page = Ticket::plan().order_by(|t| t.id).seek_after(None, 1);
    assert_eq!(rows.ask(&page).unwrap().items.len(), 1);
    assert!(matches!(
        rows.take(2).ask(&page),
        Err(SeekError::WindowBeforeSeek)
    ));
}

#[test]
fn a_cursor_reads_its_keys_as_cursor_use_wherever_its_stage_lands() {
    use linqr::guard::ColumnUsage;
    let rows = tickets();
    let ordered = || Ticket::plan().query(|t| t.points > 0).order_by(|t| t.id);
    let first = rows.ask(&ordered().seek_after(None, 1)).unwrap();
    let next = ordered().seek_after(first.next_cursor.as_ref(), 1);
    // A scope placed ahead moves the stage that resumes after the cursor.
    let scope = Ticket::rule(|t| !t.title.is_empty());
    let scoped = linqr::scoped::prepend_scope_logical(&scope, next.plan());
    for (plan, scope_reads) in [(next.plan().clone(), false), (scoped, true)] {
        let mut uses = std::collections::BTreeSet::new();
        plan.visit_columns(false, |field, usage| {
            uses.insert((field, usage));
        });
        assert!(uses.contains(&(FieldId(2), ColumnUsage::Cursor)));
        assert!(!uses.contains(&(FieldId(2), ColumnUsage::Filter)));
        assert!(uses.contains(&(FieldId(1), ColumnUsage::Filter)));
        assert_eq!(
            uses.contains(&(FieldId(0), ColumnUsage::Filter)),
            scope_reads
        );
    }
    assert_eq!(rows.ask(&next).unwrap().items[0].id, 5);
}

#[test]
fn composed_seek_uses_the_source_key_and_inherited_order() -> anyhow::Result<()> {
    #[derive(Projection, Debug)]
    struct View {
        title: String,
        id: i64,
    }
    impl linqr::HasKey for View {
        type Key = i64;
        const KEY_FIELDS: &'static [FieldId] = &[FieldId(1)];
        fn key(&self) -> i64 {
            self.id
        }
    }
    let mut rows = tickets();
    rows[1].points = 10;
    let db = Sqlite::in_memory()?.blocking();
    let table = db.create_table::<Ticket>()?;
    db.insert(&rows)?;
    let view = Ticket::plan().select(q!(|t| View {
        title: t.title,
        id: 0
    }));
    let order = Ticket::plan().order_by(|t| t.id.desc());
    let page = Ticket::plan().order_by(|t| t.points).seek_after(None, 1);
    let inherit = Ticket::plan().seek_after(None, 1);
    // Prime both standalone layouts. Neither can supply the order of the prefix.
    assert_eq!(rows.ask(&page)?.items[0].id, 2);
    assert!(matches!(
        rows.ask(&inherit),
        Err(linqr::seek::SeekError::RequiresOrderBy)
    ));
    macro_rules! check {
        ($source:expr) => {{
            let mut cursor = None;
            for expected in ["item 2", "item 5", "item 9"] {
                let direct = view
                    .on($source)
                    .order_by(|v| v.id)
                    .seek_after(cursor.as_ref(), 1)?;
                let saved = View::plan()
                    .order_by(|v| v.id)
                    .seek_after(cursor.as_ref(), 1);
                let _ = saved.plan();
                let actual = view.on($source).ask(&saved)?;
                assert_eq!(actual.items.len(), 1);
                assert_eq!(actual.items[0].title, expected);
                assert_eq!(actual.next_cursor, direct.next_cursor);
                cursor = actual.next_cursor;
            }
            assert!(cursor.is_none());
            assert_eq!(order.on($source).ask(&page)?.items[0].id, 5);
            assert_eq!(order.on($source).ask(&inherit)?.items[0].id, 9);
        }};
    }
    check!(&rows);
    check!(&table);
    let docs = JsonDoc::new();
    docs.replace(&rows)?;
    check!(&docs.collection::<Ticket>());
    assert_eq!(rows.ask(&page)?.items[0].id, 2);
    Ok(())
}

#[test]
fn composed_refusal_preserves_terminal_demand() {
    use linqr::guard::{
        AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError, Permit,
    };
    struct HideTitle;
    impl GuardContributor<()> for HideTitle {
        fn check_column(
            &self,
            c: &linqr::entity::ColumnDef,
            usage: ColumnUsage,
            _: &(),
        ) -> AccessDecision {
            if usage == ColumnUsage::Project && c.path == ["title"] {
                AccessDecision::Deny("title".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }
    let permit = Permit::from_guard(Guard::allow_unclassified().with(HideTitle), ());
    let rows = tickets();
    let permitted = rows.under(&permit);
    let bad = || {
        permitted.order_by(|t| {
            (
                t.id,
                if t.points > 0 {
                    SortDir::Asc
                } else {
                    SortDir::Desc
                },
            )
        })
    };
    let expected = || GuardedError::Source(EvalError::Capture(CaptureError::RowDependentDirection));
    assert_eq!(bad().count(), Err(expected()));
    assert_eq!(bad().ask(&Ticket::plan().count()), Err(expected()));
    assert_eq!(bad().ask(&Ticket::plan().at_least(0)), Err(expected()));
    assert_eq!(
        bad().ask(&Ticket::plan().sum(|t| t.points)),
        Err(expected())
    );
}

#[tokio::test]
async fn composed_reductions_observe_checked_output_in_order() -> anyhow::Result<()> {
    let rows = tickets();
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Ticket>()?;
    db.insert(&rows)?;
    let docs = JsonDoc::new();
    docs.replace(&rows)?;
    let json = docs.collection::<Ticket>();
    let feed = || Feed::new(stream::iter(rows.clone()));
    let projected = Ticket::plan().select(|t| (t.points, 12 / (t.id - 5)));
    let count = projected.count();
    let summary = projected.aggregate(|g| g.count());
    let pair = projected.aggregate(|g| (g.count(), g.0.sum()));
    let sum = projected.sum(|x| x.0);
    macro_rules! check {
        ($q:expr) => {{
            let q = &$q;
            assert!(q.plan().mentions(FieldId(2)));
            let mut projected_id = false;
            q.plan().visit_columns(true, |field, usage| {
                projected_id |= field == FieldId(2) && usage == linqr::guard::ColumnUsage::Project;
            });
            assert!(projected_id);
            assert_eq!(rows.ask(q), Err(EvalError::DivisionByZero));
            assert!(matches!(
                (&table).ask(q).await,
                Err(linqr_store::StorageError::Eval(EvalError::DivisionByZero))
            ));
            assert!(matches!(
                (&json).ask(q),
                Err(linqr_store::StorageError::Eval(EvalError::DivisionByZero))
            ));
            assert_eq!(
                feed().ask(q).await,
                Err(linqr_stream::FeedError::Evaluation(
                    EvalError::DivisionByZero
                ))
            );
        }};
    }
    check!(count);
    check!(summary);
    check!(pair);
    check!(sum);
    check!(projected.aggregate(|g| g.0.min()));
    let grouped = Ticket::plan()
        .group_by(|t| t.id)
        .select(|g| g.key())
        .select(|id| 12 / (*id - 5))
        .aggregate(|g| g.count());
    assert_eq!(rows.ask(&grouped), Err(EvalError::DivisionByZero));
    assert!(matches!(
        (&table).ask(&grouped).await,
        Err(linqr_store::StorageError::Eval(EvalError::DivisionByZero))
    ));
    assert!(matches!(
        (&json).ask(&grouped),
        Err(linqr_store::StorageError::Eval(EvalError::DivisionByZero))
    ));
    check!(
        Ticket::plan()
            .select(|t| (12 / (t.id - 2), t.id + i64::MAX))
            .aggregate(|g| g.count())
    );
    let last = projected.skip(2).aggregate(|g| (g.count(), g.0.sum()));
    assert_eq!(rows.ask(&last)?, (1, 30));
    assert_eq!((&table).ask(&last).await?, (1, 30));
    assert_eq!((&json).ask(&last)?, (1, 30));
    assert_eq!(feed().ask(&last).await?, (1, 30));
    assert_eq!(projected.on(&rows).take(1).aggregate(|g| g.count())?, 1);
    assert_eq!(
        projected
            .on(&rows)
            .select(|v| v.0)
            .aggregate(|g| g.count())?,
        3
    );
    Ok(())
}

#[tokio::test]
async fn a_warning_can_fail_an_audit_but_cannot_change_a_decision() -> anyhow::Result<()> {
    let rows = tickets();
    let sql = Sqlite::in_memory()?;
    let table = sql.create_table::<Ticket>()?;
    sql.insert(&rows)?;
    let docs = JsonDoc::new();
    docs.replace_named("tickets", &rows)?;
    let collection = docs.collection_named::<Ticket>("tickets");
    let required = Ticket::rule(|t| t.id != 5);
    let rules = Policy::<Ticket>::new()
        .must("eligible", "Eligibility required", required.test())?
        .warn("ratio", "Check ratio", |t| t.points / (t.id - 5) > 0)?;

    // The required failure already selects ticket 5. Explaining the later
    // advisory rule must still surface its arithmetic error on every source.
    let audit = Ticket::plan().audit(&rules);
    assert_eq!(rows.ask(&audit), Err(EvalError::DivisionByZero));
    assert!(matches!(
        collection.ask(&audit),
        Err(linqr_store::StorageError::Eval(EvalError::DivisionByZero))
    ));
    assert!(matches!(
        table.ask(&audit).await,
        Err(linqr_store::StorageError::Eval(EvalError::DivisionByZero))
    ));
    assert_eq!(rules.triage(&rows)?.accepted.len(), 2);
    assert_eq!(
        table
            .query(rules.failing().test())
            .select(|t| t.id)
            .all()
            .await?,
        [5]
    );
    let accepted = rules.validate(&rows[0]).unwrap();
    assert!(std::ptr::eq(accepted, &rows[0]));
    assert!(
        matches!(rules.validate(&rows[1]), Err(Rejected::Violations { value, violations })
        if value.id == 5 && violations.len() == 1 && violations[0].code == "eligible")
    );
    assert!(
        matches!(rules.validate_batch(rows), Err(Rejected::Violations { value, violations })
        if value.len() == 3 && violations[0].index == Some(1))
    );
    Ok(())
}
