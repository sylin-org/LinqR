//! A MongoDB provider for `linqr`.
//!
//! `MongoCompiler` lowers a value-free `PhysicalTemplate` to an aggregation pipeline whose
//! parameter slots are filled at bind time. BSON is used through `mongodb::bson` only.
//!
//! Four properties of the engine shape the lowering:
//!
//! * `$sort` takes field paths, not expressions. A key that is a plain non-enum column is sorted
//!   directly; an enum (ordered by declaration rank) or computed key is materialised with
//!   `$addFields`, sorted, and removed with `$unset`.
//! * `$sort` is not stable. Every sort therefore ends with the keys of the order already
//!   established and then `_id`, and a window over an unsorted stream sorts by `_id` first, so
//!   "source order" means ascending `_id`.
//! * Inside `$expr`, null and missing sort below every number, so `{$lt: ["$discount", 50]}` is
//!   true for a null discount. Predicates use query operators where they can (those compare
//!   within one type); where `$expr` is needed, every nullable comparison operand is guarded
//!   with `{$gt: [x, null]}`.
//! * Inside `$expr`, a string starting with `$` is a field path and a bare `true` in `$project`
//!   means "include". Parameters and constants are wrapped in `$literal`.
//!
//! [`MongoCollection`] uses the synchronous driver on a scoped helper thread. Watched queries on
//! [`AsyncMongoCollection`] use the driver's native asynchronous cursor.

use linqr_storage::*;
mod sum;
mod join;
mod watch;
pub use join::MongoDatabase;
pub use watch::{AsyncMongoCollection, ScopedAsyncMongoCollection};

use linqr::group::AggregateSource;
use linqr::query::IntoFilter;
use linqr::{LinqSource, Plan, Queryable};

/// Why this adapter declines a query or a value. These are facts about this engine. One travels
/// inside a `StorageError` as its source: `error.reason::<MongoRefusal>()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MongoRefusal {
    /// An operator this adapter does not translate.
    Operator(&'static str),
    /// A string the server would compare differently from the query.
    EmbeddedNul { param_index: usize },
    /// BSON has no NaN-free double; non-finite floats are not column values.
    NonFiniteFloat,
    /// A BSON date holds milliseconds.
    TimestampPrecision { micros: i64 },
    /// BSON integers are signed 64-bit.
    UnsignedOverflow { value: u64 },
    /// Collection validators and mandatory scopes accept only row filters.
    FilterPlanRequired,
    /// An incoming row failed its handle's mandatory filter.
    ScopeViolation { row_index: usize },
    /// A caller omitted a parameter required by a pipeline.
    MissingParameter { param_index: usize },
}

impl std::fmt::Display for MongoRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MongoRefusal::Operator(what) => write!(f, "this adapter does not translate `{what}`"),
            MongoRefusal::EmbeddedNul { param_index } => write!(f, "value {param_index} has a NUL character where the server takes a C string"),
            MongoRefusal::NonFiniteFloat => f.write_str("NaN and the infinities are not column values"),
            MongoRefusal::TimestampPrecision { micros } => write!(f, "{micros} microseconds is finer than a BSON date, which holds milliseconds"),
            MongoRefusal::UnsignedOverflow { value } => write!(f, "{value} does not fit BSON's signed 64-bit integer"),
            MongoRefusal::FilterPlanRequired => f.write_str("a collection validator or scope requires a filter-only plan"),
            MongoRefusal::ScopeViolation { row_index } => write!(f, "row {row_index} is outside the mandatory scope"),
            MongoRefusal::MissingParameter { param_index } => write!(f, "missing pipeline parameter {param_index}"),
        }
    }
}
impl std::error::Error for MongoRefusal {}
use mongodb::bson::{self, Bson, Document};
use std::future::{ready, Ready};
use std::marker::PhantomData;
use std::sync::Arc;

/// Name prefix of the temporary sort-key fields.
pub const SORT_FIELD_PREFIX: &str = "__linqr_s";

// ============================================================================
// Artifact: a pipeline with parameter slots
// ============================================================================

/// A BSON value with holes. Holds operators, paths and structural constants, never a query value.
#[derive(Clone, Debug, PartialEq)]
pub enum Tpl {
    Lit(Bson),
    Doc(Vec<(String, Tpl)>),
    Arr(Vec<Tpl>),
    /// The parameter's value as BSON.
    Param(ParamId),
    /// The string parameter as an anchored, escaped regular expression: `^prefix`.
    PrefixRegex(ParamId),
}

fn d<const N: usize>(pairs: [(&str, Tpl); N]) -> Tpl {
    Tpl::Doc(pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}
fn arr<const N: usize>(items: [Tpl; N]) -> Tpl {
    Tpl::Arr(items.into())
}
fn lit(v: impl Into<Bson>) -> Tpl {
    Tpl::Lit(v.into())
}
fn null() -> Tpl {
    Tpl::Lit(Bson::Null)
}
/// `x` is neither null nor missing.
fn present(x: Tpl) -> Tpl {
    d([("$gt", arr([x, null()]))])
}

#[derive(Clone, Debug, PartialEq)]
pub struct MongoArtifact {
    pub pipeline: Vec<Tpl>,
    /// Number of projected values per row; `None` when the pipeline yields whole documents.
    pub projected: Option<usize>,
    /// The type of each projected value, to decode what the server returns.
    pub outputs: Vec<ValueType>,
    /// Default scalar tuple synthesized when an ungrouped `TerminalDemand::Aggregate` pipeline matches zero documents.
    pub empty_defaults: Option<Vec<Scalar>>,
}

/// Escapes every character that is special in a PCRE pattern.
pub fn escape_regex_prefix(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    out.push('^');
    for ch in raw.chars() {
        if matches!(ch, '\\' | '^' | '$' | '.' | '|' | '?' | '*' | '+' | '(' | ')' | '[' | ']' | '{' | '}' | '-' | '#' | '/') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn bind_scalar(s: &Scalar) -> Result<Bson, StorageError> {
    Ok(match s {
        Scalar::Null => Bson::Null,
        Scalar::Bool(b) => Bson::Boolean(*b),
        Scalar::I64(n) => Bson::Int64(*n),
        // BSON has no unsigned 64-bit integer.
        Scalar::U64(u) => Bson::Int64(
            i64::try_from(*u).map_err(|_| StorageError::value(MongoRefusal::UnsignedOverflow { value: *u }))?,
        ),
        Scalar::Str(s) => Bson::String(s.clone()),
        Scalar::Sym(v) => Bson::String(v.name().to_owned()),
        Scalar::Bytes(b) => Bson::Binary(mongodb::bson::Binary { subtype: mongodb::bson::spec::BinarySubtype::Generic, bytes: b.clone() }),
        // The server would store and order NaN and the infinities; the query's meaning has neither.
        Scalar::F64(v) if !v.is_finite() => return Err(StorageError::value(MongoRefusal::NonFiniteFloat)),
        Scalar::F64(v) => Bson::Double(v.0),
        // A BSON date holds milliseconds. A finer instant is refused, never rounded.
        Scalar::Timestamp(micros) if micros % 1_000 != 0 => {
            return Err(StorageError::value(MongoRefusal::TimestampPrecision { micros: *micros }))
        }
        Scalar::Timestamp(micros) => Bson::DateTime(bson::DateTime::from_millis(micros / 1_000)),
        // A day is its midnight, so the stored value is a date to every other client too.
        Scalar::Date(days) => Bson::DateTime(bson::DateTime::from_millis(i64::from(*days) * 86_400_000)),
        // Same length and subtype for every value, so the server's binary order is byte order.
        Scalar::Uuid(v) => Bson::Binary(bson::Binary { subtype: bson::spec::BinarySubtype::Uuid, bytes: v.to_be_bytes().to_vec() }),
        Scalar::List(items) => Bson::Array(items.iter().map(bind_scalar).collect::<Result<_, _>>()?),
        Scalar::Invalid(err) => return Err(StorageError::value(err.clone())),
    })
}

impl Tpl {
    fn parameter(params: &[Scalar], id: ParamId) -> Result<&Scalar, StorageError> {
        let param_index = id.0 as usize;
        params.get(param_index)
            .ok_or_else(|| StorageError::value(MongoRefusal::MissingParameter { param_index }))
    }

    fn bind(&self, params: &[Scalar]) -> Result<Bson, StorageError> {
        Ok(match self {
            Tpl::Lit(b) => b.clone(),
            Tpl::Doc(pairs) => {
                let mut doc = Document::new();
                for (k, v) in pairs {
                    doc.insert(k.clone(), v.bind(params)?);
                }
                Bson::Document(doc)
            }
            Tpl::Arr(items) => Bson::Array(items.iter().map(|i| i.bind(params)).collect::<Result<_, _>>()?),
            Tpl::Param(p) => bind_scalar(Self::parameter(params, *p)?)?,
            Tpl::PrefixRegex(p) => {
                let Scalar::Str(raw) = Self::parameter(params, *p)? else {
                    return Err(StorageError::value("a prefix parameter must be a string"));
                };
                // A BSON regular expression is a C string: it cannot carry a NUL.
                if raw.contains('\0') {
                    return Err(StorageError::value(MongoRefusal::EmbeddedNul { param_index: p.0 as usize }));
                }
                Bson::RegularExpression(bson::Regex { pattern: escape_regex_prefix(raw), options: String::new() })
            }
        })
    }

    fn bind_document(&self, params: &[Scalar]) -> Result<Document, StorageError> {
        match self.bind(params)? {
            Bson::Document(doc) => Ok(doc),
            other => Err(StorageError::engine(format!("expected a BSON document, got {other}"))),
        }
    }
}

impl MongoArtifact {
    /// Binds the aggregation pipeline for execution on a caller-owned MongoDB collection.
    ///
    /// Pass the result to the driver's `aggregate`, optionally attaching a caller-owned
    /// session or transaction. Use simple collation for LinqR's byte-wise string comparisons.
    pub fn bind(&self, params: &[Scalar]) -> Result<Vec<Document>, StorageError> {
        self.pipeline.iter().map(|stage| stage.bind_document(params)).collect()
    }

    /// Binds a filter-only plan as the `validator` document in MongoDB collection options.
    ///
    /// The predicate is for documents in the entity's BSON representation. Use simple
    /// collection collation for byte-wise string comparisons. An empty plan accepts all
    /// documents. Sorts, windows, projections, and filters whose semantics MongoDB cannot
    /// preserve as a validator return an explicit refusal.
    pub fn validator<T: MongoEntity>(plan: &LogicalPlan<T>) -> Result<Document, StorageError> {
        if !plan.is_filter_only() {
            return Err(StorageError::unsupported(MongoRefusal::FilterPlanRequired));
        }
        let demand = TerminalDemand::Rows(ProjectionShape::AllEntityColumns);
        let (template, params) = lower_to_physical(None, plan, demand);
        let Some(filter) = template.blocks[0].filter else {
            return Ok(Document::new());
        };
        if expression_is_fallible(&template.nodes, filter) {
            return Err(StorageError::unsupported(MongoRefusal::Operator(
                "checked arithmetic in a row validator or scope",
            )));
        }
        for node in &template.nodes {
            if let ExprNode::Cmp(CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge, lhs, rhs) = node.op {
                if [lhs, rhs].into_iter().any(|operand| template.ty(operand).kind == ValueKind::Bytes) {
                    return Err(StorageError::unsupported(MongoRefusal::Operator(
                        "byte-string ordering in a row validator or scope",
                    )));
                }
            }
        }
        Cx { tpl: &template, fold: None }.matcher(filter).bind_document(&params)
    }
}

// ============================================================================
// Compiler
// ============================================================================

pub struct MongoCompiler;

#[derive(Default)]
pub(crate) struct FoldCaptures {
    pub(crate) fields: std::collections::BTreeSet<FieldId>,
    pub(crate) group_slots: std::collections::BTreeSet<(u16, u16)>,
}

struct Cx<'t> {
    tpl: &'t PhysicalTemplate,
    // Inside an ordered `$reduce` fold, row fields and group slots live on the current array element `$$this`.
    fold: Option<&'t std::cell::RefCell<FoldCaptures>>,
}

impl Cx<'_> {
    fn field(&self, f: FieldId) -> Tpl {
        if let Some(cap) = self.fold {
            cap.borrow_mut().fields.insert(f);
            lit(format!("$$this.f{}", f.0))
        } else {
            lit(format!("${}", self.path(f)))
        }
    }
    fn group_slot(&self, generation: u16, slot: u16) -> Tpl {
        if let Some(cap) = self.fold {
            cap.borrow_mut().group_slots.insert((generation, slot));
            lit(format!("$$this.g{generation}_{slot}"))
        } else {
            lit(format!("$__g{generation}_{slot}"))
        }
    }
    fn checked_eval(&self) -> bool {
        !self.tpl.groups.is_empty() || matches!(self.tpl.demand, TerminalDemand::Aggregate(_))
    }
    fn path(&self, f: FieldId) -> String {
        self.tpl.schema.col(f).path.join(".")
    }
    fn nullable(&self, id: ExprId) -> bool {
        self.tpl.ty(id).nullable
    }

    /// An aggregation expression with the two-valued, null-as-absent meaning of the node.
    fn agg(&self, id: ExprId) -> Tpl {
        let many = |op: &str, v: &[ExprId]| d([(op, Tpl::Arr(v.iter().map(|x| self.agg(*x)).collect()))]);
        match self.tpl.node(id) {
            ExprNode::ConstBool(b) => d([("$literal", lit(*b))]),
            ExprNode::Field(f) => self.field(*f),
            ExprNode::GroupSlot { generation, slot, .. } => self.group_slot(*generation, *slot),
            ExprNode::Param(p) => d([("$literal", Tpl::Param(*p))]),
            ExprNode::Not(x) => d([("$not", arr([self.agg(*x)]))]),
            ExprNode::And(v) | ExprNode::Or(v) if self.checked_eval() => {
                let and = matches!(self.tpl.node(id), ExprNode::And(_));
                v.iter().rev().fold(lit(and), |rest, &child| {
                    let test = self.agg(child);
                    let arms = if and { [test, rest, lit(false)] } else { [test, lit(true), rest] };
                    d([("$cond", arr(arms))])
                })
            }
            ExprNode::And(v) => many("$and", v),
            ExprNode::Or(v) => many("$or", v),
            ExprNode::Cmp(op, l, r) => {
                let (name, ordered) = match op {
                    CmpOp::Eq => ("$eq", false),
                    CmpOp::Ne => ("$ne", false),
                    CmpOp::Lt => ("$lt", true),
                    CmpOp::Le => ("$lte", true),
                    CmpOp::Gt => ("$gt", true),
                    CmpOp::Ge => ("$gte", true),
                };
                let side = |x: ExprId| if ordered { self.ranked(x) } else { self.agg(x) };
                // Null sorts below every value here, so a null operand must be excluded first.
                let mut parts: Vec<Tpl> =
                    [*l, *r].into_iter().filter(|x| self.nullable(*x)).map(|x| present(self.agg(x))).collect();
                parts.push(d([(name, arr([side(*l), side(*r)]))]));
                if parts.len() == 1 { parts.pop().expect("one part") } else { d([("$and", Tpl::Arr(parts))]) }
            }
            ExprNode::Arith(op, l, r) => {
                let (a, b) = (self.agg(*l), self.agg(*r));
                if self.checked_eval() && self.tpl.ty(id).kind == ValueKind::I64 {
                    return sum::arithmetic(*op, a, b);
                }
                match op {
                    ArithOp::Add => d([("$add", arr([a, b]))]),
                    ArithOp::Sub => d([("$subtract", arr([a, b]))]),
                    ArithOp::Mul => d([("$multiply", arr([a, b]))]),
                    // `$divide` yields a double. For 64-bit integers, truncating division is
                    // (a - a mod b) / b, converted back to a 64-bit integer.
                    ArithOp::Div if self.tpl.ty(id).kind == ValueKind::F64 => {
                        d([("$divide", arr([a, b]))])
                    }
                    ArithOp::Div => {
                        let rem = d([("$mod", arr([a.clone(), b.clone()]))]);
                        d([("$toLong", d([("$divide", arr([d([("$subtract", arr([a, rem]))]), b]))]))])
                    }
                }
            }
            ExprNode::IsNull(x) => d([("$lte", arr([self.agg(*x), null()]))]),
            ExprNode::IsNotNull(x) => present(self.agg(*x)),
            ExprNode::EqNullable(l, r) => d([("$eq", arr([self.null_or(*l), self.null_or(*r)]))]),
            ExprNode::NeNullable(l, r) => d([("$ne", arr([self.null_or(*l), self.null_or(*r)]))]),
            ExprNode::Coalesce(l, r) => d([("$ifNull", arr([self.agg(*l), self.agg(*r)]))]),
            ExprNode::Trim(x) => d([("$trim", d([("input", self.agg(*x)), ("chars", lit(" "))]))]),
            // Both length operators raise an error on null.
            ExprNode::ByteLen(x) => self.unless_null(*x, "$strLenBytes"),
            ExprNode::CharCount(x) => self.unless_null(*x, "$strLenCP"),
            ExprNode::StartsWith(x, p) => {
                let input = self.agg(*x);
                let test = d([("$regexMatch", d([("input", input.clone()), ("regex", Tpl::PrefixRegex(*p))]))]);
                if self.nullable(*x) {
                    d([("$cond", arr([present(input), test, lit(false)]))])
                } else {
                    test
                }
            }
            ExprNode::InSet(f, p) => {
                let field = self.field(*f);
                let field = if self.tpl.schema.col(*f).value_type().nullable {
                    d([("$ifNull", arr([field, null()]))])
                } else {
                    field
                };
                d([("$in", arr([field, d([("$literal", Tpl::Param(*p))])]))])
            }
            ExprNode::CaseWhen { arms, else_expr } => {
                let branches =
                    arms.iter().map(|(c, v)| d([("case", self.agg(*c)), ("then", self.agg(*v))])).collect();
                d([("$switch", d([("branches", Tpl::Arr(branches)), ("default", self.agg(*else_expr))]))])
            }
        }
    }

    /// Missing fields read as null, so that null-safe equality sees one "no value".
    fn null_or(&self, id: ExprId) -> Tpl {
        if self.nullable(id) { d([("$ifNull", arr([self.agg(id), null()]))]) } else { self.agg(id) }
    }

    fn unless_null(&self, x: ExprId, op: &str) -> Tpl {
        let value = d([(op, self.agg(x))]);
        if self.nullable(x) { d([("$cond", arr([present(self.agg(x)), value, null()]))]) } else { value }
    }

    /// An enum-typed expression as its declaration rank, wherever order matters.
    fn ranked(&self, id: ExprId) -> Tpl {
        let ty = self.tpl.ty(id);
        let Some(meta) = ty.enum_meta() else { return self.agg(id) };
        let names = Bson::Array(meta.variants.iter().map(|v| Bson::String((*v).to_owned())).collect());
        let rank = d([("$indexOfArray", arr([Tpl::Lit(names), self.agg(id)]))]);
        if ty.nullable { d([("$cond", arr([present(self.agg(id)), rank, null()]))]) } else { rank }
    }

    /// A `$match` document. Query operators compare within one BSON type, which is the
    /// two-valued behaviour wanted; anything they cannot express goes through `$expr`.
    fn matcher(&self, id: ExprId) -> Tpl {
        let field = |x: ExprId| match self.tpl.node(x) {
            ExprNode::Field(f) => Some(self.path(*f)),
            ExprNode::GroupSlot { generation, slot, .. } => Some(format!("__g{generation}_{slot}")),
            _ => None,
        };
        let param = |x: ExprId| match self.tpl.node(x) {
            ExprNode::Param(p) => Some(*p),
            _ => None,
        };
        let on = |path: String, op: &str, value: Tpl| Tpl::Doc(vec![(path, d([(op, value)]))]);
        let many = |op: &str, v: &[ExprId]| d([(op, Tpl::Arr(v.iter().map(|x| self.matcher(*x)).collect()))]);

        match self.tpl.node(id) {
            ExprNode::ConstBool(true) => Tpl::Doc(Vec::new()),
            ExprNode::And(_) | ExprNode::Or(_) if self.checked_eval() && expression_is_fallible(&self.tpl.nodes, id) => {
                d([("$expr", self.agg(id))])
            }
            ExprNode::And(v) => return many("$and", v),
            ExprNode::Or(v) => return many("$or", v),
            ExprNode::Not(x) => return d([("$nor", arr([self.matcher(*x)]))]),
            ExprNode::Field(f) => return Tpl::Doc(vec![(self.path(*f), lit(true))]),
            ExprNode::GroupSlot { generation, slot, .. } => {
                return Tpl::Doc(vec![(format!("__g{generation}_{slot}"), lit(true))]);
            }
            ExprNode::Cmp(op, l, r) => {
                let sides = match (field(*l), param(*r), param(*l), field(*r)) {
                    (Some(path), Some(p), ..) => Some((path, *op, p, *l, *r)),
                    (_, _, Some(p), Some(path)) => Some((path, flip(*op), p, *r, *l)),
                    _ => None,
                };
                if let Some((path, op, p, field_id, param_id)) = sides {
                    let ordered = !matches!(op, CmpOp::Eq | CmpOp::Ne);
                    let null_param = self.tpl.ty(param_id).kind == ValueKind::Null;
                    if !(ordered && self.tpl.ty(field_id).is_enum()) && !null_param {
                        return match op {
                            CmpOp::Eq => on(path, "$eq", Tpl::Param(p)),
                            // `$ne` alone also matches null and missing.
                            CmpOp::Ne => on(path, "$nin", arr([Tpl::Param(p), null()])),
                            CmpOp::Lt => on(path, "$lt", Tpl::Param(p)),
                            CmpOp::Le => on(path, "$lte", Tpl::Param(p)),
                            CmpOp::Gt => on(path, "$gt", Tpl::Param(p)),
                            CmpOp::Ge => on(path, "$gte", Tpl::Param(p)),
                        };
                    }
                }
                d([("$expr", self.agg(id))])
            }
            ExprNode::IsNull(x) => match field(*x) {
                Some(path) => Tpl::Doc(vec![(path, null())]),
                None => d([("$expr", self.agg(id))]),
            },
            ExprNode::IsNotNull(x) => match field(*x) {
                Some(path) => on(path, "$ne", null()),
                None => d([("$expr", self.agg(id))]),
            },
            // `{$eq: null}` matches null and missing; `{$ne: v}` matches them when v is a value.
            ExprNode::EqNullable(l, r) | ExprNode::NeNullable(l, r) => {
                let op = if matches!(self.tpl.node(id), ExprNode::EqNullable(..)) { "$eq" } else { "$ne" };
                match (field(*l), param(*r), param(*l), field(*r)) {
                    (Some(path), Some(p), ..) | (_, _, Some(p), Some(path)) => on(path, op, Tpl::Param(p)),
                    _ => d([("$expr", self.agg(id))]),
                }
            }
            ExprNode::InSet(f, p) => on(self.path(*f), "$in", Tpl::Param(*p)),
            ExprNode::StartsWith(x, p) => match field(*x) {
                Some(path) => on(path, "$regex", Tpl::PrefixRegex(*p)),
                None => d([("$expr", self.agg(id))]),
            },
            _ => d([("$expr", self.agg(id))]),
        }
    }

    /// Direct field paths can be sorted in place or copied into a new document with the computed keys.
    fn sort_fields(&self, keys: &[SortSpec], materialize: bool) -> (Vec<(String, Tpl)>, Vec<(String, Tpl)>) {
        let (mut computed, mut spec, mut seen) = (Vec::new(), Vec::new(), Vec::<String>::new());
        for (i, k) in keys.iter().enumerate() {
            let direct = match self.tpl.node(k.expr) {
                ExprNode::Field(f) if !self.tpl.ty(k.expr).is_enum() => Some(self.path(*f)),
                ExprNode::GroupSlot { generation, slot, .. } if !self.tpl.ty(k.expr).is_enum() => {
                    Some(format!("__g{generation}_{slot}"))
                }
                _ => None,
            };
            let temporary = format!("{SORT_FIELD_PREFIX}{i}");
            let source_name = direct.as_ref().unwrap_or(&temporary);
            let name = if direct.is_none() || materialize {
                computed.push((temporary.clone(), self.ranked(k.expr)));
                &temporary
            } else {
                source_name
            };
            // A path may appear once in a sort specification; the first occurrence decides.
            if !seen.contains(source_name) {
                seen.push(source_name.clone());
                spec.push((name.clone(), lit(if k.dir == SortDir::Asc { 1 } else { -1 })));
            }
        }
        spec.push(("_id".to_owned(), lit(1)));
        (computed, spec)
    }

    /// `$sort` on `keys`, then `_id`. Enum and computed keys go through temporary fields.
    fn sort(&self, keys: &[SortSpec], out: &mut Vec<Tpl>) {
        let (computed, spec) = self.sort_fields(keys, false);
        let temporaries: Vec<Tpl> = computed.iter().map(|(name, _)| lit(name.clone())).collect();
        if !computed.is_empty() {
            out.push(d([("$addFields", Tpl::Doc(computed))]));
        }
        out.push(d([("$sort", Tpl::Doc(spec))]));
        if !temporaries.is_empty() {
            out.push(d([("$unset", Tpl::Arr(temporaries))]));
        }
    }

    fn projected_fields<'a>(&'a self, exprs: &'a [ExprId]) -> impl Iterator<Item = (String, Tpl)> + 'a {
        exprs.iter().enumerate().map(|(i, e)| (format!("c{i}"), self.agg(*e)))
    }
}

fn flip(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
        same => same,
    }
}

impl Cx<'_> {
    fn compile_block_slice(&self, blocks: &[QueryBlock], out: &mut Vec<Tpl>) -> Result<Vec<SortSpec>, MongoRefusal> {
        // The order the stream is known to be in, most significant key first. Each later sort
        // appends it, which makes that sort stable with respect to the stream it receives.
        let mut established: Vec<SortSpec> = Vec::new();
        let mut in_id_order = false;

        // Blocks are already a linear pipeline: match, sort, window, in the order written.
        for block in blocks {
            if let Some(f) = block.filter {
                out.push(d([("$match", self.matcher(f))]));
            }
            if let PhysicalOrdering::By(keys) = &block.ordering {
                // The server orders binary data by length before content, which is not the
                // byte-wise order the query means.
                if keys.iter().any(|k| self.tpl.ty(k.expr).kind == ValueKind::Bytes) {
                    return Err(MongoRefusal::Operator("order by a byte string"));
                }
                let mut all = keys.clone();
                all.extend(established.iter().filter(|e| !keys.iter().any(|k| k.expr == e.expr)).cloned());
                self.sort(&all, out);
                established = all;
            }
            if block.window != PhysicalWindow::Unbounded && established.is_empty() && !in_id_order {
                out.push(d([("$sort", d([("_id", lit(1))]))]));
                in_id_order = true;
            }
            let count = |n: usize| lit(n as i64);
            match block.window {
                PhysicalWindow::Unbounded => {}
                // `$limit` must be positive, so "no rows" is a filter nothing passes.
                PhysicalWindow::Empty => out.push(d([("$match", d([("_id", d([("$exists", lit(false))]))]))])),
                PhysicalWindow::Take(n) => out.push(d([("$limit", count(n.get()))])),
                PhysicalWindow::Offset { skip, take } => {
                    out.push(d([("$skip", count(skip.get()))]));
                    if let Some(t) = take {
                        out.push(d([("$limit", count(t.get()))]));
                    }
                }
            }
        }

        Ok(established)
    }
}

impl PlanCompiler for MongoCompiler {
    type Artifact = MongoArtifact;
    type Refusal = MongoRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<MongoArtifact, MongoRefusal> {
        Self::compile_with_output_total(tpl, false)
    }
}

impl MongoCompiler {
    fn compile_with_output_total(tpl: &PhysicalTemplate, exact_output_total: bool) -> Result<MongoArtifact, MongoRefusal> {
        let cx = Cx { tpl, fold: None };
        let mut out = Vec::new();
        for seg in &tpl.groups {
            let seg_order = cx.compile_block_slice(&seg.blocks, &mut out)?;
            cx.compile_group_stage(&seg.group, &seg_order, &mut out)?;
        }
        let established = cx.compile_block_slice(&tpl.blocks, &mut out)?;

        let mut projected = None;
        let mut empty_defaults = None;
        match &tpl.demand {
            TerminalDemand::Rows(shape) | TerminalDemand::First(shape) => {
                if matches!(tpl.demand, TerminalDemand::First(_)) {
                    out.push(d([("$limit", lit(1i64))]));
                }
                if exact_output_total {
                    projected = watch::counted_projection(&cx, shape, &established, &mut out);
                } else {
                    match shape {
                        ProjectionShape::AllEntityColumns => {
                            if let Some(last_seg) = tpl.groups.last() {
                                let g = last_seg.group.generation;
                                let width = last_seg.group.slots.len();
                                let mut fields = vec![("_id".to_owned(), lit(0))];
                                for i in 0..width {
                                    fields.push((format!("c{i}"), lit(format!("$__g{g}_{i}"))));
                                }
                                out.push(d([("$project", Tpl::Doc(fields))]));
                                projected = Some(width);
                            } else {
                                out.push(d([("$project", d([("_id", lit(0))]))]));
                            }
                        }
                        ProjectionShape::Exprs(es) => {
                            let mut fields = vec![("_id".to_owned(), lit(0))];
                            fields.extend(cx.projected_fields(es));
                            out.push(d([("$project", Tpl::Doc(fields))]));
                            projected = Some(es.len());
                        }
                    }
                }
            }
            TerminalDemand::Aggregate(ops) => {
                cx.compile_aggregate_demand(ops, &established, &mut out)?;
                projected = Some(ops.len());
                empty_defaults = Some(ops.iter().map(|op| op.empty_scalar()).collect());
            }
            TerminalDemand::Count => out.push(d([("$count", lit("n"))])),
            TerminalDemand::Exists => {
                out.push(d([("$limit", lit(1i64))]));
                out.push(d([("$project", d([("_id", lit(1))]))]));
            }
        }
        Ok(MongoArtifact {
            pipeline: out,
            projected,
            outputs: tpl.output_types(),
            empty_defaults,
        })
    }
}

static MONGO_CACHE: ArtifactCache<MongoArtifact> = ArtifactCache::new();

/// Returns the compiled pipeline and whether it was a cache hit.
pub fn compile_cached_mongo(tpl: &PhysicalTemplate) -> Result<(Arc<MongoArtifact>, bool), MongoRefusal> {
    MONGO_CACHE.get_or_compile::<MongoCompiler>(tpl)
}

// ============================================================================
// Collection handles
// ============================================================================

/// Every `Queryable` entity is a MongoDB entity: the document shape comes from the schema.
pub trait MongoEntity: Queryable {}
impl<T: Queryable> MongoEntity for T {}

fn engine(e: impl std::fmt::Display) -> StorageError {
    StorageError::engine(e.to_string())
}

/// The driver's synchronous API must not run on an async runtime's thread.
fn off_runtime<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    std::thread::scope(|s| s.spawn(f).join()).unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// `scalar_of`, refusing a double where the value's type is not a float.
/// A BSON value as the value the query asked for. This is where a BSON date becomes a timestamp
/// or a calendar day again, binary a UUID, and a string an enum variant. A double is accepted
/// only where a float is expected: the server answers an overflowing integer expression with a
/// double, and that must not pass for the integer.
fn decode(ty: ValueType, v: Option<&Bson>) -> Result<Scalar, StorageError> {
    const MICROS_PER_DAY: i64 = 86_400_000_000;
    Ok(match (ty.kind, scalar_of(v)?) {
        (_, Scalar::Null) => Scalar::Null,
        (ValueKind::Bool, Scalar::Bool(v)) => Scalar::Bool(v),
        (ValueKind::I64, Scalar::I64(v)) => Scalar::I64(v),
        (ValueKind::U64, Scalar::I64(v)) if v >= 0 => Scalar::U64(v as u64),
        (ValueKind::U64, Scalar::Str(s)) => s.parse::<u64>().map(Scalar::U64).map_err(engine)?,
        (ValueKind::Str, Scalar::Str(v)) => Scalar::Str(v),
        (ValueKind::Bytes, Scalar::Bytes(v)) => Scalar::Bytes(v),
        (ValueKind::F64, Scalar::F64(v)) => Scalar::F64(v),
        (ValueKind::Timestamp, Scalar::Timestamp(v)) => Scalar::Timestamp(v),
        // A day is stored as its midnight.
        (ValueKind::Date, Scalar::Timestamp(v)) if v % MICROS_PER_DAY == 0 && i32::try_from(v / MICROS_PER_DAY).is_ok() => {
            Scalar::Date((v / MICROS_PER_DAY) as i32)
        }
        (ValueKind::Uuid, Scalar::Bytes(v)) if v.len() == 16 => Scalar::Uuid(u128::from_be_bytes(v.try_into().expect("16 bytes"))),
        (ValueKind::Enum(meta), Scalar::Str(name)) => match enum_value(meta, &name) {
            Some(value) => value,
            None => return Err(engine(format!("`{name}` is not a variant of the stored enum"))),
        },
        (kind, raw) => return Err(engine(format!("a stored {:?} is not a value of type {kind:?}", raw.kind()))),
    })
}

fn scalar_of(v: Option<&Bson>) -> Result<Scalar, StorageError> {
    Ok(match v {
        None | Some(Bson::Null) | Some(Bson::Undefined) => Scalar::Null,
        Some(Bson::Boolean(b)) => Scalar::Bool(*b),
        Some(Bson::Int32(n)) => Scalar::I64(i64::from(*n)),
        Some(Bson::Int64(n)) => Scalar::I64(*n),
        Some(Bson::String(s)) => Scalar::Str(s.clone()),
        Some(Bson::DateTime(t)) => Scalar::Timestamp(
            t.timestamp_millis().checked_mul(1_000).ok_or_else(|| engine("a stored date is out of range"))?,
        ),
        Some(Bson::Binary(b)) => Scalar::Bytes(b.bytes.clone()),
        Some(Bson::Double(v)) => Scalar::F64(Real(*v)),
        Some(other) => return Err(engine(format!("a projected value is never {other}"))),
    })
}

/// The entity as a document: one value per column at its schema path, so a nested struct is a
/// sub-document and an enum is its variant name. `None` is written as an explicit null.
pub fn to_document<T: MongoEntity>(row: &T) -> Result<Document, StorageError> {
    fn put(doc: &mut Document, path: &[&'static str], value: Bson) {
        match path {
            [last] => {
                doc.insert(*last, value);
            }
            [head, rest @ ..] => {
                if !doc.contains_key(*head) {
                    doc.insert(*head, Document::new());
                }
                if let Some(Bson::Document(inner)) = doc.get_mut(*head) {
                    put(inner, rest, value);
                }
            }
            [] => {}
        }
    }
    let mut doc = Document::new();
    for (col, value) in T::schema().columns.iter().zip(row.leaf_scalars()) {
        put(&mut doc, &col.path, bind_scalar(&value)?);
    }
    Ok(doc)
}

/// The entity read back from a document, column by column. A missing field reads as null.
pub fn from_document<T: MongoEntity>(doc: &Document) -> Result<T, StorageError> {
    T::try_from_row(&mut document_values::<T>(doc)?.into_iter()).map_err(StorageError::engine)
}

fn document_values<T: MongoEntity>(doc: &Document) -> Result<Vec<Scalar>, StorageError> {
    let mut values = Vec::with_capacity(T::LEAVES);
    for col in &T::schema().columns {
        let (last, parents) = col.path.split_last().expect("a column has a path");
        let mut cur = Some(doc);
        for seg in parents {
            cur = cur.and_then(|d| d.get_document(seg).ok());
        }
        values.push(decode(col.value_type(), cur.and_then(|d| d.get(last)))?);
    }
    Ok(values)
}

fn decode_out<T: MongoEntity, Out: FromRow>(art: &MongoArtifact, doc: &Document) -> Result<Out, StorageError> {
    match art.projected {
        Some(width) => {
            let mut row = Vec::with_capacity(width);
            for i in 0..width {
                row.push(decode(art.outputs[i], doc.get(format!("c{i}")))?);
            }
            Out::try_from_row(&mut row.into_iter()).map_err(StorageError::engine)
        }
        None if std::any::TypeId::of::<T>() == std::any::TypeId::of::<Out>() => {
            Out::try_from_row(&mut document_values::<T>(doc)?.into_iter())
                .map_err(StorageError::engine)
        }
        None => Out::from_entity(&from_document::<T>(doc)?)
            .ok_or_else(|| engine("the requested type cannot read this entity")),
    }
}

/// A queryable handle to one entity's collection: `tickets.query(|t| ..).await?`.
pub struct MongoCollection<T> {
    coll: mongodb::sync::Collection<Document>,
    _entity: PhantomData<fn() -> T>,
    join_group: Arc<()>,
    simple_collation: bool,
}
impl<T> Clone for MongoCollection<T> {
    fn clone(&self) -> Self {
        Self { coll: self.coll.clone(), _entity: PhantomData, join_group: self.join_group.clone(), simple_collation: self.simple_collation }
    }
}

impl<T: MongoEntity> MongoCollection<T> {
    pub fn new(coll: mongodb::sync::Collection<Document>) -> Self {
        Self { coll, _entity: PhantomData, join_group: Arc::new(()), simple_collation: false }
    }

    /// Connects to `uri` and opens `collection` in `database`. Safe to call inside an async
    /// runtime, unlike the driver's own synchronous constructor.
    pub fn connect(uri: &str, database: &str, collection: &str) -> Result<Self, StorageError> {
        off_runtime(|| {
            let client = mongodb::sync::Client::with_uri_str(uri).map_err(engine)?;
            Ok(Self::new(client.database(database).collection(collection)))
        })
    }

    pub fn collection(&self) -> &mongodb::sync::Collection<Document> {
        &self.coll
    }

    /// Appends `rows`, numbering `_id` from the collection's current size so that source order
    /// (ascending `_id`) is insertion order.
    pub fn insert_ordered(&self, rows: &[T]) -> Result<(), StorageError> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut docs = Vec::with_capacity(rows.len());
        for row in rows {
            docs.push(to_document(row)?);
        }
        off_runtime(|| {
            let base = self.coll.count_documents(Document::new()).run().map_err(engine)? as i64;
            for (i, doc) in docs.iter_mut().enumerate() {
                doc.insert("_id", base + i as i64);
            }
            self.coll.insert_many(docs).run().map(|_| ()).map_err(engine)
        })
    }

    /// A handle that can only see the documents matching `f`. The scope is held privately, kept
    /// apart from the caller's stages, and becomes the pipeline's first `$match`.
    pub fn scoped<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(&self, f: F) -> ScopedMongoCollection<T> {
        self.seal_scope(Plan::new().query(f))
    }

    /// Seals a saved filter ahead of all caller-supplied query stages.
    pub fn scoped_plan(&self, scope: &Plan<T>) -> Result<ScopedMongoCollection<T>, StorageError> {
        MongoArtifact::validator(scope)?;
        Ok(self.seal_scope(scope.clone()))
    }

    /// Seals a typed [`linqr::Filter`] ahead of all caller-supplied query stages.
    pub fn scoped_filter(&self, filter: &linqr::Filter<T>) -> Result<ScopedMongoCollection<T>, StorageError> {
        let scope = filter.clone().into_plan();
        MongoArtifact::validator(&scope)?;
        Ok(self.seal_scope(scope))
    }

    fn seal_scope(&self, mandatory_scope: Plan<T>) -> ScopedMongoCollection<T> {
        let mut inner = self.clone();
        inner.simple_collation = true;
        ScopedMongoCollection { inner, mandatory_scope }
    }

    fn run(&self, art: &MongoArtifact, params: &[Scalar]) -> Result<Vec<Document>, StorageError> {
        let pipeline = art.bind(params)?;
        off_runtime(|| {
            let mut aggregate = self.coll.aggregate(pipeline);
            if self.simple_collation {
                aggregate = aggregate.collation(simple_collation());
            }
            let cursor = aggregate.run().map_err(sum::mongo_error)?;
            cursor.map(|doc| doc.map_err(sum::mongo_error)).collect()
        })
    }

    /// Runs a row-returning pipeline and hydrates entities.
    pub fn exec_rows(&self, art: &MongoArtifact, params: &[Scalar]) -> Result<Vec<T>, StorageError> {
        self.run(art, params)?.iter().map(from_document).collect()
    }

    /// Entity rows (read through the schema) or projected rows (decoded value by value).
    pub fn exec_out<Out: FromRow>(&self, art: &MongoArtifact, params: &[Scalar]) -> Result<Vec<Out>, StorageError> {
        self.run(art, params)?.iter().map(|doc| decode_out::<T, Out>(art, doc)).collect()
    }

    pub fn exec_count(&self, art: &MongoArtifact, params: &[Scalar]) -> Result<usize, StorageError> {
        match self.run(art, params)?.first().map(|doc| doc.get("n")) {
            None => Ok(0),
            Some(Some(Bson::Int32(n))) => Ok(*n as usize),
            Some(Some(Bson::Int64(n))) => Ok(*n as usize),
            Some(other) => Err(engine(format!("unexpected count result {other:?}"))),
        }
    }

    pub fn exec_exists(&self, art: &MongoArtifact, params: &[Scalar]) -> Result<bool, StorageError> {
        Ok(!self.run(art, params)?.is_empty())
    }

    pub fn exec_projected(&self, art: &MongoArtifact, params: &[Scalar]) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let docs = self.run(art, params)?;
        match art.projected {
            Some(width) => docs
                .iter()
                .map(|doc| {
                    (0..width)
                        .map(|i| decode(art.outputs[i], doc.get(format!("c{i}"))))
                        .collect()
                })
                .collect(),
            None => docs.iter().map(document_values::<T>).collect(),
        }
    }

    pub fn exec_aggregate(&self, art: &MongoArtifact, params: &[Scalar]) -> Result<Vec<Scalar>, StorageError> {
        let docs = self.run(art, params)?;
        match docs.first() {
            Some(doc) => (0..art.outputs.len())
                .map(|i| decode(art.outputs[i], doc.get(format!("c{i}"))))
                .collect(),
            None => art
                .empty_defaults
                .clone()
                .ok_or_else(|| engine("expected an aggregate artifact")),
        }
    }

    fn rows<Out: FromRow>(&self, scope: Option<&Plan<T>>, plan: &LogicalPlan<T>, demand: TerminalDemand) -> Result<Vec<Out>, StorageError> {
        let (tpl, params) = lower_to_physical(scope, plan, demand);
        self.exec_out(&compile_cached_mongo(&tpl).map_err(StorageError::unsupported)?.0, &params)
    }
    fn counted(&self, scope: Option<&Plan<T>>, plan: &LogicalPlan<T>) -> Result<usize, StorageError> {
        let (tpl, params) = lower_to_physical(scope, plan, TerminalDemand::Count);
        self.exec_count(&compile_cached_mongo(&tpl).map_err(StorageError::unsupported)?.0, &params)
    }
    fn cardinality(
        &self,
        scope: Option<&Plan<T>>,
        plan: &LogicalPlan<T>,
        question: linqr::cardinality::Cardinality,
    ) -> Result<bool, StorageError> {
        if let Some(answer) = question.decisive(0) {
            return Ok(answer);
        }
        let bound = question.bound();
        // MongoDB's $limit takes a signed 64-bit integer.
        let selected = if i64::try_from(bound).is_ok() {
            let (template, params) = lower_bounded_count(scope, plan, bound);
            let (artifact, _) = compile_cached_mongo(&template).map_err(StorageError::unsupported)?;
            self.exec_count(&artifact, &params)?
        } else {
            self.counted(scope, plan)?
        };
        Ok(question.finish(selected))
    }
    fn any(&self, scope: Option<&Plan<T>>, plan: &LogicalPlan<T>) -> Result<bool, StorageError> {
        let (tpl, params) = lower_to_physical(scope, plan, TerminalDemand::Exists);
        self.exec_exists(&compile_cached_mongo(&tpl).map_err(StorageError::unsupported)?.0, &params)
    }
}

fn simple_collation() -> mongodb::options::Collation {
    mongodb::options::Collation::builder().locale("simple").build()
}

/// Document-scoped capability handle. `mandatory_scope` is private: a query built on this handle
/// cannot read, replace or widen it.
pub struct ScopedMongoCollection<T: Queryable> {
    inner: MongoCollection<T>,
    mandatory_scope: Plan<T>,
}
impl<T: Queryable> Clone for ScopedMongoCollection<T> {
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone(), mandatory_scope: self.mandatory_scope.clone() }
    }
}

impl<T: MongoEntity> ScopedMongoCollection<T> {
    /// Checks the row against the sealed filter before inserting it.
    pub fn insert_checked(&self, row: &T) -> Result<(), StorageError> {
        self.insert_ordered_checked(std::slice::from_ref(row))
    }

    /// Checks every row against the sealed filter before starting an ordered batch insert.
    pub fn insert_ordered_checked(&self, rows: &[T]) -> Result<(), StorageError> {
        MongoArtifact::validator(&self.mandatory_scope)?;
        for (index, row) in rows.iter().enumerate() {
            check_row_scope(&self.mandatory_scope, row, index)?;
        }
        self.inner.insert_ordered(rows)
    }
}

fn check_row_scope<T: MongoEntity>(
    scope: &Plan<T>,
    row: &T,
    row_index: usize,
) -> Result<(), StorageError> {
    let arena = scope.arena();
    for stage in scope.stages() {
        let LogicalStage::Filter(expr) = stage else {
            return Err(StorageError::unsupported(MongoRefusal::FilterPlanRequired));
        };
        if eval_expr(&arena.nodes, &arena.params, *expr, row)? != Scalar::Bool(true) {
            return Err(StorageError::value(MongoRefusal::ScopeViolation { row_index }));
        }
    }
    Ok(())
}

macro_rules! mongo_source {
    ($handle:ident, |$this:ident| $coll:expr, $scope:expr) => {
        // Implemented for `&handle`, so `db.query(..)` borrows the handle instead of consuming it.
        impl<T: MongoEntity> LinqSource for &$handle<T> {
            type Entity = T;
        }
        impl<T: MongoEntity> Executor for &$handle<T> {
            type Error = StorageError;
            fn fetch<Out: FromRow>(&self, plan: &LogicalPlan<T>, fetch: Fetch) -> Result<Vec<Out>, StorageError> {
                let $this = *self;
                $coll.rows($scope, plan, fetch.into())
            }
            fn count(&self, plan: &LogicalPlan<T>) -> Result<usize, StorageError> {
                let $this = *self;
                $coll.counted($scope, plan)
            }
            fn exists(&self, plan: &LogicalPlan<T>) -> Result<bool, StorageError> {
                let $this = *self;
                $coll.any($scope, plan)
            }
        }
        impl<T: MongoEntity> AsyncExecutor for &$handle<T> {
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
        impl<T: MongoEntity> AggregateSource for &$handle<T> {
            type AggregateResult<Out: FromRow> = Result<Out, StorageError>;

            fn run_aggregate<Out: FromRow>(
                self,
                plan: LogicalPlan<T>,
                ops: Vec<AggregateOp>,
            ) -> Result<Out, StorageError> {
                let $this = self;
                let (tpl, params) = lower_to_physical($scope, &plan, TerminalDemand::Aggregate(ops));
                let (artifact, _) = compile_cached_mongo(&tpl).map_err(StorageError::unsupported)?;
                let scalars = $coll.exec_aggregate(&artifact, &params)?;
                Out::try_from_row(&mut scalars.into_iter()).map_err(StorageError::engine)
            }
        }
        impl<T: MongoEntity> linqr::cardinality::CardinalitySource for &$handle<T> {
            type Decision = Ready<Result<bool, StorageError>>;

            fn run_cardinality(
                self,
                plan: LogicalPlan<T>,
                question: linqr::cardinality::Cardinality,
            ) -> Self::Decision {
                let $this = self;
                ready($coll.cardinality($scope, &plan, question))
            }
        }
        impl<T: MongoEntity> Terminals for &$handle<T> {
            type Count = Ready<Result<usize, StorageError>>;
            type Exists = Ready<Result<bool, StorageError>>;
            fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
                ready(Executor::count(&self, &plan))
            }
            fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
                ready(Executor::exists(&self, &plan))
            }
        }
    };
}
mongo_source!(MongoCollection, |c| c, None);
mongo_source!(ScopedMongoCollection, |c| c.inner, Some(&c.mandatory_scope));

// ============================================================================
// Locating a server for the live test suites
// ============================================================================

/// How the workspace's live suites find a MongoDB server.
pub mod live {
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;

    pub const URI_ENV: &str = "LINQR_TEST_MONGODB_URI";
    pub const LOCAL_URI: &str = "mongodb://127.0.0.1:27017";

    /// `LINQR_TEST_MONGODB_URI` when set; otherwise the local default if something accepts a TCP
    /// connection on `127.0.0.1:27017` within 150 ms; otherwise `None`.
    pub fn discover_uri() -> Option<String> {
        if let Ok(uri) = std::env::var(URI_ENV) {
            if !uri.trim().is_empty() {
                return Some(uri);
            }
        }
        let local = SocketAddr::from(([127, 0, 0, 1], 27017));
        TcpStream::connect_timeout(&local, Duration::from_millis(150)).ok().map(|_| LOCAL_URI.to_owned())
    }

    /// A scratch database for one test process. Collections are dropped by the tests that make
    /// them; a database with no collections no longer exists on the server.
    pub fn scratch_database(uri: &str) -> Result<mongodb::sync::Database, String> {
        crate::off_runtime(|| {
            let client = mongodb::sync::Client::with_uri_str(uri).map_err(|e| e.to_string())?;
            let db = client.database(&format!("linqr_test_{}", std::process::id()));
            db.run_command(mongodb::bson::doc! { "ping": 1 }).run().map_err(|e| e.to_string())?;
            Ok(db)
        })
    }

    /// A uniquely named collection holding `rows`, dropped with the value.
    pub struct Scratch<T: crate::MongoEntity>(pub crate::MongoCollection<T>);

    impl<T: crate::MongoEntity> Scratch<T> {
        pub fn seeded(db: &mongodb::sync::Database, rows: &[T]) -> Result<Self, crate::StorageError> {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let name = format!("c{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
            let scratch = Scratch(crate::MongoCollection::new(db.collection(&name)));
            scratch.0.insert_ordered(rows)?;
            Ok(scratch)
        }
    }

    impl<T: crate::MongoEntity> Drop for Scratch<T> {
        fn drop(&mut self) {
            let _ = crate::off_runtime(|| self.0.collection().drop().run());
        }
    }

    /// The scratch database of this process, connected once. Prints a notice and returns `None`
    /// when no server is reachable; panics when one is reachable but unusable.
    pub fn database() -> Option<&'static mongodb::sync::Database> {
        static DB: std::sync::OnceLock<Option<mongodb::sync::Database>> = std::sync::OnceLock::new();
        DB.get_or_init(|| {
            let Some(uri) = discover_uri() else {
                eprintln!("SKIPPED: no MongoDB at {LOCAL_URI} and {URI_ENV} is not set");
                return None;
            };
            Some(scratch_database(&uri).unwrap_or_else(|why| panic!("MongoDB at {uri} is unusable: {why}")))
        })
        .as_ref()
    }
}
