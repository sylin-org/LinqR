use linqr::entity::ColumnDef;
use linqr::guard::{
    AccessDecision, ColumnUsage, Guard, GuardContributor, GuardedError, Mask, Permit, Redact, guard,
};
use linqr::policy::Policy;
use linqr::prelude::*;
use linqr_sqlite::Sqlite;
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
    let policy = Policy::<Record>::new().must("prefix", "Known prefix", |row| {
        row.phone.starts_with("5557773333")
    })?;
    let row = Record {
        id: 9,
        phone: "5551236789".into(),
    };
    let filtered = policy.passing().select(|row| row.id);
    let sorted = Record::plan()
        .order_by(q!(|row| row.phone))
        .select(|row| row.id);
    let context = Context {
        clearance: false,
        audited: AtomicUsize::new(0),
    };
    let denied = Guard::allow_unclassified().with(Access);
    assert_eq!(
        denied.on(&context).check(&filtered).unwrap_err().usage,
        ColumnUsage::Filter
    );
    assert_eq!(
        denied.on(&context).check(&sorted).unwrap_err().usage,
        ColumnUsage::Sort
    );
    assert_eq!(
        denied
            .on(&context)
            .check(&Record::plan())
            .unwrap_err()
            .usage,
        ColumnUsage::Project
    );
    assert_eq!(context.audited.load(Ordering::Relaxed), 0);
    let low = denied.on::<Record>(&context);
    let denied_report = policy.explain_with(&row, &low);
    assert_eq!(denied_report[0].clauses[0].actual[0].1, "[REDACTED]");

    let context = Context {
        clearance: true,
        audited: AtomicUsize::new(0),
    };
    let masked = Guard::allow_unclassified().with(Access).with(Mask);
    let high = masked.on::<Record>(&context);
    for grant in [high.and(&low), low.and(&high)] {
        let report = policy.explain_with(&row, &grant);
        assert_eq!(report[0].clauses[0].actual[0].1, "[REDACTED]");
        assert!(!report[0].clauses[0].expression.contains("3333"));
        assert_eq!(context.audited.load(Ordering::Relaxed), 0);
    }
    high.check(&filtered)?;
    assert_eq!(context.audited.load(Ordering::Relaxed), 1);
    assert!(
        filtered
            .describe_presented(&masked.on::<Record>(&context))
            .contains("***-3333")
    );
    let masked_report = policy.explain_with(&row, &masked.on::<Record>(&context));
    assert_eq!(masked_report[0].clauses[0].actual[0].1, "***-6789");

    let redacted = Guard::allow_unclassified().with(Access).with(Redact);
    assert!(
        filtered
            .describe_presented(&redacted.on::<Record>(&context))
            .contains("[REDACTED]")
    );
    let permitted = Guard::allow_unclassified().with(Access);
    assert!(
        policy.explain_with(&row, &permitted.on::<Record>(&context))[0].clauses[0].actual[0]
            .1
            .contains("5551236789")
    );
    Ok(())
}

#[tokio::test]
async fn guarded_and_permitted_flows_allow_unreferenced_scalar_aggregates_and_enforce_row_access()
-> anyhow::Result<()> {
    let rows = vec![
        Record {
            id: 1,
            phone: "5550001111".into(),
        },
        Record {
            id: 2,
            phone: "5550002222".into(),
        },
        Record {
            id: 3,
            phone: "5550003333".into(),
        },
    ];
    let guard = Guard::allow_unclassified().with(Access);
    let low_privilege = Context {
        clearance: false,
        audited: AtomicUsize::new(0),
    };

    // 1. In-memory guarded source:
    assert_eq!(
        rows.under(&guard.on(&low_privilege))
            .query(|r| r.id >= 2)
            .count()
            .unwrap(),
        2
    );
    assert!(
        rows.under(&guard.on(&low_privilege))
            .query(|r| r.id == 3)
            .exists()
            .unwrap()
    );
    assert_eq!(
        rows.under(&guard.on(&low_privilege))
            .query(|r| r.id >= 2)
            .select(|r| r.id)
            .all()
            .unwrap(),
        vec![2, 3]
    );
    let err = rows
        .under(&guard.on(&low_privilege))
        .query(|r| r.id >= 2)
        .all()
        .err()
        .unwrap();
    assert!(matches!(
        err,
        GuardedError::Denied(ref d) if d.field == "phone" && d.usage == ColumnUsage::Project
    ));

    // 2. Async SQLite `Permit` unifying sealed row scope and column guard:
    let sqlite = Sqlite::in_memory()?;
    let table = sqlite.create_table::<Record>()?;
    sqlite.insert(&rows)?;

    let permit = Permit::new(
        Record::rule(|r| r.id <= 2),
        Guard::allow_unclassified().with(Access),
        Context {
            clearance: false,
            audited: AtomicUsize::new(0),
        },
    );
    assert_eq!(
        table
            .under(&permit)
            .query(|r| r.id >= 1)
            .count()
            .await
            .unwrap(),
        2
    );
    let ids: Vec<i64> = table
        .under(&permit)
        .order_by(|r| r.id)
        .select(|r| r.id)
        .all()
        .await
        .unwrap();
    assert_eq!(ids, vec![1, 2]);
    let whole_err: Result<Vec<Record>, _> = table.under(&permit).query(|r| r.id == 1).all().await;
    assert!(matches!(whole_err, Err(GuardedError::Denied(_))));
    Ok(())
}

/// The key may order rows, key a cursor and be returned. It may not be filtered.
struct NoFilterOnTheKey;

impl GuardContributor<()> for NoFilterOnTheKey {
    fn check_column(&self, column: &ColumnDef, usage: ColumnUsage, _: &()) -> AccessDecision {
        if column.path == ["id"] && usage == ColumnUsage::Filter {
            AccessDecision::Deny("no filter on the key".into())
        } else {
            AccessDecision::Abstain
        }
    }
}

// Whoever may page by a key may follow every page. Resuming after a cursor is a use of
// the cursor, and a filter the caller writes on the same key is still refused.
#[tokio::test]
async fn a_served_page_can_be_followed_on_a_key_that_refuses_a_filter() -> anyhow::Result<()> {
    let rows: Vec<Record> = (1..=3)
        .map(|id| Record {
            id,
            phone: format!("555000{id}"),
        })
        .collect();
    let guard = Guard::allow_unclassified().with(NoFilterOnTheKey);
    let (mut seen, mut cursor) = (Vec::new(), None);
    loop {
        let page = rows
            .under(&guard.on(&()))
            .order_by(|r| r.id)
            .select(|r| r.id)
            .page(2)
            .after(cursor.as_ref())
            .run()?;
        seen.extend(page.items);
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen, [1, 2, 3]);

    let first = rows
        .under(&guard.on(&()))
        .order_by(|r| r.id)
        .select(|r| r.id)
        .page(1)
        .run()?;
    // This filter is the very comparison the cursor makes, and it is the caller's.
    let filtered = rows
        .under(&guard.on(&()))
        .query(|r| r.id > 1)
        .order_by(|r| r.id)
        .select(|r| r.id)
        .page(1)
        .after(first.next.as_ref())
        .run();
    assert!(matches!(
        filtered,
        Err(GuardedError::Denied(ref d)) if d.field == "id" && d.usage == ColumnUsage::Filter
    ));

    let sqlite = Sqlite::in_memory()?;
    let table = sqlite.create_table::<Record>()?;
    sqlite.insert(&rows)?;
    let permit = Permit::new(
        Record::rule(|r| r.phone != "5550003"),
        Guard::allow_unclassified().with(NoFilterOnTheKey),
        (),
    );
    let (mut seen, mut cursor) = (Vec::new(), None);
    loop {
        let page = table
            .under(&permit)
            .order_by(|r| r.id)
            .select(|r| r.id)
            .page(1)
            .after(cursor.as_ref())
            .await?;
        seen.extend(page.items);
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen, [1, 2]);

    // A saved condition still filters the key, even after projection and an empty window.
    let after_one = Record::rule(|r| r.id > 1);
    let projected = i64::rule(|id| *id > 1);
    assert!(matches!(
        rows.under(&permit).query(after_one.test()).count(),
        Err(GuardedError::Denied(ref d)) if d.field == "id" && d.usage == ColumnUsage::Filter
    ));
    assert!(matches!(
        table.under(&permit).query(after_one.test()).count().await,
        Err(GuardedError::Denied(ref d)) if d.field == "id" && d.usage == ColumnUsage::Filter
    ));
    assert!(matches!(
        table.under(&permit).select(|r| r.id).take(0).query(projected.test()).count().await,
        Err(GuardedError::Denied(ref d)) if d.field == "id" && d.usage == ColumnUsage::Filter
    ));
    let filtered = table
        .under(&permit)
        .query(|r| r.id > 1)
        .order_by(|r| r.id)
        .select(|r| r.id)
        .page(1)
        .await;
    assert!(matches!(
        filtered,
        Err(GuardedError::Denied(ref d)) if d.field == "id" && d.usage == ColumnUsage::Filter
    ));
    Ok(())
}
