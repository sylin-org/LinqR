use super::*;

#[derive(Clone, Debug)]
pub(super) enum JVal {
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
    pub(super) fn is_null_or_missing(&self) -> bool {
        matches!(self, JVal::Null | JVal::Missing)
    }

    pub(super) fn as_obj(&self) -> Option<&[(String, JVal)]> {
        match self {
            JVal::Obj(entries) => Some(entries),
            _ => None,
        }
    }

    pub(super) fn as_obj_mut(&mut self) -> Option<&mut Vec<(String, JVal)>> {
        match self {
            JVal::Obj(entries) => Some(entries),
            _ => None,
        }
    }

    pub(super) fn get_field(&self, key: &str) -> Option<&JVal> {
        self.as_obj()?
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    pub(super) fn set_field(&mut self, key: String, val: JVal) {
        if let Some(entries) = self.as_obj_mut() {
            if let Some((_, existing)) = entries.iter_mut().find(|(k, _)| *k == key) {
                *existing = val;
            } else {
                entries.push((key, val));
            }
        }
    }

    pub(super) fn remove_field(&mut self, key: &str) {
        if let Some(entries) = self.as_obj_mut() {
            entries.retain(|(k, _)| k != key);
        }
    }

    pub(super) fn bson_type(&self) -> &'static str {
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

    pub(super) fn as_i128(&self) -> Option<i128> {
        match self {
            JVal::I64(n) => Some(i128::from(*n)),
            JVal::U64(n) => Some(i128::from(*n)),
            _ => None,
        }
    }

    pub(super) fn as_f64(&self) -> Option<f64> {
        match self {
            JVal::I64(n) => Some(*n as f64),
            JVal::U64(n) => Some(*n as f64),
            JVal::F64(x) => Some(*x),
            JVal::Decimal(d) => Some(d.to_f64_lossy()),
            JVal::DecDiv { approx_f64, .. } => Some(*approx_f64),
            _ => None,
        }
    }

    pub(super) fn as_decimal(&self) -> Option<Decimal> {
        match self {
            JVal::Decimal(d) => Some(*d),
            JVal::I64(n) => Some(Decimal::from_i64(*n)),
            JVal::U64(n) => Decimal::try_new(i128::from(*n), 0),
            _ => None,
        }
    }
}

pub(super) fn from_json(v: &Value) -> Result<JVal, StorageError> {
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
                let d = Decimal::from_str(dec).map_err(|e| {
                    StorageError::engine(format!("invalid stored decimal `{dec}`: {e}"))
                })?;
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

pub(super) fn to_json(v: JVal) -> Result<Value, StorageError> {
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

pub(super) fn scalar_to_jval(s: &Scalar) -> Result<JVal, StorageError> {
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
        Scalar::Timestamp(micros) | Scalar::Duration(micros) => JVal::I64(*micros),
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
        Scalar::List(items) | Scalar::Array(items) => {
            JVal::Arr(items.iter().map(scalar_to_jval).collect::<Result<_, _>>()?)
        }
        Scalar::Invalid(err) => return Err(StorageError::value(err.clone())),
    })
}

pub(super) fn lookup_path<'a>(root: &'a JVal, path: &str) -> &'a JVal {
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
pub(super) struct JValKey(pub(super) JVal);

impl PartialEq for JValKey {
    fn eq(&self, other: &Self) -> bool {
        jval_eq(&self.0, &other.0)
    }
}

impl Eq for JValKey {}

pub(super) fn hash_jval<H: Hasher>(v: &JVal, state: &mut H) {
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

pub(super) fn jval_eq(a: &JVal, b: &JVal) -> bool {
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

pub(super) fn num_cmp(a: &JVal, b: &JVal) -> Option<Ordering> {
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
pub(super) fn value_cmp(a: &JVal, b: &JVal) -> Option<Ordering> {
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
pub(super) fn expr_cmp(a: &JVal, b: &JVal) -> Option<Ordering> {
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

pub(super) fn sort_cmp(a: &JVal, b: &JVal) -> Ordering {
    expr_cmp(a, b).unwrap_or(Ordering::Equal)
}
