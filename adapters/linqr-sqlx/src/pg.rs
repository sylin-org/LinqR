//! Live PostgreSQL execution over [`sqlx::PgPool`], sharing value-free [`CompiledRelational`]
//! templates via [`ArtifactCache`] across single-table queries, `.with(..)` / `.without(..)`
//! semi-joins, projected `.join(..)` streams, server-side `GROUP BY` / `.distinct()` /
//! `.summarize(..)`, watched runs, and asynchronous pagers.

use crate::{
    bind_postgres_params, map_shape_refusal, map_value_issue, push_postgres_chunks, PostgresChunkCompiler, SqlxRefusal,
    POSTGRES_CACHE,
};
use crate::pg_types::{check_temporal_scalar, PgDate, PgTimestamp};
use linqr::cardinality::{Cardinality, CardinalitySource};
use linqr::group::{AggregateSource, SumTotal};
use linqr::join::JoinedTreeSource;
use linqr::paging::{AsyncPager, AsyncRows, OpenRows, PagingSource};
use linqr::query::IntoFilter;
use linqr::watch::{Progress, RunFacts, WatchSource, Watcher};
use linqr::{Decimal, Filter, LinqSource, Plan, Queryable};
use linqr_relational::{
    check_relational_scalar, column_name, compile_relational, quote_ident,
    table_name, CompiledRelational, RelationalDatabase, RelationalDialect, RelationalQuery,
};
use linqr_storage::*;
use sqlx::postgres::PgRow;
use sqlx::{Column, PgPool, Postgres, QueryBuilder, Row, TypeInfo};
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

pub(crate) static POSTGRES_COUNTED_CACHE: ArtifactCache<CompiledRelational> = ArtifactCache::new();

struct PgBindings(Vec<linqr_relational::RelationalValue>);

impl PgBindings {
    fn new(art: &CompiledRelational, params: &[Scalar]) -> Result<Self, StorageError> {
        bind_postgres_params(&art.binds, params).map(Self)
    }

    fn query(&self, prefix: &'static str, art: &CompiledRelational, tables: &[String]) -> QueryBuilder<'_, Postgres> {
        let mut builder = QueryBuilder::new(prefix);
        push_postgres_chunks(&mut builder, &art.chunks, &self.0, Some(tables));
        builder
    }
}

// Only traverse plan nodes. Filter, index condition and output expressions can contain values.
fn pg_steps(node: &sqlx::types::JsonValue, steps: &mut Vec<PlanStep>) {
    if let Some(name) = node["Node Type"].as_str() {
        let kind = match name {
            "Seq Scan" | "Foreign Scan" | "Sample Scan" => StepKind::Scan,
            "Index Scan" | "Index Only Scan" | "Bitmap Index Scan" => StepKind::Index,
            "Sort" | "Incremental Sort" => StepKind::Sort,
            _ => StepKind::Other,
        };
        steps.push(PlanStep::new(name, kind));
    }
    if let Some(children) = node["Plans"].as_array() {
        for child in children {
            pg_steps(child, steps);
        }
    }
}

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

// Native columns and computed expressions (including lengths) can have any
// signed PostgreSQL integer width. Widen only after decoding the wire type.
fn pg_integer(row: &PgRow, idx: usize) -> Result<Option<i64>, StorageError> {
    match row.column(idx).type_info().name() {
        "INT2" => row.try_get::<Option<i16>, _>(idx).map(|v| v.map(i64::from)),
        "INT4" => row.try_get::<Option<i32>, _>(idx).map(|v| v.map(i64::from)),
        _ => row.try_get::<Option<i64>, _>(idx),
    }.map_err(map_sqlx_error)
}

fn decode_pg_cell(row: &PgRow, idx: usize, ty: ValueType) -> Result<Scalar, StorageError> {
    match ty.kind {
        ValueKind::Null => Ok(Scalar::Null),
        ValueKind::Bool => {
            let v: Option<bool> = row.try_get(idx).map_err(map_sqlx_error)?;
            Ok(v.map_or(Scalar::Null, Scalar::Bool))
        }
        ValueKind::I64 => Ok(pg_integer(row, idx)?.map_or(Scalar::Null, Scalar::I64)),
        ValueKind::U64 => {
            let v = pg_integer(row, idx)?;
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
            let v: Option<PgTimestamp> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Ok(Scalar::Null),
                Some(v) => v.to_unix().map(Scalar::Timestamp).map_err(StorageError::value),
            }
        }
        ValueKind::Date => {
            let v: Option<PgDate> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Ok(Scalar::Null),
                Some(v) => v.to_unix().map(Scalar::Date).map_err(StorageError::value),
            }
        }
        ValueKind::Uuid => {
            let v: Option<sqlx::types::Uuid> = row.try_get(idx).map_err(map_sqlx_error)?;
            Ok(v.map_or(Scalar::Null, |v| Scalar::Uuid(v.as_u128())))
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

/// Multi-table live PostgreSQL database over [`PgPool`].
#[derive(Clone)]
pub struct PgDatabase {
    db_id: u64,
    pool: PgPool,
}

impl RelationalDatabase for PgDatabase {
    fn same_database(&self, other: &Self) -> bool {
        self.db_id == other.db_id
    }

    fn cross_database_join() -> StorageError {
        StorageError::unsupported(SqlxRefusal::CrossDatabaseJoin)
    }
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
    /// Text and enum columns use `TEXT COLLATE "C"`, decimals use `NUMERIC`, byte strings use
    /// `BYTEA`, integers use `BIGINT`, and floats use `DOUBLE PRECISION`. UUIDs, dates and
    /// timestamps use `UUID`, `DATE` and `TIMESTAMPTZ`. Values outside the adapter's domain are
    /// refused upfront with `StorageError::Value`.
    pub async fn create_table_named<T: Queryable>(
        &self,
        name: impl Into<String>,
        seed: &[T],
    ) -> Result<AsyncPgTable<T>, StorageError> {
        let name = name.into();
        let rows = Self::encode_seed(seed)?;
        self.drop_table(&name).await?;
        self.create_schema::<T>(&name, "UNLOGGED").await?;
        let table = self.table_named(name);
        self.insert_seed(&table, &rows).await?;
        Ok(table)
    }

    fn encode_seed<T: Queryable>(seed: &[T]) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let schema = T::schema();
        let n_cols = schema.columns.len();

        let mut encoded_rows: Vec<Vec<Scalar>> = Vec::with_capacity(seed.len());
        for (row_idx, row) in seed.iter().enumerate() {
            let mut vals = Vec::with_capacity(n_cols);
            for col_idx in 0..n_cols {
                let s = row.field_scalar(FieldId(col_idx as u16));
                check_relational_scalar(&s, row_idx).map_err(map_value_issue)?;
                check_temporal_scalar(&s)?;
                vals.push(s);
            }
            encoded_rows.push(vals);
        }

        Ok(encoded_rows)
    }

    async fn create_schema<T: Queryable>(
        &self,
        name: &str,
        kind: &str,
    ) -> Result<(), StorageError> {
        let schema = T::schema();
        let col_defs: Vec<String> = schema
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let ty = match c.ty {
                    ColType::Bool => "BOOLEAN",
                    ColType::U64 | ColType::I64 => "BIGINT",
                    ColType::Text | ColType::Sym => "TEXT COLLATE \"C\"",
                    ColType::Bytes => "BYTEA",
                    ColType::F64 => "DOUBLE PRECISION",
                    ColType::Decimal => "NUMERIC",
                    ColType::Uuid => "UUID",
                    ColType::Date => "DATE",
                    ColType::Timestamp => "TIMESTAMPTZ",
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

        let quoted = quote_ident(name);
        sqlx::query(&format!(
            "CREATE {kind} TABLE {quoted} ({})",
            col_defs.join(", ")
        ))
        .execute(&self.pool)
        .await
        .map_err(map_sqlx_error)?;
        Ok(())
    }

    async fn insert_seed<T: Queryable>(
        &self,
        table: &AsyncPgTable<T>,
        encoded_rows: &[Vec<Scalar>],
    ) -> Result<(), StorageError> {
        let schema = T::schema();
        let quoted = quote_ident(table.name());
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
                            Scalar::I64(n) => {
                                builder.push_bind(*n);
                            }
                            Scalar::U64(u) => {
                                builder.push_bind(*u as i64);
                            }
                            Scalar::Date(d) => {
                                builder.push_bind(PgDate::from_unix(*d).expect("validated date"));
                            }
                            Scalar::Timestamp(t) => {
                                builder.push_bind(PgTimestamp::from_unix(*t).expect("validated timestamp"));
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
                                builder.push_bind(sqlx::types::Uuid::from_u128(*u));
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

        Ok(())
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
        decode_rows(rows)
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
        let bound = PgBindings::new(art, params)?;
        let mut builder = bound.query("", art, tables);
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
        let bound = PgBindings::new(art, params)?;
        let mut builder = bound.query("", art, tables);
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
        let bound = PgBindings::new(art, params)?;
        let mut builder = bound.query("", art, tables);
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
        let (art, _) = if exact_output_total {
            compile_cached_counted_pg(tpl)
        } else {
            compile_cached_pg(tpl)
        }
        .map_err(StorageError::unsupported)?;
        let bound = PgBindings::new(&art, params)?;

        let counted_window = exact_output_total
            .then(|| tpl.blocks.last().unwrap().window.resolve(params));

        let pool = self.pool.clone();
        let (start_tx, start_rx) = oneshot::channel::<RunFacts>();
        let (row_tx, row_rx) = mpsc::channel::<Vec<Scalar>>(32);

        let worker = tokio::spawn(async move {
            let mut builder = bound.query("", &art, &tables);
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
                            .send(RunFacts::output(window.count(total as u64)))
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

        // Own the task before the first suspension. Dropping a pending open must
        // abort a worker that is still waiting for a connection or a counted row.
        let mut rows = PgRows { rows: row_rx, worker: Some(worker), _row: PhantomData };
        match start_rx.await {
            Ok(facts) => Ok((facts, rows)),
            Err(_) => {
                rows.finish().await?;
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

impl<Out> PgRows<Out> {
    async fn finish(&mut self) -> Result<(), StorageError> {
        if let Some(worker) = &mut self.worker {
            let result = worker.await;
            self.worker = None;
            return result.map_err(|err| StorageError::engine(err.to_string()))?;
        }
        Ok(())
    }
}

impl<Out: FromRow> AsyncRows for PgRows<Out> {
    type Row = Out;
    type Error = StorageError;

    async fn next(&mut self) -> Result<Option<Out>, StorageError> {
        if let Some(scalars) = self.rows.recv().await {
            return decode_row(scalars).map(Some);
        }
        self.finish().await?;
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
        scope.validate()?;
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

impl JoinBackend for PgJoin {
    type Sum<V: SumTotal> = BoxFuture<'static, Result<V, StorageError>>;
    type Source<Shape: Queryable> = PgJoined<Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        PgJoined::new(tree)
    }

    fn sum<Shape: Queryable, V: SumTotal>(
        tree: JoinTree<Self>,
        measure: Result<(LogicalPlan<Shape>, ExprId), EvalError>,
    ) -> Self::Sum<V> {
        Box::pin(async move {
            let (plan, expr) = measure?;
            Self::into_source(tree).run_expr_sum(plan, expr).await
        })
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
        let on = if !left_leaf.db.same_database(&right.db) {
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

        impl<T: Queryable> PgSource for &$handle<T> {
            type Tables = [String; 1];

            fn prepare(
                &self,
                plan: &LogicalPlan<T>,
                demand: TerminalDemand,
            ) -> Result<RelationalQuery<'_, PgDatabase, Self::Tables>, StorageError> {
                let $this = *self;
                RelationalQuery::table(
                    &$this.db,
                    &$this.name,
                    $scope,
                    plan,
                    demand,
                    $this.exact_output_total,
                )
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

impl<Shape: Queryable> LinqSource for PgJoined<Shape> {
    type Entity = Shape;
}

impl<Shape: Queryable> JoinedTreeSource for PgJoined<Shape> {
    type Backend = PgJoin;

    fn join_tree(&self) -> Option<&JoinTree<Self::Backend>> {
        Some(&self.tree)
    }
}

trait PgSource: LinqSource + Send + Sync {
    type Tables: AsRef<[String]> + Into<Vec<String>> + Send;

    fn prepare(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        demand: TerminalDemand,
    ) -> Result<RelationalQuery<'_, PgDatabase, Self::Tables>, StorageError>;

    async fn open_rows<Out>(
        &self,
        plan: &LogicalPlan<Self::Entity>,
    ) -> Result<(RunFacts, PgRows<Out>), StorageError> {
        let prepared = self.prepare(
            plan,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        )?;
        prepared
            .db
            .open_stream(
                &prepared.template,
                &prepared.params,
                prepared.tables.into(),
                prepared.exact_output_total,
            )
            .await
    }
}

impl<T: Queryable> PgSource for PgRelated<T> {
    type Tables = Vec<String>;

    fn prepare(
        &self,
        plan: &LogicalPlan<T>,
        demand: TerminalDemand,
    ) -> Result<RelationalQuery<'_, PgDatabase>, StorageError> {
        RelationalQuery::related(
            &self.db,
            &self.relation,
            plan,
            demand,
            self.exact_output_total,
        )
    }
}

impl<Shape: Queryable> PgSource for PgJoined<Shape> {
    type Tables = Vec<String>;

    fn prepare(
        &self,
        plan: &LogicalPlan<Shape>,
        demand: TerminalDemand,
    ) -> Result<RelationalQuery<'_, PgDatabase>, StorageError> {
        RelationalQuery::joined(&self.tree, plan, demand, |leaf| (&leaf.db, &leaf.relation))
    }
}

macro_rules! pg_execution {
    ([$($source_lt:lifetime,)?] $source:ty, $row:ident, $future_lt:lifetime) => {
        impl<$($source_lt,)? $row: Queryable> linqr::inspect::ExplainSource for $source {
            type Explanation = ExplainFuture<$future_lt>;

            fn explain_plan(self, plan: LogicalPlan<$row>, logical: String) -> Self::Explanation {
                Box::pin(async move {
                    let prepared = self.prepare(&plan, Fetch::All.into())?;
                    let (art, cache_hit) = compile_cached_pg(&prepared.template).map_err(StorageError::unsupported)?;
                    let bound = PgBindings::new(&art, &prepared.params)?;
                    let mut builder = bound.query("EXPLAIN (FORMAT JSON, COSTS OFF) ", &art, prepared.tables.as_ref());
                    let row = builder.build().fetch_one(&prepared.db.pool).await.map_err(map_sqlx_error)?;
                    let report: sqlx::types::JsonValue = row.try_get(0).map_err(map_sqlx_error)?;
                    let mut steps = Vec::new();
                    pg_steps(&report[0]["Plan"], &mut steps);
                    Ok(ExecutionPlan { engine: "PostgreSQL", logical, cache_hit, steps })
                })
            }
        }

        impl<$($source_lt,)? $row: Queryable> AsyncExecutor for $source {
            type Error = StorageError;
            type FetchFuture<Out: FromRow> = TryMapFuture<
                BoxFuture<$future_lt, Result<Vec<Vec<Scalar>>, StorageError>>,
                fn(Vec<Vec<Scalar>>) -> Result<Vec<Out>, StorageError>,
            >;

            fn fetch_async<Out: FromRow>(
                self,
                plan: LogicalPlan<$row>,
                fetch: Fetch,
            ) -> Self::FetchFuture<Out> {
                let future: BoxFuture<$future_lt, Result<Vec<Vec<Scalar>>, StorageError>> =
                    Box::pin(async move {
                        let prepared = self.prepare(&plan, fetch.into())?;
                        prepared.db.exec_template_projected(
                            &prepared.template,
                            &prepared.params,
                            prepared.tables.as_ref(),
                        ).await
                    });
                TryMapFuture::new(future, decode_rows::<Out>)
            }
        }

        impl<$($source_lt,)? $row: Queryable> Terminals for $source {
            type Count = BoxFuture<$future_lt, Result<usize, StorageError>>;
            type Exists = BoxFuture<$future_lt, Result<bool, StorageError>>;

            fn run_count(self, plan: LogicalPlan<$row>) -> Self::Count {
                Box::pin(async move {
                    let prepared = self.prepare(&plan, TerminalDemand::Count)?;
                    prepared.db.exec_template_count(
                        &prepared.template,
                        &prepared.params,
                        prepared.tables.as_ref(),
                    ).await
                })
            }

            fn run_exists(self, plan: LogicalPlan<$row>) -> Self::Exists {
                Box::pin(async move {
                    let prepared = self.prepare(&plan, TerminalDemand::Exists)?;
                    prepared.db.exec_template_exists(
                        &prepared.template,
                        &prepared.params,
                        prepared.tables.as_ref(),
                    ).await
                })
            }
        }

        impl<$($source_lt,)? $row: Queryable> CardinalitySource for $source {
            type Decision = BoxFuture<$future_lt, Result<bool, StorageError>>;

            fn run_cardinality(self, plan: LogicalPlan<$row>, question: Cardinality) -> Self::Decision {
                Box::pin(async move {
                    let mut prepared = self.prepare(&plan, TerminalDemand::Count)?;
                    if let Some(answer) = question.decisive(0) {
                        return Ok(answer);
                    }
                    prepared.bound_count(question.bound())?;
                    let selected = prepared.db.exec_template_count(
                        &prepared.template,
                        &prepared.params,
                        prepared.tables.as_ref(),
                    ).await?;
                    Ok(question.finish(selected))
                })
            }
        }

        impl<$($source_lt,)? $row: Queryable> AggregateSource for $source {
            type AggregateResult<Out: FromRow> = TryMapFuture<
                BoxFuture<$future_lt, Result<Vec<Scalar>, StorageError>>,
                fn(Vec<Scalar>) -> Result<Out, StorageError>,
            >;

            fn run_aggregate<Out: FromRow>(
                self,
                plan: LogicalPlan<$row>,
                ops: Vec<AggregateOp>,
            ) -> Self::AggregateResult<Out> {
                let future: BoxFuture<$future_lt, Result<Vec<Scalar>, StorageError>> =
                    Box::pin(async move {
                        let prepared =
                            self.prepare(&plan, TerminalDemand::Aggregate(ops))?;
                        prepared.db.exec_template_aggregate(
                            &prepared.template,
                            &prepared.params,
                            prepared.tables.as_ref(),
                        ).await
                    });
                TryMapFuture::new(future, decode_row::<Out>)
            }
        }

        impl<$($source_lt,)? $row: Queryable, Out: FromRow, M> PagingSource<Out, M> for $source {
            type Pager<'a>
                = PgPager<'a, Out>
            where
                Self: 'a,
                M: 'a;

            fn open_pager<'a>(self, plan: Plan<$row, Out, M>) -> Self::Pager<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                AsyncPager::new(Box::pin(async move { self.open_rows(&plan).await }))
            }
        }

        impl<$($source_lt,)? $row: Queryable, Out: FromRow, M> WatchSource<Out, M> for $source {
            type Item = Out;
            type Error = StorageError;
            type Run<'a>
                = PgWatch<'a>
            where
                Self: 'a,
                M: 'a;

            fn run_watch<'a>(self, plan: Plan<$row, Out, M>, watcher: Watcher<'a, Out>) -> Self::Run<'a>
            where
                Self: 'a,
                Out: 'a,
                M: 'a,
            {
                Box::pin(async move {
                    let (facts, mut rows) = self.open_rows(&plan).await?;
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

pg_execution!(['table,] &'table AsyncPgTable<T>, T, 'table);
pg_execution!(['table,] &'table ScopedPgTable<T>, T, 'table);
pg_execution!([] PgRelated<T>, T, 'static);
pg_execution!([] PgJoined<Shape>, Shape, 'static);

// ============================================================================
// Live PostgreSQL server discovery helper for test suites
// ============================================================================

/// Server discovery and session-scoped fixtures for live PostgreSQL suites.
pub mod live {
    use super::{map_sqlx_error, quote_ident, AsyncPgTable, PgDatabase, Queryable, StorageError};
    use std::any::TypeId;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;

    /// One private session per sequential test suite. PostgreSQL removes its temporary
    /// tables on disconnect, even when a failing case unwinds. Separate input positions
    /// keep self-joins independent. Load outside the runtime, before reading each case.
    pub struct Fixture<'a> {
        rt: &'a tokio::runtime::Runtime,
        db: PgDatabase,
        names: RefCell<HashMap<(TypeId, usize), String>>,
    }

    impl<'a> Fixture<'a> {
        pub fn connect(rt: &'a tokio::runtime::Runtime, uri: &str) -> Result<Self, StorageError> {
            let pool = rt
                .block_on(async {
                    sqlx::postgres::PgPoolOptions::new()
                        .max_connections(1)
                        .max_lifetime(None)
                        .idle_timeout(None)
                        .after_connect(|conn, _| {
                            Box::pin(async move {
                                sqlx::query("SET search_path TO pg_temp, pg_catalog")
                                    .execute(conn)
                                    .await?;
                                Ok(())
                            })
                        })
                        .connect(uri)
                        .await
                })
                .map_err(map_sqlx_error)?;
            Ok(Self {
                rt,
                db: PgDatabase::new(pool),
                names: RefCell::new(HashMap::new()),
            })
        }

        pub fn load<T: Queryable>(
            &self,
            slot: usize,
            rows: &[T],
        ) -> Result<AsyncPgTable<T>, StorageError> {
            let encoded = PgDatabase::encode_seed(rows)?;
            let mut names = self.names.borrow_mut();
            let key = (TypeId::of::<T>(), slot);
            let name = if let Some(name) = names.get(&key) {
                let sql = format!("DELETE FROM pg_temp.{}", quote_ident(name));
                self.rt
                    .block_on(sqlx::query(&sql).execute(self.db.pool()))
                    .map_err(map_sqlx_error)?;
                name.clone()
            } else {
                let name = format!("linqr_fixture_{}", names.len());
                self.rt
                    .block_on(self.db.create_schema::<T>(&name, "TEMP"))?;
                names.insert(key, name.clone());
                name
            };
            let table = self.db.table_named(name);
            self.rt.block_on(self.db.insert_seed(&table, &encoded))?;
            Ok(table)
        }
    }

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
