use linqr::guard::GuardedError;
use linqr::prelude::*;
use linqr_sqlite::Sqlite;
use linqr_store::{CandidateLimit, EvalError, FieldId, Scalar, StepKind, StorageError};

#[derive(Queryable, Debug, PartialEq)]
struct Item {
    id: i64,
    visible: bool,
    label: String,
    divisor: i64,
    extra: Option<String>,
}

fn items() -> Vec<Item> {
    [
        (1, false, "red", 0),
        (2, true, "skip", 0),
        (3, true, "red", 2),
        (4, true, "skip", 0),
        (5, true, "red", 4),
    ]
    .into_iter()
    .map(|(id, visible, label, divisor)| Item {
        id,
        visible,
        label: label.into(),
        divisor,
        extra: None,
    })
    .collect()
}

#[test]
fn prefix_prunes_rows_and_columns_before_local_windows_and_terminals() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?.blocking();
    let table = db.create_table::<Item>()?;
    let data = items();
    db.insert(&data)?;
    let plan = Item::plan()
        .query(|i| i.label.matches_pattern("r?d", None) && i.visible)
        .order_by(|i| i.id)
        .skip(1)
        .take(1)
        .select(|i| i.id);
    assert!(matches!(
        plan.on(&table).all(),
        Err(StorageError::Unsupported(_))
    ));
    let local = table.locally(4);
    let expected = plan.on(&data).all()?;
    assert_eq!(expected, [5]);
    let (found, report) = plan.on(&local).measure().all()?;
    assert_eq!(found, expected);
    assert_eq!(report.progress.seen, Some(4));
    assert_eq!(report.progress.yielded, 1);
    let detail = plan.on(&local).explain()?;
    assert!(
        detail
            .steps
            .iter()
            .any(|s| s.kind == StepKind::StorePrefix && s.operation.contains("fields=2"))
    );
    assert!(
        detail
            .steps
            .iter()
            .any(|s| s.kind == StepKind::LocalResidual
                && s.operation.contains("max_candidates=4")
                && s.operation.contains("wildcard"))
    );
    assert!(!detail.to_string().contains("r?d"));
    let mut rows = plan.on(&local).with_total().rows();
    assert_eq!(rows.pull(2)?.unwrap(), expected);
    assert_eq!(rows.total(), Some(1));
    assert_eq!(rows.report().unwrap().progress.seen, Some(4));
    let too_small = table.locally(3);
    let err = plan.on(&too_small).count().unwrap_err();
    assert_eq!(
        err.reason::<CandidateLimit>(),
        Some(&CandidateLimit { max_candidates: 3 })
    );
    assert_eq!(plan.on(&local).count()?, 1);
    let scoped = table.scoped(|i| i.visible).locally(4);
    let pattern = Item::plan().query(q!(|i| i.label.matches_pattern("r?d", None)));
    let (sum, report) = pattern.on(&scoped).measure().sum(|i| i.divisor)?;
    assert_eq!((sum, report.progress.seen), (6, Some(4)));
    assert_eq!(pattern.on(&scoped).count()?, 2);
    assert_eq!(
        pattern.on(&scoped).order_by(|i| i.id).first()?.unwrap().id,
        3
    );
    let after = Item::plan()
        .order_by(|i| i.id)
        .take(2)
        .query(|i| i.label.matches_pattern("r?d", None))
        .select(|i| i.id);
    assert_eq!(after.on(&local).all()?, after.on(&data).all()?);
    // The second block inherits the store's ordering. Its local filter
    // only needs label, and projecting visible does not require id.
    let inherited = Item::plan()
        .order_by(|i| i.id)
        .take(2)
        .query(|i| i.label.matches_pattern("r?d", None))
        .select(|i| i.visible);
    assert_eq!(inherited.on(&local).all()?, [false]);
    assert!(
        inherited.on(&local).explain()?.steps.iter().any(|step| {
            step.kind == StepKind::StorePrefix && step.operation.contains("fields=2")
        })
    );
    assert_eq!(table.locally(0).count()?, data.len());
    assert!(matches!(
        pattern.on(&table.locally(0)).count(),
        Err(StorageError::Unsupported(_))
    ));
    Ok(())
}

#[test]
fn opaque_cells_are_restored_before_filter_sort_group_and_seek() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?.blocking();
    let table = db.create_table::<Item>()?;
    let data = items();
    let mut stored = items();
    for row in &mut stored {
        row.divisor = -row.divisor;
    }
    db.insert(&stored)?;
    let local = table
        .locally(data.len())
        .opaque(&[FieldId(3)])
        .decode_with(|field, v| {
            assert_eq!(field, FieldId(3));
            let Scalar::I64(n) = v else {
                return Err(StorageError::value("expected integer"));
            };
            Ok(Scalar::I64(-n))
        });
    let positive = Item::plan()
        .query(|i| i.divisor > 0)
        .order_by(|i| (i.divisor, i.id));
    let invalid = table
        .locally(data.len())
        .opaque(&[FieldId(3)])
        .decode_with(|_, _| Ok(Scalar::Null));
    assert!(matches!(
        positive.on(&invalid).count(),
        Err(StorageError::Value(_))
    ));
    assert_eq!(
        positive.on(&local).all()?.iter().collect::<Vec<_>>(),
        positive.on(&data).all()?
    );
    let page = positive.on(&local).seek_after(None, 1)?;
    assert_eq!(page.items[0].id, 3);
    let next = positive
        .on(&local)
        .seek_after(page.next_cursor.as_ref(), 1)?;
    assert_eq!(next.items[0].id, 5);
    assert_eq!(
        local
            .group_by(|i| i.divisor)
            .select(|g| (g.key(), g.count()))
            .all()?,
        data.group_by(|i| i.divisor)
            .select(|g| (g.key(), g.count()))
            .all()?
    );
    assert!(
        positive
            .on(&local)
            .explain()?
            .to_string()
            .contains("opaque field divisor")
    );
    Ok(())
}

#[test]
fn residual_guards_preserve_both_error_orders_and_value_refusals() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?.blocking();
    let table = db.create_table::<Item>()?;
    let data = items();
    db.insert(&data)?;
    let local = table.locally(data.len());
    let guarded = Item::plan().query(q!(|i| i.label.matches_pattern("r?d", None)
        && i.visible
        && 8 / i.divisor > 1));
    assert_eq!(guarded.on(&local).count()?, guarded.on(&data).count()?);
    let reversed = Item::plan().query(q!(|i| 8 / i.divisor > 1
        && i.visible
        && i.label.matches_pattern("r?d", None)));
    assert!(matches!(
        reversed.on(&data).count(),
        Err(EvalError::DivisionByZero)
    ));
    assert!(matches!(
        reversed.on(&local).count(),
        Err(StorageError::Eval(EvalError::DivisionByZero))
    ));
    assert!(matches!(
        local
            .query(|i| i.label.matches_pattern("a\0*", None))
            .count(),
        Err(StorageError::Value(_))
    ));
    Ok(())
}

#[tokio::test]
async fn async_reports_candidates_and_fails_closed_on_the_probe() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?;
    let table = db.create_table::<Item>()?;
    db.insert(&items())?;
    let bounded = table.locally(4);
    let plan = Item::plan().query(|i| i.visible && i.label.matches_pattern("*d", None));
    let (n, report) = plan.on(&bounded).measure().count().await?;
    assert_eq!(
        (n, report.progress.seen, report.progress.yielded),
        (2, Some(4), 1)
    );
    let small = table.locally(3);
    let mut rows = plan.on(&small).order_by(|i| i.id).select(|i| i.id).rows();
    assert_eq!(rows.next().await?, Some(3));
    assert!(rows.next().await.is_err());
    assert!(rows.is_closed());
    assert_eq!(rows.progress().seen, Some(4));
    let forbidden = table.locally(5).opaque(&[FieldId(2)]);
    let permit = Permit::from(Item::rule(|i| i.label == "red"));
    assert!(matches!(
        forbidden.under(&permit).take(1).count().await,
        Err(GuardedError::Source(StorageError::Unsupported(_)))
    ));
    Ok(())
}
