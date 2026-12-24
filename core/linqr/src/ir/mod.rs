//! The intermediate representation: scalars, the hash-consed, parameterized expression arena,
//! the ordered logical stages of a `Plan`, and the reference evaluator that defines what a plan
//! means. Nothing here knows how a plan would be run anywhere but in memory.

pub use crate::entity::*;
use std::cmp::Ordering;
use std::marker::PhantomData;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, OnceLock};

pub const MAX_ARENA_NODES: usize = 1_024;
pub const MAX_DECISIONS_PER_PROBE: usize = 64;
pub const MAX_TOTAL_DECISIONS: usize = 2_048;

/// Why LinqR could not safely finish capturing an expression.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureError {
    ArenaNodes,
    ArenaParameters,
    DecisionsPerProbe,
    TotalDecisions,
    ReplayDrift,
    ForeignCapture,
    InvalidReference,
    InvalidOperands,
    DecisionDiagram,
    RowDependentDirection,
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ArenaNodes => write!(f, "expression capture exceeded {MAX_ARENA_NODES} nodes"),
            Self::ArenaParameters => write!(f, "expression capture exceeded {MAX_ARENA_NODES} parameters"),
            Self::DecisionsPerProbe => write!(f, "closure capture exceeded {MAX_DECISIONS_PER_PROBE} decisions in one probe"),
            Self::TotalDecisions => write!(f, "closure capture exceeded {MAX_TOTAL_DECISIONS} decisions in total"),
            Self::InvalidReference => f.write_str("expression references an unavailable field, operand, parameter or group slot"),
            Self::InvalidOperands => f.write_str("expression operands have incompatible types"),
            Self::ForeignCapture => f.write_str("this value belongs to a different query capture. Use rows, keys and measures from the current builder"),
            Self::ReplayDrift => f.write_str("the closure's decisions changed during capture replay"),
            Self::RowDependentDirection => f.write_str("a sort direction must not depend on the row"),
            Self::DecisionDiagram => f.write_str("closure capture exceeded the decision diagram reduction budget"),
        }
    }
}

impl std::error::Error for CaptureError {}

#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvalError {
    Capture(CaptureError),
    DivisionByZero,
    /// The quotient requires more fractional digits than an exact decimal can hold.
    InexactDivision,
    ArithmeticOverflow,
    UnsupportedJoin(&'static str),
    /// A float that is NaN or infinite was read. Neither is a value of a float column.
    NonFiniteFloat,
    /// A value could not be represented in its scalar domain (such as a sub-microsecond instant).
    InvalidValue(EncodeError),
    /// A scalar could not be decoded into the query's requested Rust output.
    Decode(DecodeError),
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EvalError::Capture(err) => fmt::Display::fmt(err, f),
            EvalError::DivisionByZero => f.write_str("division by zero"),
            EvalError::InexactDivision => f.write_str("decimal division has no exact result at scale 28 or less"),
            EvalError::ArithmeticOverflow => f.write_str("arithmetic overflowed"),
            EvalError::UnsupportedJoin(reason) => f.write_str(reason),
            EvalError::NonFiniteFloat => f.write_str("a float that is NaN or infinite is not a value"),
            EvalError::InvalidValue(err) => fmt::Display::fmt(err, f),
            EvalError::Decode(err) => fmt::Display::fmt(err, f),
        }
    }
}
impl std::error::Error for EvalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Capture(err) => Some(err),
            Self::InvalidValue(err) => Some(err),
            Self::Decode(err) => Some(err),
            _ => None,
        }
    }
}
impl From<DecodeError> for EvalError {
    fn from(err: DecodeError) -> Self {
        Self::Decode(err)
    }
}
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
    Decimal,
    Vector(u16),
    Invalid,
}

/// Shared, immutable finite `f32` vector payload carried inside [`Scalar::Vector`].
///
/// Equality, ordering, and hashing treat `-0.0` as `0.0`.
#[derive(Clone, Debug)]
pub struct VectorData(pub Arc<[f32]>);

impl VectorData {
    #[inline]
    pub fn from_slice(coords: &[f32]) -> Self {
        let normalized: Vec<f32> = coords
            .iter()
            .map(|&c| if c == 0.0 { 0.0 } else { c })
            .collect();
        Self(Arc::from(normalized))
    }

    #[inline]
    pub fn is_finite(&self) -> bool {
        self.0.iter().all(|c| c.is_finite())
    }
}

impl std::ops::Deref for VectorData {
    type Target = [f32];
    #[inline]
    fn deref(&self) -> &[f32] {
        &self.0
    }
}

impl PartialEq for VectorData {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}
impl Eq for VectorData {}
impl PartialOrd for VectorData {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for VectorData {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.len().cmp(&other.0.len()).then_with(|| {
            for (&a, &b) in self.0.iter().zip(other.0.iter()) {
                let a = if a == 0.0 { 0.0 } else { a };
                let b = if b == 0.0 { 0.0 } else { b };
                let ord = a.partial_cmp(&b).unwrap_or_else(|| a.total_cmp(&b));
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            std::cmp::Ordering::Equal
        })
    }
}
impl std::hash::Hash for VectorData {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.len().hash(state);
        for &c in self.0.iter() {
            (if c == 0.0 { 0.0f32 } else { c }).to_bits().hash(state);
        }
    }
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
    /// An exact base-10 fixed-point decimal (`|mantissa| <= 2^96 - 1`, `scale <= 28`).
    Decimal(crate::value::Decimal),
    /// A fixed-dimension finite `f32` embedding vector.
    Vector(VectorData),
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
            Scalar::Decimal(_) => ScalarKind::Decimal,
            Scalar::Vector(v) => ScalarKind::Vector(v.len().min(u16::MAX as usize) as u16),
            Scalar::Invalid(_) => ScalarKind::Invalid,
        }
    }

    /// True for a NaN or infinite float, directly, in a vector, or inside a list.
    #[inline]
    pub fn non_finite(&self) -> bool {
        match self {
            Scalar::F64(v) => !v.is_finite(),
            Scalar::Vector(v) => !v.is_finite(),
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
    pub fn checked(self) -> Result<Scalar, EvalError> {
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
            Scalar::Decimal(d) => d.to_string(),
            Scalar::Vector(v) => format!(
                "[{}]",
                v.iter()
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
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

impl CmpOp {
    /// Whether comparing these operands requires their relative order.
    pub const fn is_ordered(self) -> bool {
        matches!(self, Self::Lt | Self::Le | Self::Gt | Self::Ge)
    }

    /// The same comparison with its operands exchanged.
    pub const fn reversed(self) -> Self {
        match self {
            Self::Eq | Self::Ne => self,
            Self::Lt => Self::Gt,
            Self::Le => Self::Ge,
            Self::Gt => Self::Lt,
            Self::Ge => Self::Le,
        }
    }

    /// Complement on non-null values. Negating a predicate also needs to
    /// account for absent operands, as in [PlanArena::mk_negated].
    pub const fn complement_non_null(self) -> Self {
        match self {
            Self::Eq => Self::Ne,
            Self::Ne => Self::Eq,
            Self::Lt => Self::Ge,
            Self::Le => Self::Gt,
            Self::Gt => Self::Le,
            Self::Ge => Self::Lt,
        }
    }

    #[inline]
    pub(crate) fn test<T: Ord>(self, lhs: T, rhs: T) -> bool {
        match self {
            Self::Eq => lhs == rhs,
            Self::Ne => lhs != rhs,
            Self::Lt => lhs < rhs,
            Self::Le => lhs <= rhs,
            Self::Gt => lhs > rhs,
            Self::Ge => lhs >= rhs,
        }
    }
}

/// A direct field or bound integer comparison. Expand only when a tree is required.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KnownExpr {
    Field(FieldId),
    Signed(FieldId, CmpOp, i64),
    Unsigned(FieldId, CmpOp, u64),
}
// Both replay identity and literal binding use the same integer threshold.
// At the maximum value the original comparison must survive.
pub(crate) fn integer_successor(op: CmpOp, value: &Scalar) -> Option<(CmpOp, Scalar)> {
    let op = match op {
        CmpOp::Gt => CmpOp::Ge,
        CmpOp::Le => CmpOp::Lt,
        _ => return None,
    };
    Some((op, match value {
        Scalar::I64(n) => Scalar::I64(n.checked_add(1)?),
        Scalar::U64(n) => Scalar::U64(n.checked_add(1)?),
        _ => return None,
    }))
}

impl KnownExpr {
    pub(crate) fn integer(field: FieldId, op: CmpOp, value: &Scalar) -> Option<Self> {
        let next = integer_successor(op, value);
        let (op, value) = next.as_ref().map_or((op, value), |(op, n)| (*op, n));
        match value {
            Scalar::I64(n) => Some(Self::Signed(field, op, *n)),
            Scalar::U64(n) => Some(Self::Unsigned(field, op, *n)),
            _ => None,
        }
    }

    // A deferred explicit handle is the first expression in an empty arena.
    pub(crate) fn root(self) -> ExprId {
        match self { Self::Field(_) => ExprId(0), _ => ExprId(2) }
    }

    pub(crate) fn lower(self, arena: &mut PlanArena) -> ExprId {
        let (field, op, value) = match self {
            Self::Field(field) => return arena.intern(ExprNode::Field(field)),
            Self::Signed(field, op, n) => (field, op, Scalar::I64(n)),
            Self::Unsigned(field, op, n) => (field, op, Scalar::U64(n)),
        };
        let left = arena.intern(ExprNode::Field(field));
        arena.compare_literal(op, left, value)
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

    #[inline]
    pub(crate) fn checked_u64(self, left: u64, right: u64) -> Result<u64, EvalError> {
        match self {
            Self::Add => left.checked_add(right),
            Self::Sub => left.checked_sub(right),
            Self::Mul => left.checked_mul(right),
            Self::Div if right == 0 => return Err(EvalError::DivisionByZero),
            Self::Div => left.checked_div(right),
        }
        .ok_or(EvalError::ArithmeticOverflow)
    }

    #[inline]
    pub(crate) fn checked_f64(self, left: f64, right: f64) -> Result<f64, EvalError> {
        let res = match self {
            Self::Add => left + right,
            Self::Sub => left - right,
            Self::Mul => left * right,
            Self::Div if right == 0.0 => return Err(EvalError::DivisionByZero),
            Self::Div => left / right,
        };
        if !res.is_finite() {
            return Err(EvalError::ArithmeticOverflow);
        }
        Ok(res)
    }

    #[inline]
    pub fn checked_decimal(
        self,
        left: crate::value::Decimal,
        right: crate::value::Decimal,
    ) -> Result<crate::value::Decimal, EvalError> {
        match self {
            Self::Add => left.checked_add(right),
            Self::Sub => left.checked_sub(right),
            Self::Mul => left.checked_mul(right),
            Self::Div => return left.div_exact(right),
        }
        .ok_or(EvalError::ArithmeticOverflow)
    }
}

/// Distance or similarity metric evaluated over two equal-dimension [`Vector`](crate::Vector)s.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VectorMetric {
    /// Euclidean distance: `sqrt(sum_i (a_i - b_i)^2)`.
    L2,
    /// Cosine distance: `1 - (a · b) / (||a|| * ||b||)` (errors on zero-norm vectors).
    Cosine,
    /// Inner product: `sum_i (a_i * b_i)`.
    InnerProduct,
}

#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExprNode<E = ExprId, P = ParamId> {
    ConstBool(bool),
    Field(FieldId),
    Param(P),
    Not(E),
    And(Vec<E>),
    Or(Vec<E>),
    Cmp(CmpOp, E, E),
    Arith(ArithOp, E, E),
    IsNull(E),
    IsNotNull(E),
    EqNullable(E, E),
    NeNullable(E, E),
    Coalesce(E, E),
    Trim(E),
    Lower(E),
    Upper(E),
    ByteLen(E),   // Rust `str::len()` (UTF-8 octets: "é".len() == 2)
    CharCount(E), // Rust `str::chars().count()` (Unicode scalar values: "é" == 1, "a\0b" == 3)
    StartsWith(E, P),
    EndsWith(E, P),
    Contains(E, P),
    Matches(E, P, Option<char>),
    InSet(E, P), // Single `P` holding `Scalar::List`
    CaseWhen {
        arms: Vec<(E, E)>,
        else_expr: E,
    },
    /// Exact distance or inner product between two equal-dimension vectors, yielding `f64`
    /// (or `Option<f64>` when either operand is nullable).
    VectorDistance {
        metric: VectorMetric,
        lhs: E,
        rhs: E,
    },
    /// Reference to an output slot of a preceding [`LogicalStage::Group`].
    GroupSlot {
        generation: u16,
        slot: u16,
        ty: ValueType,
    },
}

impl<E, P> ExprNode<E, P> {
    // Shared by scoped construction and substitution into a different arena.
    // Each child is visited before its parameter, in evaluation order.
    fn map_ids<C>(
        self,
        cx: &mut C,
        expr: impl Fn(&mut C, E) -> ExprId,
        param: impl Fn(&mut C, P) -> ParamId,
    ) -> ExprNode {
        use ExprNode::*;
        match self {
            Field(f) => Field(f),
            ConstBool(b) => ConstBool(b),
            Param(p) => Param(param(cx, p)),
            Not(a) => Not(expr(cx, a)),
            And(xs) => And(xs.into_iter().map(|x| expr(cx, x)).collect()),
            Or(xs) => Or(xs.into_iter().map(|x| expr(cx, x)).collect()),
            Cmp(op, a, b) => Cmp(op, expr(cx, a), expr(cx, b)),
            Arith(op, a, b) => Arith(op, expr(cx, a), expr(cx, b)),
            IsNull(a) => IsNull(expr(cx, a)),
            IsNotNull(a) => IsNotNull(expr(cx, a)),
            EqNullable(a, b) => EqNullable(expr(cx, a), expr(cx, b)),
            NeNullable(a, b) => NeNullable(expr(cx, a), expr(cx, b)),
            Coalesce(a, b) => Coalesce(expr(cx, a), expr(cx, b)),
            Trim(a) => Trim(expr(cx, a)),
            Lower(a) => Lower(expr(cx, a)),
            Upper(a) => Upper(expr(cx, a)),
            ByteLen(a) => ByteLen(expr(cx, a)),
            CharCount(a) => CharCount(expr(cx, a)),
            StartsWith(a, p) => StartsWith(expr(cx, a), param(cx, p)),
            EndsWith(a, p) => EndsWith(expr(cx, a), param(cx, p)),
            Contains(a, p) => Contains(expr(cx, a), param(cx, p)),
            Matches(a, p, sep) => Matches(expr(cx, a), param(cx, p), sep),
            InSet(a, p) => InSet(expr(cx, a), param(cx, p)),
            CaseWhen { arms, else_expr } => CaseWhen {
                arms: arms.into_iter().map(|(a, b)| (expr(cx, a), expr(cx, b))).collect(),
                else_expr: expr(cx, else_expr),
            },
            VectorDistance { metric, lhs, rhs } => VectorDistance {
                metric,
                lhs: expr(cx, lhs),
                rhs: expr(cx, rhs),
            },
            GroupSlot { generation, slot, ty } => GroupSlot { generation, slot, ty },
        }
    }
}

/// One scalar aggregate fold over a whole query or one group's members.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AggregateOp {
    Count,
    Sum { expr: ExprId, total: ValueKind },
    Min { expr: ExprId },
    Max { expr: ExprId },
    Avg { expr: ExprId },
}

impl AggregateOp {
    /// A checked total can fail even when its selector is a plain field.
    pub fn can_error(self, arena: &PlanArena) -> bool {
        matches!(self, Self::Sum { .. } | Self::Avg { .. })
            || self.expr().is_some_and(|x| arena.can_error(x))
    }

    /// Whether measure state can fail independently of reading a valid operand.
    pub fn checks_accumulator(self) -> bool {
        matches!(self, Self::Sum { total: ValueKind::F64, .. })
    }

    #[inline]
    pub fn expr(self) -> Option<ExprId> {
        match self {
            Self::Count => None,
            Self::Sum { expr, .. }
            | Self::Min { expr }
            | Self::Max { expr }
            | Self::Avg { expr } => Some(expr),
        }
    }

    pub fn output_type_nodes(self, nodes: &[TypedNode]) -> ValueType {
        match self {
            Self::Count => ValueType::of(ValueKind::U64, false),
            Self::Sum { total, .. } => ValueType::of(total, false),
            Self::Min { expr } | Self::Max { expr } => {
                ValueType::of(nodes[expr.0 as usize].ty.kind, true)
            }
            Self::Avg { .. } => ValueType::of(ValueKind::F64, true),
        }
    }

    pub fn output_type(self, arena: &PlanArena) -> ValueType {
        self.output_type_nodes(&arena.nodes)
    }

    /// The same result as finishing an accumulator without stepping it.
    pub fn empty_scalar(self) -> Result<Scalar, EvalError> {
        AggregateAcc::from_op(self).finish()
    }

    pub(crate) fn remap(self, map: &mut impl FnMut(ExprId) -> ExprId) -> Self {
        match self {
            Self::Count => Self::Count,
            Self::Sum { expr, total } => Self::Sum { expr: map(expr), total },
            Self::Min { expr } => Self::Min { expr: map(expr) },
            Self::Max { expr } => Self::Max { expr: map(expr) },
            Self::Avg { expr } => Self::Avg { expr: map(expr) },
        }
    }

    pub fn import_into(self, dst: &mut PlanArena, src: &PlanArena) -> Self {
        self.remap(&mut |id| dst.import_expr(src, id))
    }
}

/// One scalar output column produced by [`GroupSpec`]: either a group key component or an aggregate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GroupSlot {
    Key(usize),
    Aggregate(AggregateOp),
}

impl GroupSlot {
    pub fn output_type_nodes(self, nodes: &[TypedNode], keys: &[ExprId]) -> ValueType {
        match self {
            Self::Key(idx) => nodes[keys[idx].0 as usize].ty,
            Self::Aggregate(op) => op.output_type_nodes(nodes),
        }
    }

    pub fn output_type(self, arena: &PlanArena, keys: &[ExprId]) -> ValueType {
        self.output_type_nodes(&arena.nodes, keys)
    }
}

/// Stage descriptor partitioning surviving rows by `keys` and folding each partition into `slots`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GroupSpec {
    pub generation: u16,
    pub keys: Vec<ExprId>,
    pub slots: Vec<GroupSlot>,
    /// True when lowered from `.distinct()` (all slots are `GroupSlot::Key(0..keys.len())`).
    pub distinct: bool,
}

impl GroupSpec {
    /// Member operations the group evaluates before it can deliver any output.
    /// Consumers of group rows can discard slots only after this fold.
    pub fn aggregates(&self) -> impl Iterator<Item = AggregateOp> + '_ {
        self.slots.iter().filter_map(|slot| match slot {
            GroupSlot::Key(_) => None,
            GroupSlot::Aggregate(op) => Some(*op),
        })
    }

    /// Partitioning and folding consume the entire stage, even for a single output.
    /// This also covers distinct, which partitions by its projected keys.
    pub fn can_error(&self, arena: &PlanArena) -> bool {
        self.keys.iter().any(|&k| arena.can_error(k))
            || self.aggregates().any(|op| op.can_error(arena))
    }

    fn remap(&self, offset: u16, map: &mut impl FnMut(ExprId) -> ExprId) -> Self {
        let keys = self.keys.iter().copied().map(&mut *map).collect();
        let slots = self.slots.iter().map(|&slot| match slot {
            GroupSlot::Key(i) => GroupSlot::Key(i),
            GroupSlot::Aggregate(op) => GroupSlot::Aggregate(op.remap(map)),
        }).collect();
        Self { generation: self.generation + offset, keys, slots, distinct: self.distinct }
    }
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

#[non_exhaustive]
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
    Decimal,
    Vector(u16),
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
    pub effects: Effects,
}

/// Static properties only. A cached template never depends on the current parameter values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Effects {
    checked: bool,
    validates: bool,
    field_mask: u64,
}

/// A direct comparison viewed with the field on the left. The original
/// expression, evaluation order and parameter slots stay unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldComparison {
    pub field: FieldId,
    pub op: CmpOp,
    pub param: ParamId,
    /// Nullable equality and inequality compare nulls as values.
    /// Ordinary comparisons return false if either operand is null.
    pub null_safe: bool,
}

impl ExprNode {
    /// Recognizes only a bare field and a parameter, in either order.
    pub fn field_comparison(&self, nodes: &[TypedNode]) -> Option<FieldComparison> {
        let (op, a, b, null_safe) = match *self {
            Self::Cmp(op, a, b) => (op, a, b, false),
            Self::EqNullable(a, b) => (CmpOp::Eq, a, b, true),
            Self::NeNullable(a, b) => (CmpOp::Ne, a, b, true),
            _ => return None,
        };
        let (field, op, param) = match (&nodes[a.0 as usize].op, &nodes[b.0 as usize].op) {
            (Self::Field(f), Self::Param(p)) => (*f, op, *p),
            (Self::Param(p), Self::Field(f)) => (*f, op.reversed(), *p),
            _ => return None,
        };
        Some(FieldComparison { field, op, param, null_safe })
    }

    /// The single definition of operand edges, shared by binding and field discovery.
    pub fn visit_children(&self, mut visit: impl FnMut(ExprId)) {
        use ExprNode::*;
        match self {
            Not(x) | IsNull(x) | IsNotNull(x) | Trim(x) | Lower(x) | Upper(x) | ByteLen(x) | CharCount(x)
            | StartsWith(x, _) | EndsWith(x, _) | Contains(x, _) | Matches(x, _, _) | InSet(x, _) => visit(*x),
            And(items) | Or(items) => items.iter().copied().for_each(visit),
            Cmp(_, a, b) | Arith(_, a, b) | EqNullable(a, b) | NeNullable(a, b)
            | Coalesce(a, b) | VectorDistance { lhs: a, rhs: b, .. } => { visit(*a); visit(*b); }
            CaseWhen { arms, else_expr } => {
                for &(cond, value) in arms { visit(cond); visit(value); }
                visit(*else_expr);
            }
            ConstBool(_) | Field(_) | Param(_) | GroupSlot { .. } => {}
        }
    }

    /// The single definition of parameter references, shared by interning and validation.
    pub fn visit_params(&self, mut visit: impl FnMut(ParamId)) {
        use ExprNode::*;
        match self {
            Param(p)
            | StartsWith(_, p)
            | EndsWith(_, p)
            | Contains(_, p)
            | Matches(_, p, _)
            | InSet(_, p) => visit(*p),
            ConstBool(_)
            | Field(_)
            | GroupSlot { .. }
            | Not(_)
            | IsNull(_)
            | IsNotNull(_)
            | Trim(_)
            | Lower(_)
            | Upper(_)
            | ByteLen(_)
            | CharCount(_)
            | And(_)
            | Or(_)
            | Cmp(_, _, _)
            | Arith(_, _, _)
            | EqNullable(_, _)
            | NeNullable(_, _)
            | Coalesce(_, _)
            | VectorDistance { .. }
            | CaseWhen { .. } => {}
        }
    }

    fn effects(&self, ty: ValueType, nodes: &[TypedNode]) -> Effects {
        let mut effects = Effects {
            checked: matches!(self, Self::Arith(..) | Self::VectorDistance { .. }),
            validates: matches!(ty.kind, ValueKind::F64 | ValueKind::Vector(_)),
            field_mask: match self {
                Self::Field(fid) if fid.0 < 64 => 1u64 << fid.0,
                _ => 0,
            },
        };
        self.visit_children(|id| {
            let child = nodes[id.0 as usize].effects;
            effects.checked |= child.checked;
            effects.validates |= child.validates;
            effects.field_mask |= child.field_mask;
        });
        effects
    }
}

/// A handle valid only inside one predicate builder. Invariance prevents
/// nested builds from borrowing each other's slots, even for identical types.
#[derive(Debug, Clone, Copy)]
pub struct ScopedId<'id, I>(I, PhantomData<fn(&'id ()) -> &'id ()>);

pub type PredicateExpr<'id> = ScopedId<'id, ExprId>;
pub type PredicateParam<'id> = ScopedId<'id, ParamId>;

/// Adapter entry point for constructing a predicate from dynamic input.
pub struct PredicateBuilder<'id>(&'id mut PlanArena);

impl<'id> PredicateBuilder<'id> {
    pub fn intern(&mut self, node: ExprNode<PredicateExpr<'id>, PredicateParam<'id>>) -> PredicateExpr<'id> {
        let node = node.map_ids(&mut (), |_, e| e.0, |_, p| p.0);
        ScopedId(self.0.intern(node), PhantomData)
    }

    /// Apply the same nullable equality and threshold rules as a typed comparison.
    pub fn compare_literal(&mut self, op: CmpOp, left: PredicateExpr<'id>, value: Scalar) -> PredicateExpr<'id> {
        ScopedId(self.0.compare_literal(op, left.0, value), PhantomData)
    }

    pub fn ieq(&mut self, text: PredicateExpr<'id>, value: &str) -> PredicateExpr<'id> {
        ScopedId(self.0.ieq(text.0, value), PhantomData)
    }

    pub fn icontains(&mut self, text: PredicateExpr<'id>, value: &str) -> PredicateExpr<'id> {
        ScopedId(self.0.icontains(text.0, value), PhantomData)
    }

    pub fn istarts_with(&mut self, text: PredicateExpr<'id>, value: &str) -> PredicateExpr<'id> {
        ScopedId(self.0.istarts_with(text.0, value), PhantomData)
    }

    pub fn iends_with(&mut self, text: PredicateExpr<'id>, value: &str) -> PredicateExpr<'id> {
        ScopedId(self.0.iends_with(text.0, value), PhantomData)
    }

    pub fn bind_param(&mut self, value: Scalar) -> PredicateExpr<'id> {
        ScopedId(self.0.bind_param(value), PhantomData)
    }

    pub fn alloc_param_id(&mut self, value: Scalar) -> PredicateParam<'id> {
        ScopedId(self.0.alloc_param_id(value), PhantomData)
    }

    pub fn ty(&self, id: PredicateExpr<'id>) -> ValueType { self.0.ty(id.0) }

    pub fn mk_and(&mut self, a: PredicateExpr<'id>, b: PredicateExpr<'id>) -> PredicateExpr<'id> {
        ScopedId(self.0.mk_and(a.0, b.0), PhantomData)
    }

    pub fn mk_or(&mut self, a: PredicateExpr<'id>, b: PredicateExpr<'id>) -> PredicateExpr<'id> {
        ScopedId(self.0.mk_or(a.0, b.0), PhantomData)
    }

    pub fn mk_negated(&mut self, id: PredicateExpr<'id>) -> PredicateExpr<'id> {
        ScopedId(self.0.mk_negated(id.0), PhantomData)
    }
}

#[derive(Clone, Default)]
pub struct PlanArena {
    // Dynamic arguments form a prefix. Equal initial values must never intern
    // two independent variables together or alias a captured constant.
    arguments: usize,
    // Only a destination receiving fully bound expressions may reorder them.
    bound: bool,
    pub(crate) nodes: Vec<TypedNode>,
    pub(crate) params: Vec<Scalar>,
    capture_error: Option<CaptureError>,
    dedup: HashMap<ExprNode, ExprId>,
    /// The entity's schema: the source of column types. `None` only for a placeholder arena.
    schema: Option<&'static Schema>,
    /// Allocated on the first field read. Subsequent references reuse its node without hashing.
    field_ids: Vec<Option<ExprId>>,
}

/// Checked operations must keep their evaluation order even over validated inputs.
pub fn expression_is_fallible(nodes: &[TypedNode], id: ExprId) -> bool {
    nodes[id.0 as usize].effects.checked
}

// A joined row shifts field numbers. A projection replaces fields with
// expressions. Both substitutions visit only fields reached by the import.
#[derive(Clone, Copy)]
pub(crate) enum FieldMap<'a> {
    Offset(u16),
    Projection(&'a [ExprId]),
}

impl PlanArena {
    pub(crate) fn predicate<E>(
        &mut self,
        build: impl for<'id> FnOnce(&mut PredicateBuilder<'id>) -> Result<PredicateExpr<'id>, E>,
    ) -> Result<ExprId, E> {
        build(&mut PredicateBuilder(self)).map(|id| id.0)
    }

    pub fn for_schema(schema: &'static Schema) -> Self {
        Self { schema: Some(schema), ..Self::default() }
    }

    /// Destination for execution, after all substitutions are known. Composition
    /// always uses `for_schema` and retains the caller's short-circuit order.
    pub fn for_execution(schema: &'static Schema) -> Self {
        Self { bound: true, ..Self::for_schema(schema) }
    }

    pub fn ty(&self, id: ExprId) -> ValueType {
        self.nodes[id.0 as usize].ty
    }

    pub(crate) fn accepts_field<T: ColumnType>(&self, field: FieldId) -> bool {
        self.schema.and_then(|s| s.columns.get(field.0 as usize))
            .is_some_and(|column| column.value_type().kind == T::COL.kind(T::VARIANTS))
    }

    pub(crate) fn resolve<T: ColumnType>(&mut self, id: ExprId) -> ExprId {
        match self.nodes.get(id.0 as usize) {
            Some(node) if node.ty.kind == T::COL.kind(T::VARIANTS)
                || (node.ty.kind == ValueKind::Null && T::NULLABLE) => id,
            _ => self.refuse(CaptureError::InvalidReference),
        }
    }

    /// Returns the first capture refusal in this arena, if any.
    pub fn capture_error(&self) -> Option<CaptureError> { self.capture_error }

    /// Records a capture failure. The returned placeholder keeps typed proxy operations able to
    /// finish the current Rust call. A refused arena is never evaluated as a plan.
    pub(crate) fn refuse(&mut self, error: CaptureError) -> ExprId {
        self.capture_error.get_or_insert(error);
        if self.nodes.is_empty() {
            self.intern(ExprNode::ConstBool(false));
        }
        ExprId(0)
    }

    fn type_of(&self, node: &ExprNode) -> Option<ValueType> {
        use ExprNode::*;
        use ValueKind as K;
        let scalar = |value: &Scalar| match value.kind() {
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
            ScalarKind::Decimal => ValueType::of(ValueKind::Decimal, false),
            ScalarKind::Vector(dim) => ValueType::of(ValueKind::Vector(dim), false),
            ScalarKind::Sym(variants) => ValueType::of(ValueKind::Enum(EnumMeta { variants }), false),
            ScalarKind::List => ValueType::of(ValueKind::List, false),
            ScalarKind::Invalid => ValueType::of(ValueKind::Null, false),
        };
        let merge = |a: ValueType, b: ValueType| {
            (a.kind == b.kind || a.kind == K::Null || b.kind == K::Null).then_some(ValueType {
                kind: if a.kind == K::Null { b.kind } else { a.kind },
                nullable: a.nullable || b.nullable,
            })
        };
        let text = |id| matches!(self.ty(id).kind, K::Str | K::Null);
        let boolean = |id| self.ty(id) == ValueType::BOOL;
        Some(match node {
            Field(f) => self.schema?.col(*f).value_type(),
            Param(p) => {
                let ty = scalar(self.param(*p));
                if ty.kind == K::List { return None; }
                ty
            }
            Arith(_, l, r) => {
                let ty = merge(self.ty(*l), self.ty(*r))?;
                if !matches!(ty.kind, K::I64 | K::U64 | K::F64 | K::Decimal | K::Null) {
                    return None;
                }
                ty
            }
            VectorDistance { lhs, rhs, .. } => {
                let ty = merge(self.ty(*lhs), self.ty(*rhs))?;
                if !matches!(ty.kind, K::Vector(_) | K::Null) {
                    return None;
                }
                ValueType::of(K::F64, ty.nullable)
            }
            Coalesce(l, r) => {
                let (l, r) = (self.ty(*l), self.ty(*r));
                ValueType { kind: merge(l, r)?.kind, nullable: l.nullable && r.nullable }
            }
            Trim(x) | Lower(x) | Upper(x) if text(*x) => ValueType::of(K::Str, self.ty(*x).nullable),
            ByteLen(x) | CharCount(x) if text(*x) => ValueType::of(K::U64, self.ty(*x).nullable),
            CaseWhen { arms, else_expr } => {
                let mut ty = self.ty(*else_expr);
                for &(condition, value) in arms {
                    if !boolean(condition) { return None; }
                    ty = merge(ty, self.ty(value))?;
                }
                ty
            }
            GroupSlot { ty, .. } => *ty,
            ConstBool(_) | IsNull(_) | IsNotNull(_) => ValueType::BOOL,
            Not(x) if boolean(*x) => ValueType::BOOL,
            And(xs) | Or(xs) if xs.iter().copied().all(boolean) => ValueType::BOOL,
            Cmp(_, a, b) | EqNullable(a, b) | NeNullable(a, b) => {
                merge(self.ty(*a), self.ty(*b))?;
                ValueType::BOOL
            }
            StartsWith(x, p) | EndsWith(x, p) | Contains(x, p) | Matches(x, p, _)
                if text(*x) && matches!(self.param(*p), Scalar::Str(_)) => ValueType::BOOL,
            InSet(x, p) => {
                let Scalar::List(values) = self.param(*p) else { return None; };
                let mut ty = self.ty(*x);
                for v in values {
                    ty = merge(ty, scalar(v))?;
                    if ty.kind == K::List { return None; }
                }
                ValueType::BOOL
            }
            _ => return None,
        })
    }

    fn existing_field(&self, field: FieldId) -> Option<ExprId> {
        self.field_ids.get(field.0 as usize).copied().flatten()
    }

    pub fn nodes(&self) -> &[TypedNode] { &self.nodes }
    pub fn params(&self) -> &[Scalar] { &self.params }

    /// Transfer ownership to a physical compiler after expression construction.
    pub fn into_parts(self) -> (Vec<TypedNode>, Vec<Scalar>) { (self.nodes, self.params) }

    /// Reserve an independent physical binding even if another slot has the same value.
    pub fn push_binding(&mut self, value: Scalar) -> Result<ParamId, CaptureError> {
        let index = u16::try_from(self.params.len()).map_err(|_| CaptureError::ArenaParameters)?;
        self.params.push(value);
        Ok(ParamId(index))
    }

    pub fn intern(&mut self, node: ExprNode) -> ExprId {
        use ExprNode::*;
        let mut valid = match &node {
            Field(f) => self.schema.is_some_and(|s| usize::from(f.0) < s.columns.len()),
            GroupSlot { .. } => false,
            _ => true,
        };
        node.visit_params(|p| valid &= usize::from(p.0) < self.params.len());
        node.visit_children(|child| valid &= usize::from(child.0) < self.nodes.len());
        if !valid { return self.refuse(CaptureError::InvalidReference); }
        self.intern_checked(node)
    }

    // Only the grouping stage can introduce an output slot.
    pub(crate) fn intern_checked(&mut self, node: ExprNode) -> ExprId {
        if let ExprNode::Field(f) = node {
            if let Some(id) = self.existing_field(f) { return id; }
        } else if let Some(&id) = self.dedup.get(&node) {
            return id;
        }
        if self.nodes.len() >= MAX_ARENA_NODES {
            return self.refuse(CaptureError::ArenaNodes);
        }
        let id = ExprId(self.nodes.len() as u16);
        let Some(ty) = self.type_of(&node) else {
            return self.refuse(CaptureError::InvalidOperands);
        };
        let mut effects = node.effects(ty, &self.nodes);
        if let ExprNode::Field(f) = node {
            effects.validates |= self.schema.expect("field schema").col(f).validates;
            // Column references are found through `field_ids`; they stay out of the hash map.
            if self.field_ids.is_empty() {
                self.field_ids.resize(self.schema.expect("field schema").columns.len(), None);
            }
            self.field_ids[f.0 as usize] = Some(id);
            self.nodes.push(TypedNode { ty, effects, op: node });
            return id;
        }
        self.nodes.push(TypedNode { ty, effects, op: node.clone() });
        self.dedup.insert(node, id);
        id
    }

    pub fn alloc_param_id(&mut self, val: Scalar) -> ParamId {
        if let Some(pos) = self.params[self.arguments..].iter().position(|p| *p == val) {
            ParamId((self.arguments + pos) as u16)
        } else {
            if self.params.len() >= MAX_ARENA_NODES {
                self.refuse(CaptureError::ArenaParameters);
                return ParamId(0);
            }
            let pid = ParamId(self.params.len() as u16);
            self.params.push(val);
            pid
        }
    }

    #[doc(hidden)]
    pub fn argument<C: crate::expression::Argument>(&mut self) -> crate::expression::Ex<C> {
        if self.arguments >= MAX_ARENA_NODES {
            return crate::expression::Ex::new(self.refuse(CaptureError::ArenaParameters));
        }
        let slot = ParamId(self.arguments as u16);
        self.params.push(C::placeholder());
        self.arguments += 1;
        crate::expression::Ex::new(self.intern(ExprNode::Param(slot)))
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

    #[inline]
    pub fn field_mask(&self, root: ExprId) -> u64 {
        self.nodes[root.0 as usize].effects.field_mask
    }

    /// Visits the field references in an expression, including membership keys.
    pub fn visit_fields(&self, id: ExprId, visit: &mut impl FnMut(FieldId)) {
        let node = self.node(id);
        if let ExprNode::Field(fid) = node { visit(*fid); }
        node.visit_children(|child| self.visit_fields(child, visit));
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
        let effects = self.nodes[id.0 as usize].effects;
        effects.checked || effects.validates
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
            .then_with(|| self.cmp_structural(a, self, b))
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
            ExprNode::GroupSlot { .. } => 19,
            ExprNode::Contains(..) => 20,
            ExprNode::Matches(..) => 21,
            ExprNode::EndsWith(..) => 22,
            ExprNode::Lower(_) => 23,
            ExprNode::Upper(_) => 24,
            ExprNode::VectorDistance { .. } => 25,
        }
    }

    fn cmp_list(&self, x: &[ExprId], other: &Self, y: &[ExprId]) -> Ordering {
        for (&i, &j) in x.iter().zip(y) {
            let o = self.cmp_structural(i, other, j);
            if o != Ordering::Equal {
                return o;
            }
        }
        x.len().cmp(&y.len())
    }

    /// Node and parameter IDs are local to a capture. Compare independent
    /// rules in place without importing either into the other's arena.
    pub(crate) fn cmp_structural(&self, a: ExprId, other: &Self, b: ExprId) -> Ordering {
        if a == b && std::ptr::eq(self, other) {
            return Ordering::Equal;
        }
        use ExprNode as N;
        let (na, nb) = (self.node(a), other.node(b));
        let by_variant = Self::variant_rank(na).cmp(&Self::variant_rank(nb));
        if by_variant != Ordering::Equal {
            return by_variant;
        }
        let compare = |x, y| self.cmp_structural(x, other, y);
        match (na, nb) {
            (N::ConstBool(x), N::ConstBool(y)) => x.cmp(y),
            (N::Field(x), N::Field(y)) => x.cmp(y),
            (N::Param(x), N::Param(y)) => match (usize::from(x.0) < self.arguments, usize::from(y.0) < other.arguments) {
                (true, true) => x.cmp(y),
                (false, false) => self.param(*x).cmp(other.param(*y)),
                (a, b) => b.cmp(&a),
            },
            (N::Not(x), N::Not(y))
            | (N::IsNull(x), N::IsNull(y))
            | (N::IsNotNull(x), N::IsNotNull(y))
            | (N::Trim(x), N::Trim(y))
            | (N::Lower(x), N::Lower(y))
            | (N::Upper(x), N::Upper(y))
            | (N::ByteLen(x), N::ByteLen(y))
            | (N::CharCount(x), N::CharCount(y)) => compare(*x, *y),
            (N::And(x), N::And(y)) | (N::Or(x), N::Or(y)) => self.cmp_list(x, other, y),
            (N::Cmp(o1, l1, r1), N::Cmp(o2, l2, r2)) => o1
                .cmp(o2)
                .then_with(|| compare(*l1, *l2))
                .then_with(|| compare(*r1, *r2)),
            (N::Arith(o1, l1, r1), N::Arith(o2, l2, r2)) => o1
                .cmp(o2)
                .then_with(|| compare(*l1, *l2))
                .then_with(|| compare(*r1, *r2)),
            (
                N::VectorDistance {
                    metric: m1,
                    lhs: l1,
                    rhs: r1,
                },
                N::VectorDistance {
                    metric: m2,
                    lhs: l2,
                    rhs: r2,
                },
            ) => m1
                .cmp(m2)
                .then_with(|| compare(*l1, *l2))
                .then_with(|| compare(*r1, *r2)),
            (N::EqNullable(l1, r1), N::EqNullable(l2, r2))
            | (N::NeNullable(l1, r1), N::NeNullable(l2, r2))
            | (N::Coalesce(l1, r1), N::Coalesce(l2, r2)) => {
                compare(*l1, *l2).then_with(|| compare(*r1, *r2))
            }
            (N::StartsWith(x, p), N::StartsWith(y, q))
            | (N::EndsWith(x, p), N::EndsWith(y, q))
            | (N::Contains(x, p), N::Contains(y, q)) => {
                compare(*x, *y).then_with(|| self.param(*p).cmp(other.param(*q)))
            }
            (N::Matches(x, p, a), N::Matches(y, q, b)) => a.cmp(b)
                .then_with(|| compare(*x, *y))
                .then_with(|| self.param(*p).cmp(other.param(*q))),
            (N::InSet(f, p), N::InSet(g, q)) => compare(*f, *g).then_with(|| self.param(*p).cmp(other.param(*q))),
            (N::CaseWhen { arms: a1, else_expr: e1 }, N::CaseWhen { arms: a2, else_expr: e2 }) => {
                for (&(c1, v1), &(c2, v2)) in a1.iter().zip(a2) {
                    let o = compare(c1, c2).then_with(|| compare(v1, v2));
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                a1.len().cmp(&a2.len()).then_with(|| compare(*e1, *e2))
            }
            (
                N::GroupSlot { generation: g1, slot: s1, .. },
                N::GroupSlot { generation: g2, slot: s2, .. },
            ) => (g1, s1).cmp(&(g2, s2)),
            _ => unreachable!("variant ranks were equal"),
        }
    }

    /// Sorts a conjunct/disjunct list into canonical order (unless a member is fallible) and dedups it.
    pub fn canonicalize_operands(&self, flat: &mut Vec<ExprId>) {
        if !flat.iter().any(|&e| self.can_error(e)) {
            flat.sort_by(|&x, &y| self.cmp_canonical(x, y));
        }
        flat.dedup();
    }

    pub fn mk_or(&mut self, a: ExprId, b: ExprId) -> ExprId {
        self.mk_connective(a, b, false)
    }

    pub fn mk_negated(&mut self, id: ExprId) -> ExprId {
        if self.ty(id) != ValueType::BOOL { return self.refuse(CaptureError::InvalidOperands); }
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
                let comp = op.complement_non_null();
                let mut result = self.intern(ExprNode::Cmp(comp, l, r));
                for operand in [r, l] {
                    if self.ty(operand).nullable {
                        let missing = self.intern(ExprNode::IsNull(operand));
                        result = self.mk_or(missing, result);
                    }
                }
                result
            }
            ExprNode::StartsWith(value, _) | ExprNode::EndsWith(value, _) | ExprNode::Contains(value, _)
            | ExprNode::Matches(value, _, _)
                if self.ty(value).nullable && !self.is_fallible(id) =>
            {
                let absent = self.intern(ExprNode::IsNull(value));
                let negated = self.intern(ExprNode::Not(id));
                self.mk_or(absent, negated)
            }
            _ => self.intern(ExprNode::Not(id)),
        }
    }

    pub fn mk_and(&mut self, a: ExprId, b: ExprId) -> ExprId {
        self.mk_connective(a, b, true)
    }

    fn mk_connective(&mut self, a: ExprId, b: ExprId, and: bool) -> ExprId {
        if self.ty(a) != ValueType::BOOL || self.ty(b) != ValueType::BOOL {
            return self.refuse(CaptureError::InvalidOperands);
        }
        let mut flat = Vec::new();
        for x in [a, b] {
            match self.node(x) {
                ExprNode::ConstBool(value) if *value == and => {}
                ExprNode::And(existing) if and => flat.extend_from_slice(existing),
                ExprNode::Or(existing) if !and => flat.extend_from_slice(existing),
                _ => flat.push(x),
            }
        }
        if let Some(index) = flat.iter().position(|&x| {
            matches!(self.node(x), ExprNode::ConstBool(value) if *value != and)
        }) {
            // A constant can short-circuit what follows it, but checked expressions before it
            // still run even when their result cannot affect the final Boolean value.
            if index == 0 || (self.bound && !flat[..index].iter().any(|&x| self.can_error(x))) {
                return flat[index];
            }
            flat.truncate(index + 1);
        }
        if flat.is_empty() {
            return self.intern(ExprNode::ConstBool(and));
        }
        if self.bound { self.canonicalize_operands(&mut flat); } else { flat.dedup(); }
        if flat.len() == 1 {
            flat[0]
        } else if and {
            self.intern(ExprNode::And(flat))
        } else {
            self.intern(ExprNode::Or(flat))
        }
    }

    pub fn import_expr(&mut self, other: &PlanArena, id: ExprId) -> ExprId {
        self.import_mapped(other, id, FieldMap::Offset(0))
    }

    pub(crate) fn import_mapped(&mut self, other: &PlanArena, id: ExprId, fields: FieldMap<'_>) -> ExprId {
        if let Some(error) = other.capture_error {
            return self.refuse(error);
        }
        self.import_mapped_shifted(other, id, fields, 0)
    }

    // Composition copies completed expressions even when a later stage failed.
    // The caller transfers the plan's refusal after importing that prefix.
    fn import_mapped_shifted(
        &mut self,
        other: &PlanArena,
        id: ExprId,
        fields: FieldMap<'_>,
        gen_offset: u16,
    ) -> ExprId {
        if let Some(error) = self.capture_error {
            return self.refuse(error);
        }
        let Some(src) = other.nodes.get(id.0 as usize) else {
            return self.refuse(CaptureError::InvalidReference);
        };
        let mut node = src.op.clone();
        match &mut node {
            ExprNode::Field(fid) => match fields {
                FieldMap::Projection([]) => {}
                FieldMap::Projection(ids) => {
                    return ids.get(fid.0 as usize).copied()
                        .unwrap_or_else(|| self.refuse(CaptureError::InvalidReference));
                }
                FieldMap::Offset(base) => {
                    let Some(index) = fid.0.checked_add(base) else {
                        return self.refuse(CaptureError::InvalidReference);
                    };
                    fid.0 = index;
                }
            },
            ExprNode::And(xs) | ExprNode::Or(xs)
                if self.bound && matches!(fields, FieldMap::Offset(0) | FieldMap::Projection([])) => {
                other.canonicalize_operands(xs);
            }
            ExprNode::GroupSlot { generation, .. } => {
                let Some(shifted) = generation.checked_add(gen_offset) else {
                    return self.refuse(CaptureError::InvalidReference);
                };
                *generation = shifted;
                return self.intern_checked(node);
            }
            _ => {}
        }
        let mapped = node.map_ids(
            self,
            |dest, child| dest.import_mapped_shifted(other, child, fields, gen_offset),
            |dest, pid| dest.alloc_param_id(other.param(pid).clone()),
        );
        self.intern(mapped)
    }
}


mod plan;
mod eval;
pub use plan::*;
pub use eval::*;

#[cfg(test)]
mod compact_capture {
    use super::plan::Snapshot;
    use super::{CmpOp, FieldId, KnownExpr, LogicalPlan};
    use crate::prelude::*;
    use crate::query::MeasureExpr;

    #[derive(Queryable)]
    struct Ticket {
        id: u64,
        open: bool,
        points: i64,
        #[linqr(val)]
        escalated: bool,
    }

    #[test]
    fn importing_a_rule_offsets_only_referenced_fields() {
        use super::{CaptureError, ExprNode, FieldMap, PlanArena};
        let rule = Ticket::rule(|t| t.open);
        let mut arena = PlanArena::for_schema(Ticket::schema());
        let id = rule.prepare().unwrap().import_predicate(&mut arena, 2);
        assert_eq!(arena.nodes.len(), 1);
        assert!(matches!(arena.node(id), ExprNode::Field(FieldId(3))));
        let mut refused = PlanArena::for_schema(Ticket::schema());
        refused.import_mapped(&arena, id, FieldMap::Offset(u16::MAX));
        assert_eq!(refused.capture_error(), Some(CaptureError::InvalidReference));
    }

    fn compact(plan: &LogicalPlan<Ticket>) -> KnownExpr {
        let Snapshot::Inline { filter: Some(expr), tree } = &plan.snapshot else {
            panic!("expected a single inline predicate");
        };
        assert!(tree.get().is_none());
        *expr
    }

    #[test]
    fn cursor_keys_contribute_to_column_demand_without_a_sort() {
        let mut plan = Ticket::plan();
        let key = plan.logical.field_expr(FieldId(2));
        let data = plan.logical.data_mut();
        data.cursor_keys.push(key);
        assert_eq!(plan.needed_fields(false), vec![FieldId(2)]);
    }

    #[test]
    fn both_inputs_share_the_inline_representation() {
        use CmpOp::*;
        use KnownExpr::*;
        let lo = 7i64;
        let max = u64::MAX;
        macro_rules! check {
            (|$t:ident| $body:expr, $expected:expr) => {{
                let plain = Ticket::rule(|$t| $body);
                let explicit = Ticket::rule(q!(|$t| $body));
                assert_eq!(compact(&plain), $expected);
                assert_eq!(compact(&explicit), $expected);
                assert_eq!(plain.describe(), explicit.describe());
                assert_eq!(plain.params_unredacted(), explicit.params_unredacted());
            }};
        }
        check!(|t| t.open, Field(FieldId(1)));
        check!(|t| t.escalated, Field(FieldId(3)));
        check!(|t| t.points > lo, Signed(FieldId(2), Ge, 8));
        check!(|t| t.points != lo, Signed(FieldId(2), Ne, lo));
        check!(|t| t.id <= max, Unsigned(FieldId(0), Le, max));
        assert_eq!(compact(&Ticket::rule(|t| lo < t.points)), Signed(FieldId(2), Ge, 8));
    }

    #[test]
    fn cardinality_keeps_inline_questions_compact() {
        let rows = vec![Ticket {
            id: 1,
            open: true,
            points: 1,
            escalated: false,
        }];
        let filter = Ticket::rule(|t| t.open);
        let question = filter.exists();
        assert!(!question.plan().is_filter_only());
        assert!(!question.plan().has_group());
        assert!(rows.ask(&question).unwrap());
        assert_eq!(compact(question.plan()), compact(&filter));
    }

    #[test]
    fn source_measures_leave_the_predicate_unexpanded() {
        let mut plan = Ticket::plan().query(|t| t.open);
        assert!(matches!(plan.measure(|t| t.points), MeasureExpr::SourceField(FieldId(2))));
        assert!(matches!(plan.measure(q!(|t| t.points)), MeasureExpr::SourceField(FieldId(2))));
        assert_eq!(compact(&plan), KnownExpr::Field(FieldId(1)));
        let composed = plan.query(|t| t.points > 7);
        assert!(composed.known_filter().is_none());
        assert_eq!(composed.stages().len(), 2);
    }
}

#[test]
fn empty_aggregate_refuses_a_non_numeric_total() {
    let op = AggregateOp::Sum { expr: ExprId(0), total: ValueKind::Str };
    assert!(matches!(op.empty_scalar(), Err(EvalError::InvalidValue(_))));
    assert_eq!(AggregateOp::Count.empty_scalar(), Ok(Scalar::U64(0)));
}
