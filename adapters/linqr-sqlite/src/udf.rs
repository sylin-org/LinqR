use linqr_store::sql::sqlite_udf;
use linqr_store::{
    AggregateAcc, AggregateOp, ArithOp, EvalError, ExprId, Real, Scalar, StorageError,
};
use rusqlite::{
    Connection,
    functions::FunctionFlags,
    types::{Value as SqlValue, ValueRef},
};

pub(crate) const SQLITE_DIV_ZERO_MARKER: &str = "linqr.eval.div_zero";
pub(crate) const SQLITE_INEXACT_DIV_MARKER: &str = "linqr.eval.inexact_div";
pub(crate) const SQLITE_OVERFLOW_MARKER: &str = "linqr.eval.overflow";
pub(crate) const SQLITE_NON_FINITE_MARKER: &str = "linqr.eval.non_finite";

pub(crate) fn engine(e: rusqlite::Error) -> StorageError {
    // SQLite returns function errors through the statement diagnostic. Match
    // the entire payload. Names and SQL text in unrelated errors are opaque.
    if let rusqlite::Error::SqliteFailure(code, Some(message)) = &e
        && matches!(
            code.extended_code,
            rusqlite::ffi::SQLITE_ERROR | rusqlite::ffi::SQLITE_CONSTRAINT_FUNCTION
        )
    {
        match message.as_str() {
            SQLITE_DIV_ZERO_MARKER => return EvalError::DivisionByZero.into(),
            SQLITE_INEXACT_DIV_MARKER => return EvalError::InexactDivision.into(),
            SQLITE_OVERFLOW_MARKER | "integer overflow" => {
                return EvalError::ArithmeticOverflow.into();
            }
            SQLITE_NON_FINITE_MARKER => return EvalError::NonFiniteFloat.into(),
            _ => {}
        }
    }
    StorageError::engine(e)
}

fn eval_err_to_sqlite(err: EvalError) -> rusqlite::Error {
    match err {
        EvalError::DivisionByZero => {
            rusqlite::Error::UserFunctionError(SQLITE_DIV_ZERO_MARKER.into())
        }
        EvalError::InexactDivision => {
            rusqlite::Error::UserFunctionError(SQLITE_INEXACT_DIV_MARKER.into())
        }
        EvalError::ArithmeticOverflow => {
            rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into())
        }
        EvalError::NonFiniteFloat => {
            rusqlite::Error::UserFunctionError(SQLITE_NON_FINITE_MARKER.into())
        }
        other => rusqlite::Error::UserFunctionError(other.to_string().into()),
    }
}

// Values past SQLite's signed range use a fixed-width digit string. SQLite
// orders all integers first, then sorts these equal-width strings numerically.
// Decode at the next numeric operation as well as at the driver boundary.
pub(crate) fn wide_unsigned(bytes: &[u8]) -> rusqlite::Result<u64> {
    std::str::from_utf8(bytes)
        .ok()
        .filter(|text| text.len() == 20 && text.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|text| text.parse::<u64>().ok())
        .filter(|&n| n > i64::MAX as u64)
        .ok_or_else(|| rusqlite::Error::UserFunctionError("invalid unsigned total".into()))
}

fn decode_u64_arg(v: ValueRef<'_>) -> rusqlite::Result<Option<u64>> {
    let overflow = || rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into());
    match v {
        ValueRef::Null => Ok(None),
        ValueRef::Integer(n) => u64::try_from(n).map(Some).map_err(|_| overflow()),
        ValueRef::Text(bytes) => wide_unsigned(bytes).map(Some),
        other => Err(rusqlite::Error::UserFunctionError(
            format!("expected unsigned integer, got {other:?}").into(),
        )),
    }
}

fn encode_u64_value(value: u64) -> SqlValue {
    if let Ok(signed) = i64::try_from(value) {
        SqlValue::Integer(signed)
    } else {
        SqlValue::Text(format!("{value:020}"))
    }
}

fn decode_f64_arg(v: ValueRef<'_>) -> rusqlite::Result<Option<f64>> {
    match v {
        ValueRef::Null => Ok(None),
        ValueRef::Real(val) => {
            if !val.is_finite() {
                return Err(rusqlite::Error::UserFunctionError(
                    SQLITE_NON_FINITE_MARKER.into(),
                ));
            }
            Ok(Some(val))
        }
        ValueRef::Integer(n) => Ok(Some(n as f64)),
        other => Err(rusqlite::Error::UserFunctionError(
            format!("expected float, got {other:?}").into(),
        )),
    }
}

fn decode_decimal_arg(v: ValueRef<'_>) -> rusqlite::Result<Option<linqr::Decimal>> {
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

/// Accumulates signed 64-bit integers in `i128` across all rows so associative cancellations
/// like `[i64::MAX, 1, -1]` succeed, and range-checks `i64::try_from` in `value`/`finalize`.
struct CheckedSumI64;
impl rusqlite::functions::Aggregate<i128, i64> for CheckedSumI64 {
    fn init(&self, _: &mut rusqlite::functions::Context<'_>) -> rusqlite::Result<i128> {
        Ok(0)
    }

    fn step(
        &self,
        ctx: &mut rusqlite::functions::Context<'_>,
        acc: &mut i128,
    ) -> rusqlite::Result<()> {
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(()),
            ValueRef::Integer(n) => {
                *acc = acc.checked_add(i128::from(n)).ok_or_else(|| {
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
        acc: Option<i128>,
    ) -> rusqlite::Result<i64> {
        i64::try_from(acc.unwrap_or(0))
            .map_err(|_| rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into()))
    }
}
impl rusqlite::functions::WindowAggregate<i128, i64> for CheckedSumI64 {
    fn value(&self, acc: Option<&mut i128>) -> rusqlite::Result<i64> {
        i64::try_from(acc.map_or(0, |v| *v))
            .map_err(|_| rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into()))
    }

    fn inverse(
        &self,
        ctx: &mut rusqlite::functions::Context<'_>,
        acc: &mut i128,
    ) -> rusqlite::Result<()> {
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(()),
            ValueRef::Integer(n) => {
                *acc = acc.checked_sub(i128::from(n)).ok_or_else(|| {
                    rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into())
                })?;
                Ok(())
            }
            other => Err(rusqlite::Error::UserFunctionError(
                format!("expected integer in _linqr_sum_i64, got {other:?}").into(),
            )),
        }
    }
}

struct CheckedSumU64;
impl rusqlite::functions::Aggregate<u128, SqlValue> for CheckedSumU64 {
    fn init(&self, _: &mut rusqlite::functions::Context<'_>) -> rusqlite::Result<u128> {
        Ok(0)
    }

    fn step(
        &self,
        ctx: &mut rusqlite::functions::Context<'_>,
        acc: &mut u128,
    ) -> rusqlite::Result<()> {
        let Some(value) = decode_u64_arg(ctx.get_raw(0))? else {
            return Ok(());
        };
        *acc = acc
            .checked_add(u128::from(value))
            .ok_or_else(|| rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into()))?;
        Ok(())
    }

    fn finalize(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: Option<u128>,
    ) -> rusqlite::Result<SqlValue> {
        let total = u64::try_from(acc.unwrap_or(0))
            .map_err(|_| rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into()))?;
        Ok(encode_u64_value(total))
    }
}
impl rusqlite::functions::WindowAggregate<u128, SqlValue> for CheckedSumU64 {
    fn value(&self, acc: Option<&mut u128>) -> rusqlite::Result<SqlValue> {
        let total = u64::try_from(acc.map_or(0, |v| *v))
            .map_err(|_| rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into()))?;
        Ok(encode_u64_value(total))
    }

    fn inverse(
        &self,
        ctx: &mut rusqlite::functions::Context<'_>,
        acc: &mut u128,
    ) -> rusqlite::Result<()> {
        let Some(value) = decode_u64_arg(ctx.get_raw(0))? else {
            return Ok(());
        };
        *acc = acc
            .checked_sub(u128::from(value))
            .ok_or_else(|| rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into()))?;
        Ok(())
    }
}

struct CheckedSumF64;
impl rusqlite::functions::Aggregate<std::collections::VecDeque<Option<f64>>, f64>
    for CheckedSumF64
{
    fn init(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
    ) -> rusqlite::Result<std::collections::VecDeque<Option<f64>>> {
        Ok(std::collections::VecDeque::new())
    }

    fn step(
        &self,
        ctx: &mut rusqlite::functions::Context<'_>,
        acc: &mut std::collections::VecDeque<Option<f64>>,
    ) -> rusqlite::Result<()> {
        acc.push_back(decode_f64_arg(ctx.get_raw(0))?);
        Ok(())
    }

    fn finalize(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: Option<std::collections::VecDeque<Option<f64>>>,
    ) -> rusqlite::Result<f64> {
        let Some(items) = acc else {
            return Ok(0.0);
        };
        let mut total = 0.0f64;
        for x in items.into_iter().flatten() {
            total += x;
            if !total.is_finite() {
                return Err(rusqlite::Error::UserFunctionError(
                    SQLITE_OVERFLOW_MARKER.into(),
                ));
            }
        }
        Ok(total)
    }
}
impl rusqlite::functions::WindowAggregate<std::collections::VecDeque<Option<f64>>, f64>
    for CheckedSumF64
{
    fn value(
        &self,
        acc: Option<&mut std::collections::VecDeque<Option<f64>>>,
    ) -> rusqlite::Result<f64> {
        let Some(items) = acc else {
            return Ok(0.0);
        };
        let mut total = 0.0f64;
        for &x in items.iter().flatten() {
            total += x;
            if !total.is_finite() {
                return Err(rusqlite::Error::UserFunctionError(
                    SQLITE_OVERFLOW_MARKER.into(),
                ));
            }
        }
        Ok(total)
    }

    fn inverse(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: &mut std::collections::VecDeque<Option<f64>>,
    ) -> rusqlite::Result<()> {
        let _ = acc.pop_front();
        Ok(())
    }
}

struct CheckedSumDecimal;
impl rusqlite::functions::Aggregate<std::collections::VecDeque<Option<linqr::Decimal>>, SqlValue>
    for CheckedSumDecimal
{
    fn init(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
    ) -> rusqlite::Result<std::collections::VecDeque<Option<linqr::Decimal>>> {
        Ok(std::collections::VecDeque::new())
    }

    fn step(
        &self,
        ctx: &mut rusqlite::functions::Context<'_>,
        acc: &mut std::collections::VecDeque<Option<linqr::Decimal>>,
    ) -> rusqlite::Result<()> {
        acc.push_back(decode_decimal_arg(ctx.get_raw(0))?);
        Ok(())
    }

    fn finalize(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: Option<std::collections::VecDeque<Option<linqr::Decimal>>>,
    ) -> rusqlite::Result<SqlValue> {
        let mut total = linqr::Decimal::ZERO;
        if let Some(items) = acc {
            for d in items.into_iter().flatten() {
                total = total.checked_add(d).ok_or_else(|| {
                    rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into())
                })?;
            }
        }
        Ok(SqlValue::Blob(total.to_ordered_bytes().to_vec()))
    }
}
impl
    rusqlite::functions::WindowAggregate<
        std::collections::VecDeque<Option<linqr::Decimal>>,
        SqlValue,
    > for CheckedSumDecimal
{
    fn value(
        &self,
        acc: Option<&mut std::collections::VecDeque<Option<linqr::Decimal>>>,
    ) -> rusqlite::Result<SqlValue> {
        let mut total = linqr::Decimal::ZERO;
        if let Some(items) = acc {
            for &d in items.iter().flatten() {
                total = total.checked_add(d).ok_or_else(|| {
                    rusqlite::Error::UserFunctionError(SQLITE_OVERFLOW_MARKER.into())
                })?;
            }
        }
        Ok(SqlValue::Blob(total.to_ordered_bytes().to_vec()))
    }

    fn inverse(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: &mut std::collections::VecDeque<Option<linqr::Decimal>>,
    ) -> rusqlite::Result<()> {
        let _ = acc.pop_front();
        Ok(())
    }
}

fn finalize_avg_queue(
    items: Option<&std::collections::VecDeque<Scalar>>,
) -> rusqlite::Result<SqlValue> {
    let Some(items) = items else {
        return Ok(SqlValue::Null);
    };
    let mut acc = AggregateAcc::from_op(AggregateOp::Avg { expr: ExprId(0) });
    for s in items {
        acc.step_scalar(s.clone()).map_err(eval_err_to_sqlite)?;
    }
    match acc.finish() {
        Ok(Scalar::Null) => Ok(SqlValue::Null),
        Ok(Scalar::F64(v)) => Ok(SqlValue::Real(v.0)),
        Err(err) => Err(eval_err_to_sqlite(err)),
        other => unreachable!("unexpected avg output: {other:?}"),
    }
}

struct CheckedAvg;
impl rusqlite::functions::Aggregate<std::collections::VecDeque<Scalar>, SqlValue> for CheckedAvg {
    fn init(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
    ) -> rusqlite::Result<std::collections::VecDeque<Scalar>> {
        Ok(std::collections::VecDeque::new())
    }

    fn step(
        &self,
        ctx: &mut rusqlite::functions::Context<'_>,
        acc: &mut std::collections::VecDeque<Scalar>,
    ) -> rusqlite::Result<()> {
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
                ));
            }
        };
        acc.push_back(scalar);
        Ok(())
    }

    fn finalize(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: Option<std::collections::VecDeque<Scalar>>,
    ) -> rusqlite::Result<SqlValue> {
        finalize_avg_queue(acc.as_ref())
    }
}
impl rusqlite::functions::WindowAggregate<std::collections::VecDeque<Scalar>, SqlValue>
    for CheckedAvg
{
    fn value(
        &self,
        acc: Option<&mut std::collections::VecDeque<Scalar>>,
    ) -> rusqlite::Result<SqlValue> {
        finalize_avg_queue(acc.as_deref())
    }

    fn inverse(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: &mut std::collections::VecDeque<Scalar>,
    ) -> rusqlite::Result<()> {
        let _ = acc.pop_front();
        Ok(())
    }
}

struct CheckedAvgDecimal;
impl rusqlite::functions::Aggregate<std::collections::VecDeque<Scalar>, SqlValue>
    for CheckedAvgDecimal
{
    fn init(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
    ) -> rusqlite::Result<std::collections::VecDeque<Scalar>> {
        Ok(std::collections::VecDeque::new())
    }

    fn step(
        &self,
        ctx: &mut rusqlite::functions::Context<'_>,
        acc: &mut std::collections::VecDeque<Scalar>,
    ) -> rusqlite::Result<()> {
        let scalar = match decode_decimal_arg(ctx.get_raw(0))? {
            Some(d) => Scalar::Decimal(d),
            None => Scalar::Null,
        };
        acc.push_back(scalar);
        Ok(())
    }

    fn finalize(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: Option<std::collections::VecDeque<Scalar>>,
    ) -> rusqlite::Result<SqlValue> {
        finalize_avg_queue(acc.as_ref())
    }
}
impl rusqlite::functions::WindowAggregate<std::collections::VecDeque<Scalar>, SqlValue>
    for CheckedAvgDecimal
{
    fn value(
        &self,
        acc: Option<&mut std::collections::VecDeque<Scalar>>,
    ) -> rusqlite::Result<SqlValue> {
        finalize_avg_queue(acc.as_deref())
    }

    fn inverse(
        &self,
        _: &mut rusqlite::functions::Context<'_>,
        acc: &mut std::collections::VecDeque<Scalar>,
    ) -> rusqlite::Result<()> {
        let _ = acc.pop_front();
        Ok(())
    }
}

pub(crate) fn register_checked_functions(conn: &Connection) -> Result<(), StorageError> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;

    conn.create_scalar_function(sqlite_udf::F64, 1, flags, |ctx| match ctx.get_raw(0) {
        ValueRef::Null => Ok(SqlValue::Null),
        ValueRef::Integer(bits) => {
            let v = f64::from_bits(bits as u64);
            if !v.is_finite() {
                return Err(rusqlite::Error::UserFunctionError(
                    SQLITE_NON_FINITE_MARKER.into(),
                ));
            }
            Ok(SqlValue::Real(v))
        }
        other => Err(rusqlite::Error::UserFunctionError(
            format!(
                "expected integer bits in {}, got {other:?}",
                sqlite_udf::F64
            )
            .into(),
        )),
    })
    .map_err(engine)?;

    // Full-Unicode case folding matching Rust `str::to_lowercase` / `str::to_uppercase`.
    for (name, to_upper) in [(sqlite_udf::LOWER, false), (sqlite_udf::UPPER, true)] {
        conn.create_scalar_function(name, 1, flags, move |ctx| match ctx.get_raw(0) {
            ValueRef::Null => Ok(SqlValue::Null),
            ValueRef::Text(bytes) => {
                let text = std::str::from_utf8(bytes)
                    .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
                Ok(SqlValue::Text(if to_upper {
                    text.to_uppercase()
                } else {
                    text.to_lowercase()
                }))
            }
            other => Err(rusqlite::Error::UserFunctionError(
                format!("expected text in {name}, got {other:?}").into(),
            )),
        })
        .map_err(engine)?;
    }

    // Checked signed 64-bit arithmetic.
    let binop_i64 = |name: &'static str,
                     op: fn(i64, i64) -> Result<i64, &'static str>|
     -> Result<(), StorageError> {
        conn.create_scalar_function(name, 2, flags, move |ctx| {
            match (ctx.get_raw(0), ctx.get_raw(1)) {
                (ValueRef::Null, _) | (_, ValueRef::Null) => Ok(SqlValue::Null),
                (ValueRef::Integer(a), ValueRef::Integer(b)) => op(a, b)
                    .map(SqlValue::Integer)
                    .map_err(|marker| rusqlite::Error::UserFunctionError(marker.into())),
                (a, b) => Err(rusqlite::Error::UserFunctionError(
                    format!("unexpected operands in {name}: {a:?}, {b:?}").into(),
                )),
            }
        })
        .map_err(engine)
    };

    binop_i64(sqlite_udf::ADD, |a, b| {
        a.checked_add(b).ok_or(SQLITE_OVERFLOW_MARKER)
    })?;
    binop_i64(sqlite_udf::SUB, |a, b| {
        a.checked_sub(b).ok_or(SQLITE_OVERFLOW_MARKER)
    })?;
    binop_i64(sqlite_udf::MUL, |a, b| {
        a.checked_mul(b).ok_or(SQLITE_OVERFLOW_MARKER)
    })?;
    binop_i64(sqlite_udf::DIV, |a, b| {
        if b == 0 {
            return Err(SQLITE_DIV_ZERO_MARKER);
        }
        a.checked_div(b).ok_or(SQLITE_OVERFLOW_MARKER)
    })?;

    // Checked unsigned 64-bit arithmetic.
    let binop_u64 = |name: &'static str,
                     op: fn(u64, u64) -> Result<u64, &'static str>|
     -> Result<(), StorageError> {
        conn.create_scalar_function(name, 2, flags, move |ctx| {
            let (Some(a), Some(b)) = (
                decode_u64_arg(ctx.get_raw(0))?,
                decode_u64_arg(ctx.get_raw(1))?,
            ) else {
                return Ok(SqlValue::Null);
            };
            op(a, b)
                .map(encode_u64_value)
                .map_err(|marker| rusqlite::Error::UserFunctionError(marker.into()))
        })
        .map_err(engine)
    };

    binop_u64(sqlite_udf::UADD, |a, b| {
        a.checked_add(b).ok_or(SQLITE_OVERFLOW_MARKER)
    })?;
    binop_u64(sqlite_udf::USUB, |a, b| {
        a.checked_sub(b).ok_or(SQLITE_OVERFLOW_MARKER)
    })?;
    binop_u64(sqlite_udf::UMUL, |a, b| {
        a.checked_mul(b).ok_or(SQLITE_OVERFLOW_MARKER)
    })?;
    binop_u64(sqlite_udf::UDIV, |a, b| {
        if b == 0 {
            return Err(SQLITE_DIV_ZERO_MARKER);
        }
        a.checked_div(b).ok_or(SQLITE_OVERFLOW_MARKER)
    })?;

    // Checked 64-bit float arithmetic (refusing division by zero and non-finite outputs).
    let binop_f64 = |name: &'static str,
                     op: fn(f64, f64) -> Result<f64, &'static str>|
     -> Result<(), StorageError> {
        conn.create_scalar_function(name, 2, flags, move |ctx| {
            let (Some(a), Some(b)) = (
                decode_f64_arg(ctx.get_raw(0))?,
                decode_f64_arg(ctx.get_raw(1))?,
            ) else {
                return Ok(SqlValue::Null);
            };
            let res =
                op(a, b).map_err(|marker| rusqlite::Error::UserFunctionError(marker.into()))?;
            if !res.is_finite() {
                return Err(rusqlite::Error::UserFunctionError(
                    SQLITE_OVERFLOW_MARKER.into(),
                ));
            }
            Ok(SqlValue::Real(res))
        })
        .map_err(engine)
    };

    binop_f64(sqlite_udf::FADD, |a, b| Ok(a + b))?;
    binop_f64(sqlite_udf::FSUB, |a, b| Ok(a - b))?;
    binop_f64(sqlite_udf::FMUL, |a, b| Ok(a * b))?;
    binop_f64(sqlite_udf::FDIV, |a, b| {
        if b == 0.0 {
            return Err(SQLITE_DIV_ZERO_MARKER);
        }
        Ok(a / b)
    })?;

    // Checked exact Decimal arithmetic.
    for (name, op) in [
        (sqlite_udf::DEC_ADD, ArithOp::Add),
        (sqlite_udf::DEC_SUB, ArithOp::Sub),
        (sqlite_udf::DEC_MUL, ArithOp::Mul),
        (sqlite_udf::DEC_DIV, ArithOp::Div),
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
                .map_err(eval_err_to_sqlite)
        })
        .map_err(engine)?;
    }

    // Exact vector distance / inner product over packed little-endian f32 blobs.
    for (name, metric) in [
        (sqlite_udf::VEC_L2, linqr::VectorMetric::L2),
        (sqlite_udf::VEC_COSINE, linqr::VectorMetric::Cosine),
        (sqlite_udf::VEC_INNER, linqr::VectorMetric::InnerProduct),
    ] {
        conn.create_scalar_function(name, 2, flags, move |ctx| {
            let decode_vec = |raw: ValueRef<'_>| -> rusqlite::Result<Option<Vec<f32>>> {
                match raw {
                    ValueRef::Null => Ok(None),
                    ValueRef::Blob(bytes) if bytes.len().is_multiple_of(4) && !bytes.is_empty() => {
                        let mut out = Vec::with_capacity(bytes.len() / 4);
                        for chunk in bytes.as_chunks::<4>().0 {
                            let f = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                            if !f.is_finite() {
                                return Err(rusqlite::Error::UserFunctionError(
                                    SQLITE_NON_FINITE_MARKER.into(),
                                ));
                            }
                            out.push(f);
                        }
                        Ok(Some(out))
                    }
                    other => Err(rusqlite::Error::UserFunctionError(
                        format!("expected vector f32 blob, got {other:?}").into(),
                    )),
                }
            };
            let (Some(a), Some(b)) = (decode_vec(ctx.get_raw(0))?, decode_vec(ctx.get_raw(1))?)
            else {
                return Ok(SqlValue::Null);
            };
            linqr::value::vector_distance(metric, &a, &b)
                .map(SqlValue::Real)
                .map_err(eval_err_to_sqlite)
        })
        .map_err(engine)?;
    }

    conn.create_window_function(sqlite_udf::SUM_I64, 1, flags, CheckedSumI64)
        .map_err(engine)?;
    conn.create_window_function(sqlite_udf::SUM_U64, 1, flags, CheckedSumU64)
        .map_err(engine)?;
    conn.create_window_function(sqlite_udf::SUM_F64, 1, flags, CheckedSumF64)
        .map_err(engine)?;
    conn.create_window_function(sqlite_udf::SUM_DEC, 1, flags, CheckedSumDecimal)
        .map_err(engine)?;
    conn.create_window_function(sqlite_udf::AVG, 1, flags, CheckedAvg)
        .map_err(engine)?;
    conn.create_window_function(sqlite_udf::AVG_DEC, 1, flags, CheckedAvgDecimal)
        .map_err(engine)?;
    Ok(())
}
