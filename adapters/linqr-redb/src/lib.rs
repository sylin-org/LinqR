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
    KvAccess, KvCompiler, KvPlan, RelationKvPlan, ResolvedKvAccess, bucket_name, compile_cached_kv,
    encode_composite_key, encode_scalar_key, kv_cache_stats, prefix_successor,
};
pub use linqr_store::{
    Dataset, Db, DriverBase, ExecutionPlan, PhysicalRequest, PlanStep, StepKind, StorageError,
    SyncDriver, Table,
};

use codec::{Entry, encode_entity};
use linqr::Queryable;
use linqr_store::{EvalError, InputDriver, InputRow, InputRows, Scalar, Schema};

use redb::{Database, ReadableTable, TableDefinition, TableHandle};
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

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
                "joining redb handles from different database instances; use locally((left, right), max_rows) to execute across database boundaries",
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

impl std::fmt::Debug for RedbDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedbDriver")
            .field(
                "entries_read",
                &self.inner.entries_read.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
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
                point_lookups: AtomicU64::new(0),
                range_scans: AtomicU64::new(0),
                full_scans: AtomicU64::new(0),
                entries_read: AtomicU64::new(0),
            }),
        })
    }
}

const SCHEMAS: TableDefinition<'static, &str, &str> = TableDefinition::new("_linqr_schemas");

fn descriptor(schema: &Schema) -> Result<String, StorageError> {
    linqr_store::schema_fingerprint(schema, "redb/frames-key-order/1", |col| col.path.join("."))
}
fn mismatch() -> StorageError {
    StorageError::unsupported(RedbRefusal::UnsupportedType(
        "missing or incompatible logical Redb schema".into(),
    ))
}

fn bind(
    txn: &redb::WriteTransaction,
    name: &str,
    schema: &Schema,
    adopt: bool,
) -> Result<(), StorageError> {
    if name == SCHEMAS.name() {
        return Err(mismatch());
    }
    let expected = descriptor(schema)?;
    let mut catalog = txn.open_table(SCHEMAS).map_err(redb_err)?;
    if let Some(actual) = catalog.get(name).map_err(redb_err)? {
        return if actual.value() == expected {
            Ok(())
        } else {
            Err(mismatch())
        };
    }
    let exists = txn
        .list_tables()
        .map_err(redb_err)?
        .any(|t| t.name() == name);
    if exists != adopt {
        return Err(mismatch());
    }
    catalog.insert(name, expected.as_str()).map_err(redb_err)?;
    Ok(())
}

impl RedbDriver {
    /// Assert the encoding of an existing native or legacy bucket after independently
    /// checking its contents and key order. Cannot overwrite a recorded binding.
    pub fn assert_schema<T: Queryable>(&self, name: &str) -> Result<(), StorageError> {
        let txn = self.inner.db.begin_write().map_err(redb_err)?;
        bind(&txn, name, T::schema(), true)?;
        txn.commit().map_err(redb_err)
    }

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
        self.remove_bucket(&bucket_name(T::schema()), Some(T::schema()))
    }

    /// Removes all rows from the named bucket.
    pub fn clear_named(&self, name: &str) -> Result<(), StorageError> {
        self.remove_bucket(name, None)
    }

    fn remove_bucket(&self, name: &str, schema: Option<&Schema>) -> Result<(), StorageError> {
        let write_txn = self.inner.db.begin_write().map_err(redb_err)?;
        {
            let def: TableDefinition<'_, &[u8], &[u8]> = TableDefinition::new(name);
            if name == SCHEMAS.name() {
                return Err(mismatch());
            }
            if let Some(expected) = schema {
                bind(&write_txn, name, expected, false)?;
            }
            write_txn.delete_table(def).map_err(redb_err)?;
            write_txn
                .open_table(SCHEMAS)
                .map_err(redb_err)?
                .remove(name)
                .map_err(redb_err)?;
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
                Vec::new()
            } else {
                let key_parts: Vec<Scalar> = schema
                    .key
                    .iter()
                    .map(|&fid| row.field_scalar(fid))
                    .collect();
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
            bind(&write_txn, name, schema, false)?;
            if replace {
                write_txn.delete_table(def).map_err(redb_err)?;
            }
            let mut table = write_txn.open_table(def).map_err(redb_err)?;
            // The write transaction serializes allocation with the insert,
            // including the first append after a reopen.
            let mut last = 0_u64;
            if schema.key.is_empty()
                && let Some((key, _)) = table.last().map_err(redb_err)?
            {
                last = u64::from_be_bytes(
                    key.value()
                        .try_into()
                        .map_err(|_| StorageError::engine("invalid keyless sequence"))?,
                );
            }
            for (key, value) in &encoded {
                let bytes;
                let k = if schema.key.is_empty() {
                    last = last
                        .checked_add(1)
                        .ok_or_else(|| StorageError::engine("keyless sequence exhausted"))?;
                    bytes = last.to_be_bytes();
                    bytes.as_slice()
                } else {
                    key.as_slice()
                };
                table.insert(k, value.as_slice()).map_err(redb_err)?;
            }
        }
        write_txn.commit().map_err(redb_err)?;
        Ok(())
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

type Bucket = redb::ReadOnlyTable<&'static [u8], &'static [u8]>;

fn checked_bucket(
    txn: &redb::ReadTransaction,
    name: &str,
    schema: &Schema,
) -> Result<Option<Bucket>, StorageError> {
    if name == SCHEMAS.name() {
        return Err(mismatch());
    }
    let def: TableDefinition<'_, &[u8], &[u8]> = TableDefinition::new(name);
    let table = match txn.open_table(def) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => {
            return Ok(None);
        }
        Err(e) => return Err(redb_err(e)),
    };
    let catalog = txn.open_table(SCHEMAS).map_err(|e| match e {
        redb::TableError::TableDoesNotExist(_) => mismatch(),
        other => redb_err(other),
    })?;
    let actual = catalog.get(name).map_err(redb_err)?.ok_or_else(mismatch)?;
    if actual.value() != descriptor(schema)? {
        return Err(mismatch());
    }
    Ok(Some(table))
}

impl RedbDriver {
    // Admission and iteration use table guards from a single snapshot.
    fn checked_buckets(
        &self,
        plan: &KvPlan,
        names: &[String],
    ) -> Result<Vec<Option<Bucket>>, StorageError> {
        let txn = self.inner.db.begin_read().map_err(redb_err)?;
        plan.relations
            .iter()
            .zip(names)
            .map(|(rel, name)| checked_bucket(&txn, name, rel.schema))
            .collect()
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

    fn explain_request(
        &self,
        mut req: PhysicalRequest<'_>,
        description: String,
    ) -> Self::Explanation {
        let (plan, cache_hit) = compile_cached_kv(req.prepare_inputs::<Self>()?);
        let mut steps = Vec::new();
        self.checked_buckets(&plan, req.relations)?;
        for rel in &plan.relations {
            let (label, kind) = match rel.resolve(&req.params) {
                ResolvedKvAccess::Empty => ("KV_EMPTY", StepKind::Index),
                ResolvedKvAccess::Points(keys) if keys.len() == 1 => {
                    ("KV_POINT_GET", StepKind::Index)
                }
                ResolvedKvAccess::Points(_) => ("KV_MULTI_POINT_GET", StepKind::Index),
                ResolvedKvAccess::Range { .. } => ("KV_RANGE_SCAN", StepKind::Index),
                ResolvedKvAccess::FullScan => ("KV_FULL_SCAN", StepKind::Scan),
            };
            steps.push(PlanStep::new(label, kind));
        }
        Ok(req.explain_inputs("redb", description, cache_hit, steps))
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Err(error)
    }
}

impl InputDriver for RedbDriver {
    fn invalid_parameter(error: EvalError) -> StorageError {
        match error {
            EvalError::NonFiniteFloat => StorageError::value(RedbRefusal::NonFiniteFloat),
            EvalError::InvalidValue(e) => StorageError::value(e),
            other => StorageError::Eval(other),
        }
    }

    fn inputs(
        &self,
        req: &mut PhysicalRequest<'_>,
    ) -> Result<Vec<InputRows<impl InputRow + 'static>>, StorageError> {
        let (plan, _) = compile_cached_kv(&req.template);
        let buckets = self.checked_buckets(&plan, req.relations)?;
        plan.relations
            .iter()
            .zip(buckets)
            .map(|(rel, table)| -> Result<Rows, StorageError> {
                let Some(table) = table else {
                    return Ok(Box::new(std::iter::empty()));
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
