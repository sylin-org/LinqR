use linqr::prelude::*;
use linqr_sqlite::{RelationalDialect, Sqlite, compile_relational};
use linqr_store::{Fetch, StorageError, lower_to_physical};

#[derive(Queryable)]
struct Reading {
    id: i64,
    numerator: i64,
    denominator: i64,
}

#[derive(Queryable)]
struct SelectedReading {
    id: i64,
}

#[test]
fn infallible_count_and_exists_keep_direct_indexable_predicates() {
    let filter = Reading::plan().query(|r| r.id == 1);
    for dialect in [
        RelationalDialect::SqliteChecked,
        RelationalDialect::Postgres,
    ] {
        let placeholder = if dialect == RelationalDialect::Postgres {
            "$1"
        } else {
            "?1"
        };
        for (limit, expected) in [
            (
                None,
                format!(
                    "SELECT COUNT(*) FROM \"readings\" AS _q0 WHERE (_q0.\"id\" = {placeholder})"
                ),
            ),
            (
                Some(1),
                format!(
                    "SELECT EXISTS(SELECT 1 FROM \"readings\" AS _q0 WHERE (_q0.\"id\" = {placeholder}))"
                ),
            ),
        ] {
            let (template, _) =
                lower_to_physical(None, &(*filter).clone().counting(limit), Fetch::All).unwrap();
            let compiled = compile_relational(&template, dialect, false).unwrap();
            assert_eq!(compiled.render_sql(dialect.placeholder_style()), expected);
        }
    }
}

#[test]
fn summary_checks_the_selected_rows_after_one_window() {
    let summary = Reading::plan()
        .order_by(|r| r.id)
        .take(2)
        .select(|r| r.numerator / r.denominator)
        .aggregate(|g| g.count());
    let (template, _) = lower_to_physical(None, summary.plan(), Fetch::All).unwrap();
    assert_eq!(template.projection_checks.len(), 1);
    for dialect in [
        RelationalDialect::SqliteChecked,
        RelationalDialect::Postgres,
    ] {
        let sql = compile_relational(&template, dialect, false)
            .unwrap()
            .render_sql(dialect.placeholder_style());
        assert_eq!(sql.matches(" LIMIT ").count(), 1, "{sql}");
        let (_, check) = sql.split_once(" LIMIT ").unwrap();
        assert!(check.contains("denominator"), "{sql}");
    }
}

#[tokio::test]
async fn checked_work_survives_indexed_filters_windows_and_terminals() -> Result<(), StorageError> {
    let rows = [
        Reading {
            id: 1,
            numerator: 10,
            denominator: 2,
        },
        Reading {
            id: 2,
            numerator: i64::MAX,
            denominator: 0,
        },
    ];
    let db = Sqlite::in_memory()?;
    let table_owned = db.create_table_named::<Reading>("checked_readings")?;
    db.insert_named("checked_readings", &rows)?;
    let selected_owned = db.create_table_named::<SelectedReading>("selected_readings")?;
    db.insert_named("selected_readings", &[SelectedReading { id: 1 }])?;
    let table = &table_owned;
    let selected = &selected_owned;

    assert!(matches!(
        table
            .query(|r| r.numerator + 1 > 0)
            .query(|r| r.id == 1)
            .count()
            .await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert_eq!(
        table
            .query(|r| r.id == 1)
            .query(|r| r.numerator + 1 > 0)
            .count()
            .await?,
        1
    );
    assert_eq!(
        table
            .query(q!(|r| r.id == 2 || r.numerator / r.denominator > 0))
            .count()
            .await?,
        2
    );
    assert!(matches!(
        table
            .query(q!(|r| r.numerator / r.denominator > 0 || r.id == 2))
            .count()
            .await,
        Err(StorageError::Eval(linqr::EvalError::DivisionByZero))
    ));

    let checked_filter = Reading::plan().query(|r| r.numerator + 1 > 0);
    assert_eq!(
        table
            .with(selected.on(|r, s| r.id == s.id))
            .query(|r| r.numerator + 1 > 0)
            .count()
            .await?,
        1
    );
    assert!(checked_filter.on(table).exists().await?);
    assert_eq!(checked_filter.take(1).on(table).count().await?, 1);
    assert!(matches!(
        checked_filter.on(table).count().await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert!(!checked_filter.take(0).on(table).exists().await?);

    let checked_projection = Reading::plan()
        .order_by(|r| r.id)
        .select(|r| r.numerator + 1);
    assert!(checked_projection.on(table).exists().await?);
    assert!(checked_projection.on(table).at_least(1).await?);
    assert!(matches!(
        checked_projection.on(table).at_least(2).await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    Ok(())
}

#[tokio::test]
async fn projection_only_observes_visible_rows_in_rows_and_monitors() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?;
    let table_owned = db.create_table::<Reading>()?;
    db.insert(&[
        Reading {
            id: 1,
            numerator: i64::MAX,
            denominator: 0,
        },
        Reading {
            id: 2,
            numerator: -1,
            denominator: 1,
        },
        Reading {
            id: 3,
            numerator: -2,
            denominator: 1,
        },
    ])?;
    let table = &table_owned;
    let selected = Reading::plan()
        .order_by(|r| (r.numerator, r.id))
        .skip(1)
        .take(1)
        .select(|r| r.numerator + 1);

    assert_eq!(selected.on(&db.blocking().table::<Reading>()).all()?, [0]);
    assert_eq!(selected.on(table).all().await?, [0]);
    let mut cursor = selected.on(table).with_total().stream();
    assert_eq!(cursor.pull(1).await?, Some(vec![0]));
    assert_eq!(cursor.total(), Some(1));
    drop(cursor);

    let watched = std::sync::Mutex::new(Vec::new());
    let (_, report) = selected
        .on(table)
        .observe(Monitor::new().on_item(|n: &i64, _| watched.lock().unwrap().push(*n)))
        .all()
        .await?;
    assert_eq!(*watched.lock().unwrap(), [0]);
    assert_eq!(report.progress.yielded, 1);
    Ok(())
}

#[tokio::test]
async fn wide_grouped_sums_keep_numeric_order() -> anyhow::Result<()> {
    #[derive(Queryable)]
    struct Line {
        id: i64,
        units: u64,
    }
    let max = i64::MAX as u64;
    let rows: Vec<_> = [max, 1, max, max]
        .into_iter()
        .enumerate()
        .map(|(i, units)| Line {
            id: i as i64,
            units,
        })
        .collect();
    let db = Sqlite::in_memory()?;
    let table_owned = db.create_table::<Line>()?;
    db.insert(&rows)?;
    let table = &table_owned;

    let p = Line::plan()
        .group_by(|r| r.id < 2)
        .select(|g| (g.key(), g.units.sum()))
        .order_by(|r| r.1);
    assert_eq!(
        p.on(table).all().await?,
        [(true, max + 1), (false, max * 2)]
    );
    assert_eq!(p.on(table).take(1).sum(|r| r.1).await?, max + 1);
    assert_eq!(p.on(table).avg(|r| r.1).await?, p.on(&rows).avg(|r| r.1)?);
    assert!(matches!(
        p.on(table).sum(|r| r.1).await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    Ok(())
}

#[tokio::test]
async fn streaming_sqlite_cursor_evaluates_lazily_counts_on_request_and_aborts_on_drop()
-> anyhow::Result<()> {
    let db = Sqlite::in_memory()?;
    let table_owned = db.create_table_named::<Reading>("streaming_readings")?;
    let mut seed: Vec<Reading> = (1..=80)
        .map(|id| Reading {
            id,
            numerator: id * 10,
            denominator: 1,
        })
        .collect();
    // Row 80 overflows `numerator + 1` AND divides by zero!
    seed[79] = Reading {
        id: 80,
        numerator: i64::MAX,
        denominator: 0,
    };
    db.insert_named("streaming_readings", &seed)?;
    let table = &table_owned;

    let fallible_proj = Reading::plan()
        .order_by(|r| r.id)
        .select(|r| r.numerator + 1);

    // 1. Explicitly counted cursor computes `total() == Some(80)` over base columns WITHOUT
    //    evaluating `numerator + 1` on row 80; pulling 2 rows and dropping aborts cleanly!
    {
        let blocking = db.blocking().table_named::<Reading>("streaming_readings");
        let mut sync_cur = fallible_proj.on(&blocking).with_total().stream();
        assert_eq!(sync_cur.pull(2)?, Some(vec![11, 21]));
        assert_eq!(sync_cur.total(), Some(80));
        // Dropping early releases the statement without reaching row 80.
    }

    // 2. Uncounted async cursor skips `COUNT(*) OVER ()` (`total() == None`), streams bounded
    //    batches, and aborts cleanly on drop before reaching row 80.
    {
        let mut async_cur = fallible_proj.on(table).stream();
        assert_eq!(async_cur.pull(5).await?, Some(vec![11, 21, 31, 41, 51]));
        assert_eq!(async_cur.total(), None);
    }

    // 3. Immediately reusing the connection after dropping an open cursor works without contention,
    //    and pulling all the way to row 80 surfaces the exact `ArithmeticOverflow`.
    let mut full_cur = fallible_proj.on(table).stream();
    let _first_79 = full_cur.pull(79).await?;
    let err = full_cur.pull(1).await.unwrap_err();
    assert!(matches!(
        err,
        linqr::PageError::Source(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    Ok(())
}

#[tokio::test]
async fn nested_queries_and_two_readers_progress_across_refill_boundaries() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Reading>()?;
    for n in [1, 2, 31, 32, 33, 34, 64, 65, 97] {
        let rows: Vec<_> = (1..=n)
            .map(|id| Reading {
                id,
                numerator: id,
                denominator: 1,
            })
            .collect();
        db.replace_rows(&rows)?;
        let sync = db.blocking().table::<Reading>();
        let mut a = sync.order_by(|r| r.id).stream();
        let mut b = (&table).order_by(|r| r.id.desc()).with_total().stream();
        for id in 1..=n {
            let (ascending, descending) = (a.next()?, b.next().await?);
            assert_eq!(ascending.unwrap().id, id);
            assert_eq!(descending.unwrap().id, n + 1 - id);
            if id == 1 && n > 32 {
                assert!(db.with_connection(|_| ()).is_err());
            }
            if id % 32 == 1 {
                assert_eq!(db.blocking().table::<Reading>().count()?, n as usize);
                assert_eq!((&table).count().await?, n as usize);
                (&table).query(|r| r.id == id).explain().await?;
            }
        }
        assert_eq!(b.total(), Some(n as u64));
        assert!(a.next()?.is_none());
        assert!(b.next().await?.is_none());
        db.with_connection(|_| ())?;
    }
    Ok(())
}

#[tokio::test]
async fn saved_seek_reuses_the_order_and_rechecks_each_source_scope() -> anyhow::Result<()> {
    use linqr::guard::{AccessDecision, ColumnUsage, GuardContributor, GuardedError};
    use linqr::ir::ColumnDef;

    #[derive(Queryable)]
    struct Entry {
        #[linqr(key)]
        id: i64,
        active: bool,
        score: i64,
        label: String,
    }
    struct HideId;
    impl GuardContributor<()> for HideId {
        fn check_column(&self, col: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
            if col.path == ["id"] {
                AccessDecision::Deny("private key".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }
    let rows: Vec<_> = (1..=5)
        .rev()
        .map(|id| Entry {
            id,
            active: id > 1,
            score: 3,
            label: format!("r{id}"),
        })
        .collect();
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Entry>()?;
    db.insert(&rows)?;
    let visible = Permit::new(Entry::rule(|r| r.active), Guard::allow_unclassified(), ());
    let denied = Permit::new(
        Entry::rule(|r| r.active),
        Guard::allow_unclassified().with(HideId),
        (),
    );
    // Both capabilities restrict rows, including a field denied to caller filters.
    let restrict_ids = Permit::from(Entry::rule(|r| r.id < 4));
    let layered = || table.under(&denied).under(&restrict_ids);
    assert_eq!(
        db.blocking()
            .table::<Entry>()
            .under(&denied)
            .under(&restrict_ids)
            .sum(|r| r.score)?,
        6
    );
    assert_eq!(layered().sum(|r| r.score).await?, 6);
    assert_eq!(
        layered()
            .select(|r| r.score)
            .stream()
            .pull(3)
            .await?
            .unwrap(),
        [3, 3]
    );
    assert!(layered().query(|r| r.id > 0).count().await.is_err());

    // A saved window consumes the effective keys even if a caller only counts.
    struct HideProjection(&'static str);
    impl GuardContributor<()> for HideProjection {
        fn check_column(&self, col: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
            if usage == ColumnUsage::Project && col.path == [self.0] {
                AccessDecision::Deny("private projection".into())
            } else {
                AccessDecision::Abstain
            }
        }
    }
    let deny =
        |name| Permit::from_guard(Guard::allow_unclassified().with(HideProjection(name)), ());
    let window = Entry::plan()
        .order_by(|e| e.score)
        .prepare_seek(None, 2)?
        .into_windowed_plan();
    let refused = window.order_by(|e| {
        (
            e.id,
            if e.id > 0 {
                SortDir::Asc
            } else {
                SortDir::Desc
            },
        )
    });
    let prefixed = Entry::plan().query(|e| e.active).then(&refused);
    for plan in [&refused, &prefixed] {
        let rule = deny("id");
        let count = plan.count();
        assert!(matches!(rows.under(&rule).ask(&count),
            Err(GuardedError::Denied(d)) if d.field == "id" && d.usage == ColumnUsage::Project));
        assert!(matches!(table.under(&rule).ask(&count).await,
            Err(GuardedError::Denied(d)) if d.field == "id" && d.usage == ColumnUsage::Project));
    }
    let composed = Entry::plan().query(|e| e.active).then(&window);
    for plan in [&window, &composed] {
        let count = plan.count();
        for field in ["score", "id"] {
            let rule = deny(field);
            assert!(matches!(rows.under(&rule).ask(&count),
                Err(GuardedError::Denied(d)) if d.field == field && d.usage == ColumnUsage::Project));
            assert!(matches!(table.under(&rule).ask(&count).await,
                Err(GuardedError::Denied(d)) if d.field == field && d.usage == ColumnUsage::Project));
        }
        let unrelated = deny("label");
        assert_eq!(table.under(&unrelated).ask(&count).await?, 2);
        assert_eq!(rows.under(&unrelated).ask(&count)?, 2);
    }

    let ordered = Entry::plan().order_by(|r| r.score).select(|r| r.label);
    let first = ordered.page(2);
    assert_eq!(first.plan().projections().len(), 3);
    let local = (&rows).under(&visible).ask(&first)?;
    assert_eq!(local.items, ["r2", "r3"]);
    assert_eq!(table.under(&visible).ask(&first).await?, local);
    let unscoped = (&table).ask(&first);
    assert!(
        table
            .explain(&first)
            .await?
            .logical
            .contains("page(limit=2)")
    );
    assert_eq!(unscoped.await?.items, ["r1", "r2"]);

    let next = ordered.page(2).after(local.next.as_ref());
    let last = table.under(&visible).ask(&next).await?;
    assert_eq!(last.items, ["r4", "r5"]);
    assert!(!last.has_more);
    assert_eq!((&rows).under(&visible).ask(&next)?, last);
    let numbered = ordered.page(2).number(2).with_total();
    let counted = table.under(&visible).ask(&numbered).await?;
    assert_eq!(counted.items, last.items);
    assert_eq!(counted.total, 4);
    assert_eq!(
        counted,
        db.blocking()
            .table::<Entry>()
            .under(&visible)
            .ask(&numbered)?
    );
    let resumed = table
        .under(&visible)
        .order_by(|r| r.score)
        .select(|r| r.label)
        .page(2)
        .after(local.next)
        .with_total()
        .await?;
    assert_eq!(counted, resumed);
    assert!(matches!(table.under(&denied).ask(&numbered).await,
        Err(GuardedError::Denied(d)) if d.field == "id"));
    // The implicit tie-breaker is absent from the user's projection.
    for page in [&first, &next] {
        assert!(matches!(table.under(&denied).ask(page).await,
            Err(GuardedError::Denied(d)) if d.field == "id"));
        assert!(matches!((&rows).under(&denied).ask(page),
            Err(GuardedError::Denied(d)) if d.field == "id"));
    }
    let forbidden = Entry::plan()
        .query(|r| r.id > 0)
        .order_by(|r| r.score)
        .select(|r| r.label)
        .page(0);
    assert!(matches!(table.under(&denied).ask(&forbidden).await,
        Err(GuardedError::Denied(d)) if d.field == "id"));
    let bad = "invalid";
    let invalid_token = ordered.page(2).after(bad);
    let zero = ordered.page(0);
    for page in [&invalid_token, &zero] {
        assert!(matches!((&rows).under(&denied).ask(page),
            Err(GuardedError::Denied(d)) if d.field == "id"));
        assert!(matches!(table.under(&denied).ask(page).await,
            Err(GuardedError::Denied(d)) if d.field == "id"));
    }
    assert!(matches!(
        (&rows).under(&visible).ask(&zero),
        Err(GuardedError::Source(SeekError::ZeroLimit))
    ));
    assert!(matches!(
        table.under(&visible).ask(&zero).await,
        Err(GuardedError::Source(SeekError::ZeroLimit))
    ));
    Ok(())
}

#[tokio::test]
async fn inspection_uses_the_prepared_question_or_its_refusal() -> anyhow::Result<()> {
    #[derive(Queryable)]
    struct Issue {
        #[linqr(key)]
        id: i64,
    }
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Issue>()?;
    db.insert(&[Issue { id: 1 }, Issue { id: 2 }])?;
    let policy = Policy::<Issue>::new().must("valid", "id != 2", |r| r.id != 2)?;
    let saved = Issue::plan().audit(&policy);
    let direct = db.blocking().table::<Issue>();
    let expected = table.query(policy.failing().test()).explain().await?;
    let actual = table.explain(&saved).await?;
    assert_eq!(actual.steps, expected.steps);
    assert_ne!(
        actual.steps,
        table.explain(&Issue::plan().all()).await?.steps
    );
    assert_eq!(saved.plan().stages().len(), 1);
    assert_eq!(direct.ask(&saved)?[0].0.id, 2);
    assert_eq!((&table).audit(&policy).await?[0].0.id, 2);

    let bad = "invalid";
    let ordered = Issue::plan().order_by(|r| r.id);
    for question in [
        Issue::plan().page(0),
        ordered.take(1).page(2),
        ordered.page(2).after(bad),
    ] {
        let inspection = table.explain(&question).await.unwrap_err();
        let refusal = inspection.reason::<SeekError>().unwrap().to_string();
        assert_eq!(refusal, direct.ask(&question).err().unwrap().to_string());
        assert_eq!(
            refusal,
            (&table).ask(&question).await.err().unwrap().to_string()
        );
    }
    Ok(())
}

#[tokio::test]
async fn refill_errors_are_delivered_once_in_both_modes() -> anyhow::Result<()> {
    use linqr::{AsyncCursor, RowSource, SyncRowSource};
    use linqr_sqlite::{SqliteDriver, Table};
    type Direct = Table<'static, SqliteDriver<linqr::SyncAdapter>, Reading>;

    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Reading>()?;
    let direct = db.blocking().table::<Reading>();
    let plan = Reading::plan()
        .order_by(|r| r.id)
        .select(|r| r.numerator / r.denominator);
    for bad in [1, 2, 3, 34, 35] {
        db.replace_rows(
            &(1..=64)
                .map(|id| Reading {
                    id,
                    numerator: 10,
                    denominator: i64::from(id != bad),
                })
                .collect::<Vec<_>>(),
        )?;
        macro_rules! check {
            ($open:expr, |$cursor:ident| $next:expr) => {{
                let opened = $open;
                if bad == 1 {
                    assert!(matches!(
                        opened,
                        Err(StorageError::Eval(linqr::EvalError::DivisionByZero))
                    ));
                } else {
                    let (_, mut $cursor) = opened?;
                    for id in 1..=bad + 2 {
                        let step = $next;
                        if id == bad {
                            assert!(matches!(
                                step,
                                Err(StorageError::Eval(linqr::EvalError::DivisionByZero))
                            ));
                        } else {
                            assert_eq!(step?, (id < bad).then_some(10));
                        }
                    }
                }
            }};
        }
        check!((&table).open_rows(plan.clone(), false).await, |cursor| {
            cursor.next_item().await
        });
        check!((&direct).open_rows_sync(plan.clone(), false), |cursor| {
            <&Direct as SyncRowSource<i64, Projected>>::next_row_sync(&mut cursor)
        });
    }
    Ok(())
}

#[test]
fn row_scopes_compose_across_same_schema_joins_and_boundary_permits_notify_atomically() {
    use linqr::guard::{AccessDecision, ColumnUsage, GuardContributor};
    use linqr::ir::ColumnDef;
    use std::sync::{Arc, Mutex};

    #[derive(Queryable)]
    struct Task {
        id: i64,
        parent: i64,
        points: i64,
    }
    #[derive(Default)]
    struct Log(Mutex<Vec<(String, ColumnUsage)>>);
    impl Log {
        fn take(&self) -> Vec<(String, ColumnUsage)> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }
    struct Rule(bool);
    impl GuardContributor<Arc<Log>> for Rule {
        fn check_column(&self, c: &ColumnDef, _: ColumnUsage, _: &Arc<Log>) -> AccessDecision {
            if self.0 && c.path == ["points"] {
                AccessDecision::Deny("private".into())
            } else {
                AccessDecision::Abstain
            }
        }
        fn on_access(&self, c: &ColumnDef, u: ColumnUsage, log: &Arc<Log>) {
            log.0.lock().unwrap().push((c.path.join("."), u));
        }
    }
    let tasks = vec![
        Task {
            id: 1,
            parent: 2,
            points: 8,
        },
        Task {
            id: 2,
            parent: 0,
            points: 9,
        },
    ];
    let db = Sqlite::in_memory().unwrap().blocking();
    let table = db.create_table::<Task>().unwrap();
    db.insert(&tasks).unwrap();
    let log = Arc::new(Log::default());
    let rule = |deny| Guard::allow_unclassified().with(Rule(deny));
    let permit = Permit::new(Task::rule(|t| t.id == 2), rule(true), log.clone());
    let allow = Permit::from_guard(rule(false), log.clone());
    let one_id_project = vec![("id".to_owned(), ColumnUsage::Project)];
    let refused = Task::plan().query(|t| t.points > 0).order_by(|t| {
        (
            t.id,
            if t.id > 0 {
                SortDir::Asc
            } else {
                SortDir::Desc
            },
        )
    });
    let composed = Task::plan().then(&refused);
    assert!(refused.capture_error().is_some());
    assert_eq!(composed.capture_error(), refused.capture_error());

    macro_rules! check {
        ($source:expr) => {{
            let rows = $source;
            // A late capture error cannot hide an earlier denied field or publish partial access.
            let checked = rows.under(&permit);
            for result in [
                refused.on(&checked).count(),
                composed.on(&checked).count(),
                (&checked).query(|t| t.id > 0).then(&refused).count(),
            ] {
                assert!(matches!(result, Err(linqr::guard::GuardedError::Denied(d))
                    if d.field == "points" && d.usage == ColumnUsage::Filter));
            }
            assert!(log.take().is_empty());

            let right = rows.under(&Task::rule(|t| t.id == 2));
            let left = rows.scoped(|t| t.id == 1);
            let narrower = left.scoped(|t| t.points > 0);
            let ids = (&left).join((&right).on(|a, b| a.parent == b.id))
                .select(|a, _| a.id).all().unwrap();
            assert_eq!(ids, [1]);
            let ids = (&left).join(right.on(|a, b| a.parent == b.id))
                .join(narrower.on(|a, _, c| a.id == c.id))
                .select(|a, b, c| (a.id, b.id, c.id)).all().unwrap();
            assert_eq!(ids, [(1, 2, 1)]);
            assert_eq!((&left).count().unwrap(), 1);
            let matched = rows.with(right.on(|a, b| a.parent == b.id)).all().unwrap();
            assert_eq!(matched.len(), 1);
            assert_eq!(matched[0].points, 8);

            let left = rows
                .under(&Task::rule(|t| t.id == 2))
                .without(rows.query(|b| b.points > 0).on(|a, b| a.parent == b.id))
                .select(|t| t.id)
                .all()
                .unwrap();
            assert_eq!(left, [2]);

            let ids = rows
                .join(right.on(|a, b| a.parent == b.id))
                .query(|_, b| b.id == 2)
                .select(|a, _| a.id)
                .all()
                .unwrap();
            assert_eq!(ids, [1]);

            assert_eq!(
                rows.under(&permit).select(|r| r.id).all().unwrap(),
                [2]
            );
            assert_eq!(log.take(), one_id_project);

            // A denial in any layered grant suppresses `on_access` across all grants.
            assert!(rows
                .under(&allow)
                .under(&permit)
                .select(|r| r.points)
                .all()
                .is_err());
            assert!(log.take().is_empty());

            let borrowed_allow = rule(false);
            assert!(rows
                .under(&borrowed_allow.on(&log))
                .under(&permit)
                .select(|r| r.points)
                .all()
                .is_err());
            assert!(log.take().is_empty());
        }};
    }
    let scoped = table.scoped(|r| r.id == 2);
    assert_eq!((&scoped).count().unwrap(), 1);
    assert_eq!((&table).count().unwrap(), 2);
    check!(&tasks);
    check!(&table);
}

// A planner that merges two query levels tests their predicates in the order it prefers.
// A later predicate that can fail is kept out of the level below it; one that cannot fail
// leaves that level open, and the planner keeps its choice of index.
#[test]
fn a_fence_guards_grouped_rows_only_from_a_filter_that_can_fail() {
    let grouped = Reading::plan()
        .query(|r| r.id > 0)
        .group_by(|r| r.denominator)
        .select(|g| (g.key(), g.count()));
    for (plan, fenced) in [
        (grouped.query(|g| g.0 > 1), false),
        (grouped.query(|g| 10 / g.0 > 1), true),
    ] {
        let (template, _) = lower_to_physical(None, &plan, Fetch::All).unwrap();
        for (dialect, fence) in [
            (RelationalDialect::SqliteChecked, " LIMIT -1 OFFSET 0) AS "),
            (RelationalDialect::Postgres, " OFFSET 0) AS "),
        ] {
            let sql = compile_relational(&template, dialect, false)
                .unwrap()
                .render_sql(dialect.placeholder_style());
            let (grouping, later) = sql.split_once(" GROUP BY ").unwrap();
            assert!(grouping.contains(" WHERE "), "{sql}");
            assert_eq!(later.contains(fence), fenced, "{sql}");
        }
    }
}

#[test]
fn a_fence_guards_join_inputs_only_from_a_filter_that_can_fail() -> Result<(), StorageError> {
    let db = Sqlite::in_memory()?.blocking();
    let table = db.create_table::<Reading>()?;
    db.insert(&[
        Reading {
            id: 1,
            numerator: 8,
            denominator: 2,
        },
        Reading {
            id: 2,
            numerator: 8,
            denominator: 0,
        },
    ])?;
    let visible = table.scoped(|r| r.denominator == 2 || r.denominator == 4);
    let closed = |plan: linqr_store::ExecutionPlan| {
        plan.steps.iter().any(|step| {
            step.operation.contains("CO-ROUTINE") || step.operation.contains("MATERIALIZE")
        })
    };
    let joined = || (&visible).join(visible.on(|a, b| a.id == b.id));
    assert!(!closed(
        joined()
            .query(|_, b| b.numerator > 0)
            .select(|a, _| a.id)
            .explain()?
    ));
    let checked = || {
        joined()
            .query(|_, b| b.numerator / b.denominator > 0)
            .select(|a, _| a.id)
    };
    assert!(closed(checked().explain()?));
    assert_eq!(checked().all()?, [1]);
    Ok(())
}
