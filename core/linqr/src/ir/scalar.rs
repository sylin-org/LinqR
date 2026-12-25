use super::*;

/// Maximum number of interned expression nodes or parameter slots allowed in one [`PlanArena`].
pub const MAX_ARENA_NODES: usize = 1_024;
/// Maximum number of branch decisions recorded during a single closure capture probe.
pub const MAX_DECISIONS_PER_PROBE: usize = 64;
/// Maximum total branch decisions explored across all probes of one closure capture.
pub const MAX_TOTAL_DECISIONS: usize = 2_048;

/// Why LinqR could not safely finish capturing an expression.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureError {
    /// Expression graph exceeded [`MAX_ARENA_NODES`] interned nodes.
    ArenaNodes,
    /// Expression graph exceeded [`MAX_ARENA_NODES`] bound parameters.
    ArenaParameters,
    /// A single closure probe exceeded [`MAX_DECISIONS_PER_PROBE`] branch decisions.
    DecisionsPerProbe,
    /// Total branch decisions across probes exceeded [`MAX_TOTAL_DECISIONS`].
    TotalDecisions,
    /// The closure made inconsistent branch decisions when replayed.
    ReplayDrift,
    /// An expression or proxy from a different query capture was mixed into this builder.
    ForeignCapture,
    /// A node referenced a field, expression, parameter, or group slot that does not exist.
    InvalidReference,
    /// Operator operands had incompatible static [`ValueType`]s.
    InvalidOperands,
    /// Decision-diagram reduction exceeded its internal budget.
    DecisionDiagram,
    /// A sort direction depended on a row value rather than being constant.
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

/// Runtime or capture error produced while evaluating a logical plan.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvalError {
    /// Expression capture failed before evaluation could begin.
    Capture(CaptureError),
    /// Checked division by zero.
    DivisionByZero,
    /// The quotient requires more fractional digits than an exact decimal can hold.
    InexactDivision,
    /// Checked integer, decimal, or floating-point arithmetic overflowed.
    ArithmeticOverflow,
    /// A join form or condition is not supported by the evaluator.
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
            EvalError::InexactDivision => {
                f.write_str("decimal division has no exact result at scale 28 or less")
            }
            EvalError::ArithmeticOverflow => f.write_str("arithmetic overflowed"),
            EvalError::UnsupportedJoin(reason) => f.write_str(reason),
            EvalError::NonFiniteFloat => {
                f.write_str("a float that is NaN or infinite is not a value")
            }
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

/// Index of an interned [`TypedNode`] inside a [`PlanArena`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExprId(pub u16);

/// Zero-based index of a flattened leaf column inside a [`Schema`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FieldId(pub u16);

/// Index of a bound parameter [`Scalar`] inside a [`PlanArena`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParamId(pub u16);

/// Sort ordering direction for a [`SortSpec`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SortDir {
    /// Ascending order (smallest values first; nulls first).
    Asc,
    /// Descending order (largest values first; nulls last).
    Desc,
}

/// Value-free discriminant tag for a [`Scalar`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScalarKind {
    /// Null (`Scalar::Null`).
    Null,
    /// Boolean (`Scalar::Bool`).
    Bool,
    /// Signed 64-bit integer (`Scalar::I64`).
    I64,
    /// Unsigned 64-bit integer (`Scalar::U64`).
    U64,
    /// UTF-8 string (`Scalar::Str`).
    Str,
    /// A unit enum; carries the variant table (type information, not a value).
    Sym(&'static [&'static str]),
    /// Heterogeneous list of scalars (`Scalar::List`).
    List,
    /// Byte string (`Scalar::Bytes`).
    Bytes,
    /// 64-bit IEEE 754 float (`Scalar::F64`).
    F64,
    /// UTC microsecond timestamp (`Scalar::Timestamp`).
    Timestamp,
    /// Signed microsecond duration (`Scalar::Duration`).
    Duration,
    /// Calendar day offset (`Scalar::Date`).
    Date,
    /// 128-bit UUID (`Scalar::Uuid`).
    Uuid,
    /// Exact base-10 fixed-point decimal (`Scalar::Decimal`).
    Decimal,
    /// Fixed-dimension `f32` embedding vector (`Scalar::Vector`).
    Vector(u16),
    /// Homogeneous array column value (`Scalar::Array`).
    Array,
    /// Deferred encoding refusal (`Scalar::Invalid`).
    Invalid,
}

/// Shared, immutable finite `f32` vector payload carried inside [`Scalar::Vector`].
///
/// Equality, ordering, and hashing treat `-0.0` as `0.0`.
#[derive(Clone, Debug)]
pub struct VectorData(pub Arc<[f32]>);

impl VectorData {
    /// Creates a [`VectorData`] from `coords`, normalizing `-0.0` to `0.0`.
    #[inline]
    pub fn from_slice(coords: &[f32]) -> Self {
        let normalized: Vec<f32> = coords
            .iter()
            .map(|&c| if c == 0.0 { 0.0 } else { c })
            .collect();
        Self(Arc::from(normalized))
    }

    /// Returns `true` if every coordinate in this vector is finite.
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
    /// Returns `true` if the underlying `f64` is neither NaN nor infinite.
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
        self.0
            .partial_cmp(&other.0)
            .unwrap_or_else(|| self.0.total_cmp(&other.0))
    }
}
impl std::hash::Hash for Real {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // `-0.0 == 0.0`, so both hash as `0.0`.
        (if self.0 == 0.0 { 0.0f64 } else { self.0 })
            .to_bits()
            .hash(state)
    }
}

/// Dynamically typed logical value carried in parameters, rows, and expression evaluation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scalar {
    /// Absent (`None`) value.
    Null,
    /// Boolean flag.
    Bool(bool),
    /// Signed 64-bit integer (also represents narrower integer columns).
    I64(i64),
    /// Unsigned 64-bit integer.
    U64(u64),
    /// UTF-8 string (also represents `char` columns).
    Str(String),
    /// A unit-enum value. Ordered by declaration
    /// position, like the Rust enum's derived `Ord`.
    Sym(SymVal),
    /// Ordered list of scalars (used as the right-hand side of [`ExprNode::InSet`]).
    List(Vec<Scalar>),
    /// A byte string. Ordered byte-wise; a prefix sorts before a longer string.
    Bytes(Vec<u8>),
    /// A 64-bit float. `f32` columns are widened to it exactly.
    F64(Real),
    /// An instant: microseconds since 1970-01-01T00:00:00Z.
    Timestamp(i64),
    /// A signed span of time: microseconds.
    Duration(i64),
    /// A calendar day: days since 1970-01-01.
    Date(i32),
    /// A UUID, as the big-endian value of its 16 bytes.
    Uuid(u128),
    /// An exact base-10 fixed-point decimal (`|mantissa| <= 2^96 - 1`, `scale <= 28`).
    Decimal(crate::value::Decimal),
    /// A fixed-dimension finite `f32` embedding vector.
    Vector(VectorData),
    /// A homogeneous array column value (`Vec<T>`).
    Array(Vec<Scalar>),
    /// Deferred encoding refusal captured from a value outside the column's domain.
    Invalid(EncodeError),
}

impl Scalar {
    /// Returns the value-free [`ScalarKind`] tag of `self`.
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
            Scalar::Duration(_) => ScalarKind::Duration,
            Scalar::Date(_) => ScalarKind::Date,
            Scalar::Uuid(_) => ScalarKind::Uuid,
            Scalar::Decimal(_) => ScalarKind::Decimal,
            Scalar::Vector(v) => ScalarKind::Vector(v.len().min(u16::MAX as usize) as u16),
            Scalar::Array(_) => ScalarKind::Array,
            Scalar::Invalid(_) => ScalarKind::Invalid,
        }
    }

    /// True for a NaN or infinite float, directly, in a vector, or inside a list.
    #[inline]
    pub fn non_finite(&self) -> bool {
        match self {
            Scalar::F64(v) => !v.is_finite(),
            Scalar::Vector(v) => !v.is_finite(),
            Scalar::List(items) | Scalar::Array(items) => items.iter().any(|x| x.non_finite()),
            _ => false,
        }
    }

    /// Returns the encoding error if this scalar (or any member of a list) failed domain encoding.
    #[inline]
    pub fn invalid_reason(&self) -> Option<&EncodeError> {
        match self {
            Scalar::Invalid(e) => Some(e),
            Scalar::List(items) | Scalar::Array(items) => {
                items.iter().find_map(Scalar::invalid_reason)
            }
            _ => None,
        }
    }

    /// Validates that `self` contains no deferred encoding error or non-finite float.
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

    /// Consumes and validates `self`, returning `Ok(self)` if valid or an [`EvalError`].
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
            Scalar::Duration(us) => crate::value::Duration::from_micros(*us).to_string(),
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
            Scalar::List(items) | Scalar::Array(items) => format!(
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

/// Binary comparison operator used in [`ExprNode::Cmp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CmpOp {
    /// Equal (`==`).
    Eq,
    /// Not equal (`!=`).
    Ne,
    /// Strictly less than (`<`).
    Lt,
    /// Less than or equal (`<=`).
    Le,
    /// Strictly greater than (`>`).
    Gt,
    /// Greater than or equal (`>=`).
    Ge,
}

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
    Some((
        op,
        match value {
            Scalar::I64(n) => Scalar::I64(n.checked_add(1)?),
            Scalar::U64(n) => Scalar::U64(n.checked_add(1)?),
            _ => return None,
        },
    ))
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
        match self {
            Self::Field(_) => ExprId(0),
            _ => ExprId(2),
        }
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

/// Checked binary arithmetic operator used in [`ExprNode::Arith`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArithOp {
    /// Checked addition (`+`).
    Add,
    /// Checked subtraction (`-`).
    Sub,
    /// Checked multiplication (`*`).
    Mul,
    /// Checked division (`/`).
    Div,
}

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

    /// Evaluates this operator on two [`Decimal`](crate::value::Decimal) operands without rounding.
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
