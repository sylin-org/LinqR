//! SQLite-specific diagnostics. The common split contract runs in provider.rs.
use linqr::prelude::*;
use linqr_sqlite::Sqlite;
use linqr_store::{CandidateLimit, StepKind, StorageError};

#[derive(Queryable)]
struct Item {
    id: i64,
    label: String,
}

#[test]
fn sqlite_keeps_native_refusals_and_reports_the_local_limit() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?.blocking();
    let table = db.create_table::<Item>()?;
    db.insert(&[
        Item {
            id: 1,
            label: "red".into(),
        },
        Item {
            id: 2,
            label: "skip".into(),
        },
    ])?;
    let plan = Item::plan().query(|i| i.label.matches_pattern("r?d", None));
    assert!(matches!(
        plan.on(&table).count(),
        Err(StorageError::Unsupported(_))
    ));
    let local = table.locally(1);
    let detail = plan.on(&local).explain()?;
    assert!(
        detail
            .steps
            .iter()
            .any(|s| s.kind == StepKind::LocalResidual && s.operation.contains("wildcard"))
    );
    assert!(!detail.to_string().contains("r?d"));

    // An opaque label requires local evaluation even before testing wildcard support.
    let opaque = table.locally(1).opaque(&[Item::F_LABEL]);
    let detail = plan.on(&opaque).explain()?;
    assert!(detail.steps.iter().any(|s| {
        s.kind == StepKind::LocalResidual && s.operation.contains("opaque field label")
    }));

    let err = plan.on(&local).count().unwrap_err();
    assert_eq!(
        err.reason::<CandidateLimit>(),
        Some(&CandidateLimit { max_candidates: 1 })
    );

    // The same shape with an unrepresentable binding must fail before splitting.
    assert!(matches!(
        local
            .query(|i| i.label.matches_pattern("a\0*", None))
            .count(),
        Err(StorageError::Value(_))
    ));
    Ok(())
}
