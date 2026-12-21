//! Embedded `redb` key-value provider certification, key-pushdown, persistence, and `.seam()` tests.

use linqr::prelude::*;
use linqr_conformance::*;
use linqr_parquet::Parquet;
use linqr_redb::*;
use linqr_sqlite::Sqlite;
use linqr_store::{decode_rows, PhysicalRequest, PhysicalTemplate, Scalar, StorageError, SyncDriver};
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

    fn prepare_slot<T: TckEntity>(&self, slot: usize, seed: &[T]) -> Result<String, StorageError> {
        let name = format!("tck_{}_{slot}", bucket_name(T::schema()));
        self.db.replace_named(&name, seed)?;
        self.created.lock().unwrap().insert(name.clone());
        Ok(name)
    }
}

impl ConformanceTarget for RedbTarget {
    const NAME: &'static str = "linqr-redb";

    fn execute_rows<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<T>, StorageError> {
        let bucket = self.prepare_slot(0, seed)?;
        let relations = [bucket];
        let raw = self.db.driver().query_rows_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &relations,
            exact_output_total: false,
        })?;
        decode_rows(raw)
    }

    fn execute_count<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<usize, StorageError> {
        let bucket = self.prepare_slot(0, seed)?;
        let relations = [bucket];
        self.db.driver().query_count_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &relations,
            exact_output_total: false,
        })
    }

    fn execute_exists<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<bool, StorageError> {
        let bucket = self.prepare_slot(0, seed)?;
        let relations = [bucket];
        self.db.driver().query_exists_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &relations,
            exact_output_total: false,
        })
    }

    fn execute_aggregate<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Scalar>, StorageError> {
        let bucket = self.prepare_slot(0, seed)?;
        let relations = [bucket];
        let mut rows = self.db.driver().query_rows_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &relations,
            exact_output_total: false,
        })?;
        rows.pop()
            .ok_or_else(|| StorageError::engine("empty redb aggregate row"))
    }

    fn execute_projected<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let bucket = self.prepare_slot(0, seed)?;
        let relations = [bucket];
        self.db.driver().query_rows_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &relations,
            exact_output_total: false,
        })
    }

    fn execute_multi_projected<L: TckEntity, R: TckEntity>(
        &self,
        left_seed: &[L],
        right_seed: &[R],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let left = self.prepare_slot(0, left_seed)?;
        let right = self.prepare_slot(1, right_seed)?;
        let slots = relation_slot_count(tpl);
        let mut relations = Vec::with_capacity(slots);
        relations.push(left);
        for _ in 1..slots {
            relations.push(right.clone());
        }
        self.db.driver().query_rows_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &relations,
            exact_output_total: false,
        })
    }
}

#[test]
fn redb_certifies_all_conformance_capabilities_and_catches_every_mutant() {
    let target = RedbTarget::new();
    let report = certify(&target).expect("linqr-redb certification must pass");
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
        .run()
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
        .run()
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
        .run()
        .unwrap();
    assert_eq!(multi, vec![-5, 0, 10]);
    let st = db.scan_stats();
    assert_eq!(st.point_lookups, 3);
    assert_eq!(st.entries_read, 3);
    assert_eq!(st.full_scans, 0);

    // 4. Explain reports index access without leaking column names or literals.
    let plan = tbl.query(|e| e.tenant == 3 && e.seq == 1).explain().unwrap();
    assert_eq!(plan.engine, "redb");
    assert!(plan.uses_index());
    assert!(!plan.scans_table());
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
        DivRow { id: 1, num: 10, den: 0 },
        DivRow { id: 2, num: 20, den: 2 },
    ])
    .unwrap();
    let tbl = db.table::<DivRow>();

    // Fallible expression first -> MUST fall back to FullScan and trigger DivisionByZero.
    let err = tbl
        .query(|r| (r.num / r.den) > 5 && r.id == 2)
        .all()
        .run()
        .unwrap_err();
    assert!(matches!(err, StorageError::Eval(linqr::ir::EvalError::DivisionByZero)));

    // Key predicate first -> PointGet reads only id=2 and skips row 1 safely!
    db.reset_scan_stats();
    let ok: Vec<i64> = tbl
        .query(|r| r.id == 2 && (r.num / r.den) > 5)
        .select(|r| r.id)
        .run()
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
                Account { id: 1, tenant: 7, handle: "ada".into() },
                Account { id: 2, tenant: 7, handle: "grace".into() },
                Account { id: 3, tenant: 9, handle: "other".into() },
            ])
            .unwrap();
    }
    let redb = Redb::open(&db_path).unwrap();

    // 2. Feature flags in SQLite.
    let sqlite = Sqlite::in_memory().unwrap();
    let flags = sqlite.create_table::<Flag>().unwrap();
    sqlite
        .insert(&[
            Flag { id: 10, account_id: 1, enabled: true },
            Flag { id: 11, account_id: 2, enabled: false },
            Flag { id: 12, account_id: 3, enabled: true },
        ])
        .unwrap();

    // 3. Analytical events in Parquet.
    let pq = Parquet::with_row_group_size(2);
    pq.insert(&[
        Event { id: 100, tenant: 7, account_id: 1, ms: 12 },
        Event { id: 101, tenant: 7, account_id: 2, ms: 99 },
        Event { id: 102, tenant: 9, account_id: 3, ms: 5 },
    ])
    .unwrap();

    let scoped_accounts = redb.table::<Account>().scoped(|a| a.tenant == 7);
    let enabled_flags = flags.scoped(|f| f.enabled);
    let scoped_events = pq.dataset::<Event>().scoped(|e| e.tenant == 7);

    // Three-way federated join across KV (redb) + Relational (SQLite) + Columnar (Parquet)!
    let rows: Vec<(String, i64)> = scoped_accounts
        .seam()
        .inner_join(enabled_flags.seam(), |a, f| a.id == f.account_id)
        .inner_join(scoped_events.seam(), |a, _f, e| a.id == e.account_id)
        .select(|a, _f, e| (a.handle, e.ms))
        .order_by(|r| r.1)
        .all()
        .run()
        .unwrap();
    assert_eq!(rows, vec![("ada".into(), 12)]);
}
