//! An in-process document-tree provider for `linqr`.
//!
//! Documents are `serde_json::Value` trees (a nested `1:1` struct is a nested object, an enum is
//! its variant name). `JsonDocCompiler` lowers the same value-free `PhysicalTemplate` the SQLite
//! compiler takes into a declarative, Mongo-style pipeline of stages over dotted paths; a small
//! interpreter runs that pipeline. Nothing here goes through SQL, flat columns or the reference
//! evaluator, so agreement with them is evidence about the template, not about shared code.

use linqr_storage::*;
use linqr::query::IntoFilter;
use linqr::{LinqSource, Plan, Queryable};

/// Why this adapter declines a query or a value. These are facts about this engine. One travels
/// inside a `StorageError` as its source: `error.reason::<JsonDocRefusal>()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsonDocRefusal {
    CheckedSum,
    /// JSON has no NaN and no infinity.
    NonFiniteFloat,
}

impl std::fmt::Display for JsonDocRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CheckedSum => f.write_str("checked sum is not supported by this adapter"),
            JsonDocRefusal::NonFiniteFloat => f.write_str("JSON has no NaN and no infinity"),
        }
    }
}
impl std::error::Error for JsonDocRefusal {}
use std::future::{ready, Ready};
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::marker::PhantomData;
use std::sync::Arc;

/// An expression over one document. Holds paths, operators and parameter slots, never a value.
#[derive(Clone, Debug, PartialEq)]
pub enum DocExpr {
    Const(bool),
    /// Dotted path from the document root (`meta.priority`). A missing field reads as null.
    Path(String),
    Param(ParamId),
    Not(Box<DocExpr>),
    And(Vec<DocExpr>),
    Or(Vec<DocExpr>),
    /// Two-valued: a null operand makes any comparison false.
    Cmp(CmpOp, Box<DocExpr>, Box<DocExpr>),
    Arith(ArithOp, Box<DocExpr>, Box<DocExpr>),
    IsNull(Box<DocExpr>),
    /// Null-safe equality: `null == null` is true.
    NullSafeEq(Box<DocExpr>, Box<DocExpr>),
    IfNull(Box<DocExpr>, Box<DocExpr>),
    Trim(Box<DocExpr>),
    ByteLen(Box<DocExpr>),
    CharCount(Box<DocExpr>),
    StartsWith(Box<DocExpr>, ParamId),
    In(Box<DocExpr>, ParamId),
    Switch { branches: Vec<(DocExpr, DocExpr)>, default: Box<DocExpr> },
    /// Declaration-order rank of an enum stored as its variant name.
    Rank(Box<DocExpr>, &'static [&'static str]),
}

#[derive(Clone, Debug, PartialEq)]
pub enum DocStage {
    Match(DocExpr),
    /// Stable, multi-key, nulls first ascending.
    Sort(Vec<(DocExpr, SortDir)>),
    Skip(usize),
    Limit(usize),
    Project(Vec<DocExpr>),
    Count,
    Exists,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JsonDocArtifact {
    pub stages: Vec<DocStage>,
    /// The type of each projected value, to decode what the documents hold.
    pub outputs: Vec<ValueType>,
}

pub struct JsonDocCompiler;

impl JsonDocCompiler {
    fn expr(tpl: &PhysicalTemplate, id: ExprId) -> DocExpr {
        let e = |x: &ExprId| Box::new(Self::expr(tpl, *x));
        let path = |f: &FieldId| DocExpr::Path(tpl.schema.col(*f).path.join("."));
        match tpl.node(id) {
            ExprNode::ConstBool(b) => DocExpr::Const(*b),
            ExprNode::Field(f) => path(f),
            ExprNode::Param(p) => DocExpr::Param(*p),
            ExprNode::Not(x) => DocExpr::Not(e(x)),
            ExprNode::And(v) => DocExpr::And(v.iter().map(|x| Self::expr(tpl, *x)).collect()),
            ExprNode::Or(v) => DocExpr::Or(v.iter().map(|x| Self::expr(tpl, *x)).collect()),
            ExprNode::Cmp(op, l, r) => {
                if matches!(op, CmpOp::Eq | CmpOp::Ne) {
                    DocExpr::Cmp(*op, e(l), e(r))
                } else {
                    DocExpr::Cmp(*op, Box::new(Self::ranked(tpl, *l)), Box::new(Self::ranked(tpl, *r)))
                }
            }
            ExprNode::Arith(op, l, r) => DocExpr::Arith(*op, e(l), e(r)),
            ExprNode::IsNull(x) => DocExpr::IsNull(e(x)),
            ExprNode::IsNotNull(x) => DocExpr::Not(Box::new(DocExpr::IsNull(e(x)))),
            ExprNode::EqNullable(l, r) => DocExpr::NullSafeEq(e(l), e(r)),
            ExprNode::NeNullable(l, r) => DocExpr::Not(Box::new(DocExpr::NullSafeEq(e(l), e(r)))),
            ExprNode::Coalesce(l, r) => DocExpr::IfNull(e(l), e(r)),
            ExprNode::Trim(x) => DocExpr::Trim(e(x)),
            ExprNode::ByteLen(x) => DocExpr::ByteLen(e(x)),
            ExprNode::CharCount(x) => DocExpr::CharCount(e(x)),
            ExprNode::StartsWith(x, p) => DocExpr::StartsWith(e(x), *p),
            ExprNode::InSet(f, p) => DocExpr::In(Box::new(path(f)), *p),
            ExprNode::CaseWhen { arms, else_expr } => DocExpr::Switch {
                branches: arms.iter().map(|(c, v)| (Self::expr(tpl, *c), Self::expr(tpl, *v))).collect(),
                default: e(else_expr),
            },
        }
    }

    /// An enum-typed expression as its declaration rank, wherever order matters.
    fn ranked(tpl: &PhysicalTemplate, id: ExprId) -> DocExpr {
        let inner = Self::expr(tpl, id);
        match tpl.ty(id).enum_meta().map(|m| m.variants) {
            Some(variants) => DocExpr::Rank(Box::new(inner), variants),
            None => inner,
        }
    }
}

impl PlanCompiler for JsonDocCompiler {
    type Artifact = JsonDocArtifact;
    type Refusal = JsonDocRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<JsonDocArtifact, JsonDocRefusal> {
        let mut stages = Vec::new();
        // The template's blocks are already a linear pipeline: each becomes match, sort, window.
        for b in &tpl.blocks {
            if let Some(f) = b.filter {
                stages.push(DocStage::Match(Self::expr(tpl, f)));
            }
            if let PhysicalOrdering::By(keys) = &b.ordering {
                stages.push(DocStage::Sort(keys.iter().map(|k| (Self::ranked(tpl, k.expr), k.dir)).collect()));
            }
            match b.window {
                PhysicalWindow::Unbounded => {}
                PhysicalWindow::Empty => stages.push(DocStage::Limit(0)),
                PhysicalWindow::Take(n) => stages.push(DocStage::Limit(n.get())),
                PhysicalWindow::Offset { skip, take } => {
                    stages.push(DocStage::Skip(skip.get()));
                    if let Some(t) = take {
                        stages.push(DocStage::Limit(t.get()));
                    }
                }
            }
        }
        match &tpl.demand {
            TerminalDemand::Rows(ProjectionShape::Exprs(es)) | TerminalDemand::First(ProjectionShape::Exprs(es)) => {
                stages.push(DocStage::Project(es.iter().map(|x| Self::expr(tpl, *x)).collect()));
            }
            TerminalDemand::Rows(_) | TerminalDemand::First(_) => {} // the whole document
            TerminalDemand::Sum { .. } | TerminalDemand::Summary { .. } => return Err(JsonDocRefusal::CheckedSum),
            TerminalDemand::Count => stages.push(DocStage::Count),
            TerminalDemand::Exists => stages.push(DocStage::Exists),
        }
        Ok(JsonDocArtifact { stages, outputs: tpl.output_types() })
    }
}

impl DocExpr {
    /// Mongo-style rendering, for inspection and tests. `{"$param": n}` is an unbound slot.
    pub fn to_json(&self) -> Value {
        let two = |op: &str, l: &DocExpr, r: &DocExpr| json!({ op: [l.to_json(), r.to_json()] });
        match self {
            DocExpr::Const(b) => json!(b),
            DocExpr::Path(p) => json!(format!("${p}")),
            DocExpr::Param(p) => json!({ "$param": p.0 }),
            DocExpr::Not(x) => json!({ "$not": [x.to_json()] }),
            DocExpr::And(v) => json!({ "$and": v.iter().map(DocExpr::to_json).collect::<Vec<_>>() }),
            DocExpr::Or(v) => json!({ "$or": v.iter().map(DocExpr::to_json).collect::<Vec<_>>() }),
            DocExpr::Cmp(op, l, r) => two(
                match op {
                    CmpOp::Eq => "$eq",
                    CmpOp::Ne => "$ne",
                    CmpOp::Lt => "$lt",
                    CmpOp::Le => "$lte",
                    CmpOp::Gt => "$gt",
                    CmpOp::Ge => "$gte",
                },
                l,
                r,
            ),
            DocExpr::Arith(op, l, r) => two(
                match op {
                    ArithOp::Add => "$add",
                    ArithOp::Sub => "$subtract",
                    ArithOp::Mul => "$multiply",
                    ArithOp::Div => "$divide",
                },
                l,
                r,
            ),
            DocExpr::IsNull(x) => json!({ "$isNull": [x.to_json()] }),
            DocExpr::NullSafeEq(l, r) => two("$nullSafeEq", l, r),
            DocExpr::IfNull(l, r) => two("$ifNull", l, r),
            DocExpr::Trim(x) => json!({ "$trim": { "input": x.to_json(), "chars": " " } }),
            DocExpr::ByteLen(x) => json!({ "$strLenBytes": x.to_json() }),
            DocExpr::CharCount(x) => json!({ "$strLenCP": x.to_json() }),
            DocExpr::StartsWith(x, p) => json!({ "$startsWith": [x.to_json(), { "$param": p.0 }] }),
            DocExpr::In(x, p) => json!({ "$in": [x.to_json(), { "$param": p.0 }] }),
            DocExpr::Switch { branches, default } => json!({ "$switch": {
                "branches": branches.iter().map(|(c, v)| json!({ "case": c.to_json(), "then": v.to_json() })).collect::<Vec<_>>(),
                "default": default.to_json(),
            } }),
            DocExpr::Rank(x, variants) => json!({ "$indexOfArray": [variants, x.to_json()] }),
        }
    }
}

impl JsonDocArtifact {
    pub fn to_json(&self) -> Value {
        Value::Array(
            self.stages
                .iter()
                .map(|s| match s {
                    DocStage::Match(e) => json!({ "$match": { "$expr": e.to_json() } }),
                    DocStage::Sort(keys) => json!({ "$sort": keys.iter().map(|(e, d)| json!({
                        "by": e.to_json(), "dir": if *d == SortDir::Asc { 1 } else { -1 },
                    })).collect::<Vec<_>>() }),
                    DocStage::Skip(n) => json!({ "$skip": n }),
                    DocStage::Limit(n) => json!({ "$limit": n }),
                    DocStage::Project(es) => json!({ "$project": es.iter().map(DocExpr::to_json).collect::<Vec<_>>() }),
                    DocStage::Count => json!({ "$count": "n" }),
                    DocStage::Exists => json!({ "$exists": true }),
                })
                .collect(),
        )
    }
}

static DOC_CACHE: ArtifactCache<JsonDocArtifact> = ArtifactCache::new();

/// Returns the compiled pipeline and whether it was a cache hit.
pub fn compile_cached_jsondoc(tpl: &PhysicalTemplate) -> Result<(Arc<JsonDocArtifact>, bool), JsonDocRefusal> {
    DOC_CACHE.get_or_compile::<JsonDocCompiler>(tpl)
}

// ============================================================================
// Pipeline interpreter
// ============================================================================

fn int(v: &Value) -> Option<i128> {
    v.as_i64().map(i128::from).or_else(|| v.as_u64().map(i128::from))
}

fn value_eq(a: &Value, b: &Value) -> bool {
    match (int(a), int(b)) {
        (Some(x), Some(y)) => x == y,
        _ if a.is_number() && b.is_number() => a.as_f64() == b.as_f64(),
        _ => a == b,
    }
}

fn value_cmp(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Number(_), Value::Number(_)) => match (int(a), int(b)) {
            (Some(x), Some(y)) => Some(x.cmp(&y)),
            _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
        },
        (Value::String(x), Value::String(y)) => Some(x.cmp(y)),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        // Lowercase hex of equal-width digits orders exactly as the bytes do.
        (Value::Object(_), Value::Object(_)) => Some(bytes_hex(a)?.cmp(bytes_hex(b)?)),
        _ => None,
    }
}

/// JSON has no byte string. One is stored as `{"$bytes": "<lowercase hex>"}`.
const BYTES_KEY: &str = "$bytes";

fn bytes_hex(v: &Value) -> Option<&str> {
    v.as_object().filter(|o| o.len() == 1)?.get(BYTES_KEY)?.as_str()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(hex: &str) -> Result<Vec<u8>, StorageError> {
    if hex.len() % 2 != 0 {
        return Err(StorageError::engine("odd-length hex byte string"));
    }
    (0..hex.len() / 2)
        .map(|i| {
            u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)
                .map_err(|_| StorageError::engine("invalid hex byte string"))
        })
        .collect()
}

fn sort_cmp(a: &Value, b: &Value) -> Ordering {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => value_cmp(a, b).unwrap_or(Ordering::Equal),
    }
}

fn lookup<'d>(doc: &'d Value, path: &str) -> &'d Value {
    path.split('.').try_fold(doc, |cur, seg| cur.get(seg)).unwrap_or(&Value::Null)
}

fn eval(e: &DocExpr, doc: &Value, params: &[Value]) -> Result<Value, EvalError> {
    let truthy = |x: &DocExpr| Ok::<bool, EvalError>(eval(x, doc, params)? == Value::Bool(true));
    Ok(match e {
        DocExpr::Const(b) => Value::Bool(*b),
        DocExpr::Path(p) => lookup(doc, p).clone(),
        DocExpr::Param(p) => params[p.0 as usize].clone(),
        DocExpr::Not(x) => Value::Bool(!truthy(x)?),
        DocExpr::And(v) => {
            for x in v {
                if eval(x, doc, params)? == Value::Bool(false) {
                    return Ok(Value::Bool(false));
                }
            }
            Value::Bool(true)
        }
        DocExpr::Or(v) => {
            for x in v {
                if truthy(x)? {
                    return Ok(Value::Bool(true));
                }
            }
            Value::Bool(false)
        }
        DocExpr::Cmp(op, l, r) => {
            let (l, r) = (eval(l, doc, params)?, eval(r, doc, params)?);
            if l.is_null() || r.is_null() {
                return Ok(Value::Bool(false));
            }
            let ord = value_cmp(&l, &r);
            Value::Bool(match op {
                CmpOp::Eq => value_eq(&l, &r),
                CmpOp::Ne => !value_eq(&l, &r),
                CmpOp::Lt => ord == Some(Ordering::Less),
                CmpOp::Le => matches!(ord, Some(Ordering::Less | Ordering::Equal)),
                CmpOp::Gt => ord == Some(Ordering::Greater),
                CmpOp::Ge => matches!(ord, Some(Ordering::Greater | Ordering::Equal)),
            })
        }
        DocExpr::Arith(op, l, r) => {
            let (l, r) = (eval(l, doc, params)?, eval(r, doc, params)?);
            let (Some(a), Some(b)) = (l.as_i64(), r.as_i64()) else { return Ok(Value::Null) };
            let v = match op {
                ArithOp::Add => a.checked_add(b),
                ArithOp::Sub => a.checked_sub(b),
                ArithOp::Mul => a.checked_mul(b),
                ArithOp::Div if b == 0 => return Err(EvalError::DivisionByZero),
                ArithOp::Div => a.checked_div(b),
            };
            json!(v.ok_or(EvalError::ArithmeticOverflow)?)
        }
        DocExpr::IsNull(x) => Value::Bool(eval(x, doc, params)?.is_null()),
        DocExpr::NullSafeEq(l, r) => Value::Bool(value_eq(&eval(l, doc, params)?, &eval(r, doc, params)?)),
        DocExpr::IfNull(l, r) => {
            let v = eval(l, doc, params)?;
            if v.is_null() { eval(r, doc, params)? } else { v }
        }
        DocExpr::Trim(x) => match eval(x, doc, params)? {
            Value::String(s) => json!(s.trim_matches(' ')),
            _ => Value::Null,
        },
        DocExpr::ByteLen(x) => match eval(x, doc, params)? {
            Value::String(s) => json!(s.len()),
            _ => Value::Null,
        },
        DocExpr::CharCount(x) => match eval(x, doc, params)? {
            Value::String(s) => json!(s.chars().count()),
            _ => Value::Null,
        },
        DocExpr::StartsWith(x, p) => match (eval(x, doc, params)?, &params[p.0 as usize]) {
            (Value::String(s), Value::String(prefix)) => Value::Bool(s.starts_with(prefix.as_str())),
            _ => Value::Bool(false),
        },
        DocExpr::In(x, p) => {
            let actual = eval(x, doc, params)?;
            let items = params[p.0 as usize].as_array().expect("an `$in` parameter is a list");
            Value::Bool(items.iter().any(|i| value_eq(i, &actual)))
        }
        DocExpr::Switch { branches, default } => {
            for (c, v) in branches {
                if truthy(c)? {
                    return eval(v, doc, params);
                }
            }
            eval(default, doc, params)?
        }
        DocExpr::Rank(x, variants) => match eval(x, doc, params)? {
            Value::String(s) => variants.iter().position(|v| *v == s).map_or(Value::Null, |i| json!(i)),
            _ => Value::Null,
        },
    })
}

fn bind(p: &Scalar) -> Value {
    match p {
        Scalar::Null => Value::Null,
        Scalar::Bool(b) => json!(b),
        Scalar::I64(n) => json!(n),
        Scalar::U64(n) => json!(n),
        Scalar::Str(s) => json!(s),
        Scalar::Sym(v) => json!(v.name()),
        Scalar::Bytes(b) => json!({ BYTES_KEY: to_hex(b) }),
        // Finite by the time it is bound; the store and the pipeline refuse the rest.
        Scalar::F64(v) => json!(v.0),
        // Microseconds and days as numbers; a UUID as its canonical text, which orders as its bytes.
        Scalar::Timestamp(micros) => json!(micros),
        Scalar::Date(days) => json!(days),
        Scalar::Uuid(v) => json!(linqr::Uuid::from_u128(*v).to_string()),
        Scalar::List(items) => Value::Array(items.iter().map(bind).collect()),
        Scalar::Invalid(_) => unreachable!("invalid scalars are refused before JSON conversion"),
    }
}

fn unbind(v: Value) -> Result<Scalar, StorageError> {
    Ok(match v {
        Value::Null => Scalar::Null,
        Value::Bool(b) => Scalar::Bool(b),
        Value::String(s) => Scalar::Str(s),
        Value::Number(n) => n
            .as_i64()
            .map(Scalar::I64)
            .or(n.as_u64().map(Scalar::U64))
            .or(n.as_f64().map(|v| Scalar::F64(Real(v))))
            .ok_or_else(|| StorageError::engine("unrepresentable JSON number"))?,
        ref bytes if bytes_hex(bytes).is_some() => {
            Scalar::Bytes(from_hex(bytes_hex(bytes).expect("checked"))?)
        }
        other => {
            return Err(StorageError::engine(format!(
                "a projected value is never {other}"
            )))
        }
    })
}

/// A JSON value as the value the query asked for. JSON has one number type and no dates, enums
/// or UUIDs, so this is where a number becomes a timestamp or a date again, and a string an
/// enum variant or a UUID. The stored forms are the ones `bind` writes.
fn decode(ty: ValueType, raw: Value) -> Result<Scalar, StorageError> {
    Ok(match (ty.kind, unbind(raw)?) {
        (_, Scalar::Null) => Scalar::Null,
        (ValueKind::Bool, Scalar::Bool(v)) => Scalar::Bool(v),
        (ValueKind::I64, Scalar::I64(v)) => Scalar::I64(v),
        (ValueKind::U64, Scalar::I64(v)) if v >= 0 => Scalar::U64(v as u64),
        (ValueKind::U64, Scalar::U64(v)) => Scalar::U64(v),
        (ValueKind::Str, Scalar::Str(v)) => Scalar::Str(v),
        (ValueKind::Bytes, Scalar::Bytes(v)) => Scalar::Bytes(v),
        (ValueKind::F64, Scalar::F64(v)) => Scalar::F64(v),
        // A float with no fraction is written, and read back, as an integer.
        (ValueKind::F64, Scalar::I64(v)) => Scalar::F64(Real(v as f64)),
        (ValueKind::F64, Scalar::U64(v)) => Scalar::F64(Real(v as f64)),
        (ValueKind::Timestamp, Scalar::I64(v)) => Scalar::Timestamp(v),
        (ValueKind::Date, Scalar::I64(v)) if i32::try_from(v).is_ok() => Scalar::Date(v as i32),
        (ValueKind::Uuid, Scalar::Str(text)) => match linqr::Uuid::parse_str(&text) {
            Some(uuid) => Scalar::Uuid(uuid.as_u128()),
            None => return Err(StorageError::engine(format!("`{text}` is not a UUID"))),
        },
        (ValueKind::Enum(meta), Scalar::Str(name)) => match enum_value(meta, &name) {
            Some(value) => value,
            None => return Err(StorageError::engine(format!("`{name}` is not a variant of the stored enum"))),
        },
        (kind, raw) => return Err(StorageError::engine(format!("a stored {:?} is not a value of type {kind:?}", raw.kind()))),
    })
}

pub enum DocOutput {
    /// Whole documents (no projection stage).
    Docs(Vec<Value>),
    /// One list of projected values per document.
    Rows(Vec<Vec<Value>>),
    Count(usize),
    Exists(bool),
}

pub fn run_pipeline(art: &JsonDocArtifact, docs: &[Value], params: &[Scalar]) -> Result<DocOutput, StorageError> {
    if let Some(err) = params.iter().find_map(Scalar::invalid_reason) {
        return Err(StorageError::value(err.clone()));
    }
    // JSON has no NaN and no infinity.
    if params.iter().any(Scalar::non_finite) {
        return Err(StorageError::value(JsonDocRefusal::NonFiniteFloat));
    }
    let params: Vec<Value> = params.iter().map(bind).collect();
    let mut cur: Vec<&Value> = docs.iter().collect();
    for stage in &art.stages {
        match stage {
            DocStage::Match(e) => {
                let mut next = Vec::with_capacity(cur.len());
                for d in cur {
                    if eval(e, d, &params)? == Value::Bool(true) {
                        next.push(d);
                    }
                }
                cur = next;
            }
            DocStage::Sort(keys) => {
                let mut keyed = Vec::with_capacity(cur.len());
                for d in cur {
                    let mut ks = Vec::with_capacity(keys.len());
                    for (e, _) in keys {
                        ks.push(eval(e, d, &params)?);
                    }
                    keyed.push((ks, d));
                }
                keyed.sort_by(|(a, _), (b, _)| {
                    for (i, (_, dir)) in keys.iter().enumerate() {
                        let o = sort_cmp(&a[i], &b[i]);
                        if o != Ordering::Equal {
                            return if *dir == SortDir::Asc { o } else { o.reverse() };
                        }
                    }
                    Ordering::Equal
                });
                cur = keyed.into_iter().map(|(_, d)| d).collect();
            }
            DocStage::Skip(n) => cur = cur.into_iter().skip(*n).collect(),
            DocStage::Limit(n) => cur.truncate(*n),
            DocStage::Project(es) => {
                let mut rows = Vec::with_capacity(cur.len());
                for d in cur {
                    let mut row = Vec::with_capacity(es.len());
                    for e in es {
                        row.push(eval(e, d, &params)?);
                    }
                    rows.push(row);
                }
                return Ok(DocOutput::Rows(rows));
            }
            DocStage::Count => return Ok(DocOutput::Count(cur.len())),
            DocStage::Exists => return Ok(DocOutput::Exists(!cur.is_empty())),
        }
    }
    Ok(DocOutput::Docs(cur.into_iter().cloned().collect()))
}

// ============================================================================
// Store and query sources
// ============================================================================

/// Every `Queryable` entity is a document entity: the document shape comes from the schema.
pub trait DocEntity: Queryable {}
impl<T: Queryable> DocEntity for T {}

/// The entity as a document tree: one value per column at its schema path, so a nested struct is
/// a nested object and an enum is its variant name.
pub fn to_document<T: Queryable>(row: &T) -> Value {
    let mut doc = Value::Object(Default::default());
    for (col, value) in T::schema().columns.iter().zip(row.leaf_scalars()) {
        let (last, parents) = col.path.split_last().expect("a column has a path");
        let mut cur = &mut doc;
        for seg in parents {
            cur = cur.as_object_mut().expect("an object").entry(*seg).or_insert_with(|| Value::Object(Default::default()));
        }
        cur.as_object_mut().expect("an object").insert((*last).to_owned(), bind(&value));
    }
    doc
}

/// The entity read back from a document, column by column. A missing field reads as null.
pub fn from_document<T: Queryable>(doc: &Value) -> Result<T, StorageError> {
    let mut values = Vec::with_capacity(T::LEAVES);
    for col in &T::schema().columns {
        let v = col.path.iter().try_fold(doc, |cur, seg| cur.get(seg)).unwrap_or(&Value::Null);
        values.push(decode(col.value_type(), v.clone())?);
    }
    T::try_from_row(&mut values.into_iter()).map_err(StorageError::engine)
}

/// A collection of documents for one entity type.
pub struct JsonDocStore<T> {
    docs: Vec<Value>,
    _entity: PhantomData<fn() -> T>,
}

impl<T: DocEntity> JsonDocStore<T> {
    /// One document per row, shaped by the entity's schema.
    pub fn new(seed: &[T]) -> Result<Self, StorageError> {
        for row in seed {
            let leaves = row.try_leaf_scalars().map_err(StorageError::value)?;
            if leaves.iter().any(Scalar::non_finite) {
                return Err(StorageError::value(JsonDocRefusal::NonFiniteFloat));
            }
        }
        Ok(Self { docs: seed.iter().map(to_document).collect(), _entity: PhantomData })
    }
    pub fn docs(&self) -> &[Value] {
        &self.docs
    }

    pub fn exec_rows(&self, art: &JsonDocArtifact, params: &[Scalar]) -> Result<Vec<T>, StorageError> {
        match run_pipeline(art, &self.docs, params)? {
            DocOutput::Docs(docs) => docs.iter().map(from_document).collect(),
            _ => Err(StorageError::engine("expected a document-returning pipeline")),
        }
    }
    /// Entity rows (read through the schema) or projected rows (decoded value by value).
    pub fn exec_out<Out: FromRow>(&self, art: &JsonDocArtifact, params: &[Scalar]) -> Result<Vec<Out>, StorageError> {
        match run_pipeline(art, &self.docs, params)? {
            DocOutput::Rows(rows) => rows
                .into_iter()
                .map(|r| {
                    let row: Vec<Scalar> = r.into_iter().zip(&art.outputs).map(|(v, ty)| decode(*ty, v)).collect::<Result<_, _>>()?;
                    Out::try_from_row(&mut row.into_iter()).map_err(StorageError::engine)
                })
                .collect(),
            DocOutput::Docs(docs) => docs
                .iter()
                .map(|d| {
                    let row: T = from_document(d)?;
                    Ok(Out::from_entity(&row).expect("an un-projected query yields its entity"))
                })
                .collect(),
            _ => Err(StorageError::engine("expected a row-returning pipeline")),
        }
    }
    pub fn exec_count(&self, art: &JsonDocArtifact, params: &[Scalar]) -> Result<usize, StorageError> {
        match run_pipeline(art, &self.docs, params)? {
            DocOutput::Count(n) => Ok(n),
            _ => Err(StorageError::engine("expected a count pipeline")),
        }
    }
    pub fn exec_exists(&self, art: &JsonDocArtifact, params: &[Scalar]) -> Result<bool, StorageError> {
        match run_pipeline(art, &self.docs, params)? {
            DocOutput::Exists(b) => Ok(b),
            _ => Err(StorageError::engine("expected an exists pipeline")),
        }
    }

    fn rows<Out: FromRow>(&self, scope: Option<&Plan<T>>, plan: &LogicalPlan<T>, demand: TerminalDemand) -> Result<Vec<Out>, StorageError> {
        let (tpl, params) = lower_to_physical(scope, plan, demand);
        self.exec_out(&compile_cached_jsondoc(&tpl).map_err(StorageError::unsupported)?.0, &params)
    }
    fn counted(&self, scope: Option<&Plan<T>>, plan: &LogicalPlan<T>) -> Result<usize, StorageError> {
        let (tpl, params) = lower_to_physical(scope, plan, TerminalDemand::Count);
        self.exec_count(&compile_cached_jsondoc(&tpl).map_err(StorageError::unsupported)?.0, &params)
    }
    fn any(&self, scope: Option<&Plan<T>>, plan: &LogicalPlan<T>) -> Result<bool, StorageError> {
        let (tpl, params) = lower_to_physical(scope, plan, TerminalDemand::Exists);
        self.exec_exists(&compile_cached_jsondoc(&tpl).map_err(StorageError::unsupported)?.0, &params)
    }
}

/// An async handle to a document collection: `db.query(|p| ..).await?`.
pub struct AsyncJsonDocDb<T> {
    store: Arc<JsonDocStore<T>>,
}
impl<T> Clone for AsyncJsonDocDb<T> {
    fn clone(&self) -> Self {
        Self { store: self.store.clone() }
    }
}

impl<T: DocEntity> AsyncJsonDocDb<T> {
    pub fn new(store: Arc<JsonDocStore<T>>) -> Self {
        Self { store }
    }

    /// A handle that can only see the documents matching `f`. The scope is held privately, kept
    /// apart from the caller's stages, and applied ahead of stage 0 when the plan is lowered.
    pub fn scoped<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(&self, f: F) -> ScopedJsonDocDb<T> {
        ScopedJsonDocDb { store: self.store.clone(), mandatory_scope: Plan::new().query(f) }
    }

    /// Seals a typed [`linqr::Filter`] ahead of all caller-supplied query stages.
    pub fn scoped_filter(&self, filter: &linqr::Filter<T>) -> ScopedJsonDocDb<T> {
        ScopedJsonDocDb {
            store: self.store.clone(),
            mandatory_scope: filter.clone().into_plan(),
        }
    }
}

/// Document-scoped capability handle. `mandatory_scope` is private: a query built on this handle
/// cannot read, replace or widen it.
pub struct ScopedJsonDocDb<T: Queryable> {
    store: Arc<JsonDocStore<T>>,
    mandatory_scope: Plan<T>,
}
impl<T: Queryable> Clone for ScopedJsonDocDb<T> {
    fn clone(&self) -> Self {
        Self { store: self.store.clone(), mandatory_scope: self.mandatory_scope.clone() }
    }
}

macro_rules! doc_source {
    ($handle:ident, |$this:ident| $store:expr, $scope:expr) => {
        impl<T: DocEntity> LinqSource for &$handle<T> {
            type Entity = T;
        }
        impl<T: DocEntity> Executor for &$handle<T> {
            type Error = StorageError;
            fn fetch<Out: FromRow>(&self, plan: &LogicalPlan<T>, fetch: Fetch) -> Result<Vec<Out>, StorageError> {
                let $this = *self;
                $store.rows($scope, plan, fetch.into())
            }
            fn count(&self, plan: &LogicalPlan<T>) -> Result<usize, StorageError> {
                let $this = *self;
                $store.counted($scope, plan)
            }
            fn exists(&self, plan: &LogicalPlan<T>) -> Result<bool, StorageError> {
                let $this = *self;
                $store.any($scope, plan)
            }
        }
        impl<T: DocEntity> AsyncExecutor for &$handle<T> {
            type Error = StorageError;
            type FetchFuture<Out: FromRow> = SyncFetchFuture<Self, Out>;
            fn fetch_async<Out: FromRow>(
                self,
                plan: LogicalPlan<T>,
                fetch: Fetch,
            ) -> Self::FetchFuture<Out> {
                SyncFetchFuture::new(self, plan, fetch)
            }
        }
    };
}
doc_source!(JsonDocStore, |s| s, None);
doc_source!(AsyncJsonDocDb, |db| db.store, None);
doc_source!(ScopedJsonDocDb, |db| db.store, Some(&db.mandatory_scope));

// The store itself answers synchronously: `docs.query(..).to_vec()?`, `.count()?`, `.exists()?`.
impl<T: DocEntity> Terminals for &JsonDocStore<T> {
    type Count = Result<usize, StorageError>;
    type Exists = Result<bool, StorageError>;
    fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
        Executor::count(&self, &plan)
    }
    fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
        Executor::exists(&self, &plan)
    }
}

macro_rules! async_terminals {
    ($($handle:ident),+) => {$(
        impl<T: DocEntity> Terminals for &$handle<T> {
            type Count = Ready<Result<usize, StorageError>>;
            type Exists = Ready<Result<bool, StorageError>>;
            fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
                ready(Executor::count(&self, &plan))
            }
            fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
                ready(Executor::exists(&self, &plan))
            }
        }
    )+};
}
async_terminals!(AsyncJsonDocDb, ScopedJsonDocDb);
