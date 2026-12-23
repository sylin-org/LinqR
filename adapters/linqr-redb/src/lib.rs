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

use codec::{encode_entity, validate_params, Entry};
use linqr::{Queryable, RunFacts};
use linqr_store::{
    EvalError, FusedCursor, InputRows, PhysicalOrdering, Scalar, Schema,
};
use redb::{Database, TableDefinition};
use std::ops::Bound;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

type Rows = InputRows<Entry>;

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
    point_lookups: AtomicU64,
    range_scans: AtomicU64,
    full_scans: AtomicU64,
    entries_read: AtomicU64,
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
                point_lookups: AtomicU64::new(0),
                range_scans: AtomicU64::new(0),
                full_scans: AtomicU64::new(0),
                entries_read: AtomicU64::new(0),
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
        RedbScanStats {
            point_lookups: self.inner.point_lookups.load(Ordering::Relaxed),
            range_scans: self.inner.range_scans.load(Ordering::Relaxed),
            full_scans: self.inner.full_scans.load(Ordering::Relaxed),
            entries_read: self.inner.entries_read.load(Ordering::Relaxed),
        }
    }

    /// Resets cumulative B-tree access statistics to zero.
    pub fn reset_scan_stats(&self) {
        self.inner.point_lookups.store(0, Ordering::Relaxed);
        self.inner.range_scans.store(0, Ordering::Relaxed);
        self.inner.full_scans.store(0, Ordering::Relaxed);
        self.inner.entries_read.store(0, Ordering::Relaxed);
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

    fn inputs(&self, req: &mut PhysicalRequest<'_>) -> Result<Vec<Rows>, StorageError> {
        validate_params(&req.params)?;
        req.align_enums();
        let (plan, _) = compile_cached_kv(&req.template);
        // Every table and range owns a guard on the same read snapshot.
        let txn = self.inner.db.begin_read().map_err(redb_err)?;
        plan.relations
            .iter()
            .map(|rel| -> Result<Rows, StorageError> {
                let name = req.relations.get(usize::from(rel.slot.0)).ok_or_else(|| {
                    StorageError::engine(RedbRefusal::Storage("missing relation slot".into()))
                })?;
                let def: TableDefinition<'_, &[u8], &[u8]> = TableDefinition::new(name);
                let table = match txn.open_table(def) {
                    Ok(t) => t,
                    Err(redb::TableError::TableDoesNotExist(_)) => {
                        return Ok(Box::new(std::iter::empty()));
                    }
                    Err(e) => return Err(redb_err(e)),
                };
                let plan = plan.clone();
                let slot = usize::from(rel.slot.0);
                let access = rel.resolve(&req.params);
                let inner = Arc::clone(&self.inner);
                let entry = move |guard| {
                    inner.entries_read.fetch_add(1, Ordering::Relaxed);
                    Entry {
                        plan: plan.clone(),
                        slot,
                        guard,
                        next: Default::default(),
                    }
                };
                let (start, end) = match access {
                    ResolvedKvAccess::Empty => return Ok(Box::new(std::iter::empty())),
                    ResolvedKvAccess::Points(keys) => {
                        let inner = Arc::clone(&self.inner);
                        return Ok(Box::new(keys.into_iter().filter_map(move |key| {
                            inner.point_lookups.fetch_add(1, Ordering::Relaxed);
                            table
                                .get(key.as_slice())
                                .map_err(redb_err)
                                .transpose()
                                .map(|v| v.map(&entry))
                        })));
                    }
                    ResolvedKvAccess::Range { start, end } => {
                        self.inner.range_scans.fetch_add(1, Ordering::Relaxed);
                        (start, end)
                    }
                    ResolvedKvAccess::FullScan => {
                        self.inner.full_scans.fetch_add(1, Ordering::Relaxed);
                        (Bound::Unbounded, Bound::Unbounded)
                    }
                };
                let range = table
                    .range::<&[u8]>((bound_as_slice(&start), bound_as_slice(&end)))
                    .map_err(redb_err)?;
                Ok(Box::new(range.map(move |pair| {
                    let (_, value) = pair.map_err(redb_err)?;
                    Ok(entry(value))
                })))
            })
            .collect()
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
// DriverBase / SyncDriver implementations
// ============================================================================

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
    type Cursor<'a> = FusedCursor;

    fn query_decoded_sync<Out: linqr_store::FromRow>(
        &self,
        req: PhysicalRequest<'_>,
    ) -> Result<Vec<Out>, StorageError> {
        self.clone().open_cursor_sync(req)?.1.decode()
    }

    fn query_count_sync(&self, mut req: PhysicalRequest<'_>) -> Result<usize, StorageError> {
        let inputs = self.inputs(&mut req)?;
        req.count_inputs(inputs, eval_err_to_storage)
    }

    fn open_cursor_sync<'a>(
        self,
        mut req: PhysicalRequest<'_>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), StorageError>
    where
        Self: 'a,
    {
        let inputs = self.inputs(&mut req)?;
        req.open_inputs(inputs, eval_err_to_storage)
    }
}
