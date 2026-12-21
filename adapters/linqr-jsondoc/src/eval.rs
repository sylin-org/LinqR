//! Independent JSON document pipeline interpreter for `linqr-jsondoc`.
//!
//! Executes a compiled [`DocPipeline`] directly over JSON document collections (`&[&[Value]]`),
//! supporting dotted paths, two-valued query matchers, `$expr`, exact 96-bit [`Decimal`]
//! arithmetic & ordering, `$lookup` joins and semi-joins, `$unwind`, `$setWindowFields`,
//! `$group` / `.distinct()`, `$reduce`, `$sort`, `$skip`, `$limit`, `$project`, and `$count`.

use crate::{bytes_hex, decimal_str, from_hex, to_hex, JsonDocRefusal, BYTES_KEY, DECIMAL_KEY};
use linqr::Decimal;
use linqr_store::doc::{
    escape_regex_prefix, escape_regex_suffix, DocPipeline, DocVal, INVALID_COLUMN_TAG,
    NON_FINITE_TAG, OVERFLOW_TAG, ZERO_DIVISOR_TAG,
};
use linqr_store::{ArithOp, EvalError, ParamId, Scalar, StorageError};
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

#[derive(Clone, Debug)]
enum JVal {
    Missing,
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(f64),
    Decimal(Decimal),
    /// Exact quotient of two Decimals for `$divide` inside `checked_i64_arith` and `$log10`.
    DecDiv {
        trunc_i128: i128,
        approx_f64: f64,
    },
    /// Decimal intermediate outside `linqr::Decimal`'s 96-bit / scale-28 domain.
    DecOverflow,
    Str(String),
    Bytes(Vec<u8>),
    Arr(Vec<JVal>),
    Obj(Vec<(String, JVal)>),
}

impl JVal {
    fn is_null_or_missing(&self) -> bool {
        matches!(self, JVal::Null | JVal::Missing)
    }

    fn as_obj(&self) -> Option<&[(String, JVal)]> {
        match self {
            JVal::Obj(entries) => Some(entries),
            _ => None,
        }
    }

    fn as_obj_mut(&mut self) -> Option<&mut Vec<(String, JVal)>> {
        match self {
            JVal::Obj(entries) => Some(entries),
            _ => None,
        }
    }

    fn get_field(&self, key: &str) -> Option<&JVal> {
        self.as_obj()?
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    fn set_field(&mut self, key: String, val: JVal) {
        if let Some(entries) = self.as_obj_mut() {
            if let Some((_, existing)) = entries.iter_mut().find(|(k, _)| *k == key) {
                *existing = val;
            } else {
                entries.push((key, val));
            }
        }
    }

    fn remove_field(&mut self, key: &str) {
        if let Some(entries) = self.as_obj_mut() {
            entries.retain(|(k, _)| k != key);
        }
    }

    fn bson_type(&self) -> &'static str {
        match self {
            JVal::Missing => "missing",
            JVal::Null => "null",
            JVal::Bool(_) => "bool",
            JVal::I64(_) | JVal::U64(_) => "long",
            JVal::F64(_) => "double",
            JVal::Decimal(_) | JVal::DecDiv { .. } | JVal::DecOverflow => "decimal",
            JVal::Str(_) => "string",
            JVal::Bytes(_) => "binData",
            JVal::Arr(_) => "array",
            JVal::Obj(_) => "object",
        }
    }

    fn as_i128(&self) -> Option<i128> {
        match self {
            JVal::I64(n) => Some(i128::from(*n)),
            JVal::U64(n) => Some(i128::from(*n)),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            JVal::I64(n) => Some(*n as f64),
            JVal::U64(n) => Some(*n as f64),
            JVal::F64(x) => Some(*x),
            JVal::Decimal(d) => Some(d.to_f64_lossy()),
            JVal::DecDiv { approx_f64, .. } => Some(*approx_f64),
            _ => None,
        }
    }

    fn as_decimal(&self) -> Option<Decimal> {
        match self {
            JVal::Decimal(d) => Some(*d),
            JVal::I64(n) => Some(Decimal::from_i64(*n)),
            JVal::U64(n) => Decimal::try_new(i128::from(*n), 0),
            _ => None,
        }
    }
}

fn from_json(v: &Value) -> Result<JVal, StorageError> {
    Ok(match v {
        Value::Null => JVal::Null,
        Value::Bool(b) => JVal::Bool(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                JVal::I64(i)
            } else if let Some(u) = n.as_u64() {
                JVal::U64(u)
            } else if let Some(f) = n.as_f64() {
                JVal::F64(f)
            } else {
                return Err(StorageError::engine("unrepresentable JSON number"));
            }
        }
        Value::String(s) => JVal::Str(s.clone()),
        Value::Array(items) => JVal::Arr(items.iter().map(from_json).collect::<Result<_, _>>()?),
        Value::Object(map) => {
            if let Some(hex) = bytes_hex(v) {
                JVal::Bytes(from_hex(hex)?)
            } else if let Some(dec) = decimal_str(v) {
                let d = Decimal::from_str(dec)
                    .map_err(|e| StorageError::engine(format!("invalid stored decimal `{dec}`: {e}")))?;
                JVal::Decimal(d)
            } else {
                let mut entries = Vec::with_capacity(map.len());
                for (k, val) in map {
                    entries.push((k.clone(), from_json(val)?));
                }
                JVal::Obj(entries)
            }
        }
    })
}

fn to_json(v: JVal) -> Result<Value, StorageError> {
    Ok(match v {
        JVal::Missing | JVal::Null => Value::Null,
        JVal::Bool(b) => Value::Bool(b),
        JVal::I64(n) => json!(n),
        JVal::U64(n) => json!(n),
        JVal::F64(x) => {
            if !x.is_finite() {
                return Err(StorageError::Eval(EvalError::NonFiniteFloat));
            }
            json!(x)
        }
        JVal::Decimal(d) => json!({ DECIMAL_KEY: d.to_string() }),
        JVal::DecDiv { .. } | JVal::DecOverflow => {
            return Err(StorageError::Eval(EvalError::ArithmeticOverflow));
        }
        JVal::Str(s) => Value::String(s),
        JVal::Bytes(b) => json!({ BYTES_KEY: to_hex(&b) }),
        JVal::Arr(items) => Value::Array(items.into_iter().map(to_json).collect::<Result<_, _>>()?),
        JVal::Obj(entries) => {
            let mut map = Map::with_capacity(entries.len());
            for (k, val) in entries {
                if !matches!(val, JVal::Missing) {
                    map.insert(k, to_json(val)?);
                }
            }
            Value::Object(map)
        }
    })
}

fn scalar_to_jval(s: &Scalar) -> Result<JVal, StorageError> {
    Ok(match s {
        Scalar::Null => JVal::Null,
        Scalar::Bool(b) => JVal::Bool(*b),
        Scalar::I64(n) => JVal::I64(*n),
        Scalar::U64(n) => JVal::U64(*n),
        Scalar::Str(s) => JVal::Str(s.clone()),
        Scalar::Sym(v) => JVal::Str(v.name().to_owned()),
        Scalar::Bytes(b) => JVal::Bytes(b.clone()),
        Scalar::F64(v) if !v.is_finite() => {
            return Err(StorageError::value(JsonDocRefusal::NonFiniteFloat));
        }
        Scalar::F64(v) => JVal::F64(v.0),
        Scalar::Timestamp(micros) => JVal::I64(*micros),
        Scalar::Date(days) => JVal::I64(i64::from(*days)),
        Scalar::Uuid(v) => JVal::Str(linqr::Uuid::from_u128(*v).to_string()),
        Scalar::Decimal(d) => JVal::Decimal(*d),
        Scalar::Vector(v) => {
            let mut elems = Vec::with_capacity(v.len());
            for &c in v.iter() {
                if !c.is_finite() {
                    return Err(StorageError::value(JsonDocRefusal::NonFiniteFloat));
                }
                elems.push(JVal::F64(f64::from(if c == 0.0 { 0.0 } else { c })));
            }
            JVal::Arr(elems)
        }
        Scalar::List(items) => {
            JVal::Arr(items.iter().map(scalar_to_jval).collect::<Result<_, _>>()?)
        }
        Scalar::Invalid(err) => return Err(StorageError::value(err.clone())),
    })
}

fn lookup_path<'a>(root: &'a JVal, path: &str) -> &'a JVal {
    if path.is_empty() {
        return root;
    }
    let mut cur = root;
    for seg in path.split('.') {
        match cur {
            JVal::Obj(_) => match cur.get_field(seg) {
                Some(next) => cur = next,
                None => return &JVal::Missing,
            },
            JVal::Arr(items) => {
                if let Ok(idx) = seg.parse::<usize>() {
                    match items.get(idx) {
                        Some(next) => cur = next,
                        None => return &JVal::Missing,
                    }
                } else {
                    return &JVal::Missing;
                }
            }
            _ => return &JVal::Missing,
        }
    }
    cur
}

/// Canonical hash/equality key wrapper matching [`jval_eq`].
struct JValKey(JVal);

impl PartialEq for JValKey {
    fn eq(&self, other: &Self) -> bool {
        jval_eq(&self.0, &other.0)
    }
}

impl Eq for JValKey {}

fn hash_jval<H: Hasher>(v: &JVal, state: &mut H) {
    match v {
        JVal::Missing | JVal::Null => 0u8.hash(state),
        JVal::Bool(b) => {
            1u8.hash(state);
            b.hash(state);
        }
        JVal::Str(s) => {
            2u8.hash(state);
            s.hash(state);
        }
        JVal::Bytes(b) => {
            3u8.hash(state);
            b.hash(state);
        }
        JVal::I64(n) => {
            4u8.hash(state);
            let f = *n as f64;
            (if f == 0.0 { 0.0f64 } else { f }).to_bits().hash(state);
        }
        JVal::U64(n) => {
            4u8.hash(state);
            let f = *n as f64;
            (if f == 0.0 { 0.0f64 } else { f }).to_bits().hash(state);
        }
        JVal::F64(x) => {
            4u8.hash(state);
            let f = if *x == 0.0 {
                0.0f64
            } else if x.is_nan() {
                f64::NAN
            } else {
                *x
            };
            f.to_bits().hash(state);
        }
        JVal::Decimal(d) => {
            4u8.hash(state);
            let f = d.to_string().parse::<f64>().unwrap_or(0.0);
            let f = if f == 0.0 { 0.0f64 } else { f };
            f.to_bits().hash(state);
        }
        JVal::Arr(items) => {
            5u8.hash(state);
            items.len().hash(state);
            for item in items {
                hash_jval(item, state);
            }
        }
        JVal::Obj(entries) => {
            6u8.hash(state);
            entries.len().hash(state);
            for (k, val) in entries {
                k.hash(state);
                hash_jval(val, state);
            }
        }
        JVal::DecDiv { trunc_i128, .. } => {
            7u8.hash(state);
            trunc_i128.hash(state);
        }
        JVal::DecOverflow => 8u8.hash(state),
    }
}

impl Hash for JValKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        hash_jval(&self.0, state);
    }
}

fn jval_eq(a: &JVal, b: &JVal) -> bool {
    match (a, b) {
        (JVal::Missing | JVal::Null, JVal::Missing | JVal::Null) => true,
        (JVal::Bool(x), JVal::Bool(y)) => x == y,
        (JVal::Str(x), JVal::Str(y)) => x == y,
        (JVal::Bytes(x), JVal::Bytes(y)) => x == y,
        (JVal::Decimal(x), JVal::Decimal(y)) => x == y,
        (JVal::Decimal(x), y) | (y, JVal::Decimal(x)) if y.as_i128().is_some() => {
            Decimal::try_new(y.as_i128().unwrap(), 0).is_some_and(|yd| *x == yd)
        }
        (x, y) if x.as_i128().is_some() && y.as_i128().is_some() => x.as_i128() == y.as_i128(),
        (JVal::F64(x), JVal::F64(y)) => x == y,
        (x, y)
            if matches!(x, JVal::F64(_) | JVal::I64(_) | JVal::U64(_))
                && matches!(y, JVal::F64(_) | JVal::I64(_) | JVal::U64(_)) =>
        {
            x.as_f64() == y.as_f64()
        }
        (JVal::Arr(xs), JVal::Arr(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| jval_eq(x, y))
        }
        (JVal::Obj(xs), JVal::Obj(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys)
                    .all(|((kx, vx), (ky, vy))| kx == ky && jval_eq(vx, vy))
        }
        _ => false,
    }
}

fn num_cmp(a: &JVal, b: &JVal) -> Option<Ordering> {
    match (a, b) {
        (JVal::DecOverflow, _) | (_, JVal::DecOverflow) => None,
        (JVal::Decimal(x), JVal::Decimal(y)) => Some(x.cmp(y)),
        (JVal::Decimal(x), y) if y.as_i128().is_some() => {
            let yd = Decimal::try_new(y.as_i128().unwrap(), 0)?;
            Some(x.cmp(&yd))
        }
        (x, JVal::Decimal(y)) if x.as_i128().is_some() => {
            let xd = Decimal::try_new(x.as_i128().unwrap(), 0)?;
            Some(xd.cmp(y))
        }
        (x, y) if x.as_i128().is_some() && y.as_i128().is_some() => {
            Some(x.as_i128().unwrap().cmp(&y.as_i128().unwrap()))
        }
        (x, y) => x.as_f64()?.partial_cmp(&y.as_f64()?),
    }
}

/// Ordered comparison for non-null values. Returns `None` for NaN / `DecOverflow` / cross-type.
fn value_cmp(a: &JVal, b: &JVal) -> Option<Ordering> {
    match (a, b) {
        (JVal::DecOverflow, _) | (_, JVal::DecOverflow) => None,
        (
            JVal::I64(_) | JVal::U64(_) | JVal::F64(_) | JVal::Decimal(_),
            JVal::I64(_) | JVal::U64(_) | JVal::F64(_) | JVal::Decimal(_),
        ) => num_cmp(a, b),
        (JVal::Str(x), JVal::Str(y)) => Some(x.cmp(y)),
        (JVal::Bool(x), JVal::Bool(y)) => Some(x.cmp(y)),
        (JVal::Bytes(x), JVal::Bytes(y)) => Some(x.cmp(y)),
        (JVal::Arr(xs), JVal::Arr(ys)) => {
            for (x, y) in xs.iter().zip(ys) {
                let o = sort_cmp(x, y);
                if o != Ordering::Equal {
                    return Some(o);
                }
            }
            Some(xs.len().cmp(&ys.len()))
        }
        (JVal::Obj(xs), JVal::Obj(ys)) => {
            for ((kx, vx), (ky, vy)) in xs.iter().zip(ys) {
                let ko = kx.cmp(ky);
                if ko != Ordering::Equal {
                    return Some(ko);
                }
                let vo = sort_cmp(vx, vy);
                if vo != Ordering::Equal {
                    return Some(vo);
                }
            }
            Some(xs.len().cmp(&ys.len()))
        }
        _ => None,
    }
}

/// Total comparison for `$sort` and `$expr` ordering: Missing/Null < non-null.
fn expr_cmp(a: &JVal, b: &JVal) -> Option<Ordering> {
    if matches!(a, JVal::DecOverflow) || matches!(b, JVal::DecOverflow) {
        return None;
    }
    if matches!(a, JVal::F64(x) if x.is_nan()) || matches!(b, JVal::F64(y) if y.is_nan()) {
        return None;
    }
    match (a.is_null_or_missing(), b.is_null_or_missing()) {
        (true, true) => Some(Ordering::Equal),
        (true, false) => Some(Ordering::Less),
        (false, true) => Some(Ordering::Greater),
        (false, false) => value_cmp(a, b),
    }
}

fn sort_cmp(a: &JVal, b: &JVal) -> Ordering {
    expr_cmp(a, b).unwrap_or(Ordering::Equal)
}

struct Env<'a> {
    params: &'a [JVal],
    raw_params: &'a [Scalar],
    relations: &'a [Vec<JVal>],
    vars: Vec<(String, JVal)>,
}

impl<'a> Env<'a> {
    fn lookup_var(&self, name: &str) -> Option<&JVal> {
        self.vars
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
    }

    fn param(&self, id: ParamId) -> Result<&JVal, StorageError> {
        self.params
            .get(id.0 as usize)
            .ok_or_else(|| StorageError::value(format!("missing parameter {}", id.0)))
    }

    fn regex_str(&self, id: ParamId, kind: &str) -> Result<&str, StorageError> {
        match self.raw_params.get(id.0 as usize) {
            Some(Scalar::Str(s)) => Ok(s.as_str()),
            _ => Err(StorageError::value(format!("a {kind} parameter must be a string"))),
        }
    }
}

fn eval_literal(val: &DocVal, env: &Env<'_>) -> Result<JVal, StorageError> {
    Ok(match val {
        DocVal::Null => JVal::Null,
        DocVal::Bool(b) => JVal::Bool(*b),
        DocVal::I32(n) => JVal::I64(i64::from(*n)),
        DocVal::I64(n) => JVal::I64(*n),
        DocVal::F64(x) => JVal::F64(*x),
        DocVal::Str(s) => JVal::Str(s.clone()),
        DocVal::Param(p) => env.param(*p)?.clone(),
        DocVal::PrefixRegex(p) => JVal::Str(escape_regex_prefix(env.regex_str(*p, "prefix")?)),
        DocVal::SuffixRegex(p) => JVal::Str(escape_regex_suffix(env.regex_str(*p, "suffix")?)),
        DocVal::Relation(slot) => JVal::I64(i64::from(slot.0)),
        DocVal::Arr(items) => {
            JVal::Arr(items.iter().map(|i| eval_literal(i, env)).collect::<Result<_, _>>()?)
        }
        DocVal::Doc(pairs) => {
            let mut entries = Vec::with_capacity(pairs.len());
            for (k, v) in pairs {
                entries.push((k.as_ref().to_owned(), eval_literal(v, env)?));
            }
            JVal::Obj(entries)
        }
    })
}

fn eval_agg(expr: &DocVal, doc: &JVal, env: &mut Env<'_>) -> Result<JVal, StorageError> {
    match expr {
        DocVal::Null => Ok(JVal::Null),
        DocVal::Bool(b) => Ok(JVal::Bool(*b)),
        DocVal::I32(n) => Ok(JVal::I64(i64::from(*n))),
        DocVal::I64(n) => Ok(JVal::I64(*n)),
        DocVal::F64(x) => Ok(JVal::F64(*x)),
        DocVal::Param(p) => Ok(env.param(*p)?.clone()),
        DocVal::PrefixRegex(p) => Ok(JVal::Str(escape_regex_prefix(env.regex_str(*p, "prefix")?))),
        DocVal::SuffixRegex(p) => Ok(JVal::Str(escape_regex_suffix(env.regex_str(*p, "suffix")?))),
        DocVal::Relation(slot) => Ok(JVal::I64(i64::from(slot.0))),
        DocVal::Str(s) => {
            if let Some(var_path) = s.strip_prefix("$$") {
                if matches!(var_path, "KEEP" | "PRUNE") { return Ok(JVal::Str(s.clone())); }
                if var_path == "ROOT" {
                    return Ok(doc.clone());
                }
                let (var_name, rest) = match var_path.split_once('.') {
                    Some((v, r)) => (v, Some(r)),
                    None => (var_path, None),
                };
                let Some(val) = env.lookup_var(var_name) else {
                    return Ok(JVal::Missing);
                };
                Ok(match rest {
                    Some(sub) => lookup_path(val, sub).clone(),
                    None => val.clone(),
                })
            } else if let Some(field_path) = s.strip_prefix('$') {
                Ok(lookup_path(doc, field_path).clone())
            } else {
                Ok(JVal::Str(s.clone()))
            }
        }
        DocVal::Arr(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(eval_agg(item, doc, env)?);
            }
            Ok(JVal::Arr(out))
        }
        DocVal::Doc(pairs) => {
            if pairs.len() == 1 && pairs[0].0.starts_with('$') {
                eval_agg_op(&pairs[0].0, &pairs[0].1, doc, env)
            } else {
                let mut entries = Vec::with_capacity(pairs.len());
                for (k, v) in pairs {
                    entries.push((k.as_ref().to_owned(), eval_agg(v, doc, env)?));
                }
                Ok(JVal::Obj(entries))
            }
        }
    }
}

fn truthy(v: &JVal) -> bool {
    match v {
        JVal::Missing | JVal::Null | JVal::Bool(false) => false,
        JVal::I64(0) | JVal::U64(0) => false,
        JVal::F64(x) if *x == 0.0 || x.is_nan() => false,
        JVal::Decimal(d) if d.is_zero() => false,
        _ => true,
    }
}

fn as_arr(v: &DocVal) -> Result<&[DocVal], StorageError> {
    match v {
        DocVal::Arr(items) => Ok(items),
        other => Err(StorageError::engine(format!("expected array operand, got {other:?}"))),
    }
}

fn as_doc(v: &DocVal) -> Result<&[(Cow<'static, str>, DocVal)], StorageError> {
    match v {
        DocVal::Doc(pairs) => Ok(pairs),
        other => Err(StorageError::engine(format!("expected document operand, got {other:?}"))),
    }
}

fn doc_get<'a>(
    pairs: &'a [(Cow<'static, str>, DocVal)],
    key: &str,
) -> Result<&'a DocVal, StorageError> {
    pairs
        .iter()
        .find(|(k, _)| k.as_ref() == key)
        .map(|(_, v)| v)
        .ok_or_else(|| StorageError::engine(format!("missing required key `{key}`")))
}

fn eval_agg_op(
    op: &str,
    arg: &DocVal,
    doc: &JVal,
    env: &mut Env<'_>,
) -> Result<JVal, StorageError> {
    match op {
        "$exactDecimalDiv" | "$exactDecimalMul" => {
            let items = as_arr(arg)?;
            if items.len() != 2 {
                return Err(StorageError::engine(format!("{op} expects 2 operands")));
            }
            let left = eval_agg(&items[0], doc, env)?;
            let right = eval_agg(&items[1], doc, env)?;
            if left.is_null_or_missing() || right.is_null_or_missing() {
                return Ok(JVal::Null);
            }
            let (Some(left), Some(right)) = (left.as_decimal(), right.as_decimal()) else {
                return Err(StorageError::engine("invalid operands for exact decimal arithmetic"));
            };
            let arith = if op == "$exactDecimalDiv" {
                ArithOp::Div
            } else {
                ArithOp::Mul
            };
            Ok(JVal::Decimal(arith.checked_decimal(left, right)?))
        }
        "$vecL2" | "$vecCosine" | "$vecInner" => {
            let items = as_arr(arg)?;
            if items.len() != 2 {
                return Err(StorageError::engine(format!("{op} expects 2 operands")));
            }
            let left = eval_agg(&items[0], doc, env)?;
            let right = eval_agg(&items[1], doc, env)?;
            if left.is_null_or_missing() || right.is_null_or_missing() {
                return Ok(JVal::Null);
            }
            let extract_vec = |v: &JVal| -> Result<Vec<f32>, StorageError> {
                let JVal::Arr(elems) = v else {
                    return Err(StorageError::engine(format!(
                        "invalid operand for {op}: expected vector array"
                    )));
                };
                let mut out = Vec::with_capacity(elems.len());
                for elem in elems {
                    let f = match elem {
                        JVal::F64(x) => *x as f32,
                        JVal::I64(x) => *x as f32,
                        JVal::U64(x) => *x as f32,
                        _ => {
                            return Err(StorageError::engine(
                                "vector coordinate must be numeric",
                            ));
                        }
                    };
                    if !f.is_finite() {
                        return Err(EvalError::NonFiniteFloat.into());
                    }
                    out.push(f);
                }
                Ok(out)
            };
            let a = extract_vec(&left)?;
            let b = extract_vec(&right)?;
            let metric = match op {
                "$vecL2" => linqr::VectorMetric::L2,
                "$vecCosine" => linqr::VectorMetric::Cosine,
                _ => linqr::VectorMetric::InnerProduct,
            };
            let dist = linqr::value::vector_distance(metric, &a, &b)?;
            Ok(JVal::F64(dist))
        }
        "$literal" => eval_literal(arg, env),
        "$not" => {
            let items = as_arr(arg)?;
            let v = eval_agg(&items[0], doc, env)?;
            Ok(JVal::Bool(!truthy(&v)))
        }
        "$and" => {
            for item in as_arr(arg)? {
                if !truthy(&eval_agg(item, doc, env)?) {
                    return Ok(JVal::Bool(false));
                }
            }
            Ok(JVal::Bool(true))
        }
        "$or" => {
            for item in as_arr(arg)? {
                if truthy(&eval_agg(item, doc, env)?) {
                    return Ok(JVal::Bool(true));
                }
            }
            Ok(JVal::Bool(false))
        }
        "$eq" | "$ne" | "$lt" | "$lte" | "$gt" | "$gte" => {
            let items = as_arr(arg)?;
            let l = eval_agg(&items[0], doc, env)?;
            let r = eval_agg(&items[1], doc, env)?;
            let res = match op {
                "$eq" => jval_eq(&l, &r),
                "$ne" => !jval_eq(&l, &r),
                "$lt" => expr_cmp(&l, &r) == Some(Ordering::Less),
                "$lte" => matches!(expr_cmp(&l, &r), Some(Ordering::Less | Ordering::Equal)),
                "$gt" => expr_cmp(&l, &r) == Some(Ordering::Greater),
                "$gte" => matches!(expr_cmp(&l, &r), Some(Ordering::Greater | Ordering::Equal)),
                _ => unreachable!(),
            };
            Ok(JVal::Bool(res))
        }
        "$cond" => {
            let items = as_arr(arg)?;
            if truthy(&eval_agg(&items[0], doc, env)?) {
                eval_agg(&items[1], doc, env)
            } else {
                eval_agg(&items[2], doc, env)
            }
        }
        "$switch" => {
            let pairs = as_doc(arg)?;
            let branches = as_arr(doc_get(pairs, "branches")?)?;
            for br in branches {
                let bp = as_doc(br)?;
                if truthy(&eval_agg(doc_get(bp, "case")?, doc, env)?) {
                    return eval_agg(doc_get(bp, "then")?, doc, env);
                }
            }
            eval_agg(doc_get(pairs, "default")?, doc, env)
        }
        "$let" => {
            let pairs = as_doc(arg)?;
            let vars_doc = as_doc(doc_get(pairs, "vars")?)?;
            let mut bound = Vec::with_capacity(vars_doc.len());
            for (k, v) in vars_doc {
                bound.push((k.as_ref().to_owned(), eval_agg(v, doc, env)?));
            }
            let prev_len = env.vars.len();
            env.vars.extend(bound);
            let res = eval_agg(doc_get(pairs, "in")?, doc, env);
            env.vars.truncate(prev_len);
            res
        }
        "$ifNull" => {
            let items = as_arr(arg)?;
            let v = eval_agg(&items[0], doc, env)?;
            if v.is_null_or_missing() {
                eval_agg(&items[1], doc, env)
            } else {
                Ok(v)
            }
        }
        "$add" | "$subtract" | "$multiply" | "$divide" | "$mod" => {
            let items = as_arr(arg)?;
            let l = eval_agg(&items[0], doc, env)?;
            let r = eval_agg(&items[1], doc, env)?;
            eval_arith(op, l, r)
        }
        "$abs" => {
            let v = eval_agg(arg, doc, env)?;
            Ok(match v {
                JVal::Null | JVal::Missing => JVal::Null,
                JVal::Decimal(d) => {
                    if d.is_negative() {
                        JVal::Decimal(-d)
                    } else {
                        JVal::Decimal(d)
                    }
                }
                JVal::I64(n) => JVal::I64(n.checked_abs().ok_or(EvalError::ArithmeticOverflow)?),
                JVal::U64(n) => JVal::U64(n),
                JVal::F64(x) => JVal::F64(x.abs()),
                JVal::DecOverflow => JVal::DecOverflow,
                other => return Err(StorageError::engine(format!("cannot $abs {other:?}"))),
            })
        }
        "$trunc" => {
            let (v, place) = match arg {
                DocVal::Arr(items) => {
                    let v = eval_agg(&items[0], doc, env)?;
                    let place = eval_agg(&items[1], doc, env)?
                        .as_i128()
                        .ok_or_else(|| StorageError::engine("$trunc place must be an integer"))?;
                    (v, place)
                }
                single => (eval_agg(single, doc, env)?, 0),
            };
            match v {
                JVal::Null | JVal::Missing => Ok(JVal::Null),
                JVal::Decimal(d) => {
                    if place >= i128::from(d.scale()) {
                        Ok(JVal::Decimal(d))
                    } else if place >= 0 {
                        let drop = d.scale() - (place as u8);
                        let factor = 10i128.pow(u32::from(drop));
                        let q = d.mantissa() / factor;
                        Ok(JVal::Decimal(
                            Decimal::try_new(q, place as u8).ok_or(EvalError::ArithmeticOverflow)?,
                        ))
                    } else {
                        Ok(JVal::Decimal(Decimal::ZERO))
                    }
                }
                JVal::DecDiv { trunc_i128, approx_f64 } => {
                    if place == 0 {
                        Ok(Decimal::try_new(trunc_i128, 0)
                            .map_or(JVal::DecOverflow, JVal::Decimal))
                    } else {
                        let factor = 10f64.powi(place as i32);
                        Ok(JVal::F64((approx_f64 * factor).trunc() / factor))
                    }
                }
                JVal::F64(x) => {
                    let factor = 10f64.powi(place as i32);
                    Ok(JVal::F64((x * factor).trunc() / factor))
                }
                JVal::I64(n) => Ok(JVal::I64(n)),
                JVal::U64(n) => Ok(JVal::U64(n)),
                JVal::DecOverflow => Ok(JVal::DecOverflow),
                other => Err(StorageError::engine(format!("cannot $trunc {other:?}"))),
            }
        }
        "$floor" => {
            let v = eval_agg(arg, doc, env)?;
            match v.as_f64() {
                Some(x) => Ok(JVal::F64(x.floor())),
                None => Ok(JVal::Null),
            }
        }
        "$log10" => {
            let v = eval_agg(arg, doc, env)?;
            match v.as_f64() {
                Some(x) if x > 0.0 => Ok(JVal::F64(x.log10())),
                _ => Ok(JVal::F64(f64::NAN)),
            }
        }
        "$min" | "$max" => {
            let items = as_arr(arg)?;
            let is_max = op == "$max";
            let mut best: Option<JVal> = None;
            for item in items {
                let v = eval_agg(item, doc, env)?;
                if !v.is_null_or_missing() {
                    let replace = match &best {
                        None => true,
                        Some(b) => match expr_cmp(&v, b) {
                            Some(Ordering::Greater) => is_max,
                            Some(Ordering::Less) => !is_max,
                            _ => false,
                        },
                    };
                    if replace {
                        best = Some(v);
                    }
                }
            }
            Ok(best.unwrap_or(JVal::Null))
        }
        "$toLong" => {
            let v = eval_agg(arg, doc, env)?;
            to_long_val(v)
        }
        "$toInt" => {
            let v = eval_agg(arg, doc, env)?;
            Ok(match v {
                JVal::Null | JVal::Missing => JVal::Null,
                JVal::I64(n) => JVal::I64(i64::from(n as i32)),
                JVal::U64(n) => JVal::I64(i64::from(n as i32)),
                JVal::F64(x) if x.is_finite() => JVal::I64(i64::from(x as i32)),
                JVal::Decimal(d) => {
                    let int_part = d.mantissa() / 10i128.pow(u32::from(d.scale()));
                    JVal::I64(i64::from(int_part as i32))
                }
                other => return Err(StorageError::engine(format!("cannot $toInt {other:?}"))),
            })
        }
        "$toDouble" => {
            let v = eval_agg(arg, doc, env)?;
            Ok(match v {
                JVal::Null | JVal::Missing => JVal::Null,
                other => {
                    let f = other
                        .as_f64()
                        .ok_or_else(|| StorageError::engine(format!("cannot $toDouble {other:?}")))?;
                    JVal::F64(f)
                }
            })
        }
        "$toDecimal" => {
            let v = eval_agg(arg, doc, env)?;
            Ok(match v {
                JVal::Null | JVal::Missing => JVal::Null,
                JVal::Decimal(d) => JVal::Decimal(d),
                JVal::I64(n) => JVal::Decimal(Decimal::from_i64(n)),
                JVal::U64(n) => JVal::Decimal(
                    Decimal::try_new(i128::from(n), 0).ok_or(EvalError::ArithmeticOverflow)?,
                ),
                JVal::Str(s) => JVal::Decimal(
                    Decimal::from_str(&s)
                        .map_err(|e| StorageError::engine(format!("invalid $toDecimal `{s}`: {e}")))?,
                ),
                JVal::F64(x) if x.is_finite() => JVal::Decimal(
                    Decimal::from_str(&x.to_string()).map_err(|_| EvalError::ArithmeticOverflow)?,
                ),
                other => return Err(StorageError::engine(format!("cannot $toDecimal {other:?}"))),
            })
        }
        "$toString" => {
            let v = eval_agg(arg, doc, env)?;
            Ok(match v {
                JVal::Null | JVal::Missing => JVal::Null,
                JVal::Str(s) => JVal::Str(s),
                JVal::I64(n) => JVal::Str(n.to_string()),
                JVal::U64(n) => JVal::Str(n.to_string()),
                JVal::Decimal(d) => JVal::Str(d.to_string()),
                JVal::Bool(b) => JVal::Str(b.to_string()),
                JVal::F64(x) => JVal::Str(x.to_string()),
                other => return Err(StorageError::engine(format!("cannot $toString {other:?}"))),
            })
        }
        "$convert" => {
            let pairs = as_doc(arg)?;
            let input = eval_agg(doc_get(pairs, "input")?, doc, env)?;
            let to = eval_agg(doc_get(pairs, "to")?, doc, env)?;
            let JVal::Str(target) = to else {
                return Err(StorageError::engine("$convert `to` must be a string"));
            };
            if input.is_null_or_missing() {
                return Ok(JVal::Null);
            }
            let converted = match target.as_str() {
                "long" => try_convert_long(&input),
                other => {
                    return Err(StorageError::engine(format!(
                        "unsupported $convert target `{other}`"
                    )));
                }
            };
            match converted {
                Some(n) => Ok(JVal::I64(n)),
                None => eval_agg(doc_get(pairs, "onError")?, doc, env),
            }
        }
        "$type" => {
            let v = eval_agg(arg, doc, env)?;
            Ok(JVal::Str(v.bson_type().to_owned()))
        }
        "$concat" => {
            let mut out = String::new();
            for item in as_arr(arg)? {
                match eval_agg(item, doc, env)? {
                    JVal::Null | JVal::Missing => return Ok(JVal::Null),
                    JVal::Str(s) => out.push_str(&s),
                    other => {
                        return Err(StorageError::engine(format!(
                            "$concat expects strings, got {other:?}"
                        )));
                    }
                }
            }
            Ok(JVal::Str(out))
        }
        "$trim" => {
            let pairs = as_doc(arg)?;
            let input = eval_agg(doc_get(pairs, "input")?, doc, env)?;
            let chars = match pairs.iter().find(|(k, _)| k == "chars") {
                Some((_, c)) => match eval_agg(c, doc, env)? {
                    JVal::Str(s) => s,
                    _ => " ".to_owned(),
                },
                None => " ".to_owned(),
            };
            Ok(match input {
                JVal::Str(s) => {
                    let trimmed = s.trim_matches(|ch| chars.contains(ch));
                    JVal::Str(trimmed.to_owned())
                }
                _ => JVal::Null,
            })
        }
        "$toLower" => match eval_agg(arg, doc, env)? {
            JVal::Null | JVal::Missing => Ok(JVal::Null),
            JVal::Str(s) => Ok(JVal::Str(s.to_lowercase())),
            other => Err(StorageError::engine(format!("cannot $toLower {other:?}"))),
        },
        "$toUpper" => match eval_agg(arg, doc, env)? {
            JVal::Null | JVal::Missing => Ok(JVal::Null),
            JVal::Str(s) => Ok(JVal::Str(s.to_uppercase())),
            other => Err(StorageError::engine(format!("cannot $toUpper {other:?}"))),
        },
        "$strLenBytes" => match eval_agg(arg, doc, env)? {
            JVal::Str(s) => Ok(JVal::U64(s.len() as u64)),
            _ => Ok(JVal::Null),
        },
        "$strLenCP" => match eval_agg(arg, doc, env)? {
            JVal::Str(s) => Ok(JVal::U64(s.chars().count() as u64)),
            _ => Ok(JVal::Null),
        },
        "$indexOfBytes" => {
            let items = as_arr(arg)?;
            let hay = eval_agg(&items[0], doc, env)?;
            let needle = eval_agg(&items[1], doc, env)?;
            Ok(match (hay, needle) {
                (JVal::Str(s), JVal::Str(n)) => match s.find(n.as_str()) {
                    Some(idx) => JVal::I64(idx as i64),
                    None => JVal::I64(-1),
                },
                _ => JVal::Null,
            })
        }
        "$regexMatch" => {
            let pairs = as_doc(arg)?;
            let input = eval_agg(doc_get(pairs, "input")?, doc, env)?;
            let matched = match (input, doc_get(pairs, "regex")?) {
                (JVal::Str(s), DocVal::PrefixRegex(p)) => {
                    s.starts_with(env.regex_str(*p, "prefix")?)
                }
                (JVal::Str(s), DocVal::SuffixRegex(p)) => {
                    s.ends_with(env.regex_str(*p, "suffix")?)
                }
                (_, DocVal::PrefixRegex(p)) => {
                    let _ = env.regex_str(*p, "prefix")?;
                    false
                }
                (_, DocVal::SuffixRegex(p)) => {
                    let _ = env.regex_str(*p, "suffix")?;
                    false
                }
                (_, other) => {
                    return Err(StorageError::engine(format!(
                        "unsupported $regexMatch pattern {other:?}"
                    )));
                }
            };
            Ok(JVal::Bool(matched))
        }
        "$in" => {
            let items = as_arr(arg)?;
            let needle = eval_agg(&items[0], doc, env)?;
            let haystack = eval_agg(&items[1], doc, env)?;
            let JVal::Arr(list) = haystack else {
                return Err(StorageError::engine("$in second operand must be an array"));
            };
            Ok(JVal::Bool(list.iter().any(|x| jval_eq(x, &needle))))
        }
        "$indexOfArray" => {
            let items = as_arr(arg)?;
            let arr_val = eval_agg(&items[0], doc, env)?;
            let target = eval_agg(&items[1], doc, env)?;
            let JVal::Arr(list) = arr_val else {
                return Err(StorageError::engine("$indexOfArray first operand must be an array"));
            };
            let pos = list
                .iter()
                .position(|x| jval_eq(x, &target))
                .map_or(-1i64, |i| i as i64);
            Ok(JVal::I64(pos))
        }
        "$arrayElemAt" => {
            let items = as_arr(arg)?;
            let arr_val = eval_agg(&items[0], doc, env)?;
            let idx_val = eval_agg(&items[1], doc, env)?;
            let JVal::Arr(list) = arr_val else {
                return Ok(JVal::Null);
            };
            let Some(idx) = idx_val.as_i128() else {
                return Ok(JVal::Null);
            };
            if idx < 0 || (idx as usize) >= list.len() {
                Ok(JVal::Missing)
            } else {
                Ok(list[idx as usize].clone())
            }
        }
        "$reduce" => {
            let pairs = as_doc(arg)?;
            let input = eval_agg(doc_get(pairs, "input")?, doc, env)?;
            let mut acc = eval_agg(doc_get(pairs, "initialValue")?, doc, env)?;
            let in_expr = doc_get(pairs, "in")?;
            let JVal::Arr(items) = input else {
                return Ok(JVal::Null);
            };
            for elem in items {
                let prev_len = env.vars.len();
                env.vars.push(("value".to_owned(), acc));
                env.vars.push(("this".to_owned(), elem));
                let next = eval_agg(in_expr, doc, env);
                env.vars.truncate(prev_len);
                acc = next?;
            }
            Ok(acc)
        }
        "$unsetField" => {
            let pairs = as_doc(arg)?;
            let JVal::Str(field) = eval_agg(doc_get(pairs, "field")?, doc, env)? else {
                return Err(StorageError::engine("$unsetField field must be a string"));
            };
            let mut input = eval_agg(doc_get(pairs, "input")?, doc, env)?;
            input.remove_field(&field);
            Ok(input)
        }
        other => Err(StorageError::engine(format!(
            "unsupported document aggregation operator `{other}`"
        ))),
    }
}

fn try_convert_long(v: &JVal) -> Option<i64> {
    match v {
        JVal::I64(n) => Some(*n),
        JVal::U64(n) => i64::try_from(*n).ok(),
        JVal::F64(x) if x.is_finite() => {
            let t = x.trunc();
            if t >= (i64::MIN as f64) && t < 9223372036854775808.0 {
                Some(t as i64)
            } else {
                None
            }
        }
        JVal::Decimal(d) => {
            let q = d.mantissa() / 10i128.pow(u32::from(d.scale()));
            i64::try_from(q).ok()
        }
        JVal::DecDiv { trunc_i128, .. } => i64::try_from(*trunc_i128).ok(),
        JVal::DecOverflow => None,
        _ => None,
    }
}

fn to_long_val(v: JVal) -> Result<JVal, StorageError> {
    match v {
        JVal::Null | JVal::Missing => Ok(JVal::Null),
        JVal::Str(s) => {
            if s.starts_with(OVERFLOW_TAG) {
                Err(StorageError::Eval(EvalError::ArithmeticOverflow))
            } else if s.starts_with(ZERO_DIVISOR_TAG) {
                Err(StorageError::Eval(EvalError::DivisionByZero))
            } else if s.starts_with(NON_FINITE_TAG) {
                Err(StorageError::Eval(EvalError::NonFiniteFloat))
            } else if s.starts_with(INVALID_COLUMN_TAG) {
                Err(StorageError::engine("invalid numeric column value in aggregate"))
            } else {
                s.parse::<i64>()
                    .map(JVal::I64)
                    .map_err(|_| StorageError::engine(format!("cannot convert `{s}` to long")))
            }
        }
        other => try_convert_long(&other)
            .map(JVal::I64)
            .ok_or_else(|| StorageError::Eval(EvalError::ArithmeticOverflow)),
    }
}

fn eval_arith(op: &str, l: JVal, r: JVal) -> Result<JVal, StorageError> {
    if l.is_null_or_missing() || r.is_null_or_missing() {
        return Ok(JVal::Null);
    }
    if matches!(l, JVal::DecOverflow) || matches!(r, JVal::DecOverflow) {
        return Ok(JVal::DecOverflow);
    }
    // Decimal arithmetic (either operand is Decimal)
    if matches!(l, JVal::Decimal(_)) || matches!(r, JVal::Decimal(_)) {
        let Some(a) = l.as_decimal() else {
            return Ok(JVal::DecOverflow);
        };
        let Some(b) = r.as_decimal() else {
            return Ok(JVal::DecOverflow);
        };
        return Ok(match op {
            "$add" => a.checked_add(b).map_or(JVal::DecOverflow, JVal::Decimal),
            "$subtract" => a.checked_sub(b).map_or(JVal::DecOverflow, JVal::Decimal),
            "$multiply" => a.checked_mul(b).map_or(JVal::DecOverflow, JVal::Decimal),
            "$divide" => {
                if b.is_zero() {
                    return Err(StorageError::Eval(EvalError::DivisionByZero));
                }
                let trunc_i128 = if a.scale() == 0 && b.scale() == 0 {
                    a.mantissa()
                        .checked_div(b.mantissa())
                        .ok_or(EvalError::ArithmeticOverflow)?
                } else {
                    (a.to_f64_lossy() / b.to_f64_lossy()).trunc() as i128
                };
                JVal::DecDiv {
                    trunc_i128,
                    approx_f64: a.to_f64_lossy() / b.to_f64_lossy(),
                }
            }
            _ => return Err(StorageError::engine(format!("unsupported decimal op `{op}`"))),
        });
    }
    // Float arithmetic (either operand is F64)
    if matches!(l, JVal::F64(_)) || matches!(r, JVal::F64(_)) {
        let (Some(a), Some(b)) = (l.as_f64(), r.as_f64()) else {
            return Ok(JVal::Null);
        };
        if !a.is_finite() || !b.is_finite() {
            return Err(StorageError::Eval(EvalError::NonFiniteFloat));
        }
        let res = match op {
            "$add" => a + b,
            "$subtract" => a - b,
            "$multiply" => a * b,
            "$divide" => a / b,
            "$mod" => a % b,
            _ => unreachable!(),
        };
        return Ok(JVal::F64(res));
    }
    // Unsigned 64-bit integer arithmetic
    if let (JVal::U64(a), JVal::U64(b)) = (&l, &r) {
        let v = match op {
            "$add" => a.checked_add(*b),
            "$subtract" => a.checked_sub(*b),
            "$multiply" => a.checked_mul(*b),
            "$divide" => {
                if *b == 0 {
                    return Err(StorageError::Eval(EvalError::DivisionByZero));
                }
                a.checked_div(*b)
            }
            "$mod" => {
                if *b == 0 {
                    return Err(StorageError::Eval(EvalError::DivisionByZero));
                }
                a.checked_rem(*b)
            }
            _ => unreachable!(),
        };
        return Ok(JVal::U64(v.ok_or(EvalError::ArithmeticOverflow)?));
    }
    // Signed 64-bit integer arithmetic (checked!)
    let (Some(ai), Some(bi)) = (l.as_i128(), r.as_i128()) else {
        return Ok(JVal::Null);
    };
    let a = i64::try_from(ai).map_err(|_| EvalError::ArithmeticOverflow)?;
    let b = i64::try_from(bi).map_err(|_| EvalError::ArithmeticOverflow)?;
    let v = match op {
        "$add" => a.checked_add(b),
        "$subtract" => a.checked_sub(b),
        "$multiply" => a.checked_mul(b),
        "$divide" => {
            if b == 0 {
                return Err(StorageError::Eval(EvalError::DivisionByZero));
            }
            a.checked_div(b)
        }
        "$mod" => {
            if b == 0 {
                return Err(StorageError::Eval(EvalError::DivisionByZero));
            }
            if a == i64::MIN && b == -1 {
                Some(0)
            } else {
                a.checked_rem(b)
            }
        }
        _ => unreachable!(),
    };
    Ok(JVal::I64(v.ok_or(EvalError::ArithmeticOverflow)?))
}

fn eval_match(matcher: &DocVal, doc: &JVal, env: &mut Env<'_>) -> Result<bool, StorageError> {
    let pairs = as_doc(matcher)?;
    for (k, v) in pairs {
        let ok = match k.as_ref() {
            "$expr" => truthy(&eval_agg(v, doc, env)?),
            "$and" => {
                let mut all = true;
                for sub in as_arr(v)? {
                    if !eval_match(sub, doc, env)? {
                        all = false;
                        break;
                    }
                }
                all
            }
            "$or" => {
                let mut any = false;
                for sub in as_arr(v)? {
                    if eval_match(sub, doc, env)? {
                        any = true;
                        break;
                    }
                }
                any
            }
            "$nor" => {
                let mut any = false;
                for sub in as_arr(v)? {
                    if eval_match(sub, doc, env)? {
                        any = true;
                        break;
                    }
                }
                !any
            }
            path => {
                let field_val = lookup_path(doc, path);
                eval_field_predicate(field_val, v, env)?
            }
        };
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

fn eval_field_predicate(
    field_val: &JVal,
    pred: &DocVal,
    env: &Env<'_>,
) -> Result<bool, StorageError> {
    match pred {
        DocVal::Null => Ok(field_val.is_null_or_missing()),
        DocVal::Bool(b) => Ok(matches!(field_val, JVal::Bool(x) if x == b)),
        DocVal::Doc(ops) => {
            for (op, rhs) in ops {
                let ok = match op.as_ref() {
                    "$exists" => {
                        let DocVal::Bool(want) = rhs else {
                            return Err(StorageError::engine("$exists expects bool"));
                        };
                        (!matches!(field_val, JVal::Missing)) == *want
                    }
                    "$eq" => {
                        let target = eval_literal(rhs, env)?;
                        if target.is_null_or_missing() {
                            field_val.is_null_or_missing()
                        } else {
                            !field_val.is_null_or_missing() && jval_eq(field_val, &target)
                        }
                    }
                    "$ne" => {
                        let target = eval_literal(rhs, env)?;
                        if target.is_null_or_missing() {
                            !field_val.is_null_or_missing()
                        } else {
                            field_val.is_null_or_missing() || !jval_eq(field_val, &target)
                        }
                    }
                    "$lt" | "$lte" | "$gt" | "$gte" => {
                        let target = eval_literal(rhs, env)?;
                        if field_val.is_null_or_missing() || target.is_null_or_missing() {
                            false
                        } else {
                            let ord = value_cmp(field_val, &target);
                            match op.as_ref() {
                                "$lt" => ord == Some(Ordering::Less),
                                "$lte" => matches!(ord, Some(Ordering::Less | Ordering::Equal)),
                                "$gt" => ord == Some(Ordering::Greater),
                                "$gte" => matches!(ord, Some(Ordering::Greater | Ordering::Equal)),
                                _ => unreachable!(),
                            }
                        }
                    }
                    "$in" => {
                        let list = eval_literal(rhs, env)?;
                        let JVal::Arr(items) = list else {
                            return Err(StorageError::engine("$in expects a list parameter"));
                        };
                        items.iter().any(|x| jval_eq(x, field_val))
                    }
                    "$nin" => {
                        let list = eval_literal(rhs, env)?;
                        let JVal::Arr(items) = list else {
                            return Err(StorageError::engine("$nin expects an array"));
                        };
                        !items.iter().any(|x| jval_eq(x, field_val))
                    }
                    "$regex" => match rhs {
                        DocVal::PrefixRegex(p) => {
                            let prefix = env.regex_str(*p, "prefix")?;
                            matches!(field_val, JVal::Str(s) if s.starts_with(prefix))
                        }
                        DocVal::SuffixRegex(p) => {
                            let suffix = env.regex_str(*p, "suffix")?;
                            matches!(field_val, JVal::Str(s) if s.ends_with(suffix))
                        }
                        other => {
                            return Err(StorageError::engine(format!(
                                "$regex expects PrefixRegex or SuffixRegex, got {other:?}"
                            )));
                        }
                    },
                    other => {
                        return Err(StorageError::engine(format!(
                            "unsupported query operator `{other}`"
                        )));
                    }
                };
                if !ok {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        other => {
            let target = eval_literal(other, env)?;
            Ok(jval_eq(field_val, &target))
        }
    }
}

fn sort_docs(docs: &mut Vec<JVal>, spec: &[(Cow<'static, str>, DocVal)]) -> Result<(), StorageError> {
    let mut keys: Vec<(&str, i32)> = Vec::with_capacity(spec.len());
    for (path, dir_val) in spec {
        let dir = match dir_val {
            DocVal::I32(d) => *d,
            DocVal::I64(d) => *d as i32,
            _ => return Err(StorageError::engine("$sort direction must be 1 or -1")),
        };
        keys.push((path.as_ref(), dir));
    }
    docs.sort_by(|a, b| {
        for &(path, dir) in &keys {
            let va = lookup_path(a, path);
            let vb = lookup_path(b, path);
            let o = sort_cmp(va, vb);
            if o != Ordering::Equal {
                return if dir >= 0 { o } else { o.reverse() };
            }
        }
        Ordering::Equal
    });
    Ok(())
}

fn sum_add(acc: &mut Option<JVal>, val: JVal) -> Result<(), StorageError> {
    if val.is_null_or_missing() {
        return Ok(());
    }
    match acc {
        None => *acc = Some(val),
        Some(cur) => {
            let next = eval_arith("$add", cur.clone(), val)?;
            *cur = next;
        }
    }
    Ok(())
}

// Preserve the native document expression evaluator while sharing row demand.
fn run_stages(
    mut stages: &[DocVal],
    mut cur: Vec<JVal>,
    env: &mut Env<'_>,
) -> Result<Vec<JVal>, StorageError> {
    while let Some(stage) = stages.first() {
        let [(op, spec)] = as_doc(stage)? else {
            return Err(StorageError::engine("pipeline stage must have one operator"));
        };
        stages = &stages[1..];
        match op.as_ref() {
            "$match" | "$redact" | "$skip" | "$limit" => {
                let mut selection = linqr::collections::prepared::RowSelection::default();
                let mut current = (op, spec);
                loop {
                    let (name, value) = current;
                    if name == "$match" || name == "$redact" {
                        selection.filter((name.as_ref(), value));
                    } else {
                        let n = eval_literal(value, env)?.as_i128()
                            .and_then(|n| usize::try_from(n).ok())
                            .ok_or_else(|| StorageError::engine(format!("{name} expects a row count")))?;
                        if name == "$limit" { selection.take(n); } else { selection.skip(n); }
                    }
                    let Some(stage) = stages.first() else { break; };
                    let [(name, value)] = as_doc(stage)? else { break; };
                    if !matches!(name.as_ref(), "$match" | "$redact" | "$skip" | "$limit") { break; }
                    stages = &stages[1..];
                    current = (name, value);
                }
                cur = selection.apply(cur, |&(kind, spec), doc| {
                    if kind == "$match" { return eval_match(spec, doc, env); }
                    match eval_agg(spec, doc, env)? {
                        JVal::Str(action) if action == "$$KEEP" => Ok(true),
                        JVal::Str(action) if action == "$$PRUNE" => Ok(false),
                        _ => Err(StorageError::engine("expected a whole-document decision")),
                    }
                })?;
            }
            "$addFields" | "$set" => {
                let fields = as_doc(spec)?;
                for doc in &mut cur {
                    let mut updates = Vec::with_capacity(fields.len());
                    for (k, expr) in fields {
                        updates.push((k.as_ref().to_owned(), eval_agg(expr, doc, env)?));
                    }
                    for (k, v) in updates {
                        doc.set_field(k, v);
                    }
                }
            }
            "$unset" => {
                let names = as_arr(spec)?;
                for doc in &mut cur {
                    for name in names {
                        if let DocVal::Str(k) = name {
                            doc.remove_field(k);
                        }
                    }
                }
            }
            "$sort" => {
                let spec_doc = as_doc(spec)?;
                sort_docs(&mut cur, spec_doc)?;
            }
            "$replaceWith" => {
                let mut next = Vec::with_capacity(cur.len());
                for doc in &cur {
                    next.push(eval_agg(spec, doc, env)?);
                }
                cur = next;
            }
            "$lookup" => {
                let spec_doc = as_doc(spec)?;
                let DocVal::Relation(slot) = doc_get(spec_doc, "from")? else {
                    return Err(StorageError::engine("$lookup `from` must be a RelationSlot"));
                };
                let foreign_docs = env.relations.get(slot.0 as usize).ok_or_else(|| {
                    StorageError::engine(format!("missing relation for slot {}", slot.0))
                })?;
                let let_doc = as_doc(doc_get(spec_doc, "let")?)?;
                let sub_pipeline = as_arr(doc_get(spec_doc, "pipeline")?)?;
                let DocVal::Str(as_field) = doc_get(spec_doc, "as")? else {
                    return Err(StorageError::engine("$lookup `as` must be a string"));
                };
                if let Some((match_idx, right_paths, var_names)) =
                    detect_equijoin_lookup(let_doc, sub_pipeline)
                {
                    // Run prefix stages on the foreign collection once instead of per outer row.
                    let prepared_foreign = if match_idx == 0 {
                        foreign_docs.clone()
                    } else {
                        run_stages(&sub_pipeline[..match_idx], foreign_docs.clone(), env)?
                    };
                    let tail = &sub_pipeline[match_idx + 1..];
                    // Index prepared foreign rows by their non-null equijoin key tuple.
                    let mut index: HashMap<Vec<JValKey>, Vec<usize>> =
                        HashMap::with_capacity(prepared_foreign.len());
                    for (idx, fdoc) in prepared_foreign.iter().enumerate() {
                        let mut key = Vec::with_capacity(right_paths.len());
                        let mut all_present = true;
                        for path in &right_paths {
                            let val = lookup_path(fdoc, path);
                            if val.is_null_or_missing() {
                                all_present = false;
                                break;
                            }
                            key.push(JValKey(val.clone()));
                        }
                        if all_present {
                            index.entry(key).or_default().push(idx);
                        }
                    }
                    // Map let_doc order to var_names order.
                    let let_order: Vec<&DocVal> = var_names
                        .iter()
                        .map(|vn| {
                            let_doc
                                .iter()
                                .find(|(k, _)| k.as_ref() == *vn)
                                .map(|(_, v)| v)
                                .unwrap()
                        })
                        .collect();
                    for doc in &mut cur {
                        let mut key = Vec::with_capacity(let_order.len());
                        let mut all_present = true;
                        for expr in &let_order {
                            let val = eval_agg(expr, doc, env)?;
                            if val.is_null_or_missing() {
                                all_present = false;
                                break;
                            }
                            key.push(JValKey(val));
                        }
                        let matched = if !all_present {
                            Vec::new()
                        } else if let Some(indices) = index.get(&key) {
                            let rows: Vec<JVal> = indices
                                .iter()
                                .map(|&i| prepared_foreign[i].clone())
                                .collect();
                            if tail.is_empty() {
                                rows
                            } else {
                                run_stages(tail, rows, env)?
                            }
                        } else {
                            Vec::new()
                        };
                        doc.set_field(as_field.clone(), JVal::Arr(matched));
                    }
                } else {
                    for doc in &mut cur {
                        let mut bound = Vec::with_capacity(let_doc.len());
                        for (k, v) in let_doc {
                            bound.push((k.as_ref().to_owned(), eval_agg(v, doc, env)?));
                        }
                        let prev_len = env.vars.len();
                        env.vars.extend(bound);
                        let matched = run_stages(sub_pipeline, foreign_docs.clone(), env);
                        env.vars.truncate(prev_len);
                        doc.set_field(as_field.clone(), JVal::Arr(matched?));
                    }
                }
            }
            "$unwind" => {
                let (path, preserve) = match spec {
                    DocVal::Str(path) => (path.as_str(), false),
                    DocVal::Doc(pairs) => {
                        let DocVal::Str(path) = doc_get(pairs, "path")? else {
                            return Err(StorageError::engine("$unwind `path` must be a string"));
                        };
                        let preserve =
                            match pairs.iter().find(|(k, _)| k == "preserveNullAndEmptyArrays") {
                                Some((_, DocVal::Bool(b))) => *b,
                                Some(_) => {
                                    return Err(StorageError::engine(
                                        "$unwind `preserveNullAndEmptyArrays` must be a bool",
                                    ));
                                }
                                None => false,
                            };
                        (path.as_str(), preserve)
                    }
                    _ => {
                        return Err(StorageError::engine(
                            "$unwind expects path string or options doc",
                        ));
                    }
                };
                let field_name = path.strip_prefix('$').unwrap_or(path);
                let mut next = Vec::new();
                for mut doc in cur {
                    match doc.get_field(field_name).cloned() {
                        Some(JVal::Arr(items)) if !items.is_empty() => {
                            for item in items {
                                let mut cloned = doc.clone();
                                cloned.set_field(field_name.to_owned(), item);
                                next.push(cloned);
                            }
                        }
                        Some(JVal::Arr(_)) if preserve => {
                            doc.remove_field(field_name);
                            next.push(doc);
                        }
                        Some(JVal::Null) | Some(JVal::Missing) | None if preserve => {
                            next.push(doc);
                        }
                        _ => {}
                    }
                }
                cur = next;
            }
            "$setWindowFields" => {
                let spec_doc = as_doc(spec)?;
                let partition_expr = spec_doc
                    .iter()
                    .find(|(k, _)| k == "partitionBy")
                    .map(|(_, v)| v);
                let sort_spec = spec_doc
                    .iter()
                    .find(|(k, _)| k == "sortBy")
                    .map(|(_, v)| as_doc(v))
                    .transpose()?;
                let outputs = as_doc(doc_get(spec_doc, "output")?)?;

                // Group indices into partitions preserving first-seen partition order.
                let mut partitions: Vec<(JVal, Vec<JVal>)> = Vec::new();
                let mut part_index: HashMap<JValKey, usize> = HashMap::new();
                for doc in cur {
                    let key = match partition_expr {
                        Some(pe) => eval_agg(pe, &doc, env)?,
                        None => JVal::Null,
                    };
                    let lookup = JValKey(key.clone());
                    if let Some(&idx) = part_index.get(&lookup) {
                        partitions[idx].1.push(doc);
                    } else {
                        let idx = partitions.len();
                        part_index.insert(lookup, idx);
                        partitions.push((key, vec![doc]));
                    }
                }

                let mut next = Vec::new();
                for (_, mut members) in partitions {
                    if let Some(ss) = sort_spec {
                        sort_docs(&mut members, ss)?;
                    }
                    let part_len = members.len() as i64;
                    for (out_name, win_def) in outputs {
                        let win_pairs = as_doc(win_def)?;
                        if let Some((_, sum_expr)) = win_pairs.iter().find(|(k, _)| k.as_ref() == "$sum") {
                            let mut running: Option<JVal> = None;
                            for doc in &mut members {
                                let v = eval_agg(sum_expr, doc, env)?;
                                sum_add(&mut running, v)?;
                                let val = running.clone().unwrap_or(JVal::I64(0));
                                doc.set_field(out_name.as_ref().to_owned(), val);
                            }
                        } else if win_pairs.iter().any(|(k, _)| k.as_ref() == "$count") {
                            for doc in &mut members {
                                doc.set_field(out_name.as_ref().to_owned(), JVal::I64(part_len));
                            }
                        } else {
                            return Err(StorageError::engine(format!(
                                "unsupported $setWindowFields output `{out_name}`"
                            )));
                        }
                    }
                    next.extend(members);
                }
                cur = next;
            }
            "$group" => {
                let spec_doc = as_doc(spec)?;
                let id_expr = doc_get(spec_doc, "_id")?;
                let acc_defs: Vec<(&str, &str, &DocVal)> = spec_doc
                    .iter()
                    .filter(|(k, _)| k.as_ref() != "_id")
                    .map(|(k, v)| {
                        let op_doc = as_doc(v)?;
                        Ok((k.as_ref(), op_doc[0].0.as_ref(), &op_doc[0].1))
                    })
                    .collect::<Result<_, StorageError>>()?;

                enum GroupAcc {
                    Sum(Option<JVal>),
                    Min(Option<JVal>),
                    Max(Option<JVal>),
                    Push(Vec<JVal>),
                }

                let mut groups: Vec<(JVal, Vec<GroupAcc>)> = Vec::new();
                let mut group_index: HashMap<JValKey, usize> = HashMap::new();
                for doc in &cur {
                    let gk = eval_agg(id_expr, doc, env)?;
                    let lookup = JValKey(gk.clone());
                    let pos = match group_index.get(&lookup) {
                        Some(&p) => p,
                        None => {
                            let accs = acc_defs
                                .iter()
                                .map(|(_, op_name, _)| match *op_name {
                                    "$sum" => Ok(GroupAcc::Sum(None)),
                                    "$min" => Ok(GroupAcc::Min(None)),
                                    "$max" => Ok(GroupAcc::Max(None)),
                                    "$push" => Ok(GroupAcc::Push(Vec::new())),
                                    other => Err(StorageError::engine(format!(
                                        "unsupported $group accumulator `{other}`"
                                    ))),
                                })
                                .collect::<Result<_, _>>()?;
                            let idx = groups.len();
                            group_index.insert(lookup, idx);
                            groups.push((gk, accs));
                            idx
                        }
                    };
                    for (acc, &(_, _, expr)) in groups[pos].1.iter_mut().zip(&acc_defs) {
                        let v = eval_agg(expr, doc, env)?;
                        match acc {
                            GroupAcc::Sum(sum) => sum_add(sum, v)?,
                            GroupAcc::Min(best) => {
                                if !v.is_null_or_missing()
                                    && best
                                        .as_ref()
                                        .is_none_or(|b| expr_cmp(&v, b) == Some(Ordering::Less))
                                {
                                    *best = Some(v);
                                }
                            }
                            GroupAcc::Max(best) => {
                                if !v.is_null_or_missing()
                                    && best
                                        .as_ref()
                                        .is_none_or(|b| expr_cmp(&v, b) == Some(Ordering::Greater))
                                {
                                    *best = Some(v);
                                }
                            }
                            GroupAcc::Push(items) => items.push(v),
                        }
                    }
                }

                let mut next = Vec::with_capacity(groups.len());
                for (gk, accs) in groups {
                    let mut entries = Vec::with_capacity(1 + accs.len());
                    entries.push(("_id".to_owned(), gk));
                    for ((name, _, _), acc) in acc_defs.iter().zip(accs) {
                        let val = match acc {
                            GroupAcc::Sum(s) => s.unwrap_or(JVal::I64(0)),
                            GroupAcc::Min(b) | GroupAcc::Max(b) => b.unwrap_or(JVal::Null),
                            GroupAcc::Push(items) => JVal::Arr(items),
                        };
                        entries.push(((*name).to_owned(), val));
                    }
                    next.push(JVal::Obj(entries));
                }
                cur = next;
            }
            "$project" => {
                let spec_doc = as_doc(spec)?;
                let is_id_exclusion_only = spec_doc.len() == 1
                    && spec_doc[0].0 == "_id"
                    && matches!(spec_doc[0].1, DocVal::I32(0) | DocVal::I64(0) | DocVal::Bool(false));
                if is_id_exclusion_only {
                    for doc in &mut cur {
                        doc.remove_field("_id");
                    }
                } else {
                    let mut next = Vec::with_capacity(cur.len());
                    for doc in &cur {
                        let mut entries = Vec::with_capacity(spec_doc.len());
                        for (k, v) in spec_doc {
                            if k == "_id"
                                && matches!(v, DocVal::I32(0) | DocVal::I64(0) | DocVal::Bool(false))
                            {
                                continue;
                            }
                            let val = if matches!(v, DocVal::I32(1) | DocVal::I64(1) | DocVal::Bool(true))
                            {
                                lookup_path(doc, k).clone()
                            } else {
                                eval_agg(v, doc, env)?
                            };
                            entries.push((k.as_ref().to_owned(), val));
                        }
                        next.push(JVal::Obj(entries));
                    }
                    cur = next;
                }
            }
            "$count" => {
                let DocVal::Str(field) = spec else {
                    return Err(StorageError::engine("$count expects field name string"));
                };
                if cur.is_empty() {
                    cur = Vec::new();
                } else {
                    cur = vec![JVal::Obj(vec![(field.clone(), JVal::I64(cur.len() as i64))])];
                }
            }
            other => {
                return Err(StorageError::engine(format!(
                    "unsupported document pipeline stage `{other}`"
                )));
            }
        }
    }
    Ok(cur)
}

/// Runs a compiled [`DocPipeline`] over `relations` (`relations[0]` = base collection, `relations[1..]` =
/// foreign collections referenced by [`RelationSlot`]) and returns the resulting JSON documents.
pub(crate) fn exec_pipeline_docs(
    art: &DocPipeline,
    relations: &[&[Value]],
    params: &[Scalar],
) -> Result<Vec<Value>, StorageError> {
    if let Some(err) = params.iter().find_map(Scalar::invalid_reason) {
        return Err(StorageError::value(err.clone()));
    }
    if params.iter().any(Scalar::non_finite) {
        return Err(StorageError::value(JsonDocRefusal::NonFiniteFloat));
    }
    if relations.len() < art.relation_slots {
        return Err(StorageError::engine(format!(
            "pipeline requires {} relations, got {}",
            art.relation_slots,
            relations.len()
        )));
    }
    let bound_params: Vec<JVal> = params
        .iter()
        .map(scalar_to_jval)
        .collect::<Result<_, _>>()?;

    let mut jrelations: Vec<Vec<JVal>> = Vec::with_capacity(relations.len());
    for rel in relations {
        let mut docs = Vec::with_capacity(rel.len());
        for (i, v) in rel.iter().enumerate() {
            let mut jv = from_json(v)?;
            if jv.get_field("_id").is_none() {
                jv.set_field("_id".to_owned(), JVal::I64(i as i64));
            }
            docs.push(jv);
        }
        jrelations.push(docs);
    }

    let initial = jrelations[0].clone();
    let mut env = Env {
        params: &bound_params,
        raw_params: params,
        relations: &jrelations,
        vars: Vec::new(),
    };
    let out = run_stages(&art.stages, initial, &mut env)?;
    out.into_iter().map(to_json).collect()
}

/// Renders a value-free [`DocVal`] into inspection JSON (`{"$param": n}`, `{"$relation": slot}`).
pub(crate) fn doc_val_to_json(v: &DocVal) -> Value {
    match v {
        DocVal::Null => Value::Null,
        DocVal::Bool(b) => Value::Bool(*b),
        DocVal::I32(n) => json!(n),
        DocVal::I64(n) => json!(n),
        DocVal::F64(x) => json!(x),
        DocVal::Str(s) => Value::String(s.clone()),
        DocVal::Param(p) => json!({ "$param": p.0 }),
        DocVal::PrefixRegex(p) => json!({ "$prefixRegex": p.0 }),
        DocVal::SuffixRegex(p) => json!({ "$suffixRegex": p.0 }),
        DocVal::Relation(slot) => json!({ "$relation": slot.0 }),
        DocVal::Arr(items) => Value::Array(items.iter().map(doc_val_to_json).collect()),
        DocVal::Doc(pairs) => {
            let mut map = Map::with_capacity(pairs.len());
            for (k, val) in pairs {
                map.insert(k.as_ref().to_owned(), doc_val_to_json(val));
            }
            Value::Object(map)
        }
    }
}

/// Detects the standard equijoin `$lookup` pattern emitted by `DocumentCompiler`:
/// `[prefix_stages (no let-var refs)..., { "$match": { "$expr": { "$and": [present($$ki), present($ri), { "$eq": [$ri, $$ki] }, ...] } } }, tail_stages (no let-var refs)...]`
fn detect_equijoin_lookup<'a>(
    let_doc: &[(Cow<'static, str>, DocVal)],
    sub_pipeline: &'a [DocVal],
) -> Option<(usize, Vec<&'a str>, Vec<&'a str>)> {
    if let_doc.is_empty() {
        return None;
    }
    let let_names: Vec<&str> = let_doc.iter().map(|(k, _)| k.as_ref()).collect();
    let uses_let = |v: &DocVal| -> bool {
        fn walk(v: &DocVal, names: &[&str]) -> bool {
            match v {
                DocVal::Str(s) => s
                    .strip_prefix("$$")
                    .is_some_and(|rest| {
                        let var = rest.split('.').next().unwrap_or(rest);
                        names.contains(&var)
                    }),
                DocVal::Arr(items) => items.iter().any(|i| walk(i, names)),
                DocVal::Doc(pairs) => pairs.iter().any(|(_, iv)| walk(iv, names)),
                _ => false,
            }
        }
        walk(v, &let_names)
    };

    // Find the single stage that references let variables.
    let mut match_idx = None;
    for (idx, stage) in sub_pipeline.iter().enumerate() {
        if uses_let(stage) {
            if match_idx.is_some() {
                return None;
            }
            match_idx = Some(idx);
        }
    }
    let match_idx = match_idx?;
    let DocVal::Doc(stage_pairs) = &sub_pipeline[match_idx] else {
        return None;
    };
    if stage_pairs.len() != 1 || stage_pairs[0].0.as_ref() != "$match" {
        return None;
    }
    let DocVal::Doc(match_pairs) = &stage_pairs[0].1 else {
        return None;
    };
    if match_pairs.len() != 1 || match_pairs[0].0.as_ref() != "$expr" {
        return None;
    }
    let DocVal::Doc(expr_pairs) = &match_pairs[0].1 else {
        return None;
    };
    if expr_pairs.len() != 1 || expr_pairs[0].0.as_ref() != "$and" {
        return None;
    }
    let DocVal::Arr(preds) = &expr_pairs[0].1 else {
        return None;
    };
    if preds.len() != let_doc.len() * 3 {
        return None;
    }

    let mut right_paths = Vec::with_capacity(let_doc.len());
    let mut var_names = Vec::with_capacity(let_doc.len());
    for chunk in preds.chunks_exact(3) {
        // Expect: ($gt [$$var, null]), ($gt [$rpath, null]), ($eq [$rpath, $$var])
        let DocVal::Doc(eq_pairs) = &chunk[2] else {
            return None;
        };
        if eq_pairs.len() != 1 || eq_pairs[0].0.as_ref() != "$eq" {
            return None;
        }
        let DocVal::Arr(eq_args) = &eq_pairs[0].1 else {
            return None;
        };
        if eq_args.len() != 2 {
            return None;
        }
        let (DocVal::Str(r_str), DocVal::Str(v_str)) = (&eq_args[0], &eq_args[1]) else {
            return None;
        };
        let r_path = r_str.strip_prefix('$')?;
        if r_path.starts_with('$') {
            return None;
        }
        let v_name = v_str.strip_prefix("$$")?;
        if !let_names.contains(&v_name) {
            return None;
        }
        right_paths.push(r_path);
        var_names.push(v_name);
    }
    Some((match_idx, right_paths, var_names))
}
