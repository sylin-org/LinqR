use linqr::entity::{ColType, ColumnDef, Queryable, Schema, SymVal};
use linqr::ir::{EvalError, FieldId, Real, Scalar, VectorData, VectorMetric};
use linqr::Decimal;
use linqr_store::StorageError;
use serde_json::{json, Map, Number, Value};
use std::fmt::Write as _;
use std::str::FromStr;

pub(crate) fn payload_key(col: &ColumnDef) -> String {
    col.path.join("__")
}

pub(crate) fn vector_slot_name(col: &ColumnDef, metric: VectorMetric) -> String {
    let suffix = match metric {
        VectorMetric::L2 => "l2",
        VectorMetric::Cosine => "cos",
        VectorMetric::InnerProduct => "ip",
    };
    format!("{}__{suffix}", payload_key(col))
}

pub(crate) fn zero_flag_key(col: &ColumnDef) -> String {
    format!("__linqr_zero_{}", payload_key(col))
}

fn exact_f64_key(col: &ColumnDef) -> String {
    format!("__linqr_f64_{}", payload_key(col))
}

fn exact_u64_key(col: &ColumnDef) -> String {
    format!("__linqr_u64_{}", payload_key(col))
}

/// Builds the Qdrant `PUT /collections/{name}` JSON body for `schema`.
pub(crate) fn collection_create_body(schema: &Schema) -> Value {
    let mut vectors = Map::new();
    for col in &schema.columns {
        if let ColType::Vector(dim) = col.ty {
            for (metric, distance) in [
                (VectorMetric::L2, "Euclid"),
                (VectorMetric::Cosine, "Cosine"),
                (VectorMetric::InnerProduct, "Dot"),
            ] {
                vectors.insert(
                    vector_slot_name(col, metric),
                    json!({
                        "size": dim,
                        "distance": distance,
                    }),
                );
            }
        }
    }
    json!({ "vectors": vectors })
}

pub(crate) fn is_zero_vector(v: &VectorData) -> bool {
    v.iter().all(|&c| c == 0.0)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        write!(out, "{b:02x}").unwrap();
    }
    out
}

fn hex_decode(s: &str) -> Result<Vec<u8>, StorageError> {
    if s.len() % 2 != 0 {
        return Err(StorageError::engine("odd-length hex payload in Qdrant"));
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| StorageError::engine("invalid hex byte in Qdrant payload"))?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| StorageError::engine("invalid hex byte in Qdrant payload"))?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

/// Validates and encodes a LinqR entity row into a Qdrant point object.
pub(crate) fn encode_point<T: Queryable>(row: &T, point_id: u64) -> Result<Value, StorageError> {
    let schema = T::schema();
    let mut payload = Map::new();
    let mut vectors = Map::new();

    for (idx, col) in schema.columns.iter().enumerate() {
        let scalar = row.field_scalar(FieldId(idx as u16));
        scalar.validate().map_err(map_input_err)?;
        let key = payload_key(col);

        match scalar {
            Scalar::Null => {
                payload.insert(key, Value::Null);
            }
            Scalar::Bool(b) => {
                payload.insert(key, Value::Bool(b));
            }
            Scalar::I64(n) => {
                payload.insert(key, json!(n));
            }
            Scalar::U64(n) => {
                if let Ok(signed) = i64::try_from(n) {
                    payload.insert(key, json!(signed));
                } else {
                    payload.insert(key, Value::Null);
                }
                payload.insert(exact_u64_key(col), Value::String(n.to_string()));
            }
            Scalar::F64(Real(f)) => {
                let canon = if f == 0.0 { 0.0 } else { f };
                if let Some(num) = Number::from_f64(canon) {
                    payload.insert(key, Value::Number(num));
                } else {
                    return Err(StorageError::value(EvalError::NonFiniteFloat));
                }
                payload.insert(exact_f64_key(col), Value::String(canon.to_bits().to_string()));
            }
            Scalar::Decimal(d) => {
                payload.insert(key, Value::String(d.to_string()));
            }
            Scalar::Str(s) => {
                payload.insert(key, Value::String(s));
            }
            Scalar::Sym(sym) => {
                payload.insert(key, Value::String(sym.name().to_owned()));
            }
            Scalar::Bytes(b) => {
                payload.insert(key, Value::String(hex_encode(&b)));
            }
            Scalar::Date(d) => {
                payload.insert(key, json!(d));
            }
            Scalar::Timestamp(ts) => {
                payload.insert(key, json!(ts));
            }
            Scalar::Uuid(u) => {
                payload.insert(key, Value::String(format!("{u:032x}")));
            }
            Scalar::Vector(v) => {
                let mut arr = Vec::with_capacity(v.len());
                for &c in v.iter() {
                    if !c.is_finite() {
                        return Err(StorageError::value(EvalError::NonFiniteFloat));
                    }
                    let canon = if c == 0.0 { 0.0f32 } else { c };
                    let num = Number::from_f64(f64::from(canon))
                        .ok_or_else(|| StorageError::value(EvalError::NonFiniteFloat))?;
                    arr.push(Value::Number(num));
                }
                let arr_val = Value::Array(arr);
                payload.insert(key, arr_val.clone());
                payload.insert(zero_flag_key(col), Value::Bool(is_zero_vector(&v)));
                for metric in [
                    VectorMetric::L2,
                    VectorMetric::Cosine,
                    VectorMetric::InnerProduct,
                ] {
                    vectors.insert(vector_slot_name(col, metric), arr_val.clone());
                }
            }
            Scalar::List(_) => {
                return Err(StorageError::value("list scalar cannot be stored as a column"));
            }
            Scalar::Invalid(e) => {
                return Err(StorageError::value(e));
            }
        }
    }

    Ok(json!({
        "id": point_id,
        "vector": vectors,
        "payload": payload,
    }))
}

pub(crate) fn map_input_err(err: EvalError) -> StorageError {
    match err {
        EvalError::NonFiniteFloat | EvalError::InvalidValue(_) => StorageError::value(err),
        EvalError::UnsupportedJoin(msg) => StorageError::unsupported(msg),
        other => StorageError::Eval(other),
    }
}

pub(crate) fn map_runtime_err(err: EvalError) -> StorageError {
    match err {
        EvalError::UnsupportedJoin(msg) => StorageError::unsupported(msg),
        other => StorageError::Eval(other),
    }
}

/// Decodes a Qdrant point payload back into LinqR [`Scalar`]s aligned with `enum_variants`.
pub(crate) fn decode_point_payload(
    schema: &Schema,
    payload: &Map<String, Value>,
    enum_variants: &[Option<&'static [&'static str]>],
) -> Result<Vec<Scalar>, StorageError> {
    let mut row = Vec::with_capacity(schema.columns.len());
    for (idx, col) in schema.columns.iter().enumerate() {
        let key = payload_key(col);
        let val = payload.get(&key).unwrap_or(&Value::Null);

        if col.ty == ColType::U64 {
            if let Some(Value::String(s)) = payload.get(&exact_u64_key(col)) {
                let u = s
                    .parse::<u64>()
                    .map_err(|_| StorageError::engine(format!("invalid u64 payload `{s}`")))?;
                row.push(Scalar::U64(u));
                continue;
            }
            if val.is_null() {
                row.push(Scalar::Null);
                continue;
            }
            let u = val
                .as_u64()
                .ok_or_else(|| StorageError::engine("expected u64 in Qdrant payload"))?;
            row.push(Scalar::U64(u));
            continue;
        }

        if val.is_null() {
            row.push(Scalar::Null);
            continue;
        }

        let scalar = match col.ty {
            ColType::Bool => Scalar::Bool(
                val.as_bool()
                    .ok_or_else(|| StorageError::engine("expected bool in Qdrant payload"))?,
            ),
            ColType::I64 => Scalar::I64(
                val.as_i64()
                    .ok_or_else(|| StorageError::engine("expected i64 in Qdrant payload"))?,
            ),
            ColType::U64 => unreachable!(),
            ColType::F64 => {
                if let Some(Value::String(bits_str)) = payload.get(&exact_f64_key(col)) {
                    let bits = bits_str.parse::<u64>().map_err(|_| {
                        StorageError::engine("invalid f64 bit pattern in Qdrant payload")
                    })?;
                    let f = f64::from_bits(bits);
                    if !f.is_finite() {
                        return Err(StorageError::engine("non-finite f64 in Qdrant payload"));
                    }
                    Scalar::F64(Real(if f == 0.0 { 0.0 } else { f }))
                } else {
                    let f = val
                        .as_f64()
                        .ok_or_else(|| StorageError::engine("expected f64 in Qdrant payload"))?;
                    if !f.is_finite() {
                        return Err(StorageError::engine("non-finite f64 in Qdrant payload"));
                    }
                    Scalar::F64(Real(if f == 0.0 { 0.0 } else { f }))
                }
            }
            ColType::Decimal => {
                let s = val
                    .as_str()
                    .ok_or_else(|| StorageError::engine("expected decimal string in Qdrant payload"))?;
                let d = Decimal::from_str(s)
                    .map_err(|_| StorageError::engine(format!("invalid decimal `{s}` in Qdrant")))?;
                Scalar::Decimal(d)
            }
            ColType::Text => Scalar::Str(
                val.as_str()
                    .ok_or_else(|| StorageError::engine("expected string in Qdrant payload"))?
                    .to_owned(),
            ),
            ColType::Sym => {
                let name = val
                    .as_str()
                    .ok_or_else(|| StorageError::engine("expected enum string in Qdrant payload"))?;
                let variants = enum_variants
                    .get(idx)
                    .copied()
                    .flatten()
                    .or(col.variants)
                    .ok_or_else(|| StorageError::engine("missing enum variants on schema"))?;
                let ord = variants
                    .iter()
                    .position(|&v| v == name)
                    .ok_or_else(|| {
                        StorageError::engine(format!("unknown enum variant `{name}` in Qdrant"))
                    })?;
                Scalar::Sym(SymVal {
                    ord: ord as u16,
                    variants,
                })
            }
            ColType::Bytes => {
                let s = val
                    .as_str()
                    .ok_or_else(|| StorageError::engine("expected hex bytes in Qdrant payload"))?;
                Scalar::Bytes(hex_decode(s)?)
            }
            ColType::Date => {
                let n = val
                    .as_i64()
                    .ok_or_else(|| StorageError::engine("expected date int in Qdrant payload"))?;
                let d = i32::try_from(n)
                    .map_err(|_| StorageError::engine("date out of i32 range in Qdrant payload"))?;
                Scalar::Date(d)
            }
            ColType::Timestamp => Scalar::Timestamp(
                val.as_i64()
                    .ok_or_else(|| StorageError::engine("expected timestamp int in Qdrant payload"))?,
            ),
            ColType::Uuid => {
                let s = val
                    .as_str()
                    .ok_or_else(|| StorageError::engine("expected uuid hex in Qdrant payload"))?;
                let u = u128::from_str_radix(s, 16)
                    .map_err(|_| StorageError::engine(format!("invalid uuid `{s}` in Qdrant")))?;
                Scalar::Uuid(u)
            }
            ColType::Vector(dim) => {
                let arr = val
                    .as_array()
                    .ok_or_else(|| StorageError::engine("expected vector array in Qdrant payload"))?;
                if arr.len() != usize::from(dim) {
                    return Err(StorageError::engine(format!(
                        "expected vector of length {dim}, got {}",
                        arr.len()
                    )));
                }
                let mut coords = Vec::with_capacity(arr.len());
                for item in arr {
                    let f = item
                        .as_f64()
                        .ok_or_else(|| StorageError::engine("expected numeric vector element"))?
                        as f32;
                    if !f.is_finite() {
                        return Err(StorageError::engine("non-finite vector element in Qdrant"));
                    }
                    coords.push(if f == 0.0 { 0.0 } else { f });
                }
                Scalar::Vector(VectorData::from_slice(&coords))
            }
            _ => {
                return Err(StorageError::engine("unsupported column type in Qdrant payload"));
            }
        };
        row.push(scalar);
    }
    Ok(row)
}
