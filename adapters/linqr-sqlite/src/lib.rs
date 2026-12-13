//! Run LinqR queries in SQLite.
//!
//! Use [`SqliteDatabase`] for multiple tables and joins, or [`SqliteStore`] for a
//! single in-memory table. [`AsyncSqliteDb`] provides asynchronous access to a store.
//! [`ScopedSqliteDb`] applies a mandatory filter before caller stages.
//!
//! `SqliteCompiler` turns a physical template into SQL and a binding recipe.
//! Managed connections register functions for checked arithmetic. Standalone
//! SQL compilation refuses expressions that require those functions.

use linqr_storage::*;
use linqr::query::IntoFilter;
use linqr::{LinqSource, Plan, Queryable};
mod database;
mod emission;
mod summary;
mod watch;

pub use database::{
    ScopedSqliteTable, SqliteDatabase, SqliteJoin, SqliteJoined, SqliteRelated, SqliteTable,
};
pub use emission::{compile_sqlite, compile_sqlite_where, sqlite_emission_cache_stats, SqliteStatement};

/// Why this adapter declines a query or a value. These are facts about this engine. One travels
/// inside a `StorageError` as its source: `error.reason::<SqliteRefusal>()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqliteRefusal {
    CheckedSum,
    SummaryShape,
    WherePlanShape,
    ScopePlanShape,
    CheckedPredicate,
    ScopeViolation,
    /// SQLite's text functions stop at a NUL character.
    EmbeddedNul { param_index: usize },
    /// SQLite stores NaN as NULL.
    NonFiniteFloat,
    /// SQLite integers are signed 64-bit.
    UnsignedOverflow { value: u64 },
    /// Headless SQLite cannot evaluate checked decimal arithmetic or averages without UDFs.
    DecimalArithmetic,
    /// SQLite's native pattern operators have different wildcard rules.
    TextPattern,
    /// Headless SQLite cannot evaluate checked integer arithmetic without UDFs.
    IntegerArithmetic,
    FloatMembership,
    NullableKey,
    /// Multi-table joins and semi-joins require all input tables to belong to the same database.
    CrossDatabaseJoin,
}

impl std::fmt::Display for SqliteRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CheckedSum => f.write_str("standalone checked sum is not supported by SQLite"),
            Self::SummaryShape => f.write_str("SQLite summaries require a signed integer total, an accessible rowid, and infallible expressions"),
            Self::WherePlanShape => f.write_str("a SQLite WHERE predicate requires a filter-only plan"),
            Self::ScopePlanShape => f.write_str("a SQLite row scope requires a filter-only plan"),
            Self::CheckedPredicate => f.write_str("SQLite cannot preserve checked arithmetic in a policy predicate"),
            Self::ScopeViolation => f.write_str("the row does not satisfy the SQLite write scope"),
            SqliteRefusal::EmbeddedNul { param_index } => write!(f, "value {param_index} is text with a NUL character, which SQLite's text functions stop at"),
            SqliteRefusal::NonFiniteFloat => f.write_str("SQLite stores NaN as NULL, and LinqR has no infinite floats"),
            SqliteRefusal::UnsignedOverflow { value } => write!(f, "{value} does not fit SQLite's signed 64-bit integer"),
            SqliteRefusal::DecimalArithmetic => f.write_str("headless SQLite cannot evaluate decimal arithmetic or averages"),
            Self::TextPattern => f.write_str("wildcard text predicates are unsupported"),
            Self::FloatMembership => f.write_str("headless SQLite cannot decode exact floating-point membership sets"),
            Self::NullableKey => f.write_str("managed SQLite tables require a non-null key"),
            SqliteRefusal::IntegerArithmetic => f.write_str("headless SQLite cannot evaluate checked integer arithmetic"),
            SqliteRefusal::CrossDatabaseJoin => f.write_str("all tables in a SQLite join must belong to the same SqliteDatabase"),
        }
    }
}
impl std::error::Error for SqliteRefusal {}

// Table and column names, and the attribute that overrides them, are relational concerns shared
// by every relational adapter.
pub use linqr_relational::{
    bind_relational_params, column_name, compile_relational, compile_relational_where, quote_ident,
    relational, table_name, BindRecipe, ChunkList, PlaceholderStyle, RelationalDialect,
    RelationalShapeRefusal, RelationalValue, RelationalValueIssue,
};
use rusqlite::{types::Value as SqlValue, Connection};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqliteArtifact {
    pub sql: String,
    pub chunks: ChunkList,
    pub binds: Vec<BindRecipe>,
    /// The type of each selected value, to decode what SQLite returns.
    pub outputs: Vec<ValueType>,
}

pub struct SqliteCompiler;

impl PlanCompiler for SqliteCompiler {
    type Artifact = SqliteArtifact;
    type Refusal = SqliteRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<Self::Artifact, SqliteRefusal> {
        Self::compile_with_output_total(tpl, false)
    }
}

impl From<RelationalShapeRefusal> for SqliteRefusal {
    fn from(reason: RelationalShapeRefusal) -> Self {
        match reason {
            RelationalShapeRefusal::UncheckedStandaloneSum => SqliteRefusal::CheckedSum,
            RelationalShapeRefusal::SummaryShape => SqliteRefusal::SummaryShape,
            RelationalShapeRefusal::TextPattern => SqliteRefusal::TextPattern,
            RelationalShapeRefusal::FloatMembership => SqliteRefusal::FloatMembership,
            RelationalShapeRefusal::UncheckedIntegerArithmetic => SqliteRefusal::IntegerArithmetic,
            RelationalShapeRefusal::UncheckedDecimalArithmetic => SqliteRefusal::DecimalArithmetic,
        }
    }
}

impl SqliteCompiler {
    pub(crate) fn compile_for_dialect(
        tpl: &PhysicalTemplate,
        dialect: RelationalDialect,
        count_output: bool,
    ) -> Result<SqliteArtifact, SqliteRefusal> {
        let compiled = compile_relational(tpl, dialect, count_output)?;
        Ok(SqliteArtifact {
            sql: compiled.render_sql(PlaceholderStyle::QuestionNumbered),
            chunks: compiled.chunks,
            binds: compiled.binds,
            outputs: compiled.outputs,
        })
    }

    fn compile_with_output_total(
        tpl: &PhysicalTemplate,
        count_output: bool,
    ) -> Result<SqliteArtifact, SqliteRefusal> {
        Self::compile_for_dialect(tpl, RelationalDialect::SqliteChecked, count_output)
    }
}

// ============================================================================
// Artifact cache, keyed on the value-free `PhysicalTemplate`
// ============================================================================

static ARTIFACT_CACHE: ArtifactCache<SqliteArtifact> = ArtifactCache::new();

/// Cache activity for ordinary managed SQLite artifacts.
pub fn sqlite_cache_stats() -> ArtifactCacheStats {
    ARTIFACT_CACHE.stats()
}

/// Cache activity for managed SQLite artifacts that attach exact output totals.
pub fn counted_sqlite_cache_stats() -> ArtifactCacheStats {
    watch::COUNTED_CACHE.stats()
}

/// Returns the compiled artifact and whether it was a cache hit.
pub fn compile_cached_sqlite(tpl: &PhysicalTemplate) -> Result<(Arc<SqliteArtifact>, bool), SqliteRefusal> {
    ARTIFACT_CACHE.get_or_compile::<SqliteCompiler>(tpl)
}

// ============================================================================
// SQLite database engine (`rusqlite::Connection`)
// ============================================================================

fn relational_to_sql(val: RelationalValue) -> SqlValue {
    match val {
        RelationalValue::Null => SqlValue::Null,
        RelationalValue::Bool(b) => SqlValue::Integer(i64::from(b)),
        RelationalValue::I64(n) => SqlValue::Integer(n),
        RelationalValue::F64(v) => SqlValue::Real(v),
        RelationalValue::Text(s) => SqlValue::Text(s),
        RelationalValue::Bytes(b) => SqlValue::Blob(b),
        RelationalValue::Date(_) | RelationalValue::Timestamp(_) | RelationalValue::Uuid(_)
        | RelationalValue::Array(..) => unreachable!("SQLite uses integer, blob, and JSON bindings"),
    }
}

fn validate_and_bind_params(
    binds: &[BindRecipe],
    params: &[Scalar],
) -> Result<Vec<SqlValue>, StorageError> {
    let rel_vals = bind_relational_params(binds, params, RelationalDialect::SqliteHeadless)
        .map_err(|issue| match issue {
            RelationalValueIssue::InvalidScalar(err) => StorageError::value(err),
            RelationalValueIssue::EmbeddedNul { param_index } => {
                StorageError::value(SqliteRefusal::EmbeddedNul { param_index })
            }
            RelationalValueIssue::NonFiniteFloat => {
                StorageError::value(SqliteRefusal::NonFiniteFloat)
            }
            RelationalValueIssue::UnsignedOverflow { value } => {
                StorageError::value(SqliteRefusal::UnsignedOverflow { value })
            }
        })?;
    Ok(rel_vals.into_iter().map(relational_to_sql).collect())
}

/// One in-memory table for any `Queryable` entity. `CREATE TABLE`,
/// `INSERT` and row decoding are driven by
/// `Queryable::schema()`. A nested `1:1` value struct is stored as flattened columns
/// (`meta_priority`), named by [`column_name`].
pub struct SqliteStore<T: Queryable> {
    conn: Mutex<Connection>,
    uri: String,
    _entity: PhantomData<fn() -> T>,
}

const SQLITE_DIV_ZERO_MARKER: &str = "linqr.eval.div_zero";
const SQLITE_INEXACT_DIV_MARKER: &str = "linqr.eval.inexact_div";
const SQLITE_OVERFLOW_MARKER: &str = "linqr.eval.overflow";
const SQLITE_NON_FINITE_MARKER: &str = "linqr.eval.non_finite";

struct CheckedSumI64;
impl rusqlite::functions::Aggregate<i64, i64> for CheckedSumI64 {
    fn init(&self, _: &mut rusqlite::functions::Context<'_>) -> rusqlite::Result<i64> {
        Ok(0)
    }

    fn step(
        &self,
        ctx: &mut rusqlite::functions::Context<'_>,
        acc: &mut i64,
    ) -> rusqlite::Result<()> {
        use rusqlite::types::ValueRef;
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(()),
            ValueRef::Integer(n) => {
                *acc = acc.checked_add(n).ok_or_else(|| {
                    rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into())
                })?;
                Ok(())
            }
            other => Err(rusqlite::Error::UserFunctionError(
                format!("expected integer in _linqr_sum_i64, got {other:?}").into(),
            )),
        }
    }

    fn finalize(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: Option<i64>,
    ) -> rusqlite::Result<i64> {
        Ok(acc.unwrap_or(0))
    }
}

// Values past SQLite's signed range use a fixed-width digit string. SQLite
// orders all integers first, then sorts these equal-width strings numerically.
// Decode at the next numeric operation as well as at the driver boundary.
fn wide_unsigned(bytes: &[u8]) -> rusqlite::Result<u64> {
    std::str::from_utf8(bytes).ok()
        .filter(|text| text.len() == 20 && text.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|text| text.parse::<u64>().ok())
        .filter(|&n| n > i64::MAX as u64)
        .ok_or_else(|| rusqlite::Error::UserFunctionError("invalid unsigned total".into()))
}

struct CheckedSumU64;
impl rusqlite::functions::Aggregate<u64, SqlValue> for CheckedSumU64 {
    fn init(&self, _: &mut rusqlite::functions::Context<'_>) -> rusqlite::Result<u64> {
        Ok(0)
    }

    fn step(
        &self,
        ctx: &mut rusqlite::functions::Context<'_>,
        acc: &mut u64,
    ) -> rusqlite::Result<()> {
        use rusqlite::types::ValueRef;
        let overflow = || rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into());
        let value = match ctx.get_raw(0) {
            ValueRef::Null => return Ok(()),
            ValueRef::Integer(n) => u64::try_from(n).map_err(|_| overflow())?,
            ValueRef::Text(bytes) => wide_unsigned(bytes)?,
            other => return Err(rusqlite::Error::UserFunctionError(
                format!("expected unsigned integer in _linqr_sum_u64, got {other:?}").into(),
            )),
        };
        *acc = acc.checked_add(value).ok_or_else(overflow)?;
        Ok(())
    }

    fn finalize(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: Option<u64>,
    ) -> rusqlite::Result<SqlValue> {
        let total = acc.unwrap_or(0);
        if let Ok(signed) = i64::try_from(total) {
            Ok(SqlValue::Integer(signed))
        } else {
            Ok(SqlValue::Text(format!("{total:020}")))
        }
    }
}

struct CheckedAvg;
impl rusqlite::functions::Aggregate<AggregateAcc, SqlValue> for CheckedAvg {
    fn init(&self, _: &mut rusqlite::functions::Context<'_>) -> rusqlite::Result<AggregateAcc> {
        Ok(AggregateAcc::from_op(AggregateOp::Avg { expr: ExprId(0) }))
    }

    fn step(
        &self,
        ctx: &mut rusqlite::functions::Context<'_>,
        acc: &mut AggregateAcc,
    ) -> rusqlite::Result<()> {
        use rusqlite::types::ValueRef;
        let scalar = match ctx.get_raw(0) {
            ValueRef::Null => Scalar::Null,
            ValueRef::Integer(n) => Scalar::I64(n),
            ValueRef::Text(bytes) => Scalar::U64(wide_unsigned(bytes)?),
            ValueRef::Real(v) => {
                if !v.is_finite() {
                    return Err(rusqlite::Error::UserFunctionError(
                        SQLITE_NON_FINITE_MARKER.into(),
                    ));
                }
                Scalar::F64(Real(v))
            }
            other => {
                return Err(rusqlite::Error::UserFunctionError(
                    format!("expected number in _linqr_avg, got {other:?}").into(),
                ))
            }
        };
        acc.step_scalar(scalar).map_err(|err| match err {
            EvalError::NonFiniteFloat => {
                rusqlite::Error::UserFunctionError(SQLITE_NON_FINITE_MARKER.into())
            }
            EvalError::ArithmeticOverflow => {
                rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into())
            }
            other => rusqlite::Error::UserFunctionError(other.to_string().into()),
        })
    }

    fn finalize(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: Option<AggregateAcc>,
    ) -> rusqlite::Result<SqlValue> {
        match acc.map(AggregateAcc::finish) {
            None | Some(Scalar::Null) => Ok(SqlValue::Null),
            Some(Scalar::F64(v)) => Ok(SqlValue::Real(v.0)),
            other => unreachable!("unexpected avg output: {other:?}"),
        }
    }
}

struct CheckedSumF64;
impl rusqlite::functions::Aggregate<f64, f64> for CheckedSumF64 {
    fn init(&self, _: &mut rusqlite::functions::Context<'_>) -> rusqlite::Result<f64> {
        Ok(0.0)
    }

    fn step(
        &self,
        ctx: &mut rusqlite::functions::Context<'_>,
        acc: &mut f64,
    ) -> rusqlite::Result<()> {
        use rusqlite::types::ValueRef;
        let x = match ctx.get_raw(0) {
            ValueRef::Null => return Ok(()),
            ValueRef::Real(v) => v,
            ValueRef::Integer(n) => n as f64,
            other => {
                return Err(rusqlite::Error::UserFunctionError(
                    format!("expected float in _linqr_sum_f64, got {other:?}").into(),
                ))
            }
        };
        if !x.is_finite() {
            return Err(rusqlite::Error::UserFunctionError(
                SQLITE_NON_FINITE_MARKER.into(),
            ));
        }
        let next = *acc + x;
        if !next.is_finite() {
            return Err(rusqlite::Error::UserFunctionError(
                SQLITE_OVERFLOW_MARKER.into(),
            ));
        }
        *acc = next;
        Ok(())
    }

    fn finalize(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: Option<f64>,
    ) -> rusqlite::Result<f64> {
        Ok(acc.unwrap_or(0.0))
    }
}

fn decode_decimal_arg(v: rusqlite::types::ValueRef<'_>) -> rusqlite::Result<Option<linqr::Decimal>> {
    use rusqlite::types::ValueRef;
    match v {
        ValueRef::Null => Ok(None),
        ValueRef::Blob(bytes) => {
            let arr: [u8; 24] = bytes.try_into().map_err(|_| {
                rusqlite::Error::UserFunctionError(
                    format!("expected 24-byte decimal blob, got {} bytes", bytes.len()).into(),
                )
            })?;
            let dec = linqr::Decimal::from_ordered_bytes(arr).ok_or_else(|| {
                rusqlite::Error::UserFunctionError("invalid 24-byte decimal blob".into())
            })?;
            Ok(Some(dec))
        }
        other => Err(rusqlite::Error::UserFunctionError(
            format!("expected decimal blob, got {other:?}").into(),
        )),
    }
}

struct CheckedSumDecimal;
impl rusqlite::functions::Aggregate<linqr::Decimal, SqlValue> for CheckedSumDecimal {
    fn init(&self, _: &mut rusqlite::functions::Context<'_>) -> rusqlite::Result<linqr::Decimal> {
        Ok(linqr::Decimal::ZERO)
    }

    fn step(
        &self,
        ctx: &mut rusqlite::functions::Context<'_>,
        acc: &mut linqr::Decimal,
    ) -> rusqlite::Result<()> {
        if let Some(d) = decode_decimal_arg(ctx.get_raw(0))? {
            *acc = acc.checked_add(d).ok_or_else(|| {
                rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into())
            })?;
        }
        Ok(())
    }

    fn finalize(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: Option<linqr::Decimal>,
    ) -> rusqlite::Result<SqlValue> {
        Ok(SqlValue::Blob(
            acc.unwrap_or(linqr::Decimal::ZERO)
                .to_ordered_bytes()
                .to_vec(),
        ))
    }
}

struct CheckedAvgDecimal;
impl rusqlite::functions::Aggregate<AggregateAcc, SqlValue> for CheckedAvgDecimal {
    fn init(&self, _: &mut rusqlite::functions::Context<'_>) -> rusqlite::Result<AggregateAcc> {
        Ok(AggregateAcc::from_op(AggregateOp::Avg { expr: ExprId(0) }))
    }

    fn step(
        &self,
        ctx: &mut rusqlite::functions::Context<'_>,
        acc: &mut AggregateAcc,
    ) -> rusqlite::Result<()> {
        if let Some(d) = decode_decimal_arg(ctx.get_raw(0))? {
            acc.step_scalar(Scalar::Decimal(d)).map_err(|err| match err {
                EvalError::NonFiniteFloat => {
                    rusqlite::Error::UserFunctionError(SQLITE_NON_FINITE_MARKER.into())
                }
                EvalError::ArithmeticOverflow => {
                    rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into())
                }
                other => rusqlite::Error::UserFunctionError(other.to_string().into()),
            })?;
        }
        Ok(())
    }

    fn finalize(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: Option<AggregateAcc>,
    ) -> rusqlite::Result<SqlValue> {
        match acc.map(AggregateAcc::finish) {
            None | Some(Scalar::Null) => Ok(SqlValue::Null),
            Some(Scalar::F64(v)) => Ok(SqlValue::Real(v.0)),
            other => unreachable!("unexpected avg output: {other:?}"),
        }
    }
}

fn register_checked_functions(conn: &Connection) -> Result<(), StorageError> {
    use rusqlite::functions::FunctionFlags;
    use rusqlite::types::ValueRef;

    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    conn.create_scalar_function("_linqr_f64", 1, flags, |ctx| {
        Ok(ctx.get::<Option<i64>>(0)?.map(|bits| f64::from_bits(bits as u64)))
    }).map_err(engine)?;
    let binop = |conn: &Connection,
                 name: &str,
                 op: fn(i64, i64) -> Result<i64, &'static str>|
     -> Result<(), StorageError> {
        conn.create_scalar_function(name, 2, flags, move |ctx| match (ctx.get_raw(0), ctx.get_raw(1)) {
            (ValueRef::Null, _) | (_, ValueRef::Null) => Ok(SqlValue::Null),
            (ValueRef::Integer(a), ValueRef::Integer(b)) => op(a, b)
                .map(SqlValue::Integer)
                .map_err(|marker| rusqlite::Error::UserFunctionError(marker.into())),
            (a, b) => Err(rusqlite::Error::UserFunctionError(
                format!("unexpected operands in {a:?}, {b:?}").into(),
            )),
        })
        .map_err(engine)
    };

    binop(conn, "_linqr_add", |a, b| {
        a.checked_add(b).ok_or(SQLITE_OVERFLOW_MARKER)
    })?;
    binop(conn, "_linqr_sub", |a, b| {
        a.checked_sub(b).ok_or(SQLITE_OVERFLOW_MARKER)
    })?;
    binop(conn, "_linqr_mul", |a, b| {
        a.checked_mul(b).ok_or(SQLITE_OVERFLOW_MARKER)
    })?;
    binop(conn, "_linqr_div", |a, b| {
        if b == 0 {
            return Err(SQLITE_DIV_ZERO_MARKER);
        }
        a.checked_div(b).ok_or(SQLITE_OVERFLOW_MARKER)
    })?;

    for (name, op) in [
        ("_linqr_dec_add", ArithOp::Add),
        ("_linqr_dec_sub", ArithOp::Sub),
        ("_linqr_dec_mul", ArithOp::Mul),
        ("_linqr_dec_div", ArithOp::Div),
    ] {
        conn.create_scalar_function(name, 2, flags, move |ctx| {
            let (Some(a), Some(b)) = (
                decode_decimal_arg(ctx.get_raw(0))?,
                decode_decimal_arg(ctx.get_raw(1))?,
            ) else {
                return Ok(SqlValue::Null);
            };
            op.checked_decimal(a, b)
                .map(|d| SqlValue::Blob(d.to_ordered_bytes().to_vec()))
                .map_err(|err| {
                    let marker = match err {
                        EvalError::DivisionByZero => SQLITE_DIV_ZERO_MARKER,
                        EvalError::InexactDivision => SQLITE_INEXACT_DIV_MARKER,
                        EvalError::ArithmeticOverflow => SQLITE_OVERFLOW_MARKER,
                        other => return rusqlite::Error::UserFunctionError(other.to_string().into()),
                    };
                    rusqlite::Error::UserFunctionError(marker.into())
                })
        })
        .map_err(engine)?;
    }

    conn.create_aggregate_function("_linqr_sum_i64", 1, flags, CheckedSumI64)
        .map_err(engine)?;
    conn.create_aggregate_function("_linqr_sum_u64", 1, flags, CheckedSumU64)
        .map_err(engine)?;
    conn.create_aggregate_function("_linqr_sum_f64", 1, flags, CheckedSumF64)
        .map_err(engine)?;
    conn.create_aggregate_function("_linqr_sum_dec", 1, flags, CheckedSumDecimal)
        .map_err(engine)?;
    conn.create_aggregate_function("_linqr_avg", 1, flags, CheckedAvg)
        .map_err(engine)?;
    conn.create_aggregate_function("_linqr_avg_dec", 1, flags, CheckedAvgDecimal)
        .map_err(engine)?;
    Ok(())
}

fn open_connection(uri: &str) -> Result<Connection, StorageError> {
    let conn = Connection::open(uri).map_err(engine)?;
    register_checked_functions(&conn)?;
    Ok(conn)
}

fn engine(e: rusqlite::Error) -> StorageError {
    let msg = e.to_string();
    if msg.contains(SQLITE_DIV_ZERO_MARKER) {
        return EvalError::DivisionByZero.into();
    }
    if msg.contains(SQLITE_INEXACT_DIV_MARKER) {
        return EvalError::InexactDivision.into();
    }
    if msg.contains(SQLITE_OVERFLOW_MARKER) || msg.contains("integer overflow") {
        return EvalError::ArithmeticOverflow.into();
    }
    if msg.contains(SQLITE_NON_FINITE_MARKER) {
        return EvalError::NonFiniteFloat.into();
    }
    StorageError::engine(msg)
}

fn validate_value(value: &Scalar, index: usize) -> Result<(), StorageError> {
    if let Some(err) = value.invalid_reason() {
        return Err(StorageError::value(err.clone()));
    }
    if contains_nul(value) {
        return Err(StorageError::value(SqliteRefusal::EmbeddedNul { param_index: index }));
    }
    if value.non_finite() {
        return Err(StorageError::value(SqliteRefusal::NonFiniteFloat));
    }
    let unsigned_overflow = |value: &Scalar| match value {
        Scalar::U64(value) if *value > i64::MAX as u64 => Some(*value),
        _ => None,
    };
    let overflow = match value {
        Scalar::List(items) => items.iter().find_map(unsigned_overflow),
        value => unsigned_overflow(value),
    };
    if let Some(value) = overflow {
        return Err(StorageError::value(SqliteRefusal::UnsignedOverflow { value }));
    }
    Ok(())
}

fn encode_row<T: Queryable>(row: &T, index: usize) -> Result<Vec<SqlValue>, StorageError> {
    (0..T::schema().columns.len())
        .map(|field| {
            let value = row.field_scalar(FieldId(field as u16));
            validate_value(&value, index)?;
            Ok(scalar_to_sql(value))
        })
        .collect()
}

fn scalar_to_sql(s: Scalar) -> SqlValue {
    match s {
        Scalar::Null => SqlValue::Null,
        Scalar::Bool(b) => SqlValue::Integer(b as i64),
        Scalar::I64(n) => SqlValue::Integer(n),
        Scalar::U64(u) => SqlValue::Integer(u as i64),
        Scalar::Str(t) => SqlValue::Text(t),
        Scalar::Sym(t) => SqlValue::Text(t.name().to_owned()),
        Scalar::Bytes(b) => SqlValue::Blob(b),
        Scalar::F64(v) => SqlValue::Real(v.0),
        // Microseconds and days as integers; a UUID as its 16 bytes, which `memcmp` orders as
        // the query does.
        Scalar::Timestamp(micros) => SqlValue::Integer(micros),
        Scalar::Date(days) => SqlValue::Integer(i64::from(days)),
        Scalar::Uuid(v) => SqlValue::Blob(v.to_be_bytes().to_vec()),
        Scalar::Decimal(d) => SqlValue::Blob(d.to_ordered_bytes().to_vec()),
        Scalar::List(_) => unreachable!("a column value is never a list"),
        Scalar::Invalid(_) => unreachable!("invalid scalars are refused before SQL conversion"),
    }
}

/// What SQLite returned, as the value the query asked for. SQLite has four storage classes, so
/// this is where an integer becomes a `bool`, a timestamp or a date again, text an enum variant
/// and a blob a UUID. The stored forms are the ones `scalar_to_sql` writes.
fn decode(ty: ValueType, raw: Scalar) -> Result<Scalar, StorageError> {
    Ok(match (ty.kind, raw) {
        (_, Scalar::Null) => Scalar::Null,
        (ValueKind::Bool, Scalar::I64(v)) => Scalar::Bool(v != 0),
        (ValueKind::I64, Scalar::I64(v)) => Scalar::I64(v),
        (ValueKind::U64, Scalar::I64(v)) if v >= 0 => Scalar::U64(v as u64),
        (ValueKind::U64, Scalar::Str(text)) => text
            .parse::<u64>()
            .map(Scalar::U64)
            .map_err(|_| StorageError::engine(format!("`{text}` is not an unsigned 64-bit integer")))?,
        (ValueKind::Str, Scalar::Str(v)) => Scalar::Str(v),
        (ValueKind::Bytes, Scalar::Bytes(v)) => Scalar::Bytes(v),
        (ValueKind::F64, Scalar::F64(v)) => Scalar::F64(v),
        (ValueKind::Timestamp, Scalar::I64(v)) => Scalar::Timestamp(v),
        (ValueKind::Date, Scalar::I64(v)) if i32::try_from(v).is_ok() => Scalar::Date(v as i32),
        (ValueKind::Uuid, Scalar::Bytes(v)) if v.len() == 16 => Scalar::Uuid(u128::from_be_bytes(v.try_into().expect("16 bytes"))),
        (ValueKind::Decimal, Scalar::Bytes(v)) if v.len() == 24 => {
            let arr: [u8; 24] = v.try_into().expect("24 bytes");
            linqr::Decimal::from_ordered_bytes(arr)
                .map(Scalar::Decimal)
                .ok_or_else(|| StorageError::engine("invalid 24-byte decimal blob"))?
        }
        (ValueKind::Enum(meta), Scalar::Str(name)) => match enum_value(meta, &name) {
            Some(value) => value,
            None => return Err(StorageError::engine(format!("`{name}` is not a variant of the stored enum"))),
        },
        (kind, raw) => return Err(StorageError::engine(format!("a stored {:?} is not a value of type {kind:?}", raw.kind()))),
    })
}

fn read_scalars(row: &rusqlite::Row<'_>, n: usize) -> rusqlite::Result<Vec<Scalar>> {
    (0..n)
        .map(|i| {
            Ok(match row.get::<_, SqlValue>(i)? {
                SqlValue::Null => Scalar::Null,
                SqlValue::Integer(v) => Scalar::I64(v),
                SqlValue::Text(t) => Scalar::Str(t),
                SqlValue::Blob(b) => Scalar::Bytes(b),
                SqlValue::Real(v) => Scalar::F64(Real(v)),
            })
        })
        .collect()
}

fn decode_row(raw: Vec<Scalar>, outputs: &[ValueType]) -> Result<Vec<Scalar>, StorageError> {
    raw.into_iter().zip(outputs).map(|(raw, ty)| decode(*ty, raw)).collect()
}

pub(crate) fn create_and_seed_table<T: Queryable>(
    conn: &Connection,
    table: &str,
    seed: &[T],
) -> Result<(), StorageError> {
    let schema = T::schema();
    // SQLite assigns a rowid to NULL in an INTEGER PRIMARY KEY, changing the input.
    if schema.key.is_some_and(|key| schema.col(key).nullable) {
        return Err(StorageError::unsupported(SqliteRefusal::NullableKey));
    }
    let n = schema.columns.len();
    // Embedded NULs and u64 > i64::MAX are rejected at the ingest boundary, so SQLite never silently truncates a C-string.
    let rows = seed
        .iter()
        .enumerate()
        .map(|(idx, row)| encode_row(row, idx))
        .collect::<Result<Vec<_>, _>>()?;

    let names: Vec<_> = schema.columns.iter().map(|c| quote_ident(&column_name(c))).collect();
    let cols: Vec<String> = schema
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let ty = match c.ty {
                ColType::U64 | ColType::I64 | ColType::Bool => "INTEGER",
                ColType::Text | ColType::Sym => "TEXT",
                ColType::Bytes | ColType::Uuid | ColType::Decimal => "BLOB",
                ColType::F64 => "REAL",
                ColType::Timestamp | ColType::Date => "INTEGER",
            };
            let constraint = if Some(FieldId(i as u16)) == schema.key {
                "PRIMARY KEY"
            } else if c.nullable {
                "NULL"
            } else {
                "NOT NULL"
            };
            format!("{} {ty} {constraint}", names[i])
        })
        .collect();

    let quoted = quote_ident(table);
    conn.execute_batch(&format!("CREATE TABLE {quoted} ({});", cols.join(", ")))
        .map_err(engine)?;

    let holes: Vec<String> = (1..=n).map(|i| format!("?{i}")).collect();
    let mut stmt = conn
        .prepare(&format!(
            "INSERT INTO {quoted} ({}) VALUES ({})",
            names.join(", "),
            holes.join(", ")
        ))
        .map_err(engine)?;
    for vals in rows {
        stmt.execute(rusqlite::params_from_iter(vals))
            .map_err(engine)?;
    }
    Ok(())
}

impl<T: Queryable> SqliteStore<T> {
    pub fn open_in_memory(seed: &[T]) -> Result<Self, StorageError> {
        let schema = T::schema();
        // The anchor keeps this database alive. A watch opens its own reader, so delivering a
        // row under backpressure never holds the ordinary query connection.
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_STORE: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_STORE.fetch_add(1, Ordering::Relaxed);
        let uri = format!("file:linqr_sqlite_{id}?mode=memory&cache=shared");
        let conn = open_connection(&uri)?;
        create_and_seed_table(&conn, &table_name(schema), seed)?;

        Ok(Self { conn: Mutex::new(conn), uri, _entity: PhantomData })
    }

    fn exec_scalar_rows(
        &self,
        artifact: &SqliteArtifact,
        params: &[Scalar],
        width: usize,
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let sql_params = validate_and_bind_params(&artifact.binds, params)?;
        let guard = self.conn.lock().unwrap();
        let mut stmt = guard.prepare(&artifact.sql).map_err(engine)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(sql_params), |row| read_scalars(row, width))
            .map_err(engine)?;
        rows.map(|r| decode_row(r.map_err(engine)?, &artifact.outputs)).collect()
    }

    /// Runs an all-columns artifact and decodes entity rows.
    pub fn exec_artifact_rows(&self, artifact: &SqliteArtifact, params: &[Scalar]) -> Result<Vec<T>, StorageError> {
        self.exec_artifact_out(artifact, params)
    }

    /// Runs an artifact whose SELECT list is `Out::WIDTH` values wide: the entity, one projected
    /// value, a tuple, or a `#[derive(Projection)]` struct.
    pub fn exec_artifact_out<Out: FromRow>(
        &self,
        artifact: &SqliteArtifact,
        params: &[Scalar],
    ) -> Result<Vec<Out>, StorageError> {
        let rows = self.exec_scalar_rows(artifact, params, Out::WIDTH)?;
        rows.into_iter()
            .map(|r| Out::try_from_row(&mut r.into_iter()).map_err(StorageError::engine))
            .collect()
    }

    pub fn exec_artifact_scalar_u64(&self, artifact: &SqliteArtifact, params: &[Scalar]) -> Result<u64, StorageError> {
        let sql_params = validate_and_bind_params(&artifact.binds, params)?;
        let guard = self.conn.lock().unwrap();
        let mut stmt = guard.prepare(&artifact.sql).map_err(engine)?;
        let count: i64 = stmt
            .query_row(rusqlite::params_from_iter(sql_params), |row| row.get(0))
            .map_err(engine)?;
        Ok(count as u64)
    }

    /// Runs an artifact and returns decoded scalar rows (for projected or grouped pipelines).
    pub fn exec_artifact_projected(
        &self,
        artifact: &SqliteArtifact,
        params: &[Scalar],
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        self.exec_scalar_rows(artifact, params, artifact.outputs.len())
    }

    /// Executes a whole-query aggregate artifact (`TerminalDemand::Aggregate`) and decodes its single scalar row.
    pub fn exec_artifact_aggregate(
        &self,
        artifact: &SqliteArtifact,
        params: &[Scalar],
    ) -> Result<Vec<Scalar>, StorageError> {
        let mut rows = self.exec_scalar_rows(artifact, params, artifact.outputs.len())?;
        rows.pop()
            .ok_or_else(|| StorageError::engine("aggregate query returned zero rows"))
    }
}

// ============================================================================
// Query sources: `AsyncSqliteDb` and the sealed `ScopedSqliteDb`
// ============================================================================

/// A queryable handle to one entity's table: `db.query(|p| ..).await?`.
pub struct AsyncSqliteDb<T: Queryable> {
    store: Arc<SqliteStore<T>>,
    exact_output_total: bool,
}
impl<T: Queryable> Clone for AsyncSqliteDb<T> {
    fn clone(&self) -> Self {
        Self { store: self.store.clone(), exact_output_total: self.exact_output_total }
    }
}

impl<T: Queryable> AsyncSqliteDb<T> {
    pub fn new(store: Arc<SqliteStore<T>>) -> Self {
        Self { store, exact_output_total: false }
    }

    /// A handle that can only see the rows matching `f`. The scope is held privately, kept apart
    /// from the caller's stages, and applied ahead of stage 0 when the plan is lowered.
    pub fn scoped<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(&self, f: F) -> ScopedSqliteDb<T> {
        ScopedSqliteDb {
            store: self.store.clone(),
            mandatory_scope: Plan::new().query(f),
            exact_output_total: self.exact_output_total,
        }
    }

    /// Seal a reusable filter plan ahead of all caller-supplied query stages.
    pub fn scoped_plan(&self, plan: &Plan<T>) -> Result<ScopedSqliteDb<T>, StorageError> {
        crate::emission::compile_scope(plan)?;
        Ok(ScopedSqliteDb {
            store: self.store.clone(),
            mandatory_scope: plan.clone(),
            exact_output_total: self.exact_output_total,
        })
    }

    /// Seal a typed [`linqr::Filter`] ahead of all caller-supplied query stages.
    pub fn scoped_filter(&self, filter: &linqr::Filter<T>) -> Result<ScopedSqliteDb<T>, StorageError> {
        self.scoped_plan(&filter.clone().into_plan())
    }
}

/// Row-scoped capability handle. `mandatory_scope` is private: a query built on this handle
/// cannot read, replace or widen it.
pub struct ScopedSqliteDb<T: Queryable> {
    store: Arc<SqliteStore<T>>,
    mandatory_scope: Plan<T>,
    exact_output_total: bool,
}
impl<T: Queryable> Clone for ScopedSqliteDb<T> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            mandatory_scope: self.mandatory_scope.clone(),
            exact_output_total: self.exact_output_total,
        }
    }
}

impl<T: Queryable> ScopedSqliteDb<T> {
    /// Insert a row only if it satisfies this handle's mandatory scope.
    pub fn insert_checked(&self, row: &T) -> Result<(), StorageError> {
        let fields = encode_row(row, 0)?;
        let predicate = crate::emission::compile_scope(&self.mandatory_scope)?;
        // Use the reference evaluator's checked arithmetic before SQLite applies its read predicate.
        if eval_unfused_items(None, &self.mandatory_scope, vec![row])?.is_empty() {
            return Err(StorageError::value(SqliteRefusal::ScopeViolation));
        }

        let schema = T::schema();
        let columns = schema.columns.iter().map(|c| quote_ident(&column_name(c))).collect::<Vec<_>>().join(", ");
        let (condition, mut bindings) = predicate.into_sql_and_values();
        let slots = (1..=fields.len())
            .map(|index| format!("?{}", bindings.len() + index))
            .collect::<Vec<_>>()
            .join(", ");
        bindings.extend(fields);
        let table = quote_ident(&table_name(schema));
        let sql = format!(
            "WITH _candidate ({columns}) AS (VALUES ({slots})) \
             INSERT INTO {table} ({columns}) SELECT {columns} FROM _candidate WHERE {condition}"
        );
        let conn = self.store.conn.lock().unwrap();
        let inserted = conn.execute(&sql, rusqlite::params_from_iter(bindings)).map_err(engine)?;
        if inserted == 0 {
            return Err(StorageError::value(SqliteRefusal::ScopeViolation));
        }
        Ok(())
    }
}

fn run_rows<T: Queryable, Out: FromRow>(
    store: &SqliteStore<T>,
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    demand: TerminalDemand,
) -> Result<Vec<Out>, StorageError> {
    let (tpl, params) = lower_to_physical(scope, plan, demand)?;
    let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
    store.exec_artifact_out(&art, &params)
}

fn run_scalar<T: Queryable>(
    store: &SqliteStore<T>,
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    demand: TerminalDemand,
) -> Result<u64, StorageError> {
    let (tpl, params) = lower_to_physical(scope, plan, demand)?;
    let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
    store.exec_artifact_scalar_u64(&art, &params)
}

fn run_cardinality<T: Queryable>(
    store: &SqliteStore<T>,
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    question: linqr::cardinality::Cardinality,
) -> Result<bool, StorageError> {
    let bound = question.bound();
    // SQLite's LIMIT takes a signed 64-bit integer.
    let (template, params) = if i64::try_from(bound).is_ok() {
        lower_bounded_count(scope, plan, bound)?
    } else {
        lower_to_physical(scope, plan, TerminalDemand::Count)?
    };
    if let Some(answer) = question.decisive(0) {
        return Ok(answer);
    }
    let (artifact, _) = compile_cached_sqlite(&template).map_err(StorageError::unsupported)?;
    let selected = store.exec_artifact_scalar_u64(&artifact, &params)?;
    Ok(question.finish(usize::try_from(selected).unwrap_or(usize::MAX)))
}

async fn run_sqlite_async<R: Send + 'static>(
    f: impl FnOnce() -> Result<R, StorageError> + Send + 'static,
) -> Result<R, StorageError> {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => runtime
            .spawn_blocking(f)
            .await
            .map_err(StorageError::engine)?,
        Err(_) => {
            let (sender, receiver) = tokio::sync::oneshot::channel();
            std::thread::Builder::new()
                .spawn(move || {
                    let _ = sender.send(f());
                })
                .map_err(StorageError::engine)?;
            receiver.await.map_err(StorageError::engine)?
        }
    }
}

macro_rules! sqlite_source {
    ($handle:ident, |$this:ident| $scope:expr) => {
        // Implemented for `&handle`, so `db.query(..)` borrows the handle instead of consuming it.
        impl<T: Queryable> LinqSource for &$handle<T> {
            type Entity = T;
        }
        impl<T: Queryable> Executor for &$handle<T> {
            type Error = StorageError;
            fn fetch<Out: FromRow>(&self, plan: &LogicalPlan<T>, fetch: Fetch) -> Result<Vec<Out>, StorageError> {
                let $this = *self;
                run_rows(&$this.store, $scope, plan, fetch.into())
            }
            fn count(&self, plan: &LogicalPlan<T>) -> Result<usize, StorageError> {
                let $this = *self;
                run_scalar(&$this.store, $scope, plan, TerminalDemand::Count).map(|n| n as usize)
            }
            fn exists(&self, plan: &LogicalPlan<T>) -> Result<bool, StorageError> {
                let $this = *self;
                run_scalar(&$this.store, $scope, plan, TerminalDemand::Exists).map(|n| n != 0)
            }
        }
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
                let store = Arc::clone(&$this.store);
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                let width = Out::WIDTH;
                let fut: BoxFuture<'a, Result<Vec<Vec<Scalar>>, StorageError>> = Box::pin(async move {
                    run_sqlite_async(move || {
                        let (tpl, params) = lower_to_physical(scope.as_ref(), &plan, fetch.into())?;
                        let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
                        store.exec_scalar_rows(&art, &params, width)
                    })
                    .await
                });
                TryMapFuture::new(fut, |rows| {
                    rows.into_iter()
                        .map(|r| Out::try_from_row(&mut r.into_iter()).map_err(StorageError::engine))
                        .collect()
                })
            }
        }
        impl<'a, T: Queryable> linqr::cardinality::CardinalitySource for &'a $handle<T> {
            type Decision = BoxFuture<'a, Result<bool, StorageError>>;

            fn run_cardinality(
                self,
                plan: LogicalPlan<T>,
                question: linqr::cardinality::Cardinality,
            ) -> Self::Decision {
                let $this = self;
                let store = Arc::clone(&$this.store);
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                Box::pin(async move {
                    run_sqlite_async(move || run_cardinality(&store, scope.as_ref(), &plan, question)).await
                })
            }
        }
        impl<'a, T: Queryable> Terminals for &'a $handle<T> {
            type Count = BoxFuture<'a, Result<usize, StorageError>>;
            type Exists = BoxFuture<'a, Result<bool, StorageError>>;
            fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
                let $this = self;
                let store = Arc::clone(&$this.store);
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                Box::pin(async move {
                    run_sqlite_async(move || {
                        run_scalar(&store, scope.as_ref(), &plan, TerminalDemand::Count).map(|n| n as usize)
                    })
                    .await
                })
            }
            fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
                let $this = self;
                let store = Arc::clone(&$this.store);
                let scope: Option<Plan<T>> = Option::<&Plan<T>>::cloned($scope);
                Box::pin(async move {
                    run_sqlite_async(move || {
                        run_scalar(&store, scope.as_ref(), &plan, TerminalDemand::Exists).map(|n| n != 0)
                    })
                    .await
                })
            }
        }
    };
}
sqlite_source!(AsyncSqliteDb, |db| None);
sqlite_source!(ScopedSqliteDb, |db| Some(&db.mandatory_scope));

#[cfg(test)]
mod decode_tests {
    use super::*;

    #[derive(Queryable, Debug)]
    struct Sensor {
        id: i64,
        tiny: i8,
        grade: char,
    }

    #[tokio::test]
    async fn out_of_range_stored_values_return_engine_error_instead_of_panicking() -> anyhow::Result<()> {
        let store = Arc::new(SqliteStore::open_in_memory(&[Sensor {
            id: 1,
            tiny: 10,
            grade: 'A',
        }])?);
        {
            let conn = store.conn.lock().unwrap();
            conn.execute("UPDATE sensors SET tiny = 300 WHERE id = 1", [])?;
        }
        let db = AsyncSqliteDb::new(Arc::clone(&store));
        let err = db.query(|s| s.id == 1).all().await.unwrap_err();
        assert!(matches!(err, StorageError::Engine(_)), "{err:?}");
        assert!(err.reason::<linqr::DecodeError>().is_some(), "{err:?}");

        let watch_err = db
            .query(|s| s.id == 1)
            .on_each(|_: Sensor| {})
            .run()
            .await
            .unwrap_err();
        assert!(matches!(watch_err, StorageError::Engine(_)), "{watch_err:?}");
        assert!(watch_err.reason::<linqr::DecodeError>().is_some(), "{watch_err:?}");

        {
            let conn = store.conn.lock().unwrap();
            conn.execute("UPDATE sensors SET tiny = 10, grade = 'AB' WHERE id = 1", [])?;
        }
        let char_err = db.select(|s| s.grade).all().await.unwrap_err();
        assert!(matches!(char_err, StorageError::Engine(_)), "{char_err:?}");
        assert!(char_err.reason::<linqr::DecodeError>().is_some(), "{char_err:?}");
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn sqlite_async_dispatch_uses_a_worker_without_tokio() -> anyhow::Result<()> {
    use std::future::Future;
    use std::task::{Context, Poll, Wake, Waker};
    use std::thread;
    use std::time::{Duration, Instant};

    struct WakeThread(thread::Thread);

    impl Wake for WakeThread {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    let caller = thread::current();
    let task = run_sqlite_async(|| Ok(thread::current().id()));
    let mut task = std::pin::pin!(task);
    let waker = Waker::from(Arc::new(WakeThread(caller.clone())));
    let mut context = Context::from_waker(&waker);
    let deadline = Instant::now() + Duration::from_secs(5);
    let worker = loop {
        match task.as_mut().poll(&mut context) {
            Poll::Ready(result) => break result?,
            Poll::Pending => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "SQLite worker did not complete");
                thread::park_timeout(remaining);
            }
        }
    };
    assert_ne!(worker, caller.id());
    Ok(())
}
