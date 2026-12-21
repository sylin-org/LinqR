//! Apache Parquet & Arrow `RecordBatch` provider certification and pruning tests.

use arrow_array::{Int32Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema as ArrowSchema};
use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_conformance::*;
use linqr_parquet::*;
use linqr_sqlite::Sqlite;
use linqr_store::{decode_rows, PhysicalRequest, PhysicalTemplate, Scalar, StorageError, SyncDriver};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

struct ParquetTarget {
    db: ParquetDb,
    created: Mutex<HashSet<String>>,
}

impl ParquetTarget {
    fn new(row_group_size: usize) -> Self {
        Self {
            db: Parquet::with_row_group_size(row_group_size),
            created: Mutex::new(HashSet::new()),
        }
    }

    fn prepare_slot<T: TckEntity>(&self, slot: usize, seed: &[T]) -> Result<String, StorageError> {
        let name = format!("tck_{}_{slot}", dataset_name(T::schema()));
        self.db.replace_named(&name, seed)?;
        self.created.lock().unwrap().insert(name.clone());
        Ok(name)
    }
}

impl ConformanceTarget for ParquetTarget {
    const NAME: &'static str = "linqr-parquet";

    fn execute_rows<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<T>, StorageError> {
        let ds = self.prepare_slot(0, seed)?;
        let relations = [ds];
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
        let ds = self.prepare_slot(0, seed)?;
        let relations = [ds];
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
        let ds = self.prepare_slot(0, seed)?;
        let relations = [ds];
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
        let ds = self.prepare_slot(0, seed)?;
        let relations = [ds];
        let mut rows = self.db.driver().query_rows_sync(PhysicalRequest {
            template: tpl.clone(),
            params: params.to_vec(),
            relations: &relations,
            exact_output_total: false,
        })?;
        rows.pop()
            .ok_or_else(|| StorageError::engine("empty parquet aggregate row"))
    }

    fn execute_projected<T: TckEntity>(
        &self,
        seed: &[T],
        tpl: &PhysicalTemplate,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let ds = self.prepare_slot(0, seed)?;
        let relations = [ds];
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
fn parquet_certifies_all_conformance_capabilities_and_catches_every_mutant() {
    // Use row_group_size = 2 so every conformance case exercises multi-row-group pruning.
    let target = ParquetTarget::new(2);
    let report = certify(&target).expect("linqr-parquet certification must pass");
    let unsupported: Vec<_> = report
        .outcomes
        .iter()
        .filter(|o| matches!(o, TckOutcome::Unsupported(_)))
        .collect();
    assert!(
        unsupported.is_empty(),
        "expected full capability coverage on linqr-parquet, got unsupported: {unsupported:?}",
    );
    // Fixture reuse: bounded number of datasets created across the entire suite.
    let created = target.created.lock().unwrap().len();
    assert!(
        created <= 16,
        "expected dataset fixture reuse, created {created} distinct datasets"
    );
}

#[test]
fn column_projection_and_row_group_pruning_skip_unused_columns_and_row_groups() {
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Metric {
        id: i64,
        region: String,
        latency_ms: i64,
        note: Option<String>,
        payload: Vec<u8>,
        tier: Tier,
    }

    let store = Parquet::with_row_group_size(2);
    let rows: Vec<Metric> = (0..10)
        .map(|i| Metric {
            id: i,
            region: if i < 5 { "us-east" } else { "eu-west" }.into(),
            latency_ms: i * 100,
            note: (i >= 8).then(|| format!("slow-{i}")),
            payload: vec![i as u8; 64],
            tier: match i % 3 {
                0 => Tier::Clearance,
                1 => Tier::Standard,
                _ => Tier::Vip,
            },
        })
        .collect();
    store.insert(&rows).unwrap();
    let ds = store.dataset::<Metric>();

    // 1. Point predicate + narrow projection: reads 1 of 5 row groups and 2 of 6 columns.
    store.reset_scan_stats();
    let hits: Vec<i64> = ds
        .query(|m| m.latency_ms == 800)
        .select(|m| m.id)
        .run()
        .unwrap();
    assert_eq!(hits, vec![8]);
    let st = store.scan_stats();
    assert_eq!(st.row_groups_total, 5);
    assert_eq!(st.row_groups_read, 1);
    assert_eq!(st.row_groups_skipped, 4);
    assert_eq!(st.columns_read, 2); // only `id` and `latency_ms`
    assert_eq!(st.columns_total, 6);

    // 2. Null check pruning: `note.is_some()` skips the 4 all-null row groups.
    store.reset_scan_stats();
    let noted: Vec<i64> = ds
        .query(|m| m.note.is_some())
        .order_by(|m| m.id)
        .select(|m| m.id)
        .run()
        .unwrap();
    assert_eq!(noted, vec![8, 9]);
    let st = store.scan_stats();
    assert_eq!(st.row_groups_read, 1);
    assert_eq!(st.row_groups_skipped, 4);

    // 3. Unfiltered count reads 0 columns!
    store.reset_scan_stats();
    assert_eq!(ds.count().run().unwrap(), 10);
    let st = store.scan_stats();
    assert_eq!(st.columns_read, 0);

    // 4. Explain reports structural steps without leaking column names or literals.
    let plan = ds
        .query(|m| m.latency_ms >= 800)
        .order_by(|m| m.id)
        .select(|m| m.id)
        .explain()
        .unwrap();
    assert_eq!(plan.engine, "parquet");
    assert!(plan.uses_index()); // ROW_GROUP_PRUNE
    assert!(plan.scans_table());
    assert!(plan.sorts());
}

#[test]
fn row_group_pruning_never_suppresses_fallible_arithmetic_errors() {
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct DivRow {
        id: i64,
        num: i64,
        den: i64,
    }

    let store = Parquet::with_row_group_size(1);
    store
        .insert(&[
            DivRow { id: 1, num: 10, den: 0 },
            DivRow { id: 2, num: 20, den: 2 },
        ])
        .unwrap();
    let ds = store.dataset::<DivRow>();

    // Fallible expression first -> row 1's division by zero MUST fire, even though id == 2 doesn't match row 1!
    let err = ds
        .query(|r| (r.num / r.den) > 5 && r.id == 2)
        .all()
        .run()
        .unwrap_err();
    assert!(matches!(err, StorageError::Eval(linqr::ir::EvalError::DivisionByZero)));

    // Guard first -> row 1 is safely skipped by row-group pruning and short-circuiting!
    store.reset_scan_stats();
    let ok: Vec<i64> = ds
        .query(|r| r.id == 2 && (r.num / r.den) > 5)
        .select(|r| r.id)
        .run()
        .unwrap();
    assert_eq!(ok, vec![2]);
    assert_eq!(store.scan_stats().row_groups_skipped, 1);
}

#[test]
fn directory_persistence_external_parquet_files_and_record_batches_work() {
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Item {
        id: i64,
        label: String,
    }

    // 1. Directory persistence across store reopen.
    let tmp = tempfile::tempdir().unwrap();
    {
        let writer = Parquet::open_dir_with_row_group_size(tmp.path(), 2).unwrap();
        writer
            .insert(&[
                Item { id: 1, label: "alpha".into() },
                Item { id: 2, label: "beta".into() },
                Item { id: 3, label: "gamma".into() },
            ])
            .unwrap();
    }
    let reader = Parquet::open_dir(tmp.path()).unwrap();
    let labels: Vec<String> = reader
        .dataset::<Item>()
        .query(|i| i.id >= 2)
        .order_by(|i| i.id)
        .select(|i| i.label)
        .run()
        .unwrap();
    assert_eq!(labels, vec!["beta", "gamma"]);

    // 2. Registering an external .parquet file directly on an in-memory store.
    let mem = Parquet::in_memory();
    mem.register_parquet_file("ext_items", tmp.path().join("items.parquet"));
    let count = mem
        .dataset_named::<Item>("ext_items")
        .query(|i| i.label.starts_with("a"))
        .count()
        .run()
        .unwrap();
    assert_eq!(count, 1);

    // 3. Registering a raw Arrow RecordBatch (with Int32 widened to i64!).
    let arrow_schema = Arc::new(ArrowSchema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("label", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        arrow_schema,
        vec![
            Arc::new(Int32Array::from(vec![10, 20, 30])),
            Arc::new(StringArray::from(vec!["x", "y", "z"])),
        ],
    )
    .unwrap();
    mem.register_record_batches("live_batch", vec![batch]);
    let batch_hits: Vec<(i64, String)> = mem
        .dataset_named::<Item>("live_batch")
        .query(|i| i.id >= 20)
        .order_by(|i| i.id)
        .select(|i| (i.id, i.label))
        .run()
        .unwrap();
    assert_eq!(batch_hits, vec![(20, "y".into()), (30, "z".into())]);
}

#[test]
fn parquet_joins_across_engines_with_sqlite_via_seam_and_enforces_scopes() {
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Customer {
        id: u64,
        tenant: u64,
        name: String,
    }

    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct ClickEvent {
        id: u64,
        tenant: u64,
        customer_id: u64,
        ms: i64,
    }

    // Operational customers in SQLite.
    let sqlite = Sqlite::in_memory().unwrap();
    let customers = sqlite.create_table::<Customer>().unwrap();
    sqlite
        .insert(&[
            Customer { id: 1, tenant: 7, name: "Ada".into() },
            Customer { id: 2, tenant: 7, name: "Grace".into() },
            Customer { id: 3, tenant: 9, name: "OtherTenant".into() },
        ])
        .unwrap();

    // Analytical click events in Parquet.
    let pq = Parquet::with_row_group_size(2);
    pq.insert(&[
        ClickEvent { id: 100, tenant: 7, customer_id: 1, ms: 15 },
        ClickEvent { id: 101, tenant: 7, customer_id: 1, ms: 40 },
        ClickEvent { id: 102, tenant: 9, customer_id: 3, ms: 5 },
    ])
    .unwrap();

    let tenant_customers = customers.scoped(|c| c.tenant == 7);
    let tenant_events = pq.dataset::<ClickEvent>().scoped(|e| e.tenant == 7);

    let joined: Vec<(String, i64)> = tenant_customers
        .seam()
        .inner_join(tenant_events.seam(), |c, e| c.id == e.customer_id)
        .select(|c, e| (c.name, e.ms))
        .order_by(|row| row.1)
        .all()
        .run()
        .unwrap();
    assert_eq!(
        joined,
        vec![("Ada".into(), 15), ("Ada".into(), 40)]
    );
}
