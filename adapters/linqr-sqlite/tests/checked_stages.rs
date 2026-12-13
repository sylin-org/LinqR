use linqr::prelude::*;
use linqr_sqlite::{compile_relational, RelationalDialect, Sqlite};
use linqr_store::{lower_to_physical, StorageError, TerminalDemand};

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
        for (demand, expected) in [
            (
                TerminalDemand::Count,
                format!("SELECT COUNT(*) FROM readings AS _q0 WHERE (_q0.id = {placeholder})"),
            ),
            (
                TerminalDemand::Exists,
                format!(
                    "SELECT EXISTS(SELECT 1 FROM readings AS _q0 WHERE (_q0.id = {placeholder}))"
                ),
            ),
        ] {
            let (template, _) = lower_to_physical(None, &filter, demand).unwrap();
            let compiled = compile_relational(&template, dialect, false).unwrap();
            assert_eq!(compiled.render_sql(dialect.placeholder_style()), expected);
        }
    }
}

#[tokio::test]
async fn checked_work_survives_indexed_filters_windows_and_terminals() -> Result<(), StorageError> {
    let rows = [
        Reading { id: 1, numerator: 10, denominator: 2 },
        Reading { id: 2, numerator: i64::MAX, denominator: 0 },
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
            .run(),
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
            .run()?,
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
            .has(selected, |r, s| r.id == s.id)
            .query(|r| r.numerator + 1 > 0)
            .count()
            .run()?,
        1
    );
    assert!(table.apply(&checked_filter).exists().run()?);
    assert_eq!(table.apply(&checked_filter.clone().take(1)).count().run()?, 1);
    assert!(matches!(
        table.apply(&checked_filter).count().run(),
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert!(!table.apply(&checked_filter.take(0)).exists().run()?);

    let checked_projection = Reading::plan()
        .order_by(|r| r.id)
        .select(|r| r.numerator + 1);
    assert!(table.apply(&checked_projection).exists().run()?);
    assert!(table.apply(&checked_projection).at_least(1).run()?);
    assert!(matches!(
        table.apply(&checked_projection).at_least(2).await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    Ok(())
}

#[tokio::test]
async fn projection_only_observes_visible_rows_in_rows_and_monitors() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?;
    let table_owned = db.create_table::<Reading>()?;
    db.insert(&[
        Reading { id: 1, numerator: i64::MAX, denominator: 0 },
        Reading { id: 2, numerator: -1, denominator: 1 },
        Reading { id: 3, numerator: -2, denominator: 1 },
    ])?;
    let table = &table_owned;
    let selected = Reading::plan()
        .order_by(|r| (r.numerator, r.id))
        .skip(1)
        .take(1)
        .select(|r| r.numerator + 1);

    assert_eq!(table.apply(&selected).all().run()?, [0]);
    assert_eq!(table.apply(&selected).all().await?, [0]);
    let mut cursor = table.apply(&selected).rows();
    assert_eq!(cursor.pull_sync(1)?, Some(vec![0]));
    assert_eq!(cursor.total(), Some(1));
    drop(cursor);

    let watched = std::sync::Mutex::new(Vec::new());
    let (_, report) = table
        .apply(&selected)
        .all()
        .with_monitor(|m| m.on_item(|n, _| watched.lock().unwrap().push(*n)))
        .report()
        .run()?;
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
        .select(|g| (g.key, g.sum(|r| r.units)))
        .order_by(|r| r.1);
    assert_eq!(table.apply(&p).all().run()?, [(true, max + 1), (false, max * 2)]);
    assert_eq!(table.apply(&p).take(1).sum(|r| r.1).await?, max + 1);
    assert_eq!(
        table.apply(&p).avg(|r| r.1).run()?,
        (&rows).apply(&p).avg(|r| r.1).run()?
    );
    assert!(matches!(
        table.apply(&p).sum(|r| r.1).run(),
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    Ok(())
}

#[tokio::test]
async fn streaming_sqlite_cursor_evaluates_lazily_supports_uncounted_and_aborts_on_drop() -> anyhow::Result<()> {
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

    // 1. Default counted cursor computes `total() == Some(80)` over base columns WITHOUT
    //    evaluating `numerator + 1` on row 80; pulling 2 rows and dropping aborts cleanly!
    {
        let mut sync_cur = table.apply(&fallible_proj).rows();
        assert_eq!(sync_cur.pull_sync(2)?, Some(vec![11, 21]));
        assert_eq!(sync_cur.total(), Some(80));
        // Dropping early releases the statement without reaching row 80.
    }

    // 2. Uncounted async cursor skips `COUNT(*) OVER ()` (`total() == None`), streams bounded
    //    batches, and aborts cleanly on drop before reaching row 80.
    {
        let mut async_cur = table.apply(&fallible_proj).rows().uncounted();
        assert_eq!(async_cur.pull(5).await?, Some(vec![11, 21, 31, 41, 51]));
        assert_eq!(async_cur.total(), None);
    }

    // 3. Immediately reusing the connection after dropping an open cursor works without contention,
    //    and pulling all the way to row 80 surfaces the exact `ArithmeticOverflow`.
    let mut full_cur = table.apply(&fallible_proj).rows().uncounted();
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
        let mut a = (&table).order_by(|r| r.id).rows().uncounted();
        let mut b = (&table).order_by(|r| r.id.desc()).rows();
        for id in 1..=n {
            let (ascending, descending) = if id == 1 || (id - 2) / 32 % 2 == 1 {
                (a.next_sync()?, b.next().await?)
            } else {
                (a.next().await?, b.next_sync()?)
            };
            assert_eq!(ascending.unwrap().id, id);
            assert_eq!(descending.unwrap().id, n + 1 - id);
            if id == 1 && n > 32 {
                assert!(db.with_connection(|_| ()).is_err());
            }
            if id % 32 == 1 {
                assert_eq!((&table).count().run()?, n as usize);
                assert_eq!((&table).count().await?, n as usize);
                (&table).query(|r| r.id == id).explain()?;
            }
        }
        assert_eq!(b.total(), Some(n as u64));
        assert!(a.next_sync()?.is_none());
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
    let visible = Permit::new(
        Entry::filter(|r| r.active),
        Guard::for_entity::<Entry>(),
        (),
    );
    let denied = Permit::new(Entry::filter(|r| r.active), Guard::new().with(HideId), ());
    // Both capabilities restrict rows, including a field denied to caller filters.
    let restrict_ids = Permit::from_filter(Entry::filter(|r| r.id < 4));
    let layered = || table.permit(&denied).permit(&restrict_ids);
    assert_eq!(layered().sum(|r| r.score).run()?, 6);
    assert_eq!(layered().sum(|r| r.score).await?, 6);
    assert_eq!(
        layered().select(|r| r.score).rows().pull(3).await?.unwrap(),
        [3, 3]
    );
    assert!(layered().query(|r| r.id > 0).count().run().is_err());

    let ordered = Entry::plan()
        .order_by(|r| r.score)
        .select(|r| r.label.clone());
    let first = ordered.clone().seek_after(None, 2);
    assert_eq!(first.plan().projections().len(), 3);
    let local = (&rows).permit(&visible).exec(&first).run()?;
    assert_eq!(local.items, ["r2", "r3"]);
    assert_eq!(table.permit(&visible).exec(&first).await?, local);
    let unscoped = (&table).exec(&first);
    assert!(unscoped.explain()?.logical.contains("seek_after(limit=2)"));
    assert_eq!(unscoped.run()?.items, ["r1", "r2"]);

    let next = ordered.clone().seek_after(local.next_cursor.as_ref(), 2);
    let last = table.permit(&visible).exec(&next).run()?;
    assert_eq!(last.items, ["r4", "r5"]);
    assert!(!last.has_more);
    assert_eq!((&rows).permit(&visible).exec(&next).await?, last);
    // The implicit tie-breaker is absent from the user's projection.
    for page in [&first, &next] {
        assert!(matches!(table.permit(&denied).exec(page).await,
            Err(GuardedError::Denied(d)) if d.field == "id"));
        assert!(matches!((&rows).permit(&denied).exec(page).run(),
            Err(GuardedError::Denied(d)) if d.field == "id"));
    }
    let forbidden = Entry::plan()
        .query(|r| r.id > 0)
        .order_by(|r| r.score)
        .select(|r| r.label.clone())
        .seek_after(None, 0);
    assert!(matches!(table.permit(&denied).exec(&forbidden).await,
        Err(GuardedError::Denied(d)) if d.field == "id"));
    let bad = "invalid".parse().unwrap();
    let invalid_token = ordered.clone().seek_after(Some(&bad), 2);
    assert!(matches!((&rows).permit(&denied).exec(&invalid_token).run(),
        Err(GuardedError::Denied(d)) if d.field == "id"));
    let invalid = ordered.seek_after(None, 0);
    assert!(matches!(
        table.permit(&denied).exec(&invalid).await,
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
    let policy = Policy::new().must_filter("valid", "id != 2", &Issue::filter(|r| r.id != 2))?;
    let saved = Issue::plan().audit(&policy);
    let audit = (&table).exec(&saved);
    let expected = (&table).apply(&policy.violating_filter()).all().explain()?;
    let actual = audit.explain()?;
    assert_eq!(actual.steps, expected.steps);
    assert_ne!(actual.steps, (&table).all().explain()?.steps);
    assert_eq!(audit.question().plan().stages().len(), 1);
    assert_eq!(audit.run()?[0].0.id, 2);
    assert_eq!((&table).audit(&policy).await?[0].0.id, 2);

    let bad = "invalid".parse().unwrap();
    let ordered = Issue::plan().order_by(|r| r.id);
    for question in [
        Issue::plan().seek_after(None, 0),
        ordered.clone().take(1).seek_after(None, 2),
        ordered.seek_after(Some(&bad), 2),
    ] {
        let inspection = (&table).exec(&question).explain().unwrap_err();
        let refusal = inspection.reason::<SeekError>().unwrap().to_string();
        assert_eq!(
            refusal,
            (&table).exec(&question).run().err().unwrap().to_string()
        );
        assert_eq!(
            refusal,
            (&table).exec(&question).await.err().unwrap().to_string()
        );
    }
    Ok(())
}

#[tokio::test]
async fn refill_errors_are_delivered_once_in_both_modes() -> anyhow::Result<()> {
    use linqr::{AsyncCursor, RowSource, SyncRowSource};
    use linqr_sqlite::{SqliteDriver, Table};
    type Source = Table<'static, SqliteDriver, Reading>;

    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Reading>()?;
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
        for asynchronous in [false, true] {
            let opened = if asynchronous {
                (&table).open_rows_with_options(plan.clone(), false).await
            } else {
                (&table).open_rows_sync_with_options(plan.clone(), false)
            };
            if bad == 1 {
                assert!(matches!(
                    opened,
                    Err(StorageError::Eval(linqr::EvalError::DivisionByZero))
                ));
                continue;
            }
            let (_, mut cursor) = opened?;
            for id in 1..=bad + 2 {
                let step = if asynchronous {
                    cursor.next_item().await
                } else {
                    <&Source as SyncRowSource<i64, Projected>>::next_row_sync(&mut cursor)
                };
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
    }
    Ok(())
}
