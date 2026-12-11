use linqr::entity::ColumnDef;
use linqr::prelude::*;
use linqr_guard::{guard, AccessDecision, ColumnUsage, Guard, GuardContributor, Mask, Redact};
use linqr_rules::{Policy, RuleSeverity};
use std::sync::atomic::{AtomicUsize, Ordering};

#[guard]
#[derive(Queryable)]
struct Record {
    id: i64,
    #[guard(class = "pii.phone", veil = "last4")]
    phone: String,
}

struct Context {
    clearance: bool,
    audited: AtomicUsize,
}
struct Access;

impl GuardContributor<Context> for Access {
    fn check_column(
        &self,
        column: &ColumnDef,
        _: ColumnUsage,
        context: &Context,
    ) -> AccessDecision {
        if column.note("guard", "class").is_none() {
            return AccessDecision::Abstain;
        }
        if context.clearance {
            AccessDecision::Permit
        } else {
            AccessDecision::Deny("clearance required".into())
        }
    }

    fn on_access(&self, column: &ColumnDef, _: ColumnUsage, context: &Context) {
        if column.note("guard", "class").is_some() {
            context.audited.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[test]
fn contributors_check_usage_and_share_one_presenter_with_rules() -> anyhow::Result<()> {
    let policy = Policy::new().with_rule(
        "prefix",
        RuleSeverity::Must,
        "Known prefix",
        Record::plan().query(|row| row.phone.starts_with("5557773333")),
    )?;
    let row = Record {
        id: 9,
        phone: "5551236789".into(),
    };
    let filtered = policy.compliant_plan().select(|row| row.id);
    let sorted = Record::plan()
        .order_by(q!(|row| row.phone))
        .select(|row| row.id);
    let context = Context {
        clearance: false,
        audited: AtomicUsize::new(0),
    };
    let denied = Guard::new().with(Access);
    assert_eq!(
        denied.check(&filtered, &context).unwrap_err().usage,
        ColumnUsage::Filter
    );
    assert_eq!(
        denied.check(&sorted, &context).unwrap_err().usage,
        ColumnUsage::Sort
    );
    assert_eq!(
        denied.check(&Record::plan(), &context).unwrap_err().usage,
        ColumnUsage::Project
    );
    assert_eq!(context.audited.load(Ordering::Relaxed), 0);
    let denied_report = policy.explain_with(&row, &denied.presenter(&context));
    assert_eq!(denied_report[0].clauses[0].actual[0].1, "[REDACTED]");

    let context = Context {
        clearance: true,
        audited: AtomicUsize::new(0),
    };
    let masked = Guard::new().with(Access).with(Mask);
    masked.check(&filtered, &context)?;
    assert_eq!(context.audited.load(Ordering::Relaxed), 1);
    assert!(filtered
        .describe_presented(&masked.presenter(&context))
        .contains("***-3333"));
    let masked_report = policy.explain_with(&row, &masked.presenter(&context));
    assert_eq!(masked_report[0].clauses[0].actual[0].1, "***-6789");

    let redacted = Guard::new().with(Access).with(Redact);
    assert!(filtered
        .describe_presented(&redacted.presenter(&context))
        .contains("[REDACTED]"));
    let permitted = Guard::new().with(Access);
    assert!(
        policy.explain_with(&row, &permitted.presenter(&context))[0].clauses[0].actual[0]
            .1
            .contains("5551236789")
    );
    Ok(())
}

#[tokio::test]
async fn guarded_flow_allows_unreferenced_scalar_aggregates_and_enforces_row_access() -> anyhow::Result<()> {
    use linqr_guard::{GuardSourceExt, GuardedCollectionQuery, GuardedError};
    use linqr_sqlite::{AsyncSqliteDb, SqliteStore};
    use std::sync::Arc;

    let rows = vec![
        Record { id: 1, phone: "5550001111".into() },
        Record { id: 2, phone: "5550002222".into() },
        Record { id: 3, phone: "5550003333".into() },
    ];
    let guard = Guard::new().with(Access);
    let low_privilege = Context {
        clearance: false,
        audited: AtomicUsize::new(0),
    };

    // 1. In-memory guarded source: `.try_count()` and `.try_exists()` over `id` succeed without
    //    clearance because `phone` is never projected in a scalar aggregate!
    assert_eq!(
        rows.guarded(&guard, &low_privilege)
            .query(|r| r.id >= 2)
            .try_count()
            .unwrap(),
        2
    );
    assert!(
        rows.guarded(&guard, &low_privilege)
            .query(|r| r.id == 3)
            .try_exists()
            .unwrap()
    );
    // Projecting only `id` also succeeds without clearance:
    assert_eq!(
        rows.guarded(&guard, &low_privilege)
            .query(|r| r.id >= 2)
            .select(|r| r.id)
            .try_collect_vec()
            .unwrap(),
        vec![2, 3]
    );
    // Whole-row fetch (which projects `phone`) is denied with `ColumnUsage::Project`:
    let err = rows
        .guarded(&guard, &low_privilege)
        .query(|r| r.id >= 2)
        .try_collect_vec()
        .err()
        .unwrap();
    assert!(matches!(
        err,
        GuardedError::Denied(ref d) if d.field == "phone" && d.usage == ColumnUsage::Project
    ));

    // 2. Async SQLite guarded source with injected mandatory row scope:
    let db = AsyncSqliteDb::new(Arc::new(SqliteStore::open_in_memory(&rows)?));
    let scoped_guarded = (&db)
        .guarded(&guard, &low_privilege)
        .with_row_scope(Record::filter(|r| r.id <= 2));
    assert_eq!(scoped_guarded.clone().query(|r| r.id >= 1).count().await.unwrap(), 2);
    let ids: Vec<i64> = scoped_guarded
        .order_by(|r| r.id)
        .select(|r| r.id)
        .all()
        .await
        .unwrap();
    assert_eq!(ids, vec![1, 2]);
    let whole_err: Result<Vec<Record>, _> = (&db)
        .guarded(&guard, &low_privilege)
        .query(|r| r.id == 1)
        .all()
        .await;
    assert!(matches!(whole_err, Err(GuardedError::Denied(_))));
    Ok(())
}
