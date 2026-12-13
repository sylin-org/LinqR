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
        // Drop early before reaching row 80: connection mutex must be released immediately.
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
