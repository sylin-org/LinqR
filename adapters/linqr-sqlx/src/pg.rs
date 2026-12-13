//! Live PostgreSQL execution over [`sqlx::PgPool`] and caller-owned [`sqlx::Transaction`]s,
//! sharing value-free [`CompiledRelational`] templates via [`ArtifactCache`](linqr_store::ArtifactCache)
//! across [`Db`], [`Table`], joins, semi-joins, sealed scopes, [`Permit`](linqr::guard::Permit)s,
//! [`Rows`](linqr::Rows) cursors, and [`Monitor`](linqr::Monitor)s.

use crate::cursor::SqlxCursor;
use crate::pg_types::{check_temporal_scalar, PgDate, PgTimestamp};
use crate::{
    bind_postgres_params, map_shape_refusal, map_sqlx_error, map_value_issue,
    push_postgres_chunks, PostgresChunkCompiler, SqlxRefusal, POSTGRES_CACHE,
};
use linqr::RunFacts;
use linqr_store::sql::{
    check_relational_scalar, column_name, compile_relational, quote_ident, table_name,
    CompiledRelational, RelationalDialect, RelationalValue,
};
use linqr_store::{
    enum_value, ArtifactCache, AsyncDriver, BoxFuture, ColType, Db, Decimal, DriverBase,
    ExecutionPlan, ExplainFuture, FieldId, FromRow, PhysicalRequest, PhysicalTemplate, PlanCompiler,
    PlanStep, Queryable, Real, Scalar, Schema, StepKind, StorageError, Table, ValueKind, ValueType,
};
use sqlx::postgres::PgRow;
use sqlx::{Column, PgConnection, PgPool, QueryBuilder, Row, TypeInfo};
use std::fmt;
use std::future::poll_fn;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Mutex};

struct PostgresCountedCompiler;
impl PlanCompiler for PostgresCountedCompiler {
    type Artifact = CompiledRelational;
    type Refusal = SqlxRefusal;

    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal> {
        compile_relational(template, RelationalDialect::Postgres, true).map_err(map_shape_refusal)
    }
}

pub(crate) static POSTGRES_COUNTED_CACHE: ArtifactCache<CompiledRelational> = ArtifactCache::new();

struct PgBindings(Vec<RelationalValue>);

impl PgBindings {
    fn new(art: &CompiledRelational, params: &[Scalar]) -> Result<Self, StorageError> {
        bind_postgres_params(&art.binds, params).map(Self)
    }

    fn query(
        &self,
        prefix: &'static str,
        art: &CompiledRelational,
        tables: &[String],
    ) -> QueryBuilder<'_, sqlx::Postgres> {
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

// Native columns and computed expressions (including lengths) can have any
// signed PostgreSQL integer width. Widen only after decoding the wire type.
fn pg_integer(row: &PgRow, idx: usize) -> Result<Option<i64>, StorageError> {
    match row.column(idx).type_info().name() {
        "INT2" => row.try_get::<Option<i16>, _>(idx).map(|v| v.map(i64::from)),
        "INT4" => row.try_get::<Option<i32>, _>(idx).map(|v| v.map(i64::from)),
        _ => row.try_get::<Option<i64>, _>(idx),
    }
    .map_err(map_sqlx_error)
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
            let v: Option<f64> = match row.column(idx).type_info().name() {
                "FLOAT4" => row
                    .try_get::<Option<f32>, _>(idx)
                    .map(|v| v.map(f64::from))
                    .map_err(map_sqlx_error)?,
                _ => row.try_get(idx).map_err(map_sqlx_error)?,
            };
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
        _ => Err(StorageError::engine(
            "unsupported PostgreSQL output column kind",
        )),
    }
}

fn decode_pg_row(row: &PgRow, outputs: &[ValueType]) -> Result<Vec<Scalar>, StorageError> {
    (0..outputs.len())
        .map(|i| decode_pg_cell(row, i, outputs[i]))
        .collect()
}

fn push_seed_batch<'args>(
    builder: &mut QueryBuilder<'args, sqlx::Postgres>,
    batch: &'args [Vec<Scalar>],
) {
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
                    builder.push_bind(s.as_str());
                }
                Scalar::Sym(sym) => {
                    builder.push_bind(sym.name());
                }
                Scalar::Bytes(b) => {
                    builder.push_bind(b.as_slice());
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
}

/// Entrypoint for building LinqR [`Db`] handles backed by a PostgreSQL pool or transaction.
pub struct Postgres;

impl Postgres {
    /// Wraps a borrowed [`sqlx::PgPool`] in a LinqR [`Db`].
    pub fn pool<'a>(pool: &'a PgPool) -> Db<'a, PostgresDriver<'a>> {
        Db::new(PostgresDriver {
            target: PgTarget::PoolRef(pool),
        })
    }

    /// Wraps an owned [`sqlx::PgPool`] in a `'static` LinqR [`Db`].
    pub fn from_pool(pool: PgPool) -> Db<'static, PostgresDriver<'static>> {
        Db::new(PostgresDriver {
            target: PgTarget::PoolOwned(Arc::new(pool)),
        })
    }

    /// Connects a new [`sqlx::PgPool`] to `uri` and returns a `'static` LinqR [`Db`].
    pub async fn connect(uri: &str) -> Result<Db<'static, PostgresDriver<'static>>, StorageError> {
        let pool = PgPool::connect(uri).await.map_err(map_sqlx_error)?;
        Ok(Self::from_pool(pool))
    }

    /// Participates in a caller-owned uncommitted [`sqlx::Transaction`].
    ///
    /// Multiple `db.table::<T>()` handles created from the returned [`Db`] share the same
    /// transaction lock and can join and run queries against uncommitted writes before commit or
    /// rollback.
    pub fn tx<'a, 'c>(
        tx: &'a mut sqlx::Transaction<'c, sqlx::Postgres>,
    ) -> Db<'a, PostgresDriver<'a>>
    where
        'c: 'a,
    {
        let conn: &'a mut PgConnection = &mut **tx;
        Db::new(PostgresDriver {
            target: PgTarget::Tx(Arc::new(Mutex::new(conn))),
        })
    }
}

#[derive(Clone)]
enum PgTarget<'a> {
    PoolRef(&'a PgPool),
    PoolOwned(Arc<PgPool>),
    Tx(Arc<Mutex<&'a mut PgConnection>>),
}

/// [`linqr_store`] driver executing LinqR queries on PostgreSQL pools and transactions.
#[derive(Clone)]
pub struct PostgresDriver<'a> {
    target: PgTarget<'a>,
}

impl fmt::Debug for PostgresDriver<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.target {
            PgTarget::PoolRef(_) => f.write_str("PostgresDriver::PoolRef(..)"),
            PgTarget::PoolOwned(_) => f.write_str("PostgresDriver::PoolOwned(..)"),
            PgTarget::Tx(_) => f.write_str("PostgresDriver::Tx(..)"),
        }
    }
}

impl<'a> PostgresDriver<'a> {
    /// Returns the underlying [`PgPool`] when backed by a pool (`None` inside [`Postgres::tx`]).
    pub fn pool(&self) -> Option<&PgPool> {
        match &self.target {
            PgTarget::PoolRef(pool) => Some(pool),
            PgTarget::PoolOwned(pool) => Some(pool),
            PgTarget::Tx(_) => None,
        }
    }

    async fn execute_sql(&self, sql: &str) -> Result<(), StorageError> {
        match &self.target {
            PgTarget::PoolRef(pool) => sqlx::query(sql).execute(*pool).await.map(|_| ()),
            PgTarget::PoolOwned(pool) => sqlx::query(sql).execute(pool.as_ref()).await.map(|_| ()),
            PgTarget::Tx(tx) => {
                let mut guard = tx.lock().await;
                sqlx::query(sql).execute(&mut **guard).await.map(|_| ())
            }
        }
        .map_err(map_sqlx_error)
    }

    async fn fetch_all_bound(
        &self,
        prefix: &'static str,
        bound: &PgBindings,
        art: &CompiledRelational,
        tables: &[String],
    ) -> Result<Vec<PgRow>, StorageError> {
        match &self.target {
            PgTarget::PoolRef(pool) => {
                let mut builder = bound.query(prefix, art, tables);
                builder.build().fetch_all(*pool).await
            }
            PgTarget::PoolOwned(pool) => {
                let mut builder = bound.query(prefix, art, tables);
                builder.build().fetch_all(pool.as_ref()).await
            }
            PgTarget::Tx(tx) => {
                let mut guard = tx.lock().await;
                let mut builder = bound.query(prefix, art, tables);
                builder.build().fetch_all(&mut **guard).await
            }
        }
        .map_err(map_sqlx_error)
    }

    async fn fetch_one_bound(
        &self,
        prefix: &'static str,
        bound: &PgBindings,
        art: &CompiledRelational,
        tables: &[String],
    ) -> Result<PgRow, StorageError> {
        match &self.target {
            PgTarget::PoolRef(pool) => {
                let mut builder = bound.query(prefix, art, tables);
                builder.build().fetch_one(*pool).await
            }
            PgTarget::PoolOwned(pool) => {
                let mut builder = bound.query(prefix, art, tables);
                builder.build().fetch_one(pool.as_ref()).await
            }
            PgTarget::Tx(tx) => {
                let mut guard = tx.lock().await;
                let mut builder = bound.query(prefix, art, tables);
                builder.build().fetch_one(&mut **guard).await
            }
        }
        .map_err(map_sqlx_error)
    }

    /// Drops `name` if it exists (`DROP TABLE IF EXISTS "..."`).
    pub async fn drop_table(&self, name: &str) -> Result<(), StorageError> {
        let sql = format!("DROP TABLE IF EXISTS {}", quote_ident(name));
        self.execute_sql(&sql).await
    }

    /// Creates (replacing if present) and seeds the default table for entity `T`.
    pub async fn create_table<T: Queryable>(
        &self,
        seed: &[T],
    ) -> Result<Table<'a, Self, T>, StorageError> {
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
    ) -> Result<Table<'a, Self, T>, StorageError> {
        let name = name.into();
        let rows = Self::encode_seed(seed)?;
        self.drop_table(&name).await?;
        self.create_schema::<T>(&name, "UNLOGGED").await?;
        self.insert_seed::<T>(&name, &rows).await?;
        Ok(Table::named(self.clone(), name))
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
        let mut col_defs = Vec::with_capacity(schema.columns.len());
        for (i, c) in schema.columns.iter().enumerate() {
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
                _ => {
                    return Err(StorageError::unsupported(SqlxRefusal::UnsupportedOperator(
                        "unsupported column type for PostgreSQL DDL",
                    )))
                }
            };
            let constraint = if Some(FieldId(i as u16)) == schema.key {
                "PRIMARY KEY"
            } else if c.nullable {
                "NULL"
            } else {
                "NOT NULL"
            };
            col_defs.push(format!("{} {ty} {constraint}", quote_ident(&column_name(c))));
        }

        let quoted = quote_ident(name);
        let ddl = format!("CREATE {kind} TABLE {quoted} ({})", col_defs.join(", "));
        self.execute_sql(&ddl).await
    }

    async fn insert_seed<T: Queryable>(
        &self,
        table_name: &str,
        encoded_rows: &[Vec<Scalar>],
    ) -> Result<(), StorageError> {
        if encoded_rows.is_empty() {
            return Ok(());
        }
        let schema = T::schema();
        let quoted = quote_ident(table_name);
        let col_names: Vec<String> = schema
            .columns
            .iter()
            .map(|c| quote_ident(&column_name(c)))
            .collect();
        let prefix = format!("INSERT INTO {quoted} ({}) VALUES ", col_names.join(", "));
        for batch in encoded_rows.chunks(250) {
            match &self.target {
                PgTarget::PoolRef(pool) => {
                    let mut builder = QueryBuilder::<sqlx::Postgres>::new(&prefix);
                    push_seed_batch(&mut builder, batch);
                    builder.build().execute(*pool).await
                }
                PgTarget::PoolOwned(pool) => {
                    let mut builder = QueryBuilder::<sqlx::Postgres>::new(&prefix);
                    push_seed_batch(&mut builder, batch);
                    builder.build().execute(pool.as_ref()).await
                }
                PgTarget::Tx(tx) => {
                    let mut guard = tx.lock().await;
                    let mut builder = QueryBuilder::<sqlx::Postgres>::new(&prefix);
                    push_seed_batch(&mut builder, batch);
                    builder.build().execute(&mut **guard).await
                }
            }
            .map_err(map_sqlx_error)?;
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
        linqr_store::decode_rows(rows)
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
        let pg_rows = self.fetch_all_bound("", &bound, art, tables).await?;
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
        let row = self.fetch_one_bound("", &bound, art, tables).await?;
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
        let row = self.fetch_one_bound("", &bound, art, tables).await?;
        row.try_get::<bool, _>(0).map_err(map_sqlx_error)
    }
}

impl<'a> DriverBase for PostgresDriver<'a> {
    type Family = linqr::AsyncAdapter;
    type Explanation = ExplainFuture<'a>;

    fn default_relation_name(&self, schema: &'static Schema) -> String {
        table_name(schema)
    }

    fn same_database(&self, other: &Self) -> bool {
        match (&self.target, &other.target) {
            (PgTarget::PoolRef(a), PgTarget::PoolRef(b)) => std::ptr::eq(*a, *b),
            (PgTarget::PoolOwned(a), PgTarget::PoolOwned(b)) => Arc::ptr_eq(a, b),
            (PgTarget::Tx(a), PgTarget::Tx(b)) => Arc::ptr_eq(a, b),
            _ => false,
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
                compile_cached_pg(&template).map_err(StorageError::unsupported)?;
            let bound = PgBindings::new(&art, &params)?;
            let row = driver
                .fetch_one_bound("EXPLAIN (FORMAT JSON, COSTS OFF) ", &bound, &art, &tables)
                .await?;
            let report: sqlx::types::JsonValue = row.try_get(0).map_err(map_sqlx_error)?;
            let mut steps = Vec::new();
            pg_steps(&report[0]["Plan"], &mut steps);
            Ok(ExecutionPlan {
                engine: "PostgreSQL",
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

impl<'a> AsyncDriver<'a> for PostgresDriver<'a> {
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

    fn query_count_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<usize, StorageError>> {
        Box::pin(async move {
            self.exec_template_count(&template, &params, &relations)
                .await
        })
    }

    fn query_exists_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<bool, StorageError>> {
        Box::pin(async move {
            self.exec_template_exists(&template, &params, &relations)
                .await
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
                PgTarget::PoolRef(pool) => Some((*pool).clone()),
                PgTarget::PoolOwned(pool) => Some((**pool).clone()),
                PgTarget::Tx(_) => None,
            };

            if let Some(pool) = pool {
                let (art, _) = if exact_output_total {
                    compile_cached_counted_pg(&template)
                } else {
                    compile_cached_pg(&template)
                }
                .map_err(StorageError::unsupported)?;
                let bound = PgBindings::new(&art, &params)?;

                let (start_tx, start_rx) = oneshot::channel::<Option<u64>>();
                let (row_tx, row_rx) = mpsc::channel::<Vec<Scalar>>(32);

                let worker = tokio::spawn(async move {
                    let mut builder = bound.query("", &art, &relations);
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
                                let decoded = decode_pg_row(&first, &art.outputs)?;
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
                        Err(StorageError::engine(
                            "PostgreSQL stream closed before startup",
                        ))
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

// ============================================================================
// Live PostgreSQL server discovery helper for test suites
// ============================================================================

/// Server discovery and session-scoped fixtures for live PostgreSQL suites.
pub mod live {
    use super::{map_sqlx_error, quote_ident, Postgres, PostgresDriver};
    use linqr_store::{Db, Queryable, StorageError, Table};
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
        db: Db<'static, PostgresDriver<'static>>,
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
                db: Postgres::from_pool(pool),
                names: RefCell::new(HashMap::new()),
            })
        }

        pub fn load<T: Queryable>(
            &self,
            slot: usize,
            rows: &[T],
        ) -> Result<Table<'static, PostgresDriver<'static>, T>, StorageError> {
            let encoded = PostgresDriver::encode_seed(rows)?;
            let mut names = self.names.borrow_mut();
            let key = (TypeId::of::<T>(), slot);
            let name = if let Some(name) = names.get(&key) {
                let sql = format!("DELETE FROM pg_temp.{}", quote_ident(name));
                self.rt
                    .block_on(sqlx::query(&sql).execute(self.db.pool().expect("pool fixture")))
                    .map_err(map_sqlx_error)?;
                name.clone()
            } else {
                let name = format!("linqr_fixture_{}", names.len());
                self.rt
                    .block_on(self.db.create_schema::<T>(&name, "TEMP"))?;
                names.insert(key, name.clone());
                name
            };
            self.rt
                .block_on(self.db.insert_seed::<T>(&name, &encoded))?;
            Ok(self.db.table_named(name))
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
