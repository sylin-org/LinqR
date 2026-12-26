#![forbid(unsafe_code)]
use linqr::{
    guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit, Veil},
    ir::ColumnDef,
    prelude::*,
};
use linqr_sqlite::{HistoryRetention::*, Sqlite};

#[derive(Queryable, Clone, Debug, PartialEq, Eq)]
struct Metric {
    #[linqr(key)]
    id: i64,
    value: i64,
    label: Option<String>,
}
fn sample(value: i64) -> Metric {
    Metric {
        id: 1,
        value,
        label: Some("private".into()),
    }
}

#[test]
fn retention_on_batches_reopen_and_rollback() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?.blocking();
    assert!(db.open_history::<Metric>("samples", MaxRows(0)).is_err());
    assert!(db.open_history_readonly::<Metric>("samples").is_err());
    let h = db.open_history::<Metric>("samples", MaxRows(3))?;
    assert_eq!(h.latest_sequence()?, None);
    assert_eq!(h.append(&[])?, 0);
    h.append(&[sample(1), sample(2)])?;
    h.append(&[sample(3), sample(4)])?;
    assert_eq!(
        h.table().order_by(|s| s.value).select(|s| s.value).all()?,
        [2, 3, 4]
    );
    assert_eq!(h.append(&(5..=10).map(sample).collect::<Vec<_>>())?, 6);
    assert_eq!(h.count()?, 3);
    assert_eq!(h.latest_sequence()?, Some(10));
    assert_eq!(
        h.table().order_by(|s| s.value).all()?,
        [sample(8), sample(9), sample(10)]
    );
    db.execute_batch(
        "CREATE TRIGGER fail_trim BEFORE DELETE ON samples BEGIN SELECT RAISE(ABORT,'stop'); END;",
    )?;
    assert!(h.append(&[sample(11), sample(12)]).is_err());
    assert_eq!(h.latest_sequence()?, Some(10));
    assert_eq!(h.count()?, 3);
    db.execute_batch("DROP TRIGGER fail_trim")?;
    let reopened = db.open_history::<Metric>("samples", MaxRows(1))?;
    assert_eq!(reopened.table().all()?, [sample(10)]);
    Ok(())
}
struct Privacy;
impl GuardContributor<()> for Privacy {
    fn check_column(&self, c: &ColumnDef, u: ColumnUsage, _: &()) -> AccessDecision {
        if c.path == ["label"] && u == ColumnUsage::Filter {
            AccessDecision::Deny("private".into())
        } else {
            AccessDecision::Abstain
        }
    }
    fn veil(&self, c: &ColumnDef, _: &()) -> Option<Veil<()>> {
        if c.path == ["label"] {
            Some(|_, _| "masked".into())
        } else {
            None
        }
    }
}
#[test]
fn scoped_grouping_and_veiling() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?.blocking();
    let h = db.open_history::<Metric>("metrics", Unbounded)?;
    h.append(&[
        sample(1),
        Metric {
            id: 2,
            ..sample(50)
        },
    ])?;
    h.append(&[sample(3)])?;
    let permit = Permit::new(
        Metric::rule(|m| m.id == 1),
        Guard::allow_unclassified().with(Privacy),
        (),
    );
    let table = h.table();
    let scoped = table.under(&permit);
    assert_eq!(
        scoped
            .group_by(|m| m.id)
            .select(|g| (g.key(), g.count(), g.value.sum()))
            .all()?,
        [(1, 2, 4)]
    );
    assert!(scoped.query(|m| m.label.is_none()).count().is_err());
    // Veils apply at presentation. Apply the permit to each actual stored value.
    let labels = scoped.select(|m| m.label).all()?;
    assert_eq!(labels.len(), 2);
    for value in labels {
        assert_eq!(
            permit.present(&Metric::schema().columns[2], &Scalar::Str(value.unwrap())),
            "masked"
        );
    }
    Ok(())
}

#[test]
fn schema_drift_fails_closed() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?.blocking();
    for ddl in [
        "_linqr_seq INTEGER PRIMARY KEY,id INTEGER NOT NULL,value INTEGER NOT NULL",
        "_linqr_seq INTEGER PRIMARY KEY,id TEXT NOT NULL,value INTEGER NOT NULL,label TEXT",
        "_linqr_seq INTEGER PRIMARY KEY,id INTEGER,value INTEGER NOT NULL,label TEXT",
        "_linqr_seq INTEGER PRIMARY KEY,id INTEGER NOT NULL,value INTEGER NOT NULL,label TEXT,extra TEXT",
        "_linqr_seq INTEGER PRIMARY KEY,id INTEGER NOT NULL,v INTEGER NOT NULL,label TEXT",
        "_linqr_seq INTEGER,id INTEGER PRIMARY KEY,value INTEGER NOT NULL,label TEXT",
        "_linqr_seq INTEGER PRIMARY KEY,id INTEGER NOT NULL UNIQUE,value INTEGER NOT NULL,label TEXT",
    ] {
        db.execute_batch(&format!("CREATE TABLE readings ({ddl})"))?;
        assert!(
            db.open_history_readonly::<Metric>("readings").is_err(),
            "{ddl}"
        );
        assert!(
            db.open_history::<Metric>("readings", MaxRows(2)).is_err(),
            "{ddl}"
        );
        db.execute_batch("DROP TABLE readings")?;
    }
    Ok(())
}
#[tokio::test]
async fn async_and_physical_read_only_reopen() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let file = temp.path().join("records.db");
    {
        let db = Sqlite::open(&file)?;
        let h = db.open_history::<Metric>("log data", Unbounded)?;
        h.append(&[sample(1), sample(2)])?;
        assert_eq!(h.table().sum(|m| m.value).await?, 3);
    }
    let conn =
        rusqlite::Connection::open_with_flags(file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let db = Sqlite::from_connection(conn)?.blocking();
    let h = db.open_history_readonly::<Metric>("log data")?;
    assert!(h.append(&[sample(3)]).is_err());
    assert_eq!(h.table().count()?, 2);
    assert!(db.open_history_readonly::<Metric>("missing").is_err());
    Ok(())
}
