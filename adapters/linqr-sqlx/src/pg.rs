//! Live PostgreSQL execution over [`sqlx::PgPool`], sharing value-free [`CompiledRelational`]
//! templates via [`ArtifactCache`] across single-table queries, `.with(..)` / `.without(..)`
//! semi-joins, projected `.join(..)` streams, server-side `GROUP BY` / `.distinct()` /
//! `.summarize(..)`, watched runs, and asynchronous pagers.

use crate::{
    map_shape_refusal, map_value_issue, push_postgres_chunks, PostgresChunkCompiler, SqlxRefusal,
    POSTGRES_CACHE,
};
use linqr::cardinality::{Cardinality, CardinalitySource};
use linqr::group::{AggregateSource, SumTotal};
use linqr::join::JoinedTreeSource;
use linqr::paging::{AsyncPager, AsyncRows, OpenRows, PagingSource};
use linqr::query::IntoFilter;
use linqr::watch::{Progress, RunFacts, WatchSource, Watcher};
use linqr::{Decimal, Filter, LinqSource, Plan, Queryable};
use linqr_relational::{
    bind_relational_params, check_relational_scalar, column_name, compile_relational, quote_ident,
    table_name, CompiledRelational, RelationalDialect,
};
use linqr_storage::*;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use std::future::{poll_fn, Future};
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

struct PostgresCountedCompiler;
impl PlanCompiler for PostgresCountedCompiler {
    type Artifact = CompiledRelational;
    type Refusal = SqlxRefusal;

    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal> {
        compile_relational(template, RelationalDialect::Postgres, true).map_err(map_shape_refusal)
    }
}

static POSTGRES_COUNTED_CACHE: ArtifactCache<CompiledRelational> = ArtifactCache::new();

fn compile_cached_pg(
    tpl: &PhysicalTemplate,
) -> Result<(Arc<CompiledRelational>, bool), SqlxRefusal> {
    POSTGRES_CACHE.get_or_compile::<PostgresChunkCompiler>(tpl)
}

fn compile_cached_counted_pg(
    tpl: &PhysicalTemplate,
) -> Result<(Arc<CompiledRelational>, bool), SqlxRefusal> {
    POSTGRES_COUNTED_CACHE.get_or_compile::<PostgresCountedCompiler>(tpl)
}

fn map_sqlx_error(err: sqlx::Error) -> StorageError {
    if let sqlx::Error::Database(ref db_err) = err {
        match db_err.code().as_deref() {
            Some("22012") => return EvalError::DivisionByZero.into(),
            Some("22003") => return EvalError::ArithmeticOverflow.into(),
            _ => {}
        }
    }
    StorageError::engine(err)
}

fn decode_pg_cell(row: &PgRow, idx: usize, ty: ValueType) -> Result<Scalar, StorageError> {
    match ty.kind {
        ValueKind::Null => Ok(Scalar::Null),
        ValueKind::Bool => {
            let v: Option<bool> = row.try_get(idx).map_err(map_sqlx_error)?;
            Ok(v.map_or(Scalar::Null, Scalar::Bool))
        }
        ValueKind::I64 => {
            let v: Option<i64> = row.try_get(idx).map_err(map_sqlx_error)?;
            Ok(v.map_or(Scalar::Null, Scalar::I64))
        }
        ValueKind::U64 => {
            let v: Option<i64> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Ok(Scalar::Null),
                Some(n) if n >= 0 => Ok(Scalar::U64(n as u64)),
                Some(n) => Err(StorageError::engine(format!(
                    "negative PostgreSQL integer {n} cannot decode into unsigned column"
                ))),
            }
        }
        ValueKind::F64 => {
            let v: Option<f64> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Ok(Scalar::Null),
                Some(f) if !f.is_finite() => Err(StorageError::value(SqlxRefusal::NonFiniteFloat)),
                Some(f) => Ok(Scalar::F64(Real(if f == 0.0 { 0.0 } else { f }))),
            }
        }
        ValueKind::Str => {
            let v: Option<String> = row.try_get(idx).map_err(map_sqlx_error)?;
            Ok(v.map_or(Scalar::Null, Scalar::Str))
        }
        ValueKind::Bytes => {
            let v: Option<Vec<u8>> = row.try_get(idx).map_err(map_sqlx_error)?;
            Ok(v.map_or(Scalar::Null, Scalar::Bytes))
        }
        ValueKind::Timestamp => {
            let v: Option<i64> = row.try_get(idx).map_err(map_sqlx_error)?;
            Ok(v.map_or(Scalar::Null, Scalar::Timestamp))
        }
        ValueKind::Date => {
            let v: Option<i64> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Ok(Scalar::Null),
                Some(n) => i32::try_from(n)
                    .map(Scalar::Date)
                    .map_err(|_| StorageError::engine(format!("PostgreSQL date {n} out of i32 range"))),
            }
        }
        ValueKind::Uuid => {
            let v: Option<Vec<u8>> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Ok(Scalar::Null),
                Some(b) if b.len() == 16 => {
                    let arr: [u8; 16] = b.try_into().expect("16 bytes");
                    Ok(Scalar::Uuid(u128::from_be_bytes(arr)))
                }
                Some(b) => Err(StorageError::engine(format!(
                    "expected 16-byte UUID BYTEA, got {} bytes",
                    b.len()
                ))),
            }
        }
        ValueKind::Decimal => {
            let v: Option<String> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Ok(Scalar::Null),
                Some(s) => s
                    .parse::<Decimal>()
                    .map(Scalar::Decimal)
                    .map_err(StorageError::engine),
            }
        }
        ValueKind::Enum(meta) => {
            let v: Option<String> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Ok(Scalar::Null),
                Some(name) => enum_value(meta, &name).ok_or_else(|| {
                    StorageError::engine(format!("`{name}` is not a variant of the stored enum"))
                }),
            }
        }
        ValueKind::List => Err(StorageError::engine(
            "a projected relational output is never a list",
        )),
    }
}

fn decode_pg_row(row: &PgRow, outputs: &[ValueType]) -> Result<Vec<Scalar>, StorageError> {
    (0..outputs.len())
        .map(|i| decode_pg_cell(row, i, outputs[i]))
        .collect()
}

fn after_window(total: u64, window: PhysicalWindow) -> u64 {
    match window {
        PhysicalWindow::Unbounded => total,
        PhysicalWindow::Empty => 0,
        PhysicalWindow::Take(take) => total.min(take.get() as u64),
        PhysicalWindow::Offset { skip, take } => {
            let left = total.saturating_sub(skip.get() as u64);
            take.map_or(left, |take| left.min(take.get() as u64))
        }
    }
}

/// Multi-table live PostgreSQL database over [`PgPool`].
#[derive(Clone)]
pub struct PgDatabase {
    db_id: u64,
    pool: PgPool,
}

impl PgDatabase {
    /// Wraps an existing caller-owned [`PgPool`].
    pub fn new(pool: PgPool) -> Self {
        static NEXT_PG_DB: AtomicU64 = AtomicU64::new(0);
        Self {
            db_id: NEXT_PG_DB.fetch_add(1, Ordering::Relaxed),
            pool,
        }
    }

    /// Connects a new [`PgPool`] to `uri`.
    pub async fn connect(uri: &str) -> Result<Self, StorageError> {
        let pool = PgPool::connect(uri).await.map_err(map_sqlx_error)?;
        Ok(Self::new(pool))
    }

    /// Accesses the underlying [`PgPool`].
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Returns a queryable handle to the default table (`table_name(T::schema())`) for entity `T`.
    pub fn table<T: Queryable>(&self) -> AsyncPgTable<T> {
        self.table_named(table_name(T::schema()))
    }

    /// Returns a queryable handle to an explicitly named table for entity `T`.
    pub fn table_named<T: Queryable>(&self, name: impl Into<String>) -> AsyncPgTable<T> {
        AsyncPgTable {
            db: self.clone(),
            name: name.into(),
            exact_output_total: false,
            _entity: PhantomData,
        }
    }

    /// Drops `name` if it exists (`DROP TABLE IF EXISTS "..."`).
    pub async fn drop_table(&self, name: &str) -> Result<(), StorageError> {
        let sql = format!("DROP TABLE IF EXISTS {}", quote_ident(name));
        sqlx::query(&sql)
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(map_sqlx_error)
    }

    /// Creates (replacing if present) and seeds the default table for entity `T`.
    pub async fn create_table<T: Queryable>(
        &self,
        seed: &[T],
    ) -> Result<AsyncPgTable<T>, StorageError> {
        let name = table_name(T::schema());
        self.create_table_named(name, seed).await
    }

    /// Creates (replacing if present) and seeds an explicitly named table for entity `T`.
    ///
    /// Text and enum columns use `TEXT COLLATE "C"`, decimals use `NUMERIC`, byte strings and
    /// UUIDs use `BYTEA`, integers/timestamps/dates use `BIGINT`, and floats use
    /// `DOUBLE PRECISION`. Values outside PostgreSQL's domain (`NaN`, `+-Inf`, embedded NULs, or
    /// `u64 > i64::MAX`) are refused upfront with `StorageError::Value`.
    pub async fn create_table_named<T: Queryable>(
        &self,
        name: impl Into<String>,
        seed: &[T],
    ) -> Result<AsyncPgTable<T>, StorageError> {
        let name = name.into();
        let schema = T::schema();
        let n_cols = schema.columns.len();

        let mut encoded_rows: Vec<Vec<Scalar>> = Vec::with_capacity(seed.len());
        for (row_idx, row) in seed.iter().enumerate() {
            let mut vals = Vec::with_capacity(n_cols);
            for col_idx in 0..n_cols {
                let s = row.field_scalar(FieldId(col_idx as u16));
                check_relational_scalar(&s, row_idx).map_err(map_value_issue)?;
                vals.push(s);
            }
            encoded_rows.push(vals);
        }

        let col_defs: Vec<String> = schema
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let ty = match c.ty {
                    ColType::Bool => "BOOLEAN",
                    ColType::U64 | ColType::I64 | ColType::Timestamp | ColType::Date => "BIGINT",
                    ColType::Text | ColType::Sym => "TEXT COLLATE \"C\"",
                    ColType::Bytes | ColType::Uuid => "BYTEA",
                    ColType::F64 => "DOUBLE PRECISION",
                    ColType::Decimal => "NUMERIC",
                };
                let constraint = if Some(FieldId(i as u16)) == schema.key {
                    "PRIMARY KEY"
                } else if c.nullable {
                    "NULL"
                } else {
                    "NOT NULL"
                };
                format!("{} {ty} {constraint}", quote_ident(&column_name(c)))
            })
            .collect();

        let quoted = quote_ident(&name);
        sqlx::query(&format!("DROP TABLE IF EXISTS {quoted}"))
            .execute(&self.pool)
            .await
            .map_err(map_sqlx_error)?;
        sqlx::query(&format!("CREATE UNLOGGED TABLE {quoted} ({})", col_defs.join(", ")))
            .execute(&self.pool)
            .await
            .map_err(map_sqlx_error)?;

        if !encoded_rows.is_empty() {
            let col_names: Vec<String> = schema
                .columns
                .iter()
                .map(|c| quote_ident(&column_name(c)))
                .collect();
            let prefix = format!("INSERT INTO {quoted} ({}) VALUES ", col_names.join(", "));
            for batch in encoded_rows.chunks(250) {
                let mut builder = QueryBuilder::<Postgres>::new(&prefix);
                for (r_i, vals) in batch.iter().enumerate() {
                    if r_i > 0 {
                        builder.push(", ");
                    }
                    builder.push("(");
                    for (c_i, val) in vals.iter().enumerate() {
                        if c_i > 0 {
                            builder.push(", ");
                        }
                        match val {
                            Scalar::Null => {
                                builder.push("NULL");
                            }
                            Scalar::Bool(b) => {
                                builder.push_bind(*b);
                            }
                            Scalar::I64(n) | Scalar::Timestamp(n) => {
                                builder.push_bind(*n);
                            }
                            Scalar::U64(u) => {
                                builder.push_bind(*u as i64);
                            }
                            Scalar::Date(d) => {
                                builder.push_bind(i64::from(*d));
                            }
                            Scalar::F64(v) => {
                                builder.push_bind(if v.0 == 0.0 { 0.0 } else { v.0 });
                            }
                            Scalar::Str(s) => {
                                builder.push_bind(s.clone());
                            }
                            Scalar::Sym(sym) => {
                                builder.push_bind(sym.name());
                            }
                            Scalar::Bytes(b) => {
                                builder.push_bind(b.clone());
                            }
                            Scalar::Uuid(u) => {
                                builder.push_bind(u.to_be_bytes().to_vec());
                            }
                            Scalar::Decimal(d) => {
                                builder.push("(");
                                builder.push_bind(d.to_string());
                                builder.push(")::numeric");
                            }
                            Scalar::List(_) | Scalar::Invalid(_) => {
                                unreachable!("validated column scalar")
                            }
                        }
                    }
                    builder.push(")");
                }
                builder
                    .build()
                    .execute(&self.pool)
                    .await
                    .map_err(map_sqlx_error)?;
            }
        }

        Ok(self.table_named(name))
    }

    pub async fn exec_template_projected(
        &self,
        tpl: &PhysicalTemplate,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let (art, _) = compile_cached_pg(tpl).map_err(StorageError::unsupported)?;
        self.exec_artifact_projected(&art, params, tables).await
    }

    pub async fn exec_template_rows<T: FromRow>(
        &self,
        tpl: &PhysicalTemplate,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<Vec<T>, StorageError> {
        let rows = self.exec_template_projected(tpl, params, tables).await?;
        rows.into_iter()
            .map(|r| T::try_from_row(&mut r.into_iter()).map_err(StorageError::engine))
            .collect()
    }

    pub async fn exec_template_count(
        &self,
        tpl: &PhysicalTemplate,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<usize, StorageError> {
        let (art, _) = compile_cached_pg(tpl).map_err(StorageError::unsupported)?;
        self.exec_artifact_count(&art, params, tables).await
    }

    pub async fn exec_template_exists(
        &self,
        tpl: &PhysicalTemplate,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<bool, StorageError> {
        let (art, _) = compile_cached_pg(tpl).map_err(StorageError::unsupported)?;
        self.exec_artifact_exists(&art, params, tables).await
    }

    pub async fn exec_template_aggregate(
        &self,
        tpl: &PhysicalTemplate,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<Vec<Scalar>, StorageError> {
        let (art, _) = compile_cached_pg(tpl).map_err(StorageError::unsupported)?;
        let mut rows = self.exec_artifact_projected(&art, params, tables).await?;
        rows.pop()
            .ok_or_else(|| StorageError::engine("PostgreSQL aggregate query returned zero rows"))
    }

    async fn exec_artifact_projected(
        &self,
        art: &CompiledRelational,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let values =
            bind_relational_params(&art.binds, params, RelationalDialect::Postgres)
                .map_err(map_value_issue)?;
        let mut builder = QueryBuilder::<Postgres>::new("");
        push_postgres_chunks(&mut builder, &art.chunks, &values, Some(tables));
        let pg_rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(map_sqlx_error)?;
        pg_rows
            .iter()
            .map(|r| decode_pg_row(r, &art.outputs))
            .collect()
    }

    async fn exec_artifact_count(
        &self,
        art: &CompiledRelational,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<usize, StorageError> {
        let values =
            bind_relational_params(&art.binds, params, RelationalDialect::Postgres)
                .map_err(map_value_issue)?;
        let mut builder = QueryBuilder::<Postgres>::new("");
        push_postgres_chunks(&mut builder, &art.chunks, &values, Some(tables));
        let row = builder
            .build()
            .fetch_one(&self.pool)
            .await
            .map_err(map_sqlx_error)?;
        let n: i64 = row.try_get(0).map_err(map_sqlx_error)?;
        usize::try_from(n).map_err(StorageError::engine)
    }

    async fn exec_artifact_exists(
        &self,
        art: &CompiledRelational,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<bool, StorageError> {
        let values =
            bind_relational_params(&art.binds, params, RelationalDialect::Postgres)
                .map_err(map_value_issue)?;
        let mut builder = QueryBuilder::<Postgres>::new("");
        push_postgres_chunks(&mut builder, &art.chunks, &values, Some(tables));
        let row = builder
            .build()
            .fetch_one(&self.pool)
            .await
            .map_err(map_sqlx_error)?;
        row.try_get::<bool, _>(0).map_err(map_sqlx_error)
    }

    async fn open_stream<Out>(
        &self,
        tpl: &PhysicalTemplate,
        params: &[Scalar],
        tables: Vec<String>,
        exact_output_total: bool,
    ) -> Result<(RunFacts, PgRows<Out>), StorageError> {
        let counted_window = exact_output_total.then(|| tpl.blocks.last().unwrap().window);
        let (art, _) = if exact_output_total {
            compile_cached_counted_pg(tpl)
        } else {
            compile_cached_pg(tpl)
        }
        .map_err(StorageError::unsupported)?;
        let values =
            bind_relational_params(&art.binds, params, RelationalDialect::Postgres)
                .map_err(map_value_issue)?;

        let pool = self.pool.clone();
        let (start_tx, start_rx) = oneshot::channel::<RunFacts>();
        let (row_tx, row_rx) = mpsc::channel::<Vec<Scalar>>(32);

        let worker = tokio::spawn(async move {
            let mut builder = QueryBuilder::<Postgres>::new("");
            push_postgres_chunks(&mut builder, &art.chunks, &values, Some(&tables));
            let query = builder.build();
            let mut stream = query.fetch(&pool);
            let width = art.outputs.len();

            if let Some(window) = counted_window {
                match poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
                    None => {
                        let _ = start_tx.send(RunFacts::output(0));
                        return Ok(());
                    }
                    Some(Err(e)) => return Err(map_sqlx_error(e)),
                    Some(Ok(first)) => {
                        let total: i64 = first.try_get(width).map_err(map_sqlx_error)?;
                        let decoded = decode_pg_row(&first, &art.outputs)?;
                        if start_tx
                            .send(RunFacts::output(after_window(total as u64, window)))
                            .is_err()
                            || row_tx.send(decoded).await.is_err()
                        {
                            return Ok(());
                        }
                    }
                }
            } else if start_tx.send(RunFacts::unknown()).is_err() {
                return Ok(());
            }

            while !row_tx.is_closed() {
                match poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
                    None => break,
                    Some(Err(e)) => return Err(map_sqlx_error(e)),
                    Some(Ok(row)) => {
                        let decoded = decode_pg_row(&row, &art.outputs)?;
                        if row_tx.send(decoded).await.is_err() {
                            break;
                        }
                    }
                }
            }
            Ok(())
        });

        match start_rx.await {
            Ok(facts) => Ok((
                facts,
                PgRows {
                    rows: row_rx,
                    worker: Some(worker),
                    _row: PhantomData,
                },
            )),
            Err(_) => {
                worker
                    .await
                    .map_err(|e| StorageError::engine(e.to_string()))??;
                Err(StorageError::engine("PostgreSQL stream closed before startup"))
            }
        }
    }
}

/// Asynchronous cursor yielding decoded rows from a live PostgreSQL query stream.
#[doc(hidden)]
pub struct PgRows<Out> {
    rows: mpsc::Receiver<Vec<Scalar>>,
    worker: Option<tokio::task::JoinHandle<Result<(), StorageError>>>,
    _row: PhantomData<fn() -> Out>,
}

impl<Out> Drop for PgRows<Out> {
    fn drop(&mut self) {
        self.rows.close();
        if let Some(ref handle) = self.worker {
            handle.abort();
        }
    }
}

impl<Out: FromRow> AsyncRows for PgRows<Out> {
    type Row = Out;
    type Error = StorageError;

    async fn next(&mut self) -> Result<Option<Out>, StorageError> {
        if let Some(scalars) = self.rows.recv().await {
            return Out::try_from_row(&mut scalars.into_iter())
                .map(Some)
                .map_err(StorageError::engine);
        }
        if let Some(worker) = self.worker.take() {
            match worker.await {
                Ok(res) => res?,
                Err(join_err) if join_err.is_cancelled() => {}
                Err(join_err) => return Err(StorageError::engine(join_err.to_string())),
            }
        }
        Ok(None)
    }
}

pub type PgWatch<'a> = Pin<Box<dyn Future<Output = Result<Progress, StorageError>> + Send + 'a>>;
pub type PgPager<'a, Out> = AsyncPager<OpenRows<'a, PgRows<Out>, StorageError>, PgRows<Out>>;

/// Queryable handle to one table in a [`PgDatabase`].
pub struct AsyncPgTable<T> {
    db: PgDatabase,
    name: String,
    exact_output_total: bool,
    _entity: PhantomData<fn() -> T>,
}

impl<T> Clone for AsyncPgTable<T> {
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            name: self.name.clone(),
            exact_output_total: self.exact_output_total,
            _entity: PhantomData,
        }
    }
}

impl<T: Queryable> AsyncPgTable<T> {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn database(&self) -> &PgDatabase {
        &self.db
    }

    /// Computes `COUNT(*) OVER ()` alongside watched or paged rows so [`RunFacts::output_total`]
    /// is exact on startup.
    pub fn with_exact_output_total(mut self) -> Self {
        self.exact_output_total = true;
        self
    }

    /// Seals a mandatory row filter ahead of stage 0.
    pub fn scoped<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(&self, f: F) -> ScopedPgTable<T> {
        ScopedPgTable {
            db: self.db.clone(),
            name: self.name.clone(),
            mandatory_scope: Plan::new().query(f),
            exact_output_total: self.exact_output_total,
        }
    }

    /// Seals a detached filter-only [`Plan`] ahead of stage 0.
    pub fn scoped_plan(&self, scope: &Plan<T>) -> Result<ScopedPgTable<T>, StorageError> {
        if !scope.is_filter_only() {
            return Err(StorageError::unsupported(SqlxRefusal::FilterPlanRequired));
        }
        Ok(ScopedPgTable {
            db: self.db.clone(),
            name: self.name.clone(),
            mandatory_scope: scope.clone(),
            exact_output_total: self.exact_output_total,
        })
    }

    /// Seals a typed [`Filter`] ahead of stage 0.
    pub fn scoped_filter(&self, filter: &Filter<T>) -> ScopedPgTable<T> {
        ScopedPgTable {
            db: self.db.clone(),
            name: self.name.clone(),
            mandatory_scope: filter.clone().into_plan(),
            exact_output_total: self.exact_output_total,
        }
    }
}

/// PostgreSQL table handle with a sealed mandatory filter applied ahead of stage 0.
pub struct ScopedPgTable<T: Queryable> {
    db: PgDatabase,
    name: String,
    mandatory_scope: Plan<T>,
    exact_output_total: bool,
}

impl<T: Queryable> Clone for ScopedPgTable<T> {
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            name: self.name.clone(),
            mandatory_scope: self.mandatory_scope.clone(),
            exact_output_total: self.exact_output_total,
        }
    }
}

impl<T: Queryable> ScopedPgTable<T> {
    pub fn with_exact_output_total(mut self) -> Self {
        self.exact_output_total = true;
        self
    }
}

// ============================================================================
// Join / Semi-Join backend (`PgJoin`, `PgRelated<T>`, `PgJoined<Shape>`)
// ============================================================================

#[doc(hidden)]
#[derive(Clone)]
pub struct PgJoin {
    db: PgDatabase,
    relation: StorageRelation<String>,
}

/// Semi-join filtered PostgreSQL table source produced by `.with(..)` / `.without(..)`.
pub struct PgRelated<T: Queryable> {
    db: PgDatabase,
    relation: StorageRelation<String>,
    exact_output_total: bool,
    _entity: PhantomData<fn() -> T>,
}

impl<T: Queryable> Clone for PgRelated<T> {
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            relation: self.relation.clone(),
            exact_output_total: self.exact_output_total,
            _entity: PhantomData,
        }
    }
}

impl<T: Queryable> PgRelated<T> {
    pub fn with_exact_output_total(mut self) -> Self {
        self.exact_output_total = true;
        self
    }
}

/// Joined multi-table PostgreSQL source produced by `.join(..).select(..)`.
pub struct PgJoined<Shape: Queryable> {
    tree: JoinTree<PgJoin>,
    _shape: PhantomData<fn() -> Shape>,
}

impl<Shape: Queryable> Clone for PgJoined<Shape> {
    fn clone(&self) -> Self {
        Self {
            tree: self.tree.clone(),
            _shape: PhantomData,
        }
    }
}

impl<Shape: Queryable> PgJoined<Shape> {
    pub fn new(tree: JoinTree<PgJoin>) -> Self {
        Self {
            tree,
            _shape: PhantomData,
        }
    }
}

fn extract_pg_join_tree(
    tree: &JoinTree<PgJoin>,
) -> Result<(PgDatabase, JoinTree<StorageRelation<String>>), StorageError> {
    fn walk(
        node: &JoinTree<PgJoin>,
        db_slot: &mut Option<PgDatabase>,
    ) -> Result<JoinTree<StorageRelation<String>>, StorageError> {
        match node {
            JoinTree::Invalid(err) => Ok(JoinTree::Invalid(err.clone())),
            JoinTree::Source(leaf) => {
                if let Some(existing) = db_slot {
                    if existing.db_id != leaf.db.db_id {
                        return Err(StorageError::unsupported(SqlxRefusal::CrossDatabaseJoin));
                    }
                } else {
                    *db_slot = Some(leaf.db.clone());
                }
                Ok(JoinTree::Source(leaf.relation.clone()))
            }
            JoinTree::Filter(inner, expr) => {
                Ok(JoinTree::Filter(Box::new(walk(inner, db_slot)?), expr.clone()))
            }
            JoinTree::Inner {
                left,
                right,
                on,
                left_width,
            } => {
                let left_mapped = walk(left, db_slot)?;
                if let Some(existing) = db_slot {
                    if existing.db_id != right.db.db_id {
                        return Err(StorageError::unsupported(SqlxRefusal::CrossDatabaseJoin));
                    }
                } else {
                    *db_slot = Some(right.db.clone());
                }
                Ok(JoinTree::Inner {
                    left: Box::new(left_mapped),
                    right: right.relation.clone(),
                    on: on.clone(),
                    left_width: *left_width,
                })
            }
        }
    }

    let mut db = None;
    let mapped = walk(tree, &mut db)?;
    match db {
        Some(db) => Ok((db, mapped)),
        None => match mapped {
            JoinTree::Invalid(err) => Err(err.into()),
            _ => Err(StorageError::unsupported(SqlxRefusal::CrossDatabaseJoin)),
        },
    }
}

impl JoinBackend for PgJoin {
    type Error = StorageError;
    type Source<Shape: Queryable> = PgJoined<Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        PgJoined::new(tree)
    }

    fn sum<V: SumTotal>(tree: JoinTree<Self>, measure: JoinExpression) -> Result<V, Self::Error> {
        let (db, mapped) = extract_pg_join_tree(&tree)?;
        let (tpl, params, tables) = lower_join_sum_to_physical(&mapped, &measure, V::KIND)?;
        let fut = async move {
            let mut scalars = db.exec_template_aggregate(&tpl, &params, &tables).await?;
            let scalar = scalars
                .pop()
                .ok_or_else(|| StorageError::engine("PostgreSQL join sum returned zero columns"))?;
            V::try_from_scalar(scalar).map_err(StorageError::engine)
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => match handle.runtime_flavor() {
                tokio::runtime::RuntimeFlavor::MultiThread => {
                    tokio::task::block_in_place(|| handle.block_on(fut))
                }
                _ => Err(StorageError::unsupported(
                    SqlxRefusal::SyncSumOnCurrentThreadRuntime,
                )),
            },
            Err(_) => {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(StorageError::engine)?;
                rt.block_on(fut)
            }
        }
    }
}

impl<S: JoinSource<Backend = Self>> RelationshipBackend<S> for PgJoin {
    type Filtered = PgRelated<S::Entity>;

    fn related(
        left: S,
        plan: LogicalPlan<S::Entity>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self::Filtered {
        let left_leaf = left.join_leaf(plan);
        let on = if left_leaf.db.db_id != right.db.db_id {
            Err(EvalError::UnsupportedJoin(
                "all tables in a PostgreSQL semi-join must belong to the same PgDatabase",
            ))
        } else {
            on
        };
        PgRelated {
            db: left_leaf.db,
            relation: left_leaf
                .relation
                .with_semi_join(right.relation, on, presence),
            exact_output_total: false,
            _entity: PhantomData,
        }
    }
}

// ============================================================================
// Source traits for `&AsyncPgTable<T>` and `&ScopedPgTable<T>`
// ============================================================================

macro_rules! pg_table_source {
    ($handle:ident, |$this:ident| $scope:expr) => {
        impl<T: Queryable> LinqSource for &$handle<T> {
            type Entity = T;
        }

        impl<T: Queryable> JoinSource for &$handle<T> {
            type Backend = PgJoin;

            fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
                let $this = self;
                let rel =
                    StorageRelation::from_table::<T>($this.name.clone(), $scope).with_plan(&plan);
                PgJoin {
                    db: $this.db.clone(),
                    relation: rel,
                }
            }
        }

        impl<T: Queryable> JoinStart for &$handle<T> {}

        impl<'a, T: Queryable> AsyncExecutor for &'a $handle<T> {
            type Error = StorageError;
            type FetchFuture<Out: FromRow> = TryMapFuture<
                BoxFuture<'a, Result<Vec<Vec<Scalar>>, StorageError>>,
                fn(Vec<Vec<Scalar>>) -> Result<Vec<Out>, StorageError>,
            >;

            fn fetch_async<Out: FromRow>(
                self,
                plan: LogicalPlan<T>,
                fetch: Fetch,
            ) -> Self::FetchFuture<Out> {
                let $this = self;
                let db = $this.db.clone();
                let name = $this.name.clone();
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                let fut: BoxFuture<'a, Result<Vec<Vec<Scalar>>, StorageError>> =
                    Box::pin(async move {
                        let (tpl, params) = lower_to_physical(scope.as_ref(), &plan, fetch.into());
                        db.exec_template_projected(&tpl, &params, &[name]).await
                    });
                TryMapFuture::new(fut, |rows| {
                    rows.into_iter()
                        .map(|r| Out::try_from_row(&mut r.into_iter()).map_err(StorageError::engine))
                        .collect()
                })
            }
        }

        impl<'a, T: Queryable> Terminals for &'a $handle<T> {
            type Count = BoxFuture<'a, Result<usize, StorageError>>;
            type Exists = BoxFuture<'a, Result<bool, StorageError>>;

            fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
                let $this = self;
                let db = $this.db.clone();
                let name = $this.name.clone();
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                Box::pin(async move {
                    let (tpl, params) =
                        lower_to_physical(scope.as_ref(), &plan, TerminalDemand::Count);
                    db.exec_template_count(&tpl, &params, &[name]).await
                })
            }

            fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
                let $this = self;
                let db = $this.db.clone();
                let name = $this.name.clone();
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                Box::pin(async move {
                    let (tpl, params) =
                        lower_to_physical(scope.as_ref(), &plan, TerminalDemand::Exists);
                    db.exec_template_exists(&tpl, &params, &[name]).await
                })
            }
        }

        impl<'a, T: Queryable> CardinalitySource for &'a $handle<T> {
            type Decision = BoxFuture<'a, Result<bool, StorageError>>;

            fn run_cardinality(
                self,
                plan: LogicalPlan<T>,
                question: Cardinality,
            ) -> Self::Decision {
                let $this = self;
                let db = $this.db.clone();
                let name = $this.name.clone();
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                Box::pin(async move {
                    let bound = question.bound();
                    if let Some(answer) = question.decisive(0) {
                        return Ok(answer);
                    }
                    let (tpl, params) = if i64::try_from(bound).is_ok() {
                        lower_bounded_count(scope.as_ref(), &plan, bound)
                    } else {
                        lower_to_physical(scope.as_ref(), &plan, TerminalDemand::Count)
                    };
                    let selected = db.exec_template_count(&tpl, &params, &[name]).await?;
                    Ok(question.finish(selected))
                })
            }
        }

        impl<'a, T: Queryable> AggregateSource for &'a $handle<T> {
            type AggregateResult<Out: FromRow> = TryMapFuture<
                BoxFuture<'a, Result<Vec<Scalar>, StorageError>>,
                fn(Vec<Scalar>) -> Result<Out, StorageError>,
            >;

            fn run_aggregate<Out: FromRow>(
                self,
                plan: LogicalPlan<T>,
                ops: Vec<AggregateOp>,
            ) -> Self::AggregateResult<Out> {
                let $this = self;
                let db = $this.db.clone();
                let name = $this.name.clone();
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                let fut: BoxFuture<'a, Result<Vec<Scalar>, StorageError>> = Box::pin(async move {
                    let (tpl, params) =
                        lower_to_physical(scope.as_ref(), &plan, TerminalDemand::Aggregate(ops));
                    db.exec_template_aggregate(&tpl, &params, &[name]).await
                });
                TryMapFuture::new(fut, |scalars| {
                    Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
                })
            }
        }

        impl<T: Queryable, Out: FromRow, M> PagingSource<Out, M> for &$handle<T> {
            type Pager<'a>
                = PgPager<'a, Out>
            where
                Self: 'a,
                M: 'a;

            fn open_pager<'a>(self, plan: Plan<T, Out, M>) -> Self::Pager<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                let $this = self;
                let db = $this.db.clone();
                let name = $this.name.clone();
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                let exact = $this.exact_output_total;
                AsyncPager::new(Box::pin(async move {
                    let (tpl, params) = lower_to_physical(
                        scope.as_ref(),
                        &plan,
                        TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
                    );
                    db.open_stream(&tpl, &params, vec![name], exact).await
                }))
            }
        }

        impl<T: Queryable, Out: FromRow, M> WatchSource<Out, M> for &$handle<T> {
            type Item = Out;
            type Error = StorageError;
            type Run<'a>
                = PgWatch<'a>
            where
                Self: 'a,
                M: 'a;

            fn run_watch<'a>(
                self,
                plan: Plan<T, Out, M>,
                watcher: Watcher<'a, Out>,
            ) -> Self::Run<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                let $this = self;
                let db = $this.db.clone();
                let name = $this.name.clone();
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                let exact = $this.exact_output_total;
                Box::pin(async move {
                    let (tpl, params) = lower_to_physical(
                        scope.as_ref(),
                        &plan,
                        TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
                    );
                    let (facts, mut rows) =
                        db.open_stream::<Out>(&tpl, &params, vec![name], exact).await?;
                    let mut observer = watcher.begin(facts);
                    while let Some(row) = rows.next().await? {
                        observer.emit(row);
                    }
                    Ok(observer.finish())
                })
            }
        }
    };
}

pg_table_source!(AsyncPgTable, |t| None);
pg_table_source!(ScopedPgTable, |t| Some(&t.mandatory_scope));

// ============================================================================
// Source traits for `PgRelated<T>`
// ============================================================================

impl<T: Queryable> LinqSource for PgRelated<T> {
    type Entity = T;
}

impl<T: Queryable> JoinSource for PgRelated<T> {
    type Backend = PgJoin;

    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        PgJoin {
            db: self.db,
            relation: self.relation.with_plan(&plan),
        }
    }
}

impl<T: Queryable> JoinStart for PgRelated<T> {}

impl<T: Queryable> AsyncExecutor for PgRelated<T> {
    type Error = StorageError;
    type FetchFuture<Out: FromRow> = TryMapFuture<
        BoxFuture<'static, Result<Vec<Vec<Scalar>>, StorageError>>,
        fn(Vec<Vec<Scalar>>) -> Result<Vec<Out>, StorageError>,
    >;

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<T>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        let fut: BoxFuture<'static, Result<Vec<Vec<Scalar>>, StorageError>> =
            Box::pin(async move {
                let (tpl, params, tables) =
                    lower_relation_to_physical(&self.relation, &plan, fetch.into())?;
                self.db.exec_template_projected(&tpl, &params, &tables).await
            });
        TryMapFuture::new(fut, |rows| {
            rows.into_iter()
                .map(|r| Out::try_from_row(&mut r.into_iter()).map_err(StorageError::engine))
                .collect()
        })
    }
}

impl<T: Queryable> Terminals for PgRelated<T> {
    type Count = BoxFuture<'static, Result<usize, StorageError>>;
    type Exists = BoxFuture<'static, Result<bool, StorageError>>;

    fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
        Box::pin(async move {
            let (tpl, params, tables) =
                lower_relation_to_physical(&self.relation, &plan, TerminalDemand::Count)?;
            self.db.exec_template_count(&tpl, &params, &tables).await
        })
    }

    fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
        Box::pin(async move {
            let (tpl, params, tables) =
                lower_relation_to_physical(&self.relation, &plan, TerminalDemand::Exists)?;
            self.db.exec_template_exists(&tpl, &params, &tables).await
        })
    }
}

impl<T: Queryable> CardinalitySource for PgRelated<T> {
    type Decision = BoxFuture<'static, Result<bool, StorageError>>;

    fn run_cardinality(self, plan: LogicalPlan<T>, question: Cardinality) -> Self::Decision {
        Box::pin(async move {
            let bound = question.bound();
            if let Some(answer) = question.decisive(0) {
                return Ok(answer);
            }
            let (tpl, params, tables) = if i64::try_from(bound).is_ok() {
                lower_relation_bounded_count(&self.relation, &plan, bound)?
            } else {
                lower_relation_to_physical(&self.relation, &plan, TerminalDemand::Count)?
            };
            let selected = self.db.exec_template_count(&tpl, &params, &tables).await?;
            Ok(question.finish(selected))
        })
    }
}

impl<T: Queryable> AggregateSource for PgRelated<T> {
    type AggregateResult<Out: FromRow> = TryMapFuture<
        BoxFuture<'static, Result<Vec<Scalar>, StorageError>>,
        fn(Vec<Scalar>) -> Result<Out, StorageError>,
    >;

    fn run_aggregate<Out: FromRow>(
        self,
        plan: LogicalPlan<T>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateResult<Out> {
        let fut: BoxFuture<'static, Result<Vec<Scalar>, StorageError>> = Box::pin(async move {
            let (tpl, params, tables) =
                lower_relation_to_physical(&self.relation, &plan, TerminalDemand::Aggregate(ops))?;
            self.db.exec_template_aggregate(&tpl, &params, &tables).await
        });
        TryMapFuture::new(fut, |scalars| {
            Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
        })
    }
}

impl<T: Queryable, Out: FromRow, M> PagingSource<Out, M> for PgRelated<T> {
    type Pager<'a>
        = PgPager<'a, Out>
    where
        Self: 'a,
        M: 'a;

    fn open_pager<'a>(self, plan: Plan<T, Out, M>) -> Self::Pager<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a,
    {
        AsyncPager::new(Box::pin(async move {
            let (tpl, params, tables) = lower_relation_to_physical(
                &self.relation,
                &plan,
                TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
            )?;
            self.db
                .open_stream(&tpl, &params, tables, self.exact_output_total)
                .await
        }))
    }
}

impl<T: Queryable, Out: FromRow, M> WatchSource<Out, M> for PgRelated<T> {
    type Item = Out;
    type Error = StorageError;
    type Run<'a>
        = PgWatch<'a>
    where
        Self: 'a,
        M: 'a;

    fn run_watch<'a>(self, plan: Plan<T, Out, M>, watcher: Watcher<'a, Out>) -> Self::Run<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a,
    {
        Box::pin(async move {
            let (tpl, params, tables) = lower_relation_to_physical(
                &self.relation,
                &plan,
                TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
            )?;
            let (facts, mut rows) = self
                .db
                .open_stream::<Out>(&tpl, &params, tables, self.exact_output_total)
                .await?;
            let mut observer = watcher.begin(facts);
            while let Some(row) = rows.next().await? {
                observer.emit(row);
            }
            Ok(observer.finish())
        })
    }
}

// ============================================================================
// Source traits for `PgJoined<Shape>`
// ============================================================================

impl<Shape: Queryable> LinqSource for PgJoined<Shape> {
    type Entity = Shape;
}

impl<Shape: Queryable> JoinedTreeSource for PgJoined<Shape> {
    type Backend = PgJoin;

    fn join_tree(&self) -> Option<&JoinTree<Self::Backend>> {
        Some(&self.tree)
    }
}

impl<Shape: Queryable> AsyncExecutor for PgJoined<Shape> {
    type Error = StorageError;
    type FetchFuture<Out: FromRow> = TryMapFuture<
        BoxFuture<'static, Result<Vec<Vec<Scalar>>, StorageError>>,
        fn(Vec<Vec<Scalar>>) -> Result<Vec<Out>, StorageError>,
    >;

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<Shape>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        let tree = self.tree;
        let fut: BoxFuture<'static, Result<Vec<Vec<Scalar>>, StorageError>> =
            Box::pin(async move {
                let (db, mapped) = extract_pg_join_tree(&tree)?;
                let (tpl, params, tables) =
                    lower_join_to_physical(&mapped, &plan, fetch.into())?;
                db.exec_template_projected(&tpl, &params, &tables).await
            });
        TryMapFuture::new(fut, |rows| {
            rows.into_iter()
                .map(|r| Out::try_from_row(&mut r.into_iter()).map_err(StorageError::engine))
                .collect()
        })
    }
}

impl<Shape: Queryable> Terminals for PgJoined<Shape> {
    type Count = BoxFuture<'static, Result<usize, StorageError>>;
    type Exists = BoxFuture<'static, Result<bool, StorageError>>;

    fn run_count(self, plan: LogicalPlan<Shape>) -> Self::Count {
        let tree = self.tree;
        Box::pin(async move {
            let (db, mapped) = extract_pg_join_tree(&tree)?;
            let (tpl, params, tables) =
                lower_join_to_physical(&mapped, &plan, TerminalDemand::Count)?;
            db.exec_template_count(&tpl, &params, &tables).await
        })
    }

    fn run_exists(self, plan: LogicalPlan<Shape>) -> Self::Exists {
        let tree = self.tree;
        Box::pin(async move {
            let (db, mapped) = extract_pg_join_tree(&tree)?;
            let (tpl, params, tables) =
                lower_join_to_physical(&mapped, &plan, TerminalDemand::Exists)?;
            db.exec_template_exists(&tpl, &params, &tables).await
        })
    }
}

impl<Shape: Queryable> CardinalitySource for PgJoined<Shape> {
    type Decision = BoxFuture<'static, Result<bool, StorageError>>;

    fn run_cardinality(self, plan: LogicalPlan<Shape>, question: Cardinality) -> Self::Decision {
        let tree = self.tree;
        Box::pin(async move {
            let bound = question.bound();
            if let Some(answer) = question.decisive(0) {
                return Ok(answer);
            }
            let (db, mapped) = extract_pg_join_tree(&tree)?;
            let (tpl, params, tables) = if i64::try_from(bound).is_ok() {
                lower_join_bounded_count(&mapped, &plan, bound)?
            } else {
                lower_join_to_physical(&mapped, &plan, TerminalDemand::Count)?
            };
            let selected = db.exec_template_count(&tpl, &params, &tables).await?;
            Ok(question.finish(selected))
        })
    }
}

impl<Shape: Queryable> AggregateSource for PgJoined<Shape> {
    type AggregateResult<Out: FromRow> = TryMapFuture<
        BoxFuture<'static, Result<Vec<Scalar>, StorageError>>,
        fn(Vec<Scalar>) -> Result<Out, StorageError>,
    >;

    fn run_aggregate<Out: FromRow>(
        self,
        plan: LogicalPlan<Shape>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateResult<Out> {
        let tree = self.tree;
        let fut: BoxFuture<'static, Result<Vec<Scalar>, StorageError>> = Box::pin(async move {
            let (db, mapped) = extract_pg_join_tree(&tree)?;
            let (tpl, params, tables) =
                lower_join_to_physical(&mapped, &plan, TerminalDemand::Aggregate(ops))?;
            db.exec_template_aggregate(&tpl, &params, &tables).await
        });
        TryMapFuture::new(fut, |scalars| {
            Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
        })
    }
}

impl<Shape: Queryable, Out: FromRow, M> PagingSource<Out, M> for PgJoined<Shape> {
    type Pager<'a>
        = PgPager<'a, Out>
    where
        Self: 'a,
        M: 'a;

    fn open_pager<'a>(self, plan: Plan<Shape, Out, M>) -> Self::Pager<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a,
    {
        let tree = self.tree;
        AsyncPager::new(Box::pin(async move {
            let (db, mapped) = extract_pg_join_tree(&tree)?;
            let (tpl, params, tables) = lower_join_to_physical(
                &mapped,
                &plan,
                TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
            )?;
            db.open_stream(&tpl, &params, tables, false).await
        }))
    }
}

impl<Shape: Queryable, Out: FromRow, M> WatchSource<Out, M> for PgJoined<Shape> {
    type Item = Out;
    type Error = StorageError;
    type Run<'a>
        = PgWatch<'a>
    where
        Self: 'a,
        M: 'a;

    fn run_watch<'a>(self, plan: Plan<Shape, Out, M>, watcher: Watcher<'a, Out>) -> Self::Run<'a>
    where
        Self: 'a,
        Out: 'a,
        M: 'a,
    {
        let tree = self.tree;
        Box::pin(async move {
            let (db, mapped) = extract_pg_join_tree(&tree)?;
            let (tpl, params, tables) = lower_join_to_physical(
                &mapped,
                &plan,
                TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
            )?;
            let (facts, mut rows) = db.open_stream::<Out>(&tpl, &params, tables, false).await?;
            let mut observer = watcher.begin(facts);
            while let Some(row) = rows.next().await? {
                observer.emit(row);
            }
            Ok(observer.finish())
        })
    }
}

// ============================================================================
// Live PostgreSQL server discovery helper for test suites
// ============================================================================

/// How the workspace's live suites discover a PostgreSQL server.
pub mod live {
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;

    pub const URI_ENV: &str = "LINQR_TEST_POSTGRES_URI";
    pub const LOCAL_URI: &str = "postgres://linqr:linqr@127.0.0.1:5432/linqr_test";

    /// Returns `LINQR_TEST_POSTGRES_URI` when set, otherwise `LOCAL_URI` if something accepts TCP
    /// on `127.0.0.1:5432` within 150 ms, otherwise `None`.
    pub fn discover_uri() -> Option<String> {
        if let Ok(uri) = std::env::var(URI_ENV) {
            if !uri.trim().is_empty() {
                return Some(uri);
            }
        }
        let local = SocketAddr::from(([127, 0, 0, 1], 5432));
        TcpStream::connect_timeout(&local, Duration::from_millis(150))
            .ok()
            .map(|_| LOCAL_URI.to_owned())
    }
}
