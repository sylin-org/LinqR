//! Run LinqR queries on PostgreSQL and SQLite pools and caller-owned uncommitted transactions,
//! or embed compiled SQL fragments into existing [`sqlx::QueryBuilder`] statements.
//!
//! Use [`Postgres::pool`], [`Postgres::from_pool`], [`Postgres::connect`], or [`Postgres::tx`]
//! for PostgreSQL, and [`SqlxSqlite::pool`], [`SqlxSqlite::from_pool`], [`SqlxSqlite::connect`],
//! or [`SqlxSqlite::tx`] for headless SQLite. Each returns a [`Db`] handle backed by
//! [`linqr_store`] with full query, join, semi-join, sealed scope,
//! [`Rows`](linqr::Rows) cursor, and [`Monitor`](linqr::Monitor) support.
//! Enable LinqR's `guard` feature to use `Permit` on these handles.
//!
//! For a caller-owned statement, compile a full query or a filter and use
//! [`push_postgres`], [`push_postgres_with_tables`], [`push_sqlite`], or
//! [`push_sqlite_with_tables`] to append structured SQL and typed parameters to a [`QueryBuilder`].
//!
//! # Example
//!
//! ```
//! use linqr::prelude::*;
//! use linqr_sqlx::{Postgres, PushFilter};
//! use sqlx::{PgPool, QueryBuilder};
//!
//! #[derive(Queryable)]
//! struct Ticket {
//!     id: i64,
//!     open: bool,
//!     assignee: Option<String>,
//!     points: i64,
//! }
//!
//! async fn waiting(pool: &PgPool) -> Result<(usize, Vec<i64>), Box<dyn std::error::Error>> {
//!     let unassigned = Ticket::rule(|t| t.open && t.assignee.is_none());
//!
//!     // Ask the pool through LinqR.
//!     let db = Postgres::pool(pool);
//!     let tickets = db.table_named::<Ticket>("tickets");
//!     let count = unassigned.on(&tickets).count().await?;
//!
//!     // Or add the same rule to a statement of your own.
//!     let mut query = QueryBuilder::<sqlx::Postgres>::new("SELECT id FROM tickets WHERE ");
//!     query.push_filter(&unassigned)?;
//!     let ids: Vec<i64> = query.build_query_scalar().fetch_all(pool).await?;
//!
//!     Ok((count, ids))
//! }
//! ```

// The crate README compiles with the documentation tests. Its example needs a server and is not run.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

use linqr::{Plan, Queryable};
use linqr_store::sql::{
    bind_relational_params, compile_relational, compile_relational_where, SqlPart, BindRecipe,
    ChunkList, CompiledRelational, PlaceholderStyle, RelationalDialect, RelationalShapeRefusal,
    RelationalValue, RelationalValueIssue, SqlChunk,
};
use linqr_store::{
    lower_to_physical, ArtifactCache, ArtifactCacheStats, EvalError, PlanCompiler,
    Fetch, ValueType,
};
use sqlx::{Postgres as SqlxPostgres, QueryBuilder, Sqlite as SqlxSqliteBackend};

mod cursor;
mod pg;
mod pg_types;
mod sqlite;

use pg_types::{bind_postgres_params, push_postgres_array, PgDate, PgTimestamp};

pub use cursor::SqlxCursor;
pub use linqr_store::{
    Collection, Dataset, Db, ExecutionPlan, PhysicalTemplate, PlanStep, StepKind, StorageError,
    Table,
};
pub use pg::{Postgres, PostgresDriver};
pub use sqlite::{SqlxSqlite, SqlxSqliteDriver};

/// Why the SQLx adapter declines a plan shape or bound parameter value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqlxRefusal {
    TextPattern,
    UncheckedIntegerArithmetic,
    UncheckedDecimalArithmetic,
    FloatMembership,
    WherePlanShape,
    UnsupportedAggregateShape,
    UnsupportedOperator(&'static str),
    EmbeddedNul { param_index: usize },
    NonFiniteFloat,
    UnsignedOverflow { value: u64 },
    PostgresDateRange,
    PostgresTimestampRange,
    /// Tables participating in one SQLx join or semi-join must belong to the same database or transaction.
    CrossDatabaseJoin,
}

impl std::fmt::Display for SqlxRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TextPattern => f.write_str("wildcard text predicates are unsupported"),
            Self::UncheckedIntegerArithmetic => {
                f.write_str("headless SQLite cannot evaluate checked integer arithmetic")
            }
            Self::FloatMembership => {
                f.write_str("headless SQLite cannot decode exact floating-point membership sets")
            }
            Self::UncheckedDecimalArithmetic => f.write_str(
                "the SQL dialect cannot preserve exact decimal arithmetic for this operation",
            ),
            Self::WherePlanShape => f.write_str("a SQL WHERE predicate requires a filter-only plan"),
            Self::UnsupportedAggregateShape => {
                f.write_str("standalone sum or unsupported summary shape in headless SQL compilation")
            }
            Self::UnsupportedOperator(reason) => f.write_str(reason),
            Self::EmbeddedNul { param_index } => {
                write!(f, "parameter {param_index} contains an embedded NUL byte")
            }
            Self::NonFiniteFloat => {
                f.write_str("NaN and infinite floats are not valid SQL column values")
            }
            Self::UnsignedOverflow { value } => {
                write!(f, "{value} exceeds signed 64-bit SQL integer capacity")
            }
            Self::PostgresDateRange => {
                f.write_str("date is outside the shared finite PostgreSQL DATE range")
            }
            Self::PostgresTimestampRange => {
                f.write_str("timestamp is outside the shared finite PostgreSQL TIMESTAMPTZ range")
            }
            Self::CrossDatabaseJoin => {
                f.write_str("all tables in a SQLx join or semi-join must belong to the same database; use .seam() to execute across database boundaries")
            }
        }
    }
}

impl std::error::Error for SqlxRefusal {}

pub(crate) fn map_shape_refusal(reason: RelationalShapeRefusal) -> SqlxRefusal {
    match reason {
        RelationalShapeRefusal::TextPattern => SqlxRefusal::TextPattern,
        RelationalShapeRefusal::UncheckedIntegerArithmetic => {
            SqlxRefusal::UncheckedIntegerArithmetic
        }
        RelationalShapeRefusal::FloatMembership => SqlxRefusal::FloatMembership,
        RelationalShapeRefusal::UncheckedDecimalArithmetic => {
            SqlxRefusal::UncheckedDecimalArithmetic
        }
        RelationalShapeRefusal::UncheckedStandaloneSum | RelationalShapeRefusal::SummaryShape => {
            SqlxRefusal::UnsupportedAggregateShape
        }
        RelationalShapeRefusal::UnsupportedOperator(reason) => {
            SqlxRefusal::UnsupportedOperator(reason)
        }
    }
}

pub(crate) fn map_value_issue(issue: RelationalValueIssue) -> StorageError {
    match issue {
        RelationalValueIssue::InvalidScalar(err) => StorageError::value(err),
        RelationalValueIssue::EmbeddedNul { param_index } => {
            StorageError::value(SqlxRefusal::EmbeddedNul { param_index })
        }
        RelationalValueIssue::NonFiniteFloat => StorageError::value(SqlxRefusal::NonFiniteFloat),
        RelationalValueIssue::UnsignedOverflow { value } => {
            StorageError::value(SqlxRefusal::UnsignedOverflow { value })
        }
        RelationalValueIssue::UnexpectedList => {
            StorageError::value("list parameter requires an array bind recipe")
        }
        RelationalValueIssue::InvalidBindSlot { param_index } => {
            StorageError::value(format!("missing parameter at bind slot {param_index}"))
        }
        RelationalValueIssue::ExpectedList { param_index } => {
            StorageError::value(format!("expected list parameter at bind slot {param_index}"))
        }
    }
}

pub(crate) fn map_sqlx_error(err: sqlx::Error) -> StorageError {
    if let sqlx::Error::Database(ref db_err) = err {
        match db_err.code().as_deref() {
            Some("22012") => return EvalError::DivisionByZero.into(),
            Some("22003") => return EvalError::ArithmeticOverflow.into(),
            Some("2201E") => return EvalError::NonFiniteFloat.into(),
            _ => {}
        }
    }
    StorageError::engine(err)
}

pub(crate) struct SqliteChunkCompiler;
impl PlanCompiler for SqliteChunkCompiler {
    type Artifact = CompiledRelational;
    type Refusal = SqlxRefusal;

    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal> {
        compile_relational(template, RelationalDialect::SqliteHeadless, false)
            .map_err(map_shape_refusal)
    }
}

pub(crate) struct PostgresChunkCompiler;
impl PlanCompiler for PostgresChunkCompiler {
    type Artifact = CompiledRelational;
    type Refusal = SqlxRefusal;

    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal> {
        compile_relational(template, RelationalDialect::Postgres, false).map_err(map_shape_refusal)
    }
}

pub(crate) struct PostgresPgVectorChunkCompiler;
impl PlanCompiler for PostgresPgVectorChunkCompiler {
    type Artifact = CompiledRelational;
    type Refusal = SqlxRefusal;

    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal> {
        compile_relational(template, RelationalDialect::PostgresPgVector, false)
            .map_err(map_shape_refusal)
    }
}

pub(crate) static SQLITE_CACHE: ArtifactCache<CompiledRelational> = ArtifactCache::new();
pub(crate) static POSTGRES_CACHE: ArtifactCache<CompiledRelational> = ArtifactCache::new();
pub(crate) static POSTGRES_PGVECTOR_CACHE: ArtifactCache<CompiledRelational> = ArtifactCache::new();

/// Cache activity for SQLx statements targeting SQLite.
pub fn sqlite_cache_stats() -> ArtifactCacheStats {
    SQLITE_CACHE.stats()
}

/// Cache activity for SQLite artifacts that attach exact output totals.
pub fn counted_sqlite_cache_stats() -> ArtifactCacheStats {
    sqlite::SQLITE_COUNTED_CACHE.stats()
}

/// Cache activity for ordinary PostgreSQL artifacts used in SQLx.
pub fn postgres_cache_stats() -> ArtifactCacheStats {
    POSTGRES_CACHE.stats()
}

/// Cache activity for PostgreSQL artifacts that attach exact output totals.
pub fn counted_postgres_cache_stats() -> ArtifactCacheStats {
    pg::POSTGRES_COUNTED_CACHE.stats()
}

macro_rules! define_statement {
    ($name:ident, $style:expr) => {
        /// Compiled SQL statement or `WHERE` predicate carrying structured [`SqlChunk`]s and bound values.
        pub struct $name {
            sql: String,
            chunks: ChunkList,
            binds: Vec<BindRecipe>,
            values: Vec<RelationalValue>,
            outputs: Vec<ValueType>,
        }

        impl $name {
            fn from_parts(
                chunks: ChunkList,
                binds: Vec<BindRecipe>,
                values: Vec<RelationalValue>,
                outputs: Vec<ValueType>,
            ) -> Self {
                let sql = chunks.render($style);
                Self {
                    sql,
                    chunks,
                    binds,
                    values,
                    outputs,
                }
            }

            /// Rendered SQL text (`?1, ?2` for SQLite; `$1, $2` for PostgreSQL).
            pub fn sql(&self) -> &str {
                &self.sql
            }

            /// Structured chunks of raw SQL syntax and 0-based bind indices.
            pub fn chunks(&self) -> &[SqlChunk] {
                self.chunks.as_slice()
            }

            /// Value-free recipe for each bind slot in parameter index order.
            pub fn binds(&self) -> &[BindRecipe] {
                &self.binds
            }

            /// Validated driver-neutral parameter values in parameter index order.
            pub fn values(&self) -> &[RelationalValue] {
                &self.values
            }

            /// Types of the selected output columns (empty for a `WHERE` predicate fragment).
            pub fn outputs(&self) -> &[ValueType] {
                &self.outputs
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($name))
                    .field("sql", &self.sql)
                    .field("binds", &self.binds)
                    .field("outputs", &self.outputs)
                    .finish_non_exhaustive()
            }
        }
    };
}

define_statement!(SqliteStatement, PlaceholderStyle::QuestionNumbered);
define_statement!(PostgresStatement, PlaceholderStyle::DollarNumbered);

/// Compiles a `SELECT` statement for SQLite using cached relational chunks.
pub fn compile_sqlite<T: Queryable, Out, Mode>(
    plan: &Plan<T, Out, Mode>,
) -> Result<SqliteStatement, StorageError> {
    let (template, params) = lower_to_physical(None, plan, Fetch::All)?;
    let (artifact, _) = SQLITE_CACHE
        .get_or_compile::<SqliteChunkCompiler>(&template)
        .map_err(StorageError::unsupported)?;
    let values = bind_relational_params(&artifact.binds, &params, RelationalDialect::SqliteHeadless)
        .map_err(map_value_issue)?;
    Ok(SqliteStatement::from_parts(
        artifact.chunks.clone(),
        artifact.binds.clone(),
        values,
        artifact.outputs.clone(),
    ))
}

/// Append a bound predicate to a caller-owned SQLx statement. The builder selects
/// the dialect. Compilation finishes before the statement is modified.
pub trait PushFilter {
    fn push_filter<T: Queryable>(&mut self, rule: &linqr::Rule<T>) -> Result<&mut Self, StorageError>;
}

impl PushFilter for QueryBuilder<SqlxSqliteBackend> {
    fn push_filter<T: Queryable>(&mut self, rule: &linqr::Rule<T>) -> Result<&mut Self, StorageError> {
        push_sqlite(self, &compile_sqlite_where(rule)?);
        Ok(self)
    }
}

impl PushFilter for QueryBuilder<SqlxPostgres> {
    fn push_filter<T: Queryable>(&mut self, rule: &linqr::Rule<T>) -> Result<&mut Self, StorageError> {
        push_postgres(self, &compile_postgres_where(rule)?);
        Ok(self)
    }
}

/// Compiles a filter-only plan into an unqualified SQLite `WHERE` predicate fragment.
pub fn compile_sqlite_where<T: Queryable, Out, Mode>(
    plan: &Plan<T, Out, Mode>,
) -> Result<SqliteStatement, StorageError> {
    plan.validate()?;
    if !plan.is_filter_only() {
        return Err(StorageError::unsupported(SqlxRefusal::WherePlanShape));
    }
    let (template, params) = lower_to_physical(None, plan, Fetch::All)?;
    let (chunks, binds) = compile_relational_where(&template, RelationalDialect::SqliteHeadless)
        .map_err(|e| StorageError::unsupported(map_shape_refusal(e)))?;
    let values = bind_relational_params(&binds, &params, RelationalDialect::SqliteHeadless)
        .map_err(map_value_issue)?;
    Ok(SqliteStatement::from_parts(
        chunks,
        binds,
        values,
        Vec::new(),
    ))
}

/// Compiles a `SELECT` statement for PostgreSQL using cached relational chunks.
pub fn compile_postgres<T: Queryable, Out, Mode>(
    plan: &Plan<T, Out, Mode>,
) -> Result<PostgresStatement, StorageError> {
    let (template, params) = lower_to_physical(None, plan, Fetch::All)?;
    let (artifact, _) = POSTGRES_CACHE
        .get_or_compile::<PostgresChunkCompiler>(&template)
        .map_err(StorageError::unsupported)?;
    let values = bind_postgres_params(&artifact.binds, &params, false)?;
    Ok(PostgresStatement::from_parts(
        artifact.chunks.clone(),
        artifact.binds.clone(),
        values,
        artifact.outputs.clone(),
    ))
}

/// Compiles a filter-only plan into an unqualified PostgreSQL `WHERE` predicate fragment.
/// PostgreSQL natively checks 64-bit integer (`BIGINT`) overflow and division by zero on the server.
pub fn compile_postgres_where<T: Queryable, Out, Mode>(
    plan: &Plan<T, Out, Mode>,
) -> Result<PostgresStatement, StorageError> {
    plan.validate()?;
    if !plan.is_filter_only() {
        return Err(StorageError::unsupported(SqlxRefusal::WherePlanShape));
    }
    let (template, params) = lower_to_physical(None, plan, Fetch::All)?;
    let (chunks, binds) = compile_relational_where(&template, RelationalDialect::Postgres)
        .map_err(|e| StorageError::unsupported(map_shape_refusal(e)))?;
    let values = bind_postgres_params(&binds, &params, false)?;
    Ok(PostgresStatement::from_parts(
        chunks,
        binds,
        values,
        Vec::new(),
    ))
}

/// Appends a compiled SQLite statement or `WHERE` fragment directly to a caller's [`QueryBuilder<Sqlite>`]
/// by walking its structured [`SqlChunk`]s — with zero SQL text re-lexing.
pub fn push_sqlite(
    builder: &mut QueryBuilder<SqlxSqliteBackend>,
    statement: &SqliteStatement,
) {
    push_sqlite_chunks(builder, &statement.chunks, &statement.values, None).expect("schema names need no slot mapping");
}

/// Appends a compiled SQLite statement to a caller's [`QueryBuilder<Sqlite>`], substituting
/// quoted runtime table names for each [`linqr_store::RelationSlot`] in `tables`.
pub fn push_sqlite_with_tables(
    builder: &mut QueryBuilder<SqlxSqliteBackend>,
    statement: &SqliteStatement,
    tables: &[String],
) -> Result<(), StorageError> {
    push_sqlite_chunks(builder, &statement.chunks, &statement.values, Some(tables))
}

pub(crate) fn push_sqlite_chunks(
    builder: &mut QueryBuilder<SqlxSqliteBackend>,
    chunks: &ChunkList,
    values: &[RelationalValue],
    tables: Option<&[String]>,
) -> Result<(), StorageError> {
    chunks.visit(tables, |part| {
        match part {
            SqlPart::Sql(raw) => {
                builder.push(raw);
            }
            SqlPart::Bind(slot) => match &values[slot] {
                RelationalValue::Null => {
                    builder.push_bind(Option::<i64>::None);
                }
                RelationalValue::Bool(value) => {
                    builder.push_bind(i64::from(*value));
                }
                RelationalValue::I64(value) => {
                    builder.push_bind(*value);
                }
                RelationalValue::F64(value) => {
                    builder.push_bind(*value);
                }
                RelationalValue::Text(value) => {
                    builder.push_bind(value.as_str());
                }
                RelationalValue::Bytes(value) => {
                    builder.push_bind(value.as_slice());
                }
                RelationalValue::Date(_)
                | RelationalValue::Timestamp(_)
                | RelationalValue::Uuid(_)
                | RelationalValue::Array(..) => {
                    unreachable!("SQLite uses integer, blob, and JSON bindings")
                }
            },
        }
    })
}

/// Appends a compiled PostgreSQL statement or `WHERE` fragment directly to a caller's [`QueryBuilder<Postgres>`]
/// by walking its structured [`SqlChunk`]s — renumbering `$n` slots automatically in text order.
pub fn push_postgres(
    builder: &mut QueryBuilder<SqlxPostgres>,
    statement: &PostgresStatement,
) {
    push_postgres_chunks(builder, &statement.chunks, &statement.values, None).expect("schema names need no slot mapping");
}

/// Appends a compiled PostgreSQL statement to a caller's [`QueryBuilder<Postgres>`], substituting
/// quoted runtime table names for each [`linqr_store::RelationSlot`] in `tables`.
pub fn push_postgres_with_tables(
    builder: &mut QueryBuilder<SqlxPostgres>,
    statement: &PostgresStatement,
    tables: &[String],
) -> Result<(), StorageError> {
    push_postgres_chunks(builder, &statement.chunks, &statement.values, Some(tables))
}

pub(crate) fn push_postgres_chunks(
    builder: &mut QueryBuilder<SqlxPostgres>,
    chunks: &ChunkList,
    values: &[RelationalValue],
    tables: Option<&[String]>,
) -> Result<(), StorageError> {
    chunks.visit(tables, |part| {
        match part {
            SqlPart::Sql(raw) => {
                builder.push(raw);
            }
            SqlPart::Bind(slot) => match &values[slot] {
                RelationalValue::Null => {
                    builder.push_bind(Option::<String>::None);
                }
                RelationalValue::Bool(value) => {
                    builder.push_bind(*value);
                }
                RelationalValue::I64(value) => {
                    builder.push_bind(*value);
                }
                RelationalValue::F64(value) => {
                    builder.push_bind(*value);
                }
                RelationalValue::Text(value) => {
                    builder.push_bind(value.as_str());
                }
                RelationalValue::Bytes(value) => {
                    builder.push_bind(value.as_slice());
                }
                RelationalValue::Date(days) => {
                    builder.push_bind(PgDate::from_unix(*days).expect("validated date"));
                }
                RelationalValue::Timestamp(micros) => {
                    builder.push_bind(PgTimestamp::from_unix(*micros).expect("validated timestamp"));
                }
                RelationalValue::Uuid(value) => {
                    builder.push_bind(sqlx::types::Uuid::from_u128(*value));
                }
                RelationalValue::Array(element, values) => {
                    push_postgres_array(builder, *element, values);
                }
            },
        }
    })
}
