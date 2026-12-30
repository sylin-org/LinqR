//! Live PostgreSQL execution over [`sqlx::PgPool`] and caller-owned [`sqlx::Transaction`]s,
//! sharing value-free [`CompiledRelational`] templates via [`ArtifactCache`](linqr_store::ArtifactCache)
//! across [`Db`], [`Table`], joins, semi-joins, sealed scopes,
//! [`Rows`](linqr::Rows) cursors, and [`Monitor`](linqr::Monitor)s.

use crate::cursor::{NativeRow, SqlxCursor};
use crate::pg_types::{PgDate, PgTimestamp, check_temporal_scalar};
use crate::shared::{Target, on_target};
use crate::{
    POSTGRES_CACHE, POSTGRES_PGVECTOR_CACHE, PostgresChunkCompiler, PostgresPgVectorChunkCompiler,
    SqlxRefusal, bind_postgres_params, map_shape_refusal, map_sqlx_error, map_value_issue,
    push_postgres_chunks,
};
use linqr::RunFacts;
use linqr_store::sql::{
    CompiledRelational, RelationalDialect, RelationalValue, check_relational_scalar, column_name,
    compile_relational, format_pg_vector, quote_ident, table_name,
};
use linqr_store::{
    ArtifactCache, AsyncDriver, BoxFuture, ColType, Db, Decimal, DriverBase, ExecutionPlan,
    ExplainFuture, FieldId, FromRow, PhysicalRequest, PhysicalTemplate, PlanCompiler, PlanStep,
    Queryable, Scalar, Schema, StepKind, StorageError, Table, ValueKind, ValueType,
    canonical_finite_f64, enum_value,
};
use sqlx::postgres::PgRow;
use sqlx::{Column, PgConnection, PgPool, QueryBuilder, Row, TypeInfo};
use std::fmt;
use std::sync::Arc;
use tokio::sync::Mutex;

struct PostgresCountedCompiler;
impl PlanCompiler for PostgresCountedCompiler {
    type Artifact = CompiledRelational;
    type Refusal = SqlxRefusal;

    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal> {
        compile_relational(template, RelationalDialect::Postgres, true).map_err(map_shape_refusal)
    }
}

struct PostgresCountedPgVectorCompiler;
impl PlanCompiler for PostgresCountedPgVectorCompiler {
    type Artifact = CompiledRelational;
    type Refusal = SqlxRefusal;

    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal> {
        compile_relational(template, RelationalDialect::PostgresPgVector, true)
            .map_err(map_shape_refusal)
    }
}

pub(crate) static POSTGRES_COUNTED_CACHE: ArtifactCache<CompiledRelational> = ArtifactCache::new();
pub(crate) static POSTGRES_COUNTED_PGVECTOR_CACHE: ArtifactCache<CompiledRelational> =
    ArtifactCache::new();

struct PgBindings(Vec<RelationalValue>);

impl PgBindings {
    fn new(
        art: &CompiledRelational,
        params: &[Scalar],
        pgvector: bool,
    ) -> Result<Self, StorageError> {
        bind_postgres_params(&art.binds, params, pgvector).map(Self)
    }

    fn query(
        &self,
        prefix: &'static str,
        art: &CompiledRelational,
        tables: &[String],
    ) -> Result<QueryBuilder<sqlx::Postgres>, StorageError> {
        let mut builder = QueryBuilder::new(prefix);
        push_postgres_chunks(&mut builder, &art.chunks, &self.0, Some(tables))?;
        Ok(builder)
    }
}

// Only traverse plan nodes. Rule, index condition and output expressions can contain values.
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
    pgvector: bool,
) -> Result<(Arc<CompiledRelational>, bool), SqlxRefusal> {
    if pgvector {
        POSTGRES_PGVECTOR_CACHE.get_or_compile::<PostgresPgVectorChunkCompiler>(tpl)
    } else {
        POSTGRES_CACHE.get_or_compile::<PostgresChunkCompiler>(tpl)
    }
}

fn compile_cached_counted_pg(
    tpl: &PhysicalTemplate,
    pgvector: bool,
) -> Result<(Arc<CompiledRelational>, bool), SqlxRefusal> {
    if pgvector {
        POSTGRES_COUNTED_PGVECTOR_CACHE.get_or_compile::<PostgresCountedPgVectorCompiler>(tpl)
    } else {
        POSTGRES_COUNTED_CACHE.get_or_compile::<PostgresCountedCompiler>(tpl)
    }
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
        ValueKind::Duration => Ok(pg_integer(row, idx)?.map_or(Scalar::Null, Scalar::Duration)),
        ValueKind::U64 if row.column(idx).type_info().name() == "TEXT" => {
            let raw: Option<&str> = row.try_get(idx).map_err(map_sqlx_error)?;
            raw.map_or(Ok(Scalar::Null), |s| {
                s.parse()
                    .map(Scalar::U64)
                    .map_err(|_| StorageError::engine("invalid unsigned result"))
            })
        }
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
                Some(f) => canonical_finite_f64(f)
                    .map(Scalar::F64)
                    .ok_or_else(|| StorageError::value(SqlxRefusal::NonFiniteFloat)),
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
                Some(v) => v
                    .to_unix()
                    .map(Scalar::Timestamp)
                    .map_err(StorageError::value),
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
            let v: Option<&str> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Ok(Scalar::Null),
                Some(s) => s
                    .parse::<Decimal>()
                    .map(Scalar::Decimal)
                    .map_err(StorageError::engine),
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
        ValueKind::Vector(dim) => {
            let v: Option<&str> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Ok(Scalar::Null),
                Some(text) => parse_pg_vector_text(text, dim),
            }
        }
        ValueKind::Array(elem_kind) => decode_pg_array_cell(row, idx, elem_kind),
        ValueKind::List => Err(StorageError::engine(
            "a projected relational output is never a list",
        )),
        _ => Err(StorageError::engine(
            "unsupported PostgreSQL output column kind",
        )),
    }
}

fn decode_pg_array_cell(
    row: &PgRow,
    idx: usize,
    elem_kind: linqr::ir::ArrayElemKind,
) -> Result<Scalar, StorageError> {
    use linqr::ir::ArrayElemKind as E;
    Ok(match elem_kind {
        E::Bool => {
            let v: Option<Vec<bool>> = row.try_get(idx).map_err(map_sqlx_error)?;
            v.map_or(Scalar::Null, |items| {
                Scalar::Array(items.into_iter().map(Scalar::Bool).collect())
            })
        }
        E::I64 => {
            let v: Option<Vec<i64>> = match row.column(idx).type_info().name() {
                "_int2" => row
                    .try_get::<Option<Vec<i16>>, _>(idx)
                    .map(|opt| opt.map(|xs| xs.into_iter().map(i64::from).collect())),
                "_int4" => row
                    .try_get::<Option<Vec<i32>>, _>(idx)
                    .map(|opt| opt.map(|xs| xs.into_iter().map(i64::from).collect())),
                _ => row.try_get(idx),
            }
            .map_err(map_sqlx_error)?;
            v.map_or(Scalar::Null, |items| {
                Scalar::Array(items.into_iter().map(Scalar::I64).collect())
            })
        }
        E::U64 => {
            let v: Option<Vec<i64>> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Scalar::Null,
                Some(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for n in items {
                        let u = u64::try_from(n).map_err(|_| {
                            StorageError::engine(format!(
                                "negative PostgreSQL integer {n} in unsigned array column"
                            ))
                        })?;
                        out.push(Scalar::U64(u));
                    }
                    Scalar::Array(out)
                }
            }
        }
        E::F64 => {
            let v: Option<Vec<f64>> = match row.column(idx).type_info().name() {
                "_float4" => row
                    .try_get::<Option<Vec<f32>>, _>(idx)
                    .map(|opt| opt.map(|xs| xs.into_iter().map(f64::from).collect())),
                _ => row.try_get(idx),
            }
            .map_err(map_sqlx_error)?;
            match v {
                None => Scalar::Null,
                Some(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for f in items {
                        let r = canonical_finite_f64(f)
                            .ok_or_else(|| StorageError::value(SqlxRefusal::NonFiniteFloat))?;
                        out.push(Scalar::F64(r));
                    }
                    Scalar::Array(out)
                }
            }
        }
        E::Str => {
            let v: Option<Vec<String>> = row.try_get(idx).map_err(map_sqlx_error)?;
            v.map_or(Scalar::Null, |items| {
                Scalar::Array(items.into_iter().map(Scalar::Str).collect())
            })
        }
        E::Enum(meta) => {
            let v: Option<Vec<String>> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Scalar::Null,
                Some(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for name in items {
                        let sym = enum_value(meta, &name).ok_or_else(|| {
                            StorageError::engine(format!(
                                "`{name}` is not a variant of the stored enum"
                            ))
                        })?;
                        out.push(sym);
                    }
                    Scalar::Array(out)
                }
            }
        }
        E::Decimal => {
            let v: Option<Vec<String>> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Scalar::Null,
                Some(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for s in items {
                        let d = s.parse::<Decimal>().map_err(StorageError::engine)?;
                        out.push(Scalar::Decimal(d));
                    }
                    Scalar::Array(out)
                }
            }
        }
        E::Uuid => {
            let v: Option<Vec<sqlx::types::Uuid>> = row.try_get(idx).map_err(map_sqlx_error)?;
            v.map_or(Scalar::Null, |items| {
                Scalar::Array(
                    items
                        .into_iter()
                        .map(|u| Scalar::Uuid(u.as_u128()))
                        .collect(),
                )
            })
        }
        E::Date => {
            let v: Option<Vec<PgDate>> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Scalar::Null,
                Some(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for d in items {
                        out.push(Scalar::Date(d.to_unix().map_err(StorageError::value)?));
                    }
                    Scalar::Array(out)
                }
            }
        }
        E::Timestamp => {
            let v: Option<Vec<PgTimestamp>> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Scalar::Null,
                Some(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for t in items {
                        out.push(Scalar::Timestamp(t.to_unix().map_err(StorageError::value)?));
                    }
                    Scalar::Array(out)
                }
            }
        }
        E::Duration => {
            let v: Option<Vec<i64>> = row.try_get(idx).map_err(map_sqlx_error)?;
            match v {
                None => Scalar::Null,
                Some(items) => Scalar::Array(items.into_iter().map(Scalar::Duration).collect()),
            }
        }
        E::Empty => Scalar::Array(Vec::new()),
        _ => {
            return Err(StorageError::engine(
                "unsupported PostgreSQL output array element kind",
            ));
        }
    })
}

fn parse_pg_vector_text(text: &str, expected_dim: u16) -> Result<Scalar, StorageError> {
    let trimmed = text.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| {
            StorageError::engine(format!("invalid pgvector text literal `{trimmed}`"))
        })?;
    let mut coords = Vec::with_capacity(usize::from(expected_dim));
    if !inner.is_empty() {
        for part in inner.split(',') {
            let f = part.trim().parse::<f32>().map_err(|_| {
                StorageError::engine(format!("invalid pgvector coordinate `{part}`"))
            })?;
            if !f.is_finite() {
                return Err(StorageError::engine(
                    "non-finite float coordinate in stored pgvector column",
                ));
            }
            coords.push(if f == 0.0 { 0.0 } else { f });
        }
    }
    if coords.len() != usize::from(expected_dim) {
        return Err(StorageError::engine(format!(
            "expected vector({expected_dim}), got {} dimensions",
            coords.len()
        )));
    }
    Ok(Scalar::Vector(linqr::VectorData::from_slice(&coords)))
}

impl NativeRow for PgRow {
    const CELL_ERROR: &'static str = "PostgreSQL cell decode failed";

    fn cell(&self, idx: usize, ty: ValueType) -> Result<Scalar, StorageError> {
        decode_pg_cell(self, idx, ty)
    }

    fn count_at(&self, idx: usize) -> Result<i64, StorageError> {
        self.try_get(idx).map_err(map_sqlx_error)
    }
}

const SEED_BATCH: usize = 250;

fn push_seed_batch(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    schema: &'static Schema,
    batch: &[Vec<Scalar>],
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
                Scalar::I64(n) | Scalar::Duration(n) => {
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
                Scalar::Vector(v) => {
                    builder.push("(");
                    builder.push_bind(format_pg_vector(v).expect("validated vector"));
                    builder.push(")::vector");
                }
                Scalar::Array(items) => {
                    let ColType::Array(elem_ty) = schema.columns[c_i].ty else {
                        unreachable!("array scalar on non-array column");
                    };
                    if elem_ty == linqr::entity::ArrayElemType::Decimal {
                        builder.push("(");
                        crate::pg_types::push_postgres_array(builder, elem_ty.col_type(), items);
                        builder.push(")::numeric[]");
                    } else {
                        crate::pg_types::push_postgres_array(builder, elem_ty.col_type(), items);
                    }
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
            target: Target::PoolRef(pool),
            pgvector: false,
        })
    }

    /// Wraps an owned [`sqlx::PgPool`] in a `'static` LinqR [`Db`].
    pub fn from_pool(pool: PgPool) -> Db<'static, PostgresDriver<'static>> {
        Db::new(PostgresDriver {
            target: Target::PoolOwned(Arc::new(pool)),
            pgvector: false,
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
        let conn: &'a mut PgConnection = tx;
        Db::new(PostgresDriver {
            target: Target::Tx(Arc::new(Mutex::new(conn))),
            pgvector: false,
        })
    }
}

/// [`linqr_store`] driver executing LinqR queries on PostgreSQL pools and transactions.
#[derive(Clone)]
pub struct PostgresDriver<'a> {
    target: Target<'a, sqlx::Postgres>,
    pgvector: bool,
}

impl fmt::Debug for PostgresDriver<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.target {
            Target::PoolRef(_) => f.write_str("PostgresDriver::PoolRef(..)"),
            Target::PoolOwned(_) => f.write_str("PostgresDriver::PoolOwned(..)"),
            Target::Tx(_) => f.write_str("PostgresDriver::Tx(..)"),
        }
    }
}

impl<'a> PostgresDriver<'a> {
    /// Returns a [`Db`] handle over the same PostgreSQL pool or transaction with `pgvector`
    /// (`vector(N)`, `<->`, `<=>`, `<#>`) enabled.
    ///
    /// The target database must have the `vector` extension installed (`CREATE EXTENSION vector`).
    pub fn with_pgvector(&self) -> Db<'a, PostgresDriver<'a>> {
        Db::new(PostgresDriver {
            target: self.target.clone(),
            pgvector: true,
        })
    }

    /// Returns whether `pgvector` compilation and `vector(N)` DDL are enabled on this driver.
    pub fn pgvector_enabled(&self) -> bool {
        self.pgvector
    }
    /// Returns the underlying [`PgPool`] when backed by a pool (`None` inside [`Postgres::tx`]).
    pub fn pool(&self) -> Option<&PgPool> {
        self.target.pool()
    }

    /// Runs a statement this adapter wrote. Every name in it went through `quote_ident`,
    /// and it holds no caller value.
    async fn execute_sql(&self, sql: &str) -> Result<(), StorageError> {
        let statement = sqlx::query(sqlx::AssertSqlSafe(sql));
        on_target!(self.target, |executor| {
            statement.execute(executor).await.map(|_| ())
        })
        .map_err(map_sqlx_error)
    }

    async fn fetch_all_bound(
        &self,
        prefix: &'static str,
        bound: &PgBindings,
        art: &CompiledRelational,
        tables: &[String],
    ) -> Result<Vec<PgRow>, StorageError> {
        on_target!(self.target, |executor| {
            let mut builder = bound.query(prefix, art, tables)?;
            builder.build().fetch_all(executor).await
        })
        .map_err(map_sqlx_error)
    }

    async fn fetch_one_bound(
        &self,
        prefix: &'static str,
        bound: &PgBindings,
        art: &CompiledRelational,
        tables: &[String],
    ) -> Result<PgRow, StorageError> {
        on_target!(self.target, |executor| {
            let mut builder = bound.query(prefix, art, tables)?;
            builder.build().fetch_one(executor).await
        })
        .map_err(map_sqlx_error)
    }

    /// Drops `name` if it exists (`DROP TABLE IF EXISTS "..."`).
    pub async fn drop_table(&self, name: &str) -> Result<(), StorageError> {
        let sql = format!("DROP TABLE IF EXISTS {}", quote_ident(name));
        self.execute_sql(&sql).await
    }

    /// Creates and seeds the default table for entity `T`.
    pub async fn create_table<T: Queryable>(
        &self,
        seed: &[T],
    ) -> Result<Table<'a, Self, T>, StorageError> {
        let name = table_name(T::schema());
        self.create_table_named(name, seed).await
    }

    /// Creates and seeds an explicitly named table for entity `T`.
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
        let rows = self.encode_seed(seed)?;
        let ddl = self.schema_sql::<T>(&name, "")?;
        self.write_seed::<T>(&name, &rows, Some(&ddl)).await?;
        Ok(Table::named(self.clone(), name))
    }

    /// Create a session-local table. Use [`Postgres::tx`] with a caller-owned transaction.
    /// A shared pool cannot guarantee that subsequent statements use the same session.
    pub async fn create_temp_table_named<T: Queryable>(
        &self,
        name: &str,
    ) -> Result<(), StorageError> {
        self.execute_sql(&self.schema_sql::<T>(name, "TEMP ")?)
            .await
    }

    /// Append a validated batch to an existing table.
    pub async fn insert_named<T: Queryable>(
        &self,
        name: &str,
        rows: &[T],
    ) -> Result<(), StorageError> {
        self.write_seed::<T>(name, &self.encode_seed(rows)?, None)
            .await
    }

    fn encode_seed<T: Queryable>(&self, seed: &[T]) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let schema = T::schema();
        if !self.pgvector
            && schema
                .columns
                .iter()
                .any(|c| matches!(c.ty, ColType::Vector(_)))
        {
            return Err(StorageError::unsupported(SqlxRefusal::UnsupportedOperator(
                "vector columns require PostgresDriver::with_pgvector()",
            )));
        }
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

    fn schema_sql<T: Queryable>(&self, name: &str, kind: &str) -> Result<String, StorageError> {
        let schema = T::schema();
        let mut col_defs = Vec::with_capacity(schema.columns.len());
        for (i, c) in schema.columns.iter().enumerate() {
            let ty: std::borrow::Cow<'static, str> = match c.ty {
                ColType::Bool => "BOOLEAN".into(),
                ColType::U64 | ColType::I64 | ColType::Duration => "BIGINT".into(),
                ColType::Text | ColType::Sym => "TEXT COLLATE \"C\"".into(),
                ColType::Bytes => "BYTEA".into(),
                ColType::F64 => "DOUBLE PRECISION".into(),
                ColType::Decimal => "NUMERIC".into(),
                ColType::Uuid => "UUID".into(),
                ColType::Date => "DATE".into(),
                ColType::Timestamp => "TIMESTAMPTZ".into(),
                ColType::Vector(dim) if self.pgvector => format!("vector({dim})").into(),
                ColType::Array(elem_ty) => match elem_ty {
                    linqr::entity::ArrayElemType::Bool => "BOOLEAN[]".into(),
                    linqr::entity::ArrayElemType::I64
                    | linqr::entity::ArrayElemType::U64
                    | linqr::entity::ArrayElemType::Duration => "BIGINT[]".into(),
                    linqr::entity::ArrayElemType::Text | linqr::entity::ArrayElemType::Sym => {
                        "TEXT[]".into()
                    }
                    linqr::entity::ArrayElemType::F64 => "DOUBLE PRECISION[]".into(),
                    linqr::entity::ArrayElemType::Decimal => "NUMERIC[]".into(),
                    linqr::entity::ArrayElemType::Uuid => "UUID[]".into(),
                    linqr::entity::ArrayElemType::Date => "DATE[]".into(),
                    linqr::entity::ArrayElemType::Timestamp => "TIMESTAMPTZ[]".into(),
                    _ => {
                        return Err(StorageError::unsupported(SqlxRefusal::UnsupportedOperator(
                            "unsupported array element type for PostgreSQL DDL",
                        )));
                    }
                },
                _ => {
                    return Err(StorageError::unsupported(SqlxRefusal::UnsupportedOperator(
                        "unsupported column type for PostgreSQL DDL",
                    )));
                }
            };
            let fid = FieldId(i as u16);
            let constraint = if schema.key == [fid] {
                "PRIMARY KEY"
            } else if c.nullable {
                "NULL"
            } else {
                "NOT NULL"
            };
            col_defs.push(format!(
                "{} {ty} {constraint}",
                quote_ident(&column_name(c))
            ));
        }
        if schema.key.len() > 1 {
            let pk_cols: Vec<String> = schema
                .key
                .iter()
                .map(|&k| quote_ident(&column_name(schema.col(k))))
                .collect();
            col_defs.push(format!("PRIMARY KEY ({})", pk_cols.join(", ")));
        }

        let quoted = quote_ident(name);
        let ddl = format!("CREATE {kind}TABLE {quoted} ({})", col_defs.join(", "));
        Ok(ddl)
    }

    async fn write_seed<T: Queryable>(
        &self,
        name: &str,
        rows: &[Vec<Scalar>],
        ddl: Option<&str>,
    ) -> Result<(), StorageError> {
        if ddl.is_none() && rows.is_empty() {
            return Ok(());
        }
        if let Target::Tx(tx) = &self.target {
            let mut conn = tx.lock().await;
            return Self::seed_on::<T>(&mut conn, name, rows, ddl).await;
        }
        let pool = self.pool().expect("pool target");
        if ddl.is_none() && rows.len() <= SEED_BATCH {
            let mut conn = pool.acquire().await.map_err(map_sqlx_error)?;
            return Self::seed_on::<T>(&mut conn, name, rows, None).await;
        }
        let mut tx = pool.begin().await.map_err(map_sqlx_error)?;
        Self::seed_on::<T>(&mut tx, name, rows, ddl).await?;
        tx.commit().await.map_err(map_sqlx_error)
    }

    async fn seed_on<T: Queryable>(
        conn: &mut PgConnection,
        table_name: &str,
        encoded_rows: &[Vec<Scalar>],
        ddl: Option<&str>,
    ) -> Result<(), StorageError> {
        if let Some(ddl) = ddl {
            sqlx::query(sqlx::AssertSqlSafe(ddl))
                .execute(&mut *conn)
                .await
                .map_err(map_sqlx_error)?;
        }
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
        for batch in encoded_rows.chunks(SEED_BATCH) {
            let mut builder = QueryBuilder::<sqlx::Postgres>::new(&prefix);
            push_seed_batch(&mut builder, schema, batch);
            builder
                .build()
                .execute(&mut *conn)
                .await
                .map_err(map_sqlx_error)?;
        }
        Ok(())
    }

    async fn exec_projected(
        &self,
        tpl: &PhysicalTemplate,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let (art, _) = compile_cached_pg(tpl, self.pgvector).map_err(StorageError::unsupported)?;
        let bound = PgBindings::new(&art, params, self.pgvector)?;
        let pg_rows = self.fetch_all_bound("", &bound, &art, tables).await?;
        pg_rows.iter().map(|r| r.scalars(&art.outputs)).collect()
    }

    async fn exec_count(
        &self,
        tpl: &PhysicalTemplate,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<usize, StorageError> {
        let (art, _) = compile_cached_pg(tpl, self.pgvector).map_err(StorageError::unsupported)?;
        let bound = PgBindings::new(&art, params, self.pgvector)?;
        let row = self.fetch_one_bound("", &bound, &art, tables).await?;
        let n: i64 = row.try_get(0).map_err(map_sqlx_error)?;
        usize::try_from(n).map_err(StorageError::engine)
    }

    async fn exec_exists(
        &self,
        tpl: &PhysicalTemplate,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<bool, StorageError> {
        let (art, _) = compile_cached_pg(tpl, self.pgvector).map_err(StorageError::unsupported)?;
        let bound = PgBindings::new(&art, params, self.pgvector)?;
        let row = self.fetch_one_bound("", &bound, &art, tables).await?;
        row.try_get::<bool, _>(0).map_err(map_sqlx_error)
    }
}

impl linqr_store::SplitDriver for PostgresDriver<'_> {
    fn check_native(&self, template: &PhysicalTemplate) -> Result<(), StorageError> {
        if self.pgvector {
            PostgresPgVectorChunkCompiler::compile(template)
        } else {
            PostgresChunkCompiler::compile(template)
        }
        .map(drop)
        .map_err(StorageError::unsupported)
    }
    fn check_values(&self, params: &[Scalar]) -> Result<(), StorageError> {
        bind_postgres_params(&[], params, self.pgvector).map(drop)
    }
}

impl<'a> DriverBase for PostgresDriver<'a> {
    type Family = linqr::AsyncAdapter;
    type Explanation = ExplainFuture<'a>;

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
                compile_cached_pg(&template, driver.pgvector).map_err(StorageError::unsupported)?;
            let bound = PgBindings::new(&art, &params, driver.pgvector)?;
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
        Box::pin(async move { self.exec_projected(&template, &params, &relations).await })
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
            let (art, _) =
                compile_cached_pg(&template, self.pgvector).map_err(StorageError::unsupported)?;
            let bound = PgBindings::new(&art, &params, self.pgvector)?;
            let pg_rows = self.fetch_all_bound("", &bound, &art, &relations).await?;
            pg_rows
                .iter()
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
        Box::pin(async move { self.exec_count(&template, &params, &relations).await })
    }

    fn query_exists_async(
        self,
        template: PhysicalTemplate,
        params: Vec<Scalar>,
        relations: Vec<String>,
    ) -> BoxFuture<'a, Result<bool, StorageError>> {
        Box::pin(async move { self.exec_exists(&template, &params, &relations).await })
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
            if let Some(pool) = self.pool().cloned() {
                let (art, _) = if exact_output_total {
                    compile_cached_counted_pg(&template, self.pgvector)
                } else {
                    compile_cached_pg(&template, self.pgvector)
                }
                .map_err(StorageError::unsupported)?;
                let bound = PgBindings::new(&art, &params, self.pgvector)?;

                SqlxCursor::start(
                    "PostgreSQL stream closed before startup",
                    move |sink| async move {
                        let mut builder = bound.query("", &art, &relations)?;
                        let query = builder.build();
                        sink.forward(query.fetch(&pool), &art.outputs, exact_output_total)
                            .await
                    },
                )
                .await
            } else {
                let rows = self.exec_projected(&template, &params, &relations).await?;
                Ok(SqlxCursor::buffered(rows, exact_output_total))
            }
        })
    }
}

fn pg_type_matches(col_ty: ColType, typname: &str, formatted: &str) -> bool {
    match col_ty {
        ColType::Bool => typname == "bool",
        ColType::I64 | ColType::U64 | ColType::Duration => {
            matches!(typname, "int2" | "int4" | "int8")
        }
        ColType::F64 => matches!(typname, "float4" | "float8"),
        ColType::Decimal => typname == "numeric",
        ColType::Text | ColType::Sym => matches!(typname, "text" | "varchar" | "bpchar"),
        ColType::Bytes => typname == "bytea",
        ColType::Uuid => typname == "uuid",
        ColType::Date => typname == "date",
        ColType::Timestamp => typname == "timestamptz",
        ColType::Vector(dim) => typname == "vector" && formatted == format!("vector({dim})"),
        ColType::Array(elem_ty) => match elem_ty {
            linqr::entity::ArrayElemType::Bool => typname == "_bool",
            linqr::entity::ArrayElemType::I64
            | linqr::entity::ArrayElemType::U64
            | linqr::entity::ArrayElemType::Duration => {
                matches!(typname, "_int2" | "_int4" | "_int8")
            }
            linqr::entity::ArrayElemType::F64 => matches!(typname, "_float4" | "_float8"),
            linqr::entity::ArrayElemType::Decimal => typname == "_numeric",
            linqr::entity::ArrayElemType::Text | linqr::entity::ArrayElemType::Sym => {
                matches!(typname, "_text" | "_varchar" | "_bpchar")
            }
            linqr::entity::ArrayElemType::Uuid => typname == "_uuid",
            linqr::entity::ArrayElemType::Date => typname == "_date",
            linqr::entity::ArrayElemType::Timestamp => typname == "_timestamptz",
            _ => true,
        },
        _ => true,
    }
}

fn pg_expected_type(col_ty: ColType) -> String {
    match col_ty {
        ColType::Bool => "BOOL".to_owned(),
        ColType::I64 | ColType::U64 | ColType::Duration => "BIGINT".to_owned(),
        ColType::F64 => "DOUBLE PRECISION".to_owned(),
        ColType::Decimal => "NUMERIC".to_owned(),
        ColType::Text | ColType::Sym => "TEXT".to_owned(),
        ColType::Bytes => "BYTEA".to_owned(),
        ColType::Uuid => "UUID".to_owned(),
        ColType::Date => "DATE".to_owned(),
        ColType::Timestamp => "TIMESTAMPTZ".to_owned(),
        ColType::Vector(dim) => format!("vector({dim})"),
        ColType::Array(elem_ty) => match elem_ty {
            linqr::entity::ArrayElemType::Bool => "BOOL[]".to_owned(),
            linqr::entity::ArrayElemType::I64
            | linqr::entity::ArrayElemType::U64
            | linqr::entity::ArrayElemType::Duration => "BIGINT[]".to_owned(),
            linqr::entity::ArrayElemType::F64 => "DOUBLE PRECISION[]".to_owned(),
            linqr::entity::ArrayElemType::Decimal => "NUMERIC[]".to_owned(),
            linqr::entity::ArrayElemType::Text | linqr::entity::ArrayElemType::Sym => {
                "TEXT[]".to_owned()
            }
            linqr::entity::ArrayElemType::Uuid => "UUID[]".to_owned(),
            linqr::entity::ArrayElemType::Date => "DATE[]".to_owned(),
            linqr::entity::ArrayElemType::Timestamp => "TIMESTAMPTZ[]".to_owned(),
            _ => "UNKNOWN[]".to_owned(),
        },
        _ => "UNKNOWN".to_owned(),
    }
}

impl<'a> linqr_store::VerifySchema for PostgresDriver<'a> {
    type Verification = BoxFuture<'a, Result<(), StorageError>>;

    fn verify_schema(self, schema: &'static Schema, relation: String) -> Self::Verification {
        Box::pin(async move {
            use linqr_store::SchemaDrift;
            use sqlx::postgres::types::Oid;

            let reg_sql = "SELECT COALESCE(to_regclass($1), to_regclass($2))::oid";
            let quoted = quote_ident(&relation);
            let oid_opt: Option<Oid> = on_target!(self.target, |executor| {
                sqlx::query_scalar(reg_sql)
                    .bind(&relation)
                    .bind(&quoted)
                    .fetch_one(executor)
                    .await
            })
            .map_err(map_sqlx_error)?;

            let Some(table_oid) = oid_opt else {
                return Err(StorageError::engine(SchemaDrift::MissingTable {
                    table: relation,
                }));
            };

            let col_sql = "SELECT a.attname, t.typname, a.attnotnull, COALESCE(c.collname, ''), \
                                  pg_catalog.format_type(a.atttypid, a.atttypmod) \
                           FROM pg_catalog.pg_attribute a \
                           JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
                           LEFT JOIN pg_catalog.pg_collation c ON c.oid = a.attcollation \
                           WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped";
            let col_rows: Vec<(String, String, bool, String, String)> =
                on_target!(self.target, |executor| {
                    sqlx::query_as(col_sql)
                        .bind(table_oid)
                        .fetch_all(executor)
                        .await
                })
                .map_err(map_sqlx_error)?;

            for col in &schema.columns {
                let expected_name = column_name(col);
                let Some((_, typname, attnotnull, collname, formatted)) =
                    col_rows.iter().find(|(n, ..)| n == &expected_name)
                else {
                    return Err(StorageError::engine(SchemaDrift::MissingColumn {
                        table: relation,
                        column: expected_name,
                    }));
                };
                if !pg_type_matches(col.ty, typname, formatted) {
                    return Err(StorageError::engine(SchemaDrift::TypeMismatch {
                        table: relation,
                        column: expected_name,
                        expected: pg_expected_type(col.ty),
                        actual: if matches!(col.ty, ColType::Vector(_)) {
                            formatted.clone()
                        } else {
                            typname.clone()
                        },
                    }));
                }
                if !col.nullable && !attnotnull {
                    return Err(StorageError::engine(SchemaDrift::NullabilityMismatch {
                        table: relation,
                        column: expected_name,
                        expected_nullable: false,
                        actual_nullable: true,
                    }));
                }
                if matches!(col.ty, ColType::Text | ColType::Sym)
                    && !matches!(collname.as_str(), "C" | "ucs_basic" | "POSIX")
                {
                    return Err(StorageError::engine(SchemaDrift::CollationMismatch {
                        table: relation,
                        column: expected_name,
                        expected: "C".to_owned(),
                        actual: if collname.is_empty() {
                            "default".to_owned()
                        } else {
                            collname.clone()
                        },
                    }));
                }
            }

            if !schema.key.is_empty() {
                // indkey is zero-based. INCLUDE columns follow the key, and
                // expression slots (attnum zero) would vanish in the join.
                let idx_sql = "SELECT array_agg(a.attname::text ORDER BY a.attname::text) \
                               FROM pg_catalog.pg_index i \
                               JOIN pg_catalog.pg_attribute a \
                                 ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey[0:i.indnkeyatts-1]) \
                               WHERE i.indrelid = $1 AND i.indisunique AND i.indisvalid \
                                 AND i.indpred IS NULL AND i.indexprs IS NULL \
                               GROUP BY i.indexrelid";
                let unique_sets: Vec<(Vec<String>,)> = on_target!(self.target, |executor| {
                    sqlx::query_as(idx_sql)
                        .bind(table_oid)
                        .fetch_all(executor)
                        .await
                })
                .map_err(map_sqlx_error)?;

                let mut expected_keys: Vec<String> = schema
                    .key
                    .iter()
                    .map(|&fid| column_name(schema.col(fid)))
                    .collect();
                expected_keys.sort();

                let covered = unique_sets.iter().any(|(cols,)| cols == &expected_keys);
                if !covered {
                    return Err(StorageError::engine(SchemaDrift::MissingUniqueKey {
                        table: relation,
                        columns: schema
                            .key
                            .iter()
                            .map(|&fid| column_name(schema.col(fid)))
                            .collect(),
                    }));
                }
            }

            Ok(())
        })
    }
}
