use linqr::Decimal;
use linqr::entity::{ColType, ColumnDef, Queryable, Schema};
use linqr::ir::{EvalError, FieldId, Real, Scalar, VectorData, VectorMetric};
use linqr_store::{FieldValue, StorageError, enum_value, vector::RelationVectorPlan};
use serde_json::{Map, Number, Value, json};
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

pub(crate) fn exact_f64_value(value: f64) -> Value {
    let canonical = if value == 0.0 { 0.0 } else { value };
    Value::String(canonical.to_bits().to_string())
}

pub(crate) fn exact_f64_key(col: &ColumnDef) -> String {
    format!("__linqr_f64_{}", payload_key(col))
}

pub(crate) fn exact_u64_key(col: &ColumnDef) -> String {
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
    if !s.len().is_multiple_of(2) {
        return Err(StorageError::engine("odd-length hex payload in Qdrant"));
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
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
pub(crate) fn encode_point<T: Queryable>(row: &T) -> Result<Value, StorageError> {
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
                if let Some(num) = Number::from_f64(f) {
                    payload.insert(key, Value::Number(num));
                } else {
                    return Err(StorageError::value(EvalError::NonFiniteFloat));
                }
                payload.insert(exact_f64_key(col), exact_f64_value(f));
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
            Scalar::Timestamp(ts) | Scalar::Duration(ts) => {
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
            Scalar::Array(items) => {
                let mut arr = Vec::with_capacity(items.len());
                for item in items {
                    arr.push(encode_array_elem_json(item)?);
                }
                payload.insert(key, Value::Array(arr));
            }
            Scalar::List(_) => {
                return Err(StorageError::value(
                    "list scalar cannot be stored as a column",
                ));
            }
            Scalar::Invalid(e) => {
                return Err(StorageError::value(e));
            }
        }
    }

    Ok(json!({
        "id": uuid::Uuid::now_v7().to_string(),
        "vector": vectors,
        "payload": payload,
    }))
}

fn encode_array_elem_json(scalar: Scalar) -> Result<Value, StorageError> {
    Ok(match scalar {
        Scalar::Bool(b) => Value::Bool(b),
        Scalar::I64(n) => json!(n),
        Scalar::U64(n) => Value::String(n.to_string()),
        Scalar::F64(Real(f)) => {
            if !f.is_finite() {
                return Err(StorageError::value(EvalError::NonFiniteFloat));
            }
            exact_f64_value(f)
        }
        Scalar::Decimal(d) => Value::String(d.to_string()),
        Scalar::Str(s) => Value::String(s),
        Scalar::Sym(sym) => Value::String(sym.name().to_owned()),
        Scalar::Date(d) => json!(d),
        Scalar::Timestamp(ts) | Scalar::Duration(ts) => json!(ts),
        Scalar::Uuid(u) => Value::String(format!("{u:032x}")),
        Scalar::Invalid(e) => return Err(StorageError::value(e)),
        other => {
            return Err(StorageError::value(format!(
                "unsupported array element {:?} in Qdrant payload",
                other.kind()
            )));
        }
    })
}

fn decode_array_elem_json(
    elem_ty: linqr::entity::ArrayElemType,
    val: &Value,
    variants: &'static [&'static str],
) -> Result<Scalar, StorageError> {
    use linqr::entity::ArrayElemType as E;
    Ok(match elem_ty {
        E::Bool => Scalar::Bool(
            val.as_bool()
                .ok_or_else(|| StorageError::engine("expected bool in Qdrant array"))?,
        ),
        E::I64 => Scalar::I64(
            val.as_i64()
                .ok_or_else(|| StorageError::engine("expected i64 in Qdrant array"))?,
        ),
        E::U64 => {
            let s = val
                .as_str()
                .ok_or_else(|| StorageError::engine("expected u64 string in Qdrant array"))?;
            Scalar::U64(
                s.parse::<u64>()
                    .map_err(|_| StorageError::engine(format!("invalid u64 `{s}` in Qdrant")))?,
            )
        }
        E::F64 => {
            let s = val
                .as_str()
                .ok_or_else(|| StorageError::engine("expected f64 bits in Qdrant array"))?;
            let bits = s
                .parse::<u64>()
                .map_err(|_| StorageError::engine("invalid f64 bits in Qdrant array"))?;
            let f = f64::from_bits(bits);
            if !f.is_finite() {
                return Err(StorageError::engine("non-finite f64 in Qdrant array"));
            }
            Scalar::F64(Real(if f == 0.0 { 0.0 } else { f }))
        }
        E::Decimal => {
            let s = val
                .as_str()
                .ok_or_else(|| StorageError::engine("expected decimal string in Qdrant array"))?;
            Scalar::Decimal(
                Decimal::from_str(s)
                    .map_err(|_| StorageError::engine(format!("invalid decimal `{s}`")))?,
            )
        }
        E::Text => Scalar::Str(
            val.as_str()
                .ok_or_else(|| StorageError::engine("expected string in Qdrant array"))?
                .to_owned(),
        ),
        E::Sym => {
            let name = val
                .as_str()
                .ok_or_else(|| StorageError::engine("expected enum string in Qdrant array"))?;
            enum_value(linqr::ir::EnumMeta { variants }, name).ok_or_else(|| {
                StorageError::engine(format!("unknown enum variant {name} in Qdrant array"))
            })?
        }
        E::Date => {
            let n = val
                .as_i64()
                .ok_or_else(|| StorageError::engine("expected date int in Qdrant array"))?;
            Scalar::Date(
                i32::try_from(n)
                    .map_err(|_| StorageError::engine("date out of i32 range in Qdrant array"))?,
            )
        }
        E::Timestamp => Scalar::Timestamp(
            val.as_i64()
                .ok_or_else(|| StorageError::engine("expected timestamp int in Qdrant array"))?,
        ),
        E::Duration => Scalar::Duration(
            val.as_i64()
                .ok_or_else(|| StorageError::engine("expected duration int in Qdrant array"))?,
        ),
        E::Uuid => {
            let s = val
                .as_str()
                .ok_or_else(|| StorageError::engine("expected uuid hex in Qdrant array"))?;
            Scalar::Uuid(
                u128::from_str_radix(s, 16)
                    .map_err(|_| StorageError::engine(format!("invalid uuid `{s}`")))?,
            )
        }
        _ => {
            return Err(StorageError::engine(
                "unsupported array element type in Qdrant payload",
            ));
        }
    })
}

pub(crate) fn map_input_err(err: EvalError) -> StorageError {
    match err {
        EvalError::NonFiniteFloat | EvalError::InvalidValue(_) => StorageError::value(err),
        EvalError::UnsupportedJoin(msg) => StorageError::unsupported(msg),
        other => StorageError::Eval(other),
    }
}

/// Request the stored value and any companion used for lossless round trips.
pub(crate) fn payload_selector(input: &RelationVectorPlan) -> Value {
    if input.demanded_columns.is_empty() {
        return Value::Bool(false);
    }
    let mut keys = Vec::new();
    for &idx in &input.demanded_columns {
        let col = &input.schema.columns[idx];
        keys.push(Value::String(payload_key(col)));
        match col.ty {
            ColType::U64 => keys.push(Value::String(exact_u64_key(col))),
            ColType::F64 => keys.push(Value::String(exact_f64_key(col))),
            _ => {}
        }
    }
    Value::Array(keys)
}

pub(crate) fn decode_field<'a>(
    input: &RelationVectorPlan,
    point: &'a Value,
    idx: usize,
) -> Result<FieldValue<'a>, StorageError> {
    let payload = point.get("payload").and_then(Value::as_object);
    let col = &input.schema.columns[idx];
    let payload =
        payload.ok_or_else(|| StorageError::engine("Qdrant point missing payload object"))?;
    let val = match col.path.as_slice() {
        [key] => payload.get(*key),
        _ => payload.get(&payload_key(col)),
    }
    .unwrap_or(&Value::Null);

    if col.ty == ColType::U64
        && let Some(Value::String(s)) = payload.get(&exact_u64_key(col))
    {
        return s
            .parse::<u64>()
            .map(|v| FieldValue::owned(Scalar::U64(v)))
            .map_err(|_| StorageError::engine(format!("invalid u64 payload {s}")));
    }
    if val.is_null() {
        if !col.nullable {
            return Err(StorageError::engine(linqr::DecodeError(format!(
                "NULL stored in non-nullable Qdrant column '{}'",
                payload_key(col)
            ))));
        }
        return Ok(FieldValue::owned(Scalar::Null));
    }
    Ok(FieldValue::owned(match col.ty {
        ColType::Bool => Scalar::Bool(
            val.as_bool()
                .ok_or_else(|| StorageError::engine("expected bool in Qdrant payload"))?,
        ),
        ColType::I64 => Scalar::I64(
            val.as_i64()
                .ok_or_else(|| StorageError::engine("expected i64 in Qdrant payload"))?,
        ),
        ColType::U64 => Scalar::U64(
            val.as_u64()
                .ok_or_else(|| StorageError::engine("expected u64 in Qdrant payload"))?,
        ),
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
        ColType::Text => {
            let text = val
                .as_str()
                .ok_or_else(|| StorageError::engine("expected string in Qdrant payload"))?;
            return Ok(FieldValue::Text(text.into()));
        }
        ColType::Sym => {
            let name = val
                .as_str()
                .ok_or_else(|| StorageError::engine("expected enum string in Qdrant payload"))?;
            let variants = input.variants_for(idx);
            enum_value(linqr::ir::EnumMeta { variants }, name).ok_or_else(|| {
                StorageError::engine(format!("unknown enum variant {name} in Qdrant"))
            })?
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
        ColType::Duration => Scalar::Duration(
            val.as_i64()
                .ok_or_else(|| StorageError::engine("expected duration int in Qdrant payload"))?,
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
        ColType::Array(elem_ty) => {
            let arr = val
                .as_array()
                .ok_or_else(|| StorageError::engine("expected JSON array in Qdrant payload"))?;
            let variants = input.variants_for(idx);
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(decode_array_elem_json(elem_ty, item, variants)?);
            }
            Scalar::Array(out)
        }
        _ => {
            return Err(StorageError::engine(
                "unsupported column type in Qdrant payload",
            ));
        }
    }))
}

#[test]
fn payload_text_aliases_json_and_hex_requires_decoding() {
    use linqr::prelude::*;
    use std::borrow::Cow;
    #[derive(Queryable)]
    struct Doc {
        text: String,
        bytes: Vec<u8>,
    }
    let (tpl, _) =
        linqr_store::lower_to_physical(None, Doc::plan().all().plan(), linqr::Fetch::All).unwrap();
    let (plan, _) = linqr_store::vector::compile_cached_vector(&tpl);
    let rel = &plan.relations[0];
    let point = json!({"payload":{"text":"hello","bytes":"0041"}});
    let FieldValue::Text(Cow::Borrowed(s)) = decode_field(rel, &point, 0).unwrap() else {
        panic!()
    };
    assert!(std::ptr::eq(s, point["payload"]["text"].as_str().unwrap()));
    let FieldValue::Bytes(Cow::Owned(b)) = decode_field(rel, &point, 1).unwrap() else {
        panic!()
    };
    assert_eq!(b, [0, 65]);
}

#[test]
fn reject_null_required_payload() {
    use linqr::prelude::*;
    #[derive(Queryable)]
    struct Doc {
        score: i64,
    }
    let (tpl, _) =
        linqr_store::lower_to_physical(None, Doc::plan().all().plan(), linqr::Fetch::All).unwrap();
    let (plan, _) = linqr_store::vector::compile_cached_vector(&tpl);
    let point = json!({"payload":{"score": null}});
    assert!(decode_field(&plan.relations[0], &point, 0).is_err());
}
