use crate::codec::{exact_f64_key, exact_f64_value, exact_u64_key, payload_key};
use linqr::entity::{ColType, ColumnDef, Schema};
use linqr::ir::{ParamId, Real, Scalar};
use linqr_store::vector::VectorFilter;
use serde_json::{Map, Value, json};

/// Result of translating a [`VectorFilter`] into a Qdrant JSON filter object.
pub(crate) struct CompiledQdrantFilter {
    /// Qdrant filter JSON (always a sound superset of the LinqR predicate).
    pub(crate) filter: Option<Value>,
    /// True when the Qdrant filter matches the exact LinqR filter with zero residual filtering needed.
    pub(crate) exact: bool,
}

fn wrap_as_filter(cond: Value) -> Value {
    if let Value::Object(ref map) = cond
        && (map.contains_key("must") || map.contains_key("should") || map.contains_key("must_not"))
    {
        return cond;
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

fn match_key(col: &ColumnDef) -> String {
    match col.ty {
        ColType::U64 => exact_u64_key(col),
        ColType::F64 => exact_f64_key(col),
        _ => payload_key(col),
    }
}

fn match_value_for_col(col: &ColumnDef, scalar: &Scalar) -> Option<Value> {
    match (col.ty, scalar) {
        (ColType::Bool, Scalar::Bool(b)) => Some(Value::Bool(*b)),
        (ColType::I64, Scalar::I64(n)) => Some(json!(*n)),
        (ColType::U64, Scalar::U64(n)) => Some(Value::String(n.to_string())),
        (ColType::Text, Scalar::Str(s)) => Some(Value::String(s.clone())),
        (ColType::Sym, Scalar::Sym(sym)) => Some(Value::String(sym.name().to_owned())),
        (ColType::Date, Scalar::Date(d)) => Some(json!(*d)),
        (ColType::Timestamp, Scalar::Timestamp(ts)) => Some(json!(*ts)),
        (ColType::Duration, Scalar::Duration(us)) => Some(json!(*us)),
        (ColType::Uuid, Scalar::Uuid(u)) => Some(Value::String(format!("{u:032x}"))),
        (ColType::F64, Scalar::F64(Real(f))) if f.is_finite() => Some(exact_f64_value(*f)),
        _ => None,
    }
}

fn range_number_for_col(col: &ColumnDef, scalar: &Scalar) -> Option<Value> {
    match (col.ty, scalar) {
        (ColType::I64, Scalar::I64(n)) => Some(json!(*n)),
        (ColType::Date, Scalar::Date(d)) => Some(json!(*d)),
        (ColType::Timestamp, Scalar::Timestamp(ts)) => Some(json!(*ts)),
        (ColType::Duration, Scalar::Duration(us)) => Some(json!(*us)),
        _ => None,
    }
}

fn get_param(params: &[Scalar], pid: ParamId) -> Option<&Scalar> {
    params.get(pid.0 as usize)
}

fn null_test(col: &ColumnDef, negated: bool) -> Value {
    // Null unsigned values have no exact payload, unlike the signed key
    // which is also null on overflow. `is_empty` covers missing and null.
    let condition = if col.ty == ColType::U64 {
        json!({ "is_empty": { "key": match_key(col) } })
    } else {
        json!({ "is_null": { "key": payload_key(col) } })
    };
    if negated {
        json!({ "must_not": [condition] })
    } else {
        condition
    }
}

fn translate_node(schema: &Schema, node: &VectorFilter, params: &[Scalar]) -> Option<Value> {
    match node {
        VectorFilter::AlwaysFalse => Some(json!({"has_id": []})),
        VectorFilter::BoolEq(fid, expected) => {
            let col = schema.col(*fid);
            Some(json!({
                "key": payload_key(col),
                "match": { "value": expected }
            }))
        }
        VectorFilter::IsNull(fid) => Some(null_test(schema.col(*fid), false)),
        VectorFilter::IsNotNull(fid) => Some(null_test(schema.col(*fid), true)),
        VectorFilter::Eq(fid, pid) => {
            let col = schema.col(*fid);
            let param = get_param(params, *pid)?;
            if matches!(param, Scalar::Null) {
                // Non-nullable comparison against NULL is always false; let fused evaluator handle.
                return None;
            }
            let mv = match_value_for_col(col, param)?;
            Some(json!({
                "key": match_key(col),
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
            let key = match_key(col);
            let not_eq = json!({
                "must_not": [{
                    "key": key,
                    "match": { "value": mv }
                }]
            });
            if col.nullable {
                Some(json!({
                    "must": [null_test(col, true), not_eq]
                }))
            } else {
                Some(not_eq)
            }
        }
        VectorFilter::EqNullable(fid, pid) => {
            let col = schema.col(*fid);
            let param = get_param(params, *pid)?;
            let key = match_key(col);
            if matches!(param, Scalar::Null) {
                Some(null_test(col, false))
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
            let key = match_key(col);
            if matches!(param, Scalar::Null) {
                Some(null_test(col, true))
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
                "key": match_key(col),
                "range": Value::Object(range),
            }))
        }
        VectorFilter::InSet(fid, pid) => {
            let col = schema.col(*fid);
            let Scalar::List(items) = get_param(params, *pid)? else {
                return None;
            };
            // Qdrant `match.any` accepts integer or keyword string arrays (not bools/floats).
            if col.ty == ColType::Bool {
                return None;
            }
            let key = match_key(col);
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
                branches.push(null_test(col, false));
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
