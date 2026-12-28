//! Pure-Rust Apache Parquet and Arrow `RecordBatch` adapter for LinqR.
//!
//! [`Parquet::in_memory`] and [`Parquet::open_dir`] open a [`ParquetDb`]
//! (`Db<'static, ParquetDriver>`) backed by [`linqr_store`]'s universal query, join, permit,
//! cursor, and monitor shell plus [`linqr_store::columnar`] projection and row-group pruning.

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

pub mod codec;

pub use linqr_store::columnar::{
    ColumnStats, ColumnarCompiler, ColumnarPlan, RelationColumnPlan, RowGroupFilter, RowGroupStats,
    columnar_cache_stats, compile_cached_columnar, dataset_name,
};
pub use linqr_store::{
    Dataset, Db, DriverBase, ExecutionPlan, PhysicalRequest, PlanStep, StepKind, StorageError,
    SyncDriver, Table,
};

use arrow_array::RecordBatch;
use bytes::Bytes;
use codec::{batches_to_parquet_bytes, entities_to_record_batch, parquet_column_name};

use linqr::{Decimal, Queryable};
use linqr_store::{
    ColType, EvalError, FieldId, FieldValue, InputDriver, InputRow, InputRows, Real, Scalar, Schema,
};
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ParquetRecordBatchReaderBuilder};
use parquet::basic::SortOrder;
use parquet::file::metadata::RowGroupMetaData;
use parquet::file::statistics::Statistics;
use parquet::schema::types::SchemaDescriptor;
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

type Rows = InputRows<ArrowRow>;

/// Default number of rows written per Parquet row group.
pub const DEFAULT_ROW_GROUP_SIZE: usize = 4096;

/// Why this adapter declined a query, value, or file. Travels inside a [`StorageError`] as its
/// source: `error.reason::<ParquetRefusal>()`.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParquetRefusal {
    /// Parquet / LinqR columns refuse NaN and infinite floating-point values.
    NonFiniteFloat,
    /// A column or Arrow type is unsupported or outside LinqR's representable range.
    UnsupportedType(String),
    /// The Parquet payload or Arrow RecordBatch could not be read or written.
    InvalidParquet(String),
    /// An I/O error occurred reading or writing a Parquet file on disk.
    Io(String),
    /// Attempted to join datasets from two different `Parquet` instances.
    DifferentDatabase,
}

impl std::fmt::Display for ParquetRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParquetRefusal::NonFiniteFloat => {
                f.write_str("Parquet columns cannot store or compare NaN or infinite floats")
            }
            ParquetRefusal::UnsupportedType(msg) => f.write_str(msg),
            ParquetRefusal::InvalidParquet(msg) => write!(f, "invalid Parquet data: {msg}"),
            ParquetRefusal::Io(msg) => write!(f, "Parquet I/O error: {msg}"),
            ParquetRefusal::DifferentDatabase => f.write_str(
                "joining Parquet handles from different store instances; use locally((left, right), max_rows) to execute across store boundaries",
            ),
        }
    }
}

impl std::error::Error for ParquetRefusal {}

/// Cumulative scan-pruning counters recorded by a [`Parquet`] store across queries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParquetScanStats {
    pub row_groups_total: u64,
    pub row_groups_read: u64,
    pub row_groups_skipped: u64,
    pub columns_total: u64,
    pub columns_read: u64,
}

#[derive(Clone)]
enum DatasetSource {
    /// One or more Snappy-compressed Parquet payloads held in memory.
    MemoryParquet(Vec<Bytes>, &'static Schema),
    ExternalBytes(Bytes, &'static Schema),
    /// External or directory-backed `.parquet` file path on disk.
    File(PathBuf, Option<&'static Schema>),
    /// In-memory Arrow `RecordBatch`es registered directly without Parquet serialization.
    RecordBatches(Vec<RecordBatch>, &'static Schema),
}

// Files stay open from descriptor validation through the last pull. Hold
// their checked metadata so execution cannot reopen a different generation.
enum CheckedSource {
    File(File, ArrowReaderMetadata),
    Bytes(Bytes, ArrowReaderMetadata),
    Memory(Vec<Bytes>),
    Batches(Vec<RecordBatch>),
}

impl DatasetSource {
    fn is_registration(&self) -> bool {
        matches!(
            self,
            Self::File(_, Some(_)) | Self::ExternalBytes(..) | Self::RecordBatches(..)
        )
    }

    fn check_mapping(&self, schema: &Schema) -> Result<(), StorageError> {
        match self {
            Self::MemoryParquet(_, mapped)
            | Self::ExternalBytes(_, mapped)
            | Self::RecordBatches(_, mapped)
            | Self::File(_, Some(mapped)) => check_mapping(mapped, schema),
            Self::File(_, None) => Ok(()),
        }
    }
}

fn mismatch() -> StorageError {
    StorageError::unsupported(ParquetRefusal::UnsupportedType(
        "missing or incompatible logical Parquet schema".into(),
    ))
}

fn check_mapping(actual: &Schema, expected: &Schema) -> Result<(), StorageError> {
    if !std::ptr::eq(actual, expected) && codec::descriptor(actual)? != codec::descriptor(expected)?
    {
        return Err(mismatch());
    }
    Ok(())
}

fn check_metadata(
    arrow: &arrow_schema::Schema,
    expected: &Schema,
    external: bool,
) -> Result<(), StorageError> {
    match arrow.metadata().get(codec::FINGERPRINT) {
        None if external => Ok(()),
        Some(actual) if *actual == codec::descriptor(expected)? => Ok(()),
        _ => Err(mismatch()),
    }
}

fn checked_footer<R: parquet::file::reader::ChunkReader + 'static>(
    source: &R,
    schema: &Schema,
    external: bool,
) -> Result<ArrowReaderMetadata, StorageError> {
    let footer = ArrowReaderMetadata::load(source, Default::default()).map_err(invalid)?;
    check_metadata(footer.schema(), schema, external)?;
    Ok(footer)
}

struct StoreState {
    dir: Option<PathBuf>,
    row_group_size: usize,
    datasets: HashMap<String, DatasetSource>,
    stats: ParquetScanStats,
}

/// Pure-Rust Apache Parquet and Arrow `RecordBatch` driver implementing [`SyncDriver`].
#[derive(Clone)]
pub struct ParquetDriver {
    state: Arc<Mutex<StoreState>>,
    writes: Arc<Mutex<()>>,
}

impl std::fmt::Debug for ParquetDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParquetDriver")
            .field(
                "datasets",
                &self.state.try_lock().ok().map(|state| state.datasets.len()),
            )
            .finish_non_exhaustive()
    }
}

/// [`Db`] handle backed by [`ParquetDriver`].
pub type ParquetDb = Db<'static, ParquetDriver>;

/// Entry point for opening in-memory or directory-backed Apache Parquet stores.
pub struct Parquet;

impl Parquet {
    /// Opens an empty in-memory Parquet store.
    pub fn in_memory() -> ParquetDb {
        Self::with_row_group_size(DEFAULT_ROW_GROUP_SIZE)
    }

    /// Opens an empty in-memory Parquet store with a custom maximum row-group size.
    pub fn with_row_group_size(row_group_size: usize) -> ParquetDb {
        Db::new(ParquetDriver {
            writes: Arc::new(Mutex::new(())),
            state: Arc::new(Mutex::new(StoreState {
                dir: None,
                row_group_size: row_group_size.max(1),
                datasets: HashMap::new(),
                stats: ParquetScanStats::default(),
            })),
        })
    }

    /// Opens a directory-backed Parquet store. Each dataset is stored as `<name>.parquet` inside
    /// `dir` (creating `dir` if it does not yet exist).
    /// Use one writer per directory. Clones share a write lock and registrations.
    /// Independent opens and processes require external coordination.
    pub fn open_dir(dir: impl AsRef<Path>) -> Result<ParquetDb, StorageError> {
        Self::open_dir_with_row_group_size(dir, DEFAULT_ROW_GROUP_SIZE)
    }

    /// Opens a directory-backed Parquet store with a custom maximum row-group size.
    pub fn open_dir_with_row_group_size(
        dir: impl AsRef<Path>,
        row_group_size: usize,
    ) -> Result<ParquetDb, StorageError> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)
            .map_err(|e| StorageError::engine(ParquetRefusal::Io(e.to_string())))?;
        Ok(Db::new(ParquetDriver {
            writes: Arc::new(Mutex::new(())),
            state: Arc::new(Mutex::new(StoreState {
                dir: Some(dir),
                row_group_size: row_group_size.max(1),
                datasets: HashMap::new(),
                stats: ParquetScanStats::default(),
            })),
        }))
    }
}

impl ParquetDriver {
    /// Appends `rows` into `T`'s default dataset ([`dataset_name`]).
    pub fn insert<T: Queryable>(&self, rows: &[T]) -> Result<(), StorageError> {
        let name = dataset_name(T::schema());
        self.insert_named(&name, rows)
    }

    /// Appends to a managed dataset. External file and batch bindings require explicit replacement.
    /// Writes are serialized across clones of this driver.
    pub fn insert_named<T: Queryable>(&self, name: &str, rows: &[T]) -> Result<(), StorageError> {
        self.write_rows(name, rows, false)
    }

    /// Replaces all rows in `T`'s default dataset (creating it if absent).
    pub fn replace<T: Queryable>(&self, rows: &[T]) -> Result<(), StorageError> {
        let name = dataset_name(T::schema());
        self.replace_named(&name, rows)
    }

    /// Replaces all rows in the named dataset (creating it if absent).
    /// If a registration shadows a directory entry, detach it with [`Self::unregister_named`] first.
    pub fn replace_named<T: Queryable>(&self, name: &str, rows: &[T]) -> Result<(), StorageError> {
        self.write_rows(name, rows, true)
    }

    /// Clears all rows from `T`'s default dataset.
    pub fn clear<T: Queryable>(&self) -> Result<(), StorageError> {
        self.remove_dataset(&dataset_name(T::schema()), Some(T::schema()))
    }

    /// Detach an external registration across all clones, returning whether it existed.
    /// Leaves managed data intact. A shadowed directory file becomes visible again.
    pub fn unregister_named(&self, name: &str) -> bool {
        let _write = self.lock_writes();
        let mut guard = self.lock();
        if guard
            .datasets
            .get(name)
            .is_some_and(DatasetSource::is_registration)
        {
            guard.datasets.remove(name);
            return true;
        }
        false
    }

    /// Clear a managed dataset or detach a registration. If both exist, refuse
    /// until the caller explicitly detaches the registration with [`Self::unregister_named`].
    pub fn clear_named(&self, name: &str) -> Result<(), StorageError> {
        self.remove_dataset(name, None)
    }

    fn remove_dataset(&self, name: &str, expected: Option<&Schema>) -> Result<(), StorageError> {
        let _write = self.lock_writes();
        let (dir, registered) = {
            let guard = self.lock();
            let source = guard.datasets.get(name);
            if let (Some(schema), Some(source)) = (expected, source) {
                source.check_mapping(schema)?;
            }
            (
                guard.dir.clone(),
                source.is_some_and(DatasetSource::is_registration),
            )
        };
        if let Some(dir) = dir {
            let path = dir.join(format!("{name}.parquet"));
            if registered {
                require_vacant(&path)?;
                self.lock().datasets.remove(name);
                return Ok(());
            }
            if let Some(schema) = expected
                && let Some(file) = open_managed(&path)?
            {
                checked_footer(&file, schema, false)?;
            }
            match std::fs::remove_file(path) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(io_error(e)),
            }
        }
        self.lock().datasets.remove(name);
        Ok(())
    }

    /// Registers an existing `.parquet` file on disk under `name` without copying it.
    pub fn register_parquet_file<T: Queryable>(
        &self,
        name: impl Into<String>,
        path: impl Into<PathBuf>,
    ) {
        let _write = self.lock_writes();
        let mut guard = self.lock();
        guard.datasets.insert(
            name.into(),
            DatasetSource::File(path.into(), Some(T::schema())),
        );
    }

    /// Registers raw Parquet file bytes in memory under `name`.
    pub fn register_parquet_bytes<T: Queryable>(&self, name: impl Into<String>, bytes: Bytes) {
        let _write = self.lock_writes();
        let mut guard = self.lock();
        guard.datasets.insert(
            name.into(),
            DatasetSource::ExternalBytes(bytes, T::schema()),
        );
    }

    /// Registers Arrow `RecordBatch`es directly under `name`.
    pub fn register_record_batches<T: Queryable>(
        &self,
        name: impl Into<String>,
        batches: Vec<RecordBatch>,
    ) {
        let _write = self.lock_writes();
        let mut guard = self.lock();
        guard.datasets.insert(
            name.into(),
            DatasetSource::RecordBatches(batches, T::schema()),
        );
    }

    /// Returns cumulative row-group and column pruning counters recorded by this store.
    pub fn scan_stats(&self) -> ParquetScanStats {
        self.lock().stats
    }

    /// Resets cumulative scan-pruning counters to zero.
    pub fn reset_scan_stats(&self) {
        self.lock().stats = ParquetScanStats::default();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StoreState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_writes(&self) -> std::sync::MutexGuard<'_, ()> {
        self.writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_rows<T: Queryable>(
        &self,
        name: &str,
        rows: &[T],
        replace: bool,
    ) -> Result<(), StorageError> {
        let batch = entities_to_record_batch(rows)?;
        let arrow_schema = batch.schema();
        let _write = self.lock_writes();
        let (dir, row_group_size, registered) = {
            let guard = self.lock();
            let source = guard.datasets.get(name);
            let registered = source.is_some_and(DatasetSource::is_registration);
            if registered && !replace {
                return Err(StorageError::unsupported(
                    "cannot append into an external registration, copy into a managed dataset",
                ));
            }
            if let Some(source) = source
                && !registered
            {
                source.check_mapping(T::schema())?;
            }
            (guard.dir.clone(), guard.row_group_size, registered)
        };

        if let Some(dir) = dir {
            let path = dir.join(format!("{name}.parquet"));
            let mut batches = Vec::new();
            if registered {
                require_vacant(&path)?;
            } else if let Some(file) = open_managed(&path)? {
                let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(|e| {
                    StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string()))
                })?;
                check_metadata(builder.schema(), T::schema(), false)?;
                if !replace {
                    let reader = builder.build().map_err(|e| {
                        StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string()))
                    })?;
                    for existing in reader {
                        batches.push(existing.map_err(|e| {
                            StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string()))
                        })?);
                    }
                }
            }
            batches.push(batch);
            let bytes = batches_to_parquet_bytes(arrow_schema, &batches, row_group_size)?;
            let io = |e: std::io::Error| StorageError::engine(ParquetRefusal::Io(e.to_string()));
            let mut tmp =
                tempfile::NamedTempFile::new_in(path.parent().unwrap_or(&dir)).map_err(io)?;
            std::io::Write::write_all(&mut tmp, &bytes).map_err(io)?;
            if registered {
                tmp.persist_noclobber(&path)
            } else {
                tmp.persist(&path)
            }
            .map_err(|e| io(e.error))?;
            // Managed files are always resolved from the directory. A successful
            // replacement supersedes any explicit registration under this name.
            self.lock().datasets.remove(name);
        } else {
            let bytes = batches_to_parquet_bytes(arrow_schema, &[batch], row_group_size)?;
            let mut guard = self.lock();
            if replace {
                guard.datasets.insert(
                    name.to_owned(),
                    DatasetSource::MemoryParquet(vec![bytes], T::schema()),
                );
            } else {
                match guard.datasets.get_mut(name) {
                    Some(DatasetSource::MemoryParquet(parts, _)) => parts.push(bytes),
                    _ => {
                        guard.datasets.insert(
                            name.to_owned(),
                            DatasetSource::MemoryParquet(vec![bytes], T::schema()),
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn resolve_source<R>(&self, name: &str, visit: impl FnOnce(&DatasetSource) -> R) -> Option<R> {
        let guard = self.lock();
        if let Some(src) = guard.datasets.get(name) {
            return Some(visit(src));
        }
        if let Some(dir) = &guard.dir {
            let path = dir.join(format!("{name}.parquet"));
            return Some(visit(&DatasetSource::File(path, None)));
        }
        None
    }

    fn checked_sources(
        &self,
        plan: &ColumnarPlan,
        names: &[String],
    ) -> Result<Vec<Option<CheckedSource>>, StorageError> {
        plan.relations
            .iter()
            .zip(names)
            .map(|(rel, name)| self.checked_source(name, rel.schema))
            .collect()
    }

    fn checked_source(
        &self,
        name: &str,
        schema: &Schema,
    ) -> Result<Option<CheckedSource>, StorageError> {
        let Some(source) = self.resolve_source(name, Clone::clone) else {
            return Ok(None);
        };
        source.check_mapping(schema)?;
        Ok(Some(match source {
            DatasetSource::File(path, mapped) => {
                let file = if mapped.is_some() {
                    File::open(path).map_err(io_error)?
                } else if let Some(file) = open_managed(&path)? {
                    file
                } else {
                    return Ok(None);
                };
                let footer = checked_footer(&file, schema, mapped.is_some())?;
                CheckedSource::File(file, footer)
            }
            DatasetSource::RecordBatches(batches, _) => {
                for batch in &batches {
                    check_metadata(batch.schema().as_ref(), schema, true)?;
                }
                CheckedSource::Batches(batches)
            }
            DatasetSource::ExternalBytes(bytes, _) => {
                let footer = checked_footer(&bytes, schema, true)?;
                CheckedSource::Bytes(bytes, footer)
            }
            // Only this driver can produce these parts. The mapping above
            // covers all of them. Load individual footers as the scan advances.
            DatasetSource::MemoryParquet(parts, _) => CheckedSource::Memory(parts),
        }))
    }

    fn visit(&self, rel: &RelationColumnPlan) {
        let stats = &mut self.lock().stats;
        stats.row_groups_read += 1;
        stats.columns_total += rel.schema.columns.len() as u64;
        stats.columns_read += rel.demanded_columns.len() as u64;
    }

    fn parquet_rows<R: parquet::file::reader::ChunkReader + 'static>(
        &self,
        source: impl Fn() -> Result<R, StorageError> + Send + 'static,
        rel_plan: Arc<RelationColumnPlan>,
        footer: ArrowReaderMetadata,
        params: &[Scalar],
    ) -> Result<Rows, StorageError> {
        let metadata = footer.metadata();
        let schema = rel_plan.schema;
        let parquet_schema = metadata.file_metadata().schema_descr();
        let leaf_map = map_schema_leaves(schema, parquet_schema);

        // Evaluate row-group statistics pruning on every row group before reading any data pages.
        let num_rgs = metadata.num_row_groups();
        let mut surviving_rgs = Vec::with_capacity(num_rgs);
        for rg_idx in 0..num_rgs {
            let rg_meta = metadata.row_group(rg_idx);
            let keep = match &rel_plan.access {
                None => rg_meta.num_rows() > 0,
                Some(filter) => {
                    let rg_stats = ParquetRowGroupStats {
                        schema,
                        rg_meta,
                        parquet_schema,
                        leaf_map: &leaf_map,
                    };
                    filter.may_match(schema, params, &rg_stats)
                }
            };
            if keep {
                surviving_rgs.push(rg_idx);
            }
        }
        {
            let stats = &mut self.lock().stats;
            stats.row_groups_total += num_rgs as u64;
            stats.row_groups_skipped += (num_rgs - surviving_rgs.len()) as u64;
        }
        let driver = self.clone();
        if surviving_rgs.is_empty() || rel_plan.demanded_columns.is_empty() {
            // Count from the footer without opening a page.
            let batch = Arc::new(InputBatch {
                plan: rel_plan,
                columns: Vec::new(),
            });
            return Ok(Box::new(surviving_rgs.into_iter().flat_map(move |index| {
                driver.visit(&batch.plan);
                let n = footer.metadata().row_group(index).num_rows().max(0) as usize;
                batch.clone().rows(n)
            })));
        }
        let leaves = rel_plan
            .demanded_columns
            .iter()
            .map(|&idx| {
                leaf_map[idx].ok_or_else(|| {
                    invalid(format!(
                        "Parquet file missing expected column '{}'",
                        parquet_column_name(&schema.columns[idx])
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mask = ProjectionMask::leaves(parquet_schema, leaves);
        // Share the footer and projection. Open each reader only if the previous group ran out.
        Ok(Box::new(surviving_rgs.into_iter().flat_map(move |index| {
            let read = || -> Result<Rows, StorageError> {
                let reader =
                    ParquetRecordBatchReaderBuilder::new_with_metadata(source()?, footer.clone())
                        .with_projection(mask.clone())
                        .with_row_groups(vec![index])
                        .build()
                        .map_err(invalid)?;
                driver.visit(&rel_plan);
                let rel = rel_plan.clone();
                Ok(Box::new(reader.flat_map(move |batch| {
                    rows_or_error(
                        batch
                            .map_err(invalid)
                            .and_then(|b| batch_rows(b, rel.clone())),
                    )
                })))
            };
            rows_or_error(read())
        })))
    }
}

// Check the directory entry itself, including dangling links. A registration
// gives no authority to remove or overwrite anything at this path.
fn require_vacant(path: &Path) -> Result<(), StorageError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Err(StorageError::unsupported(
            "external registration shadows a Parquet path, call unregister_named first",
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_error(e)),
    }
}

// An absent managed name is empty. Explicit registrations require the file.
fn open_managed(path: &Path) -> Result<Option<File>, StorageError> {
    match File::open(path) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(e)),
    }
}

fn io_error(e: std::io::Error) -> StorageError {
    StorageError::engine(ParquetRefusal::Io(e.to_string()))
}

fn invalid(e: impl ToString) -> StorageError {
    StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string()))
}

fn rows_or_error(rows: Result<Rows, StorageError>) -> Rows {
    rows.unwrap_or_else(|e| Box::new(std::iter::once(Err(e))))
}

fn batch_rows(batch: RecordBatch, rel: Arc<RelationColumnPlan>) -> Result<Rows, StorageError> {
    let n = batch.num_rows();
    if n == 0 {
        return Ok(Box::new(std::iter::empty()));
    }
    let columns = rel
        .demanded_columns
        .iter()
        .map(|&idx| {
            let name = parquet_column_name(&rel.schema.columns[idx]);
            let arr = batch
                .column_by_name(&name)
                .ok_or_else(|| invalid(format!("RecordBatch missing expected column '{name}'")))?;
            Ok(arr.clone())
        })
        .collect::<Result<Vec<_>, StorageError>>()?;
    Ok(Box::new(
        Arc::new(InputBatch { plan: rel, columns }).rows(n),
    ))
}

struct InputBatch {
    plan: Arc<RelationColumnPlan>,
    columns: Vec<arrow_array::ArrayRef>,
}

impl InputBatch {
    fn rows(self: Arc<Self>, n: usize) -> impl Iterator<Item = Result<ArrowRow, StorageError>> {
        (0..n).map(move |index| {
            Ok(ArrowRow {
                batch: self.clone(),
                index,
            })
        })
    }
}

struct ArrowRow {
    batch: Arc<InputBatch>,
    index: usize,
}

impl InputRow for ArrowRow {
    fn read(&self, field: FieldId) -> Result<FieldValue<'_>, StorageError> {
        let plan = &self.batch.plan;
        let idx = usize::from(field.0);
        let pos = plan
            .demanded_columns
            .binary_search(&idx)
            .expect("projected Arrow field");
        let arr = &self.batch.columns[pos];
        codec::decode_cell(
            &plan.schema.columns[idx],
            plan.variants_for(idx),
            arr.as_ref(),
            self.index,
        )
    }
}

fn map_schema_leaves(schema: &Schema, parquet_schema: &SchemaDescriptor) -> Vec<Option<usize>> {
    let mut by_name: HashMap<String, usize> = HashMap::with_capacity(parquet_schema.num_columns());
    let mut by_root: HashMap<String, usize> = HashMap::with_capacity(parquet_schema.num_columns());
    for i in 0..parquet_schema.num_columns() {
        let col = parquet_schema.column(i);
        by_name.insert(col.path().string(), i);
        if let Some(first) = col.path().parts().first() {
            by_root.entry(first.clone()).or_insert(i);
        }
    }
    schema
        .columns
        .iter()
        .map(|col| {
            let name = parquet_column_name(col);
            by_name.get(&name).copied().or_else(|| {
                matches!(col.ty, ColType::Vector(_) | ColType::Array(_))
                    .then(|| by_root.get(&name).copied())
                    .flatten()
            })
        })
        .collect()
}

struct ParquetRowGroupStats<'a> {
    schema: &'static Schema,
    rg_meta: &'a RowGroupMetaData,
    parquet_schema: &'a SchemaDescriptor,
    leaf_map: &'a [Option<usize>],
}

impl RowGroupStats for ParquetRowGroupStats<'_> {
    fn row_count(&self) -> u64 {
        self.rg_meta.num_rows().max(0) as u64
    }

    fn column_stats(&self, col_idx: usize) -> Option<ColumnStats> {
        let leaf_idx = (*self.leaf_map.get(col_idx)?)?;
        let col_def = self.schema.columns.get(col_idx)?;
        let col_chunk = self.rg_meta.column(leaf_idx);
        let stats = col_chunk.statistics()?;
        let row_count = self.row_count();
        let null_count = stats.null_count_opt();
        let col_descr = self.parquet_schema.column(leaf_idx);

        let (min, max, exact_bounds) = extract_typed_bounds(col_def.ty, &col_descr, stats);
        Some(ColumnStats {
            row_count,
            null_count,
            min,
            max,
            exact_bounds,
        })
    }
}

fn extract_typed_bounds(
    ty: ColType,
    col_descr: &parquet::schema::types::ColumnDescriptor,
    stats: &Statistics,
) -> (Option<Scalar>, Option<Scalar>, bool) {
    let exact_min = stats.min_is_exact();
    let exact_max = stats.max_is_exact();
    let exact_both = exact_min && exact_max;

    match (ty, stats) {
        (ColType::Bool, Statistics::Boolean(s)) => (
            s.min_opt().copied().map(Scalar::Bool),
            s.max_opt().copied().map(Scalar::Bool),
            exact_both,
        ),
        (ColType::I64, Statistics::Int64(s)) => (
            s.min_opt().copied().map(Scalar::I64),
            s.max_opt().copied().map(Scalar::I64),
            exact_both,
        ),
        (ColType::I64, Statistics::Int32(s)) => (
            s.min_opt().copied().map(|v| Scalar::I64(i64::from(v))),
            s.max_opt().copied().map(|v| Scalar::I64(i64::from(v))),
            exact_both,
        ),
        (ColType::U64, Statistics::Int64(s)) => {
            if col_descr.sort_order() == SortOrder::UNSIGNED {
                let min = s.min_bytes_opt().and_then(|b| {
                    let arr: [u8; 8] = b.try_into().ok()?;
                    Some(Scalar::U64(u64::from_le_bytes(arr)))
                });
                let max = s.max_bytes_opt().and_then(|b| {
                    let arr: [u8; 8] = b.try_into().ok()?;
                    Some(Scalar::U64(u64::from_le_bytes(arr)))
                });
                (min, max, exact_both)
            } else {
                // Signed order only matches unsigned order when both bounds are non-negative.
                match (s.min_opt().copied(), s.max_opt().copied()) {
                    (Some(lo), Some(hi)) if lo >= 0 && hi >= 0 => (
                        Some(Scalar::U64(lo as u64)),
                        Some(Scalar::U64(hi as u64)),
                        exact_both,
                    ),
                    _ => (None, None, false),
                }
            }
        }
        (ColType::U64, Statistics::Int32(s)) => {
            if col_descr.sort_order() == SortOrder::UNSIGNED {
                let min = s.min_bytes_opt().and_then(|b| {
                    let arr: [u8; 4] = b.try_into().ok()?;
                    Some(Scalar::U64(u64::from(u32::from_le_bytes(arr))))
                });
                let max = s.max_bytes_opt().and_then(|b| {
                    let arr: [u8; 4] = b.try_into().ok()?;
                    Some(Scalar::U64(u64::from(u32::from_le_bytes(arr))))
                });
                (min, max, exact_both)
            } else {
                (None, None, false)
            }
        }
        (ColType::F64, Statistics::Double(s)) => match (s.min_opt().copied(), s.max_opt().copied())
        {
            (Some(lo), Some(hi)) if lo.is_finite() && hi.is_finite() => (
                Some(Scalar::F64(Real(if lo == 0.0 { 0.0 } else { lo }))),
                Some(Scalar::F64(Real(if hi == 0.0 { 0.0 } else { hi }))),
                exact_both,
            ),
            _ => (None, None, false),
        },
        (ColType::F64, Statistics::Float(s)) => {
            match (s.min_opt().copied(), s.max_opt().copied()) {
                (Some(lo), Some(hi)) if lo.is_finite() && hi.is_finite() => {
                    let lo = f64::from(lo);
                    let hi = f64::from(hi);
                    (
                        Some(Scalar::F64(Real(if lo == 0.0 { 0.0 } else { lo }))),
                        Some(Scalar::F64(Real(if hi == 0.0 { 0.0 } else { hi }))),
                        exact_both,
                    )
                }
                _ => (None, None, false),
            }
        }
        (ColType::Decimal, Statistics::FixedLenByteArray(s)) => {
            let min = s
                .min_bytes_opt()
                .and_then(|b| <[u8; 24]>::try_from(b).ok())
                .and_then(Decimal::from_ordered_bytes)
                .map(Scalar::Decimal);
            let max = s
                .max_bytes_opt()
                .and_then(|b| <[u8; 24]>::try_from(b).ok())
                .and_then(Decimal::from_ordered_bytes)
                .map(Scalar::Decimal);
            (min, max, exact_both)
        }
        (ColType::Text | ColType::Sym, Statistics::ByteArray(s)) => {
            let min = s
                .min_bytes_opt()
                .and_then(|b| std::str::from_utf8(b).ok())
                .map(|v| Scalar::Str(v.to_owned()));
            let max = s
                .max_bytes_opt()
                .and_then(|b| std::str::from_utf8(b).ok())
                .map(|v| Scalar::Str(v.to_owned()));
            (min, max, exact_both)
        }
        (ColType::Bytes, Statistics::ByteArray(s)) => (
            s.min_bytes_opt().map(|b| Scalar::Bytes(b.to_vec())),
            s.max_bytes_opt().map(|b| Scalar::Bytes(b.to_vec())),
            exact_both,
        ),
        (ColType::Timestamp, Statistics::Int64(s)) => {
            // Only prune when stored in Parquet as microsecond timestamps.
            let is_micros = matches!(
                col_descr.logical_type_ref(),
                Some(parquet::basic::LogicalType::Timestamp(t))
                    if t.unit == parquet::basic::TimeUnit::MICROS
            );
            if is_micros {
                (
                    s.min_opt().copied().map(Scalar::Timestamp),
                    s.max_opt().copied().map(Scalar::Timestamp),
                    exact_both,
                )
            } else {
                (None, None, false)
            }
        }
        (ColType::Duration, Statistics::Int64(s)) => (
            s.min_opt().copied().map(Scalar::Duration),
            s.max_opt().copied().map(Scalar::Duration),
            exact_both,
        ),
        (ColType::Date, Statistics::Int32(s)) => (
            s.min_opt().copied().map(Scalar::Date),
            s.max_opt().copied().map(Scalar::Date),
            exact_both,
        ),
        (ColType::Uuid, Statistics::FixedLenByteArray(s)) => {
            let min = s
                .min_bytes_opt()
                .and_then(|b| <[u8; 16]>::try_from(b).ok())
                .map(|arr| Scalar::Uuid(u128::from_be_bytes(arr)));
            let max = s
                .max_bytes_opt()
                .and_then(|b| <[u8; 16]>::try_from(b).ok())
                .map(|arr| Scalar::Uuid(u128::from_be_bytes(arr)));
            (min, max, exact_both)
        }
        _ => (None, None, false),
    }
}

impl DriverBase for ParquetDriver {
    type Family = linqr::SyncAdapter;
    type Explanation = Result<ExecutionPlan, StorageError>;

    fn default_relation_name(&self, schema: &'static Schema) -> String {
        dataset_name(schema)
    }

    fn same_database(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }

    fn cross_database_error() -> StorageError {
        StorageError::unsupported(ParquetRefusal::DifferentDatabase)
    }

    fn explain_request(
        &self,
        mut req: PhysicalRequest<'_>,
        description: String,
    ) -> Self::Explanation {
        let (plan, cache_hit) = compile_cached_columnar(req.prepare_inputs::<Self>()?);
        // Keep step names structural (no column names or predicate operands, preserving sealed
        // mandatory scope privacy).
        let mut steps = Vec::new();
        let sources = self.checked_sources(&plan, req.relations)?;
        for (rel, source) in plan.relations.iter().zip(sources) {
            let Some(source) = source else {
                steps.push(PlanStep::new("EMPTY", StepKind::Other));
                continue;
            };
            let arrow = matches!(source, CheckedSource::Batches(_));
            if !arrow && rel.access.is_some() {
                steps.push(PlanStep::new("ROW_GROUP_PRUNE", StepKind::Index));
            }
            if rel.demanded_columns.len() < rel.schema.columns.len() {
                steps.push(PlanStep::new("COLUMN_PROJECTION", StepKind::Other));
            }
            steps.push(PlanStep::new(
                if arrow { "ARROW_SCAN" } else { "PARQUET_SCAN" },
                StepKind::Scan,
            ));
        }
        Ok(req.explain_inputs("parquet", description, cache_hit, steps))
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Err(error)
    }
}

impl InputDriver for ParquetDriver {
    fn invalid_parameter(error: EvalError) -> StorageError {
        match error {
            EvalError::NonFiniteFloat => StorageError::value(ParquetRefusal::NonFiniteFloat),
            EvalError::InvalidValue(e) => StorageError::value(e),
            other => StorageError::Eval(other),
        }
    }

    fn inputs(
        &self,
        req: &mut PhysicalRequest<'_>,
    ) -> Result<Vec<InputRows<impl InputRow + 'static>>, StorageError> {
        let (plan, _) = compile_cached_columnar(&req.template);
        let sources = self.checked_sources(&plan, req.relations)?;
        plan.relations
            .iter()
            .zip(sources)
            .map(|(rel, source)| -> Result<Rows, StorageError> {
                let driver = self.clone();
                let rel = Arc::new(rel.clone());
                Ok(match source {
                    None => Box::new(std::iter::empty()) as Rows,
                    Some(CheckedSource::Batches(batches)) => {
                        self.lock().stats.row_groups_total += batches.len() as u64;
                        Box::new(batches.into_iter().flat_map(move |batch| {
                            driver.visit(&rel);
                            rows_or_error(batch_rows(batch, rel.clone()))
                        }))
                    }
                    Some(CheckedSource::Bytes(bytes, footer)) => {
                        driver.parquet_rows(move || Ok(bytes.clone()), rel, footer, &req.params)?
                    }
                    Some(CheckedSource::Memory(parts)) => {
                        let params = req.params.to_vec();
                        Box::new(parts.into_iter().flat_map(move |bytes| {
                            rows_or_error(checked_footer(&bytes, rel.schema, false).and_then(
                                |footer| {
                                    driver.parquet_rows(
                                        move || Ok(bytes.clone()),
                                        rel.clone(),
                                        footer,
                                        &params,
                                    )
                                },
                            ))
                        }))
                    }
                    Some(CheckedSource::File(file, footer)) => driver.parquet_rows(
                        move || file.try_clone().map_err(io_error),
                        rel,
                        footer,
                        &req.params,
                    )?,
                })
            })
            .collect()
    }
}
