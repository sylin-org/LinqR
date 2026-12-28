#![forbid(unsafe_code)]
use linqr::{
    guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit, Veil},
    ir::ColumnDef,
    prelude::*,
};
use linqr_sqlite::{
    HistoryRetention::*, HistorySchemaPolicy::AdditiveNullable, Sqlite, SqliteRefusal, relational,
};
use linqr_store::StorageError;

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

#[derive(Queryable, Debug, PartialEq)]
struct Reading {
    id: i64,
    value: i64,
}

#[relational(table = "readings")]
#[derive(Queryable, Debug, PartialEq)]
struct Extended {
    id: i64,
    value: i64,
    label: Option<String>,
    #[relational(column = "select")]
    rank: Option<i64>,
}

fn assert_history_refusal<T>(result: Result<T, StorageError>) {
    let Err(err) = result else {
        panic!("expected a history refusal");
    };
    assert!(matches!(err, StorageError::Unsupported(_)), "{err:?}");
    assert!(
        matches!(
            err.reason::<SqliteRefusal>(),
            Some(SqliteRefusal::History(_))
        ),
        "{err:?}"
    );
}

#[test]
fn evolution_preserves_rows_sequence_and_retention() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?.blocking();
    let name = "log \"data\"";
    let old = db.open_history_with_policy::<Reading>(name, Unbounded, AdditiveNullable)?;
    old.append(&[1, 2, 3].map(|value| Reading { id: 1, value }))?;
    assert_history_refusal(db.open_history::<Extended>(name, MaxRows(1)));
    assert_eq!(old.count()?, 3);

    let log = db.open_history_with_policy::<Extended>(name, MaxRows(2), AdditiveNullable)?;
    let prior = |value| Extended {
        id: 1,
        value,
        label: None,
        rank: None,
    };
    assert_eq!(log.latest_sequence()?, Some(3));
    assert_eq!(
        log.table().order_by(|m| m.value).all()?,
        [prior(2), prior(3)]
    );
    let new = Extended {
        label: Some("indoor".into()),
        rank: Some(7),
        ..prior(4)
    };
    log.append(std::slice::from_ref(&new))?;
    let reopened = db.open_history_with_policy::<Extended>(name, MaxRows(2), AdditiveNullable)?;
    assert_eq!(reopened.latest_sequence()?, Some(4));
    assert_eq!(
        db.open_history_readonly::<Extended>(name)?
            .table()
            .order_by(|m| m.value)
            .all()?,
        [prior(3), new]
    );
    assert_history_refusal(db.open_history_with_policy::<Reading>(
        name,
        Unbounded,
        AdditiveNullable,
    ));
    Ok(())
}

#[test]
fn failed_trim_rolls_back_all_added_columns() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?.blocking();
    let log = db.open_history::<Reading>("samples", Unbounded)?;
    log.append(&[1, 2].map(|value| Reading { id: 1, value }))?;
    db.execute_batch(
        "CREATE TRIGGER fail_trim BEFORE DELETE ON samples BEGIN SELECT RAISE(ABORT,'stop'); END;",
    )?;
    assert!(matches!(
        db.open_history_with_policy::<Extended>("samples", MaxRows(1), AdditiveNullable),
        Err(StorageError::Engine(_))
    ));
    let original = db.open_history_readonly::<Reading>("samples")?;
    assert_eq!(original.count()?, 2);
    assert_eq!(original.latest_sequence()?, Some(2));
    Ok(())
}

#[test]
fn required_column_after_nullable_addition_refuses_the_whole_upgrade() -> anyhow::Result<()> {
    #[derive(Queryable)]
    struct Required {
        id: i64,
        value: i64,
        label: Option<String>,
        rank: i64,
    }
    let db = Sqlite::in_memory()?.blocking();
    let rows = [1, 2].map(|value| Reading { id: 1, value });
    db.open_history::<Reading>("samples", Unbounded)?
        .append(&rows)?;
    assert_history_refusal(db.open_history_with_policy::<Required>(
        "samples",
        MaxRows(1),
        AdditiveNullable,
    ));
    assert_eq!(
        db.open_history_readonly::<Reading>("samples")?
            .table()
            .order_by(|r| r.value)
            .all()?,
        rows
    );
    Ok(())
}

#[test]
fn older_file_is_unchanged_by_readonly_opens() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let file = temp.path().join("older.db");
    {
        let db = Sqlite::open(&file)?;
        db.open_history::<Reading>("log", Unbounded)?
            .append(&[Reading { id: 1, value: 4 }])?;
    }
    let original = std::fs::read(&file)?;
    {
        let db = Sqlite::open(&file)?;
        assert_history_refusal(db.open_history_readonly::<Metric>("log"));
    }
    {
        let conn = rusqlite::Connection::open_with_flags(
            &file,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let db = Sqlite::from_connection(conn)?;
        assert_history_refusal(db.open_history_readonly::<Metric>("log"));
        assert_history_refusal(db.open_history_with_policy::<Metric>(
            "log",
            Unbounded,
            AdditiveNullable,
        ));
        assert_eq!(db.open_history_readonly::<Reading>("log")?.count()?, 1);
    }
    assert_eq!(std::fs::read(file)?, original);
    Ok(())
}

#[test]
fn schema_drift_fails_closed() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?.blocking();
    for ddl in [
        "_linqr_seq INTEGER PRIMARY KEY,id INTEGER NOT NULL",
        "_linqr_seq INTEGER PRIMARY KEY,value INTEGER NOT NULL,id INTEGER NOT NULL",
        "_linqr_seq INTEGER PRIMARY KEY,id INTEGER NOT NULL,value INTEGER NOT NULL,label TEXT NOT NULL",
        "_linqr_seq INTEGER PRIMARY KEY,id INTEGER NOT NULL UNIQUE,value INTEGER NOT NULL",
        "_linqr_seq INTEGER PRIMARY KEY DESC,id INTEGER NOT NULL,value INTEGER NOT NULL",
        "seq INTEGER PRIMARY KEY,id INTEGER NOT NULL,value INTEGER NOT NULL",
        "_linqr_seq INTEGER PRIMARY KEY,id INTEGER NOT NULL,value INTEGER NOT NULL,label TEXT GENERATED ALWAYS AS (value)",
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
        assert_history_refusal(db.open_history_with_policy::<Metric>(
            "readings",
            MaxRows(2),
            AdditiveNullable,
        ));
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

#[tokio::test]
async fn repeated_history_keys_keep_secondary_order_and_refuse_seek() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?;
    let history = db.open_history::<Metric>("samples", MaxRows(3))?;
    history.append(&[sample(2), sample(1)])?;
    let table = history.table();
    assert_eq!(
        table
            .order_by(|r| (r.id, r.value))
            .select(|r| r.value)
            .all()
            .await?,
        [1, 2]
    );
    assert!(
        matches!(table.order_by(|r| r.id).seek_after(None,1).await, Err(SeekError::Source(e)) if e.is_refusal())
    );
    Ok(())
}

#[test]
fn matching_sqlite_affinity_does_not_prove_compatibility() -> anyhow::Result<()> {
    #[derive(Queryable)]
    struct Flag {
        id: i64,
        value: bool,
    }
    #[derive(Queryable)]
    struct Narrow {
        id: i64,
        value: i32,
    }
    #[derive(Queryable)]
    struct ChangedKey {
        id: i64,
        #[linqr(key)]
        value: i64,
    }
    #[derive(Queryable)]
    struct WrongUpgrade {
        id: i64,
        value: bool,
        extra: Option<String>,
    }
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("readings.sqlite");
    {
        let db = Sqlite::open(&path)?.blocking();
        db.open_history::<Reading>("readings", Unbounded)?
            .append(&[Reading { id: 1, value: 1 }, Reading { id: 2, value: 0 }])?;
        db.create_table_named::<Reading>("live")?;
        db.insert_named("live", &[Reading { id: 1, value: 1 }])?;
    }
    let db = Sqlite::open(&path)?.blocking();
    assert_history_refusal(db.open_history_readonly::<Flag>("READINGS"));
    assert_history_refusal(db.open_history::<Narrow>("readings", MaxRows(1)));
    assert_history_refusal(db.open_history::<ChangedKey>("readings", Unbounded));
    assert_history_refusal(db.open_history_with_policy::<WrongUpgrade>(
        "readings",
        MaxRows(1),
        AdditiveNullable,
    ));
    assert_history_refusal(db.table_named::<Flag>("readings").count());
    let wrong = db.table_named::<Flag>("live");
    assert_history_refusal(wrong.all());
    assert_history_refusal(wrong.verify());
    assert_history_refusal(db.insert_named("live", &[Flag { id: 2, value: true }]));
    assert_history_refusal(db.replace_rows_named::<Flag>("live", &[]));
    assert_eq!(db.table_named::<Reading>("live").count()?, 1);
    let history = db.open_history_readonly::<Reading>("readings")?;
    assert_eq!(history.count()?, 2);
    assert_eq!(history.latest_sequence()?, Some(2));
    Ok(())
}

#[test]
fn enum_order_array_domains_and_renamed_paths_survive_reopen() -> anyhow::Result<()> {
    #[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
    enum Original {
        Pending,
        Done,
    }
    #[derive(Queryable, Clone, Copy, Debug, PartialEq, Eq)]
    enum Reversed {
        Done,
        Pending,
    }
    #[derive(Queryable)]
    struct Event {
        id: i64,
        state: Original,
        nums: Vec<i32>,
    }
    #[derive(Queryable)]
    struct Reordered {
        id: i64,
        state: Reversed,
        nums: Vec<i32>,
    }
    #[derive(Queryable)]
    struct Wider {
        id: i64,
        state: Original,
        nums: Vec<i64>,
    }
    #[relational(table = "events")]
    #[derive(Queryable)]
    struct Renamed {
        id: i64,
        #[relational(column = "state")]
        stage: Original,
        nums: Vec<i32>,
    }
    let db = Sqlite::in_memory()?.blocking();
    let h = db.open_history::<Event>("events", Unbounded)?;
    h.append(&[Event {
        id: 1,
        state: Original::Done,
        nums: vec![1],
    }])?;
    assert_history_refusal(db.open_history_readonly::<Reordered>("events"));
    assert_history_refusal(db.open_history_readonly::<Wider>("events"));
    assert_history_refusal(db.open_history_readonly::<Renamed>("events"));
    assert_eq!(h.count()?, 1);
    Ok(())
}

#[tokio::test]
async fn stale_handles_and_missing_descriptors_fail_closed() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?;
    let old = db.open_history::<Reading>("log", Unbounded)?;
    old.append(&[Reading { id: 1, value: 1 }])?;
    let old_table = old.table();
    let new = db.open_history_with_policy::<Extended>("log", Unbounded, AdditiveNullable)?;
    assert_history_refusal(old.append(&[Reading { id: 2, value: 2 }]));
    assert_history_refusal(old.count());
    assert_history_refusal(old_table.count().await);
    assert_history_refusal(old_table.all().await);
    assert_eq!(new.count()?, 1);
    db.execute_batch("DELETE FROM _linqr_schemas WHERE dataset='log'")?;
    assert_history_refusal(new.table().all().await);
    assert_history_refusal(db.open_history::<Extended>("log", Unbounded));
    db.execute_batch("CREATE TABLE legacy (_linqr_seq INTEGER PRIMARY KEY AUTOINCREMENT, id INTEGER NOT NULL,value INTEGER NOT NULL)")?;
    assert_history_refusal(db.open_history::<Reading>("legacy", Unbounded));
    assert_history_refusal(db.open_history_readonly::<Reading>("legacy"));
    Ok(())
}
