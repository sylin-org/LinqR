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
    InvalidComposition,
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
            Self::InvalidComposition => f.write_str("disjunction needs a trailing filter and set operations require filter-only plans"),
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
    /// An exact base-10 fixed-point decimal (`|mantissa| <= 2^96 - 1`, `scale <= 28`).
    Decimal(crate::value::Decimal),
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

    pub fn empty_scalar(self) -> Scalar {
        match self {
            Self::Count => Scalar::U64(0),
            Self::Sum { total: ValueKind::I64, .. } => Scalar::I64(0),
            Self::Sum { total: ValueKind::U64, .. } => Scalar::U64(0),
            Self::Sum { total: ValueKind::F64, .. } => Scalar::F64(Real(0.0)),
            Self::Sum { total: ValueKind::Decimal, .. } => Scalar::Decimal(crate::value::Decimal::ZERO),
            Self::Sum { total, .. } => panic!("unsupported sum total kind: {total:?}"),
            Self::Min { .. } | Self::Max { .. } | Self::Avg { .. } => Scalar::Null,
        }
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
}

impl ExprNode {
    /// The single definition of operand edges, shared by binding and field discovery.
    pub fn visit_children(&self, mut visit: impl FnMut(ExprId)) {
        use ExprNode::*;
        match self {
            Not(x) | IsNull(x) | IsNotNull(x) | Trim(x) | Lower(x) | Upper(x) | ByteLen(x) | CharCount(x)
            | StartsWith(x, _) | EndsWith(x, _) | Contains(x, _) | Matches(x, _, _) | InSet(x, _) => visit(*x),
            And(items) | Or(items) => items.iter().copied().for_each(visit),
            Cmp(_, a, b) | Arith(_, a, b) | EqNullable(a, b) | NeNullable(a, b)
            | Coalesce(a, b) => { visit(*a); visit(*b); }
            CaseWhen { arms, else_expr } => {
                for &(cond, value) in arms { visit(cond); visit(value); }
                visit(*else_expr);
            }
            ConstBool(_) | Field(_) | Param(_) | GroupSlot { .. } => {}
        }
    }

    fn effects(&self, ty: ValueType, nodes: &[TypedNode]) -> Effects {
        let mut effects = Effects {
            checked: matches!(self, Self::Arith(..)),
            validates: ty.kind == ValueKind::F64,
        };
        self.visit_children(|id| {
            let child = nodes[id.0 as usize].effects;
            effects.checked |= child.checked;
            effects.validates |= child.validates;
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
            Param(p) | StartsWith(_, p) | EndsWith(_, p) | Contains(_, p)
            | Matches(_, p, _) | InSet(_, p) => usize::from(p.0) < self.params.len(),
            GroupSlot { .. } => false,
            _ => true,
        };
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
        self.params.push(C::default().to_scalar());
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

    pub fn field_mask(&self, root: ExprId) -> u64 {
        let mut m = 0u64;
        self.visit_fields(root, &mut |fid| {
            if fid.0 < 64 { m |= 1u64 << fid.0; }
        });
        m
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
            ExprNode::GroupSlot { .. } => 19,
            ExprNode::Contains(..) => 20,
            ExprNode::Matches(..) => 21,
            ExprNode::EndsWith(..) => 22,
            ExprNode::Lower(_) => 23,
            ExprNode::Upper(_) => 24,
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
            (N::Param(x), N::Param(y)) if usize::from(x.0.min(y.0)) < self.arguments => x.cmp(y),
            (N::Param(x), N::Param(y)) => self.param(*x).cmp(self.param(*y)),
            (N::Not(x), N::Not(y))
            | (N::IsNull(x), N::IsNull(y))
            | (N::IsNotNull(x), N::IsNotNull(y))
            | (N::Trim(x), N::Trim(y))
            | (N::Lower(x), N::Lower(y))
            | (N::Upper(x), N::Upper(y))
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
            (N::StartsWith(x, p), N::StartsWith(y, q))
            | (N::EndsWith(x, p), N::EndsWith(y, q))
            | (N::Contains(x, p), N::Contains(y, q)) => {
                self.cmp_structural(*x, *y).then_with(|| self.param(*p).cmp(self.param(*q)))
            }
            (N::Matches(x, p, a), N::Matches(y, q, b)) => a.cmp(b)
                .then_with(|| self.cmp_structural(*x, *y))
                .then_with(|| self.param(*p).cmp(self.param(*q))),
            (N::InSet(f, p), N::InSet(g, q)) => self.cmp_structural(*f, *g).then_with(|| self.param(*p).cmp(self.param(*q))),
            (N::CaseWhen { arms: a1, else_expr: e1 }, N::CaseWhen { arms: a2, else_expr: e2 }) => {
                for (&(c1, v1), &(c2, v2)) in a1.iter().zip(a2) {
                    let o = self.cmp_structural(c1, c2).then_with(|| self.cmp_structural(v1, v2));
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                a1.len().cmp(&a2.len()).then_with(|| self.cmp_structural(*e1, *e2))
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
        self.import_mapped(other, id, &[])
    }

    pub(crate) fn import_mapped(&mut self, other: &PlanArena, id: ExprId, fields: &[ExprId]) -> ExprId {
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
        fields: &[ExprId],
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
            ExprNode::Field(fid) if !fields.is_empty() => {
                return fields.get(fid.0 as usize).copied()
                    .unwrap_or_else(|| self.refuse(CaptureError::InvalidReference));
            }
            ExprNode::And(xs) | ExprNode::Or(xs) if self.bound && fields.is_empty() => {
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

// ============================================================================
// Ordered logical stages, `OrderState` and `Plan`
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SortSpec {
    pub expr: ExprId,
    pub dir: SortDir,
}

/// How a plan or diagnostic uses an input column. Access decisions belong to the binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ColumnUsage {
    Filter,
    Sort,
    Project,
    /// Value included in a resumable cursor, independent of row presentation.
    Cursor,
    Explain,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogicalStage {
    Filter(ExprId),
    Sort(Vec<SortSpec>),
    Skip(usize),
    Take(usize),
    Group(GroupSpec),
}

impl LogicalStage {
    /// Copy this stage and its operands together when lowering a completed plan.
    pub fn import_into(&self, dst: &mut PlanArena, src: &PlanArena) -> Self {
        self.remap(0, &mut |id| dst.import_expr(src, id))
    }

    fn remap(&self, offset: u16, map: &mut impl FnMut(ExprId) -> ExprId) -> Self {
        match self {
            Self::Filter(expr) => Self::Filter(map(*expr)),
            Self::Sort(keys) => Self::Sort(keys.iter().map(|key| SortSpec {
                expr: map(key.expr), dir: key.dir,
            }).collect()),
            Self::Skip(n) => Self::Skip(*n),
            Self::Take(n) => Self::Take(*n),
            Self::Group(spec) => Self::Group(spec.remap(offset, map)),
        }
    }

    /// A failing expression observes its input order through the first error.
    pub fn checked(&self, arena: &PlanArena) -> bool {
        match self {
            Self::Filter(id) => arena.can_error(*id),
            Self::Sort(keys) => keys.iter().any(|k| arena.can_error(k.expr)),
            Self::Group(group) => group.can_error(arena),
            Self::Skip(_) | Self::Take(_) => false,
        }
    }

    /// Prefix whose stable sorts are observable even when the terminal ignores order.
    /// Stage indices are retained across intervening operations such as joins.
    pub fn ordered_prefix<'a>(
        arena: &PlanArena,
        stages: impl Iterator<Item = (usize, &'a Self)>,
    ) -> usize {
        let mut through = 0;
        let mut pending_check = false;
        for (i, stage) in stages {
            // A sort after a checked filter is a real materialization boundary,
            // even when the terminal does not otherwise observe its order.
            if stage.checked(arena) || matches!(stage, Self::Skip(1..) | Self::Take(_))
                || (pending_check && matches!(stage, Self::Sort(_))) {
                through = i + 1;
            }
            match stage {
                Self::Filter(_) => pending_check |= stage.checked(arena),
                Self::Sort(_) | Self::Group(_) => pending_check = false,
                _ => {}
            }
        }
        through
    }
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

/// How a row's membership in a [`Filter`] changed between `before` and `after`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Transition {
    Unmatched,
    Entered,
    Modified,
    Exited,
}

/// Change-data-capture transition event classified by [`Filter::transition`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delta<R> {
    Entered(R),
    Modified { before: R, after: R },
    Exited(R),
}

/// A dynamically-typed row of [`Scalar`] values produced by [`Plan::select_fields`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ScalarRow(pub Vec<Scalar>);

impl ScalarRow {
    pub fn new(values: Vec<Scalar>) -> Self {
        Self(values)
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn as_slice(&self) -> &[Scalar] {
        &self.0
    }
    pub fn into_vec(self) -> Vec<Scalar> {
        self.0
    }
    pub fn get(&self, index: usize) -> Option<&Scalar> {
        self.0.get(index)
    }
}

impl std::ops::Index<usize> for ScalarRow {
    type Output = Scalar;
    fn index(&self, index: usize) -> &Self::Output {
        &self.0[index]
    }
}

impl IntoIterator for ScalarRow {
    type Item = Scalar;
    type IntoIter = std::vec::IntoIter<Scalar>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a ScalarRow {
    type Item = &'a Scalar;
    type IntoIter = std::slice::Iter<'a, Scalar>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl FromRow for ScalarRow {
    const WIDTH: usize = 0;
    fn try_from_row(it: &mut dyn Iterator<Item = Scalar>) -> Result<Self, DecodeError> {
        Ok(Self(it.collect()))
    }
}

/// A reusable specification, including the type and ownership of its output.
pub struct Plan<T: Queryable, Out = T, Mode = WholeRow> {
    pub(crate) logical: LogicalPlan<T>,
    output: PhantomData<fn() -> (Out, Mode)>,
}

impl<T: Queryable, O, M> Clone for Plan<T, O, M> {
    fn clone(&self) -> Self { Self::from_logical(self.logical.clone()) }
}
impl<T: Queryable, O, M> From<Plan<T, O, M>> for LogicalPlan<T> {
    fn from(plan: Plan<T, O, M>) -> Self { plan.logical }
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
impl<T: Queryable, O: Queryable, M> Plan<T, O, M> {
    /// Import the completed prefix under the current projection. Group slots
    /// and the stages that produce them move by the same generation offset.
    pub(crate) fn append_logical(mut self, other: &LogicalPlan<O>) -> LogicalPlan<T> {
        // The terminal belongs to the whole question even when the prefix
        // refused capture. Only completed expressions can cross that boundary.
        let mut reduction = other.reduction.clone();
        if self.capture_error().is_none() {
            let plan = self.logical.data_mut();
            let start = plan.stages.len();
            let gen_offset = plan
                .stages
                .iter()
                .filter_map(|s| match s {
                    LogicalStage::Group(spec) => Some(spec.generation + 1),
                    _ => None,
                })
                .max()
                .unwrap_or(0);
            let mut import =
                |id| plan.arena.import_mapped_shifted(other.arena(), id, &plan.projections, gen_offset);
            for stage in other.stages() {
                plan.stages.push(stage.remap(gen_offset, &mut import));
            }
            plan.cursor_keys.extend(other.cursor_keys().iter().copied().map(&mut import));
            if let Snapshot::Built(data) = &other.snapshot {
                plan.cursor_stage = plan.cursor_stage.or(data.cursor_stage.map(|index| start + index));
            }
            if let crate::question::Reduction::Measures(ops) = &mut reduction {
                ops.remap(&mut import);
            }
            if !other.projections().is_empty() {
                plan.projections = other.projections().iter().copied().map(import).collect();
                plan.projection_start = start + other.projection_start();
            }
            // Column checks must see the same completed stages as a directly bound plan.
            if let Some(error) = other.capture_error() {
                plan.arena.refuse(error);
            }
        } else if let crate::question::Reduction::Measures(ops) = &mut reduction {
            *ops = crate::question::Operations::build(|_| {});
        }
        self.logical.reduction = reduction;
        self.logical
    }
}
impl<T: Queryable, M: WholeRowMode> Plan<T, T, M> {
    /// Projects a runtime-selected list of leaf `FieldId`s into [`ScalarRow`] outputs.
    pub fn select_fields(
        mut self,
        fields: &[FieldId],
    ) -> Result<Plan<T, ScalarRow, Projected>, DecodeError> {
        if fields.is_empty() {
            return Err(DecodeError::new("select_fields requires at least one column"));
        }
        for &fid in fields {
            if usize::from(fid.0) >= T::LEAVES {
                return Err(DecodeError::new(format!(
                    "field index {} is out of range for {} ({} columns)",
                    fid.0,
                    T::NAME,
                    T::LEAVES
                )));
            }
        }
        if self.logical.capture_error().is_some() {
            return Ok(Plan::from_logical(self.logical));
        }
        let data = self.logical.data_mut();
        let projections = fields
            .iter()
            .map(|&fid| data.arena.intern(ExprNode::Field(fid)))
            .collect();
        data.projections = projections;
        data.projection_start = data.stages.len();
        Ok(Plan::from_logical(self.logical))
    }
}
impl<T: Queryable> Default for Plan<T> {
    fn default() -> Self { Self::new() }
}
impl<T: Queryable> Plan<T> {
    pub fn new() -> Self {
        Self::from_logical(LogicalPlan { reduction: crate::question::Reduction::Rows, snapshot: Snapshot::Inline { filter: None, tree: OnceLock::new() } })
    }
}
impl<T: Queryable> Default for Filter<T> {
    fn default() -> Self { Self::empty() }
}
impl<T: Queryable> Filter<T> {
    pub fn empty() -> Self {
        Self::from_logical(LogicalPlan { reduction: crate::question::Reduction::Rows, snapshot: Snapshot::Inline { filter: None, tree: OnceLock::new() } })
    }
    /// A refused predicate can have zero stages and must still fail on execution.
    pub(crate) fn is_identity(&self) -> bool {
        match &self.logical.snapshot {
            Snapshot::Inline { filter, .. } => filter.is_none(),
            Snapshot::Built(data) => data.stages.is_empty() && data.arena.capture_error().is_none(),
        }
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
    // Keep terminal demand outside the shared snapshot, so a saved predicate
    // can answer different questions without copying its arena.
    pub(crate) reduction: crate::question::Reduction,
}

enum Snapshot<T: Queryable> {
    Built(Arc<PlanData<T>>),
    Inline {
        filter: Option<KnownExpr>,
        // Build the tree when an inspector or another handle needs it.
        tree: OnceLock<Arc<PlanData<T>>>,
    },
}

pub(crate) struct PlanData<T: Queryable> {
    pub(crate) arena: PlanArena,
    pub(crate) stages: Vec<LogicalStage>,
    pub(crate) projections: Vec<ExprId>,
    // Key expressions consumed by bounded cursor windows, independent of the final output.
    pub(crate) cursor_keys: Vec<ExprId>,
    // The stage that resumes after a cursor's position. It compares the cursor keys and
    // nothing else, so it is a use of the cursor and not a filter the caller wrote.
    pub(crate) cursor_stage: Option<usize>,
    // A trailing disjunction may only extend a filter written since the last select.
    pub(crate) projection_start: usize,
    // Provider-only plans and one-shot predicates never allocate collection execution state.
    local: OnceLock<Box<crate::collections::prepared::Recipe<T>>>,
}

impl<T: Queryable> Clone for LogicalPlan<T> {
    fn clone(&self) -> Self {
        let snapshot = match &self.snapshot {
            Snapshot::Built(data) => Snapshot::Built(data.clone()),
            Snapshot::Inline { filter, tree } => {
                // Copy the compact expression without forcing arena construction.
                Snapshot::Inline {
                    filter: *filter,
                    tree: tree.clone(),
                }
            }
        };
        Self { snapshot, reduction: self.reduction.clone() }
    }
}

impl<T: Queryable> Clone for PlanData<T> {
    fn clone(&self) -> Self {
        Self {
            arena: self.arena.clone(),
            stages: self.stages.clone(),
            projections: self.projections.clone(),
            cursor_keys: self.cursor_keys.clone(),
            cursor_stage: self.cursor_stage,
            projection_start: self.projection_start,
            local: OnceLock::new(),
        }
    }
}

// `fmt::Debug` is redacted by construction: it never prints parameter values, which may hold PII.
impl<T: Queryable> fmt::Debug for LogicalPlan<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plan")
            .field("stages", &self.data().stages.len())
            .field("params", &format!("[REDACTED; {} bound]", self.data().arena.params.len()))
            .finish()
    }
}

/// Borrowed evidence that capture succeeded. Only a valid snapshot can bind a recipe.
pub struct PreparedPlan<'a, T: Queryable>(&'a LogicalPlan<T>);

impl<'a, T: Queryable> PreparedPlan<'a, T> {
    pub fn plan(&self) -> &'a LogicalPlan<T> { self.0 }

    /// A fresh destination for the fully composed expressions of this snapshot.
    /// Normalization happens during import, without copying an intermediate plan.
    pub fn execution_arena(&self) -> PlanArena {
        PlanArena::for_execution(self.0.schema())
    }

    /// Earlier sorts observed by windows or checked work in this plan.
    pub(crate) fn ordered_prefix(&self) -> usize {
        LogicalStage::ordered_prefix(self.0.arena(), self.0.stages().iter().enumerate())
    }

    pub(crate) fn recipe(&self) -> &'a crate::collections::prepared::Recipe<T> {
        self.0.data().local.get_or_init(|| Box::new(crate::collections::prepared::Recipe::bind(self)))
    }
}

impl From<CaptureError> for EvalError {
    fn from(error: CaptureError) -> Self { Self::Capture(error) }
}

impl<T: Queryable> LogicalPlan<T> {
    pub fn schema(&self) -> &'static Schema {
        T::schema()
    }

    /// The first capture refusal, if this query could not build its expressions.
    pub fn capture_error(&self) -> Option<CaptureError> {
        match &self.snapshot {
            Snapshot::Inline { .. } => None,
            Snapshot::Built(data) => data.arena.capture_error(),
        }
    }

    /// Check capture before touching the source, including for an empty input.
    pub fn prepare(&self) -> Result<PreparedPlan<'_, T>, CaptureError> {
        match self.capture_error() {
            Some(error) => Err(error),
            None => Ok(PreparedPlan(self)),
        }
    }

    /// For sources which only need to check capture before opening their input.
    pub fn validate(&self) -> Result<(), EvalError> {
        self.prepare().map(drop).map_err(EvalError::from)
    }

    /// The expression arena the stages and projections refer to.
    pub fn arena(&self) -> &PlanArena {
        &self.data().arena
    }

    /// Projected expressions; empty for a query that yields its entity.
    pub fn projections(&self) -> &[ExprId] {
        match &self.snapshot { Snapshot::Inline { .. } => &[], Snapshot::Built(data) => &data.projections }
    }

    /// Keys read by a cursor window even after its output has been reprojected.
    pub fn cursor_keys(&self) -> &[ExprId] {
        match &self.snapshot {
            Snapshot::Inline { .. } => &[],
            Snapshot::Built(data) => &data.cursor_keys,
        }
    }

    pub fn reduction(&self) -> &crate::question::Reduction { &self.reduction }

    pub fn measures(&self) -> &[AggregateOp] {
        match &self.reduction {
            crate::question::Reduction::Measures(ops) => ops.as_slice(),
            _ => &[],
        }
    }

    /// Attach the count requested by a terminal, preserving its input stages.
    pub fn counting(mut self, limit: Option<usize>) -> Self {
        self.reduction = crate::question::Reduction::Count(limit);
        self
    }

    pub fn count_limit(&self) -> Option<usize> {
        match self.reduction {
            crate::question::Reduction::Count(limit) => limit,
            _ => None,
        }
    }

    /// Lower a bounded count to the final ordered window for sequential sources.
    /// An engine with a native count bound can consume the reduction directly.
    pub fn into_count_input(mut self) -> Self {
        if let Some(n) = self.count_limit() {
            self.data_mut().stages.push(LogicalStage::Take(n));
        }
        self.reduction = crate::question::Reduction::Rows;
        self
    }

    /// Output expressions a reduction must still evaluate, in output order.
    /// The projection of an unconsumed row is never required.
    pub fn projection_checks(&self) -> impl Iterator<Item = ExprId> + '_ {
        self.projections().iter().copied().filter(|&id| self.checks_output(id))
    }

    fn checks_output(&self, id: ExprId) -> bool {
        self.count_limit() != Some(0) && self.arena().can_error(id)
    }

    /// A reduction consumes checked outputs before its operands. A row
    /// terminal consumes the whole projection.
    pub fn output_expressions(&self) -> impl Iterator<Item = ExprId> + '_ {
        use crate::question::Reduction;
        self.projections().iter().copied().filter(|&id| match self.reduction {
            Reduction::Rows => true,
            Reduction::Measures(_) | Reduction::Count(_) => self.checks_output(id),
        }).chain(self.measures().iter().filter_map(|op| op.expr()))
    }

    pub fn stages(&self) -> &[LogicalStage] {
        &self.data().stages
    }

    pub fn params_unredacted(&self) -> &[Scalar] {
        &self.data().arena.params
    }

    /// Walk source columns in the finished plan. A reference to a group output
    /// inherits its use at the point of reference, including a subsequent sort or filter.
    /// The stage that resumes after a bound cursor reads its keys as `Cursor`.
    pub fn visit_columns(&self, whole_row: bool, mut visit: impl FnMut(FieldId, ColumnUsage)) {
        let mut read = |expr, usage| self.visit_column_expr(expr, usage, &mut visit);
        let cursor_stage = match &self.snapshot {
            Snapshot::Inline { .. } => None,
            Snapshot::Built(data) => data.cursor_stage,
        };
        for (index, stage) in self.stages().iter().enumerate() {
            match stage {
                LogicalStage::Filter(expr) if cursor_stage == Some(index) => read(*expr, ColumnUsage::Cursor),
                LogicalStage::Filter(expr) => read(*expr, ColumnUsage::Filter),
                LogicalStage::Sort(keys) => {
                    for key in keys { read(key.expr, ColumnUsage::Sort); }
                }
                LogicalStage::Group(spec) => {
                    for &key in &spec.keys { read(key, ColumnUsage::Sort); }
                    for expr in spec.aggregates().filter_map(AggregateOp::expr) {
                        read(expr, ColumnUsage::Project);
                    }
                }
                LogicalStage::Skip(_) | LogicalStage::Take(_) => {}
            }
        }
        for &expr in self.cursor_keys() {
            read(expr, ColumnUsage::Cursor);
        }
        for expr in self.cursor_keys().iter().copied().chain(self.output_expressions()) {
            read(expr, ColumnUsage::Project);
        }
        if whole_row && matches!(self.reduction, crate::question::Reduction::Rows)
            && self.projections().is_empty() && !self.has_group()
        {
            for index in 0..T::LEAVES { visit(FieldId(index as u16), ColumnUsage::Project); }
        }
    }

    fn visit_column_expr(
        &self,
        expr: ExprId,
        usage: ColumnUsage,
        visit: &mut impl FnMut(FieldId, ColumnUsage),
    ) {
        match self.arena().node(expr) {
            ExprNode::Field(fid) => visit(*fid, usage),
            ExprNode::GroupSlot { generation, slot, .. } => {
                let Some(group) = self.stages().iter().rev().find_map(|stage| match stage {
                    LogicalStage::Group(g) if g.generation == *generation => Some(g),
                    _ => None,
                }) else { return };
                let operand = match group.slots.get(usize::from(*slot)) {
                    Some(GroupSlot::Key(k)) => group.keys.get(*k).copied(),
                    Some(GroupSlot::Aggregate(op)) => op.expr(),
                    None => None,
                };
                if let Some(id) = operand { self.visit_column_expr(id, usage, visit); }
            }
            node => node.visit_children(|id| self.visit_column_expr(id, usage, visit)),
        }
    }

    pub fn mentions(&self, fid: FieldId) -> bool {
        let mut found = false;
        self.visit_columns(false, |field, _| found |= field == fid);
        found
    }

    /// Whether this plan can be composed as a single whole-row predicate.
    pub fn is_filter_only(&self) -> bool {
        if !matches!(self.reduction, crate::question::Reduction::Rows) { return false; }
        match &self.snapshot {
            Snapshot::Inline { .. } => true,
            Snapshot::Built(data) => {
                data.projections.is_empty()
                    && data
                        .stages
                        .iter()
                        .all(|s| matches!(s, LogicalStage::Filter(_)))
            }
        }
    }

    pub(crate) fn has_window(&self) -> bool {
        self.stages().iter().any(|s| matches!(s, LogicalStage::Skip(_) | LogicalStage::Take(_)))
    }

    /// True if any stage in this plan performs a `group_by` fold.
    pub fn has_group(&self) -> bool {
        match &self.snapshot {
            Snapshot::Inline { .. } => false,
            Snapshot::Built(data) => data
                .stages
                .iter()
                .any(|s| matches!(s, LogicalStage::Group(_))),
        }
    }

    /// Leaf `FieldId`s of `T` actually needed to evaluate this plan.
    /// With `projects_whole_row` an unprojected row fetch also reads all source fields.
    /// Counts and measures read only the expressions they need.
    pub fn needed_fields(&self, projects_whole_row: bool) -> Vec<FieldId> {
        let mut fields = Vec::new();
        self.visit_columns(projects_whole_row, |field, _| fields.push(field));
        fields.sort_unstable_by_key(|field| field.0);
        fields.dedup();
        fields
    }

    pub(crate) fn from_known_filter(filter: KnownExpr) -> Self {
        Self { reduction: crate::question::Reduction::Rows, snapshot: Snapshot::Inline { filter: Some(filter), tree: OnceLock::new() } }
    }

    pub(crate) fn known_filter(&self) -> Option<KnownExpr> {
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
        if let Some(id) = self.arena().existing_field(field) { return id; }
        self.data_mut().arena.intern(ExprNode::Field(field))
    }

    pub(crate) fn projection_start(&self) -> usize {
        match &self.snapshot { Snapshot::Inline { .. } => 0, Snapshot::Built(data) => data.projection_start }
    }
}

/// Uniqueness domain governing when a composite sort key establishes a [`OrderState::TotalOrder`].
#[derive(Clone, Copy, Debug)]
pub enum UniqueDomain<'a> {
    Entity(Option<FieldId>),
    Group(&'a GroupSpec),
}

/// Drops sort keys that cannot change row order (duplicate expressions and keys following the
/// domain's unique key), while retaining fallible expressions so checked arithmetic errors are
/// never optimized away. Returns `(normalized_keys, establishes_unique_order)`.
pub fn normalize_sort_keys_with_uniqueness(
    arena: &PlanArena,
    keys: Vec<SortSpec>,
    domain: &UniqueDomain<'_>,
) -> (Vec<SortSpec>, bool) {
    let mut out: Vec<SortSpec> = Vec::with_capacity(keys.len());
    let mut total = matches!(domain, UniqueDomain::Group(spec) if spec.keys.is_empty());
    let mut covered_group_keys = match domain {
        UniqueDomain::Entity(_) => Vec::new(),
        UniqueDomain::Group(spec) => vec![false; spec.keys.len()],
    };
    for k in keys {
        let fallible = arena.is_fallible(k.expr);
        if (total || out.iter().any(|o| o.expr == k.expr)) && !fallible {
            continue;
        }
        match domain {
            UniqueDomain::Entity(unique_key) => {
                if matches!(arena.node(k.expr), ExprNode::Field(f) if Some(*f) == *unique_key) {
                    total = true;
                }
            }
            UniqueDomain::Group(spec) => {
                if let ExprNode::GroupSlot {
                    generation, slot, ..
                } = arena.node(k.expr)
                {
                    if *generation == spec.generation {
                        if let Some(GroupSlot::Key(idx)) = spec.slots.get(*slot as usize) {
                            covered_group_keys[*idx] = true;
                            if covered_group_keys.iter().all(|&c| c) {
                                total = true;
                            }
                        }
                    }
                }
            }
        }
        out.push(k);
    }
    (out, total)
}

/// Authoritative ordering summary of a [`LogicalPlan`] from an `initial` source order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectiveOrder {
    pub state: OrderState,
    /// Inherited composite sort keys in the plan's final row domain (`[primary, ..., tie_breaker]`).
    pub keys: Vec<SortSpec>,
    /// True iff `keys` alone uniquely identify every row in the final row domain.
    pub keys_unique: bool,
    /// True iff any non-zero `Skip` or `Take` ran while `state != OrderState::TotalOrder`.
    pub has_nondeterministic_window: bool,
}

impl<T: Queryable> LogicalPlan<T> {
    /// Computes the authoritative [`EffectiveOrder`] across all stages starting from `initial`.
    pub fn effective_order(&self, initial: OrderState) -> EffectiveOrder {
        let data = self.data();
        let arena = &data.arena;
        let mut state = initial;
        let mut domain = UniqueDomain::Entity(T::KEY);
        let mut keys: Vec<SortSpec> = Vec::new();
        let mut keys_unique = false;
        let mut has_nondeterministic_window = false;

        for st in &data.stages {
            match st {
                LogicalStage::Group(spec) => {
                    domain = UniqueDomain::Group(spec);
                    keys.clear();
                    keys_unique = spec.keys.is_empty();
                    state = if keys_unique
                        || (initial == OrderState::TotalOrder && state == OrderState::TotalOrder)
                    {
                        OrderState::TotalOrder
                    } else {
                        OrderState::UnorderedBag
                    };
                }
                LogicalStage::Sort(new_keys) if !new_keys.is_empty() => {
                    let mut merged = new_keys.clone();
                    merged.extend(keys);
                    let (norm, unique) =
                        normalize_sort_keys_with_uniqueness(arena, merged, &domain);
                    keys = norm;
                    keys_unique = unique;
                    state = if unique || state == OrderState::TotalOrder {
                        OrderState::TotalOrder
                    } else {
                        OrderState::PartialOrder
                    };
                }
                LogicalStage::Skip(n) | LogicalStage::Take(n) => {
                    if *n > 0 && state != OrderState::TotalOrder {
                        has_nondeterministic_window = true;
                    }
                }
                _ => {}
            }
        }

        EffectiveOrder {
            state,
            keys,
            keys_unique,
            has_nondeterministic_window,
        }
    }

    /// Computes semantic `OrderState` starting from `initial` (`UnorderedBag` for a source with no row order, `TotalOrder` for a slice).
    pub fn order_state(&self, initial: OrderState) -> OrderState {
        self.effective_order(initial).state
    }

    /// True if `Skip` or `Take` is applied while ordering is not `TotalOrder` (non-deterministic row selection).
    pub fn has_nondeterministic_window(&self, initial: OrderState) -> bool {
        self.effective_order(initial).has_nondeterministic_window
    }
}

impl<T: Queryable> PlanData<T> {
    fn new() -> Self {
        Self { arena: PlanArena::for_schema(T::schema()), stages: Vec::new(), projections: Vec::new(),
            cursor_keys: Vec::new(), cursor_stage: None, projection_start: 0, local: OnceLock::new() }
    }

    fn from_filter(filter: Option<KnownExpr>) -> Self {
        let mut data = Self::new();
        if let Some(filter) = filter {
            let id = filter.lower(&mut data.arena);
            data.stages.push(LogicalStage::Filter(id));
        }
        data
    }
}

// ============================================================================
// Expression evaluator and the reference meaning of a plan
// ============================================================================

pub fn eval_expr<R: Queryable>(nodes: &[TypedNode], params: &[Scalar], id: ExprId, row: &R) -> Result<Scalar, EvalError> {
    eval_fields(nodes, params, id, &|field| row.field_scalar(field))
}

pub fn eval_fields(nodes: &[TypedNode], params: &[Scalar], id: ExprId, row: &(impl Fn(FieldId) -> Scalar + ?Sized)) -> Result<Scalar, EvalError> {
    eval_row(nodes, params, id, row, &|_, _| unreachable!("group slot evaluated against base entity row"))
}

pub fn eval_group_row(
    nodes: &[TypedNode],
    params: &[Scalar],
    id: ExprId,
    generation: u16,
    slots: &[Scalar],
) -> Result<Scalar, EvalError> {
    eval_row(
        nodes,
        params,
        id,
        &|_| unreachable!("base entity field evaluated against post-group row"),
        &|g, s| {
            debug_assert_eq!(g, generation);
            slots[s as usize].clone()
        },
    )
}

pub(crate) fn eval_row(
    nodes: &[TypedNode],
    params: &[Scalar],
    id: ExprId,
    row: &(impl Fn(FieldId) -> Scalar + ?Sized),
    group_slot: &(impl Fn(u16, u16) -> Scalar + ?Sized),
) -> Result<Scalar, EvalError> {
    let rec = |child| eval_row(nodes, params, child, row, group_slot);
    // A comparison reads a parameter in place. Copying one for every row would cost the
    // parameter's whole length each time, whatever the row holds.
    let operand = |child: ExprId| -> Result<std::borrow::Cow<'_, Scalar>, EvalError> {
        match &nodes[child.0 as usize].op {
            ExprNode::Param(pid) => {
                let param = &params[pid.0 as usize];
                param.validate()?;
                Ok(std::borrow::Cow::Borrowed(param))
            }
            _ => rec(child).map(std::borrow::Cow::Owned),
        }
    };
    Ok(match &nodes[id.0 as usize].op {
        ExprNode::ConstBool(b) => Scalar::Bool(*b),
        ExprNode::Field(fid) => row(*fid).checked()?,
        ExprNode::GroupSlot { generation, slot, .. } => group_slot(*generation, *slot).checked()?,
        ExprNode::Param(pid) => params[pid.0 as usize].clone().checked()?,
        ExprNode::Not(x) => match rec(*x)? {
            Scalar::Bool(b) => Scalar::Bool(!b),
            _ => unreachable!(),
        },
        ExprNode::And(items) => {
            for &c in items {
                if rec(c)? == Scalar::Bool(false) {
                    return Ok(Scalar::Bool(false));
                }
            }
            Scalar::Bool(true)
        }
        ExprNode::Or(items) => {
            for &c in items {
                if rec(c)? == Scalar::Bool(true) {
                    return Ok(Scalar::Bool(true));
                }
            }
            Scalar::Bool(false)
        }
        ExprNode::Cmp(op, l, r) => {
            let lv = operand(*l)?;
            let rv = operand(*r)?;
            if *lv == Scalar::Null || *rv == Scalar::Null {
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
            let lv = rec(*l)?;
            let rv = rec(*r)?;
            match (lv, rv) {
                (Scalar::Null, _) | (_, Scalar::Null) => Scalar::Null,
                (Scalar::I64(a), Scalar::I64(b)) => Scalar::I64(op.checked(a, b)?),
                (Scalar::U64(a), Scalar::U64(b)) => Scalar::U64(op.checked_u64(a, b)?),
                (Scalar::F64(a), Scalar::F64(b)) => Scalar::F64(Real(op.checked_f64(a.0, b.0)?)),
                (Scalar::Decimal(a), Scalar::Decimal(b)) => {
                    Scalar::Decimal(op.checked_decimal(a, b)?)
                }
                _ => unreachable!(),
            }
        }
        ExprNode::IsNull(x) => Scalar::Bool(rec(*x)? == Scalar::Null),
        ExprNode::IsNotNull(x) => Scalar::Bool(rec(*x)? != Scalar::Null),
        ExprNode::EqNullable(l, r) => Scalar::Bool(operand(*l)? == operand(*r)?),
        ExprNode::NeNullable(l, r) => Scalar::Bool(operand(*l)? != operand(*r)?),
        ExprNode::Coalesce(l, r) => {
            let v = rec(*l)?;
            if v == Scalar::Null { rec(*r)? } else { v }
        }
        ExprNode::Trim(x) => match rec(*x)? {
            Scalar::Str(s) => Scalar::Str(s.trim().to_owned()),
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::Lower(x) => match rec(*x)? {
            Scalar::Str(s) => Scalar::Str(s.to_lowercase()),
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::Upper(x) => match rec(*x)? {
            Scalar::Str(s) => Scalar::Str(s.to_uppercase()),
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::ByteLen(x) => match rec(*x)? {
            Scalar::Str(s) => Scalar::U64(s.len() as u64),
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::CharCount(x) => match rec(*x)? {
            Scalar::Str(s) => Scalar::U64(s.chars().count() as u64),
            Scalar::Null => Scalar::Null,
            _ => unreachable!(),
        },
        ExprNode::StartsWith(t, pid) => {
            params[pid.0 as usize].validate()?;
            match (rec(*t)?, &params[pid.0 as usize]) {
                (Scalar::Str(s), Scalar::Str(prefix)) => Scalar::Bool(s.starts_with(prefix)),
                _ => Scalar::Bool(false),
            }
        }
        ExprNode::EndsWith(t, pid) => {
            params[pid.0 as usize].validate()?;
            match (rec(*t)?, &params[pid.0 as usize]) {
                (Scalar::Str(s), Scalar::Str(suffix)) => Scalar::Bool(s.ends_with(suffix.as_str())),
                _ => Scalar::Bool(false),
            }
        }
        ExprNode::Contains(t, pid) => {
            params[pid.0 as usize].validate()?;
            match (rec(*t)?, &params[pid.0 as usize]) {
                (Scalar::Str(s), Scalar::Str(needle)) => Scalar::Bool(s.contains(needle.as_str())),
                _ => Scalar::Bool(false),
            }
        }
        ExprNode::Matches(t, pid, separator) => {
            params[pid.0 as usize].validate()?;
            match (rec(*t)?, &params[pid.0 as usize]) {
                (Scalar::Str(s), Scalar::Str(pattern)) =>
                    Scalar::Bool(crate::pattern::matches(&s, pattern, *separator)),
                _ => Scalar::Bool(false),
            }
        }
        ExprNode::InSet(value, pid) => {
            let actual = rec(*value)?;
            let list = &params[pid.0 as usize];
            list.validate()?;
            let Scalar::List(items) = list else { unreachable!() };
            Scalar::Bool(items.contains(&actual))
        }
        ExprNode::CaseWhen { arms, else_expr } => {
            for &(c, v) in arms {
                if rec(c)? == Scalar::Bool(true) {
                    return rec(v);
                }
            }
            rec(*else_expr)?
        }
    })
}

/// The characters accepted by Rust's Unicode whitespace predicate. Native
/// implementations with configurable trim sets use this same alphabet.
pub const TRIM_WHITESPACE: &str = "\t\n\u{b}\u{c}\r \u{85}\u{a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}";

/// Integer inputs are summed before any conversion to floating point. For real
/// inputs keep a running mean in case even a finite mean has an infinite sum.
#[derive(Clone, Debug, Default)]
pub struct Mean {
    count: u64,
    // A selector has one numeric domain. Integer inputs never enter the real sum.
    integers: i128,
    sum: f64,
    running: f64,
}

impl Mean {
    pub(crate) fn push(&mut self, value: Scalar) -> Result<(), EvalError> {
        let add = match value {
            Scalar::Null => return Ok(()),
            Scalar::I64(n) => i128::from(n),
            Scalar::U64(n) => i128::from(n),
            Scalar::F64(Real(v)) => return self.push_real(v),
            Scalar::Decimal(d) => return self.push_real(d.to_f64_lossy()),
            other => panic!("expected numeric scalar, got {:?}", other.kind()),
        };
        self.integers = self.integers.checked_add(add).ok_or(EvalError::ArithmeticOverflow)?;
        self.count += 1;
        Ok(())
    }

    fn push_real(&mut self, v: f64) -> Result<(), EvalError> {
        if !v.is_finite() {
            return Err(EvalError::NonFiniteFloat);
        }
        self.count += 1;
        let n = self.count as f64;
        self.sum += v;
        self.running += v / n - self.running / n;
        Ok(())
    }

    pub(crate) fn finish(self) -> Option<f64> {
        (self.count != 0).then(|| {
            if self.sum.is_finite() {
                (self.integers as f64 + self.sum) / self.count as f64
            } else {
                self.running
            }
        })
    }
}

/// Shared reference accumulator for [`AggregateOp`] across collections, streams, and reference evaluators.
#[derive(Clone, Debug)]
pub enum AggregateAcc {
    Count(u64),
    SumI64(i128),
    SumU64(u128),
    SumF64(f64),
    SumDecimal(crate::value::Decimal),
    Min(Option<Scalar>),
    Max(Option<Scalar>),
    Avg(Mean),
}

impl AggregateAcc {
    /// Consume a single selected row in output order, then step the measures.
    #[doc(hidden)]
    pub fn step_row(
        accs: &mut [Self], ops: &[AggregateOp], checks: impl Iterator<Item = ExprId>,
        read: impl Fn(ExprId) -> Result<Scalar, EvalError>,
    ) -> Result<(), EvalError> {
        for id in checks { read(id)?; }
        for (acc, op) in accs.iter_mut().zip(ops) {
            acc.step_scalar(match op.expr() { Some(id) => read(id)?, None => Scalar::Null })?;
        }
        Ok(())
    }

    pub fn from_op(op: AggregateOp) -> Self {
        match op {
            AggregateOp::Count => Self::Count(0),
            AggregateOp::Sum { total: ValueKind::I64, .. } => Self::SumI64(0),
            AggregateOp::Sum { total: ValueKind::U64, .. } => Self::SumU64(0),
            AggregateOp::Sum { total: ValueKind::F64, .. } => Self::SumF64(0.0),
            AggregateOp::Sum { total: ValueKind::Decimal, .. } => {
                Self::SumDecimal(crate::value::Decimal::ZERO)
            }
            AggregateOp::Sum { total, .. } => panic!("unsupported sum total kind: {total:?}"),
            AggregateOp::Min { .. } => Self::Min(None),
            AggregateOp::Max { .. } => Self::Max(None),
            AggregateOp::Avg { .. } => Self::Avg(Mean::default()),
        }
    }

    #[inline]
    pub fn step_scalar(&mut self, value: Scalar) -> Result<(), EvalError> {
        if matches!(self, Self::Count(_)) {
            if let Self::Count(n) = self {
                *n += 1;
            }
            return Ok(());
        }
        value.validate()?;
        if value == Scalar::Null {
            return Ok(());
        }
        match self {
            Self::Count(_) => unreachable!(),
            Self::SumI64(acc) => {
                let addend = match value {
                    Scalar::I64(v) => i128::from(v),
                    Scalar::U64(v) => i128::from(v),
                    other => panic!("expected integer scalar, got {:?}", other.kind()),
                };
                *acc = acc.checked_add(addend).ok_or(EvalError::ArithmeticOverflow)?;
            }
            Self::SumU64(acc) => {
                let addend = match value {
                    Scalar::U64(v) => u128::from(v),
                    Scalar::I64(v) => u128::try_from(v).map_err(|_| EvalError::ArithmeticOverflow)?,
                    other => panic!("expected unsigned integer scalar, got {:?}", other.kind()),
                };
                *acc = acc.checked_add(addend).ok_or(EvalError::ArithmeticOverflow)?;
            }
            Self::SumF64(acc) => {
                let Scalar::F64(v) = value else {
                    panic!("expected float scalar, got {:?}", value.kind());
                };
                let next = *acc + v.0;
                if !next.is_finite() {
                    return Err(EvalError::ArithmeticOverflow);
                }
                *acc = next;
            }
            Self::SumDecimal(acc) => {
                let Scalar::Decimal(v) = value else {
                    panic!("expected decimal scalar, got {:?}", value.kind());
                };
                *acc = acc.checked_add(v).ok_or(EvalError::ArithmeticOverflow)?;
            }
            Self::Min(best) => {
                if best.as_ref().is_none_or(|b| value < *b) {
                    *best = Some(value);
                }
            }
            Self::Max(best) => {
                if best.as_ref().is_none_or(|b| value > *b) {
                    *best = Some(value);
                }
            }
            Self::Avg(mean) => mean.push(value)?,
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Scalar, EvalError> {
        Ok(match self {
            Self::Count(n) => Scalar::U64(n),
            Self::SumI64(n) => {
                Scalar::I64(i64::try_from(n).map_err(|_| EvalError::ArithmeticOverflow)?)
            }
            Self::SumU64(n) => {
                Scalar::U64(u64::try_from(n).map_err(|_| EvalError::ArithmeticOverflow)?)
            }
            Self::SumF64(v) => Scalar::F64(Real(v)),
            Self::SumDecimal(d) => Scalar::Decimal(d),
            Self::Min(best) | Self::Max(best) => best.unwrap_or(Scalar::Null),
            Self::Avg(mean) => mean.finish().map_or(Scalar::Null, |v| Scalar::F64(Real(v))),
        })
    }
}

/// Encounter-order partitioner and accumulator for [`GroupSpec`].
pub struct GroupFold<'a> {
    nodes: &'a [TypedNode],
    params: &'a [Scalar],
    spec: &'a GroupSpec,
    agg_ops: Vec<AggregateOp>,
    index: HashMap<Vec<Scalar>, usize>,
    groups: Vec<(Vec<Scalar>, Vec<AggregateAcc>)>,
}

impl<'a> GroupFold<'a> {
    pub fn new(nodes: &'a [TypedNode], params: &'a [Scalar], spec: &'a GroupSpec) -> Self {
        let agg_ops = spec.aggregates().collect();
        Self {
            nodes,
            params,
            spec,
            agg_ops,
            index: HashMap::new(),
            groups: Vec::new(),
        }
    }

    pub fn observe_entity<R: Queryable>(&mut self, row: &R) -> Result<(), EvalError> {
        self.observe_with(
            &|fid| row.field_scalar(fid),
            &|_, _| unreachable!("group slot evaluated against base entity"),
        )
    }

    pub fn observe_field_row(&mut self, row: &[Scalar]) -> Result<(), EvalError> {
        self.observe_with(
            &|fid| row[fid.0 as usize].clone(),
            &|_, _| unreachable!("group slot evaluated against base field row"),
        )
    }

    pub fn observe_group_row(&mut self, generation: u16, row: &[Scalar]) -> Result<(), EvalError> {
        self.observe_with(
            &|_| unreachable!("base field evaluated against grouped row"),
            &|g, s| {
                debug_assert_eq!(g, generation);
                row[s as usize].clone()
            },
        )
    }

    fn observe_with(
        &mut self,
        field: &(impl Fn(FieldId) -> Scalar + ?Sized),
        group_slot: &(impl Fn(u16, u16) -> Scalar + ?Sized),
    ) -> Result<(), EvalError> {
        let mut key = Vec::with_capacity(self.spec.keys.len());
        for &k_id in &self.spec.keys {
            key.push(eval_row(self.nodes, self.params, k_id, field, group_slot)?);
        }
        let at = match self.index.get(&key) {
            Some(&at) => at,
            None => {
                let accs = self.agg_ops.iter().copied().map(AggregateAcc::from_op).collect();
                let idx = self.groups.len();
                self.index.insert(key.clone(), idx);
                self.groups.push((key, accs));
                idx
            }
        };
        let accs = &mut self.groups[at].1;
        for (acc, &op) in accs.iter_mut().zip(&self.agg_ops) {
            match op.expr() {
                None => acc.step_scalar(Scalar::Null)?,
                Some(expr) => {
                    let val = eval_row(self.nodes, self.params, expr, field, group_slot)?;
                    acc.step_scalar(val)?;
                }
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Vec<Vec<Scalar>>, EvalError> {
        let slots = &self.spec.slots;
        self.groups
            .into_iter()
            .map(|(key, accs)| {
                let mut acc_iter = accs.into_iter();
                let mut out = Vec::with_capacity(slots.len());
                for slot in slots {
                    match slot {
                        GroupSlot::Key(idx) => out.push(key[*idx].clone()),
                        GroupSlot::Aggregate(_) => {
                            out.push(acc_iter.next().expect("matching aggregate slot").finish()?);
                        }
                    }
                }
                Ok(out)
            })
            .collect()
    }
}

pub fn sort_field_rows_by_keys(
    rows: &mut Vec<Vec<Scalar>>,
    nodes: &[TypedNode],
    params: &[Scalar],
    keys: &[SortSpec],
) -> Result<(), EvalError> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut keyed: Vec<(Vec<Scalar>, Vec<Scalar>)> = Vec::with_capacity(rows.len());
    for r in rows.drain(..) {
        let mut vals = Vec::with_capacity(keys.len());
        for k in keys {
            vals.push(eval_fields(nodes, params, k.expr, &|fid| r[fid.0 as usize].clone())?);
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

pub fn sort_scalar_rows_by_keys(
    rows: &mut Vec<Vec<Scalar>>,
    nodes: &[TypedNode],
    params: &[Scalar],
    generation: u16,
    keys: &[SortSpec],
) -> Result<(), EvalError> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut keyed: Vec<(Vec<Scalar>, Vec<Scalar>)> = Vec::with_capacity(rows.len());
    for r in rows.drain(..) {
        let mut vals = Vec::with_capacity(keys.len());
        for k in keys {
            vals.push(eval_group_row(nodes, params, k.expr, generation, &r)?);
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

/// Evaluates post-group stages (`Filter`, `Sort`, `Skip`, `Take`, or chained `Group`) and optional
/// final `projections` over grouped scalar tuples. Returns `(active_generation, rows)`.
pub fn eval_post_group_stages(
    nodes: &[TypedNode],
    params: &[Scalar],
    stages: &[LogicalStage],
    mut generation: u16,
    mut rows: Vec<Vec<Scalar>>,
    limit: usize,
) -> Result<(u16, Vec<Vec<Scalar>>), EvalError> {
    let mut selection = crate::collections::prepared::RowSelection::default();
    let check = |generation| move |id: &ExprId, row: &Vec<Scalar>| {
        eval_group_row(nodes, params, *id, generation, row).map(|v| v == Scalar::Bool(true))
    };
    for stage in stages {
        match stage {
            LogicalStage::Filter(id) => selection.filter(*id),
            LogicalStage::Skip(n) => selection.skip(*n),
            LogicalStage::Take(n) => selection.take(*n),
            LogicalStage::Sort(keys) => {
                rows = std::mem::take(&mut selection).apply(rows, check(generation))?;
                sort_scalar_rows_by_keys(&mut rows, nodes, params, generation, keys)?;
            }
            LogicalStage::Group(spec) => {
                let mut fold = GroupFold::new(nodes, params, spec);
                for row in std::mem::take(&mut selection).apply(rows, check(generation))? {
                    fold.observe_group_row(generation, &row)?;
                }
                rows = fold.finish()?;
                generation = spec.generation;
            }
        }
    }
    if limit != usize::MAX { selection.take(limit); }
    Ok((generation, selection.apply(rows, check(generation))?))
}

pub fn project_group_rows(
    nodes: &[TypedNode],
    params: &[Scalar],
    generation: u16,
    rows: Vec<Vec<Scalar>>,
    projections: &[ExprId],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    if projections.is_empty() {
        return Ok(rows);
    }
    let is_identity = rows.first().is_none_or(|r| r.len() == projections.len())
        && projections.iter().enumerate().all(|(i, &id)| {
            matches!(
                nodes[id.0 as usize].op,
                ExprNode::GroupSlot { generation: g, slot: s, .. }
                    if g == generation && usize::from(s) == i
            )
        });
    if is_identity {
        return Ok(rows);
    }
    rows.into_iter()
        .map(|r| {
            projections
                .iter()
                .map(|&p| eval_group_row(nodes, params, p, generation, &r))
                .collect()
        })
        .collect()
}

fn cmp_non_null(a: &Scalar, b: &Scalar) -> Option<Ordering> {
    match (a, b) {
        (Scalar::I64(x), Scalar::I64(y)) => x.partial_cmp(y),
        (Scalar::U64(x), Scalar::U64(y)) => x.partial_cmp(y),
        (Scalar::Str(x), Scalar::Str(y)) => x.partial_cmp(y),
        (Scalar::Bool(x), Scalar::Bool(y)) => x.partial_cmp(y),
        (Scalar::Sym(x), Scalar::Sym(y)) => x.ord.partial_cmp(&y.ord),
        (Scalar::Bytes(x), Scalar::Bytes(y)) => x.partial_cmp(y),
        (Scalar::F64(x), Scalar::F64(y)) => x.partial_cmp(y),
        (Scalar::Timestamp(x), Scalar::Timestamp(y)) => x.partial_cmp(y),
        (Scalar::Date(x), Scalar::Date(y)) => x.partial_cmp(y),
        (Scalar::Uuid(x), Scalar::Uuid(y)) => x.partial_cmp(y),
        (Scalar::Decimal(x), Scalar::Decimal(y)) => x.partial_cmp(y),
        _ => None,
    }
}

fn cmp_for_sort(a: &Scalar, b: &Scalar) -> Ordering {
    match (a, b) {
        (Scalar::Null, Scalar::Null) => Ordering::Equal,
        (Scalar::Null, _) => Ordering::Less,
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

/// The reference meaning of a whole-row plan: each `LogicalStage` applied in sequence, with no fusion.
/// Clones every surviving row; see `eval_unfused_items` for the form that does not.
pub fn eval_unfused_rows<T: Queryable>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    dataset: &[T],
) -> Result<Vec<T>, EvalError> {
    let kept = eval_unfused_items(mandatory_scope, plan, dataset.iter().collect::<Vec<&T>>())?;
    Ok(kept.into_iter().map(T::duplicate).collect())
}

/// The reference meaning of any `LogicalPlan` (including `Group` stages and projections),
/// returning one `Vec<Scalar>` per output row.
pub fn eval_unfused_projected<T: Queryable>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    dataset: &[T],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    let arena = plan.arena();
    if let Some(group_pos) = plan
        .stages()
        .iter()
        .position(|s| matches!(s, LogicalStage::Group(_)))
    {
        let mut prefix = Plan::<T>::new();
        {
            let p = prefix.logical.data_mut();
            p.arena = arena.clone();
            p.stages = plan.stages()[..group_pos].to_vec();
        }
        let items = eval_unfused_items(mandatory_scope, &prefix, dataset.iter().collect::<Vec<&T>>())?;
        let LogicalStage::Group(spec) = &plan.stages()[group_pos] else {
            unreachable!()
        };
        let mut fold = GroupFold::new(&arena.nodes, &arena.params, spec);
        for item in items {
            fold.observe_entity(item)?;
        }
        let (generation, grouped) = eval_post_group_stages(
            &arena.nodes,
            &arena.params,
            &plan.stages()[group_pos + 1..],
            spec.generation,
            fold.finish()?,
            usize::MAX,
        )?;
        project_group_rows(&arena.nodes, &arena.params, generation, grouped, plan.projections())
    } else {
        let mut rows = Vec::new();
        visit_unfused_items(mandatory_scope, plan, dataset.iter().collect::<Vec<&T>>(), |row| {
            let values = if plan.projections().is_empty() {
                row.leaf_scalars().into_iter().map(Scalar::checked).collect::<Result<_, _>>()?
            } else {
                plan.projections().iter()
                    .map(|&p| eval_expr(&arena.nodes, &arena.params, p, row))
                    .collect::<Result<_, _>>()?
            };
            rows.push(values);
            Ok(())
        })?;
        Ok(rows)
    }
}

/// The reference meaning of the global measures on `plan` (including after a `Group` stage).
pub fn eval_unfused_aggregate<T: Queryable>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    dataset: &[T],
) -> Result<Vec<Scalar>, EvalError> {
    let arena = plan.arena();
    let ops = plan.measures();
    let mut accs: Vec<AggregateAcc> = ops.iter().copied().map(AggregateAcc::from_op).collect();
    if let Some(group_pos) = plan
        .stages()
        .iter()
        .position(|s| matches!(s, LogicalStage::Group(_)))
    {
        let mut prefix = Plan::<T>::new();
        {
            let p = prefix.logical.data_mut();
            p.arena = arena.clone();
            p.stages = plan.stages()[..group_pos].to_vec();
        }
        let items = eval_unfused_items(mandatory_scope, &prefix, dataset.iter().collect::<Vec<&T>>())?;
        let LogicalStage::Group(spec) = &plan.stages()[group_pos] else {
            unreachable!()
        };
        let mut fold = GroupFold::new(&arena.nodes, &arena.params, spec);
        for item in items {
            fold.observe_entity(item)?;
        }
        let (generation, grouped) = eval_post_group_stages(
            &arena.nodes,
            &arena.params,
            &plan.stages()[group_pos + 1..],
            spec.generation,
            fold.finish()?,
            usize::MAX,
        )?;
        for row in &grouped {
            AggregateAcc::step_row(&mut accs, ops, plan.projection_checks(), |id| {
                eval_group_row(&arena.nodes, &arena.params, id, generation, row)
            })?;
        }
    } else {
        visit_unfused_items(mandatory_scope, plan, dataset.iter().collect::<Vec<&T>>(), |row| {
            AggregateAcc::step_row(&mut accs, ops, plan.projection_checks(), |id| {
                eval_expr(&arena.nodes, &arena.params, id, row)
            })
        })?;
    }
    accs.into_iter().map(AggregateAcc::finish).collect()
}

/// `eval_unfused_rows` over items that are, or borrow, the entity: `&T` for a borrowed collection,
/// `T` for an owned one. Items are filtered, reordered and windowed by move; none is cloned.
pub fn eval_unfused_items<T: Queryable, I: std::borrow::Borrow<T>>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    items: Vec<I>,
) -> Result<Vec<I>, EvalError> {
    let mut out = Vec::new();
    visit_unfused_items(mandatory_scope, plan, items, |row| { out.push(row); Ok(()) })?;
    Ok(out)
}

/// Reference evaluation with a fallible consumer. Only a sort buffers a
/// segment. A consumer failure ends the run before the next row is examined.
#[doc(hidden)]
pub fn visit_unfused_items<T: Queryable, I: std::borrow::Borrow<T>>(
    mandatory_scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    items: Vec<I>,
    mut visit: impl FnMut(I) -> Result<(), EvalError>,
) -> Result<(), EvalError> {
    plan.validate()?;
    if let Some(scope) = mandatory_scope { scope.validate()?; }
    let mut rows = items;
    // Reference interpreter. Pull through the written stages one row at a time.
    // A sort ends a segment and consumes all rows offered by its predecessor.
    let mut stages = plan.stages();
    let mut scope = mandatory_scope;
    loop {
        let end = stages.iter().position(|s| matches!(s, LogicalStage::Sort(_))).unwrap_or(stages.len());
        let mut segment = stages[..end].to_vec();
        let mut kept = Vec::new();
        'input: for row in rows {
            if segment.iter().any(|s| matches!(s, LogicalStage::Take(0))) { break; }
            if let Some(scope) = scope {
                for stage in scope.stages() {
                    if let LogicalStage::Filter(id) = stage {
                        if eval_expr(&scope.arena().nodes, &scope.arena().params, *id, row.borrow())? != Scalar::Bool(true) {
                            continue 'input;
                        }
                    }
                }
            }
            for stage in &mut segment {
                match stage {
                    LogicalStage::Filter(id) => {
                        if eval_expr(&plan.arena().nodes, &plan.arena().params, *id, row.borrow())? != Scalar::Bool(true) {
                            continue 'input;
                        }
                    }
                    LogicalStage::Skip(n) if *n > 0 => { *n -= 1; continue 'input; }
                    LogicalStage::Skip(_) => {}
                    LogicalStage::Take(n) => *n -= 1,
                    _ => unreachable!("expected ungrouped row stages"),
                }
            }
            if end == stages.len() { visit(row)?; } else { kept.push(row); }
        }
        rows = kept;
        let Some(LogicalStage::Sort(keys)) = stages.get(end) else { break; };
        sort_rows_by_keys(&mut rows, &plan.arena().nodes, &plan.arena().params, keys)?;
        stages = &stages[end + 1..];
        scope = None;
    }
    Ok(())
}

#[cfg(test)]
mod compact_capture {
    use super::{CmpOp, FieldId, KnownExpr, LogicalPlan, Snapshot};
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
                let plain = Ticket::filter(|$t| $body);
                let explicit = Ticket::filter(q!(|$t| $body));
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
        assert_eq!(compact(&Ticket::filter(|t| lo < t.points)), Signed(FieldId(2), Ge, 8));
    }

    #[test]
    fn cardinality_keeps_inline_questions_compact() {
        let rows = vec![Ticket {
            id: 1,
            open: true,
            points: 1,
            escalated: false,
        }];
        let filter = Ticket::filter(|t| t.open);
        let query = rows.apply(&filter).exists();
        assert!(!query.question().plan().is_filter_only());
        assert!(!query.question().plan().has_group());
        let question = query.question().clone();
        assert!(rows.ask(&question).run().unwrap());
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
