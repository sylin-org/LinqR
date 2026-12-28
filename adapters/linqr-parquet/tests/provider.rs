//! Apache Parquet & Arrow `RecordBatch` provider certification and pruning tests.

#[path = "../../../storage/linqr-conformance/tests/support/matrix.rs"]
mod matrix;

use arrow_array::{Int32Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema as ArrowSchema};
use linqr::prelude::*;
use linqr_conformance::fixture::*;
use linqr_conformance::*;
use linqr_parquet::*;
use linqr_sqlite::Sqlite;
use linqr_store::{StorageError, SyncDriver};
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
}

impl StoreFixture for ParquetTarget {
    const NAME: &'static str = "linqr-parquet";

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
        let name = format!("tck_{}_{slot}", dataset_name(T::schema()));
        self.db.replace_named(&name, seed)?;
        self.created.lock().unwrap().insert(name.clone());
        Ok(self.db.dataset_named(name))
    }
}

#[test]
fn parquet_certifies_all_conformance_capabilities_and_catches_every_mutant() {
    // Use row_group_size = 2 so every conformance case exercises multi-row-group pruning.
    let target = ParquetTarget::new(2);
    let report = certify(&target).expect("linqr-parquet certification must pass");
    matrix::check(&report);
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
        .all()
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
        .all()
        .unwrap();
    assert_eq!(noted, vec![8, 9]);
    let st = store.scan_stats();
    assert_eq!(st.row_groups_read, 1);
    assert_eq!(st.row_groups_skipped, 4);

    // 3. Unfiltered count reads 0 columns!
    store.reset_scan_stats();
    assert_eq!(ds.count().unwrap(), 10);
    let st = store.scan_stats();
    assert_eq!(st.columns_read, 0);

    store.reset_scan_stats();
    assert!(ds.query(|m| m.latency_ms >= 0).exists().unwrap());
    assert_eq!(store.scan_stats().row_groups_read, 1);

    store.reset_scan_stats();
    let ids = ds.skip(1).take(3).select(|m| m.id).all().unwrap();
    assert_eq!(ids, [1, 2, 3]);
    assert_eq!(store.scan_stats().row_groups_read, 2);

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
    let ds = store.dataset::<DivRow>();

    // Count must check a fallible projection, but only for rows inside its window.
    store.reset_scan_stats();
    assert_eq!(
        ds.take(1).select(|r| r.num / (r.id - 2)).count().unwrap(),
        1
    );
    assert_eq!(store.scan_stats().row_groups_read, 1);
    assert!(matches!(
        ds.select(|r| r.num / (r.id - 2)).count(),
        Err(StorageError::Eval(linqr::ir::EvalError::DivisionByZero))
    ));

    // Fallible expression first -> row 1's division by zero MUST fire, even though id == 2 doesn't match row 1!
    let err = ds
        .query(|r| (r.num / r.den) > 5 && r.id == 2)
        .all()
        .unwrap_err();
    assert!(matches!(
        err,
        StorageError::Eval(linqr::ir::EvalError::DivisionByZero)
    ));

    // Guard first -> row 1 is safely skipped by row-group pruning and short-circuiting!
    store.reset_scan_stats();
    let ok: Vec<i64> = ds
        .query(|r| r.id == 2 && (r.num / r.den) > 5)
        .select(|r| r.id)
        .all()
        .unwrap();
    assert_eq!(ok, vec![2]);
    assert_eq!(store.scan_stats().row_groups_skipped, 1);
}

#[derive(Queryable, Clone, Debug, PartialEq)]
struct Item {
    id: i64,
    label: String,
}

#[test]
fn directory_persistence_external_parquet_files_and_record_batches_work() {
    // 1. Directory persistence across store reopen.
    let tmp = tempfile::tempdir().unwrap();
    {
        let writer = Parquet::open_dir_with_row_group_size(tmp.path(), 2).unwrap();
        writer
            .insert(&[
                Item {
                    id: 1,
                    label: "alpha".into(),
                },
                Item {
                    id: 2,
                    label: "beta".into(),
                },
                Item {
                    id: 3,
                    label: "gamma".into(),
                },
            ])
            .unwrap();
    }
    let reader = Parquet::open_dir(tmp.path()).unwrap();
    let labels: Vec<String> = reader
        .dataset::<Item>()
        .query(|i| i.id >= 2)
        .order_by(|i| i.id)
        .select(|i| i.label)
        .all()
        .unwrap();
    assert_eq!(labels, vec!["beta", "gamma"]);

    // 2. Registering an external .parquet file directly on an in-memory store.
    let mem = Parquet::in_memory();
    mem.register_parquet_file::<Item>("ext_items", tmp.path().join("items.parquet"));
    let count = mem
        .dataset_named::<Item>("ext_items")
        .query(|i| i.label.starts_with("a"))
        .count()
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
    mem.register_record_batches::<Item>("live_batch", vec![batch]);
    let explanation = mem
        .dataset_named::<Item>("live_batch")
        .query(|i| i.id >= 20)
        .order_by(|i| i.id)
        .explain()
        .unwrap();
    assert_eq!(explanation.steps[0].operation, "ARROW_SCAN");
    assert!(!explanation.uses_index());
    assert!(explanation.sorts());
    let batch_hits: Vec<(i64, String)> = mem
        .dataset_named::<Item>("live_batch")
        .query(|i| i.id >= 20)
        .order_by(|i| i.id)
        .select(|i| (i.id, i.label))
        .all()
        .unwrap();
    assert_eq!(batch_hits, vec![(20, "y".into()), (30, "z".into())]);
}

#[test]
fn pruning_and_limits_stop_before_unreached_decode_errors() {
    let mem = Parquet::in_memory();
    let ids = Int32Array::from(vec![Some(7), None]);
    let batch =
        RecordBatch::try_from_iter([("id", Arc::new(ids) as arrow_array::ArrayRef)]).unwrap();
    // A missing output column only matters if a row group survives pruning.
    let bytes =
        codec::batches_to_parquet_bytes(batch.schema(), std::slice::from_ref(&batch), 2).unwrap();
    mem.register_parquet_bytes::<Item>("ids_only", bytes);
    let partial = mem.dataset_named::<Item>("ids_only");
    mem.reset_scan_stats();
    assert!(
        partial
            .query(|i| i.id == 100)
            .select(|i| i.label)
            .all()
            .unwrap()
            .is_empty()
    );
    assert_eq!(mem.scan_stats().row_groups_skipped, 1);
    assert_eq!(mem.scan_stats().row_groups_read, 0);
    assert!(
        partial
            .query(|i| i.id == 7)
            .select(|i| i.label)
            .all()
            .is_err()
    );

    // One Arrow batch, with an invalid value after the requested prefix.
    mem.register_record_batches::<Item>("nullable_ids", vec![batch]);
    let items = mem.dataset_named::<Item>("nullable_ids");
    assert_eq!(items.take(1).select(|i| i.id).all().unwrap(), vec![7]);
    assert!(items.select(|i| i.id).all().is_err());
}

#[test]
fn rejected_skipped_and_unselected_cells_in_one_batch_are_not_converted() {
    let db = Parquet::in_memory();
    let batch = RecordBatch::try_from_iter([
        (
            "id",
            Arc::new(Int32Array::from(vec![2, 1])) as arrow_array::ArrayRef,
        ),
        (
            "label",
            Arc::new(StringArray::from(vec![None, Some("ok")])) as arrow_array::ArrayRef,
        ),
    ])
    .unwrap();
    db.register_record_batches::<Item>("items", vec![batch]);
    let items = db.dataset_named::<Item>("items");
    assert_eq!(
        items
            .query(|i| i.id == 1)
            .select(|i| i.label)
            .all()
            .unwrap(),
        ["ok"]
    );
    assert_eq!(items.skip(1).select(|i| i.label).all().unwrap(), ["ok"]);
    assert_eq!(
        items
            .order_by(|i| i.id)
            .take(1)
            .select(|i| i.label)
            .all()
            .unwrap(),
        ["ok"]
    );
    assert_eq!(
        items
            .query(|i| i.id == 2 || i.label == "ok")
            .count()
            .unwrap(),
        2
    );
    assert_eq!(
        items
            .query(|i| i.id != 2 && i.label == "ok")
            .count()
            .unwrap(),
        1
    );
    assert!(matches!(
        items.query(|i| i.id == 1 || i.label == "ok").count(),
        Err(StorageError::Engine(_))
    ));
    // Both sides can contain bad payloads. An unmatched row must never
    // decode one, and the right side of a left join can be absent.
    db.replace_named(
        "wanted",
        &[
            Item {
                id: 1,
                label: "one".into(),
            },
            Item {
                id: 3,
                label: "three".into(),
            },
        ],
    )
    .unwrap();
    let wanted = &db.dataset_named::<Item>("wanted");
    let items = &items;
    assert_eq!(
        wanted
            .left_join(items.on(|a, b| a.id == b.id))
            .select(|a, b| (a.id, b.label))
            .all()
            .unwrap(),
        [(1, Some("ok".into())), (3, None)]
    );
    assert_eq!(
        items
            .with(wanted.on(|a, b| a.id == b.id))
            .select(|i| i.label)
            .all()
            .unwrap(),
        ["ok"]
    );
    assert!(matches!(
        items
            .join(items.on(|a, b| a.id == b.id))
            .select(|_, b| b.label)
            .all(),
        Err(StorageError::Engine(_))
    ));
    // First error follows expression order even within the same row.
    assert!(matches!(
        items.select(|i| (i.id / (i.id - 2), i.label)).all(),
        Err(StorageError::Eval(linqr::ir::EvalError::DivisionByZero))
    ));
    assert!(matches!(
        items.select(|i| (i.label, i.id / (i.id - 2))).all(),
        Err(StorageError::Engine(_))
    ));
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
    let customers = sqlite.blocking().create_table::<Customer>().unwrap();
    sqlite
        .insert(&[
            Customer {
                id: 1,
                tenant: 7,
                name: "Ada".into(),
            },
            Customer {
                id: 2,
                tenant: 7,
                name: "Grace".into(),
            },
            Customer {
                id: 3,
                tenant: 9,
                name: "OtherTenant".into(),
            },
        ])
        .unwrap();

    // Analytical click events in Parquet.
    let pq = Parquet::with_row_group_size(2);
    pq.insert(&[
        ClickEvent {
            id: 100,
            tenant: 7,
            customer_id: 1,
            ms: 15,
        },
        ClickEvent {
            id: 101,
            tenant: 7,
            customer_id: 1,
            ms: 40,
        },
        ClickEvent {
            id: 102,
            tenant: 9,
            customer_id: 3,
            ms: 5,
        },
    ])
    .unwrap();

    let tenant_customers = customers.scoped(|c| c.tenant == 7);
    let tenant_events = pq.dataset::<ClickEvent>().scoped(|e| e.tenant == 7);

    let (tenant_customers, tenant_events) = locally((&tenant_customers, &tenant_events), 100);
    let joined: Vec<(String, i64)> = tenant_customers
        .join(tenant_events.on(|c, e| c.id == e.customer_id))
        .select(|c, e| (c.name, e.ms))
        .order_by(|row| row.1)
        .all()
        .unwrap();
    assert_eq!(joined, vec![("Ada".into(), 15), ("Ada".into(), 40)]);
}

#[test]
fn directory_replacement_preserves_the_previous_file_for_readers() {
    let tmp = tempfile::tempdir().unwrap();
    let writer = Parquet::open_dir(tmp.path()).unwrap();
    let current = tmp.path().join("items.parquet");
    let old = tmp.path().join("before.parquet");
    writer
        .replace_named(
            "items",
            &[Item {
                id: 1,
                label: "one".into(),
            }],
        )
        .unwrap();
    std::fs::hard_link(&current, &old).unwrap();
    let bytes = std::fs::read(&current).unwrap();
    writer
        .replace_named(
            "items",
            &[Item {
                id: 2,
                label: "two".into(),
            }],
        )
        .unwrap();
    assert_ne!(std::fs::read(current).unwrap(), bytes);
    assert!(std::fs::read(old).unwrap() == bytes);
}

#[test]
fn missing_dataset_reads_as_empty() {
    let db = Parquet::in_memory();
    assert_eq!(db.dataset::<Item>().query(|_| true).count().unwrap(), 0);
}

fn item(id: i64) -> Item {
    Item {
        id,
        label: id.to_string(),
    }
}

#[test]
fn registration_cannot_authorize_deletion_or_replacement() -> Result<(), StorageError> {
    let tmp = tempfile::tempdir().unwrap();
    let owner = Parquet::open_dir(tmp.path())?;
    owner.insert_named("moved", &[item(1)])?;
    let path = tmp.path().join("moved.parquet");
    let original = std::fs::read(&path).unwrap();
    let reader = Parquet::open_dir(tmp.path())?;
    reader.register_parquet_file::<Item>("moved", &path);
    assert!(
        reader
            .clone()
            .clear_named("moved")
            .unwrap_err()
            .is_refusal()
    );
    assert!(
        reader
            .replace_named("moved", &[item(2)])
            .unwrap_err()
            .is_refusal()
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(reader.dataset_named::<Item>("moved").all()?, [item(1)]);
    Ok(())
}

#[test]
fn registered_inputs_shadow_independent_writes_without_owning_them() -> Result<(), StorageError> {
    let tmp = tempfile::tempdir().unwrap();
    let owner = Parquet::open_dir(tmp.path())?;
    let reader = Parquet::open_dir(tmp.path())?;
    let name = dataset_name(Item::schema());
    owner.insert_named("source", &[item(1)])?;
    let path = tmp.path().join("source.parquet");
    let bytes = std::fs::read(&path).unwrap();
    reader.register_parquet_file::<Item>(&name, &path);
    owner.insert(&[item(2)])?;
    let check = || -> Result<(), StorageError> {
        assert!(reader.clear::<Item>().unwrap_err().is_refusal());
        assert!(reader.clone().replace(&[item(3)]).unwrap_err().is_refusal());
        assert_eq!(reader.dataset::<Item>().all()?, [item(1)]);
        assert_eq!(owner.dataset::<Item>().all()?, [item(2)]);
        Ok(())
    };
    check()?;
    reader.register_parquet_bytes::<Item>(&name, bytes.clone().into());
    check()?;
    reader
        .register_record_batches::<Item>(&name, vec![codec::entities_to_record_batch(&[item(1)])?]);
    check()?;
    assert!(reader.clone().unregister_named(&name));
    assert!(!reader.unregister_named(&name));
    assert_eq!(reader.dataset::<Item>().all()?, [item(2)]);
    reader.clear::<Item>()?;
    assert!(owner.dataset::<Item>().all()?.is_empty());
    assert_eq!(std::fs::read(path).unwrap(), bytes);
    Ok(())
}

#[test]
fn unshadowed_aliases_can_be_cleared_or_copied_to_managed_storage() -> Result<(), StorageError> {
    let tmp = tempfile::tempdir().unwrap();
    let disk = Parquet::open_dir(tmp.path())?;
    disk.insert_named("source", &[item(1)])?;
    let path = tmp.path().join("source.parquet");
    for db in [Parquet::in_memory(), disk.clone()] {
        db.register_parquet_file::<Item>("copy", &path);
        db.clear_named("copy")?;
        assert!(db.dataset_named::<Item>("copy").all()?.is_empty());
        db.register_parquet_file::<Item>("copy", &path);
        db.replace_named("copy", &[item(2)])?;
        assert!(!db.unregister_named("copy"));
        assert_eq!(db.dataset_named::<Item>("copy").all()?, [item(2)]);
        assert_eq!(disk.dataset_named::<Item>("source").all()?, [item(1)]);
    }
    Ok(())
}

#[test]
fn external_append_and_failed_clear_preserve_the_binding() {
    let tmp = tempfile::tempdir().unwrap();
    let disk = Parquet::open_dir(tmp.path()).unwrap();
    disk.insert_named("source", &[item(1)]).unwrap();
    let memory = Parquet::in_memory();
    for db in [&memory, &disk] {
        db.register_parquet_file::<Item>("ext", tmp.path().join("source.parquet"));
        assert!(db.insert_named("ext", &[item(2)]).unwrap_err().is_refusal());
        assert_eq!(db.dataset_named::<Item>("ext").all().unwrap(), [item(1)]);
    }
    // Even a directory entry that cannot be opened as a file blocks mutation.
    std::fs::create_dir(tmp.path().join("ext.parquet")).unwrap();
    assert!(disk.clear_named("ext").is_err());
    assert!(disk.replace_named("ext", &[item(2)]).is_err());
    assert_eq!(disk.dataset_named::<Item>("ext").all().unwrap(), [item(1)]);
    disk.clear_named("source").unwrap();
    disk.clear_named("source").unwrap();
    assert!(
        Parquet::open_dir(tmp.path())
            .unwrap()
            .dataset_named::<Item>("source")
            .all()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn concurrent_directory_appends_keep_every_row() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Parquet::open_dir(tmp.path()).unwrap();
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for parity in [0, 1] {
            let (db, start) = (&db, &start);
            scope.spawn(move || {
                start.wait();
                for i in 0..4 {
                    db.insert(&[item(2 * i + parity)]).unwrap();
                }
            });
        }
    });
    assert_eq!(
        db.dataset::<Item>().order_by(|r| r.id).all().unwrap(),
        (0..8).map(item).collect::<Vec<_>>()
    );
}

#[test]
fn logical_binding_precedes_pruning_and_footer_counts() {
    #[derive(Queryable)]
    struct Narrow {
        id: i32,
        label: String,
    }
    let dir = tempfile::tempdir().unwrap();
    Parquet::open_dir(dir.path())
        .unwrap()
        .insert_named("data", &[item(1)])
        .unwrap();
    let disk = Parquet::open_dir(dir.path()).unwrap();
    let mem = Parquet::in_memory();
    mem.insert_named("data", &[item(1)]).unwrap();
    for db in [&mem, &disk] {
        assert!(
            db.dataset_named::<Narrow>("data")
                .count()
                .unwrap_err()
                .is_refusal()
        );
        assert!(
            db.insert_named(
                "data",
                &[Narrow {
                    id: 2,
                    label: String::new()
                }]
            )
            .unwrap_err()
            .is_refusal()
        );
        assert!(
            db.replace_named::<Narrow>("data", &[])
                .unwrap_err()
                .is_refusal()
        );
        assert_eq!(db.dataset_named::<Item>("data").all().unwrap(), [item(1)]);
    }
    mem.register_parquet_file::<Narrow>("wrong", dir.path().join("data.parquet"));
    assert!(
        mem.dataset_named::<Narrow>("wrong")
            .query(|r| r.id > 100)
            .count()
            .unwrap_err()
            .is_refusal()
    );
    let raw = RecordBatch::try_from_iter([(
        "id",
        Arc::new(Int32Array::from(vec![1])) as arrow_array::ArrayRef,
    )])
    .unwrap();
    mem.register_record_batches::<Item>("raw", vec![raw]);
    assert!(
        mem.dataset_named::<Narrow>("raw")
            .count()
            .unwrap_err()
            .is_refusal()
    );
    assert_eq!(mem.dataset_named::<Item>("raw").count().unwrap(), 1);
}

#[test]
fn explain_checks_mappings_and_embedded_descriptors_without_scanning() {
    #[derive(Queryable)]
    struct Narrow {
        id: i32,
        label: String,
    }

    let dir = tempfile::tempdir().unwrap();
    Parquet::open_dir(dir.path())
        .unwrap()
        .insert_named("data", &[item(1)])
        .unwrap();
    let disk = Parquet::open_dir(dir.path()).unwrap();
    let mem = Parquet::in_memory();
    mem.insert_named("data", &[item(1)]).unwrap();
    for db in [&mem, &disk] {
        assert!(
            db.dataset_named::<Narrow>("data")
                .query(|r| r.id > 100)
                .explain()
                .unwrap_err()
                .is_refusal()
        );
        let stats = db.scan_stats();
        let plan = db
            .dataset_named::<Item>("data")
            .query(|r| r.id > 100)
            .explain()
            .unwrap();
        assert_eq!(plan.steps[0].operation, "ROW_GROUP_PRUNE");
        assert_eq!(db.scan_stats(), stats);
    }

    let batch = codec::entities_to_record_batch(&[item(1)]).unwrap();
    let bytes =
        codec::batches_to_parquet_bytes(batch.schema(), std::slice::from_ref(&batch), 1).unwrap();
    mem.register_parquet_file::<Narrow>("file", dir.path().join("data.parquet"));
    mem.register_parquet_bytes::<Narrow>("bytes", bytes);
    mem.register_record_batches::<Narrow>("batches", vec![batch]);
    for name in ["file", "bytes", "batches"] {
        // Narrow matches only the registration. Item matches only the embedded descriptor.
        assert!(
            mem.dataset_named::<Narrow>(name)
                .query(|r| r.id == 1)
                .explain()
                .unwrap_err()
                .is_refusal()
        );
        assert!(
            mem.dataset_named::<Item>(name)
                .query(|r| r.id == 1)
                .explain()
                .unwrap_err()
                .is_refusal()
        );
    }
    let missing = mem
        .dataset_named::<Item>("missing")
        .query(|r| r.id == 1)
        .explain()
        .unwrap();
    assert_eq!(missing.steps[0].operation, "EMPTY");
}

#[test]
fn parquet_discovery_distinguishes_absence_from_open_failure()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let writer = Parquet::open_dir(dir.path())?;
    let fresh = Parquet::open_dir(dir.path())?;
    let path = dir.path().join("data.parquet");
    writer.insert_named("data", &[item(1)])?;
    writer.register_parquet_file::<Item>("external", &path);
    std::fs::remove_file(&path)?;
    let missing = writer.dataset_named::<Item>("external");
    assert!(matches!(missing.count(), Err(StorageError::Engine(_))));
    assert!(matches!(
        missing.query(|_| true).explain(),
        Err(StorageError::Engine(_))
    ));
    for db in [&writer, &fresh] {
        let table = db.dataset_named::<Item>("data");
        assert_eq!(table.count()?, 0);
        assert_eq!(table.query(|_| true).explain()?.steps[0].operation, "EMPTY");
    }
    fresh.insert_named("data", &[item(2)])?;
    assert_eq!(writer.dataset_named::<Item>("data").all()?, [item(2)]);
    fresh.clear_named("data")?;
    assert!(writer.dataset_named::<Item>("data").all()?.is_empty());
    // An invalid path fails before a file can be opened on any platform.
    let blocked = fresh.dataset_named::<Item>("invalid\0name");
    assert!(matches!(blocked.count(), Err(StorageError::Engine(_))));
    assert!(matches!(
        blocked.query(|_| true).explain(),
        Err(StorageError::Engine(_))
    ));
    Ok(())
}
