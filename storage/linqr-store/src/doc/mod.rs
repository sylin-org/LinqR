//! Shared pipeline compiler for LinqR document adapters.
//!
//! [`DocumentCompiler`] translates a [`PhysicalTemplate`] into a [`DocPipeline`].
//! It handles filters, inner and left joins with composite equijoin keys, relationship
//! checks, grouping, distinct rows, checked arithmetic, text search, and whole-query
//! aggregates.
//!
//! An [`ArtifactCache`] can reuse the pipeline across executions. The JsonDoc and
//! MongoDB adapters supply the concrete values for [`DocVal::Param`],
//! [`DocVal::PrefixRegex`], [`DocVal::SuffixRegex`], and [`DocVal::Relation`] when
//! they bind parameters, patterns, and collection names.

mod fold;

pub use crate::cache::{ArtifactCache, ArtifactCacheStats, PlanCompiler};
pub use crate::plan::{PhysicalTemplate, RelationSlot};
pub use fold::{
    COUNTED_ROW_FIELD, COUNTED_TOTAL_FIELD, INVALID_COLUMN_TAG, NON_FINITE_TAG, OVERFLOW_TAG,
    ZERO_DIVISOR_TAG, lower_decimal128_product,
};

use crate::plan::{
    ArithOp, CmpOp, ColType, ExprId, ExprNode, FieldId, GroupSegment, ParamId, PhysicalJoinKind,
    PhysicalOrdering, PhysicalSemiJoin, PhysicalSubquery, PhysicalWindow, ProjectionShape,
    QueryBlock, Scalar, Schema, SortDir, SortSpec, TRIM_WHITESPACE, TerminalDemand, TypedNode,
    ValueKind, ValueType, expression_is_fallible,
};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

/// The owner of the notes the document compiler reads from a schema.
pub const OWNER: &str = "document";

/// Name prefix of temporary sort-key fields added before `$sort` and removed with `$unset`.
pub const SORT_FIELD_PREFIX: &str = "__linqr_s";

/// The collection an entity is stored in: the `collection` note under `"document"`,
/// falling back to the `table` note under `"relational"`, or the type name in snake case
/// with a plain English plural (`user_accounts` for `UserAccount`).
pub fn collection_name(schema: &Schema) -> String {
    if let Some(name) = schema
        .note(OWNER, "collection")
        .or_else(|| schema.note("relational", "table"))
    {
        return name.to_owned();
    }
    crate::default_plural_name(schema.entity)
}

/// Dialect capabilities for document pipeline compilation.
///
/// Allows each document adapter (`linqr-jsondoc`, `linqr-mongodb`) to declare its
/// native capabilities upfront so [`DocumentCompiler`] emits the exact target
/// pipeline in a single pass with zero post-compilation AST rewriting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocDialect {
    /// Engine supports exact fixed-point decimal division (`$exactDecimalDiv`).
    pub exact_decimal_div: bool,
    /// Engine supports native exact fixed-point decimal multiplication (`$exactDecimalMul`);
    /// when `false`, multiplication lowers to checked Decimal128 aggregation operators.
    pub native_exact_decimal_mul: bool,
    /// Engine's `$toLower` / `$toUpper` perform full-Unicode case folding.
    pub unicode_case_fold: bool,
    /// Engine orders binary byte strings lexicographically byte-by-byte.
    pub bytes_order: bool,
    /// Engine evaluates `ExprNode::VectorDistance` operators (`$vecL2`, `$vecCosine`, `$vecInner`).
    pub vector_distance: bool,
}

impl DocDialect {
    /// Full-capability in-process document interpreter (`linqr-jsondoc`).
    pub const JSONDOC: Self = Self {
        exact_decimal_div: true,
        native_exact_decimal_mul: true,
        unicode_case_fold: true,
        bytes_order: true,
        vector_distance: true,
    };

    /// MongoDB server aggregation pipeline dialect (`linqr-mongodb`).
    pub const MONGODB: Self = Self {
        exact_decimal_div: false,
        native_exact_decimal_mul: false,
        unicode_case_fold: false,
        bytes_order: false,
        vector_distance: false,
    };
}

/// Engine-agnostic document value AST holding operators, dotted paths, and structural constants,
/// with holes for runtime query parameters ([`DocVal::Param`], [`DocVal::PrefixRegex`],
/// [`DocVal::SuffixRegex`]) and foreign collection names ([`DocVal::Relation`]). Never holds
/// a runtime [`Scalar`] value or collection name string.
#[derive(Clone, Debug, PartialEq)]
pub enum DocVal {
    Null,
    Bool(bool),
    I32(i32),
    I64(i64),
    F64(f64),
    Str(String),
    Doc(Vec<(Cow<'static, str>, DocVal)>),
    Arr(Vec<DocVal>),
    /// Runtime query parameter hole (bound from `&[Scalar]` at execution time).
    Param(ParamId),
    /// String parameter bound as an anchored, PCRE-escaped prefix regex (`^prefix`).
    PrefixRegex(ParamId),
    /// String parameter bound as an anchored, PCRE-escaped suffix regex (`suffix\z`).
    SuffixRegex(ParamId),
    /// Foreign relation name hole for `$lookup.from` (bound from `&[&str]` / relation slice).
    Relation(RelationSlot),
}

pub(crate) fn d<const N: usize>(pairs: [(&'static str, DocVal); N]) -> DocVal {
    DocVal::Doc(
        pairs
            .into_iter()
            .map(|(k, v)| (Cow::Borrowed(k), v))
            .collect(),
    )
}
pub(crate) fn arr<const N: usize>(items: [DocVal; N]) -> DocVal {
    DocVal::Arr(items.into())
}
pub(crate) fn lit_bool(b: bool) -> DocVal {
    DocVal::Bool(b)
}
pub(crate) fn lit_i32(n: i32) -> DocVal {
    DocVal::I32(n)
}
pub(crate) fn lit_i64(n: i64) -> DocVal {
    DocVal::I64(n)
}
pub(crate) fn lit_f64(x: f64) -> DocVal {
    DocVal::F64(x)
}
pub(crate) fn lit_str(s: impl Into<String>) -> DocVal {
    DocVal::Str(s.into())
}
pub(crate) fn null() -> DocVal {
    DocVal::Null
}
/// `x` is neither null nor missing.
pub(crate) fn present(x: DocVal) -> DocVal {
    d([("$gt", arr([x, null()]))])
}

/// Why `DocumentCompiler` declined a template shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocShapeRefusal {
    Operator(&'static str),
    UnsupportedJoinKey(ColType),
}

impl fmt::Display for DocShapeRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DocShapeRefusal::Operator(what) => {
                write!(f, "document pipeline does not translate `{what}`")
            }
            DocShapeRefusal::UnsupportedJoinKey(ty) => {
                write!(f, "document equijoin does not support key type `{ty:?}`")
            }
        }
    }
}
impl std::error::Error for DocShapeRefusal {}

/// Value-free, collection-name-free compiled document aggregation pipeline.
#[derive(Clone, Debug, PartialEq)]
pub struct DocPipeline {
    pub stages: Vec<DocVal>,
    /// Result contract emitted alongside the stages. Consumers never infer it from operator names.
    pub result: DocumentResult,
    /// Output types in slot order.
    pub outputs: Vec<ValueType>,
    /// Non-`None` when the pipeline relies on byte-wise ordering of `ValueKind::Bytes` (supported
    /// by `linqr-jsondoc`, refused by engines such as MongoDB that order binary by length first).
    pub bytes_order_op: Option<&'static str>,
    /// Number of `RelationSlot`s referenced (`>= 1`).
    pub relation_slots: usize,
}

/// The shape of one execution. Aggregate defaults apply only to empty aggregate results.
#[derive(Clone, Debug, PartialEq)]
pub enum DocumentResult {
    Documents,
    Projected,
    Aggregate(Vec<Scalar>),
    Count,
    Exists,
}

impl DocPipeline {
    /// Decode the result contract once per batch. Native adapters own field
    /// access and value conversion. Empty aggregate defaults are already scalars.
    pub fn decode_rows<D>(
        &self,
        docs: Vec<D>,
        document: impl FnMut(D) -> Result<Vec<Scalar>, crate::StorageError>,
        mut field: impl FnMut(&mut D, &str, ValueType) -> Result<Scalar, crate::StorageError>,
        count: impl FnOnce(&[D]) -> Result<usize, crate::StorageError>,
    ) -> Result<Vec<Vec<Scalar>>, crate::StorageError> {
        match &self.result {
            DocumentResult::Count => Ok(vec![vec![Scalar::U64(count(&docs)? as u64)]]),
            DocumentResult::Exists => Ok(vec![vec![Scalar::Bool(!docs.is_empty())]]),
            DocumentResult::Documents => docs.into_iter().map(document).collect(),
            DocumentResult::Aggregate(defaults) if docs.is_empty() => Ok(vec![defaults.clone()]),
            DocumentResult::Aggregate(_) if docs.len() != 1 => Err(crate::StorageError::engine(
                "expected one aggregate document",
            )),
            DocumentResult::Projected | DocumentResult::Aggregate(_) => {
                let columns: Vec<_> = self.columns().collect();
                docs.into_iter()
                    .map(|mut doc| {
                        columns
                            .iter()
                            .map(|(key, ty)| field(&mut doc, key, *ty))
                            .collect()
                    })
                    .collect()
            }
        }
    }

    /// Both JSON and BSON expose projected fields under the same ordered names.
    pub fn columns(&self) -> impl Iterator<Item = (String, ValueType)> + '_ {
        self.outputs
            .iter()
            .enumerate()
            .map(|(i, ty)| (format!("c{i}"), *ty))
    }
}

fn push_escaped_pcre(out: &mut String, raw: &str) {
    for ch in raw.chars() {
        if matches!(
            ch,
            '\\' | '^'
                | '$'
                | '.'
                | '|'
                | '?'
                | '*'
                | '+'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '-'
                | '#'
                | '/'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
}

/// Escapes every character that is special in a PCRE pattern and anchors with `^`.
pub fn escape_regex_prefix(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    out.push('^');
    push_escaped_pcre(&mut out, raw);
    out
}

/// Escapes every character that is special in a PCRE pattern and anchors at the absolute end with `\z`.
pub fn escape_regex_suffix(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    push_escaped_pcre(&mut out, raw);
    out.push_str("\\z");
    out
}

#[derive(Default)]
pub(crate) struct FoldCaptures {
    pub(crate) fields: BTreeSet<FieldId>,
    pub(crate) group_slots: BTreeSet<(u16, u16)>,
}

#[derive(Clone, Copy)]
pub(crate) struct SemiJoinLeft<'a> {
    pub(crate) left_width: u16,
    pub(crate) right_schema: &'static Schema,
    pub(crate) captures: &'a RefCell<BTreeSet<FieldId>>,
}

pub(crate) type DocFields = Vec<(Cow<'static, str>, DocVal)>;

pub(crate) struct Cx<'a> {
    pub(crate) schema: &'static Schema,
    pub(crate) nodes: &'a [TypedNode],
    pub(crate) strip_left_prefix: usize,
    pub(crate) fold: Option<&'a RefCell<FoldCaptures>>,
    pub(crate) semi_join_left: Option<SemiJoinLeft<'a>>,
    pub(crate) bytes_order_op: &'a Cell<Option<&'static str>>,
    pub(crate) syn: &'a str,
    pub(crate) dialect: DocDialect,
}

impl Cx<'_> {
    pub(crate) fn node(&self, id: ExprId) -> &ExprNode {
        &self.nodes[id.0 as usize].op
    }

    pub(crate) fn ty(&self, id: ExprId) -> ValueType {
        self.nodes[id.0 as usize].ty
    }

    pub(crate) fn record_bytes_order(&self, op: &'static str) {
        if self.bytes_order_op.get().is_none() {
            self.bytes_order_op.set(Some(op));
        }
    }

    pub(crate) fn path(&self, f: FieldId) -> String {
        let full = &self.schema.col(f).path;
        let slice = if self.strip_left_prefix > 0 {
            debug_assert!(full.len() > self.strip_left_prefix);
            debug_assert!(
                full[..self.strip_left_prefix]
                    .iter()
                    .all(|&seg| seg == "left")
            );
            &full[self.strip_left_prefix..]
        } else {
            full.as_slice()
        };
        slice.join(".")
    }

    pub(crate) fn field(&self, f: FieldId) -> DocVal {
        if let Some(sj) = &self.semi_join_left {
            if f.0 < sj.left_width {
                sj.captures.borrow_mut().insert(f);
                return lit_str(format!("$$l{}", f.0));
            }
            let right_path = sj
                .right_schema
                .col(FieldId(f.0 - sj.left_width))
                .path
                .join(".");
            return lit_str(format!("${right_path}"));
        }
        if let Some(cap) = self.fold {
            cap.borrow_mut().fields.insert(f);
            lit_str(format!("$$this.f{}", f.0))
        } else {
            lit_str(format!("${}", self.path(f)))
        }
    }

    pub(crate) fn group_slot(&self, generation: u16, slot: u16) -> DocVal {
        if let Some(cap) = self.fold {
            cap.borrow_mut().group_slots.insert((generation, slot));
            lit_str(format!("$$this.g{generation}_{slot}"))
        } else {
            lit_str(format!("${}g{generation}_{slot}", self.syn))
        }
    }

    fn nullable(&self, id: ExprId) -> bool {
        self.ty(id).nullable
    }

    /// Whether a comparison guards this operand against an absent or null value. A stored
    /// document can lack a column the entity declares as required, so a column read is
    /// guarded whatever its declared type.
    fn guarded(&self, id: ExprId) -> bool {
        self.nullable(id) || matches!(self.node(id), ExprNode::Field(_))
    }

    /// A predicate in expression form. A Boolean column is compared with `true`, as the
    /// `{path: true}` query form compares it, so a stored value of another type is not
    /// truthy.
    pub(crate) fn test(&self, id: ExprId) -> DocVal {
        match self.node(id) {
            ExprNode::Field(_) | ExprNode::GroupSlot { .. } => {
                d([("$eq", arr([self.agg(id), lit_bool(true)]))])
            }
            _ => self.agg(id),
        }
    }

    /// The conjuncts of a checked filter that precede its first checked conjunct, in query
    /// operator form. A row that fails one of them fails the filter before anything can
    /// raise, so they can also run as an ordinary match ahead of the expression form. A
    /// mandatory scope sits there, and then decides the same rows whatever the caller's
    /// filter adds.
    pub(crate) fn safe_prefix(&self, id: ExprId) -> Option<DocVal> {
        if !matches!(self.node(id), ExprNode::And(_)) {
            return None;
        }
        let mut safe = Vec::new();
        crate::plan::visit_infallible_prefix(self.nodes, id, &mut |c| safe.push(self.matcher(c)));
        match safe.len() {
            0 => None,
            1 => safe.into_iter().next(),
            _ => Some(d([("$and", DocVal::Arr(safe))])),
        }
    }

    /// Aggregation expression with LinqR's two-valued, null-as-absent semantics.
    pub(crate) fn agg(&self, id: ExprId) -> DocVal {
        let many = |op: &'static str, v: &[ExprId]| {
            d([(op, DocVal::Arr(v.iter().map(|x| self.test(*x)).collect()))])
        };
        match self.node(id) {
            ExprNode::ConstBool(b) => d([("$literal", lit_bool(*b))]),
            ExprNode::Field(f) => self.field(*f),
            ExprNode::GroupSlot {
                generation, slot, ..
            } => self.group_slot(*generation, *slot),
            ExprNode::Param(p) => d([("$literal", DocVal::Param(*p))]),
            ExprNode::Not(x) => d([("$not", arr([self.test(*x)]))]),
            ExprNode::And(v) | ExprNode::Or(v) if expression_is_fallible(self.nodes, id) => {
                let and = matches!(self.node(id), ExprNode::And(_));
                v.iter().rev().fold(lit_bool(and), |rest, &child| {
                    let test = self.test(child);
                    let arms = if and {
                        [test, rest, lit_bool(false)]
                    } else {
                        [test, lit_bool(true), rest]
                    };
                    d([("$cond", arr(arms))])
                })
            }
            ExprNode::And(v) => many("$and", v),
            ExprNode::Or(v) => many("$or", v),
            ExprNode::Cmp(op, l, r) => {
                let name = comparison_name(*op);
                let ordered = op.is_ordered();
                if ordered
                    && (self.ty(*l).kind == ValueKind::Bytes
                        || self.ty(*r).kind == ValueKind::Bytes)
                {
                    self.record_bytes_order("byte-string ordering");
                }
                let side = |x: ExprId| if ordered { self.ranked(x) } else { self.agg(x) };
                let mut parts: Vec<DocVal> = [*l, *r]
                    .into_iter()
                    .filter(|x| self.guarded(*x))
                    .map(|x| present(self.agg(x)))
                    .collect();
                // A stored name that the enum does not declare has no rank, and no order.
                if ordered {
                    parts.extend(
                        [*l, *r]
                            .into_iter()
                            .filter(|x| {
                                self.ty(*x).is_enum()
                                    && !matches!(self.node(*x), ExprNode::Param(_))
                            })
                            .map(|x| d([("$gte", arr([self.ranked(x), lit_i32(0)]))])),
                    );
                }
                parts.push(d([(name, arr([side(*l), side(*r)]))]));
                if parts.len() == 1 {
                    parts.pop().expect("one part")
                } else {
                    d([("$and", DocVal::Arr(parts))])
                }
            }
            ExprNode::Arith(op, l, r) => {
                let (a, b) = (self.agg(*l), self.agg(*r));
                match self.ty(id).kind {
                    ValueKind::Decimal => fold::checked_decimal_arith(self.dialect, *op, a, b),
                    ValueKind::I64 => fold::checked_i64_arith(*op, a, b),
                    ValueKind::U64 => fold::checked_u64_arith(*op, a, b),
                    ValueKind::F64 => fold::checked_f64_arith(*op, a, b),
                    ValueKind::Null => null(),
                    other => unreachable!("unsupported arithmetic kind `{other:?}`"),
                }
            }
            ExprNode::VectorDistance { metric, lhs, rhs } => {
                let op_name = match metric {
                    linqr::VectorMetric::L2 => "$vecL2",
                    linqr::VectorMetric::Cosine => "$vecCosine",
                    linqr::VectorMetric::InnerProduct => "$vecInner",
                };
                d([(op_name, arr([self.agg(*lhs), self.agg(*rhs)]))])
            }
            ExprNode::IsNull(x) => d([("$lte", arr([self.agg(*x), null()]))]),
            ExprNode::IsNotNull(x) => present(self.agg(*x)),
            ExprNode::EqNullable(l, r) => d([("$eq", arr([self.null_or(*l), self.null_or(*r)]))]),
            ExprNode::NeNullable(l, r) => d([("$ne", arr([self.null_or(*l), self.null_or(*r)]))]),
            ExprNode::Coalesce(l, r) => d([("$ifNull", arr([self.agg(*l), self.agg(*r)]))]),
            ExprNode::Trim(x) => d([(
                "$trim",
                d([("input", self.agg(*x)), ("chars", lit_str(TRIM_WHITESPACE))]),
            )]),
            ExprNode::Lower(x) => self.unless_null(*x, "$toLower"),
            ExprNode::Upper(x) => self.unless_null(*x, "$toUpper"),
            ExprNode::ByteLen(x) => self.unless_null(*x, "$strLenBytes"),
            ExprNode::CharCount(x) => self.unless_null(*x, "$strLenCP"),
            ExprNode::StartsWith(x, p) | ExprNode::EndsWith(x, p) => {
                let input = self.agg(*x);
                let regex = if matches!(self.node(id), ExprNode::StartsWith(..)) {
                    DocVal::PrefixRegex(*p)
                } else {
                    DocVal::SuffixRegex(*p)
                };
                let test = d([(
                    "$regexMatch",
                    d([("input", input.clone()), ("regex", regex)]),
                )]);
                if self.nullable(*x) {
                    fold::cond(present(input), test, lit_bool(false))
                } else {
                    test
                }
            }
            ExprNode::Matches(..) => unreachable!("validated before document emission"),
            ExprNode::Contains(x, p) => {
                let input = self.agg(*x);
                let found = d([(
                    "$gte",
                    arr([
                        d([(
                            "$indexOfBytes",
                            arr([input.clone(), d([("$literal", DocVal::Param(*p))])]),
                        )]),
                        lit_i32(0),
                    ]),
                )]);
                if self.nullable(*x) {
                    fold::cond(present(input), found, lit_bool(false))
                } else {
                    found
                }
            }
            ExprNode::InSet(f, p) => {
                let field = self.agg(*f);
                let field = if self.nullable(*f) {
                    d([("$ifNull", arr([field, null()]))])
                } else {
                    field
                };
                d([("$in", arr([field, d([("$literal", DocVal::Param(*p))])]))])
            }
            ExprNode::CaseWhen { arms, else_expr } => {
                let branches = arms
                    .iter()
                    .map(|(c, v)| d([("case", self.test(*c)), ("then", self.agg(*v))]))
                    .collect();
                d([(
                    "$switch",
                    d([
                        ("branches", DocVal::Arr(branches)),
                        ("default", self.agg(*else_expr)),
                    ]),
                )])
            }
            _ => unreachable!("unsupported expression node rejected by validate_nodes"),
        }
    }

    pub(crate) fn null_or(&self, id: ExprId) -> DocVal {
        if self.nullable(id) {
            d([("$ifNull", arr([self.agg(id), null()]))])
        } else {
            self.agg(id)
        }
    }

    fn unless_null(&self, x: ExprId, op: &'static str) -> DocVal {
        let value = d([(op, self.agg(x))]);
        if self.nullable(x) {
            fold::cond(present(self.agg(x)), value, null())
        } else {
            value
        }
    }

    /// Declaration-order rank for an enum-typed expression, wherever order matters.
    pub(crate) fn ranked(&self, id: ExprId) -> DocVal {
        let ty = self.ty(id);
        let Some(meta) = ty.enum_meta() else {
            return self.agg(id);
        };
        let names = DocVal::Arr(meta.variants.iter().map(|v| lit_str(*v)).collect());
        let rank = d([("$indexOfArray", arr([names, self.agg(id)]))]);
        if ty.nullable {
            fold::cond(present(self.agg(id)), rank, null())
        } else {
            rank
        }
    }

    /// Compiles a predicate into a `$match` document, preferring two-valued query operators when
    /// equivalent and falling back to `$expr` otherwise.
    pub(crate) fn matcher(&self, id: ExprId) -> DocVal {
        let field = |x: ExprId| match self.node(x) {
            ExprNode::Field(f) => Some(self.path(*f)),
            ExprNode::GroupSlot {
                generation, slot, ..
            } => Some(format!("{}g{generation}_{slot}", self.syn)),
            _ => None,
        };
        let param = |x: ExprId| match self.node(x) {
            ExprNode::Param(p) => Some(*p),
            _ => None,
        };
        let on = |path: String, op: &'static str, value: DocVal| {
            DocVal::Doc(vec![(Cow::Owned(path), d([(op, value)]))])
        };
        let many = |op: &'static str, v: &[ExprId]| {
            d([(
                op,
                DocVal::Arr(v.iter().map(|x| self.matcher(*x)).collect()),
            )])
        };

        match self.node(id) {
            ExprNode::ConstBool(true) => DocVal::Doc(Vec::new()),
            ExprNode::And(_) | ExprNode::Or(_) if expression_is_fallible(self.nodes, id) => {
                // The expression keeps every conjunct in order. The safe prefix also runs as
                // an ordinary match, so both forms must accept a row.
                let checked = d([("$expr", self.agg(id))]);
                match self.safe_prefix(id) {
                    Some(prefix) => d([("$and", arr([prefix, checked]))]),
                    None => checked,
                }
            }
            ExprNode::And(v) => many("$and", v),
            ExprNode::Or(v) => many("$or", v),
            ExprNode::Not(x) => d([("$nor", arr([self.matcher(*x)]))]),
            ExprNode::Field(f) => DocVal::Doc(vec![(Cow::Owned(self.path(*f)), lit_bool(true))]),
            ExprNode::GroupSlot {
                generation, slot, ..
            } => DocVal::Doc(vec![(
                Cow::Owned(format!("{}g{generation}_{slot}", self.syn)),
                lit_bool(true),
            )]),
            ExprNode::Cmp(op, l, r) => {
                let ordered = op.is_ordered();
                if ordered
                    && (self.ty(*l).kind == ValueKind::Bytes
                        || self.ty(*r).kind == ValueKind::Bytes)
                {
                    self.record_bytes_order("byte-string ordering");
                }
                let sides = match (field(*l), param(*r), param(*l), field(*r)) {
                    (Some(path), Some(p), ..) => Some((path, *op, p, *l, *r)),
                    (_, _, Some(p), Some(path)) => Some((path, op.reversed(), p, *r, *l)),
                    _ => None,
                };
                if let Some((path, op, p, field_id, param_id)) = sides {
                    let null_param = self.ty(param_id).kind == ValueKind::Null;
                    if !(ordered && self.ty(field_id).is_enum()) && !null_param {
                        return if op == CmpOp::Ne {
                            on(path, "$nin", arr([DocVal::Param(p), null()]))
                        } else {
                            on(path, comparison_name(op), DocVal::Param(p))
                        };
                    }
                }
                d([("$expr", self.agg(id))])
            }
            ExprNode::IsNull(x) => match field(*x) {
                Some(path) => DocVal::Doc(vec![(Cow::Owned(path), null())]),
                None => d([("$expr", self.agg(id))]),
            },
            ExprNode::IsNotNull(x) => match field(*x) {
                Some(path) => on(path, "$ne", null()),
                None => d([("$expr", self.agg(id))]),
            },
            ExprNode::EqNullable(l, r) | ExprNode::NeNullable(l, r) => {
                let op = if matches!(self.node(id), ExprNode::EqNullable(..)) {
                    "$eq"
                } else {
                    "$ne"
                };
                match (field(*l), param(*r), param(*l), field(*r)) {
                    (Some(path), Some(p), ..) | (_, _, Some(p), Some(path)) => {
                        on(path, op, DocVal::Param(p))
                    }
                    _ => d([("$expr", self.agg(id))]),
                }
            }
            ExprNode::InSet(x, p) => match field(*x) {
                Some(path) => on(path, "$in", DocVal::Param(*p)),
                None => d([("$expr", self.agg(id))]),
            },
            ExprNode::StartsWith(x, p) => match field(*x) {
                Some(path) => on(path, "$regex", DocVal::PrefixRegex(*p)),
                None => d([("$expr", self.agg(id))]),
            },
            ExprNode::EndsWith(x, p) => match field(*x) {
                Some(path) => on(path, "$regex", DocVal::SuffixRegex(*p)),
                None => d([("$expr", self.agg(id))]),
            },
            _ => d([("$expr", self.agg(id))]),
        }
    }

    pub(crate) fn sort_fields(
        &self,
        keys: &[SortSpec],
        materialize: bool,
    ) -> (DocFields, DocFields) {
        let (mut computed, mut spec, mut seen) = (Vec::new(), Vec::new(), Vec::<String>::new());
        for (i, k) in keys.iter().enumerate() {
            let direct = match self.node(k.expr) {
                ExprNode::Field(f) if !self.ty(k.expr).is_enum() => Some(self.path(*f)),
                ExprNode::GroupSlot {
                    generation, slot, ..
                } if !self.ty(k.expr).is_enum() => {
                    Some(format!("{}g{generation}_{slot}", self.syn))
                }
                _ => None,
            };
            let temporary = format!("{SORT_FIELD_PREFIX}{i}");
            let source_name = direct.as_ref().unwrap_or(&temporary);
            let name = if direct.is_none() || materialize {
                computed.push((Cow::Owned(temporary.clone()), self.ranked(k.expr)));
                &temporary
            } else {
                source_name
            };
            if !seen.contains(source_name) {
                seen.push(source_name.clone());
                spec.push((
                    Cow::Owned(name.clone()),
                    lit_i32(if k.dir == SortDir::Asc { 1 } else { -1 }),
                ));
            }
        }
        spec.push((Cow::Borrowed("_id"), lit_i32(1)));
        (computed, spec)
    }

    fn sort(&self, keys: &[SortSpec], out: &mut Vec<DocVal>) {
        let (computed, spec) = self.sort_fields(keys, false);
        let temporaries: Vec<DocVal> = computed
            .iter()
            .map(|(name, _)| lit_str(name.as_ref()))
            .collect();
        if !computed.is_empty() {
            out.push(d([("$addFields", DocVal::Doc(computed))]));
        }
        out.push(d([("$sort", DocVal::Doc(spec))]));
        if !temporaries.is_empty() {
            out.push(d([("$unset", DocVal::Arr(temporaries))]));
        }
    }

    pub(crate) fn projected_fields<'a>(
        &'a self,
        exprs: &'a [ExprId],
    ) -> impl Iterator<Item = (Cow<'static, str>, DocVal)> + 'a {
        exprs
            .iter()
            .enumerate()
            .map(|(i, e)| (Cow::Owned(format!("c{i}")), self.agg(*e)))
    }

    fn compile_semi_join(
        &self,
        sj: &PhysicalSemiJoin,
        out: &mut Vec<DocVal>,
    ) -> Result<(), DocShapeRefusal> {
        let mut let_vars = Vec::with_capacity(sj.key_pairs.len());
        let mut match_preds = Vec::with_capacity(sj.key_pairs.len() * 3);

        for (i, ((left_key, right_slot), &(_, right_key))) in
            sj.key_slots().zip(sj.key_pairs.iter()).enumerate()
        {
            let left_col = self.schema.col(left_key);
            validate_join_key(left_col.ty)?;
            let right_col = sj.right.schema.col(right_key);
            validate_join_key(right_col.ty)?;

            let left_path = self.path(left_key);
            let right_path = match sj.right.groups.last() {
                Some(segment) => {
                    format!("{}g{}_{}", self.syn, segment.group.generation, right_slot)
                }
                None => right_col.path.join("."),
            };

            let var_name = format!("k{i}");
            let var_ref = lit_str(format!("$${var_name}"));
            let right_ref = lit_str(format!("${right_path}"));
            let_vars.push((Cow::Owned(var_name), lit_str(format!("$left.{left_path}"))));
            match_preds.push(present(var_ref.clone()));
            match_preds.push(present(right_ref.clone()));
            match_preds.push(d([("$eq", arr([right_ref, var_ref]))]));
        }

        let mut foreign = Vec::new();
        compile_subquery(&sj.right, self.dialect, self.bytes_order_op, &mut foreign)?;
        if !match_preds.is_empty() {
            foreign.push(d([(
                "$match",
                d([("$expr", d([("$and", DocVal::Arr(match_preds))]))]),
            )]));
        }
        if let Some(res) = &sj.residual {
            validate_nodes(&res.nodes, self.dialect)?;
            let left_captures = RefCell::new(BTreeSet::new());
            let res_cx = Cx {
                schema: res.schema,
                nodes: &res.nodes,
                strip_left_prefix: 0,
                fold: None,
                semi_join_left: Some(SemiJoinLeft {
                    left_width: res.left_width,
                    right_schema: sj.right.schema,
                    captures: &left_captures,
                }),
                bytes_order_op: self.bytes_order_op,
                syn: self.syn,
                dialect: self.dialect,
            };
            let res_expr = res_cx.test(res.root);
            for lf in left_captures.into_inner() {
                let_vars.push((
                    Cow::Owned(format!("l{}", lf.0)),
                    lit_str(format!("$left.{}", self.path(lf))),
                ));
            }
            foreign.push(d([("$match", d([("$expr", res_expr)]))]));
        }
        foreign.push(d([("$limit", lit_i64(1))]));
        foreign.push(d([(
            "$project",
            d([
                ("_id", lit_i32(0)),
                ("matched", d([("$literal", lit_bool(true))])),
            ]),
        )]));

        out.push(d([("$replaceWith", d([("left", lit_str("$$ROOT"))]))]));
        out.push(d([(
            "$lookup",
            d([
                ("from", DocVal::Relation(sj.relation_slot)),
                ("let", DocVal::Doc(let_vars)),
                ("pipeline", DocVal::Arr(foreign)),
                ("as", lit_str("right")),
            ]),
        )]));
        out.push(d([(
            "$match",
            d([("right.0", d([("$exists", lit_bool(sj.presence))]))]),
        )]));
        out.push(d([("$replaceWith", lit_str("$left"))]));
        Ok(())
    }

    fn compile_groups(
        &self,
        groups: &[GroupSegment],
        out: &mut Vec<DocVal>,
    ) -> Result<(), DocShapeRefusal> {
        for seg in groups {
            let order = self.compile_block_slice(&seg.blocks, out)?;
            self.compile_group_stage(&seg.group, &order, out)?;
            if seg.must_evaluate {
                self.consume_stage(&[], false, out);
            }
        }
        Ok(())
    }

    // A full-frame count consumes the complete row before any later match or
    // limit. Restore it through the envelope so a filter cannot cross the frame.
    fn consume_stage(&self, order: &[SortSpec], empty: bool, out: &mut Vec<DocVal>) {
        self.counted_rows(lit_str("$$ROOT"), order, out);
        let comparison = if empty { "$eq" } else { "$gt" };
        out.push(d([(
            "$match",
            d([(COUNTED_TOTAL_FIELD, d([(comparison, lit_i64(0))]))]),
        )]));
        out.push(d([(
            "$replaceWith",
            lit_str(format!("${COUNTED_ROW_FIELD}")),
        )]));
    }

    fn compile_block_slice(
        &self,
        blocks: &[QueryBlock],
        out: &mut Vec<DocVal>,
    ) -> Result<Vec<SortSpec>, DocShapeRefusal> {
        let mut established: Vec<SortSpec> = Vec::new();
        let mut in_id_order = false;

        for (index, block) in blocks.iter().enumerate() {
            if let Some(gw) = &block.group_window {
                if gw
                    .order
                    .iter()
                    .any(|k| self.ty(k.expr).kind == ValueKind::Bytes)
                {
                    self.record_bytes_order("order by a byte string");
                }
                if !gw.order.is_empty() {
                    self.sort(&gw.order, out);
                } else if !in_id_order {
                    out.push(d([("$sort", d([("_id", lit_i32(1))]))]));
                }
                let group_id = if gw.keys.is_empty() {
                    null()
                } else {
                    DocVal::Doc(
                        gw.keys
                            .iter()
                            .enumerate()
                            .map(|(ki, &ke)| {
                                (Cow::Owned(format!("k{ki}")), self.group_key_expr(ke))
                            })
                            .collect(),
                    )
                };
                let rows_field = format!("{}gw_rows", self.syn);
                let rows_ref = lit_str(format!("${rows_field}"));
                out.push(d([(
                    "$group",
                    DocVal::Doc(vec![
                        (Cow::Borrowed("_id"), group_id),
                        (
                            Cow::Owned(rows_field.clone()),
                            d([("$push", lit_str("$$ROOT"))]),
                        ),
                    ]),
                )]));
                let sliced = match gw.window {
                    PhysicalWindow::Empty => DocVal::Arr(Vec::new()),
                    PhysicalWindow::Unbounded => rows_ref.clone(),
                    PhysicalWindow::Take(take) => {
                        d([("$slice", arr([rows_ref.clone(), DocVal::Param(take)]))])
                    }
                    PhysicalWindow::Offset {
                        skip,
                        take: Some(take),
                    } => d([(
                        "$slice",
                        arr([rows_ref.clone(), DocVal::Param(skip), DocVal::Param(take)]),
                    )]),
                    PhysicalWindow::Offset { skip, take: None } => d([(
                        "$slice",
                        arr([
                            rows_ref.clone(),
                            DocVal::Param(skip),
                            d([("$max", arr([lit_i32(1), d([("$size", rows_ref.clone())])]))]),
                        ]),
                    )]),
                };
                out.push(d([(
                    "$project",
                    DocVal::Doc(vec![
                        (Cow::Borrowed("_id"), lit_i32(0)),
                        (Cow::Owned(rows_field.clone()), sliced),
                    ]),
                )]));
                out.push(d([("$unwind", rows_ref.clone())]));
                out.push(d([("$replaceWith", rows_ref)]));
                established.clear();
                in_id_order = false;
                continue;
            }
            // Establish the input order before a fallible predicate. Sorting its
            // output to implement a limit would force all later predicates.
            let checked = block.checked_filter(self.nodes);
            if checked
                && block.window != PhysicalWindow::Unbounded
                && established.is_empty()
                && !in_id_order
            {
                out.push(d([("$sort", d([("_id", lit_i32(1))]))]));
                in_id_order = true;
            }
            if let Some(f) = block
                .filter
                .filter(|_| !checked || block.window != PhysicalWindow::Empty)
            {
                if checked && block.window != PhysicalWindow::Unbounded {
                    // A match can migrate into the source cursor and evaluate
                    // the rest of its batch. Keep this decision on the current
                    // document, downstream of the established order.
                    if let Some(prefix) = self.safe_prefix(f) {
                        out.push(d([("$match", prefix)]));
                    }
                    let keep = d([(
                        "$cond",
                        arr([self.test(f), lit_str("$$KEEP"), lit_str("$$PRUNE")]),
                    )]);
                    out.push(d([("$redact", keep)]));
                } else {
                    out.push(d([("$match", self.matcher(f))]));
                }
            }
            for sj in &block.semi_joins {
                self.compile_semi_join(sj, out)?;
            }
            if let PhysicalOrdering::By(keys) = &block.ordering {
                if keys
                    .iter()
                    .any(|k| self.ty(k.expr).kind == ValueKind::Bytes)
                {
                    self.record_bytes_order("order by a byte string");
                }
                // The block already includes the effective stable tie breakers.
                established.clone_from(keys);
            }
            // A computed sort already reads every key, even for a top-k window.
            // Protect it only where a later match can move ahead of that sort.
            let later_stage = index + 1 < blocks.len();
            let windowed = block.window != PhysicalWindow::Unbounded;
            let drain_filter = checked && later_stage && !windowed;
            let next_checks_input = blocks
                .get(index + 1)
                .is_some_and(|next| next.checked_filter(self.nodes) || next.checked_order());
            let protect_sort = (block.checked_order()
                && (block.window == PhysicalWindow::Empty || (later_stage && !windowed)))
                || (next_checks_input && !established.is_empty() && !windowed);
            if drain_filter || protect_sort {
                let empty = block.window == PhysicalWindow::Empty;
                self.consume_stage(&established, empty, out);
                if empty {
                    continue;
                }
                in_id_order = established.is_empty();
            } else if matches!(block.ordering, PhysicalOrdering::By(_)) {
                self.sort(&established, out);
            }
            if block.window != PhysicalWindow::Unbounded && established.is_empty() && !in_id_order {
                out.push(d([("$sort", d([("_id", lit_i32(1))]))]));
                in_id_order = true;
            }
            match block.window {
                PhysicalWindow::Unbounded => {}
                PhysicalWindow::Empty => {
                    out.push(d([(
                        "$match",
                        d([("_id", d([("$exists", lit_bool(false))]))]),
                    )]));
                }
                PhysicalWindow::Take(take) => out.push(d([("$limit", DocVal::Param(take))])),
                PhysicalWindow::Offset { skip, take } => {
                    out.push(d([("$skip", DocVal::Param(skip))]));
                    if let Some(take) = take {
                        out.push(d([("$limit", DocVal::Param(take))]));
                    }
                }
            }
        }

        Ok(established)
    }
}

fn validate_join_key(ty: ColType) -> Result<(), DocShapeRefusal> {
    match ty {
        ColType::I64
        | ColType::U64
        | ColType::Text
        | ColType::Bool
        | ColType::Sym
        | ColType::Decimal
        | ColType::Uuid
        | ColType::Date
        | ColType::Timestamp
        | ColType::Bytes
        | ColType::F64 => Ok(()),
        _ => Err(DocShapeRefusal::UnsupportedJoinKey(ty)),
    }
}

fn validate_nodes(nodes: &[TypedNode], dialect: DocDialect) -> Result<(), DocShapeRefusal> {
    for n in nodes {
        match n.op {
            ExprNode::Matches(..) => {
                return Err(DocShapeRefusal::Operator("wildcard text predicate"));
            }
            ExprNode::Lower(_) | ExprNode::Upper(_) if !dialect.unicode_case_fold => {
                return Err(DocShapeRefusal::Operator(
                    "Unicode case folding (MongoDB $toLower/$toUpper are ASCII-only)",
                ));
            }
            ExprNode::Arith(ArithOp::Div, ..)
                if !dialect.exact_decimal_div && n.ty.kind == ValueKind::Decimal =>
            {
                return Err(DocShapeRefusal::Operator("exact Decimal division"));
            }
            ExprNode::VectorDistance { .. } if !dialect.vector_distance => {
                return Err(DocShapeRefusal::Operator("vector distance"));
            }
            _ if !dialect.vector_distance && matches!(n.ty.kind, ValueKind::Vector(_)) => {
                return Err(DocShapeRefusal::Operator("vector column"));
            }
            _ => {}
        }
    }
    Ok(())
}

fn compile_subquery(
    sub: &PhysicalSubquery,
    dialect: DocDialect,
    bytes_order_op: &Cell<Option<&'static str>>,
    out: &mut Vec<DocVal>,
) -> Result<(), DocShapeRefusal> {
    validate_nodes(&sub.nodes, dialect)?;
    let syn_prefix = crate::conflict_free_prefix_for_schema(sub.schema);
    let cx = Cx {
        schema: sub.schema,
        nodes: &sub.nodes,
        strip_left_prefix: 0,
        fold: None,
        semi_join_left: None,
        bytes_order_op,
        syn: &syn_prefix,
        dialect,
    };
    cx.compile_groups(&sub.groups, out)?;
    let _ = cx.compile_block_slice(&sub.blocks, out)?;
    Ok(())
}

fn comparison_name(op: CmpOp) -> &'static str {
    match op {
        CmpOp::Eq => "$eq",
        CmpOp::Ne => "$ne",
        CmpOp::Lt => "$lt",
        CmpOp::Le => "$lte",
        CmpOp::Gt => "$gt",
        CmpOp::Ge => "$gte",
    }
}

/// Engine-agnostic compiler lowering [`PhysicalTemplate`] to [`DocPipeline`].
pub struct DocumentCompiler;

impl PlanCompiler for DocumentCompiler {
    type Artifact = DocPipeline;
    type Refusal = DocShapeRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<DocPipeline, DocShapeRefusal> {
        Self::compile_with_output_total(tpl, false)
    }
}

/// Variant of [`DocumentCompiler`] that attaches an exact output total via `$setWindowFields`
/// for watched and paged cursor executions.
pub struct CountedDocumentCompiler;

impl PlanCompiler for CountedDocumentCompiler {
    type Artifact = DocPipeline;
    type Refusal = DocShapeRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<DocPipeline, DocShapeRefusal> {
        DocumentCompiler::compile_with_output_total(tpl, true)
    }
}

impl DocumentCompiler {
    pub fn compile_with_output_total(
        tpl: &PhysicalTemplate,
        exact_output_total: bool,
    ) -> Result<DocPipeline, DocShapeRefusal> {
        Self::compile_with_dialect(tpl, DocDialect::JSONDOC, exact_output_total)
    }

    pub fn compile_with_dialect(
        tpl: &PhysicalTemplate,
        dialect: DocDialect,
        exact_output_total: bool,
    ) -> Result<DocPipeline, DocShapeRefusal> {
        validate_nodes(&tpl.nodes, dialect)?;
        let bytes_order_op = Cell::new(None);
        let mut out = Vec::new();

        // 1. Multi-relation `INNER JOIN` / `LEFT JOIN` tree (if any).
        if let Some(join) = &tpl.join {
            compile_subquery(&join.base, dialect, &bytes_order_op, &mut out)?;
            let total_steps = join.steps.len();
            for (step_idx, step) in join.steps.iter().enumerate() {
                let strip_left = (total_steps - 1) - step_idx;
                let mut let_vars = Vec::with_capacity(step.key_pairs.len());
                let mut match_preds = Vec::with_capacity(step.key_pairs.len() * 3);

                for (i, &(left_key, right_key)) in step.key_pairs.iter().enumerate() {
                    let left_col = tpl.schema.col(left_key);
                    validate_join_key(left_col.ty)?;
                    let right_col = step.right.schema.col(right_key);
                    validate_join_key(right_col.ty)?;

                    // After `$replaceWith: { left: "$$ROOT" }`, the left document has the
                    // `"left"` wrapper for this step, so stripping `strip_left` leading `"left"`
                    // segments from `tpl.schema` yields the exact path at this step.
                    debug_assert!(left_col.path.len() > strip_left);
                    debug_assert!(left_col.path[..strip_left].iter().all(|&s| s == "left"));
                    let left_path = left_col.path[strip_left..].join(".");
                    let right_path = right_col.path.join(".");

                    let var_name = format!("k{i}");
                    let var_ref = lit_str(format!("$${var_name}"));
                    let right_ref = lit_str(format!("${right_path}"));
                    let_vars.push((Cow::Owned(var_name), lit_str(format!("${left_path}"))));
                    match_preds.push(present(var_ref.clone()));
                    match_preds.push(present(right_ref.clone()));
                    match_preds.push(d([("$eq", arr([right_ref, var_ref]))]));
                }

                let mut foreign = Vec::new();
                compile_subquery(&step.right, dialect, &bytes_order_op, &mut foreign)?;
                if !match_preds.is_empty() {
                    foreign.push(d([(
                        "$match",
                        d([("$expr", d([("$and", DocVal::Arr(match_preds))]))]),
                    )]));
                }

                out.push(d([("$replaceWith", d([("left", lit_str("$$ROOT"))]))]));
                out.push(d([(
                    "$lookup",
                    d([
                        ("from", DocVal::Relation(step.relation_slot)),
                        ("let", DocVal::Doc(let_vars)),
                        ("pipeline", DocVal::Arr(foreign)),
                        ("as", lit_str("right")),
                    ]),
                )]));
                let unwind_stage = match step.kind {
                    PhysicalJoinKind::Inner => d([("$unwind", lit_str("$right"))]),
                    PhysicalJoinKind::Left => d([(
                        "$unwind",
                        d([
                            ("path", lit_str("$right")),
                            ("preserveNullAndEmptyArrays", lit_bool(true)),
                        ]),
                    )]),
                };
                out.push(unwind_stage);
                out.push(d([(
                    "$set",
                    d([(
                        "_id",
                        d([
                            ("left", lit_str("$left._id")),
                            ("right", lit_str("$right._id")),
                        ]),
                    )]),
                )]));

                let syn_prefix = crate::conflict_free_prefix(tpl);
                if !step.filters.is_empty() {
                    let step_cx = Cx {
                        schema: tpl.schema,
                        nodes: &tpl.nodes,
                        strip_left_prefix: strip_left,
                        fold: None,
                        semi_join_left: None,
                        bytes_order_op: &bytes_order_op,
                        syn: &syn_prefix,
                        dialect,
                    };
                    for &fid in &step.filters {
                        out.push(d([("$match", step_cx.matcher(fid))]));
                    }
                }
            }
        }

        // 2. Root groups (`$group` / `.distinct()`) and post-group / ungrouped blocks.
        let syn_prefix = crate::conflict_free_prefix(tpl);
        let cx = Cx {
            schema: tpl.schema,
            nodes: &tpl.nodes,
            strip_left_prefix: 0,
            fold: None,
            semi_join_left: None,
            bytes_order_op: &bytes_order_op,
            syn: &syn_prefix,
            dialect,
        };
        cx.compile_groups(&tpl.groups, &mut out)?;
        let established = if matches!(tpl.demand, TerminalDemand::Aggregate(_)) {
            Vec::new()
        } else {
            cx.compile_block_slice(&tpl.blocks, &mut out)?
        };

        // 3. Terminal demand stage.
        let last_group: Option<&GroupSegment> = tpl.groups.last();
        let result = match &tpl.demand {
            TerminalDemand::Rows(shape) | TerminalDemand::First(shape) => {
                if matches!(tpl.demand, TerminalDemand::First(_)) {
                    out.push(d([("$limit", lit_i64(1))]));
                }
                let mut projected = None;
                if exact_output_total {
                    projected = cx.counted_projection(
                        last_group.map(|g| &g.group),
                        shape,
                        &established,
                        &mut out,
                    );
                } else {
                    match shape {
                        ProjectionShape::AllEntityColumns => {
                            if let Some(last_seg) = last_group {
                                let g = last_seg.group.generation;
                                let width = last_seg.group.slots.len();
                                let mut fields = vec![(Cow::Borrowed("_id"), lit_i32(0))];
                                for i in 0..width {
                                    fields.push((
                                        Cow::Owned(format!("c{i}")),
                                        lit_str(format!("${}g{g}_{i}", cx.syn)),
                                    ));
                                }
                                out.push(d([("$project", DocVal::Doc(fields))]));
                                projected = Some(width);
                            } else {
                                out.push(d([("$project", d([("_id", lit_i32(0))]))]));
                            }
                        }
                        ProjectionShape::Exprs(es) => {
                            let mut fields = vec![(Cow::Borrowed("_id"), lit_i32(0))];
                            fields.extend(cx.projected_fields(es));
                            out.push(d([("$project", DocVal::Doc(fields))]));
                            projected = Some(es.len());
                        }
                    }
                }
                if projected.is_some() {
                    DocumentResult::Projected
                } else {
                    DocumentResult::Documents
                }
            }
            TerminalDemand::Aggregate(ops) => {
                cx.compile_aggregate_demand(ops, &tpl.projection_checks, &tpl.blocks, &mut out)?;
                let defaults = ops
                    .iter()
                    .map(|op| op.empty_scalar())
                    .collect::<Result<_, _>>()
                    .map_err(|_| DocShapeRefusal::Operator("non-numeric sum total"))?;
                DocumentResult::Aggregate(defaults)
            }
            TerminalDemand::Count => {
                if tpl.projection_checks.is_empty() {
                    out.push(d([("$count", lit_str("n"))]));
                } else {
                    // A bare count lets the engine discard a preceding projection.
                    // Consume every checked expression in the same constant-space fold.
                    let mut fields = vec![
                        (Cow::Borrowed("_id"), null()),
                        (Cow::Borrowed("n"), d([("$sum", lit_i32(1))])),
                    ];
                    fields.extend(
                        cx.projected_fields(&tpl.projection_checks)
                            .map(|(name, value)| (name, d([("$min", present(value))]))),
                    );
                    out.push(d([("$group", DocVal::Doc(fields))]));
                }
                DocumentResult::Count
            }
            TerminalDemand::Exists => {
                out.push(d([("$limit", lit_i64(1))]));
                let mut fields = vec![(Cow::Borrowed("_id"), lit_i32(1))];
                fields.extend(
                    cx.projected_fields(&tpl.projection_checks)
                        .map(|(name, value)| (name, present(value))),
                );
                out.push(d([("$project", DocVal::Doc(fields))]));
                DocumentResult::Exists
            }
        };

        let bytes_order_op = bytes_order_op.get();
        if !dialect.bytes_order
            && let Some(op) = bytes_order_op
        {
            return Err(DocShapeRefusal::Operator(op));
        }

        Ok(DocPipeline {
            stages: out,
            result,
            outputs: tpl.output_types(),
            bytes_order_op,
            relation_slots: tpl.relation_slots(),
        })
    }
}

/// Compiles a filter expression from `tpl` into a `$match` [`DocVal`] (for collection validators).
/// Also returns whether byte-string ordering was encountered.
pub fn compile_filter_matcher(
    tpl: &PhysicalTemplate,
    filter: ExprId,
) -> Result<(DocVal, Option<&'static str>), DocShapeRefusal> {
    compile_filter_matcher_with_dialect(tpl, filter, DocDialect::JSONDOC)
}

/// Compiles a filter expression from `tpl` into a `$match` [`DocVal`] for a specific [`DocDialect`].
pub fn compile_filter_matcher_with_dialect(
    tpl: &PhysicalTemplate,
    filter: ExprId,
    dialect: DocDialect,
) -> Result<(DocVal, Option<&'static str>), DocShapeRefusal> {
    validate_nodes(&tpl.nodes, dialect)?;
    let bytes_order_op = Cell::new(None);
    let syn_prefix = crate::conflict_free_prefix(tpl);
    let cx = Cx {
        schema: tpl.schema,
        nodes: &tpl.nodes,
        strip_left_prefix: 0,
        fold: None,
        semi_join_left: None,
        bytes_order_op: &bytes_order_op,
        syn: &syn_prefix,
        dialect,
    };
    let doc = cx.matcher(filter);
    let bytes_op = bytes_order_op.get();
    if !dialect.bytes_order
        && let Some(op) = bytes_op
    {
        return Err(DocShapeRefusal::Operator(op));
    }
    Ok((doc, bytes_op))
}

static DOC_CACHE: ArtifactCache<DocPipeline> = ArtifactCache::new();
static COUNTED_DOC_CACHE: ArtifactCache<DocPipeline> = ArtifactCache::new();

/// Cache activity for ordinary document pipelines, shared by document adapters.
pub fn document_cache_stats() -> ArtifactCacheStats {
    DOC_CACHE.stats()
}

/// Cache activity for document pipelines that attach exact output totals.
pub fn counted_document_cache_stats() -> ArtifactCacheStats {
    COUNTED_DOC_CACHE.stats()
}

/// Compiles or retrieves a cached value-free [`DocPipeline`] for `tpl`.
pub fn compile_cached_document(
    tpl: &PhysicalTemplate,
) -> Result<(Arc<DocPipeline>, bool), DocShapeRefusal> {
    DOC_CACHE.get_or_compile::<DocumentCompiler>(tpl)
}

/// Compiles or retrieves a cached value-free [`DocPipeline`] with `$setWindowFields` exact output totals.
pub fn compile_cached_counted_document(
    tpl: &PhysicalTemplate,
) -> Result<(Arc<DocPipeline>, bool), DocShapeRefusal> {
    COUNTED_DOC_CACHE.get_or_compile::<CountedDocumentCompiler>(tpl)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{
        AggregateOp, ArithOp, PhysicalJoinSpec, PhysicalJoinStep, PlanArena, Real, ScalarKind,
    };
    use linqr::join::Pair;
    use linqr::prelude::*;

    #[derive(Queryable)]
    struct UserAccount {
        id: u64,
        region: Option<String>,
        score: i64,
        weight: f64,
    }

    #[derive(Queryable)]
    struct Line {
        order_id: u64,
        tenant: u64,
        sku: String,
    }

    #[derive(Queryable)]
    struct SkuInfo {
        tenant: u64,
        sku: String,
    }

    fn empty_block() -> QueryBlock {
        QueryBlock {
            requires_input: false,
            filter: None,
            semi_joins: Vec::new(),
            order_checks: Vec::new(),
            local_order_len: 0,
            ordering: PhysicalOrdering::Unordered,
            window: PhysicalWindow::Unbounded,
            group_window: None,
        }
    }

    #[test]
    fn default_collection_name_uses_snake_case_plural() {
        assert_eq!(collection_name(UserAccount::schema()), "user_accounts");
        assert_eq!(collection_name(Line::schema()), "lines");
    }

    #[test]
    fn document_pipeline_holds_no_values_or_collection_names_and_is_cached() {
        let build = |needle: &str| {
            let mut arena = PlanArena::for_schema(UserAccount::schema());
            let region = arena.intern(ExprNode::Field(FieldId(1)));
            let lowered = arena.intern(ExprNode::Lower(region));
            let pat = arena.alloc_param_id(Scalar::Str(needle.to_owned()));
            let ends = arena.intern(ExprNode::EndsWith(lowered, pat));
            let score = arena.intern(ExprNode::Field(FieldId(2)));
            let id = arena.intern(ExprNode::Field(FieldId(0)));
            let weight = arena.intern(ExprNode::Field(FieldId(3)));
            let two_u64 = arena.bind_param(Scalar::U64(2));
            let half_w = arena.bind_param(Scalar::F64(Real(0.5)));
            let id_div = arena.intern(ExprNode::Arith(ArithOp::Div, id, two_u64));
            let w_div = arena.intern(ExprNode::Arith(ArithOp::Div, weight, half_w));
            let (nodes, params) = arena.into_parts();
            let param_kinds: Vec<ScalarKind> = params.iter().map(Scalar::kind).collect();
            let mut block = empty_block();
            block.filter = Some(ends);
            let tpl = PhysicalTemplate {
                schema: UserAccount::schema(),
                nodes,
                param_kinds,
                join: None,
                groups: Vec::new(),
                blocks: vec![block],
                projection_checks: Vec::new(),
                demand: TerminalDemand::Rows(ProjectionShape::Exprs(vec![score, id_div, w_div])),
            };
            (tpl, params)
        };

        let (tpl_a, params_a) = build("secret-suffix");
        let (tpl_b, params_b) = build("other-suffix");
        assert_eq!(tpl_a, tpl_b);
        assert_ne!(params_a, params_b);

        let (p1, _) = compile_cached_document(&tpl_a).unwrap();
        let (p2, hit) = compile_cached_document(&tpl_b).unwrap();
        assert!(hit && Arc::ptr_eq(&p1, &p2));

        let dbg = format!("{p1:?}");
        assert!(!dbg.contains("secret-suffix"), "{dbg}");
        assert!(dbg.contains("$toLower"), "{dbg}");
        assert!(dbg.contains("SuffixRegex(ParamId(0))"), "{dbg}");
        assert!(dbg.contains("$trunc"), "{dbg}");
        assert!(
            dbg.contains(OVERFLOW_TAG) && dbg.contains(ZERO_DIVISOR_TAG),
            "{dbg}"
        );
    }

    #[test]
    fn associative_i64_sum_skips_window_barrier_and_checks_bounds_at_completion() {
        let mut arena = PlanArena::for_schema(UserAccount::schema());
        let score = arena.intern(ExprNode::Field(FieldId(2)));
        let tpl = PhysicalTemplate {
            schema: UserAccount::schema(),
            nodes: arena.into_parts().0,
            param_kinds: Vec::new(),
            join: None,
            groups: Vec::new(),
            blocks: vec![empty_block()],
            projection_checks: Vec::new(),
            demand: TerminalDemand::Aggregate(vec![AggregateOp::Sum {
                expr: score,
                total: ValueKind::I64,
            }]),
        };
        let pipe = DocumentCompiler::compile(&tpl).unwrap();
        let dbg = format!("{pipe:?}");
        assert!(!dbg.contains("$setWindowFields"), "{dbg}");
        assert!(dbg.contains("$toDecimal"), "{dbg}");
        assert!(dbg.contains("$convert"), "{dbg}");
        assert!(dbg.contains(OVERFLOW_TAG), "{dbg}");
    }

    #[test]
    fn composite_left_join_and_semi_join_use_relation_slot_holes() {
        type Joined = Pair<Line, SkuInfo>;
        let mut arena = PlanArena::for_schema(Joined::schema());
        // Post-join filter on `right.sku` (`FieldId(Line::LEAVES + 1)`)
        let r_sku = arena.intern(ExprNode::Field(FieldId((Line::LEAVES + 1) as u16)));
        let is_not_null = arena.intern(ExprNode::IsNotNull(r_sku));

        let base = PhysicalSubquery {
            schema: Line::schema(),
            nodes: Vec::new(),
            groups: Vec::new(),
            blocks: vec![empty_block()],
        };
        let right = PhysicalSubquery {
            schema: SkuInfo::schema(),
            nodes: Vec::new(),
            groups: Vec::new(),
            blocks: vec![empty_block()],
        };
        let step = PhysicalJoinStep {
            kind: PhysicalJoinKind::Left,
            relation_slot: RelationSlot(1),
            right: right.clone(),
            key_pairs: vec![(FieldId(1), FieldId(0)), (FieldId(2), FieldId(1))],
            left_width: Line::LEAVES as u16,
            filters: vec![is_not_null],
        };
        let tpl = PhysicalTemplate {
            schema: Joined::schema(),
            nodes: arena.into_parts().0,
            param_kinds: Vec::new(),
            join: Some(PhysicalJoinSpec {
                base,
                steps: vec![step],
            }),
            groups: Vec::new(),
            blocks: vec![empty_block()],
            projection_checks: Vec::new(),
            demand: TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        };
        let pipe = DocumentCompiler::compile(&tpl).unwrap();
        assert_eq!(pipe.relation_slots, 2);
        let dbg = format!("{pipe:?}");
        assert!(dbg.contains("Relation(RelationSlot(1))"), "{dbg}");
        assert!(dbg.contains("preserveNullAndEmptyArrays"), "{dbg}");
        assert!(dbg.contains("\"k0\"") && dbg.contains("\"k1\""), "{dbg}");

        let mut sj_block = empty_block();
        sj_block.semi_joins.push(PhysicalSemiJoin {
            relation_slot: RelationSlot(1),
            presence: true,
            key_pairs: vec![(FieldId(1), FieldId(0)), (FieldId(2), FieldId(1))],
            residual: None,
            right,
        });
        let stpl = PhysicalTemplate {
            schema: Line::schema(),
            nodes: Vec::new(),
            param_kinds: Vec::new(),
            join: None,
            groups: Vec::new(),
            blocks: vec![sj_block],
            projection_checks: Vec::new(),
            demand: TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        };
        let spipe = DocumentCompiler::compile(&stpl).unwrap();
        assert_eq!(spipe.relation_slots, 2);
        let sdbg = format!("{spipe:?}");
        assert!(sdbg.contains("Relation(RelationSlot(1))"), "{sdbg}");
        assert!(sdbg.contains("\"k0\"") && sdbg.contains("\"k1\""), "{sdbg}");
    }
}
