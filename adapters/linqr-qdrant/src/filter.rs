use crate::codec::payload_key;
use linqr::entity::{ColType, ColumnDef, Schema};
use linqr::ir::{ParamId, Real, Scalar};
use linqr_store::vector::VectorFilter;
use serde_json::{json, Map, Number, Value};

/// Result of translating a [`VectorFilter`] into a Qdrant JSON filter object.
pub(crate) struct CompiledQdrantFilter {
    /// Qdrant filter JSON (always a sound superset of the LinqR predicate).
    pub(crate) filter: Option<Value>,
    /// True when the Qdrant filter matches the exact LinqR filter with zero residual filtering needed.
    pub(crate) exact: bool,
}

fn wrap_as_filter(cond: Value) -> Value {
    if let Value::Object(ref map) = cond {
        if map.contains_key("must") || map.contains_key("should") || map.contains_key("must_not") {
            return cond;
        }
    }
    json!({ "must": [cond] })
}

pub(crate) fn compile_qdrant_filter(
    schema: &Schema,
    vf: Option<&VectorFilter>,
    params: &[Scalar],
) -> CompiledQdrantFilter {
    let Some(vf) = vf else {
        return CompiledQdrantFilter {
            filter: None,
            exact: true,
        };
    };
    match translate_node(schema, vf, params) {
        Some(f) => CompiledQdrantFilter {
            filter: Some(wrap_as_filter(f)),
            exact: true,
        },
        None => {
            // If a top-level `And` has partially translatable conjuncts, keep the translatable
            // subset as a sound pre-filter and mark `exact = false`.
            if let VectorFilter::And(items) = vf {
                let mut must = Vec::new();
                for item in items {
                    if let Some(sub) = translate_node(schema, item, params) {
                        must.push(sub);
                    }
                }
                let filter = if must.is_empty() {
                    None
                } else {
                    Some(json!({ "must": must }))
                };
                return CompiledQdrantFilter {
                    filter,
                    exact: false,
                };
            }
            CompiledQdrantFilter {
                filter: None,
                exact: false,
            }
        }
    }
}

fn match_value_for_col(col: &ColumnDef, scalar: &Scalar) -> Option<Value> {
    match (col.ty, scalar) {
        (ColType::Bool, Scalar::Bool(b)) => Some(Value::Bool(*b)),
        (ColType::I64, Scalar::I64(n)) => Some(json!(*n)),
        (ColType::U64, Scalar::U64(n)) => i64::try_from(*n).ok().map(|s| json!(s)),
        (ColType::Text, Scalar::Str(s)) => Some(Value::String(s.clone())),
        (ColType::Sym, Scalar::Sym(sym)) => Some(Value::String(sym.name().to_owned())),
        (ColType::Date, Scalar::Date(d)) => Some(json!(*d)),
        (ColType::Timestamp, Scalar::Timestamp(ts)) => Some(json!(*ts)),
        (ColType::Uuid, Scalar::Uuid(u)) => Some(Value::String(format!("{u:032x}"))),
        // Qdrant `match` does not support floating-point equality directly.
        _ => None,
    }
}

fn range_number_for_col(col: &ColumnDef, scalar: &Scalar) -> Option<Value> {
    match (col.ty, scalar) {
        (ColType::I64, Scalar::I64(n)) => Some(json!(*n)),
        (ColType::U64, Scalar::U64(n)) => i64::try_from(*n).ok().map(|s| json!(s)),
        (ColType::Date, Scalar::Date(d)) => Some(json!(*d)),
        (ColType::Timestamp, Scalar::Timestamp(ts)) => Some(json!(*ts)),
        (ColType::F64, Scalar::F64(Real(f))) if f.is_finite() => {
            let canon = if *f == 0.0 { 0.0 } else { *f };
            Number::from_f64(canon).map(Value::Number)
        }
        _ => None,
    }
}

fn get_param(params: &[Scalar], pid: ParamId) -> Option<&Scalar> {
    params.get(pid.0 as usize)
}

fn is_null_cond(key: &str) -> Value {
    json!({ "is_null": { "key": key } })
}

fn is_not_null_cond(key: &str) -> Value {
    json!({ "must_not": [{ "is_null": { "key": key } }] })
}

fn translate_node(schema: &Schema, node: &VectorFilter, params: &[Scalar]) -> Option<Value> {
    match node {
        VectorFilter::BoolEq(fid, expected) => {
            let col = schema.col(*fid);
            Some(json!({
                "key": payload_key(col),
                "match": { "value": expected }
            }))
        }
        VectorFilter::IsNull(fid) => Some(is_null_cond(&payload_key(schema.col(*fid)))),
        VectorFilter::IsNotNull(fid) => Some(is_not_null_cond(&payload_key(schema.col(*fid)))),
        VectorFilter::Eq(fid, pid) => {
            let col = schema.col(*fid);
            let param = get_param(params, *pid)?;
            if matches!(param, Scalar::Null) {
                // Non-nullable comparison against NULL is always false; let fused evaluator handle.
                return None;
            }
            let mv = match_value_for_col(col, param)?;
            Some(json!({
                "key": payload_key(col),
                "match": { "value": mv }
            }))
        }
        VectorFilter::Ne(fid, pid) => {
            let col = schema.col(*fid);
            let param = get_param(params, *pid)?;
            if matches!(param, Scalar::Null) {
                return None;
            }
            let mv = match_value_for_col(col, param)?;
            let key = payload_key(col);
            let not_eq = json!({
                "must_not": [{
                    "key": key,
                    "match": { "value": mv }
                }]
            });
            if col.nullable {
                Some(json!({
                    "must": [is_not_null_cond(&key), not_eq]
                }))
            } else {
                Some(not_eq)
            }
        }
        VectorFilter::EqNullable(fid, pid) => {
            let col = schema.col(*fid);
            let param = get_param(params, *pid)?;
            let key = payload_key(col);
            if matches!(param, Scalar::Null) {
                Some(is_null_cond(&key))
            } else {
                let mv = match_value_for_col(col, param)?;
                Some(json!({
                    "key": key,
                    "match": { "value": mv }
                }))
            }
        }
        VectorFilter::NeNullable(fid, pid) => {
            let col = schema.col(*fid);
            let param = get_param(params, *pid)?;
            let key = payload_key(col);
            if matches!(param, Scalar::Null) {
                Some(is_not_null_cond(&key))
            } else {
                let mv = match_value_for_col(col, param)?;
                Some(json!({
                    "must_not": [{
                        "key": key,
                        "match": { "value": mv }
                    }]
                }))
            }
        }
        VectorFilter::Lt(fid, pid)
        | VectorFilter::Le(fid, pid)
        | VectorFilter::Gt(fid, pid)
        | VectorFilter::Ge(fid, pid) => {
            let col = schema.col(*fid);
            let param = get_param(params, *pid)?;
            let num = range_number_for_col(col, param)?;
            let range_key = match node {
                VectorFilter::Lt(..) => "lt",
                VectorFilter::Le(..) => "lte",
                VectorFilter::Gt(..) => "gt",
                VectorFilter::Ge(..) => "gte",
                _ => unreachable!(),
            };
            let mut range = Map::new();
            range.insert(range_key.to_owned(), num);
            Some(json!({
                "key": payload_key(col),
                "range": Value::Object(range),
            }))
        }
        VectorFilter::InSet(fid, pid) => {
            let col = schema.col(*fid);
            let Scalar::List(items) = get_param(params, *pid)? else {
                return None;
            };
            // Qdrant `match.any` accepts integer or keyword string arrays (not bools/floats).
            if matches!(col.ty, ColType::Bool | ColType::F64) {
                return None;
            }
            let key = payload_key(col);
            let mut has_null = false;
            let mut values = Vec::new();
            for item in items {
                if matches!(item, Scalar::Null) {
                    has_null = true;
                } else {
                    values.push(match_value_for_col(col, item)?);
                }
            }
            let mut branches = Vec::new();
            if !values.is_empty() {
                branches.push(json!({
                    "key": key,
                    "match": { "any": values }
                }));
            }
            if has_null {
                branches.push(is_null_cond(&key));
            }
            match branches.len() {
                0 => None,
                1 => branches.into_iter().next(),
                _ => Some(json!({ "should": branches })),
            }
        }
        VectorFilter::And(items) => {
            let mut must = Vec::with_capacity(items.len());
            for item in items {
                must.push(translate_node(schema, item, params)?);
            }
            Some(json!({ "must": must }))
        }
        VectorFilter::Or(items) => {
            let mut should = Vec::with_capacity(items.len());
            for item in items {
                should.push(translate_node(schema, item, params)?);
            }
            Some(json!({ "should": should }))
        }
    }
}
