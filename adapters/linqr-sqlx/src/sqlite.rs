//! Headless SQLite execution over [`sqlx::SqlitePool`] and caller-owned [`sqlx::Transaction`]s,
//! sharing value-free [`CompiledRelational`] templates via [`ArtifactCache`](linqr_store::ArtifactCache)
//! using [`RelationalDialect::SqliteHeadless`].

use crate::cursor::SqlxCursor;
use crate::{
    map_shape_refusal, map_sqlx_error, map_value_issue, push_sqlite_chunks, SqliteChunkCompiler,
    SqlxRefusal, SQLITE_CACHE,
};
use linqr::RunFacts;
use linqr_store::sql::{
    bind_relational_params, compile_relational, table_name, CompiledRelational, RelationalDialect,
    RelationalValue,
};
use linqr_store::{
    canonical_finite_f64, decode_from_access, enum_value, exact_int_to_f64, ArtifactCache,
    AsyncDriver, BoxFuture, Db, Decimal, DecodeError, DriverBase, ExecutionPlan, ExplainFuture,
    FromRow, PhysicalRequest, PhysicalTemplate, PlanCompiler, PlanStep, RowAccess, Scalar, Schema,
    StepKind, StorageError, ValueKind, ValueType,
};
use sqlx::sqlite::SqliteRow;
use sqlx::{QueryBuilder, Row, SqliteConnection, SqlitePool, TypeInfo, ValueRef};
use std::fmt;
use std::future::poll_fn;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Mutex};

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
                    for chunk in bytes.chunks_exact(4) {
                        let f = f32::from_le_bytes(chunk.try_into().expect("4-byte chunk"));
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

fn decode_sqlite_row(
    row: &SqliteRow,
    outputs: &[ValueType],
) -> Result<Vec<Scalar>, StorageError> {
    (0..outputs.len())
        .map(|i| decode_sqlite_cell(row, i, outputs[i]))
        .collect()
}

struct SqlxSqliteRowAccess<'r, 'o> {
    row: &'r SqliteRow,
    outputs: &'o [ValueType],
    col: usize,
    storage_err: Option<StorageError>,
}

impl RowAccess for SqlxSqliteRowAccess<'_, '_> {
    #[inline]
    fn next_scalar(&mut self) -> Result<Option<Scalar>, DecodeError> {
        let Some(&ty) = self.outputs.get(self.col) else {
            return Ok(None);
        };
        let idx = self.col;
        self.col += 1;
        match decode_sqlite_cell(self.row, idx, ty) {
            Ok(scalar) => Ok(Some(scalar)),
            Err(err) => {
                self.storage_err = Some(err);
                Err(DecodeError("SQLite cell decode failed".into()))
            }
        }
    }
}

fn decode_sqlite_row_into<Out: FromRow>(
    row: &SqliteRow,
    outputs: &[ValueType],
) -> Result<Out, StorageError> {
    let mut access = SqlxSqliteRowAccess {
        row,
        outputs,
        col: 0,
        storage_err: None,
    };
    decode_from_access::<Out, _>(&mut access).map_err(|decode_err| {
        access
            .storage_err
            .unwrap_or_else(|| StorageError::engine(decode_err))
    })
}

/// Entrypoint for building LinqR [`Db`] handles backed by a SQLx SQLite pool or transaction.
pub struct SqlxSqlite;

impl SqlxSqlite {
    /// Wraps a borrowed [`sqlx::SqlitePool`] in a LinqR [`Db`].
    pub fn pool<'a>(pool: &'a SqlitePool) -> Db<'a, SqlxSqliteDriver<'a>> {
        Db::new(SqlxSqliteDriver {
            target: SqliteTarget::PoolRef(pool),
        })
    }

    /// Wraps an owned [`sqlx::SqlitePool`] in a `'static` LinqR [`Db`].
    pub fn from_pool(pool: SqlitePool) -> Db<'static, SqlxSqliteDriver<'static>> {
        Db::new(SqlxSqliteDriver {
            target: SqliteTarget::PoolOwned(Arc::new(pool)),
        })
    }

    /// Connects a new [`sqlx::SqlitePool`] to `uri` and returns a `'static` LinqR [`Db`].
    pub async fn connect(uri: &str) -> Result<Db<'static, SqlxSqliteDriver<'static>>, StorageError> {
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
        let conn: &'a mut SqliteConnection = &mut **tx;
        Db::new(SqlxSqliteDriver {
            target: SqliteTarget::Tx(Arc::new(Mutex::new(conn))),
        })
    }
}

#[derive(Clone)]
enum SqliteTarget<'a> {
    PoolRef(&'a SqlitePool),
    PoolOwned(Arc<SqlitePool>),
    Tx(Arc<Mutex<&'a mut SqliteConnection>>),
}

impl SqliteTarget<'_> {
    fn pool(&self) -> Option<&SqlitePool> {
        match self {
            Self::PoolRef(p) => Some(p),
            Self::PoolOwned(p) => Some(p),
            Self::Tx(_) => None,
        }
    }
}

/// [`linqr_store`] driver executing LinqR queries on SQLx SQLite pools and transactions using
/// [`RelationalDialect::SqliteHeadless`].
#[derive(Clone)]
pub struct SqlxSqliteDriver<'a> {
    target: SqliteTarget<'a>,
}

impl fmt::Debug for SqlxSqliteDriver<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.target {
            SqliteTarget::PoolRef(_) => f.write_str("SqlxSqliteDriver::PoolRef(..)"),
            SqliteTarget::PoolOwned(_) => f.write_str("SqlxSqliteDriver::PoolOwned(..)"),
            SqliteTarget::Tx(_) => f.write_str("SqlxSqliteDriver::Tx(..)"),
        }
    }
}

impl SqlxSqliteDriver<'_> {
    /// Returns the underlying [`SqlitePool`] when backed by a pool (`None` inside [`SqlxSqlite::tx`]).
    pub fn pool(&self) -> Option<&SqlitePool> {
        match &self.target {
            SqliteTarget::PoolRef(pool) => Some(pool),
            SqliteTarget::PoolOwned(pool) => Some(pool),
            SqliteTarget::Tx(_) => None,
        }
    }

    async fn fetch_all_bound(
        &self,
        prefix: &'static str,
        bound: &SqliteBindings,
        art: &CompiledRelational,
        tables: &[String],
    ) -> Result<Vec<SqliteRow>, StorageError> {
        match &self.target {
            SqliteTarget::PoolRef(pool) => {
                let mut builder = bound.query(prefix, art, tables)?;
                builder.build().fetch_all(*pool).await
            }
            SqliteTarget::PoolOwned(pool) => {
                let mut builder = bound.query(prefix, art, tables)?;
                builder.build().fetch_all(pool.as_ref()).await
            }
            SqliteTarget::Tx(tx) => {
                let mut guard = tx.lock().await;
                let mut builder = bound.query(prefix, art, tables)?;
                builder.build().fetch_all(&mut **guard).await
            }
        }
        .map_err(map_sqlx_error)
    }

    async fn fetch_one_bound(
        &self,
        prefix: &'static str,
        bound: &SqliteBindings,
        art: &CompiledRelational,
        tables: &[String],
    ) -> Result<SqliteRow, StorageError> {
        match &self.target {
            SqliteTarget::PoolRef(pool) => {
                let mut builder = bound.query(prefix, art, tables)?;
                builder.build().fetch_one(*pool).await
            }
            SqliteTarget::PoolOwned(pool) => {
                let mut builder = bound.query(prefix, art, tables)?;
                builder.build().fetch_one(pool.as_ref()).await
            }
            SqliteTarget::Tx(tx) => {
                let mut guard = tx.lock().await;
                let mut builder = bound.query(prefix, art, tables)?;
                builder.build().fetch_one(&mut **guard).await
            }
        }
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
        rows.iter()
            .map(|r| decode_sqlite_row(r, &art.outputs))
            .collect()
    }
}

impl<'a> DriverBase for SqlxSqliteDriver<'a> {
    type Family = linqr::AsyncAdapter;
    type Explanation = ExplainFuture<'a>;

    fn default_relation_name(&self, schema: &'static Schema) -> String {
        table_name(schema)
    }

    fn same_database(&self, other: &Self) -> bool {
        match (&self.target, &other.target) {
            (SqliteTarget::Tx(a), SqliteTarget::Tx(b)) => Arc::ptr_eq(a, b),
            (a, b) => match (a.pool(), b.pool()) {
                (Some(pa), Some(pb)) => Arc::ptr_eq(&pa.connect_options(), &pb.connect_options()),
                _ => false,
            },
        }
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
                let kind = if detail.contains("SEARCH")
                    || detail.contains("USING INDEX")
                    || detail.contains("USING COVERING INDEX")
                    || detail.contains("USING INTEGER PRIMARY KEY")
                    || detail.contains("USING PRIMARY KEY")
                {
                    StepKind::Index
                } else if detail.contains("SCAN") {
                    StepKind::Scan
                } else if detail.contains("USE TEMP B-TREE") {
                    StepKind::Sort
                } else {
                    StepKind::Other
                };
                steps.push(PlanStep::new(detail, kind));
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
                .map(|r| decode_sqlite_row_into::<Out>(r, &art.outputs))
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
            let pool = match &self.target {
                SqliteTarget::PoolRef(pool) => Some((*pool).clone()),
                SqliteTarget::PoolOwned(pool) => Some((**pool).clone()),
                SqliteTarget::Tx(_) => None,
            };

            if let Some(pool) = pool {
                let (art, _) = if exact_output_total {
                    compile_cached_counted_sqlite(&template)
                } else {
                    compile_cached_sqlite(&template)
                }
                .map_err(StorageError::unsupported)?;
                let bound = SqliteBindings::new(&art, &params)?;

                let (start_tx, start_rx) = oneshot::channel::<Option<u64>>();
                let (row_tx, row_rx) = mpsc::channel::<Vec<Scalar>>(32);

                let worker = tokio::spawn(async move {
                    let mut builder = bound.query("", &art, &relations)?;
                    let query = builder.build();
                    let mut stream = query.fetch(&pool);
                    let width = art.outputs.len();

                    if exact_output_total {
                        match poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
                            None => {
                                let _ = start_tx.send(Some(0));
                                return Ok(());
                            }
                            Some(Err(e)) => return Err(map_sqlx_error(e)),
                            Some(Ok(first)) => {
                                let total: i64 = first.try_get(width).map_err(map_sqlx_error)?;
                                let total_u64 =
                                    u64::try_from(total).map_err(StorageError::engine)?;
                                let decoded = decode_sqlite_row(&first, &art.outputs)?;
                                if start_tx.send(Some(total_u64)).is_err()
                                    || row_tx.send(decoded).await.is_err()
                                {
                                    return Ok(());
                                }
                            }
                        }
                    } else if start_tx.send(None).is_err() {
                        return Ok(());
                    }

                    while !row_tx.is_closed() {
                        match poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
                            None => break,
                            Some(Err(e)) => return Err(map_sqlx_error(e)),
                            Some(Ok(row)) => {
                                let decoded = decode_sqlite_row(&row, &art.outputs)?;
                                if row_tx.send(decoded).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Ok(())
                });

                let mut cursor = SqlxCursor::stream(row_rx, worker);
                match start_rx.await {
                    Ok(total) => {
                        cursor.set_total(total);
                        let facts = match total {
                            Some(n) => RunFacts::output(n),
                            None => RunFacts::unknown(),
                        };
                        Ok((facts, cursor))
                    }
                    Err(_) => {
                        cursor.finish_worker().await?;
                        Err(StorageError::engine("SQLite stream closed before startup"))
                    }
                }
            } else {
                let rows = self
                    .exec_template_projected(&template, &params, &relations)
                    .await?;
                let total = exact_output_total.then_some(rows.len() as u64);
                let facts = match total {
                    Some(n) => RunFacts::output(n),
                    None => RunFacts::unknown(),
                };
                Ok((facts, SqlxCursor::buffered(rows, total)))
            }
        })
    }
}

impl<'a> linqr_store::AsyncVerifySchema<'a> for SqlxSqliteDriver<'a> {
    fn verify_schema_async(
        self,
        schema: &'static Schema,
        relation: String,
    ) -> BoxFuture<'a, Result<(), StorageError>> {
        Box::pin(async move {
            use linqr_store::sql::{verify_sqlite_catalog, SqliteColumnInfo};
            let info_sql = "SELECT name, type, \"notnull\", pk FROM pragma_table_xinfo(?1)";
            let info_rows = match &self.target {
                SqliteTarget::PoolRef(p) => sqlx::query(info_sql).bind(&relation).fetch_all(*p).await,
                SqliteTarget::PoolOwned(p) => {
                    sqlx::query(info_sql)
                        .bind(&relation)
                        .fetch_all(p.as_ref())
                        .await
                }
                SqliteTarget::Tx(tx) => {
                    let mut conn = tx.lock().await;
                    sqlx::query(info_sql)
                        .bind(&relation)
                        .fetch_all(&mut **conn)
                        .await
                }
            }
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
                let idx_sql =
                    "SELECT name FROM pragma_index_list(?1) WHERE \"unique\" != 0 AND partial = 0";
                let idx_rows = match &self.target {
                    SqliteTarget::PoolRef(p) => {
                        sqlx::query(idx_sql).bind(&relation).fetch_all(*p).await
                    }
                    SqliteTarget::PoolOwned(p) => {
                        sqlx::query(idx_sql)
                            .bind(&relation)
                            .fetch_all(p.as_ref())
                            .await
                    }
                    SqliteTarget::Tx(tx) => {
                        let mut conn = tx.lock().await;
                        sqlx::query(idx_sql)
                            .bind(&relation)
                            .fetch_all(&mut **conn)
                            .await
                    }
                }
                .map_err(map_sqlx_error)?;

                let ii_sql = "SELECT name FROM pragma_index_info(?1)";
                for row in &idx_rows {
                    let idx_name: String = row.try_get(0).map_err(map_sqlx_error)?;
                    let ii_rows = match &self.target {
                        SqliteTarget::PoolRef(p) => {
                            sqlx::query(ii_sql).bind(&idx_name).fetch_all(*p).await
                        }
                        SqliteTarget::PoolOwned(p) => {
                            sqlx::query(ii_sql)
                                .bind(&idx_name)
                                .fetch_all(p.as_ref())
                                .await
                        }
                        SqliteTarget::Tx(tx) => {
                            let mut conn = tx.lock().await;
                            sqlx::query(ii_sql)
                                .bind(&idx_name)
                                .fetch_all(&mut **conn)
                                .await
                        }
                    }
                    .map_err(map_sqlx_error)?;
                    let mut cols = Vec::new();
                    for r in &ii_rows {
                        if let Some(c) =
                            r.try_get::<Option<String>, _>(0).map_err(map_sqlx_error)?
                        {
                            cols.push(c);
                        }
                    }
                    if !cols.is_empty() {
                        unique_indexes.push(cols);
                    }
                }
            }

            let ddl_sql = "SELECT sql FROM sqlite_master WHERE type IN ('table', 'view') AND lower(name) = lower(?1)";
            let create_sql: Option<String> = match &self.target {
                SqliteTarget::PoolRef(p) => {
                    sqlx::query_scalar(ddl_sql)
                        .bind(&relation)
                        .fetch_optional(*p)
                        .await
                }
                SqliteTarget::PoolOwned(p) => {
                    sqlx::query_scalar(ddl_sql)
                        .bind(&relation)
                        .fetch_optional(p.as_ref())
                        .await
                }
                SqliteTarget::Tx(tx) => {
                    let mut conn = tx.lock().await;
                    sqlx::query_scalar(ddl_sql)
                        .bind(&relation)
                        .fetch_optional(&mut **conn)
                        .await
                }
            }
            .ok()
            .flatten();

            verify_sqlite_catalog(
                &relation,
                schema,
                &columns,
                &unique_indexes,
                create_sql.as_deref(),
            )
        })
    }
}
