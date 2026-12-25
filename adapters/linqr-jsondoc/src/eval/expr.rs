use super::*;

pub(super) struct Env<'a> {
    pub(super) params: &'a [JVal],
    pub(super) raw_params: &'a [Scalar],
    pub(super) relations: &'a [Vec<JVal>],
    pub(super) vars: Vec<(String, JVal)>,
}

impl<'a> Env<'a> {
    pub(super) fn lookup_var(&self, name: &str) -> Option<&JVal> {
        self.vars
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
    }

    pub(super) fn param(&self, id: ParamId) -> Result<&JVal, StorageError> {
        self.params
            .get(id.0 as usize)
            .ok_or_else(|| StorageError::value(format!("missing parameter {}", id.0)))
    }

    pub(super) fn regex_str(&self, id: ParamId, kind: &str) -> Result<&str, StorageError> {
        match self.raw_params.get(id.0 as usize) {
            Some(Scalar::Str(s)) => Ok(s.as_str()),
            _ => Err(StorageError::value(format!(
                "a {kind} parameter must be a string"
            ))),
        }
    }
}

pub(super) fn eval_literal(val: &DocVal, env: &Env<'_>) -> Result<JVal, StorageError> {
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
        DocVal::Arr(items) => JVal::Arr(
            items
                .iter()
                .map(|i| eval_literal(i, env))
                .collect::<Result<_, _>>()?,
        ),
        DocVal::Doc(pairs) => {
            let mut entries = Vec::with_capacity(pairs.len());
            for (k, v) in pairs {
                entries.push((k.as_ref().to_owned(), eval_literal(v, env)?));
            }
            JVal::Obj(entries)
        }
    })
}

pub(super) fn eval_agg(expr: &DocVal, doc: &JVal, env: &mut Env<'_>) -> Result<JVal, StorageError> {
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
                if matches!(var_path, "KEEP" | "PRUNE") {
                    return Ok(JVal::Str(s.clone()));
                }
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

pub(super) fn truthy(v: &JVal) -> bool {
    match v {
        JVal::Missing | JVal::Null | JVal::Bool(false) => false,
        JVal::I64(0) | JVal::U64(0) => false,
        JVal::F64(x) if *x == 0.0 || x.is_nan() => false,
        JVal::Decimal(d) if d.is_zero() => false,
        _ => true,
    }
}

pub(super) fn as_arr(v: &DocVal) -> Result<&[DocVal], StorageError> {
    match v {
        DocVal::Arr(items) => Ok(items),
        other => Err(StorageError::engine(format!(
            "expected array operand, got {other:?}"
        ))),
    }
}

pub(super) fn as_doc(v: &DocVal) -> Result<&[(Cow<'static, str>, DocVal)], StorageError> {
    match v {
        DocVal::Doc(pairs) => Ok(pairs),
        other => Err(StorageError::engine(format!(
            "expected document operand, got {other:?}"
        ))),
    }
}

pub(super) fn doc_get<'a>(
    pairs: &'a [(Cow<'static, str>, DocVal)],
    key: &str,
) -> Result<&'a DocVal, StorageError> {
    pairs
        .iter()
        .find(|(k, _)| k.as_ref() == key)
        .map(|(_, v)| v)
        .ok_or_else(|| StorageError::engine(format!("missing required key `{key}`")))
}

pub(super) fn eval_agg_op(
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
                return Err(StorageError::engine(
                    "invalid operands for exact decimal arithmetic",
                ));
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
                            return Err(StorageError::engine("vector coordinate must be numeric"));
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
                            Decimal::try_new(q, place as u8)
                                .ok_or(EvalError::ArithmeticOverflow)?,
                        ))
                    } else {
                        Ok(JVal::Decimal(Decimal::ZERO))
                    }
                }
                JVal::DecDiv {
                    trunc_i128,
                    approx_f64,
                } => {
                    if place == 0 {
                        Ok(
                            Decimal::try_new(trunc_i128, 0)
                                .map_or(JVal::DecOverflow, JVal::Decimal),
                        )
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
                    let f = other.as_f64().ok_or_else(|| {
                        StorageError::engine(format!("cannot $toDouble {other:?}"))
                    })?;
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
                JVal::Str(s) => {
                    JVal::Decimal(Decimal::from_str(&s).map_err(|e| {
                        StorageError::engine(format!("invalid $toDecimal `{s}`: {e}"))
                    })?)
                }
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
                (JVal::Str(s), DocVal::SuffixRegex(p)) => s.ends_with(env.regex_str(*p, "suffix")?),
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
                return Err(StorageError::engine(
                    "$indexOfArray first operand must be an array",
                ));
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
        "$size" => {
            let v = eval_agg(arg, doc, env)?;
            let JVal::Arr(list) = v else {
                return Err(StorageError::engine("$size expects an array"));
            };
            Ok(JVal::I64(list.len() as i64))
        }
        "$map" => {
            let pairs = as_doc(arg)?;
            let input = eval_agg(doc_get(pairs, "input")?, doc, env)?;
            if input.is_null_or_missing() {
                return Ok(JVal::Null);
            }
            let JVal::Arr(items) = input else {
                return Err(StorageError::engine("$map input must be an array"));
            };
            let var_name = match pairs.iter().find(|(k, _)| k.as_ref() == "as") {
                Some((_, v)) => match eval_literal(v, env)? {
                    JVal::Str(s) => s,
                    _ => return Err(StorageError::engine("$map `as` must be a string")),
                },
                None => "this".to_owned(),
            };
            let in_expr = doc_get(pairs, "in")?;
            let mut out = Vec::with_capacity(items.len());
            for elem in items {
                let prev_len = env.vars.len();
                env.vars.push((var_name.clone(), elem));
                let val = eval_agg(in_expr, doc, env);
                env.vars.truncate(prev_len);
                out.push(val?);
            }
            Ok(JVal::Arr(out))
        }
        "$anyElementTrue" => {
            let items = as_arr(arg)?;
            if items.len() != 1 {
                return Err(StorageError::engine("$anyElementTrue expects 1 operand"));
            }
            let JVal::Arr(list) = eval_agg(&items[0], doc, env)? else {
                return Err(StorageError::engine("$anyElementTrue expects an array"));
            };
            Ok(JVal::Bool(list.iter().any(truthy)))
        }
        "$allElementsTrue" => {
            let items = as_arr(arg)?;
            if items.len() != 1 {
                return Err(StorageError::engine("$allElementsTrue expects 1 operand"));
            }
            let JVal::Arr(list) = eval_agg(&items[0], doc, env)? else {
                return Err(StorageError::engine("$allElementsTrue expects an array"));
            };
            Ok(JVal::Bool(list.iter().all(truthy)))
        }
        "$slice" => {
            let items = as_arr(arg)?;
            let JVal::Arr(list) = eval_agg(&items[0], doc, env)? else {
                return Ok(JVal::Null);
            };
            match items.len() {
                2 => {
                    let n = eval_agg(&items[1], doc, env)?
                        .as_i128()
                        .ok_or_else(|| StorageError::engine("$slice count must be an integer"))?;
                    if n >= 0 {
                        let count = usize::try_from(n).unwrap_or(usize::MAX).min(list.len());
                        Ok(JVal::Arr(list.into_iter().take(count).collect()))
                    } else {
                        let count = usize::try_from(n.saturating_neg())
                            .unwrap_or(usize::MAX)
                            .min(list.len());
                        let start = list.len() - count;
                        Ok(JVal::Arr(list.into_iter().skip(start).collect()))
                    }
                }
                3 => {
                    let pos = eval_agg(&items[1], doc, env)?.as_i128().ok_or_else(|| {
                        StorageError::engine("$slice position must be an integer")
                    })?;
                    let n = eval_agg(&items[2], doc, env)?
                        .as_i128()
                        .ok_or_else(|| StorageError::engine("$slice count must be an integer"))?;
                    let start = if pos >= 0 {
                        usize::try_from(pos).unwrap_or(usize::MAX).min(list.len())
                    } else {
                        let back = usize::try_from(pos.saturating_neg()).unwrap_or(usize::MAX);
                        list.len().saturating_sub(back)
                    };
                    let count = if n <= 0 {
                        0
                    } else {
                        usize::try_from(n).unwrap_or(usize::MAX)
                    };
                    Ok(JVal::Arr(
                        list.into_iter().skip(start).take(count).collect(),
                    ))
                }
                _ => Err(StorageError::engine("$slice expects 2 or 3 arguments")),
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

pub(super) fn try_convert_long(v: &JVal) -> Option<i64> {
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

pub(super) fn to_long_val(v: JVal) -> Result<JVal, StorageError> {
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
                Err(StorageError::engine(
                    "invalid numeric column value in aggregate",
                ))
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

pub(super) fn eval_arith(op: &str, l: JVal, r: JVal) -> Result<JVal, StorageError> {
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
            _ => {
                return Err(StorageError::engine(format!(
                    "unsupported decimal op `{op}`"
                )));
            }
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

pub(super) fn eval_match(
    matcher: &DocVal,
    doc: &JVal,
    env: &mut Env<'_>,
) -> Result<bool, StorageError> {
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

pub(super) fn eval_field_predicate(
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
