//! The intermediate representation: scalars, the hash-consed, parameterized expression arena,
//! the ordered logical stages of a `Plan`, and the reference evaluator that defines what a plan
//! means. Nothing here knows how a plan would be run anywhere but in memory.

pub use crate::entity::*;
use std::cmp::Ordering;
use std::marker::PhantomData;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, OnceLock};

pub const MAX_STATIC_BRANCH_STATES: usize = 64;
pub const MAX_ARENA_NODES: usize = 1_024;
pub const MAX_DECISIONS_PER_PROBE: usize = 64;
pub const MAX_TOTAL_DECISIONS: usize = 2_048;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvalError {
    DivisionByZero,
    ArithmeticOverflow,
    UnsupportedJoin(&'static str),
    /// A float that is NaN or infinite was read. Neither is a value of a float column.
    NonFiniteFloat,
    /// A value could not be represented in its scalar domain (such as a sub-microsecond instant).
    InvalidValue(EncodeError),
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EvalError::DivisionByZero => f.write_str("division by zero"),
            EvalError::ArithmeticOverflow => f.write_str("integer arithmetic overflowed"),
            EvalError::UnsupportedJoin(reason) => f.write_str(reason),
            EvalError::NonFiniteFloat => f.write_str("a float that is NaN or infinite is not a value"),
            EvalError::InvalidValue(err) => fmt::Display::fmt(err, f),
        }
    }
}
impl std::error::Error for EvalError {}
impl From<EncodeError> for EvalError {
    fn from(e: EncodeError) -> Self {
        Self::InvalidValue(e)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExprId(pub u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FieldId(pub u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParamId(pub u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SortDir {
    Asc,
    Desc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScalarKind {
    Null,
    Bool,
    I64,
    U64,
    Str,
    /// A unit enum; carries the variant table (type information, not a value).
    Sym(&'static [&'static str]),
    List,
    Bytes,
    F64,
    Timestamp,
    Date,
    Uuid,
    Invalid,
}

/// A float as the engine compares it: by numeric value, with `-0.0` equal to `0.0`. NaN and the
/// infinities are not values of a float column; reading one is an error, so their place in this
/// order is never observed by a query.
#[derive(Clone, Copy, Debug)]
pub struct Real(pub f64);
impl Real {
    pub fn is_finite(self) -> bool {
        self.0.is_finite()
    }
}
impl PartialEq for Real {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}
impl Eq for Real {}
impl PartialOrd for Real {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Real {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.partial_cmp(&other.0).unwrap_or_else(|| self.0.total_cmp(&other.0))
    }
}
impl std::hash::Hash for Real {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // `-0.0 == 0.0`, so both hash as `0.0`.
        (if self.0 == 0.0 { 0.0f64 } else { self.0 }).to_bits().hash(state)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scalar {
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    Str(String),
    /// A unit-enum value. Ordered by declaration
    /// position, like the Rust enum's derived `Ord`.
    Sym(SymVal),
    List(Vec<Scalar>),
    /// A byte string. Ordered byte-wise; a prefix sorts before a longer string.
    Bytes(Vec<u8>),
    /// A 64-bit float. `f32` columns are widened to it exactly.
    F64(Real),
    /// An instant: microseconds since 1970-01-01T00:00:00Z.
    Timestamp(i64),
    /// A calendar day: days since 1970-01-01.
    Date(i32),
    /// A UUID, as the big-endian value of its 16 bytes.
    Uuid(u128),
    /// Deferred encoding refusal captured from a value outside the column's domain.
    Invalid(EncodeError),
}

impl Scalar {
    pub fn kind(&self) -> ScalarKind {
        match self {
            Scalar::Null => ScalarKind::Null,
            Scalar::Bool(_) => ScalarKind::Bool,
            Scalar::I64(_) => ScalarKind::I64,
            Scalar::U64(_) => ScalarKind::U64,
            Scalar::Str(_) => ScalarKind::Str,
            Scalar::Sym(v) => ScalarKind::Sym(v.variants),
            Scalar::List(_) => ScalarKind::List,
            Scalar::Bytes(_) => ScalarKind::Bytes,
            Scalar::F64(_) => ScalarKind::F64,
            Scalar::Timestamp(_) => ScalarKind::Timestamp,
            Scalar::Date(_) => ScalarKind::Date,
            Scalar::Uuid(_) => ScalarKind::Uuid,
            Scalar::Invalid(_) => ScalarKind::Invalid,
        }
    }

    /// True for a NaN or infinite float, directly or inside a list.
    #[inline]
    pub fn non_finite(&self) -> bool {
        match self {
            Scalar::F64(v) => !v.is_finite(),
            Scalar::List(items) => items.iter().any(|x| x.non_finite()),
            _ => false,
        }
    }

    /// Returns the encoding error if this scalar (or any member of a list) failed domain encoding.
    #[inline]
    pub fn invalid_reason(&self) -> Option<&EncodeError> {
        match self {
            Scalar::Invalid(e) => Some(e),
            Scalar::List(items) => items.iter().find_map(Scalar::invalid_reason),
            _ => None,
        }
    }

    #[inline]
    pub fn validate(&self) -> Result<(), EvalError> {
        if let Some(err) = self.invalid_reason() {
            return Err(EvalError::InvalidValue(err.clone()));
        }
        if self.non_finite() {
            return Err(EvalError::NonFiniteFloat);
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn checked(self) -> Result<Scalar, EvalError> {
        self.validate()?;
        Ok(self)
    }

    #[inline]
    pub(crate) fn finite(self) -> Result<Scalar, EvalError> {
        self.checked()
    }

    /// Human-readable representation of a scalar value (for policy clause diagnostics).
    pub fn display_human(&self) -> String {
        match self {
            Scalar::Null => "null".into(),
            Scalar::Bool(b) => b.to_string(),
            Scalar::I64(n) => n.to_string(),
            Scalar::U64(n) => n.to_string(),
            Scalar::F64(r) => r.0.to_string(),
            Scalar::Str(s) => format!("{s:?}"),
            Scalar::Sym(v) => v.name().to_owned(),
            Scalar::Bytes(b) => {
                let mut hex = String::with_capacity(2 + b.len() * 2);
                hex.push_str("0x");
                for byte in b {
                    use std::fmt::Write;
                    let _ = write!(hex, "{byte:02x}");
                }
                hex
            }
            Scalar::Timestamp(us) => crate::value::Timestamp::from_micros(*us).to_string(),
            Scalar::Date(days) => crate::value::Date::from_days(*days).to_string(),
            Scalar::Uuid(u) => crate::value::Uuid::from_u128(*u).to_string(),
            Scalar::List(items) => format!(
                "[{}]",
                items
                    .iter()
                    .map(Scalar::display_human)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Scalar::Invalid(err) => format!("<invalid: {err}>"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CmpOp { Eq, Ne, Lt, Le, Gt, Ge }

/// A bound, single-field predicate. Its field and operator are fixed by syntax.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub enum KnownFilter {
    Flag(FieldId),
    Signed(FieldId, CmpOp, i64),
    Unsigned(FieldId, CmpOp, u64),
}
impl KnownFilter {
    pub(crate) fn lower(self, arena: &mut PlanArena) -> ExprId {
        let (field, op, value) = match self {
            Self::Flag(field) => return arena.intern(ExprNode::Field(field)),
            Self::Signed(field, op, n) => (field, op, Scalar::I64(n)),
            Self::Unsigned(field, op, n) => (field, op, Scalar::U64(n)),
        };
        let left = arena.intern(ExprNode::Field(field));
        let right = arena.bind_param(value);
        arena.intern(ExprNode::Cmp(op, left, right))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArithOp { Add, Sub, Mul, Div }

impl ArithOp {
    #[inline]
    pub(crate) fn checked(self, left: i64, right: i64) -> Result<i64, EvalError> {
        match self {
            Self::Add => left.checked_add(right),
            Self::Sub => left.checked_sub(right),
            Self::Mul => left.checked_mul(right),
            Self::Div if right == 0 => return Err(EvalError::DivisionByZero),
            Self::Div => left.checked_div(right),
        }
        .ok_or(EvalError::ArithmeticOverflow)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExprNode {
    ConstBool(bool),
    Field(FieldId),
    Param(ParamId),
    Not(ExprId),
    And(Vec<ExprId>),
    Or(Vec<ExprId>),
    Cmp(CmpOp, ExprId, ExprId),
    Arith(ArithOp, ExprId, ExprId),
    IsNull(ExprId),
    IsNotNull(ExprId),
    EqNullable(ExprId, ExprId),
    NeNullable(ExprId, ExprId),
    Coalesce(ExprId, ExprId),
    Trim(ExprId),
    ByteLen(ExprId),   // Rust `str::len()` (UTF-8 octets: "é".len() == 2)
    CharCount(ExprId), // Rust `str::chars().count()` (Unicode scalar values: "é" == 1, "a\0b" == 3)
    StartsWith(ExprId, ParamId),
    InSet(FieldId, ParamId), // Single `ParamId` holding `Scalar::List`
    CaseWhen {
        arms: Vec<(ExprId, ExprId)>,
        else_expr: ExprId,
    },
}

/// The variant table of a unit enum, in declaration order. Type information, never a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EnumMeta {
    pub variants: &'static [&'static str],
}

impl EnumMeta {
    /// Declaration position of a variant name.
    pub fn rank(&self, name: &str) -> Option<usize> {
        self.variants.iter().position(|v| *v == name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ValueKind {
    /// The type of a bare `NULL` (a `None` parameter).
    Null,
    Bool,
    I64,
    U64,
    Str,
    Enum(EnumMeta),
    /// A parameter holding a list (the right-hand side of `InSet`).
    List,
    Bytes,
    F64,
    Timestamp,
    Date,
    Uuid,
}

/// The static type of an expression: what it is, and whether it can be null.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ValueType {
    pub kind: ValueKind,
    pub nullable: bool,
}

impl ValueType {
    pub const BOOL: ValueType = ValueType { kind: ValueKind::Bool, nullable: false };

    pub const fn of(kind: ValueKind, nullable: bool) -> Self {
        Self { kind, nullable }
    }
    /// The enum's variant table, when this is an enum-typed expression.
    pub fn enum_meta(&self) -> Option<EnumMeta> {
        match self.kind {
            ValueKind::Enum(m) => Some(m),
            _ => None,
        }
    }
    pub fn is_enum(&self) -> bool {
        matches!(self.kind, ValueKind::Enum(_))
    }
}

/// An expression node with its type. The type is assigned once, when the node is interned, so a
/// reader gets it in constant time and never infers it from a subtree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TypedNode {
    pub ty: ValueType,
    pub op: ExprNode,
}

#[derive(Clone, Default)]
pub struct PlanArena {
    pub nodes: Vec<TypedNode>,
    pub params: Vec<Scalar>,
    dedup: HashMap<ExprNode, ExprId>,
    /// The entity's schema: the source of column types. `None` only for a placeholder arena.
    schema: Option<&'static Schema>,
    /// `Field(i)` -> its node, so that building a proxy interns column handles without hashing.
    field_ids: Vec<Option<ExprId>>,
}

/// Whether evaluating this expression can fail through checked integer arithmetic.
pub fn expression_is_fallible(nodes: &[TypedNode], id: ExprId) -> bool {
    match &nodes[id.0 as usize].op {
        ExprNode::Arith(_, _, _) => true, // Checked i64 add/sub/mul/div can overflow or div-by-zero
        ExprNode::Not(x)
        | ExprNode::IsNull(x)
        | ExprNode::IsNotNull(x)
        | ExprNode::Trim(x)
        | ExprNode::ByteLen(x)
        | ExprNode::CharCount(x)
        | ExprNode::StartsWith(x, _) => expression_is_fallible(nodes, *x),
        ExprNode::And(v) | ExprNode::Or(v) => v.iter().any(|&c| expression_is_fallible(nodes, c)),
        ExprNode::Cmp(_, l, r)
        | ExprNode::EqNullable(l, r)
        | ExprNode::NeNullable(l, r)
        | ExprNode::Coalesce(l, r) => expression_is_fallible(nodes, *l) || expression_is_fallible(nodes, *r),
        ExprNode::CaseWhen { arms, else_expr } => {
            arms.iter().any(|&(c, v)| expression_is_fallible(nodes, c) || expression_is_fallible(nodes, v))
                || expression_is_fallible(nodes, *else_expr)
        }
        _ => false,
    }
}

impl PlanArena {
    pub fn for_schema(schema: &'static Schema) -> Self {
        Self { schema: Some(schema), field_ids: vec![None; schema.columns.len()], ..Self::default() }
    }

    pub fn ty(&self, id: ExprId) -> ValueType {
        self.nodes[id.0 as usize].ty
    }

    fn type_of(&self, node: &ExprNode) -> ValueType {
        let merge = |a: ValueType, b: ValueType| ValueType {
            kind: if a.kind == ValueKind::Null { b.kind } else { a.kind },
            nullable: a.nullable || b.nullable,
        };
        match node {
            ExprNode::Field(f) => {
                let schema = self.schema.expect("an arena that holds column references has a schema");
                schema.col(*f).value_type()
            }
            ExprNode::Param(p) => match self.params[p.0 as usize].kind() {
                ScalarKind::Null => ValueType::of(ValueKind::Null, true),
                ScalarKind::Bool => ValueType::of(ValueKind::Bool, false),
                ScalarKind::I64 => ValueType::of(ValueKind::I64, false),
                ScalarKind::U64 => ValueType::of(ValueKind::U64, false),
                ScalarKind::Str => ValueType::of(ValueKind::Str, false),
                ScalarKind::Bytes => ValueType::of(ValueKind::Bytes, false),
                ScalarKind::F64 => ValueType::of(ValueKind::F64, false),
                ScalarKind::Timestamp => ValueType::of(ValueKind::Timestamp, false),
                ScalarKind::Date => ValueType::of(ValueKind::Date, false),
                ScalarKind::Uuid => ValueType::of(ValueKind::Uuid, false),
                ScalarKind::Sym(variants) => ValueType::of(ValueKind::Enum(EnumMeta { variants }), false),
                ScalarKind::List => ValueType::of(ValueKind::List, false),
                ScalarKind::Invalid => ValueType::of(ValueKind::Null, false),
            },
            ExprNode::Arith(_, l, r) => merge(self.ty(*l), self.ty(*r)),
            ExprNode::Coalesce(l, r) => {
                let (l, r) = (self.ty(*l), self.ty(*r));
                ValueType { kind: merge(l, r).kind, nullable: l.nullable && r.nullable }
            }
            ExprNode::Trim(x) => ValueType::of(ValueKind::Str, self.ty(*x).nullable),
            ExprNode::ByteLen(x) | ExprNode::CharCount(x) => ValueType::of(ValueKind::U64, self.ty(*x).nullable),
            ExprNode::CaseWhen { arms, else_expr } => {
                arms.iter().fold(self.ty(*else_expr), |acc, &(_, v)| merge(self.ty(v), acc))
            }
            ExprNode::ConstBool(_)
            | ExprNode::Not(_)
            | ExprNode::And(_)
            | ExprNode::Or(_)
            | ExprNode::Cmp(..)
            | ExprNode::IsNull(_)
            | ExprNode::IsNotNull(_)
            | ExprNode::EqNullable(..)
            | ExprNode::NeNullable(..)
            | ExprNode::StartsWith(..)
            | ExprNode::InSet(..) => ValueType::BOOL,
        }
    }

    pub fn intern(&mut self, node: ExprNode) -> ExprId {
        if let ExprNode::Field(f) = node {
            if let Some(Some(id)) = self.field_ids.get(f.0 as usize) {
                return *id;
            }
        } else if let Some(&id) = self.dedup.get(&node) {
            return id;
        }
        assert!(
            self.nodes.len() < MAX_ARENA_NODES,
            "MAX_ARENA_NODES ({MAX_ARENA_NODES}) exceeded — intra-probe expression ceiling tripped"
        );
        let id = ExprId(self.nodes.len() as u16);
        let ty = self.type_of(&node);
        if let ExprNode::Field(f) = node {
            // Column references are found through `field_ids`; they stay out of the hash map.
            self.field_ids[f.0 as usize] = Some(id);
            self.nodes.push(TypedNode { ty, op: node });
            return id;
        }
        self.nodes.push(TypedNode { ty, op: node.clone() });
        self.dedup.insert(node, id);
        id
    }

    pub fn alloc_param_id(&mut self, val: Scalar) -> ParamId {
        if let Some(pos) = self.params.iter().position(|p| *p == val) {
            ParamId(pos as u16)
        } else {
            let pid = ParamId(self.params.len() as u16);
            self.params.push(val);
            pid
        }
    }

    pub fn bind_param(&mut self, val: Scalar) -> ExprId {
        let pid = self.alloc_param_id(val);
        self.intern(ExprNode::Param(pid))
    }

    pub fn node(&self, id: ExprId) -> &ExprNode {
        &self.nodes[id.0 as usize].op
    }

    pub fn param(&self, pid: ParamId) -> &Scalar {
        &self.params[pid.0 as usize]
    }

    pub fn field_mask(&self, root: ExprId) -> u64 {
        let mut m = 0u64;
        self.visit_fields(root, &mut |fid| {
            if fid.0 < 64 { m |= 1u64 << fid.0; }
        });
        m
    }

    /// Visits the field references in an expression, including membership keys.
    pub fn visit_fields(&self, id: ExprId, visit: &mut impl FnMut(FieldId)) {
        match self.node(id) {
            ExprNode::Field(fid) | ExprNode::InSet(fid, _) => visit(*fid),
            ExprNode::Not(x)
            | ExprNode::IsNull(x)
            | ExprNode::IsNotNull(x)
            | ExprNode::Trim(x)
            | ExprNode::ByteLen(x)
            | ExprNode::CharCount(x)
            | ExprNode::StartsWith(x, _) => self.visit_fields(*x, visit),
            ExprNode::And(v) | ExprNode::Or(v) => {
                for &c in v { self.visit_fields(c, visit); }
            }
            ExprNode::Cmp(_, l, r)
            | ExprNode::Arith(_, l, r)
            | ExprNode::EqNullable(l, r)
            | ExprNode::NeNullable(l, r)
            | ExprNode::Coalesce(l, r) => {
                self.visit_fields(*l, visit);
                self.visit_fields(*r, visit);
            }
            ExprNode::CaseWhen { arms, else_expr } => {
                for &(c, v) in arms {
                    self.visit_fields(c, visit);
                    self.visit_fields(v, visit);
                }
                self.visit_fields(*else_expr, visit);
            }
            ExprNode::ConstBool(_) | ExprNode::Param(_) => {}
        }
    }

    pub fn is_fallible(&self, id: ExprId) -> bool {
        expression_is_fallible(&self.nodes, id)
    }

    /// True if evaluating `id` could ever return `Err(EvalError)` (checked arithmetic, a
    /// potentially non-finite float column/parameter, or an invalid domain parameter).
    pub fn can_error(&self, id: ExprId) -> bool {
        if self.params.iter().any(|p| p.validate().is_err()) {
            return true;
        }
        fn walk(nodes: &[TypedNode], id: ExprId) -> bool {
            let n = &nodes[id.0 as usize];
            if n.ty.kind == ValueKind::F64 {
                return true;
            }
            match &n.op {
                ExprNode::Arith(..) => true,
                ExprNode::Not(x)
                | ExprNode::IsNull(x)
                | ExprNode::IsNotNull(x)
                | ExprNode::Trim(x)
                | ExprNode::ByteLen(x)
                | ExprNode::CharCount(x)
                | ExprNode::StartsWith(x, _) => walk(nodes, *x),
                ExprNode::And(v) | ExprNode::Or(v) => v.iter().any(|&c| walk(nodes, c)),
                ExprNode::Cmp(_, l, r)
                | ExprNode::EqNullable(l, r)
                | ExprNode::NeNullable(l, r)
                | ExprNode::Coalesce(l, r) => walk(nodes, *l) || walk(nodes, *r),
                ExprNode::CaseWhen { arms, else_expr } => {
                    arms.iter().any(|&(c, v)| walk(nodes, c) || walk(nodes, v))
                        || walk(nodes, *else_expr)
                }
                ExprNode::ConstBool(_) | ExprNode::Field(_) | ExprNode::Param(_) | ExprNode::InSet(..) => false,
            }
        }
        walk(&self.nodes, id)
    }

    pub fn primary_field(&self, id: ExprId) -> u16 {
        let m = self.field_mask(id);
        if m == 0 { u16::MAX } else { m.trailing_zeros() as u16 }
    }

    fn op_rank(&self, id: ExprId) -> u8 {
        match self.node(id) {
            ExprNode::IsNull(_) | ExprNode::IsNotNull(_) => 0,
            ExprNode::Field(_) | ExprNode::Not(_) => 1,
            ExprNode::InSet(_, _) => 2,
            _ => 3,
        }
    }

    /// Cheap, allocation-free prefix of the canonical order: (lowest field, operator rank, field mask).
    pub fn canonical_prefix(&self, id: ExprId) -> (u16, u8, u64) {
        (self.primary_field(id), self.op_rank(id), self.field_mask(id))
    }

    /// Canonical total order over expressions of one arena. It depends only on the structure of the
    /// two trees and on parameter values, never on `ExprId`/`ParamId` numbering, so two closures that
    /// build the same conjuncts in a different order normalize to the same list.
    ///
    /// The two trees are walked in lockstep and nothing is allocated.
    pub fn cmp_canonical(&self, a: ExprId, b: ExprId) -> Ordering {
        if a == b {
            return Ordering::Equal; // hash-consed arena: same id <=> same tree
        }
        self.canonical_prefix(a)
            .cmp(&self.canonical_prefix(b))
            .then_with(|| self.cmp_structural(a, b))
    }

    fn variant_rank(n: &ExprNode) -> u8 {
        match n {
            ExprNode::ConstBool(_) => 0,
            ExprNode::Field(_) => 1,
            ExprNode::Param(_) => 2,
            ExprNode::Not(_) => 3,
            ExprNode::And(_) => 4,
            ExprNode::Or(_) => 5,
            ExprNode::Cmp(..) => 6,
            ExprNode::Arith(..) => 7,
            ExprNode::IsNull(_) => 8,
            ExprNode::IsNotNull(_) => 9,
            ExprNode::EqNullable(..) => 10,
            ExprNode::NeNullable(..) => 11,
            ExprNode::Coalesce(..) => 12,
            ExprNode::Trim(_) => 13,
            ExprNode::ByteLen(_) => 14,
            ExprNode::CharCount(_) => 15,
            ExprNode::StartsWith(..) => 16,
            ExprNode::InSet(..) => 17,
            ExprNode::CaseWhen { .. } => 18,
        }
    }

    fn cmp_list(&self, x: &[ExprId], y: &[ExprId]) -> Ordering {
        for (&i, &j) in x.iter().zip(y) {
            let o = self.cmp_structural(i, j);
            if o != Ordering::Equal {
                return o;
            }
        }
        x.len().cmp(&y.len())
    }

    pub fn cmp_structural(&self, a: ExprId, b: ExprId) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        use ExprNode as N;
        let (na, nb) = (self.node(a), self.node(b));
        let by_variant = Self::variant_rank(na).cmp(&Self::variant_rank(nb));
        if by_variant != Ordering::Equal {
            return by_variant;
        }
        match (na, nb) {
            (N::ConstBool(x), N::ConstBool(y)) => x.cmp(y),
            (N::Field(x), N::Field(y)) => x.cmp(y),
            (N::Param(x), N::Param(y)) => self.param(*x).cmp(self.param(*y)),
            (N::Not(x), N::Not(y))
            | (N::IsNull(x), N::IsNull(y))
            | (N::IsNotNull(x), N::IsNotNull(y))
            | (N::Trim(x), N::Trim(y))
            | (N::ByteLen(x), N::ByteLen(y))
            | (N::CharCount(x), N::CharCount(y)) => self.cmp_structural(*x, *y),
            (N::And(x), N::And(y)) | (N::Or(x), N::Or(y)) => self.cmp_list(x, y),
            (N::Cmp(o1, l1, r1), N::Cmp(o2, l2, r2)) => o1
                .cmp(o2)
                .then_with(|| self.cmp_structural(*l1, *l2))
                .then_with(|| self.cmp_structural(*r1, *r2)),
            (N::Arith(o1, l1, r1), N::Arith(o2, l2, r2)) => o1
                .cmp(o2)
                .then_with(|| self.cmp_structural(*l1, *l2))
                .then_with(|| self.cmp_structural(*r1, *r2)),
            (N::EqNullable(l1, r1), N::EqNullable(l2, r2))
            | (N::NeNullable(l1, r1), N::NeNullable(l2, r2))
            | (N::Coalesce(l1, r1), N::Coalesce(l2, r2)) => {
                self.cmp_structural(*l1, *l2).then_with(|| self.cmp_structural(*r1, *r2))
            }
            (N::StartsWith(x, p), N::StartsWith(y, q)) => {
                self.cmp_structural(*x, *y).then_with(|| self.param(*p).cmp(self.param(*q)))
            }
            (N::InSet(f, p), N::InSet(g, q)) => f.cmp(g).then_with(|| self.param(*p).cmp(self.param(*q))),
            (N::CaseWhen { arms: a1, else_expr: e1 }, N::CaseWhen { arms: a2, else_expr: e2 }) => {
                for (&(c1, v1), &(c2, v2)) in a1.iter().zip(a2) {
                    let o = self.cmp_structural(c1, c2).then_with(|| self.cmp_structural(v1, v2));
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                a1.len().cmp(&a2.len()).then_with(|| self.cmp_structural(*e1, *e2))
            }
            _ => unreachable!("variant ranks were equal"),
        }
    }

    /// Sorts a conjunct/disjunct list into canonical order (unless a member is fallible) and dedups it.
    pub fn canonicalize_operands(&self, flat: &mut Vec<ExprId>) {
        if !flat.iter().any(|&e| self.is_fallible(e)) {
            flat.sort_by(|&x, &y| self.cmp_canonical(x, y));
        }
        flat.dedup();
    }

    pub fn mk_or(&mut self, a: ExprId, b: ExprId) -> ExprId {
        let mut flat = Vec::new();
        for x in [a, b] {
            match self.node(x) {
                ExprNode::ConstBool(true) => return self.intern(ExprNode::ConstBool(true)),
                ExprNode::ConstBool(false) => {}
                ExprNode::Or(existing) => flat.extend_from_slice(existing),
                _ => flat.push(x),
            }
        }
        if flat.is_empty() {
            return self.intern(ExprNode::ConstBool(false));
        }
        self.canonicalize_operands(&mut flat);
        if flat.len() == 1 { flat[0] } else { self.intern(ExprNode::Or(flat)) }
    }

    pub fn mk_negated(&mut self, id: ExprId) -> ExprId {
        match self.node(id).clone() {
            ExprNode::ConstBool(b) => self.intern(ExprNode::ConstBool(!b)),
            ExprNode::Not(inner) => inner,
            ExprNode::IsNull(x) => self.intern(ExprNode::IsNotNull(x)),
            ExprNode::IsNotNull(x) => self.intern(ExprNode::IsNull(x)),
            ExprNode::EqNullable(l, r) => self.intern(ExprNode::NeNullable(l, r)),
            ExprNode::NeNullable(l, r) => self.intern(ExprNode::EqNullable(l, r)),
            ExprNode::And(items) | ExprNode::Or(items) => {
                let was_and = matches!(self.node(id), ExprNode::And(_));
                let negated: Vec<_> = items.into_iter().map(|item| self.mk_negated(item)).collect();
                negated
                    .into_iter()
                    .reduce(|a, b| if was_and { self.mk_or(a, b) } else { self.mk_and(a, b) })
                    .unwrap_or_else(|| self.intern(ExprNode::ConstBool(!was_and)))
            }
            ExprNode::Cmp(op, l, r) => {
                // Infallible null tests may run before the complementary comparison.
                // For checked operands, preserve one evaluation in the original order.
                if self.is_fallible(id) {
                    return self.intern(ExprNode::Not(id));
                }
                let comp = match op {
                    CmpOp::Eq => CmpOp::Ne,
                    CmpOp::Ne => CmpOp::Eq,
                    CmpOp::Ge => CmpOp::Lt,
                    CmpOp::Lt => CmpOp::Ge,
                    CmpOp::Gt => CmpOp::Le,
                    CmpOp::Le => CmpOp::Gt,
                };
                let mut result = self.intern(ExprNode::Cmp(comp, l, r));
                for operand in [r, l] {
                    if self.ty(operand).nullable {
                        let missing = self.intern(ExprNode::IsNull(operand));
                        result = self.mk_or(missing, result);
                    }
                }
                result
            }
            ExprNode::StartsWith(value, _) if self.ty(value).nullable && !self.is_fallible(id) => {
                let absent = self.intern(ExprNode::IsNull(value));
                let negated = self.intern(ExprNode::Not(id));
                self.mk_or(absent, negated)
            }
            _ => self.intern(ExprNode::Not(id)),
        }
    }

    pub fn mk_and(&mut self, a: ExprId, b: ExprId) -> ExprId {
        let mut flat = Vec::new();
        for x in [a, b] {
            match self.node(x) {
                ExprNode::ConstBool(false) => return self.intern(ExprNode::ConstBool(false)),
                ExprNode::ConstBool(true) => {}
                ExprNode::And(existing) => flat.extend_from_slice(existing),
                _ => flat.push(x),
            }
        }
        if flat.is_empty() {
            return self.intern(ExprNode::ConstBool(true));
        }
        // Conjuncts are reordered only if none is fallible, so a division or overflow stays behind its guard.
        self.canonicalize_operands(&mut flat);
        if flat.len() == 1 { flat[0] } else { self.intern(ExprNode::And(flat)) }
    }

    pub fn import_expr(&mut self, other: &PlanArena, id: ExprId) -> ExprId {
        self.import_mapped(other, id, &[])
    }

    pub(crate) fn import_mapped(&mut self, other: &PlanArena, id: ExprId, fields: &[ExprId]) -> ExprId {
        match other.node(id).clone() {
            ExprNode::ConstBool(b) => self.intern(ExprNode::ConstBool(b)),
            ExprNode::Field(fid) if fields.is_empty() => self.intern(ExprNode::Field(fid)),
            ExprNode::Field(fid) => fields[fid.0 as usize],
            ExprNode::Param(pid) => self.bind_param(other.param(pid).clone()),
            ExprNode::Not(x) => {
                let nx = self.import_mapped(other, x, fields);
                self.intern(ExprNode::Not(nx))
            }
            ExprNode::And(list) => {
                let nl = list.into_iter().map(|c| self.import_mapped(other, c, fields)).collect();
                self.intern(ExprNode::And(nl))
            }
            ExprNode::Or(list) => {
                let nl = list.into_iter().map(|c| self.import_mapped(other, c, fields)).collect();
                self.intern(ExprNode::Or(nl))
            }
            ExprNode::Cmp(op, l, r) => {
                let nl = self.import_mapped(other, l, fields);
                let nr = self.import_mapped(other, r, fields);
                self.intern(ExprNode::Cmp(op, nl, nr))
            }
            ExprNode::Arith(op, l, r) => {
                let nl = self.import_mapped(other, l, fields);
                let nr = self.import_mapped(other, r, fields);
                self.intern(ExprNode::Arith(op, nl, nr))
            }
            ExprNode::IsNull(x) => {
                let nx = self.import_mapped(other, x, fields);
                self.intern(ExprNode::IsNull(nx))
            }
            ExprNode::IsNotNull(x) => {
                let nx = self.import_mapped(other, x, fields);
                self.intern(ExprNode::IsNotNull(nx))
            }
            ExprNode::EqNullable(l, r) => {
                let nl = self.import_mapped(other, l, fields);
                let nr = self.import_mapped(other, r, fields);
                self.intern(ExprNode::EqNullable(nl, nr))
            }
            ExprNode::NeNullable(l, r) => {
                let nl = self.import_mapped(other, l, fields);
                let nr = self.import_mapped(other, r, fields);
                self.intern(ExprNode::NeNullable(nl, nr))
            }
            ExprNode::Coalesce(l, r) => {
                let nl = self.import_mapped(other, l, fields);
                let nr = self.import_mapped(other, r, fields);
                self.intern(ExprNode::Coalesce(nl, nr))
            }
            ExprNode::Trim(x) => {
                let nx = self.import_mapped(other, x, fields);
                self.intern(ExprNode::Trim(nx))
            }
            ExprNode::ByteLen(x) => {
                let nx = self.import_mapped(other, x, fields);
                self.intern(ExprNode::ByteLen(nx))
            }
            ExprNode::CharCount(x) => {
                let nx = self.import_mapped(other, x, fields);
                self.intern(ExprNode::CharCount(nx))
            }
            ExprNode::StartsWith(t, pid) => {
                let nt = self.import_mapped(other, t, fields);
                let npid = self.alloc_param_id(other.param(pid).clone());
                self.intern(ExprNode::StartsWith(nt, npid))
            }
            ExprNode::InSet(fid, pid) => {
                let field = if fields.is_empty() {
                    fid
                } else {
                    let expr = fields[fid.0 as usize];
                    match self.node(expr) {
                        ExprNode::Field(f) => *f,
                        _ => {
                            let Scalar::List(values) = other.param(pid) else { unreachable!() };
                            let mut any = self.intern(ExprNode::ConstBool(false));
                            for value in values {
                                let rhs = self.bind_param(value.clone());
                                let equal = self.intern(ExprNode::Cmp(CmpOp::Eq, expr, rhs));
                                any = self.mk_or(any, equal);
                            }
                            return any;
                        }
                    }
                };
                let npid = self.alloc_param_id(other.param(pid).clone());
                self.intern(ExprNode::InSet(field, npid))
            }
            ExprNode::CaseWhen { arms, else_expr } => {
                let narms = arms
                    .into_iter()
                    .map(|(c, v)| (self.import_mapped(other, c, fields), self.import_mapped(other, v, fields)))
                    .collect();
                let nelse = self.import_mapped(other, else_expr, fields);
                self.intern(ExprNode::CaseWhen { arms: narms, else_expr: nelse })
            }
        }
    }
}

// ============================================================================
// Ordered logical stages, `OrderState` and `Plan`
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SortSpec {
    pub expr: ExprId,
    pub dir: SortDir,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogicalStage {
    Filter(ExprId),
    Sort(Vec<SortSpec>),
    Skip(usize),
    Take(usize),
}

/// First-class semantic ordering state of a pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderState {
    /// Unordered multiset: a source that promises no row order.
    UnorderedBag,
    /// Sorted by non-unique columns; the relative order of ties is unspecified.
    PartialOrder,
    /// Sorted by keys including a unique key (`Schema::key`), or a sequence with a fixed order.
    TotalOrder,
}

/// Statically guaranteed filter-only mode: no sort, window, or projection stages exist.
#[derive(Clone, Copy, Debug)]
pub struct Predicate;
/// Identity queries can yield references into their source.
#[derive(Clone, Copy, Debug)]
pub struct WholeRow;
/// A projection computes its own result values.
#[derive(Clone, Copy, Debug)]
pub struct Projected;

/// Modes whose output is the un-projected entity `T` (borrowing `&'a T` from slice sources).
pub trait WholeRowMode {}
impl WholeRowMode for Predicate {}
impl WholeRowMode for WholeRow {}

/// A statically guaranteed filter-only plan over `T`.
pub type Filter<T> = Plan<T, T, Predicate>;

/// A reusable specification, including the type and ownership of its output.
pub struct Plan<T: Queryable, Out = T, Mode = WholeRow> {
    pub(crate) logical: LogicalPlan<T>,
    output: PhantomData<fn() -> (Out, Mode)>,
}

impl<T: Queryable, O, M> Clone for Plan<T, O, M> {
    fn clone(&self) -> Self { Self::from_logical(self.logical.clone()) }
}
impl<T: Queryable, O, M> std::ops::Deref for Plan<T, O, M> {
    type Target = LogicalPlan<T>;
    fn deref(&self) -> &Self::Target { &self.logical }
}
impl<T: Queryable, O, M> fmt::Debug for Plan<T, O, M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { self.logical.fmt(f) }
}
impl<T: Queryable, O, M> Plan<T, O, M> {
    pub(crate) fn from_logical(logical: LogicalPlan<T>) -> Self {
        Self { logical, output: PhantomData }
    }
}
impl<T: Queryable> Default for Plan<T> {
    fn default() -> Self { Self::new() }
}
impl<T: Queryable> Plan<T> {
    pub fn new() -> Self {
        Self::from_logical(LogicalPlan { snapshot: Snapshot::Inline { filter: None, tree: OnceLock::new() } })
    }
}
impl<T: Queryable> Default for Filter<T> {
    fn default() -> Self { Self::empty() }
}
impl<T: Queryable> Filter<T> {
    pub fn empty() -> Self {
        Self::from_logical(LogicalPlan { snapshot: Snapshot::Inline { filter: None, tree: OnceLock::new() } })
    }
    /// Widens this pure predicate into a general stage-capable `Plan<T>`.
    pub fn into_plan(self) -> Plan<T> {
        Plan::from_logical(self.logical)
    }
}
impl<T: Queryable> From<Filter<T>> for Plan<T> {
    fn from(filter: Filter<T>) -> Self {
        filter.into_plan()
    }
}
/// Read-only query instructions passed to evaluators and compilers.
/// Clones share an immutable snapshot. Extending a shared query creates a new snapshot.
pub struct LogicalPlan<T: Queryable> {
    snapshot: Snapshot<T>,
}

enum Snapshot<T: Queryable> {
    Built(Arc<PlanData<T>>),
    Inline {
        filter: Option<KnownFilter>,
        // Build the tree when an inspector or another handle needs it.
        tree: OnceLock<Arc<PlanData<T>>>,
    },
}

pub(crate) struct PlanData<T: Queryable> {
    pub(crate) arena: PlanArena,
    pub(crate) stages: Vec<LogicalStage>,
    pub(crate) projections: Vec<ExprId>,
    // A trailing disjunction may only extend a filter written since the last select.
    pub(crate) projection_start: usize,
    mask: u64,
    mask_hi: Vec<u64>,
    // Provider-only plans and one-shot predicates never allocate collection execution state.
    local: OnceLock<Box<crate::collections::prepared::Recipe<T>>>,
}

impl<T: Queryable> Clone for LogicalPlan<T> {
    fn clone(&self) -> Self {
        let snapshot = match &self.snapshot {
            Snapshot::Built(data) => Snapshot::Built(data.clone()),
            Snapshot::Inline { filter, tree } => {
                // The first detached copy establishes one logical tree for all subsequent users,
                // including executors that inspect it. A fresh compact query still needs no tree.
                let data = tree.get_or_init(|| Arc::new(PlanData::from_filter(*filter)));
                Snapshot::Inline { filter: *filter, tree: OnceLock::from(data.clone()) }
            }
        };
        Self { snapshot }
    }
}

impl<T: Queryable> Clone for PlanData<T> {
    fn clone(&self) -> Self {
        Self {
            arena: self.arena.clone(),
            stages: self.stages.clone(),
            projections: self.projections.clone(),
            projection_start: self.projection_start,
            mask: self.mask,
            mask_hi: self.mask_hi.clone(),
            local: OnceLock::new(),
        }
    }
}

// `fmt::Debug` is redacted by construction: it never prints parameter values, which may hold PII.
impl<T: Queryable> fmt::Debug for LogicalPlan<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plan")
            .field("stages", &self.data().stages.len())
            .field("field_mask", &format!("0x{:04x}", self.data().mask))
            .field("params", &format!("[REDACTED; {} bound]", self.data().arena.params.len()))
            .finish()
    }
}

impl<T: Queryable> LogicalPlan<T> {
    pub fn schema(&self) -> &'static Schema {
        T::schema()
    }

    /// The expression arena the stages and projections refer to.
    pub fn arena(&self) -> &PlanArena {
        &self.data().arena
    }

    /// Projected expressions; empty for a query that yields its entity.
    pub fn projections(&self) -> &[ExprId] {
        match &self.snapshot { Snapshot::Inline { .. } => &[], Snapshot::Built(data) => &data.projections }
    }

    pub fn stages(&self) -> &[LogicalStage] {
        &self.data().stages
    }

    pub fn params_unredacted(&self) -> &[Scalar] {
        &self.data().arena.params
    }

    pub fn mentions(&self, fid: FieldId) -> bool {
        let index = usize::from(fid.0);
        let data = self.data();
        let word = match index / 64 {
            0 => data.mask,
            n => data.mask_hi.get(n - 1).copied().unwrap_or_default(),
        };
        word & (1u64 << (index % 64)) != 0
    }

    /// Whether this plan can be composed as a single whole-row predicate.
    pub fn is_filter_only(&self) -> bool {
        self.projections().is_empty()
            && self.stages().iter().all(|stage| matches!(stage, LogicalStage::Filter(_)))
    }

    pub(crate) fn from_known_filter(filter: KnownFilter) -> Self {
        Self { snapshot: Snapshot::Inline { filter: Some(filter), tree: OnceLock::new() } }
    }

    pub(crate) fn known_filter(&self) -> Option<KnownFilter> {
        match &self.snapshot { Snapshot::Inline { filter, .. } => *filter, Snapshot::Built(_) => None }
    }

    pub(crate) fn is_empty_plan(&self) -> bool {
        matches!(self.snapshot, Snapshot::Inline { filter: None, .. })
    }

    pub(crate) fn is_shared(&self) -> bool {
        match &self.snapshot {
            Snapshot::Built(data) => Arc::strong_count(data) > 1,
            Snapshot::Inline { tree, .. } => tree.get().is_some_and(|data| Arc::strong_count(data) > 1),
        }
    }

    fn data(&self) -> &PlanData<T> {
        match &self.snapshot {
            Snapshot::Built(data) => data,
            Snapshot::Inline { filter, tree } => tree.get_or_init(|| Arc::new(PlanData::from_filter(*filter))),
        }
    }

    pub(crate) fn data_mut(&mut self) -> &mut PlanData<T> {
        if let Snapshot::Inline { filter, tree } = &mut self.snapshot {
            let data = tree.take().unwrap_or_else(|| Arc::new(PlanData::from_filter(*filter)));
            self.snapshot = Snapshot::Built(data);
        }
        let Snapshot::Built(data) = &mut self.snapshot else { unreachable!() };
        let data = Arc::make_mut(data);
        data.local.take();
        data
    }

    pub(crate) fn field_expr(&mut self, field: FieldId) -> ExprId {
        if let Some(Some(id)) = self.arena().field_ids.get(field.0 as usize) { return *id; }
        self.data_mut().arena.intern(ExprNode::Field(field))
    }

    pub(crate) fn projection_start(&self) -> usize {
        match &self.snapshot { Snapshot::Inline { .. } => 0, Snapshot::Built(data) => data.projection_start }
    }

    pub(crate) fn recipe(&self) -> &crate::collections::prepared::Recipe<T> {
        self.data().local.get_or_init(|| Box::new(crate::collections::prepared::Recipe::bind(self)))
    }

    /// Computes semantic `OrderState` starting from `initial` (`UnorderedBag` for a source with no row order, `TotalOrder` for a slice).
    pub fn order_state(&self, initial: OrderState) -> OrderState {
        let mut state = initial;
        for st in &self.data().stages {
            if let LogicalStage::Sort(keys) = st {
                if keys.is_empty() {
                    continue;
                }
                let includes_pk = keys.iter().any(|k| {
                    matches!(self.data().arena.node(k.expr), ExprNode::Field(fid) if Some(*fid) == T::KEY)
                });
                if includes_pk || state == OrderState::TotalOrder {
                    state = OrderState::TotalOrder;
                } else {
                    state = OrderState::PartialOrder;
                }
            }
        }
        state
    }

    /// True if `Skip` or `Take` is applied while ordering is not `TotalOrder` (non-deterministic row selection).
    pub fn has_nondeterministic_window(&self, initial: OrderState) -> bool {
        let mut state = initial;
        for st in &self.data().stages {
            match st {
                LogicalStage::Sort(keys) if !keys.is_empty() => {
                    let includes_pk = keys.iter().any(|k| {
                        matches!(self.data().arena.node(k.expr), ExprNode::Field(fid) if Some(*fid) == T::KEY)
                    });
                    state = if includes_pk || state == OrderState::TotalOrder {
                        OrderState::TotalOrder
                    } else {
                        OrderState::PartialOrder
                    };
                }
                LogicalStage::Skip(n) if *n > 0 && state != OrderState::TotalOrder => return true,
                LogicalStage::Take(n) if *n > 0 && state != OrderState::TotalOrder => return true,
                _ => {}
            }
        }
        false
    }
}

impl<T: Queryable> PlanData<T> {
    fn new() -> Self {
        Self { arena: PlanArena::for_schema(T::schema()), stages: Vec::new(), projections: Vec::new(),
            projection_start: 0, mask: 0, mask_hi: Vec::new(), local: OnceLock::new() }
    }

    fn from_filter(filter: Option<KnownFilter>) -> Self {
        let mut data = Self::new();
        if let Some(filter) = filter {
            let id = filter.lower(&mut data.arena);
            data.stages.push(LogicalStage::Filter(id));
            data.refresh_mask();
        }
        data
    }

    pub(crate) fn refresh_mask(&mut self) {
        self.mask = 0;
        self.mask_hi.clear();
        let mut visit = |fid: FieldId| {
            let index = usize::from(fid.0);
            let bit = 1u64 << (index % 64);
            if index < 64 {
                self.mask |= bit;
            } else {
                let word = index / 64;
                if self.mask_hi.len() < word {
                    self.mask_hi.resize(word, 0);
                }
                self.mask_hi[word - 1] |= bit;
            }
        };
        for stage in &self.stages {
            match stage {
                LogicalStage::Filter(expr) => self.arena.visit_fields(*expr, &mut visit),
                LogicalStage::Sort(keys) => {
                    for key in keys { self.arena.visit_fields(key.expr, &mut visit); }
                }
                LogicalStage::Skip(_) | LogicalStage::Take(_) => {}
            }
        }
        for &expr in &self.projections {
            self.arena.visit_fields(expr, &mut visit);
        }
    }

}

// ============================================================================
// Expression evaluator and the reference meaning of a plan
// ============================================================================

pub fn eval_expr<R: Queryable>(nodes: &[TypedNode], params: &[Scalar], id: ExprId, row: &R) -> Result<Scalar, EvalError> {
    eval_fields(nodes, params, id, &|field| row.field_scalar(field))
}

pub(crate) fn eval_fields(nodes: &[TypedNode], params: &[Scalar], id: ExprId, row: &(impl Fn(FieldId) -> Scalar + ?Sized)) -> Result<Scalar, EvalError> {
    Ok(match &nodes[id.0 as usize].op {
        ExprNode::ConstBool(b) => Scalar::Bool(*b),
        ExprNode::Field(fid) => row(*fid).checked()?,
        ExprNode::Param(pid) => params[pid.0 as usize].clone().checked()?,
        ExprNode::Not(x) => match eval_fields(nodes, params, *x, row)? {
            Scalar::Bool(b) => Scalar::Bool(!b),
            _ => unreachable!(),
        },
        ExprNode::And(items) => {
            for &c in items {
                if eval_fields(nodes, params, c, row)? == Scalar::Bool(false) {
                    return Ok(Scalar::Bool(false));
                }
            }
            Scalar::Bool(true)
        }
        ExprNode::Or(items) => {
            for &c in items {
                if eval_fields(nodes, params, c, row)? == Scalar::Bool(true) {
                    return Ok(Scalar::Bool(true));
                }
            }
            Scalar::Bool(false)
        }
        ExprNode::Cmp(op, l, r) => {
            let lv = eval_fields(nodes, params, *l, row)?;
            let rv = eval_fields(nodes, params, *r, row)?;
            if lv == Scalar::Null || rv == Scalar::Null {
                return Ok(Scalar::Bool(false));
            }
            let ord = cmp_non_null(&lv, &rv);
            let res = match op {
                CmpOp::Eq => lv == rv,
                CmpOp::Ne => lv != rv,
                CmpOp::Lt => ord == Some(Ordering::Less),
                CmpOp::Le => matches!(ord, Some(Ordering::Less | Ordering::Equal)),
                CmpOp::Gt => ord == Some(Ordering::Greater),
                CmpOp::Ge => matches!(ord, Some(Ordering::Greater | Ordering::Equal)),
            };
            Scalar::Bool(res)
        }
        ExprNode::Arith(op, l, r) => {
            let lv = eval_fields(nodes, params, *l, row)?;
            let rv = eval_fields(nodes, params, *r, row)?;
            match (lv, rv) {
                (Scalar::Null, _) | (_, Scalar::Null) => Scalar::Null,
                (Scalar::I64(a), Scalar::I64(b)) => Scalar::I64(op.checked(a, b)?),
                _ => unreachable!(),
            }
        }
        ExprNode::IsNull(x) => Scalar::Bool(eval_fields(nodes, params, *x, row)? == Scalar::Null),
        ExprNode::IsNotNull(x) => Scalar::Bool(eval_fields(nodes, params, *x, row)? != Scalar::Null),
        ExprNode::EqNullable(l, r) => {
            Scalar::Bool(eval_fields(nodes, params, *l, row)? == eval_fields(nodes, params, *r, row)?)
        }
        ExprNode::NeNullable(l, r) => {
            Scalar::Bool(eval_fields(nodes, params, *l, row)? != eval_fields(nodes, params, *r, row)?)
        }
        ExprNode::Coalesce(l, r) => {
            let v = eval_fields(nodes, params, *l, row)?;
            if v == Scalar::Null { eval_fields(nodes, params, *r, row)? } else { v }
        }
        ExprNode::Trim(x) => match eval_fields(nodes, params, *x, row)? {
            Scalar::Str(s) => Scalar::Str(s.trim_matches(' ').to_owned()), // `trim` here removes the ASCII space only
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::ByteLen(x) => match eval_fields(nodes, params, *x, row)? {
            Scalar::Str(s) => Scalar::U64(s.len() as u64), // Rust UTF-8 byte length
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::CharCount(x) => match eval_fields(nodes, params, *x, row)? {
            Scalar::Str(s) => Scalar::U64(s.chars().count() as u64), // Unicode scalar count (including '\0')
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::StartsWith(t, pid) => {
            params[pid.0 as usize].validate()?;
            match (eval_fields(nodes, params, *t, row)?, &params[pid.0 as usize]) {
                (Scalar::Str(s), Scalar::Str(prefix)) => Scalar::Bool(s.starts_with(prefix)),
                _ => Scalar::Bool(false),
            }
        }
        ExprNode::InSet(fid, pid) => {
            let actual = row(*fid).checked()?;
            let list = &params[pid.0 as usize];
            list.validate()?;
            let Scalar::List(items) = list else { unreachable!() };
            Scalar::Bool(items.contains(&actual))
        }
        ExprNode::CaseWhen { arms, else_expr } => {
            for &(c, v) in arms {
                if eval_fields(nodes, params, c, row)? == Scalar::Bool(true) {
                    return eval_fields(nodes, params, v, row);
                }
            }
            eval_fields(nodes, params, *else_expr, row)?
        }
    })
}

fn cmp_non_null(a: &Scalar, b: &Scalar) -> Option<Ordering> {
    match (a, b) {
        (Scalar::I64(x), Scalar::I64(y)) => x.partial_cmp(y),
        (Scalar::U64(x), Scalar::U64(y)) => x.partial_cmp(y),
        (Scalar::Str(x), Scalar::Str(y)) => x.partial_cmp(y),
        (Scalar::Bool(x), Scalar::Bool(y)) => x.partial_cmp(y),
        (Scalar::Sym(x), Scalar::Sym(y)) => x.ord.partial_cmp(&y.ord), // declaration order, as Rust `Ord`
        (Scalar::Bytes(x), Scalar::Bytes(y)) => x.partial_cmp(y), // byte-wise; a prefix sorts first
        (Scalar::F64(x), Scalar::F64(y)) => x.partial_cmp(y),
        (Scalar::Timestamp(x), Scalar::Timestamp(y)) => x.partial_cmp(y),
        (Scalar::Date(x), Scalar::Date(y)) => x.partial_cmp(y),
        (Scalar::Uuid(x), Scalar::Uuid(y)) => x.partial_cmp(y),
        _ => None,
    }
}

fn cmp_for_sort(a: &Scalar, b: &Scalar) -> Ordering {
    match (a, b) {
        (Scalar::Null, Scalar::Null) => Ordering::Equal,
        (Scalar::Null, _) => Ordering::Less, // `NULLS FIRST` in Asc, `NULLS LAST` in Desc (reversed)
        (_, Scalar::Null) => Ordering::Greater,
        _ => cmp_non_null(a, b).unwrap_or(Ordering::Equal),
    }
}

/// Stable sort of `rows` by `keys`, as the reference evaluator orders them.
pub fn sort_rows_by_keys<R: Queryable, I: std::borrow::Borrow<R>>(
    rows: &mut Vec<I>,
    nodes: &[TypedNode],
    params: &[Scalar],
    keys: &[SortSpec],
) -> Result<(), EvalError> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut keyed: Vec<(Vec<Scalar>, I)> = Vec::with_capacity(rows.len());
    for r in rows.drain(..) {
        let mut vals = Vec::with_capacity(keys.len());
        for k in keys {
            vals.push(eval_expr(nodes, params, k.expr, r.borrow())?);
        }
        keyed.push((vals, r));
    }
    keyed.sort_by(|(va, _), (vb, _)| {
        for (i, k) in keys.iter().enumerate() {
            let ord = cmp_for_sort(&va[i], &vb[i]);
            if ord != Ordering::Equal {
                return match k.dir {
                    SortDir::Asc => ord,
                    SortDir::Desc => ord.reverse(),
                };
            }
        }
        Ordering::Equal
    });
    *rows = keyed.into_iter().map(|(_, r)| r).collect();
    Ok(())
}

/// The reference meaning of a plan: each `LogicalStage` applied in sequence, with no fusion.
/// Clones every surviving row; see `eval_unfused_items` for the form that does not.
pub fn eval_unfused_rows<T: Queryable>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    dataset: &[T],
) -> Result<Vec<T>, EvalError> {
    let kept = eval_unfused_items(mandatory_scope, plan, dataset.iter().collect::<Vec<&T>>())?;
    Ok(kept.into_iter().map(T::duplicate).collect())
}

/// `eval_unfused_rows` over items that are, or borrow, the entity: `&T` for a borrowed collection,
/// `T` for an owned one. Items are filtered, reordered and windowed by move; none is cloned.
pub fn eval_unfused_items<T: Queryable, I: std::borrow::Borrow<T>>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    items: Vec<I>,
) -> Result<Vec<I>, EvalError> {
    let mut rows = items;
    let keep = |arena: &PlanArena, fid: ExprId, rows: Vec<I>| -> Result<Vec<I>, EvalError> {
        let mut next = Vec::with_capacity(rows.len());
        for r in rows {
            if eval_expr(&arena.nodes, &arena.params, fid, r.borrow())? == Scalar::Bool(true) {
                next.push(r);
            }
        }
        Ok(next)
    };

    if let Some(scope) = mandatory_scope {
        for st in scope.stages() {
            if let LogicalStage::Filter(fid) = st {
                rows = keep(scope.arena(), *fid, rows)?;
            }
        }
    }

    for stage in plan.stages() {
        match stage {
            LogicalStage::Filter(fid) => rows = keep(plan.arena(), *fid, rows)?,
            // Order law: a sort stage is one stable sort of the current sequence, nothing more.
            // No state is kept between stages, so `skip(0)` is an identity by construction.
            LogicalStage::Sort(keys) => {
                sort_rows_by_keys(&mut rows, &plan.arena().nodes, &plan.arena().params, keys)?;
            }
            LogicalStage::Skip(n) => {
                rows.drain(..(*n).min(rows.len()));
            }
            LogicalStage::Take(n) => rows.truncate(*n),
        }
    }

    Ok(rows)
}

