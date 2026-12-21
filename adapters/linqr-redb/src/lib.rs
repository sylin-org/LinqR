//! Pure-Rust embedded key-value adapter for LinqR backed by [`redb`].
//!
//! [`Redb::in_memory`] and [`Redb::open`] open a [`RedbDb`] (`Db<'static, RedbDriver>`) backed
//! by [`linqr_store`]'s universal query, join, permit, cursor, and monitor shell plus
//! [`linqr_store::kv`] order-preserving key pushdown.

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

pub mod codec;

pub use linqr_store::kv::{
    bucket_name, compile_cached_kv, encode_composite_key, encode_scalar_key, kv_cache_stats,
    prefix_successor, KvAccess, KvCompiler, KvPlan, RelationKvPlan, ResolvedKvAccess,
};
pub use linqr_store::{
    Dataset, Db, DriverBase, ExecutionPlan, PhysicalRequest, PlanStep, StepKind, StorageError,
    SyncDriver, Table,
};

use codec::{decode_row, encode_entity, validate_params};
use linqr::{Queryable, RunFacts, SyncCursor};
use linqr_store::{
    align_enum_params, eval_fused_multi_aggregate, eval_fused_multi_count,
    eval_fused_multi_exists, eval_fused_multi_projected, restore_output_enums, EvalError,
    PhysicalOrdering, Scalar, Schema, TerminalDemand,
};
use redb::{Database, ReadableTable, TableDefinition};
use std::ops::Bound;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Why this adapter declined a query, value, or storage operation. Travels inside a
/// [`StorageError`] as its source: `error.reason::<RedbRefusal>()`.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RedbRefusal {
    /// LinqR columns refuse NaN and infinite floating-point values.
    NonFiniteFloat,
    /// A value or key type is unsupported or outside LinqR's representable range.
    UnsupportedType(String),
    /// Stored binary bytes could not be decoded for the entity schema.
    CorruptValue(String),
    /// An underlying `redb` database or transaction error occurred.
    Storage(String),
    /// Attempted to join tables from two different `Redb` instances.
    DifferentDatabase,
}

impl std::fmt::Display for RedbRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RedbRefusal::NonFiniteFloat => {
                f.write_str("redb columns cannot store or compare NaN or infinite floats")
            }
            RedbRefusal::UnsupportedType(msg) => f.write_str(msg),
            RedbRefusal::CorruptValue(msg) => write!(f, "corrupt redb value: {msg}"),
            RedbRefusal::Storage(msg) => write!(f, "redb storage error: {msg}"),
            RedbRefusal::DifferentDatabase => f.write_str(
                "joining redb handles from different database instances; use .seam() to execute across database boundaries",
            ),
        }
    }
}

impl std::error::Error for RedbRefusal {}

/// Cumulative B-tree access counters recorded by a [`Redb`] database across queries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RedbScanStats {
    pub point_lookups: u64,
    pub range_scans: u64,
    pub full_scans: u64,
    pub entries_read: u64,
}

struct RedbInner {
    db: Database,
    next_seq: AtomicU64,
    stats: Mutex<RedbScanStats>,
}

/// Pure-Rust embedded [`redb`] driver implementing [`SyncDriver`].
#[derive(Clone)]
pub struct RedbDriver {
    inner: Arc<RedbInner>,
}

/// [`Db`] handle backed by [`RedbDriver`].
pub type RedbDb = Db<'static, RedbDriver>;

/// Entry point for opening in-memory or single-file [`redb`] databases.
pub struct Redb;

impl Redb {
    /// Opens an empty in-memory `redb` database.
    pub fn in_memory() -> Result<RedbDb, StorageError> {
        let db = Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .map_err(redb_err)?;
        Ok(Self::from_database(db))
    }

    /// Opens or creates a single-file `redb` database at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<RedbDb, StorageError> {
        let db = Database::create(path).map_err(redb_err)?;
        Ok(Self::from_database(db))
    }

    /// Wraps an already-opened [`redb::Database`].
    pub fn from_database(db: Database) -> RedbDb {
        Db::new(RedbDriver {
            inner: Arc::new(RedbInner {
                db,
                next_seq: AtomicU64::new(1),
                stats: Mutex::new(RedbScanStats::default()),
            }),
        })
    }
}

impl RedbDriver {
    /// Appends or upserts `rows` into `T`'s default bucket ([`bucket_name`]).
    pub fn insert<T: Queryable>(&self, rows: &[T]) -> Result<(), StorageError> {
        self.insert_named(&bucket_name(T::schema()), rows)
    }

    /// Appends or upserts `rows` into the named bucket.
    pub fn insert_named<T: Queryable>(&self, name: &str, rows: &[T]) -> Result<(), StorageError> {
        self.write_rows(name, rows, false)
    }

    /// Replaces all rows in `T`'s default bucket (creating it if absent).
    pub fn replace<T: Queryable>(&self, rows: &[T]) -> Result<(), StorageError> {
        self.replace_named(&bucket_name(T::schema()), rows)
    }

    /// Replaces all rows in the named bucket (creating it if absent).
    pub fn replace_named<T: Queryable>(&self, name: &str, rows: &[T]) -> Result<(), StorageError> {
        self.write_rows(name, rows, true)
    }

    /// Removes all rows from `T`'s default bucket.
    pub fn clear<T: Queryable>(&self) -> Result<(), StorageError> {
        self.clear_named(&bucket_name(T::schema()))
    }

    /// Removes all rows from the named bucket.
    pub fn clear_named(&self, name: &str) -> Result<(), StorageError> {
        let write_txn = self.inner.db.begin_write().map_err(redb_err)?;
        {
            let def: TableDefinition<'_, &[u8], &[u8]> = TableDefinition::new(name);
            let _ = write_txn.delete_table(def);
        }
        write_txn.commit().map_err(redb_err)?;
        Ok(())
    }

    /// Returns cumulative B-tree access statistics recorded by this database.
    pub fn scan_stats(&self) -> RedbScanStats {
        *self
            .inner
            .stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Resets cumulative B-tree access statistics to zero.
    pub fn reset_scan_stats(&self) {
        *self
            .inner
            .stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = RedbScanStats::default();
    }

    fn write_rows<T: Queryable>(
        &self,
        name: &str,
        rows: &[T],
        replace: bool,
    ) -> Result<(), StorageError> {
        let schema = T::schema();
        // Encode and validate all rows before mutating the database transaction.
        let mut encoded: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(rows.len());
        for row in rows {
            let val = encode_entity(row)?;
            let key = if schema.key.is_empty() {
                let seq = self.inner.next_seq.fetch_add(1, Ordering::Relaxed);
                seq.to_be_bytes().to_vec()
            } else {
                let key_parts: Vec<Scalar> =
                    schema.key.iter().map(|&fid| row.field_scalar(fid)).collect();
                encode_composite_key(&key_parts).ok_or_else(|| {
                    StorageError::value(RedbRefusal::UnsupportedType(
                        "key column value cannot be encoded as an ordered byte key".into(),
                    ))
                })?
            };
            encoded.push((key, val));
        }

        let write_txn = self.inner.db.begin_write().map_err(redb_err)?;
        {
            let def: TableDefinition<'_, &[u8], &[u8]> = TableDefinition::new(name);
            if replace {
                let _ = write_txn.delete_table(def);
            }
            let mut table = write_txn.open_table(def).map_err(redb_err)?;
            for (k, v) in &encoded {
                table.insert(k.as_slice(), v.as_slice()).map_err(redb_err)?;
            }
        }
        write_txn.commit().map_err(redb_err)?;
        Ok(())
    }

    fn load_relations(
        &self,
        plan: &KvPlan,
        relation_names: &[String],
        params: &[Scalar],
    ) -> Result<Vec<Vec<Vec<Scalar>>>, StorageError> {
        let read_txn = self.inner.db.begin_read().map_err(redb_err)?;
        let mut all_rows = Vec::with_capacity(plan.relations.len());
        let mut delta = RedbScanStats::default();

        for rel in &plan.relations {
            let name = relation_names
                .get(rel.slot.0 as usize)
                .ok_or_else(|| StorageError::engine(RedbRefusal::Storage("missing relation slot".into())))?;
            let def: TableDefinition<'_, &[u8], &[u8]> = TableDefinition::new(name);
            let table = match read_txn.open_table(def) {
                Ok(t) => t,
                Err(redb::TableError::TableDoesNotExist(_)) => {
                    all_rows.push(Vec::new());
                    continue;
                }
                Err(e) => return Err(redb_err(e)),
            };

            let mut rows = Vec::new();
            match rel.resolve(params) {
                ResolvedKvAccess::Empty => {}
                ResolvedKvAccess::Points(keys) => {
                    for key in keys {
                        delta.point_lookups += 1;
                        if let Some(guard) = table.get(key.as_slice()).map_err(redb_err)? {
                            delta.entries_read += 1;
                            rows.push(decode_row(rel.schema, guard.value(), &|c| rel.variants_for(c))?);
                        }
                    }
                }
                ResolvedKvAccess::Range { start, end } => {
                    delta.range_scans += 1;
                    let start_ref = bound_as_slice(&start);
                    let end_ref = bound_as_slice(&end);
                    let iter = table.range::<&[u8]>((start_ref, end_ref)).map_err(redb_err)?;
                    for entry in iter {
                        let (_, val_guard) = entry.map_err(redb_err)?;
                        delta.entries_read += 1;
                        rows.push(decode_row(
                            rel.schema,
                            val_guard.value(),
                            &|c| rel.variants_for(c),
                        )?);
                    }
                }
                ResolvedKvAccess::FullScan => {
                    delta.full_scans += 1;
                    let iter = table.iter().map_err(redb_err)?;
                    for entry in iter {
                        let (_, val_guard) = entry.map_err(redb_err)?;
                        delta.entries_read += 1;
                        rows.push(decode_row(
                            rel.schema,
                            val_guard.value(),
                            &|c| rel.variants_for(c),
                        )?);
                    }
                }
            }
            all_rows.push(rows);
        }

        let mut st = self
            .inner
            .stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.point_lookups += delta.point_lookups;
        st.range_scans += delta.range_scans;
        st.full_scans += delta.full_scans;
        st.entries_read += delta.entries_read;

        Ok(all_rows)
    }
}

fn bound_as_slice(bound: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    match bound {
        Bound::Included(v) => Bound::Included(v.as_slice()),
        Bound::Excluded(v) => Bound::Excluded(v.as_slice()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

fn redb_err(err: impl std::fmt::Display) -> StorageError {
    StorageError::engine(RedbRefusal::Storage(err.to_string()))
}

fn eval_err_to_storage(err: EvalError) -> StorageError {
    match err {
        EvalError::InvalidValue(e) => StorageError::value(e),
        other => StorageError::Eval(other),
    }
}

// ============================================================================
// SyncCursor & DriverBase / SyncDriver implementations
// ============================================================================

/// Pull-based row cursor over a `redb` query result.
pub struct RedbCursor {
    rows: std::vec::IntoIter<Vec<Scalar>>,
    total: Option<u64>,
}

impl SyncCursor for RedbCursor {
    type Item = Vec<Scalar>;
    type Error = StorageError;

    fn output_total(&self) -> Option<u64> {
        self.total
    }

    fn next_item(&mut self) -> Result<Option<Self::Item>, Self::Error> {
        Ok(self.rows.next())
    }
}

impl DriverBase for RedbDriver {
    type Family = linqr::SyncAdapter;
    type Explanation = Result<ExecutionPlan, StorageError>;

    fn default_relation_name(&self, schema: &'static Schema) -> String {
        bucket_name(schema)
    }

    fn same_database(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    fn cross_database_error() -> StorageError {
        StorageError::unsupported(RedbRefusal::DifferentDatabase)
    }

    fn explain_request(&self, req: PhysicalRequest<'_>, description: String) -> Self::Explanation {
        validate_params(&req.params)?;
        let (plan, cache_hit) = compile_cached_kv(&req.template);
        let mut steps = Vec::new();
        for rel in &plan.relations {
            match rel.access {
                KvAccess::AlwaysEmpty => steps.push(PlanStep::new("KV_EMPTY", StepKind::Index)),
                KvAccess::PointGet { .. } => {
                    steps.push(PlanStep::new("KV_POINT_GET", StepKind::Index));
                }
                KvAccess::MultiPointGet { .. } => {
                    steps.push(PlanStep::new("KV_MULTI_POINT_GET", StepKind::Index));
                }
                KvAccess::KeyRange { .. } => {
                    steps.push(PlanStep::new("KV_RANGE_SCAN", StepKind::Index));
                }
                KvAccess::FullScan => {
                    steps.push(PlanStep::new("KV_FULL_SCAN", StepKind::Scan));
                }
            }
        }
        let has_sort = req
            .template
            .groups
            .iter()
            .flat_map(|g| &g.blocks)
            .chain(&req.template.blocks)
            .any(|b| matches!(b.ordering, PhysicalOrdering::By(_)));
        if has_sort {
            steps.push(PlanStep::new("SORT", StepKind::Sort));
        }
        if !req.template.groups.is_empty() {
            steps.push(PlanStep::new("GROUP", StepKind::Other));
        }
        Ok(ExecutionPlan {
            engine: "redb",
            logical: description,
            cache_hit,
            steps,
        })
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Err(error)
    }
}

impl SyncDriver for RedbDriver {
    type Cursor<'a> = RedbCursor;

    fn query_rows_sync(&self, req: PhysicalRequest<'_>) -> Result<Vec<Vec<Scalar>>, StorageError> {
        validate_params(&req.params)?;
        let (plan, _) = compile_cached_kv(&req.template);
        let (params, _) = align_enum_params(&req.template, &req.params);
        let relations = self.load_relations(&plan, req.relations, &params)?;
        match &req.template.demand {
            TerminalDemand::Aggregate(_) => {
                let row = eval_fused_multi_aggregate(&req.template, &params, &relations)?;
                let mut rows = vec![row];
                restore_output_enums(&req.template, &mut rows);
                Ok(rows)
            }
            _ => {
                let mut rows = eval_fused_multi_projected(&req.template, &params, &relations)
                    .map_err(eval_err_to_storage)?;
                restore_output_enums(&req.template, &mut rows);
                Ok(rows)
            }
        }
    }

    fn query_count_sync(&self, req: PhysicalRequest<'_>) -> Result<usize, StorageError> {
        validate_params(&req.params)?;
        let (plan, _) = compile_cached_kv(&req.template);
        let (params, _) = align_enum_params(&req.template, &req.params);
        let relations = self.load_relations(&plan, req.relations, &params)?;
        eval_fused_multi_count(&req.template, &params, &relations).map_err(eval_err_to_storage)
    }

    fn query_exists_sync(&self, req: PhysicalRequest<'_>) -> Result<bool, StorageError> {
        validate_params(&req.params)?;
        let (plan, _) = compile_cached_kv(&req.template);
        let (params, _) = align_enum_params(&req.template, &req.params);
        let relations = self.load_relations(&plan, req.relations, &params)?;
        eval_fused_multi_exists(&req.template, &params, &relations).map_err(eval_err_to_storage)
    }

    fn open_cursor_sync<'a>(
        self,
        req: PhysicalRequest<'_>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), StorageError>
    where
        Self: 'a,
    {
        let exact = req.exact_output_total;
        let rows = self.query_rows_sync(req)?;
        let total = exact.then_some(rows.len() as u64);
        let facts = match total {
            Some(n) => RunFacts::unknown().with_output_total(n),
            None => RunFacts::unknown(),
        };
        Ok((
            facts,
            RedbCursor {
                rows: rows.into_iter(),
                total,
            },
        ))
    }
}
