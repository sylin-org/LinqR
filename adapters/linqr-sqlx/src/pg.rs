//! Live PostgreSQL execution over [`sqlx::PgPool`] and caller-owned [`sqlx::Transaction`]s,
//! sharing value-free [`CompiledRelational`] templates via [`ArtifactCache`](linqr_store::ArtifactCache)
//! across [`Db`], [`Table`], joins, semi-joins, sealed scopes,
//! [`Rows`](linqr::Rows) cursors, and [`Monitor`](linqr::Monitor)s.

use crate::cursor::SqlxCursor;
use crate::pg_types::{check_temporal_scalar, PgDate, PgTimestamp};
use crate::{
    bind_postgres_params, map_shape_refusal, map_sqlx_error, map_value_issue,
    push_postgres_chunks, PostgresChunkCompiler, PostgresPgVectorChunkCompiler, SqlxRefusal,
    POSTGRES_CACHE, POSTGRES_PGVECTOR_CACHE,
};
use linqr::RunFacts;
use linqr_store::sql::{
    check_relational_scalar, column_name, compile_relational, format_pg_vector, quote_ident,
    table_name, CompiledRelational, RelationalDialect, RelationalValue,
};
use linqr_store::{
    canonical_finite_f64, decode_from_access, enum_value, ArtifactCache, AsyncDriver, BoxFuture,
    ColType, Db, Decimal, DecodeError, DriverBase, ExecutionPlan, ExplainFuture, FieldId, FromRow,
    PhysicalRequest, PhysicalTemplate, PlanCompiler, PlanStep, Queryable, RowAccess, Scalar,
    Schema, StepKind, StorageError, Table, ValueKind, ValueType,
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
    fn new(art: &CompiledRelational, params: &[Scalar], pgvector: bool) -> Result<Self, StorageError> {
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
        ValueKind::U64 if row.column(idx).type_info().name() == "TEXT" => {
            let raw: Option<&str> = row.try_get(idx).map_err(map_sqlx_error)?;
            raw.map_or(Ok(Scalar::Null), |s| {
                s.parse().map(Scalar::U64).map_err(|_| StorageError::engine("invalid unsigned result"))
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
        ValueKind::List => Err(StorageError::engine(
            "a projected relational output is never a list",
        )),
        _ => Err(StorageError::engine(
            "unsupported PostgreSQL output column kind",
        )),
    }
}

fn parse_pg_vector_text(text: &str, expected_dim: u16) -> Result<Scalar, StorageError> {
    let trimmed = text.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| StorageError::engine(format!("invalid pgvector text literal `{trimmed}`")))?;
    let mut coords = Vec::with_capacity(usize::from(expected_dim));
    if !inner.is_empty() {
        for part in inner.split(',') {
            let f = part
                .trim()
                .parse::<f32>()
                .map_err(|_| StorageError::engine(format!("invalid pgvector coordinate `{part}`")))?;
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

struct PgRowAccess<'r, 'o> {
    row: &'r PgRow,
    outputs: &'o [ValueType],
    col: usize,
    storage_err: Option<StorageError>,
}

impl RowAccess for PgRowAccess<'_, '_> {
    #[inline]
    fn next_scalar(&mut self) -> Result<Option<Scalar>, DecodeError> {
        let Some(&ty) = self.outputs.get(self.col) else {
            return Ok(None);
        };
        let idx = self.col;
        self.col += 1;
        match decode_pg_cell(self.row, idx, ty) {
            Ok(scalar) => Ok(Some(scalar)),
            Err(err) => {
                self.storage_err = Some(err);
                Err(DecodeError("PostgreSQL cell decode failed".into()))
            }
        }
    }
}

fn decode_pg_row_into<Out: FromRow>(row: &PgRow, outputs: &[ValueType]) -> Result<Out, StorageError> {
    let mut access = PgRowAccess {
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

fn decode_pg_row(row: &PgRow, outputs: &[ValueType]) -> Result<Vec<Scalar>, StorageError> {
    (0..outputs.len())
        .map(|i| decode_pg_cell(row, i, outputs[i]))
        .collect()
}

fn push_seed_batch(
    builder: &mut QueryBuilder<sqlx::Postgres>,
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
                Scalar::Vector(v) => {
                    builder.push("(");
                    builder.push_bind(format_pg_vector(v).expect("validated vector"));
                    builder.push(")::vector");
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
            pgvector: false,
        })
    }

    /// Wraps an owned [`sqlx::PgPool`] in a `'static` LinqR [`Db`].
    pub fn from_pool(pool: PgPool) -> Db<'static, PostgresDriver<'static>> {
        Db::new(PostgresDriver {
            target: PgTarget::PoolOwned(Arc::new(pool)),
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
        let conn: &'a mut PgConnection = &mut **tx;
        Db::new(PostgresDriver {
            target: PgTarget::Tx(Arc::new(Mutex::new(conn))),
            pgvector: false,
        })
    }
}

#[derive(Clone)]
enum PgTarget<'a> {
    PoolRef(&'a PgPool),
    PoolOwned(Arc<PgPool>),
    Tx(Arc<Mutex<&'a mut PgConnection>>),
}

impl PgTarget<'_> {
    fn pool(&self) -> Option<&PgPool> {
        match self {
            Self::PoolRef(p) => Some(p),
            Self::PoolOwned(p) => Some(p),
            Self::Tx(_) => None,
        }
    }
}

/// [`linqr_store`] driver executing LinqR queries on PostgreSQL pools and transactions.
#[derive(Clone)]
pub struct PostgresDriver<'a> {
    target: PgTarget<'a>,
    pgvector: bool,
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
        match &self.target {
            PgTarget::PoolRef(pool) => Some(pool),
            PgTarget::PoolOwned(pool) => Some(pool),
            PgTarget::Tx(_) => None,
        }
    }

    /// Runs a statement this adapter wrote. Every name in it went through `quote_ident`,
    /// and it holds no caller value.
    async fn execute_sql(&self, sql: &str) -> Result<(), StorageError> {
        let statement = sqlx::query(sqlx::AssertSqlSafe(sql));
        match &self.target {
            PgTarget::PoolRef(pool) => statement.execute(*pool).await.map(|_| ()),
            PgTarget::PoolOwned(pool) => statement.execute(pool.as_ref()).await.map(|_| ()),
            PgTarget::Tx(tx) => {
                let mut guard = tx.lock().await;
                statement.execute(&mut **guard).await.map(|_| ())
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
                let mut builder = bound.query(prefix, art, tables)?;
                builder.build().fetch_all(*pool).await
            }
            PgTarget::PoolOwned(pool) => {
                let mut builder = bound.query(prefix, art, tables)?;
                builder.build().fetch_all(pool.as_ref()).await
            }
            PgTarget::Tx(tx) => {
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
        bound: &PgBindings,
        art: &CompiledRelational,
        tables: &[String],
    ) -> Result<PgRow, StorageError> {
        match &self.target {
            PgTarget::PoolRef(pool) => {
                let mut builder = bound.query(prefix, art, tables)?;
                builder.build().fetch_one(*pool).await
            }
            PgTarget::PoolOwned(pool) => {
                let mut builder = bound.query(prefix, art, tables)?;
                builder.build().fetch_one(pool.as_ref()).await
            }
            PgTarget::Tx(tx) => {
                let mut guard = tx.lock().await;
                let mut builder = bound.query(prefix, art, tables)?;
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
        self.create_schema::<T>(&name, "").await?;
        self.insert_seed::<T>(&name, &rows).await?;
        Ok(Table::named(self.clone(), name))
    }

    /// Create a session-local table. Use a transaction or a dedicated connection.
    pub async fn create_temp_table_named<T: Queryable>(&self, name: &str) -> Result<(), StorageError> {
        self.create_schema::<T>(name, "TEMP ").await
    }

    /// Append a validated batch to an existing table.
    pub async fn insert_named<T: Queryable>(&self, name: &str, rows: &[T]) -> Result<(), StorageError> {
        self.insert_seed::<T>(name, &self.encode_seed(rows)?).await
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

    async fn create_schema<T: Queryable>(
        &self,
        name: &str,
        kind: &str,
    ) -> Result<(), StorageError> {
        let schema = T::schema();
        let mut col_defs = Vec::with_capacity(schema.columns.len());
        for (i, c) in schema.columns.iter().enumerate() {
            let ty: std::borrow::Cow<'static, str> = match c.ty {
                ColType::Bool => "BOOLEAN".into(),
                ColType::U64 | ColType::I64 => "BIGINT".into(),
                ColType::Text | ColType::Sym => "TEXT COLLATE \"C\"".into(),
                ColType::Bytes => "BYTEA".into(),
                ColType::F64 => "DOUBLE PRECISION".into(),
                ColType::Decimal => "NUMERIC".into(),
                ColType::Uuid => "UUID".into(),
                ColType::Date => "DATE".into(),
                ColType::Timestamp => "TIMESTAMPTZ".into(),
                ColType::Vector(dim) if self.pgvector => format!("vector({dim})").into(),
                _ => {
                    return Err(StorageError::unsupported(SqlxRefusal::UnsupportedOperator(
                        "unsupported column type for PostgreSQL DDL",
                    )))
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
            col_defs.push(format!("{} {ty} {constraint}", quote_ident(&column_name(c))));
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
        let (art, _) = compile_cached_pg(tpl, self.pgvector).map_err(StorageError::unsupported)?;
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
        let (art, _) = compile_cached_pg(tpl, self.pgvector).map_err(StorageError::unsupported)?;
        self.exec_artifact_count(&art, params, tables).await
    }

    pub async fn exec_template_exists(
        &self,
        tpl: &PhysicalTemplate,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<bool, StorageError> {
        let (art, _) = compile_cached_pg(tpl, self.pgvector).map_err(StorageError::unsupported)?;
        self.exec_artifact_exists(&art, params, tables).await
    }

    pub async fn exec_template_aggregate(
        &self,
        tpl: &PhysicalTemplate,
        params: &[Scalar],
        tables: &[String],
    ) -> Result<Vec<Scalar>, StorageError> {
        let (art, _) = compile_cached_pg(tpl, self.pgvector).map_err(StorageError::unsupported)?;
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
        let bound = PgBindings::new(art, params, self.pgvector)?;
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
        let bound = PgBindings::new(art, params, self.pgvector)?;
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
        let bound = PgBindings::new(art, params, self.pgvector)?;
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
            (PgTarget::Tx(a), PgTarget::Tx(b)) => Arc::ptr_eq(a, b),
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
            let (art, cache_hit) = compile_cached_pg(&template, driver.pgvector)
                .map_err(StorageError::unsupported)?;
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
            let (art, _) = compile_cached_pg(&template, self.pgvector)
                .map_err(StorageError::unsupported)?;
            let bound = PgBindings::new(&art, &params, self.pgvector)?;
            let pg_rows = self.fetch_all_bound("", &bound, &art, &relations).await?;
            pg_rows
                .iter()
                .map(|r| decode_pg_row_into::<Out>(r, &art.outputs))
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
                    compile_cached_counted_pg(&template, self.pgvector)
                } else {
                    compile_cached_pg(&template, self.pgvector)
                }
                .map_err(StorageError::unsupported)?;
                let bound = PgBindings::new(&art, &params, self.pgvector)?;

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

fn pg_type_matches(col_ty: ColType, typname: &str, formatted: &str) -> bool {
    match col_ty {
        ColType::Bool => typname == "bool",
        ColType::I64 | ColType::U64 => matches!(typname, "int2" | "int4" | "int8"),
        ColType::F64 => matches!(typname, "float4" | "float8"),
        ColType::Decimal => typname == "numeric",
        ColType::Text | ColType::Sym => matches!(typname, "text" | "varchar" | "bpchar"),
        ColType::Bytes => typname == "bytea",
        ColType::Uuid => typname == "uuid",
        ColType::Date => typname == "date",
        ColType::Timestamp => typname == "timestamptz",
        ColType::Vector(dim) => typname == "vector" && formatted == format!("vector({dim})"),
        _ => true,
    }
}

fn pg_expected_type(col_ty: ColType) -> String {
    match col_ty {
        ColType::Bool => "BOOL".to_owned(),
        ColType::I64 | ColType::U64 => "BIGINT".to_owned(),
        ColType::F64 => "DOUBLE PRECISION".to_owned(),
        ColType::Decimal => "NUMERIC".to_owned(),
        ColType::Text | ColType::Sym => "TEXT".to_owned(),
        ColType::Bytes => "BYTEA".to_owned(),
        ColType::Uuid => "UUID".to_owned(),
        ColType::Date => "DATE".to_owned(),
        ColType::Timestamp => "TIMESTAMPTZ".to_owned(),
        ColType::Vector(dim) => format!("vector({dim})"),
        _ => "UNKNOWN".to_owned(),
    }
}

impl<'a> linqr_store::AsyncVerifySchema<'a> for PostgresDriver<'a> {
    fn verify_schema_async(
        self,
        schema: &'static Schema,
        relation: String,
    ) -> BoxFuture<'a, Result<(), StorageError>> {
        Box::pin(async move {
            use linqr_store::SchemaDrift;
            use sqlx::postgres::types::Oid;

            let reg_sql = "SELECT COALESCE(to_regclass($1), to_regclass($2))::oid";
            let quoted = quote_ident(&relation);
            let oid_opt: Option<Oid> = match &self.target {
                PgTarget::PoolRef(p) => {
                    sqlx::query_scalar(reg_sql)
                        .bind(&relation)
                        .bind(&quoted)
                        .fetch_one(*p)
                        .await
                }
                PgTarget::PoolOwned(p) => {
                    sqlx::query_scalar(reg_sql)
                        .bind(&relation)
                        .bind(&quoted)
                        .fetch_one(p.as_ref())
                        .await
                }
                PgTarget::Tx(tx) => {
                    let mut conn = tx.lock().await;
                    sqlx::query_scalar(reg_sql)
                        .bind(&relation)
                        .bind(&quoted)
                        .fetch_one(&mut **conn)
                        .await
                }
            }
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
            let col_rows: Vec<(String, String, bool, String, String)> = match &self.target {
                PgTarget::PoolRef(p) => sqlx::query_as(col_sql).bind(table_oid).fetch_all(*p).await,
                PgTarget::PoolOwned(p) => {
                    sqlx::query_as(col_sql)
                        .bind(table_oid)
                        .fetch_all(p.as_ref())
                        .await
                }
                PgTarget::Tx(tx) => {
                    let mut conn = tx.lock().await;
                    sqlx::query_as(col_sql)
                        .bind(table_oid)
                        .fetch_all(&mut **conn)
                        .await
                }
            }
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
                let idx_sql = "SELECT array_agg(a.attname::text ORDER BY a.attname::text) \
                               FROM pg_catalog.pg_index i \
                               JOIN pg_catalog.pg_attribute a \
                                 ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) \
                               WHERE i.indrelid = $1 AND i.indisunique AND i.indisvalid AND i.indpred IS NULL \
                               GROUP BY i.indexrelid";
                let unique_sets: Vec<(Vec<String>,)> = match &self.target {
                    PgTarget::PoolRef(p) => {
                        sqlx::query_as(idx_sql).bind(table_oid).fetch_all(*p).await
                    }
                    PgTarget::PoolOwned(p) => {
                        sqlx::query_as(idx_sql)
                            .bind(table_oid)
                            .fetch_all(p.as_ref())
                            .await
                    }
                    PgTarget::Tx(tx) => {
                        let mut conn = tx.lock().await;
                        sqlx::query_as(idx_sql)
                            .bind(table_oid)
                            .fetch_all(&mut **conn)
                            .await
                    }
                }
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
