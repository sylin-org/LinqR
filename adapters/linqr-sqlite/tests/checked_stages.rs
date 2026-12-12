use linqr::prelude::*;
use linqr_relational::{compile_relational, RelationalDialect};
use linqr_sqlite::SqliteDatabase;
use linqr_storage::{lower_to_physical, StorageError, TerminalDemand};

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
    let db = SqliteDatabase::open_in_memory()?;
    let table = db.create_table_named("checked_readings", &rows)?;
    let selected = db.create_table_named("selected_readings", &[SelectedReading { id: 1 }])?;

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
    assert!(matches!(
        table.apply(&checked_filter).exists().await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert!(matches!(
        table.apply(&checked_filter.clone().take(1)).count().await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert!(matches!(
        table.apply(&checked_filter.take(0)).exists().await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert!(
        !table
            .take(0)
            .query(|r| r.numerator + 1 > 0)
            .exists()
            .await?
    );

    let checked_sort = Reading::plan().order_by(|r| (r.id, r.numerator + 1));
    assert!(matches!(
        table.apply(&checked_sort).count().await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert!(matches!(
        table.apply(&checked_sort).exists().await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert!(matches!(
        table.apply(&checked_sort.clone().take(1)).count().await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert!(matches!(
        table
            .apply(&checked_sort.clone().query(|r| r.id == 1))
            .count()
            .await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert!(matches!(
        table.apply(&checked_sort.clone().take(0)).count().await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert!(matches!(
        table
            .apply(&checked_sort.clone().query(|r| r.id == 1).take(0))
            .count()
            .await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert!(matches!(
        table
            .apply(&checked_sort.query(|_| false).take(0))
            .exists()
            .await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert_eq!(
        table.take(0).order_by(|r| r.numerator + 1).count().await?,
        0
    );

    let checked_projection = Reading::plan()
        .order_by(|r| r.id)
        .select(|r| r.numerator + 1);
    assert!(matches!(
        table.apply(&checked_projection).count().await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert!(table.apply(&checked_projection).exists().await?);
    assert!(table.apply(&checked_projection).at_least(1).await?);
    assert!(matches!(
        table.apply(&checked_projection).at_least(2).await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert!(matches!(
        table
            .order_by(|r| r.id.desc())
            .select(|r| r.numerator + 1)
            .exists()
            .await,
        Err(StorageError::Eval(linqr::EvalError::ArithmeticOverflow))
    ));
    assert_eq!(
        table
            .order_by(|r| r.id)
            .take(1)
            .select(|r| r.numerator + 1)
            .count()
            .await?,
        1
    );
    assert_eq!(table.take(0).select(|r| r.numerator + 1).count().await?, 0);
    Ok(())
}

#[tokio::test]
async fn projection_only_observes_visible_rows_in_counted_and_uncounted_reads() -> anyhow::Result<()> {
    let db = SqliteDatabase::open_in_memory()?;
    let table = db.create_table(&[
        Reading { id: 1, numerator: i64::MAX, denominator: 0 },
        Reading { id: 2, numerator: -1, denominator: 1 },
        Reading { id: 3, numerator: -2, denominator: 1 },
    ])?;
    let selected = Reading::plan().order_by(|r| (r.numerator, r.id))
        .skip(1).take(1).select(|r| r.numerator + 1);
    let counted = table.clone().with_exact_output_total();
    for (source, total) in [(&table, None), (&counted, Some(1))] {
        assert_eq!(source.apply(&selected).all().await?, [0]);
        assert_eq!(source.apply(&selected).count().await?, 1);
        assert!(source.apply(&selected).exists().await?);
        let mut page = source.apply(&selected).paging();
        assert_eq!(page.pull(1).await?, Some(vec![0]));
        assert_eq!(page.total(), total);
        drop(page);
        let mut watched = Vec::new();
        source.apply(&selected).on_each(|n| watched.push(n)).run().await?;
        assert_eq!(watched, [0]);
    }
    Ok(())
}
