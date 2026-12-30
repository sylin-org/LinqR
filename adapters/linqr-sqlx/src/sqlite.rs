//! Headless SQLite execution over [`sqlx::SqlitePool`] and caller-owned [`sqlx::Transaction`]s,
//! sharing value-free [`CompiledRelational`] templates via [`ArtifactCache`](linqr_store::ArtifactCache)
//! using [`RelationalDialect::SqliteHeadless`].

use crate::cursor::{NativeRow, SqlxCursor};
use crate::shared::{Target, on_target};
use crate::{
    SQLITE_CACHE, SqliteChunkCompiler, SqlxRefusal, map_shape_refusal, map_sqlx_error,
    map_value_issue, push_sqlite_chunks,
};
use linqr::RunFacts;
use linqr_store::sql::{
    CompiledRelational, RelationalDialect, RelationalValue, bind_relational_params,
    compile_relational, table_name,
};
use linqr_store::{
    ArtifactCache, AsyncDriver, BoxFuture, Db, Decimal, DriverBase, ExecutionPlan, ExplainFuture,
    FromRow, PhysicalRequest, PhysicalTemplate, PlanCompiler, Scalar, Schema, StorageError,
    ValueKind, ValueType, canonical_finite_f64, enum_value, exact_int_to_f64,
};
use sqlx::sqlite::SqliteRow;
use sqlx::{QueryBuilder, Row, SqliteConnection, SqlitePool, TypeInfo, ValueRef};
use std::fmt;
use std::sync::Arc;
use tokio::sync::Mutex;

struct SqliteCountedCompiler;
impl PlanCompiler for SqliteCountedCompiler {
    type Artifact = CompiledRelational;
    type Refusal = SqlxRefusal;

    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal> {
        compile_relational(template, RelationalDialect::SqliteHeadless, true)
            .map_err(map_shape_refusal)
    }
}

pub(crate) static SQLITE_COUNTED_CACHE: ArtifactCache<CompiledRelational> = ArtifactCache::new();

struct SqliteBindings(Vec<RelationalValue>);

impl SqliteBindings {
    fn new(art: &CompiledRelational, params: &[Scalar]) -> Result<Self, StorageError> {
        bind_relational_params(&art.binds, params, RelationalDialect::SqliteHeadless)
            .map(Self)
            .map_err(map_value_issue)
    }

    fn query(
        &self,
        prefix: &'static str,
        art: &CompiledRelational,
        tables: &[String],
    ) -> Result<QueryBuilder<sqlx::Sqlite>, StorageError> {
        let mut builder = QueryBuilder::new(prefix);
        push_sqlite_chunks(&mut builder, &art.chunks, &self.0, Some(tables))?;
        Ok(builder)
    }
}

fn compile_cached_sqlite(
    tpl: &PhysicalTemplate,
) -> Result<(Arc<CompiledRelational>, bool), SqlxRefusal> {
    SQLITE_CACHE.get_or_compile::<SqliteChunkCompiler>(tpl)
}

fn compile_cached_counted_sqlite(
    tpl: &PhysicalTemplate,
) -> Result<(Arc<CompiledRelational>, bool), SqlxRefusal> {
    SQLITE_COUNTED_CACHE.get_or_compile::<SqliteCountedCompiler>(tpl)
}

fn decode_sqlite_cell(row: &SqliteRow, idx: usize, ty: ValueType) -> Result<Scalar, StorageError> {
    match ty.kind {
        ValueKind::Null => Ok(Scalar::Null),
        ValueKind::Bool => {
            let v: Option<i64> = row.try_get(idx).map_err(map_sqlx_error)?;
            Ok(v.map_or(Scalar::Null, |n| Scalar::Bool(n != 0)))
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
                    "negative SQLite integer {n} cannot decode into unsigned column"
                ))),
            }
        }
        ValueKind::F64 => {
            let raw = row.try_get_raw(idx).map_err(map_sqlx_error)?;
            if raw.is_null() {
                return Ok(Scalar::Null);
            }
            match raw.type_info().name() {
                "INTEGER" => {
                    let v: i64 = row.try_get(idx).map_err(map_sqlx_error)?;
                    exact_int_to_f64(v)
                }
                "REAL" => {
                    let f: f64 = row.try_get(idx).map_err(map_sqlx_error)?;
                    canonical_finite_f64(f)
                        .map(Scalar::F64)
                        .ok_or_else(|| StorageError::value(SqlxRefusal::NonFiniteFloat))
                }
                other => Err(StorageError::engine(format!(
                    "a stored {other} is not a value of type F64"
                ))),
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
        ValueKind::Duration => {
            let v: Option<i64> = row.try_get(idx).map_err(map_sqlx_error)?;
            Ok(v.map_or(Scalar::Null, Scalar::Duration))
        }
        ValueKind::Date => {
            let v: Option<i64> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Ok(Scalar::Null),
                Some(d) => i32::try_from(d)
                    .map(Scalar::Date)
                    .map_err(|_| StorageError::engine("SQLite date integer out of i32 range")),
            }
        }
        ValueKind::Uuid => {
            let v: Option<&[u8]> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Ok(Scalar::Null),
                Some(bytes) => {
                    let arr: [u8; 16] = bytes.try_into().map_err(|_| {
                        StorageError::engine(format!(
                            "expected 16-byte UUID blob, got {} bytes",
                            bytes.len()
                        ))
                    })?;
                    Ok(Scalar::Uuid(u128::from_be_bytes(arr)))
                }
            }
        }
        ValueKind::Decimal => {
            let v: Option<&[u8]> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Ok(Scalar::Null),
                Some(bytes) => {
                    let arr: [u8; 24] = bytes.try_into().map_err(|_| {
                        StorageError::engine(format!(
                            "expected 24-byte decimal blob, got {} bytes",
                            bytes.len()
                        ))
                    })?;
                    Decimal::from_ordered_bytes(arr)
                        .map(Scalar::Decimal)
                        .ok_or_else(|| StorageError::engine("invalid 24-byte decimal blob"))
                }
            }
        }
        ValueKind::Vector(dim) => {
            let v: Option<&[u8]> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Ok(Scalar::Null),
                Some(bytes) => {
                    let expected = usize::from(dim) * 4;
                    if bytes.len() != expected {
                        return Err(StorageError::engine(format!(
                            "expected {expected}-byte vector blob, got {} bytes",
                            bytes.len()
                        )));
                    }
                    let mut coords = Vec::with_capacity(usize::from(dim));
                    for &chunk in bytes.as_chunks::<4>().0 {
                        let f = f32::from_le_bytes(chunk);
                        if !f.is_finite() {
                            return Err(StorageError::engine(
                                "non-finite float coordinate in stored vector blob",
                            ));
                        }
                        coords.push(if f == 0.0 { 0.0 } else { f });
                    }
                    Ok(Scalar::Vector(linqr::VectorData::from_slice(&coords)))
                }
            }
        }
        ValueKind::Enum(meta) => {
            let v: Option<&str> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Ok(Scalar::Null),
                Some(name) => enum_value(meta, name).ok_or_else(|| {
                    StorageError::engine(format!("`{name}` is not a variant of the stored enum"))
                }),
            }
        }
        ValueKind::List => Err(StorageError::engine(
            "a projected relational output is never a list",
        )),
        _ => Err(StorageError::engine(
            "unsupported SQLite output column kind",
        )),
    }
}

impl NativeRow for SqliteRow {
    const CELL_ERROR: &'static str = "SQLite cell decode failed";

    fn cell(&self, idx: usize, ty: ValueType) -> Result<Scalar, StorageError> {
        decode_sqlite_cell(self, idx, ty)
    }

    fn count_at(&self, idx: usize) -> Result<i64, StorageError> {
        self.try_get(idx).map_err(map_sqlx_error)
    }
}

/// Entrypoint for building LinqR [`Db`] handles backed by a SQLx SQLite pool or transaction.
pub struct SqlxSqlite;

impl SqlxSqlite {
    /// Wraps a borrowed [`sqlx::SqlitePool`] in a LinqR [`Db`].
    pub fn pool<'a>(pool: &'a SqlitePool) -> Db<'a, SqlxSqliteDriver<'a>> {
        Db::new(SqlxSqliteDriver {
            seek_keys: Vec::new(),
            target: Target::PoolRef(pool),
        })
    }

    /// Wraps an owned [`sqlx::SqlitePool`] in a `'static` LinqR [`Db`].
    pub fn from_pool(pool: SqlitePool) -> Db<'static, SqlxSqliteDriver<'static>> {
        Db::new(SqlxSqliteDriver {
            seek_keys: Vec::new(),
            target: Target::PoolOwned(Arc::new(pool)),
        })
    }

    /// Connects a new [`sqlx::SqlitePool`] to `uri` and returns a `'static` LinqR [`Db`].
    pub async fn connect(
        uri: &str,
    ) -> Result<Db<'static, SqlxSqliteDriver<'static>>, StorageError> {
        let pool = SqlitePool::connect(uri).await.map_err(map_sqlx_error)?;
        Ok(Self::from_pool(pool))
    }

    /// Participates in a caller-owned uncommitted [`sqlx::Transaction`].
    ///
    /// Multiple `db.table::<T>()` handles created from the returned [`Db`] share the same
    /// transaction lock and can join and run queries against uncommitted writes before commit or
    /// rollback.
    pub fn tx<'a, 'c>(
        tx: &'a mut sqlx::Transaction<'c, sqlx::Sqlite>,
    ) -> Db<'a, SqlxSqliteDriver<'a>>
    where
        'c: 'a,
    {
        let conn: &'a mut SqliteConnection = tx;
        Db::new(SqlxSqliteDriver {
            seek_keys: Vec::new(),
            target: Target::Tx(Arc::new(Mutex::new(conn))),
        })
    }
}

/// [`linqr_store`] driver executing LinqR queries on SQLx SQLite pools and transactions using
/// [`RelationalDialect::SqliteHeadless`].
#[derive(Clone)]
pub struct SqlxSqliteDriver<'a> {
    target: Target<'a, sqlx::Sqlite>,
    seek_keys: Vec<(usize, &'static Schema)>,
}

impl fmt::Debug for SqlxSqliteDriver<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.target {
            Target::PoolRef(_) => f.write_str("SqlxSqliteDriver::PoolRef(..)"),
            Target::PoolOwned(_) => f.write_str("SqlxSqliteDriver::PoolOwned(..)"),
            Target::Tx(_) => f.write_str("SqlxSqliteDriver::Tx(..)"),
        }
    }
}

impl SqlxSqliteDriver<'_> {
    /// Returns the underlying [`SqlitePool`] when backed by a pool (`None` inside [`SqlxSqlite::tx`]).
    pub fn pool(&self) -> Option<&SqlitePool> {
        self.target.pool()
    }

    async fn fetch_checked(
        &self,
        conn: &mut SqliteConnection,
        mut builder: QueryBuilder<sqlx::Sqlite>,
        tables: &[String],
    ) -> Result<Vec<SqliteRow>, StorageError> {
        for &(slot, schema) in &self.seek_keys {
            verify_on(conn, schema, &tables[slot])
                .await
                .map_err(|error| {
                    if matches!(
                        error.reason::<linqr_store::SchemaDrift>(),
                        Some(linqr_store::SchemaDrift::MissingUniqueKey { .. })
                    ) {
                        StorageError::unsupported("seek_after requires a unique SQLite key")
                    } else {
                        error
                    }
                })?;
        }
        builder
            .build()
            .fetch_all(conn)
            .await
            .map_err(map_sqlx_error)
    }

    async fn fetch_all_bound(
        &self,
        prefix: &'static str,
        bound: &SqliteBindings,
        art: &CompiledRelational,
        tables: &[String],
    ) -> Result<Vec<SqliteRow>, StorageError> {
        let mut builder = bound.query(prefix, art, tables)?;
        if !self.seek_keys.is_empty() {
            // Keep catalog reads and the page on one connection and snapshot.
            if let Some(pool) = self.pool() {
                let mut tx = pool.begin().await.map_err(map_sqlx_error)?;
                let rows = self.fetch_checked(&mut tx, builder, tables).await?;
                tx.commit().await.map_err(map_sqlx_error)?;
                return Ok(rows);
            }
            if let Target::Tx(tx) = &self.target {
                return self.fetch_checked(*tx.lock().await, builder, tables).await;
            }
        }
        on_target!(self.target, |executor| {
            builder.build().fetch_all(executor).await
        })
        .map_err(map_sqlx_error)
    }

    async fn fetch_one_bound(
        &self,
        prefix: &'static str,
        bound: &SqliteBindings,
        art: &CompiledRelational,
        tables: &[String],
    ) -> Result<SqliteRow, StorageError> {
        if !self.seek_keys.is_empty() {
            return self
                .fetch_all_bound(prefix, bound, art, tables)
                .await?
                .pop()
                .ok_or_else(|| map_sqlx_error(sqlx::Error::RowNotFound));
        }
        on_target!(self.target, |executor| {
            let mut builder = bound.query(prefix, art, tables)?;
            builder.build().fetch_one(executor).await
        })
        .map_err(map_sqlx_error)
    }

    async fn exec_template_projected(
        &self,
        tpl: &PhysicalTemplate,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let (art, _) = compile_cached_sqlite(tpl).map_err(StorageError::unsupported)?;
        let bound = SqliteBindings::new(&art, params)?;
        let rows = self.fetch_all_bound("", &bound, &art, tables).await?;
        rows.iter().map(|r| r.scalars(&art.outputs)).collect()
    }
}

impl linqr_store::SplitDriver for SqlxSqliteDriver<'_> {
    fn check_native(&self, template: &PhysicalTemplate) -> Result<(), StorageError> {
        SqliteChunkCompiler::compile(template)
            .map(drop)
            .map_err(StorageError::unsupported)
    }
    fn check_values(&self, params: &[Scalar]) -> Result<(), StorageError> {
        bind_relational_params(&[], params, RelationalDialect::SqliteHeadless)
            .map(drop)
            .map_err(map_value_issue)
    }
}

impl<'a> DriverBase for SqlxSqliteDriver<'a> {
    type Family = linqr::AsyncAdapter;
    type Explanation = ExplainFuture<'a>;
    const ASSUME_UNIQUE_KEYS: bool = false;

    fn require_unique_key(
        &mut self,
        slot: usize,
        schema: &'static Schema,
    ) -> Result<(), StorageError> {
        self.seek_keys.push((slot, schema));
        Ok(())
    }

    fn default_relation_name(&self, schema: &'static Schema) -> String {
        table_name(schema)
    }

    fn same_database(&self, other: &Self) -> bool {
        self.target.same_database(&other.target)
    }

    fn cross_database_error() -> StorageError {
        StorageError::unsupported(SqlxRefusal::CrossDatabaseJoin)
    }

    fn explain_request(&self, req: PhysicalRequest<'_>, description: String) -> Self::Explanation {
        let driver = self.clone();
        let template = req.template;
        let params = req.params;
        let tables = req.relations.to_vec();
        Box::pin(async move {
            let (art, cache_hit) =
                compile_cached_sqlite(&template).map_err(StorageError::unsupported)?;
            let bound = SqliteBindings::new(&art, &params)?;
            let rows = driver
                .fetch_all_bound("EXPLAIN QUERY PLAN ", &bound, &art, &tables)
                .await?;
            let mut steps = Vec::with_capacity(rows.len());
            for row in rows {
                let detail: String = row.try_get(3).map_err(map_sqlx_error)?;
                steps.push(linqr_store::sql::sqlite_plan_step(&detail));
            }
            Ok(ExecutionPlan {
                engine: "SQLite (sqlx)",
                logical: description,
                cache_hit,
                steps,
            })
        })
    }

    fn explain_error(error: StorageError) -> Self::Explanation {
        Box::pin(std::future::ready(Err(error)))
    }
}

impl<'a> AsyncDriver<'a> for SqlxSqliteDriver<'a> {
    type Cursor<'c>
        = SqlxCursor
    where
        Self: 'c;

    fn query_rows_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        _exact_output_total: bool,
    ) -> BoxFuture<'a, Result<Vec<Vec<Scalar>>, StorageError>> {
        Box::pin(async move {
            self.exec_template_projected(&template, &params, &relations)
                .await
        })
    }

    fn query_decoded_async<Out: FromRow>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        _exact_output_total: bool,
    ) -> BoxFuture<'a, Result<Vec<Out>, StorageError>>
    where
        Self: Sized + 'a,
    {
        Box::pin(async move {
            let (art, _) = compile_cached_sqlite(&template).map_err(StorageError::unsupported)?;
            let bound = SqliteBindings::new(&art, &params)?;
            let rows = self.fetch_all_bound("", &bound, &art, &relations).await?;
            rows.iter()
                .map(|r| r.decode_into::<Out>(&art.outputs))
                .collect()
        })
    }

    fn query_count_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<usize, StorageError>> {
        Box::pin(async move {
            let (art, _) = compile_cached_sqlite(&template).map_err(StorageError::unsupported)?;
            let bound = SqliteBindings::new(&art, &params)?;
            let row = self.fetch_one_bound("", &bound, &art, &relations).await?;
            let n: i64 = row.try_get(0).map_err(map_sqlx_error)?;
            usize::try_from(n).map_err(StorageError::engine)
        })
    }

    fn query_exists_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<bool, StorageError>> {
        Box::pin(async move {
            let (art, _) = compile_cached_sqlite(&template).map_err(StorageError::unsupported)?;
            let bound = SqliteBindings::new(&art, &params)?;
            let row = self.fetch_one_bound("", &bound, &art, &relations).await?;
            let n: i64 = row.try_get(0).map_err(map_sqlx_error)?;
            Ok(n != 0)
        })
    }

    fn open_cursor_async<'c>(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
        exact_output_total: bool,
    ) -> BoxFuture<'c, Result<(RunFacts, Self::Cursor<'c>), StorageError>>
    where
        Self: 'c,
    {
        Box::pin(async move {
            if let Some(pool) = self.pool().cloned().filter(|_| self.seek_keys.is_empty()) {
                let (art, _) = if exact_output_total {
                    compile_cached_counted_sqlite(&template)
                } else {
                    compile_cached_sqlite(&template)
                }
                .map_err(StorageError::unsupported)?;
                let bound = SqliteBindings::new(&art, &params)?;

                SqlxCursor::start(
                    "SQLite stream closed before startup",
                    move |sink| async move {
                        let mut builder = bound.query("", &art, &relations)?;
                        let query = builder.build();
                        sink.forward(query.fetch(&pool), &art.outputs, exact_output_total)
                            .await
                    },
                )
                .await
            } else {
                let rows = self
                    .exec_template_projected(&template, &params, &relations)
                    .await?;
                Ok(SqlxCursor::buffered(rows, exact_output_total))
            }
        })
    }
}

impl<'a> linqr_store::VerifySchema for SqlxSqliteDriver<'a> {
    type Verification = BoxFuture<'a, Result<(), StorageError>>;

    fn verify_schema(self, schema: &'static Schema, relation: String) -> Self::Verification {
        Box::pin(async move {
            match &self.target {
                Target::Tx(tx) => verify_on(*tx.lock().await, schema, &relation).await,
                _ => {
                    let mut tx = self.pool().unwrap().begin().await.map_err(map_sqlx_error)?;
                    verify_on(&mut tx, schema, &relation).await?;
                    tx.commit().await.map_err(map_sqlx_error)
                }
            }
        })
    }
}

async fn verify_on(
    conn: &mut SqliteConnection,
    schema: &'static Schema,
    relation: &str,
) -> Result<(), StorageError> {
    use linqr_store::sql::{SqliteColumnInfo, verify_sqlite_catalog};
    let info_sql = linqr_store::sql::SQLITE_COLUMNS;
    let info_rows = sqlx::query(info_sql)
        .bind(relation)
        .fetch_all(&mut *conn)
        .await
        .map_err(map_sqlx_error)?;

    let mut columns = Vec::with_capacity(info_rows.len());
    for row in &info_rows {
        columns.push(SqliteColumnInfo {
            name: row.try_get::<String, _>(0).map_err(map_sqlx_error)?,
            decl_type: row.try_get::<String, _>(1).map_err(map_sqlx_error)?,
            notnull: row.try_get::<i64, _>(2).map_err(map_sqlx_error)? != 0,
            pk: row.try_get::<i64, _>(3).map_err(map_sqlx_error)?,
        });
    }

    let mut unique_indexes = Vec::new();
    if !columns.is_empty() && !schema.key.is_empty() {
        let idx_sql = linqr_store::sql::SQLITE_UNIQUE_INDEXES;
        let idx_rows = sqlx::query(idx_sql)
            .bind(relation)
            .fetch_all(&mut *conn)
            .await
            .map_err(map_sqlx_error)?;

        let ii_sql = "SELECT name FROM pragma_index_info(?1)";
        for row in &idx_rows {
            let idx_name: String = row.try_get(0).map_err(map_sqlx_error)?;
            let ii_rows = sqlx::query(ii_sql)
                .bind(&idx_name)
                .fetch_all(&mut *conn)
                .await
                .map_err(map_sqlx_error)?;
            let cols = ii_rows
                .iter()
                .map(|row| row.try_get::<String, _>(0))
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sqlx_error)?;
            if !cols.is_empty() {
                unique_indexes.push(cols);
            }
        }
    }

    let ddl_sql =
        "SELECT sql FROM sqlite_master WHERE type IN ('table', 'view') AND lower(name) = lower(?1)";
    let create_sql: Option<String> = sqlx::query_scalar(ddl_sql)
        .bind(relation)
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_sqlx_error)?
        .flatten();

    verify_sqlite_catalog(
        relation,
        schema,
        &columns,
        &unique_indexes,
        create_sql.as_deref(),
    )
}
