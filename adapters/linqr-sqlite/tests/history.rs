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
    assert_eq!(
        h.table().order_by(|s| s.value).all()?,
        [sample(8), sample(9), sample(10)]
    );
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

#[tokio::test]
async fn history_pages_complete_groups_with_ties_nulls_and_hidden_keys() -> anyhow::Result<()> {
    use linqr::guard::GuardedError;

    let db = Sqlite::in_memory()?;
    let history = db.open_history::<Metric>("readings", Unbounded)?;
    let reading = |id, label: Option<&str>, value| Metric {
        id,
        value,
        label: label.map(str::to_owned),
    };
    history.append(&[
        reading(2, Some("b"), 6),
        reading(1, None, 1),
        reading(1, Some("a"), 4),
        reading(2, None, 5),
        reading(1, None, 2),
        reading(2, Some("a"), 3),
        reading(1, Some("a"), 7),
        reading(3, None, 99),
    ])?;
    let table = history.table();
    let report = Metric::plan()
        .group_by(|m| (m.id, m.label))
        .select(|g| (g.key(), g.count(), g.value.sum()));
    let ordered = report.clone().order_by(|r| (r.1.desc(), r.0.0, r.0.1));
    let sums = ordered.clone().select(|r| r.2);
    let scoped = table.scoped(|m| m.id <= 2);
    let permit = Permit::from(Metric::rule(|m| m.id <= 2));
    let restricted = table.under(&permit);
    // The scope excludes the eighth row before transfer. Opaque labels force
    // grouping and pagination into the same local evaluator as other inputs.
    let local = scoped.locally(7).opaque(&[Metric::F_LABEL]);
    let small = scoped.locally(6).opaque(&[Metric::F_LABEL]);
    assert!(matches!(
        sums.on(&small).seek_after(None, 1).await,
        Err(SeekError::Source(e)) if e.reason::<linqr_store::CandidateLimit>().is_some()
    ));
    let expected = [3, 11, 5, 3, 6];
    assert_eq!(sums.on(&scoped).all().await?, expected);
    for size in [1, 2, 3, 5, 6] {
        let mut cursor = None;
        for (index, chunk) in expected.chunks(size).enumerate() {
            let question = sums.seek_after(cursor.as_ref(), size);
            let page = scoped.ask(&question).await?;
            assert_eq!(restricted.ask(&question).await?, page);
            assert_eq!(local.ask(&question).await?, page);
            assert_eq!(page.items, chunk);
            let more = (index + 1) * size < expected.len();
            assert_eq!(page.has_more, more);
            assert_eq!(page.next_cursor.is_some(), more);
            cursor = page.next_cursor;
        }
    }

    // A scope does not make a partial group key unique. Hiding a key in
    // the answer does not make its value safe to include in a cursor.
    let partial = report.order_by(|r| (r.1.desc(), r.0.0));
    assert!(matches!(
        partial.on(&scoped).seek_after(None, 1).await,
        Err(SeekError::RequiresUniqueSortKey)
    ));
    let hidden = Permit::new(
        Metric::rule(|m| m.id <= 2),
        Guard::allow_unclassified().with(Privacy),
        (),
    );
    assert!(matches!(
        table.under(&hidden).ask(&sums.seek_after(None, 1)).await,
        Err(GuardedError::Denied(_))
    ));

    // The result projection can change after preparing a window. An earlier
    // entity seek still requires a unique source key even if a group follows.
    let window = Metric::plan()
        .order_by(|m| m.value)
        .prepare_seek(None, 2)?
        .into_windowed_plan();
    let grouped = window.group_by(|m| m.id).select(|g| g.key());
    assert!(matches!(grouped.on(&table).all().await, Err(e) if e.is_refusal()));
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
    assert_history_refusal(old.append(&[]));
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

#[test]
fn history_evolution_respects_optional_parent_boundaries() -> anyhow::Result<()> {
    #[derive(Queryable, Debug, PartialEq)]
    struct Child {
        a: i64,
    }
    #[derive(Queryable, Debug, PartialEq)]
    struct Parent {
        id: i64,
        child: Option<Child>,
    }
    #[derive(Queryable)]
    struct RequiredChild {
        a: i64,
        b: i64,
    }
    #[derive(Queryable)]
    struct RequiredParent {
        id: i64,
        child: Option<RequiredChild>,
    }
    #[derive(Queryable, Debug, PartialEq)]
    struct ExtendedChild {
        a: i64,
        b: Option<i64>,
    }
    #[derive(Queryable, Debug, PartialEq)]
    struct ExtendedParent {
        id: i64,
        child: Option<ExtendedChild>,
    }

    let db = Sqlite::in_memory()?.blocking();
    let original = [
        Parent {
            id: 1,
            child: Some(Child { a: 7 }),
        },
        Parent { id: 2, child: None },
    ];
    db.open_history::<Parent>("parents", Unbounded)?
        .append(&original)?;
    assert_history_refusal(db.open_history_with_policy::<RequiredParent>(
        "parents",
        MaxRows(1),
        AdditiveNullable,
    ));
    // A strict reopen checks both the physical columns and the original descriptor.
    let old = db.open_history_readonly::<Parent>("parents")?;
    assert_eq!(old.table().order_by(|r| r.id).all()?, original);
    assert_eq!(old.latest_sequence()?, Some(2));

    let log =
        db.open_history_with_policy::<ExtendedParent>("parents", Unbounded, AdditiveNullable)?;
    let new = ExtendedParent {
        id: 3,
        child: Some(ExtendedChild { a: 8, b: Some(9) }),
    };
    log.append(std::slice::from_ref(&new))?;
    assert_eq!(
        log.table().order_by(|r| r.id).all()?,
        [
            ExtendedParent {
                id: 1,
                child: Some(ExtendedChild { a: 7, b: None })
            },
            ExtendedParent { id: 2, child: None },
            new,
        ]
    );
    Ok(())
}

#[test]
fn history_can_add_a_whole_optional_object() -> anyhow::Result<()> {
    #[derive(Queryable, Debug, PartialEq)]
    struct WithChild {
        id: i64,
        value: i64,
        child: Option<Reading>,
    }

    let db = Sqlite::in_memory()?.blocking();
    db.open_history::<Reading>("log", Unbounded)?
        .append(&[Reading { id: 1, value: 5 }])?;
    let log = db.open_history_with_policy::<WithChild>("log", Unbounded, AdditiveNullable)?;
    let new = WithChild {
        id: 2,
        value: 6,
        child: Some(Reading { id: 3, value: 7 }),
    };
    log.append(std::slice::from_ref(&new))?;
    assert_eq!(
        log.table().order_by(|r| r.id).all()?,
        [
            WithChild {
                id: 1,
                value: 5,
                child: None
            },
            new,
        ]
    );
    Ok(())
}

#[test]
fn live_mutators_cannot_bypass_history_retention() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?.blocking();
    let name = linqr_store::sql::table_name(Metric::schema());
    let log = db.open_history::<Metric>(&name, MaxRows(2))?;
    log.append(&[sample(1), sample(2)])?;
    assert_history_refusal(db.insert(&[sample(3)]));
    assert_history_refusal(db.insert_named(&name, &[sample(3)]));
    assert_history_refusal(db.replace_rows(&[sample(3)]));
    assert_history_refusal(db.replace_rows_named(&name, &[sample(3)]));
    assert_history_refusal(db.clear_table::<Metric>());
    assert_history_refusal(db.clear_table_named(&name.to_ascii_uppercase()));
    let table = log.table();
    table.verify()?;
    assert_eq!(table.order_by(|r| r.value).all()?, [sample(1), sample(2)]);
    log.append(&[sample(3)])?;
    assert_eq!(log.latest_sequence()?, Some(3));
    assert_eq!(table.order_by(|r| r.value).all()?, [sample(2), sample(3)]);
    Ok(())
}

#[test]
fn empty_writes_validate_bindings_without_trimming() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?.blocking();
    let live = db.create_table_named::<Reading>("live")?;
    db.insert_named::<Reading>("live", &[])?;
    assert_history_refusal(db.insert_named::<Extended>("live", &[]));
    assert_eq!(live.count()?, 0);
    let capped = db.open_history::<Reading>("log", MaxRows(1))?;
    db.open_history::<Reading>("log", Unbounded)?
        .append(&[1, 2].map(|value| Reading { id: 1, value }))?;
    assert_history_refusal(db.insert_named::<Reading>("log", &[]));
    assert_eq!(capped.append(&[])?, 0);
    assert_eq!(capped.count()?, 2);
    Ok(())
}

#[tokio::test]
async fn explain_checks_live_and_history_bindings() -> anyhow::Result<()> {
    #[derive(Queryable)]
    struct Narrow {
        id: i64,
        value: i32,
    }
    let db = Sqlite::in_memory()?;
    let sync = db.blocking();
    db.create_table_named::<Reading>("live")?;
    let history = db.open_history::<Reading>("log", Unbounded)?;
    history.table().query(|r| r.id == 1).explain().await?;
    for name in ["live", "log"] {
        sync.table_named::<Reading>(name)
            .query(|r| r.id == 1)
            .explain()?;
        assert_history_refusal(
            sync.table_named::<Narrow>(name)
                .query(|r| r.id == 1)
                .explain(),
        );
        assert_history_refusal(
            db.table_named::<Narrow>(name)
                .query(|r| r.id == 1)
                .explain()
                .await,
        );
    }
    Ok(())
}

#[test]
fn catalog_name_is_reserved_before_and_after_creation() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?.blocking();
    for name in ["_linqr_schemas", "_LinqR_Schemas"] {
        assert_history_refusal(db.create_table_named::<Reading>(name));
    }
    db.create_table_named::<Reading>("live")?;
    for name in ["_linqr_schemas", "_LinqR_Schemas"] {
        assert_history_refusal(db.create_table_named::<Reading>(name));
    }
    Ok(())
}

#[test]
fn only_table_ddl_can_mark_a_caller_owned_table_as_managed() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?.blocking();
    db.execute_batch(
        "CREATE TABLE legacy (id INTEGER, value INTEGER);
         CREATE TRIGGER legacy AFTER INSERT ON legacy BEGIN
             SELECT 'CONSTRAINT _linqr_managed_v1 CHECK(1)';
         END;",
    )?;
    let table = db.table_named::<Reading>("legacy");
    db.insert_named("legacy", &[Reading { id: 1, value: 2 }])?;
    assert_eq!(table.count()?, 1);
    db.replace_rows_named("legacy", &[Reading { id: 2, value: 3 }])?;
    assert_eq!(table.all()?, [Reading { id: 2, value: 3 }]);
    db.clear_table_named("legacy")?;
    assert_eq!(table.count()?, 0);
    Ok(())
}

#[tokio::test]
async fn history_bindings_preserve_order_across_names_and_cached_plans() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("history.db");
    let db = Sqlite::open(&path)?;
    let live = db.create_table_named::<Metric>("current")?;
    db.insert_named("current", &[sample(2), Metric { id: 2, ..sample(1) }])?;
    let log = db.open_history::<Metric>("metrics", Unbounded)?;
    log.append(&[sample(2), sample(1)])?;
    let first = Metric::plan()
        .order_by(|r| (r.id, r.value))
        .take(1)
        .select(|r| r.value)
        .all();
    assert_eq!(live.ask(&first).await?, [2]);
    for table in [
        log.table(),
        db.table::<Metric>(),
        db.table_named::<Metric>("METRICS"),
        db.table_named::<Metric>("current").with_name("metrics"),
    ] {
        table.verify().await?;
        assert_eq!(table.ask(&first).await?, [1]);
        assert_eq!(
            table.order_by(|r| r.value).order_by(|r| r.id).all().await?,
            [sample(1), sample(2)]
        );
    }
    let reopened = Sqlite::open(&path)?.blocking();
    let named = reopened.table_named::<Metric>("metrics");
    assert_eq!(named.ask(&first)?, [1]);
    let current = reopened.table_named::<Metric>("current");
    assert_eq!(
        named
            .order_by(|r| (r.id, r.value))
            .take(1)
            .join(current.on(|a, b| a.id == b.id))
            .select(|a, _| a.value)
            .all()?,
        [1]
    );
    Ok(())
}

#[tokio::test]
async fn history_bindings_refuse_first_and_continuation_pages() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?;
    let live = db.create_table_named::<Metric>("current")?;
    db.insert_named("current", &[sample(2), Metric { id: 2, ..sample(1) }])?;
    let log = db.open_history::<Metric>("metrics", Unbounded)?;
    log.append(&[sample(2), sample(1)])?;
    let page = live.order_by(|r| r.id).seek_after(None, 1).await?;
    let cursor = page.next_cursor.as_ref().unwrap();
    let window = Metric::plan()
        .order_by(|r| r.id)
        .prepare_seek(None, 1)?
        .into_windowed_plan();
    let named = db.table::<Metric>();
    assert!(named.ask(&window.count()).await.unwrap_err().is_refusal());
    assert!(
        named
            .explain(&window.count())
            .await
            .unwrap_err()
            .is_refusal()
    );
    assert_eq!(live.ask(&window.count()).await?, 1);
    let joined = window
        .on(&named)
        .join(live.on(|a, b| a.id == b.id))
        .select(|a, _| a.value);
    assert!(joined.all().await.unwrap_err().is_refusal());
    let allowed = window
        .on(&live)
        .join(named.on(|a, b| a.id == b.id))
        .select(|_, b| b.value);
    assert_eq!(allowed.all().await?.len(), 2);
    for after in [None, Some(cursor)] {
        for table in [
            log.table(),
            db.table::<Metric>(),
            db.table_named::<Metric>("current").with_name("METRICS"),
        ] {
            assert!(
                matches!(table.order_by(|r| r.id).seek_after(after, 1).await,
                Err(SeekError::Source(e)) if e.is_refusal())
            );
        }
        let blocking = db.blocking();
        let named = blocking.table_named::<Metric>("metrics");
        assert!(matches!(named.order_by(|r| r.id).seek_after(after, 1),
            Err(SeekError::Source(e)) if e.is_refusal()));
    }
    assert!(
        live.order_by(|r| r.id)
            .seek_after(Some(cursor), 1)
            .await?
            .next_cursor
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn warm_reads_recheck_the_stored_descriptor_and_binding_kind() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?;
    let live = db.create_table_named::<Metric>("current")?;
    let log = db.open_history::<Metric>("samples", Unbounded)?;
    let history = db.table_named::<Metric>("samples");
    db.insert_named("current", &[sample(1)])?;
    log.append(&[sample(2), sample(1)])?;
    let count = Metric::plan().count();
    for _ in 0..2 {
        assert_eq!(live.ask(&count).await?, 1);
        assert_eq!(history.ask(&count).await?, 2);
    }
    // The same entity has a different descriptor in a live table.
    db.execute_batch(
        "UPDATE _linqr_schemas SET descriptor =
        (SELECT descriptor FROM _linqr_schemas WHERE dataset='current')
        WHERE dataset='samples'",
    )?;
    assert_history_refusal(history.ask(&count).await);
    assert_history_refusal(history.verify().await);
    assert_eq!(live.ask(&count).await?, 1);
    db.execute_batch("UPDATE _linqr_schemas SET history=1 WHERE dataset='current'")?;
    assert_history_refusal(live.ask(&count).await);
    Ok(())
}

#[test]
fn replacement_rolls_back_delete_and_partial_insert_before_publication() -> anyhow::Result<()> {
    let db = Sqlite::in_memory()?.blocking();
    db.create_table_named::<Metric>("samples")?;
    db.replace_rows_named("samples", &[sample(7)])?;
    db.execute_batch(
        "CREATE TRIGGER reject_last BEFORE INSERT ON samples WHEN NEW.value = 2
        BEGIN SELECT RAISE(ABORT,'stop'); END;",
    )?;
    let mut last = sample(2);
    last.id = 2;
    assert!(matches!(
        db.replace_rows_named("samples", &[sample(1), last]),
        Err(StorageError::Engine(_))
    ));
    assert_eq!(db.dataset_named::<Metric>("samples").all()?, [sample(7)]);
    Ok(())
}
