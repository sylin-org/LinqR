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
    columnar_cache_stats, compile_cached_columnar, dataset_name, ColumnStats, ColumnarCompiler,
    ColumnarPlan, RelationColumnPlan, RowGroupFilter, RowGroupStats,
};
pub use linqr_store::{
    Dataset, Db, DriverBase, ExecutionPlan, PhysicalRequest, PlanStep, StepKind, StorageError,
    SyncDriver, Table,
};

use arrow_array::RecordBatch;
use bytes::Bytes;
use codec::{
    arrow_schema_for, batches_to_parquet_bytes, decode_projected_batch, entities_to_record_batch,
    parquet_column_name, validate_params,
};
use linqr::{Decimal, Queryable, RunFacts, SyncCursor};
use linqr_store::{
    align_enum_params, eval_fused_multi_aggregate, eval_fused_multi_count,
    eval_fused_multi_exists, eval_fused_multi_projected, restore_output_enums, ColType, EvalError,
    PhysicalOrdering, Real, Scalar, Schema, TerminalDemand,
};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ProjectionMask;
use parquet::basic::SortOrder;
use parquet::file::metadata::{ParquetMetaData, RowGroupMetaData};
use parquet::file::statistics::Statistics;
use parquet::schema::types::SchemaDescriptor;
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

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
    /// The requested dataset has not been registered or written yet.
    UnknownDataset(String),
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
                "joining Parquet handles from different store instances; use .seam() to execute across store boundaries",
            ),
            ParquetRefusal::UnknownDataset(name) => {
                write!(f, "unknown Parquet dataset `{name}`")
            }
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
    MemoryParquet(Vec<Bytes>),
    /// External or directory-backed `.parquet` file path on disk.
    File(PathBuf),
    /// In-memory Arrow `RecordBatch`es registered directly without Parquet serialization.
    RecordBatches(Vec<RecordBatch>),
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

    /// Appends `rows` into the named dataset.
    pub fn insert_named<T: Queryable>(&self, name: &str, rows: &[T]) -> Result<(), StorageError> {
        self.write_rows(name, rows, false)
    }

    /// Replaces all rows in `T`'s default dataset (creating it if absent).
    pub fn replace<T: Queryable>(&self, rows: &[T]) -> Result<(), StorageError> {
        let name = dataset_name(T::schema());
        self.replace_named(&name, rows)
    }

    /// Replaces all rows in the named dataset (creating it if absent).
    pub fn replace_named<T: Queryable>(&self, name: &str, rows: &[T]) -> Result<(), StorageError> {
        self.write_rows(name, rows, true)
    }

    /// Clears all rows from `T`'s default dataset.
    pub fn clear<T: Queryable>(&self) {
        self.clear_named(&dataset_name(T::schema()));
    }

    /// Clears all rows from the named dataset.
    pub fn clear_named(&self, name: &str) {
        let mut guard = self.lock();
        guard.datasets.remove(name);
        if let Some(dir) = &guard.dir {
            let _ = std::fs::remove_file(dir.join(format!("{name}.parquet")));
        }
    }

    /// Registers an existing `.parquet` file on disk under `name` without copying it.
    pub fn register_parquet_file(&self, name: impl Into<String>, path: impl Into<PathBuf>) {
        let mut guard = self.lock();
        guard
            .datasets
            .insert(name.into(), DatasetSource::File(path.into()));
    }

    /// Registers raw Parquet file bytes in memory under `name`.
    pub fn register_parquet_bytes(&self, name: impl Into<String>, bytes: Bytes) {
        let mut guard = self.lock();
        guard
            .datasets
            .insert(name.into(), DatasetSource::MemoryParquet(vec![bytes]));
    }

    /// Registers Arrow `RecordBatch`es directly under `name`.
    pub fn register_record_batches(&self, name: impl Into<String>, batches: Vec<RecordBatch>) {
        let mut guard = self.lock();
        guard
            .datasets
            .insert(name.into(), DatasetSource::RecordBatches(batches));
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

    fn write_rows<T: Queryable>(
        &self,
        name: &str,
        rows: &[T],
        replace: bool,
    ) -> Result<(), StorageError> {
        let batch = entities_to_record_batch(rows)?;
        let arrow_schema = arrow_schema_for(T::schema());
        let (dir, row_group_size) = {
            let guard = self.lock();
            (guard.dir.clone(), guard.row_group_size)
        };

        if let Some(dir) = dir {
            let path = dir.join(format!("{name}.parquet"));
            let mut batches = Vec::new();
            if !replace && path.exists() {
                let file = File::open(&path)
                    .map_err(|e| StorageError::engine(ParquetRefusal::Io(e.to_string())))?;
                let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(|e| {
                    StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string()))
                })?;
                let reader = builder.build().map_err(|e| {
                    StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string()))
                })?;
                for existing in reader {
                    batches.push(existing.map_err(|e| {
                        StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string()))
                    })?);
                }
            }
            batches.push(batch);
            let bytes = batches_to_parquet_bytes(arrow_schema, &batches, row_group_size)?;
            std::fs::write(&path, &bytes)
                .map_err(|e| StorageError::engine(ParquetRefusal::Io(e.to_string())))?;
            let mut guard = self.lock();
            guard
                .datasets
                .insert(name.to_owned(), DatasetSource::File(path));
        } else {
            let bytes = batches_to_parquet_bytes(arrow_schema, &[batch], row_group_size)?;
            let mut guard = self.lock();
            if replace {
                guard
                    .datasets
                    .insert(name.to_owned(), DatasetSource::MemoryParquet(vec![bytes]));
            } else {
                match guard.datasets.get_mut(name) {
                    Some(DatasetSource::MemoryParquet(parts)) => parts.push(bytes),
                    _ => {
                        guard
                            .datasets
                            .insert(name.to_owned(), DatasetSource::MemoryParquet(vec![bytes]));
                    }
                }
            }
        }
        Ok(())
    }

    fn resolve_source(&self, name: &str) -> Option<DatasetSource> {
        let guard = self.lock();
        if let Some(src) = guard.datasets.get(name) {
            return Some(src.clone());
        }
        if let Some(dir) = &guard.dir {
            let path = dir.join(format!("{name}.parquet"));
            if path.exists() {
                return Some(DatasetSource::File(path));
            }
        }
        None
    }

    fn load_relations(
        &self,
        plan: &ColumnarPlan,
        relation_names: &[String],
        params: &[Scalar],
    ) -> Result<Vec<Vec<Vec<Scalar>>>, StorageError> {
        let mut all_rows = Vec::with_capacity(plan.relations.len());
        let mut delta = ParquetScanStats::default();

        for rel_plan in &plan.relations {
            let name = relation_names
                .get(rel_plan.slot.0 as usize)
                .ok_or_else(|| {
                    StorageError::engine(ParquetRefusal::UnknownDataset(format!(
                        "slot {}",
                        rel_plan.slot.0
                    )))
                })?;
            let Some(source) = self.resolve_source(name) else {
                all_rows.push(Vec::new());
                continue;
            };
            let rows = read_dataset_rows(&source, rel_plan, params, &mut delta)?;
            all_rows.push(rows);
        }

        let mut guard = self.lock();
        guard.stats.row_groups_total += delta.row_groups_total;
        guard.stats.row_groups_read += delta.row_groups_read;
        guard.stats.row_groups_skipped += delta.row_groups_skipped;
        guard.stats.columns_total += delta.columns_total;
        guard.stats.columns_read += delta.columns_read;

        Ok(all_rows)
    }
}

fn read_dataset_rows(
    source: &DatasetSource,
    rel_plan: &RelationColumnPlan,
    params: &[Scalar],
    stats: &mut ParquetScanStats,
) -> Result<Vec<Vec<Scalar>>, StorageError> {
    match source {
        DatasetSource::MemoryParquet(parts) => {
            let mut out = Vec::new();
            for bytes in parts {
                let builder = ParquetRecordBatchReaderBuilder::try_new(bytes.clone()).map_err(
                    |e| StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string())),
                )?;
                read_from_builder(builder, rel_plan, params, stats, &mut out)?;
            }
            Ok(out)
        }
        DatasetSource::File(path) => {
            let file = File::open(path)
                .map_err(|e| StorageError::engine(ParquetRefusal::Io(e.to_string())))?;
            let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(|e| {
                StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string()))
            })?;
            let mut out = Vec::new();
            read_from_builder(builder, rel_plan, params, stats, &mut out)?;
            Ok(out)
        }
        DatasetSource::RecordBatches(batches) => {
            read_record_batches(batches, rel_plan, stats)
        }
    }
}

fn read_record_batches(
    batches: &[RecordBatch],
    rel_plan: &RelationColumnPlan,
    stats: &mut ParquetScanStats,
) -> Result<Vec<Vec<Scalar>>, StorageError> {
    let schema = rel_plan.schema;
    let width = schema.columns.len();
    let mut out = Vec::new();

    for batch in batches {
        stats.row_groups_total += 1;
        stats.row_groups_read += 1;
        stats.columns_total += width as u64;
        stats.columns_read += rel_plan.demanded_columns.len() as u64;

        let num_rows = batch.num_rows();
        if num_rows == 0 {
            continue;
        }
        let start = out.len();
        out.reserve(num_rows);
        for _ in 0..num_rows {
            out.push(vec![Scalar::Null; width]);
        }
        let batch_schema = batch.schema();
        for &col_idx in &rel_plan.demanded_columns {
            let col_def = &schema.columns[col_idx];
            let col_name = parquet_column_name(col_def);
            let batch_col_idx = batch_schema.index_of(&col_name).map_err(|_| {
                StorageError::engine(ParquetRefusal::InvalidParquet(format!(
                    "RecordBatch missing expected column `{col_name}`"
                )))
            })?;
            codec::decode_column_into(
                col_def,
                col_idx,
                rel_plan.variants_for(col_idx),
                batch.column(batch_col_idx).as_ref(),
                &mut out[start..],
            )?;
        }
    }
    Ok(out)
}

fn read_from_builder<R>(
    builder: ParquetRecordBatchReaderBuilder<R>,
    rel_plan: &RelationColumnPlan,
    params: &[Scalar],
    stats: &mut ParquetScanStats,
    out: &mut Vec<Vec<Scalar>>,
) -> Result<(), StorageError>
where
    R: parquet::file::reader::ChunkReader + 'static,
{
    let schema = rel_plan.schema;
    let metadata = Arc::clone(builder.metadata());
    let parquet_schema = metadata.file_metadata().schema_descr();
    let leaf_map = map_schema_leaves(schema, parquet_schema);

    // Evaluate row-group statistics pruning on every row group before reading any data pages.
    let num_rgs = metadata.num_row_groups();
    stats.row_groups_total += num_rgs as u64;
    let mut surviving_rgs = Vec::with_capacity(num_rgs);
    let mut surviving_rows: usize = 0;

    for rg_idx in 0..num_rgs {
        let rg_meta = metadata.row_group(rg_idx);
        let keep = match &rel_plan.row_group_filter {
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
            surviving_rows += rg_meta.num_rows().max(0) as usize;
        } else {
            stats.row_groups_skipped += 1;
        }
    }

    stats.row_groups_read += surviving_rgs.len() as u64;
    stats.columns_total += (schema.columns.len() as u64) * (surviving_rgs.len() as u64);
    stats.columns_read += (rel_plan.demanded_columns.len() as u64) * (surviving_rgs.len() as u64);

    if surviving_rgs.is_empty() {
        return Ok(());
    }

    // Zero-column fast path (e.g., unfiltered COUNT(*)): do not decode any column pages.
    if rel_plan.demanded_columns.is_empty() {
        let width = schema.columns.len();
        out.reserve(surviving_rows);
        for _ in 0..surviving_rows {
            out.push(vec![Scalar::Null; width]);
        }
        return Ok(());
    }

    // Map demanded LinqR column indices to Parquet leaf indices, sorted by leaf index because
    // `ProjectionMask::leaves` emits columns in Parquet schema order.
    let mut leaf_and_col: Vec<(usize, usize)> = Vec::with_capacity(rel_plan.demanded_columns.len());
    for &col_idx in &rel_plan.demanded_columns {
        let leaf_idx = leaf_map[col_idx].ok_or_else(|| {
            StorageError::engine(ParquetRefusal::InvalidParquet(format!(
                "Parquet file missing expected column `{}`",
                parquet_column_name(&schema.columns[col_idx])
            )))
        })?;
        leaf_and_col.push((leaf_idx, col_idx));
    }
    leaf_and_col.sort_unstable_by_key(|&(leaf_idx, _)| leaf_idx);

    let leaf_indices: Vec<usize> = leaf_and_col.iter().map(|&(l, _)| l).collect();
    let projected_cols: Vec<usize> = leaf_and_col.iter().map(|&(_, c)| c).collect();

    let mask = ProjectionMask::leaves(parquet_schema, leaf_indices);
    let reader = builder
        .with_projection(mask)
        .with_row_groups(surviving_rgs)
        .build()
        .map_err(|e| StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string())))?;

    for batch_res in reader {
        let batch = batch_res
            .map_err(|e| StorageError::engine(ParquetRefusal::InvalidParquet(e.to_string())))?;
        decode_projected_batch(
            schema,
            &batch,
            &projected_cols,
            &|c| rel_plan.variants_for(c),
            out,
        )?;
    }

    Ok(())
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
            by_name
                .get(&name)
                .copied()
                .or_else(|| matches!(col.ty, ColType::Vector(_)).then(|| by_root.get(&name).copied()).flatten())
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
                    (Some(lo), Some(hi)) if lo >= 0 && hi >= 0 => {
                        (Some(Scalar::U64(lo as u64)), Some(Scalar::U64(hi as u64)), exact_both)
                    }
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
        (ColType::F64, Statistics::Float(s)) => match (s.min_opt().copied(), s.max_opt().copied())
        {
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
        },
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

fn eval_err_to_storage(err: EvalError) -> StorageError {
    match err {
        EvalError::InvalidValue(e) => StorageError::value(e),
        other => StorageError::Eval(other),
    }
}

// ============================================================================
// SyncCursor & DriverBase / SyncDriver implementations
// ============================================================================

/// Pull-based row cursor over a Parquet query result.
pub struct ParquetCursor {
    rows: std::vec::IntoIter<Vec<Scalar>>,
    total: Option<u64>,
}

impl SyncCursor for ParquetCursor {
    type Item = Vec<Scalar>;
    type Error = StorageError;

    fn output_total(&self) -> Option<u64> {
        self.total
    }

    fn next_item(&mut self) -> Result<Option<Self::Item>, Self::Error> {
        Ok(self.rows.next())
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

    fn explain_request(&self, req: PhysicalRequest<'_>, description: String) -> Self::Explanation {
        validate_params(&req.params)?;
        let (plan, cache_hit) = compile_cached_columnar(&req.template);
        // Keep step names structural (no column names or predicate operands, preserving sealed
        // mandatory scope privacy).
        let mut steps = Vec::new();
        for rel in &plan.relations {
            if rel.row_group_filter.is_some() {
                steps.push(PlanStep::new("ROW_GROUP_PRUNE", StepKind::Index));
            }
            if rel.demanded_columns.len() < rel.schema.columns.len() {
                steps.push(PlanStep::new("COLUMN_PROJECTION", StepKind::Other));
            }
            steps.push(PlanStep::new("PARQUET_SCAN", StepKind::Scan));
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
            engine: "parquet",
            logical: description,
            cache_hit,
            steps,
        })
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Err(error)
    }
}

impl SyncDriver for ParquetDriver {
    type Cursor<'a> = ParquetCursor;

    fn query_rows_sync(&self, req: PhysicalRequest<'_>) -> Result<Vec<Vec<Scalar>>, StorageError> {
        validate_params(&req.params)?;
        let (plan, _) = compile_cached_columnar(&req.template);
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
        let (plan, _) = compile_cached_columnar(&req.template);
        let (params, _) = align_enum_params(&req.template, &req.params);
        let relations = self.load_relations(&plan, req.relations, &params)?;
        eval_fused_multi_count(&req.template, &params, &relations).map_err(eval_err_to_storage)
    }

    fn query_exists_sync(&self, req: PhysicalRequest<'_>) -> Result<bool, StorageError> {
        validate_params(&req.params)?;
        let (plan, _) = compile_cached_columnar(&req.template);
        let (params, _) = align_enum_params(&req.template, &req.params);
        let relations = self.load_relations(&plan, req.relations, &params)?;
        eval_fused_multi_exists(&req.template, &params, &relations)
            .map_err(eval_err_to_storage)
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
            ParquetCursor {
                rows: rows.into_iter(),
                total,
            },
        ))
    }
}

// Keep unused-import-free metadata reference helper for external inspection if needed.
#[allow(dead_code)]
fn _assert_metadata_send(_: &ParquetMetaData) {}
