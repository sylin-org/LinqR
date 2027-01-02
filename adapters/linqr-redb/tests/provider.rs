//! Embedded `redb` key-value provider certification, key-pushdown, persistence, and `locally` tests.

#[path = "../../../storage/linqr-conformance/tests/support/matrix.rs"]
mod matrix;

use linqr::prelude::*;
use linqr_conformance::*;
use linqr_parquet::Parquet;
use linqr_redb::*;
use linqr_sqlite::Sqlite;
use linqr_store::{PhysicalRequest, Scalar, StorageError, SyncDriver};
use std::collections::HashSet;
use std::sync::Mutex;

struct RedbTarget {
    db: RedbDb,
    created: Mutex<HashSet<String>>,
}

impl RedbTarget {
    fn new() -> Self {
        Self {
            db: Redb::in_memory().expect("in-memory redb"),
            created: Mutex::new(HashSet::new()),
        }
    }
}

impl StoreFixture for RedbTarget {
    const NAME: &'static str = "linqr-redb";

    fn seed<T: TckEntity>(
        &self,
        slot: usize,
        seed: &[T],
    ) -> Result<
        linqr_store::Dataset<
            '_,
            impl SyncDriver<Explanation = Result<linqr_store::ExecutionPlan, StorageError>>,
            T,
        >,
        StorageError,
    > {
        let name = format!("tck_{}_{slot}", bucket_name(T::schema()));
        self.db.replace_named(&name, seed)?;
        self.created.lock().unwrap().insert(name.clone());
        Ok(self.db.dataset_named(name))
    }
}

#[test]
fn redb_certifies_all_conformance_capabilities_and_catches_every_mutant() {
    let target = RedbTarget::new();
    let report = certify(&target).expect("linqr-redb certification must pass");
    matrix::check(&report);
    let unsupported: Vec<_> = report
        .outcomes
        .iter()
        .filter(|o| matches!(o, TckOutcome::Unsupported(_)))
        .collect();
    assert!(
        unsupported.is_empty(),
        "expected full capability coverage on linqr-redb, got unsupported: {unsupported:?}",
    );
    let created = target.created.lock().unwrap().len();
    assert!(
        created <= 16,
        "expected bucket fixture reuse, created {created} distinct buckets"
    );
}

#[test]
fn a_count_never_opens_a_value_and_only_reached_cells_are_decoded() {
    #[derive(Queryable)]
    struct Event {
        id: u64,
        body: String,
        data: Vec<u8>,
        level: i64,
        tail: Option<String>,
    }

    let fixture = |value: &[u8]| {
        let db = redb::Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .unwrap();
        let txn = db.begin_write().unwrap();
        let def: redb::TableDefinition<'_, &[u8], &[u8]> = redb::TableDefinition::new("events");
        txn.open_table(def)
            .unwrap()
            .insert(&[1u8][..], value)
            .unwrap();
        txn.commit().unwrap();
        let db = Redb::from_database(db);
        assert!(
            db.table_named::<Event>("events")
                .count()
                .unwrap_err()
                .is_refusal()
        );
        db.assert_schema::<Event>("events").unwrap();
        db
    };
    assert_eq!(
        fixture(&[]).table_named::<Event>("events").count().unwrap(),
        1
    );

    let mut bytes = codec::encode_entity(&Event {
        id: 1,
        body: "marker".into(),
        data: vec![42; 65536],
        level: 7,
        tail: None,
    })
    .unwrap();
    // Keep the length valid, but make conversion to a string fail.
    let pos = bytes.windows(6).position(|w| w == b"marker").unwrap();
    bytes[pos] = 0xff;
    let db = fixture(&bytes);
    let events = db.table_named::<Event>("events");
    assert_eq!(
        events.select(|e| (e.level, e.id, e.level)).all().unwrap(),
        [(7, 1, 7)]
    );
    // The invalid string is statically demanded in both queries.
    assert!(
        events
            .query(|e| e.level < 0)
            .select(|e| e.body)
            .all()
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        events.query(|e| e.level > 0).select(|e| e.body).all(),
        Err(StorageError::Engine(_))
    ));

    // Traversing the damaged frame is necessary to reach level, but not id.
    bytes.truncate(pos + 1);
    let db = fixture(&bytes);
    let events = db.table_named::<Event>("events");
    assert!(events.select(|e| e.level).all().is_err());
    assert_eq!(events.select(|e| e.id).all().unwrap(), [1]);
}

#[test]
fn btree_point_get_multi_point_and_composite_key_range_avoid_full_scans() {
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Entry {
        #[linqr(key)]
        tenant: u64,
        #[linqr(key)]
        seq: i64,
        label: String,
    }

    let db = Redb::in_memory().unwrap();
    let mut seed = Vec::new();
    for tenant in 1..=5u64 {
        for seq in -5..15i64 {
            seed.push(Entry {
                tenant,
                seq,
                label: format!("t{tenant}-s{seq}"),
            });
        }
    }
    db.insert(&seed).unwrap();
    let tbl = db.table::<Entry>();

    // 1. Exact composite PointGet reads exactly 1 entry out of 100!
    db.reset_scan_stats();
    let one: Vec<String> = tbl
        .query(|e| e.tenant == 3 && e.seq == -2)
        .select(|e| e.label)
        .all()
        .unwrap();
    assert_eq!(one, vec!["t3-s-2"]);
    let st = db.scan_stats();
    assert_eq!(st.point_lookups, 1);
    assert_eq!(st.entries_read, 1);
    assert_eq!(st.full_scans, 0);

    // 2. Composite prefix + signed range scan (`tenant == 3 && seq >= -1 && seq < 2`) reads only 3 entries!
    db.reset_scan_stats();
    let range: Vec<i64> = tbl
        .query(|e| e.tenant == 3 && e.seq >= -1 && e.seq < 2)
        .order_by(|e| e.seq)
        .select(|e| e.seq)
        .all()
        .unwrap();
    assert_eq!(range, vec![-1, 0, 1]);
    let st = db.scan_stats();
    assert_eq!(st.range_scans, 1);
    assert_eq!(st.entries_read, 3);
    assert_eq!(st.full_scans, 0);

    // 3. MultiPointGet (`tenant == 4 && seq.is_in([-5, 0, 10])`) does 3 point lookups!
    db.reset_scan_stats();
    let targets = [-5i64, 0, 10];
    let multi: Vec<i64> = tbl
        .query(q!(|e| e.tenant == 4 && e.seq.is_in(targets.as_slice())))
        .order_by(|e| e.seq)
        .select(|e| e.seq)
        .all()
        .unwrap();
    assert_eq!(multi, vec![-5, 0, 10]);
    let st = db.scan_stats();
    assert_eq!(st.point_lookups, 3);
    assert_eq!(st.entries_read, 3);
    assert_eq!(st.full_scans, 0);

    db.reset_scan_stats();
    assert!(tbl.query(|e| e.seq == -3).exists().unwrap());
    assert_eq!(db.scan_stats().entries_read, 3);

    db.reset_scan_stats();
    assert!(
        tbl.query(q!(|e| e.tenant == 4 && e.seq.is_in(targets.as_slice())))
            .exists()
            .unwrap()
    );
    assert_eq!(db.scan_stats().point_lookups, 1);

    db.reset_scan_stats();
    let total = tbl
        .query(|e| e.tenant == 3)
        .skip(2)
        .take(3)
        .sum(|e| e.seq)
        .unwrap();
    assert_eq!(total, -6);
    assert_eq!(db.scan_stats().entries_read, 5);

    db.reset_scan_stats();
    assert_eq!(tbl.take(0).count().unwrap(), 0);
    assert_eq!(db.scan_stats().entries_read, 0);

    db.reset_scan_stats();
    assert!(!tbl.take(1).query(|e| e.seq > 0).exists().unwrap());
    assert_eq!(db.scan_stats().entries_read, 1);

    db.reset_scan_stats();
    let mut cursor = tbl.query(|e| e.seq >= -5).select(|e| e.seq).stream();
    assert_eq!(cursor.next().unwrap(), Some(-5));
    assert_eq!(cursor.total(), None);
    drop(cursor);
    assert_eq!(db.scan_stats().entries_read, 1);

    db.reset_scan_stats();
    let mut exact = tbl.take(3).select(|e| e.seq).with_total().stream();
    assert_eq!(exact.next().unwrap(), Some(-5));
    assert_eq!(exact.total(), Some(3));
    assert_eq!(db.scan_stats().entries_read, 3);

    db.reset_scan_stats();
    let top = tbl
        .order_by(|e| e.seq.desc())
        .take(1)
        .select(|e| e.seq)
        .all()
        .unwrap();
    assert_eq!(top, vec![14]);
    assert_eq!(db.scan_stats().entries_read, 100);

    db.reset_scan_stats();
    assert!(matches!(
        tbl.select(|e| 1 / (e.seq + 5)).all(),
        Err(StorageError::Eval(linqr::ir::EvalError::DivisionByZero))
    ));
    assert_eq!(db.scan_stats().entries_read, 1);

    // 4. Explain reports index access without leaking column names or literals.
    let plan = tbl
        .query(|e| e.tenant == 3 && e.seq == 1)
        .explain()
        .unwrap();
    assert_eq!(plan.engine, "redb");
    assert!(plan.uses_index());
    assert!(!plan.scans_table());

    let sealed = tbl.scoped(|e| e.tenant == 4);
    let access = sealed.query(|e| e.seq == 10).explain().unwrap();
    assert!(!access.to_string().contains("tenant"));
    assert_eq!(access.steps[0].operation, "KV_POINT_GET");

    // The same cached membership shape resolves differently at each binding.
    for (targets, step, reads) in [
        (vec![-5i64], "KV_POINT_GET", 1),
        (vec![-5, 0, 10], "KV_MULTI_POINT_GET", 3),
    ] {
        db.reset_scan_stats();
        let query = Entry::plan().query(|e| e.tenant == 4 && e.seq.is_in(&targets));
        let explanation = query.on(&tbl).explain().unwrap();
        assert_eq!(explanation.steps[0].operation, step);
        assert_eq!(db.scan_stats().point_lookups, 0);
        assert_eq!(query.on(&tbl).count().unwrap(), reads);
        assert_eq!(db.scan_stats().point_lookups, reads as u64);
    }
}

#[test]
fn key_pushdown_never_suppresses_fallible_arithmetic_errors() {
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct DivRow {
        id: i64,
        num: i64,
        den: i64,
    }

    let db = Redb::in_memory().unwrap();
    db.insert(&[
        DivRow {
            id: 1,
            num: 10,
            den: 0,
        },
        DivRow {
            id: 2,
            num: 20,
            den: 2,
        },
    ])
    .unwrap();
    let tbl = db.table::<DivRow>();

    // Fallible expression first -> MUST fall back to FullScan and trigger DivisionByZero.
    let err = tbl
        .query(|r| (r.num / r.den) > 5 && r.id == 2)
        .all()
        .unwrap_err();
    assert!(matches!(
        err,
        StorageError::Eval(linqr::ir::EvalError::DivisionByZero)
    ));

    // Key predicate first -> PointGet reads only id=2 and skips row 1 safely!
    db.reset_scan_stats();
    let ok: Vec<i64> = tbl
        .query(|r| r.id == 2 && (r.num / r.den) > 5)
        .select(|r| r.id)
        .all()
        .unwrap();
    assert_eq!(ok, vec![2]);
    let st = db.scan_stats();
    assert_eq!(st.point_lookups, 1);
    assert_eq!(st.entries_read, 1);
}

#[test]
fn single_file_persistence_and_three_way_redb_parquet_sqlite_seam_join() {
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Account {
        id: u64,
        tenant: u64,
        handle: String,
    }

    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Flag {
        id: u64,
        account_id: u64,
        enabled: bool,
    }

    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Event {
        id: u64,
        tenant: u64,
        account_id: u64,
        ms: i64,
    }

    // 1. Single-file redb persistence across reopen.
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("state.redb");
    {
        let writer = Redb::open(&db_path).unwrap();
        writer
            .insert(&[
                Account {
                    id: 1,
                    tenant: 7,
                    handle: "ada".into(),
                },
                Account {
                    id: 2,
                    tenant: 7,
                    handle: "grace".into(),
                },
                Account {
                    id: 3,
                    tenant: 9,
                    handle: "other".into(),
                },
            ])
            .unwrap();
    }
    let redb = Redb::open(&db_path).unwrap();

    // 2. Feature flags in SQLite.
    let sqlite = Sqlite::in_memory().unwrap();
    let flags = sqlite.blocking().create_table::<Flag>().unwrap();
    sqlite
        .insert(&[
            Flag {
                id: 10,
                account_id: 1,
                enabled: true,
            },
            Flag {
                id: 11,
                account_id: 2,
                enabled: false,
            },
            Flag {
                id: 12,
                account_id: 3,
                enabled: true,
            },
        ])
        .unwrap();

    // 3. Analytical events in Parquet.
    let pq = Parquet::with_row_group_size(2);
    pq.insert(&[
        Event {
            id: 100,
            tenant: 7,
            account_id: 1,
            ms: 12,
        },
        Event {
            id: 101,
            tenant: 7,
            account_id: 2,
            ms: 99,
        },
        Event {
            id: 102,
            tenant: 9,
            account_id: 3,
            ms: 5,
        },
    ])
    .unwrap();

    let scoped_accounts = redb.table::<Account>().scoped(|a| a.tenant == 7);
    let enabled_flags = flags.scoped(|f| f.enabled);
    let scoped_events = pq.dataset::<Event>().scoped(|e| e.tenant == 7);

    // Three-way federated join across KV (redb) + Relational (SQLite) + Columnar (Parquet)!
    let (scoped_accounts, enabled_flags, scoped_events) =
        locally((&scoped_accounts, &enabled_flags, &scoped_events), 100);
    let rows: Vec<(String, i64)> = scoped_accounts
        .join(enabled_flags.on(|a, f| a.id == f.account_id))
        .join(scoped_events.on(|a, _f, e| a.id == e.account_id))
        .select(|a, _f, e| (a.handle, e.ms))
        .order_by(|r| r.1)
        .all()
        .unwrap();
    assert_eq!(rows, vec![("ada".into(), 12)]);
}

#[test]
fn text_and_bytes_borrow_the_guard_across_repeated_reads() {
    use linqr_store::{FieldValue, InputDriver, InputRow};
    use std::borrow::Cow;
    #[derive(Queryable)]
    struct Doc {
        #[linqr(key)]
        id: u64,
        text: String,
        bytes: Vec<u8>,
    }
    let db = Redb::in_memory().unwrap();
    db.replace_named(
        "docs",
        &[Doc {
            id: 1,
            text: "hello".into(),
            bytes: vec![0, 65],
        }],
    )
    .unwrap();
    let (template, params) =
        linqr_store::lower_to_physical(None, Doc::plan().all().plan(), linqr::Fetch::All).unwrap();
    let mut request = PhysicalRequest {
        template,
        params,
        relations: &["docs".into()],
        exact_output_total: false,
    };
    let mut inputs = db.driver().inputs(&mut request).unwrap();
    let row = inputs[0].next().unwrap().unwrap();
    drop(inputs);
    let FieldValue::Bytes(Cow::Borrowed(b)) = row.read(Doc::F_BYTES).unwrap() else {
        panic!()
    };
    let FieldValue::Text(Cow::Borrowed(t)) = row.read(Doc::F_TEXT).unwrap() else {
        panic!()
    };
    assert_eq!(t, "hello");
    let FieldValue::Bytes(Cow::Borrowed(again)) = row.read(Doc::F_BYTES).unwrap() else {
        panic!()
    };
    assert!(std::ptr::eq(b, again));
    let owned = row.read(Doc::F_BYTES).unwrap().into_owned();
    drop(row);
    assert_eq!(owned, Scalar::Bytes(vec![0, 65]));
}

#[test]
fn reopening_a_keyless_bucket_appends_to_existing_rows() {
    #[derive(Queryable, Debug, PartialEq)]
    struct Visit {
        n: u64,
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("visits.redb");
    let rows: Vec<_> = (0..5).map(|n| Visit { n }).collect();
    Redb::open(&path).unwrap().insert(&rows[..3]).unwrap();
    let db = Redb::open(&path).unwrap();
    db.insert(&rows[3..]).unwrap();
    assert_eq!(db.table::<Visit>().all().unwrap(), rows);
}

#[test]
fn logical_schema_is_checked_before_key_lookup_or_replacement() {
    #[derive(Queryable)]
    struct Original {
        id: i64,
        value: i64,
    }
    #[derive(Queryable)]
    struct Narrow {
        id: i64,
        value: i32,
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("logical.redb");
    Redb::open(&path)
        .unwrap()
        .insert_named("data", &[Original { id: 1, value: 1 }])
        .unwrap();
    let db = Redb::open(&path).unwrap();
    assert!(
        db.table_named::<Narrow>("data")
            .query(|r| r.id == 2)
            .count()
            .unwrap_err()
            .is_refusal()
    );
    for name in ["data", "_linqr_schemas"] {
        let bucket = db.table_named::<Narrow>(name);
        assert!(
            bucket
                .query(|r| r.id == 2)
                .explain()
                .unwrap_err()
                .is_refusal()
        );
        assert!(bucket.count().unwrap_err().is_refusal());
    }
    db.table_named::<Narrow>("missing")
        .query(|r| r.id == 2)
        .explain()
        .unwrap();
    assert!(db.assert_schema::<Narrow>("data").unwrap_err().is_refusal());
    assert!(
        db.replace_named::<Narrow>("data", &[])
            .unwrap_err()
            .is_refusal()
    );
    assert!(
        db.insert_named("data", &[Narrow { id: 2, value: 2 }])
            .unwrap_err()
            .is_refusal()
    );
    assert_eq!(db.table_named::<Original>("data").count().unwrap(), 1);
    db.clear_named("data").unwrap();
    db.insert_named("data", &[Narrow { id: 1, value: 1 }])
        .unwrap();
    assert!(db.table_named::<Original>("data").count().is_err());
}
