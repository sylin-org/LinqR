//! Typed scalar operations shared by proxy capture and macro expansion.
//! A frontend supplies operands. Only these operations choose their expression nodes.

use crate::ir::*;
use std::marker::PhantomData;

/// Typed handle to an expression node. `T` is the Rust type the expression evaluates to.
pub struct Ex<T> {
    id: ExprId,
    owner: crate::capture::Owner,
    _m: PhantomData<fn() -> T>,
}
impl<T> Clone for Ex<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for Ex<T> {}
impl<T> Ex<T> {
    #[doc(hidden)]
    pub fn new(id: ExprId) -> Self {
        Self {
            id,
            owner: crate::capture::Owner::current(),
            _m: PhantomData,
        }
    }
    pub fn desc(self, _: &mut PlanArena) -> (Self, SortDir) {
        (self, SortDir::Desc)
    }
    pub fn asc(self, _: &mut PlanArena) -> (Self, SortDir) {
        (self, SortDir::Asc)
    }
}
impl<T: ColumnType> Ex<T> {
    #[doc(hidden)]
    pub fn resolve(self, a: &mut PlanArena) -> ExprId {
        match self.owner.check() {
            Ok(()) => {
                let id = a.resolve::<T>(self.id);
                if !T::NULLABLE && T::COL == ColType::Bool && a.ty(id).nullable {
                    a.compare_literal(CmpOp::Eq, id, Scalar::Bool(true))
                } else {
                    id
                }
            }
            Err(error) => a.refuse(error),
        }
    }

    pub(crate) fn pending(self, ctx: &crate::explicit::Capture) -> Option<KnownExpr> {
        ctx.pending::<T>()
            .filter(|expr| self.owner.check().is_ok() && self.id == expr.root())
    }

    /// Tests whether this column equals any supplied value, including `None` for null columns.
    /// An empty list matches no rows. The receiver must be a column.
    pub fn is_in(self, a: &mut PlanArena, values: impl AsRef<[T]>) -> Ex<bool> {
        let values = values.as_ref().iter().map(T::to_scalar).collect();
        let id = self.resolve(a);
        Ex::new(in_set(a, id, values))
    }
}
impl<T: Ordered> Ex<T> {
    /// Tests an inclusive range using the column's ordering.
    pub fn between(self, a: &mut PlanArena, lo: impl Operand<T>, hi: impl Operand<T>) -> Ex<bool> {
        let lower = ops::ge(a, self, lo);
        let upper = ops::le(a, self, hi);
        ops::and(a, lower, upper)
    }
}

/// A captured Rust value (anything in the predicate that does not mention the row).
/// The macro wraps each such sub-expression as `Cap(&(expr))`; it is bound as a parameter.
pub struct Cap<'a, V: ?Sized>(pub &'a V);

#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be used as a query value of type `{T}`",
    label = "this side of the expression has the wrong type for the column it is combined with",
    note = "inside `q!`, a captured Rust value must have the same type as the column it meets"
)]
pub trait Operand<T> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<T>;
    #[doc(hidden)]
    fn compare_to(self, a: &mut PlanArena, left: Ex<T>, op: CmpOp) -> ExprId
    where
        Self: Sized,
        T: ColumnType,
    {
        let right = self.into_ex(a);
        let (l, r) = (left.resolve(a), right.resolve(a));
        a.compare(op, l, r)
    }
    #[doc(hidden)]
    fn integer_filter(&self, _field: FieldId, _op: CmpOp) -> Option<KnownExpr> {
        None
    }
}
impl<T> Operand<T> for Ex<T> {
    fn into_ex(self, _: &mut PlanArena) -> Ex<T> {
        self
    }
}

// A column already declares its encoding and nullability. Reuse that declaration
// for captured literals, including optional values and derived enums.
impl<T: ColumnType> Operand<T> for Cap<'_, T> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<T> {
        let value = self.0.to_scalar();
        Ex::new(match value {
            Scalar::Bool(b) if !T::NULLABLE => a.intern(ExprNode::ConstBool(b)),
            _ => a.bind_param(value),
        })
    }
    fn compare_to(self, a: &mut PlanArena, left: Ex<T>, op: CmpOp) -> ExprId {
        let id = left.resolve(a);
        a.compare_literal(op, id, self.0.to_scalar())
    }
    fn integer_filter(&self, field: FieldId, op: CmpOp) -> Option<KnownExpr> {
        if T::NULLABLE || !matches!(T::COL, ColType::I64 | ColType::U64) {
            return None;
        }
        KnownExpr::integer(field, op, &self.0.to_scalar())
    }
}
impl<T: ColumnType> Operand<T> for Cap<'_, &T> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<T> {
        Cap(*self.0).into_ex(a)
    }
    fn compare_to(self, a: &mut PlanArena, left: Ex<T>, op: CmpOp) -> ExprId {
        Cap(*self.0).compare_to(a, left, op)
    }
    fn integer_filter(&self, field: FieldId, op: CmpOp) -> Option<KnownExpr> {
        Cap(*self.0).integer_filter(field, op)
    }
}
impl Operand<String> for Cap<'_, &str> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<String> {
        Ex::new(a.bind_param(Scalar::Str((*self.0).to_owned())))
    }
}
impl Operand<Vec<u8>> for Cap<'_, &[u8]> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Vec<u8>> {
        Ex::new(a.bind_param(Scalar::Bytes(self.0.to_vec())))
    }
}
impl<const N: usize> Operand<Vec<u8>> for Cap<'_, &[u8; N]> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Vec<u8>> {
        Ex::new(a.bind_param(Scalar::Bytes(self.0.to_vec())))
    }
}
impl Operand<Option<String>> for Cap<'_, Option<&str>> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Option<String>> {
        Ex::new(a.bind_param(self.0.map_or(Scalar::Null, |s| Scalar::Str(s.to_owned()))))
    }
}
impl<T: crate::entity::ArrayElem> Operand<Vec<T>> for Cap<'_, &[T]> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Vec<T>> {
        let mut out = Vec::with_capacity(self.0.len());
        for item in *self.0 {
            let s = item.to_scalar();
            if let Scalar::Invalid(err) = s {
                return Ex::new(a.bind_param(Scalar::Invalid(err)));
            }
            out.push(s);
        }
        Ex::new(a.bind_param(Scalar::Array(out)))
    }
}
impl<T: crate::entity::ArrayElem, const N: usize> Operand<Vec<T>> for Cap<'_, &[T; N]> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Vec<T>> {
        let slice: &[T] = &self.0[..];
        Cap(&slice).into_ex(a)
    }
}
impl Operand<Vec<String>> for Cap<'_, &[&str]> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Vec<String>> {
        let out = self
            .0
            .iter()
            .map(|s| Scalar::Str((*s).to_owned()))
            .collect();
        Ex::new(a.bind_param(Scalar::Array(out)))
    }
}
impl<const N: usize> Operand<Vec<String>> for Cap<'_, &[&str; N]> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Vec<String>> {
        let slice: &[&str] = &self.0[..];
        Cap(&slice).into_ex(a)
    }
}

impl PlanArena {
    pub(crate) fn ieq(&mut self, text: ExprId, value: &str) -> ExprId {
        let lower = self.intern(ExprNode::Lower(text));
        self.compare_literal(CmpOp::Eq, lower, Scalar::Str(value.to_lowercase()))
    }

    pub(crate) fn icontains(&mut self, text: ExprId, value: &str) -> ExprId {
        let lower = self.intern(ExprNode::Lower(text));
        let param = self.alloc_param_id(Scalar::Str(value.to_lowercase()));
        self.intern(ExprNode::Contains(lower, param))
    }

    pub(crate) fn istarts_with(&mut self, text: ExprId, value: &str) -> ExprId {
        let lower = self.intern(ExprNode::Lower(text));
        let param = self.alloc_param_id(Scalar::Str(value.to_lowercase()));
        self.intern(ExprNode::StartsWith(lower, param))
    }

    pub(crate) fn iends_with(&mut self, text: ExprId, value: &str) -> ExprId {
        let lower = self.intern(ExprNode::Lower(text));
        let param = self.alloc_param_id(Scalar::Str(value.to_lowercase()));
        self.intern(ExprNode::EndsWith(lower, param))
    }

    // Normalize integer thresholds before binding. The successor may not exist,
    // in which case the original comparison (and any checked operand) must remain.
    pub(crate) fn compare_literal(&mut self, op: CmpOp, left: ExprId, value: Scalar) -> ExprId {
        if let Some(error) = self.capture_error() {
            return self.refuse(error);
        }
        let (op, value) = if matches!(self.node(left), ExprNode::Field(_)) {
            crate::ir::integer_successor(op, &value).unwrap_or((op, value))
        } else {
            (op, value)
        };
        let right = match value {
            Scalar::Bool(b) if !self.ty(left).nullable => self.intern(ExprNode::ConstBool(b)),
            _ => self.bind_param(value),
        };
        self.compare(op, left, right)
    }

    // Macro expansion, probed comparisons, direct integer plans and scoped expressions
    // all arrive here. Nullability belongs to the operands, including computed fields.
    pub(crate) fn compare(&mut self, op: CmpOp, left: ExprId, right: ExprId) -> ExprId {
        if let Some(error) = self.capture_error() {
            return self.refuse(error);
        }
        if op.is_ordered() {
            return self.intern(ExprNode::Cmp(op, left, right));
        }
        let eq = if self.ty(left).nullable || self.ty(right).nullable {
            let null =
                |id| matches!(self.node(id), ExprNode::Param(p) if *self.param(*p) == Scalar::Null);
            if null(right) {
                self.intern(ExprNode::IsNull(left))
            } else if null(left) {
                self.intern(ExprNode::IsNull(right))
            } else {
                self.intern(ExprNode::EqNullable(left, right))
            }
        } else {
            if self.ty(left) != ValueType::BOOL || self.ty(right) != ValueType::BOOL {
                return self.intern(ExprNode::Cmp(op, left, right));
            }
            match (self.node(left), self.node(right)) {
                (_, ExprNode::ConstBool(true)) => left,
                (ExprNode::ConstBool(true), _) => right,
                (_, ExprNode::ConstBool(false)) => self.mk_negated(left),
                (ExprNode::ConstBool(false), _) => self.mk_negated(right),
                // Direct predicates have a field, a parameter and one comparison node.
                _ => return self.intern(ExprNode::Cmp(op, left, right)),
            }
        };
        if op == CmpOp::Ne {
            self.mk_negated(eq)
        } else {
            eq
        }
    }
}

/// Central registry of built-in scalar column types, categorized by capability.
/// Adding a new built-in column type starts here so trait registrations stay aligned.
macro_rules! for_all_column_types {
    (ordered_non_text => $mac:ident) => {
        $mac!(
            bool,
            i64,
            u64,
            usize,
            i8,
            i16,
            i32,
            u8,
            u16,
            u32,
            f64,
            f32,
            Vec<u8>,
            char
        );
    };
    (numeric => $mac:ident) => {
        $mac!(i64, i32, i16, i8, u64, u32, u16, u8, usize, f64, f32);
    };
    (primitives => $mac:ident) => {
        $mac!(
            bool,
            char,
            i8,
            i16,
            i32,
            i64,
            u8,
            u16,
            u32,
            u64,
            usize,
            f32,
            f64,
            String,
            Vec<u8>
        );
    };
    (value_types => $mac:ident) => {
        $mac!(
            crate::Date,
            crate::Timestamp,
            crate::Duration,
            crate::Uuid,
            crate::Decimal
        );
    };
}
pub(crate) use for_all_column_types;

/// Types with a defined ordering. Unit enums get it from
/// `#[derive(Queryable)]` (declaration order).
pub trait OrdSem: ColumnType {}
macro_rules! ordered {
    ($($t:ty),+) => { $(impl OrdSem for $t {})+ };
}
for_all_column_types!(ordered_non_text => ordered);
impl<T: OrdSem> OrdSem for Option<T> {}

/// Ordering also applies to text, whose optional literals are borrowed.
pub trait Ordered: ColumnType {}
impl<T: OrdSem> Ordered for T {}
impl Ordered for String {}
impl Ordered for Option<String> {}

/// Types supporting checked addition, subtraction, multiplication, and division in the IR.
pub trait NumSem: ColumnType {}
macro_rules! numeric {
    ($($t:ty),+) => { $(impl NumSem for $t {})+ };
}
for_all_column_types!(numeric => numeric);

/// Types supporting checked `+` with right-hand operand `R` in query expressions.
pub trait AddSem<R: ColumnType>: ColumnType {
    /// Result column type of `Self + R`.
    type Out: ColumnType;
}
impl<T: NumSem> AddSem<T> for T {
    type Out = T;
}
impl AddSem<crate::value::Duration> for crate::value::Duration {
    type Out = crate::value::Duration;
}
impl AddSem<crate::value::Duration> for crate::value::Timestamp {
    type Out = crate::value::Timestamp;
}
impl AddSem<crate::value::Timestamp> for crate::value::Duration {
    type Out = crate::value::Timestamp;
}

/// Types supporting checked `-` with right-hand operand `R` in query expressions.
pub trait SubSem<R: ColumnType>: ColumnType {
    /// Result column type of `Self - R`.
    type Out: ColumnType;
}
impl<T: NumSem> SubSem<T> for T {
    type Out = T;
}
impl SubSem<crate::value::Duration> for crate::value::Duration {
    type Out = crate::value::Duration;
}
impl SubSem<crate::value::Duration> for crate::value::Timestamp {
    type Out = crate::value::Timestamp;
}
impl SubSem<crate::value::Timestamp> for crate::value::Timestamp {
    type Out = crate::value::Duration;
}

/// Types supporting checked unary `-x` in query expressions (`0 - x`).
pub trait NegSem: ColumnType {
    /// Zero scalar for this type.
    fn zero_scalar() -> Scalar;
}
impl NegSem for crate::value::Duration {
    fn zero_scalar() -> Scalar {
        Scalar::Duration(0)
    }
}

pub(crate) fn in_set(arena: &mut PlanArena, id: ExprId, values: Vec<Scalar>) -> ExprId {
    if let Some(error) = arena.capture_error() {
        return arena.refuse(error);
    }
    let param = arena.alloc_param_id(Scalar::List(values));
    arena.intern(ExprNode::InSet(id, param))
}

pub(crate) fn capture_needles<N: AsRef<str>>(needles: impl IntoIterator<Item = N>) -> Vec<String> {
    needles
        .into_iter()
        .take(MAX_ARENA_NODES + 1)
        .map(|needle| needle.as_ref().to_owned())
        .collect()
}

pub(crate) fn contains_at_least(
    arena: &mut PlanArena,
    text: ExprId,
    needles: Vec<String>,
    minimum: usize,
) -> ExprId {
    if needles.is_empty() {
        return arena.intern(ExprNode::ConstBool(minimum == 0));
    }
    if needles.len() > MAX_ARENA_NODES {
        return arena.refuse(CaptureError::ArenaNodes);
    }
    let zero = arena.bind_param(Scalar::I64(0));
    let one = arena.bind_param(Scalar::I64(1));
    let mut terms = Vec::with_capacity(needles.len());
    for needle in needles {
        let parameter = arena.alloc_param_id(Scalar::Str(needle));
        let condition = arena.intern(ExprNode::Contains(text, parameter));
        let term = arena.intern(ExprNode::CaseWhen {
            arms: vec![(condition, one)],
            else_expr: zero,
        });
        if let Some(error) = arena.capture_error() {
            return arena.refuse(error);
        }
        terms.push(term);
    }
    // Pair adjacent terms to keep the expression tree shallow and evaluate in input order.
    while terms.len() > 1 {
        let mut remaining = terms.into_iter();
        terms = std::iter::from_fn(|| {
            let left = remaining.next()?;
            Some(match remaining.next() {
                Some(right) => arena.intern(ExprNode::Arith(ArithOp::Add, left, right)),
                None => left,
            })
        })
        .collect();
    }
    let threshold = arena.bind_param(Scalar::I64(i64::try_from(minimum).unwrap_or(i64::MAX)));
    arena.compare(CmpOp::Ge, terms[0], threshold)
}

pub mod ops {
    use super::*;

    pub fn none<T: ColumnType>(a: &mut PlanArena) -> Ex<Option<T>> {
        Ex::new(a.bind_param(Scalar::Null))
    }
    pub fn and(a: &mut PlanArena, l: impl Operand<bool>, r: impl Operand<bool>) -> Ex<bool> {
        let (l, r) = (l.into_ex(a).resolve(a), r.into_ex(a).resolve(a));
        Ex::new(a.mk_and(l, r))
    }
    pub fn or(a: &mut PlanArena, l: impl Operand<bool>, r: impl Operand<bool>) -> Ex<bool> {
        let (l, r) = (l.into_ex(a).resolve(a), r.into_ex(a).resolve(a));
        Ex::new(a.mk_or(l, r))
    }
    pub fn not(a: &mut PlanArena, x: impl Operand<bool>) -> Ex<bool> {
        let x = x.into_ex(a).resolve(a);
        Ex::new(a.mk_negated(x))
    }
    pub(crate) fn compare<T: ColumnType>(
        a: &mut PlanArena,
        op: CmpOp,
        l: impl Operand<T>,
        r: impl Operand<T>,
    ) -> Ex<bool> {
        let left = l.into_ex(a);
        Ex::new(r.compare_to(a, left, op))
    }
    pub fn eq<T: ColumnType>(
        a: &mut PlanArena,
        l: impl Operand<T>,
        r: impl Operand<T>,
    ) -> Ex<bool> {
        compare(a, CmpOp::Eq, l, r)
    }
    pub fn ne<T: ColumnType>(
        a: &mut PlanArena,
        l: impl Operand<T>,
        r: impl Operand<T>,
    ) -> Ex<bool> {
        compare(a, CmpOp::Ne, l, r)
    }
    pub fn lt<T: Ordered>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<bool> {
        compare(a, CmpOp::Lt, l, r)
    }
    pub fn le<T: Ordered>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<bool> {
        compare(a, CmpOp::Le, l, r)
    }
    pub fn gt<T: Ordered>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<bool> {
        compare(a, CmpOp::Gt, l, r)
    }
    pub fn ge<T: Ordered>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<bool> {
        compare(a, CmpOp::Ge, l, r)
    }

    fn arith<T: NumSem>(
        a: &mut PlanArena,
        op: ArithOp,
        l: impl Operand<T>,
        r: impl Operand<T>,
    ) -> Ex<T> {
        let (l, r) = (l.into_ex(a).resolve(a), r.into_ex(a).resolve(a));
        Ex::new(a.intern(ExprNode::Arith(op, l, r)))
    }
    pub fn add<L, R>(a: &mut PlanArena, l: impl Operand<L>, r: impl Operand<R>) -> Ex<L::Out>
    where
        L: AddSem<R>,
        R: ColumnType,
    {
        let (l, r) = (l.into_ex(a).resolve(a), r.into_ex(a).resolve(a));
        Ex::new(a.intern(ExprNode::Arith(ArithOp::Add, l, r)))
    }
    pub fn sub<L, R>(a: &mut PlanArena, l: impl Operand<L>, r: impl Operand<R>) -> Ex<L::Out>
    where
        L: SubSem<R>,
        R: ColumnType,
    {
        let (l, r) = (l.into_ex(a).resolve(a), r.into_ex(a).resolve(a));
        Ex::new(a.intern(ExprNode::Arith(ArithOp::Sub, l, r)))
    }
    pub fn neg<T: NegSem>(a: &mut PlanArena, x: impl Operand<T>) -> Ex<T> {
        let zero = a.bind_param(T::zero_scalar());
        let x = x.into_ex(a).resolve(a);
        Ex::new(a.intern(ExprNode::Arith(ArithOp::Sub, zero, x)))
    }
    pub fn mul<T: NumSem>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<T> {
        arith(a, ArithOp::Mul, l, r)
    }
    pub fn div<T: NumSem>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<T> {
        arith(a, ArithOp::Div, l, r)
    }

    /// Pins an operand to an `Ex<V>` (the `else` value of an `if` / `match`).
    pub fn value<V>(a: &mut PlanArena, x: impl Operand<V>) -> Ex<V> {
        x.into_ex(a)
    }

    /// `if c { t } else { e }` and one `match` arm. Lowered to `ExprNode::CaseWhen`; when `e` is
    /// another conditional, append its arms and evaluate the chain from top to bottom.
    pub fn case<V: ColumnType>(
        a: &mut PlanArena,
        c: impl Operand<bool>,
        t: impl Operand<V>,
        e: impl Operand<V>,
    ) -> Ex<V> {
        let (c, t, e) = (c.into_ex(a), t.into_ex(a), e.into_ex(a));
        let (c, t, e) = (c.resolve(a), t.resolve(a), e.resolve(a));
        let (mut arms, else_expr) = match a.node(e) {
            ExprNode::CaseWhen { arms, else_expr } => (arms.clone(), *else_expr),
            _ => (Vec::new(), e),
        };
        arms.insert(0, (c, t));
        Ex::new(a.intern(ExprNode::CaseWhen { arms, else_expr }))
    }
}

/// A static string needle accepted by [`Ex::<String>::contains`] in both frontends.
#[doc(hidden)]
pub trait TextNeedle {
    fn as_needle(&self) -> &str;
}
impl TextNeedle for str {
    fn as_needle(&self) -> &str {
        self
    }
}
impl TextNeedle for &str {
    fn as_needle(&self) -> &str {
        self
    }
}
impl TextNeedle for String {
    fn as_needle(&self) -> &str {
        self.as_str()
    }
}
impl TextNeedle for &String {
    fn as_needle(&self) -> &str {
        self.as_str()
    }
}
impl<N: TextNeedle + ?Sized> TextNeedle for Cap<'_, N> {
    fn as_needle(&self) -> &str {
        self.0.as_needle()
    }
}

// Both the macro and the proxy adapters pass text operations through these handles.
impl Ex<String> {
    pub fn matches_pattern(
        self,
        a: &mut PlanArena,
        pattern: &str,
        separator: Option<char>,
    ) -> Ex<bool> {
        let pid = a.alloc_param_id(Scalar::Str(pattern.to_owned()));
        let id = self.resolve(a);
        Ex::new(a.intern(ExprNode::Matches(id, pid, separator)))
    }
    pub fn starts_with(self, a: &mut PlanArena, prefix: &str) -> Ex<bool> {
        let pid = a.alloc_param_id(Scalar::Str(prefix.to_owned()));
        let id = self.resolve(a);
        Ex::new(a.intern(ExprNode::StartsWith(id, pid)))
    }
    pub fn ends_with(self, a: &mut PlanArena, suffix: &str) -> Ex<bool> {
        let pid = a.alloc_param_id(Scalar::Str(suffix.to_owned()));
        let id = self.resolve(a);
        Ex::new(a.intern(ExprNode::EndsWith(id, pid)))
    }
    pub fn contains(self, a: &mut PlanArena, needle: impl TextNeedle) -> Ex<bool> {
        let pid = a.alloc_param_id(Scalar::Str(needle.as_needle().to_owned()));
        let id = self.resolve(a);
        Ex::new(a.intern(ExprNode::Contains(id, pid)))
    }
    /// Tests whether at least `minimum` entries in `needles` occur in this text.
    pub fn contains_at_least<N: AsRef<str>>(
        self,
        a: &mut PlanArena,
        needles: impl IntoIterator<Item = N>,
        minimum: usize,
    ) -> Ex<bool> {
        let needles = capture_needles(needles);
        let id = self.resolve(a);
        Ex::new(contains_at_least(a, id, needles, minimum))
    }
    pub fn trim(self, a: &mut PlanArena) -> Ex<String> {
        let id = self.resolve(a);
        Ex::new(a.intern(ExprNode::Trim(id)))
    }
    pub fn to_lowercase(self, a: &mut PlanArena) -> Ex<String> {
        let id = self.resolve(a);
        Ex::new(a.intern(ExprNode::Lower(id)))
    }
    pub fn to_uppercase(self, a: &mut PlanArena) -> Ex<String> {
        let id = self.resolve(a);
        Ex::new(a.intern(ExprNode::Upper(id)))
    }
    pub fn icontains(self, a: &mut PlanArena, needle: &str) -> Ex<bool> {
        let text = self.resolve(a);
        Ex::new(a.icontains(text, needle))
    }
    pub fn istarts_with(self, a: &mut PlanArena, prefix: &str) -> Ex<bool> {
        self.to_lowercase(a).starts_with(a, &prefix.to_lowercase())
    }
    pub fn iends_with(self, a: &mut PlanArena, suffix: &str) -> Ex<bool> {
        self.to_lowercase(a).ends_with(a, &suffix.to_lowercase())
    }
    pub fn ieq(self, a: &mut PlanArena, other: &str) -> Ex<bool> {
        let text = self.resolve(a);
        Ex::new(a.ieq(text, other))
    }
    /// Returns the UTF-8 byte length.
    pub fn len(self, a: &mut PlanArena) -> Ex<usize> {
        let id = self.resolve(a);
        Ex::new(a.intern(ExprNode::ByteLen(id)))
    }
    pub fn is_empty(self, a: &mut PlanArena) -> Ex<bool> {
        let len = self.len(a);
        ops::eq(a, len, Cap(&0usize))
    }
    /// Exposes `chars().count()` as a count of Unicode scalar values.
    pub fn chars(self, _: &mut PlanArena) -> ExChars {
        ExChars(self)
    }
    pub fn as_str(self, _: &mut PlanArena) -> Ex<String> {
        self
    }
    pub fn to_string(self, _: &mut PlanArena) -> Ex<String> {
        self
    }
    pub fn to_owned(self, _: &mut PlanArena) -> Ex<String> {
        self
    }
}

#[doc(hidden)]
pub struct ExChars(Ex<String>);

impl ExChars {
    pub fn count(self, a: &mut PlanArena) -> Ex<usize> {
        let id = self.0.resolve(a);
        Ex::new(a.intern(ExprNode::CharCount(id)))
    }
}
impl<T: ColumnType> Ex<Option<T>> {
    pub fn is_none(self, a: &mut PlanArena) -> Ex<bool> {
        let id = self.resolve(a);
        Ex::new(a.intern(ExprNode::IsNull(id)))
    }
    pub fn is_some(self, a: &mut PlanArena) -> Ex<bool> {
        let id = self.resolve(a);
        Ex::new(a.intern(ExprNode::IsNotNull(id)))
    }
    #[doc(hidden)]
    pub fn is_some_and<F: FnOnce(&mut PlanArena, Ex<T>) -> Ex<bool>>(
        self,
        a: &mut PlanArena,
        f: F,
    ) -> Ex<bool> {
        let id = self.resolve(a);
        let some = Ex::new(a.intern(ExprNode::IsNotNull(id)));
        let cond = f(a, Ex::new(id));
        ops::and(a, some, cond)
    }
    #[doc(hidden)]
    pub fn is_none_or<F: FnOnce(&mut PlanArena, Ex<T>) -> Ex<bool>>(
        self,
        a: &mut PlanArena,
        f: F,
    ) -> Ex<bool> {
        let id = self.resolve(a);
        let none = Ex::new(a.intern(ExprNode::IsNull(id)));
        let cond = f(a, Ex::new(id));
        ops::or(a, none, cond)
    }
    pub fn unwrap_or(self, a: &mut PlanArena, fallback: impl Operand<T>) -> Ex<T> {
        let fb = fallback.into_ex(a).resolve(a);
        let id = self.resolve(a);
        Ex::new(a.intern(ExprNode::Coalesce(id, fb)))
    }
    pub fn unwrap_or_default(self, a: &mut PlanArena) -> Ex<T>
    where
        T: Default,
    {
        let fb = Cap(&T::default()).into_ex(a).resolve(a);
        let id = self.resolve(a);
        Ex::new(a.intern(ExprNode::Coalesce(id, fb)))
    }
    #[doc(hidden)]
    pub fn map<U: ColumnType, F: FnOnce(&mut PlanArena, Ex<T>) -> Ex<U>>(
        self,
        a: &mut PlanArena,
        f: F,
    ) -> Ex<Option<U>> {
        let id = self.resolve(a);
        let some = a.intern(ExprNode::IsNotNull(id));
        let then_id = f(a, Ex::new(id)).resolve(a);
        let else_id = a.bind_param(Scalar::Null);
        Ex::new(a.intern(ExprNode::CaseWhen {
            arms: vec![(some, then_id)],
            else_expr: else_id,
        }))
    }
    #[doc(hidden)]
    pub fn and_then<U: ColumnType, F: FnOnce(&mut PlanArena, Ex<T>) -> Ex<Option<U>>>(
        self,
        a: &mut PlanArena,
        f: F,
    ) -> Ex<Option<U>> {
        let id = self.resolve(a);
        let some = a.intern(ExprNode::IsNotNull(id));
        let then_id = f(a, Ex::new(id)).resolve(a);
        let else_id = a.bind_param(Scalar::Null);
        Ex::new(a.intern(ExprNode::CaseWhen {
            arms: vec![(some, then_id)],
            else_expr: else_id,
        }))
    }
}

#[doc(hidden)]
pub fn opt_struct_is_none(
    a: &mut PlanArena,
    base: u16,
    leaves: usize,
    witness: Option<usize>,
) -> Ex<bool> {
    if let Some(w) = witness {
        let f = a.intern(ExprNode::Field(FieldId(base + w as u16)));
        return Ex::new(a.intern(ExprNode::IsNull(f)));
    }
    let mut acc = None;
    for i in 0..leaves {
        let f = a.intern(ExprNode::Field(FieldId(base + i as u16)));
        let is_null = a.intern(ExprNode::IsNull(f));
        acc = Some(match acc {
            None => is_null,
            Some(prev) => a.mk_and(prev, is_null),
        });
    }
    Ex::new(acc.unwrap_or_else(|| a.intern(ExprNode::ConstBool(true))))
}

/// Non-null arguments whose scalar kind is stable for all bindings.
#[doc(hidden)]
pub trait Argument: ColumnType {
    fn placeholder() -> Scalar;
}
macro_rules! argument {
    ($($t:ty),+) => { $(
        impl Argument for $t {
            fn placeholder() -> Scalar {
                <$t as Default>::default().to_scalar()
            }
        }
    )+ };
}
for_all_column_types!(primitives => argument);

impl<T: crate::entity::ArrayElem> Argument for Vec<T> {
    fn placeholder() -> Scalar {
        Scalar::Array(Vec::new())
    }
}

impl<T: crate::entity::ArrayElem> Ex<Vec<T>> {
    /// Tests whether this array contains `elem`.
    pub fn contains(self, a: &mut PlanArena, elem: impl Operand<T>) -> Ex<bool> {
        let arr = self.resolve(a);
        let el = elem.into_ex(a).resolve(a);
        Ex::new(a.intern(ExprNode::ArrayContains(arr, el)))
    }

    /// Returns the number of elements in this array.
    pub fn len(self, a: &mut PlanArena) -> Ex<usize> {
        let arr = self.resolve(a);
        Ex::new(a.intern(ExprNode::ArrayLen(arr)))
    }

    /// Returns `true` when this array has zero elements (`self.len() == 0`).
    pub fn is_empty(self, a: &mut PlanArena) -> Ex<bool> {
        let len = self.len(a);
        ops::eq(a, len, Cap(&0usize))
    }

    /// Existential quantifier: `true` if at least one element satisfies `f`.
    #[doc(hidden)]
    pub fn any<F: FnOnce(&mut PlanArena, Ex<T>) -> Ex<bool>>(
        self,
        a: &mut PlanArena,
        f: F,
    ) -> Ex<bool> {
        let array = self.resolve(a);
        let elem = ValueType::of(T::COL.kind(T::VARIANTS), false);
        let depth = a.enter_array_scope();
        let elem_id = a.intern(ExprNode::ArrayElem { depth, ty: elem });
        let pred = f(a, Ex::new(elem_id)).resolve(a);
        a.leave_array_scope();
        Ex::new(a.intern(ExprNode::ArrayAny { array, elem, pred }))
    }

    /// Universal quantifier: `true` if every element satisfies `f` (vacuously `true` on `[]`).
    #[doc(hidden)]
    pub fn all<F: FnOnce(&mut PlanArena, Ex<T>) -> Ex<bool>>(
        self,
        a: &mut PlanArena,
        f: F,
    ) -> Ex<bool> {
        let array = self.resolve(a);
        let elem = ValueType::of(T::COL.kind(T::VARIANTS), false);
        let depth = a.enter_array_scope();
        let elem_id = a.intern(ExprNode::ArrayElem { depth, ty: elem });
        let pred = f(a, Ex::new(elem_id)).resolve(a);
        a.leave_array_scope();
        Ex::new(a.intern(ExprNode::ArrayAll { array, elem, pred }))
    }
}

/// Called only by the typed q! factory. Never mutate a previously issued plan.
#[doc(hidden)]
pub fn bind_arguments<T: Queryable, const N: usize>(
    template: &Rule<T>,
    args: [Scalar; N],
) -> Rule<T> {
    if template.capture_error().is_some() {
        return template.clone();
    }
    if let [LogicalStage::Filter(id)] = template.stages() {
        let a = template.arena();
        if let ExprNode::Cmp(op, l, r) = a.node(*id)
            && let (ExprNode::Field(field), ExprNode::Param(slot)) = (a.node(*l), a.node(*r))
            && let Some(value) = args.get(usize::from(slot.0))
            && let Some(known) = KnownExpr::integer(*field, *op, value)
        {
            return Plan::from_logical(LogicalPlan::from_known_filter(known));
        }
    }
    let mut plan = template.clone();
    let arena = &mut plan.logical.data_mut().arena;
    for (slot, value) in arena.params.iter_mut().zip(args) {
        *slot = value;
    }
    plan
}

impl<const N: usize> Ex<crate::value::Vector<N>> {
    fn distance(
        self,
        a: &mut PlanArena,
        metric: VectorMetric,
        target: impl Operand<crate::value::Vector<N>>,
    ) -> Ex<f64> {
        let lhs = self.resolve(a);
        let rhs = target.into_ex(a).resolve(a);
        Ex::new(a.intern(ExprNode::VectorDistance { metric, lhs, rhs }))
    }

    /// Euclidean (L2) distance `sqrt(sum_i (a_i - b_i)^2)`.
    pub fn l2_distance(
        self,
        a: &mut PlanArena,
        target: impl Operand<crate::value::Vector<N>>,
    ) -> Ex<f64> {
        self.distance(a, VectorMetric::L2, target)
    }

    /// Cosine distance `1 - (a · b) / (||a|| * ||b||)`, returning an error on zero-norm vectors.
    pub fn cosine_distance(
        self,
        a: &mut PlanArena,
        target: impl Operand<crate::value::Vector<N>>,
    ) -> Ex<f64> {
        self.distance(a, VectorMetric::Cosine, target)
    }

    /// Exact inner product `sum_i (a_i * b_i)`.
    pub fn inner_product(
        self,
        a: &mut PlanArena,
        target: impl Operand<crate::value::Vector<N>>,
    ) -> Ex<f64> {
        self.distance(a, VectorMetric::InnerProduct, target)
    }
}

impl<const N: usize> Ex<Option<crate::value::Vector<N>>> {
    fn distance(
        self,
        a: &mut PlanArena,
        metric: VectorMetric,
        target: impl Operand<crate::value::Vector<N>>,
    ) -> Ex<Option<f64>> {
        let lhs = self.resolve(a);
        let rhs = target.into_ex(a).resolve(a);
        Ex::new(a.intern(ExprNode::VectorDistance { metric, lhs, rhs }))
    }

    /// Euclidean (L2) distance, returning `None` when the column value is `None`.
    pub fn l2_distance(
        self,
        a: &mut PlanArena,
        target: impl Operand<crate::value::Vector<N>>,
    ) -> Ex<Option<f64>> {
        self.distance(a, VectorMetric::L2, target)
    }

    /// Cosine distance, returning `None` when the column value is `None`.
    pub fn cosine_distance(
        self,
        a: &mut PlanArena,
        target: impl Operand<crate::value::Vector<N>>,
    ) -> Ex<Option<f64>> {
        self.distance(a, VectorMetric::Cosine, target)
    }

    /// Exact inner product, returning `None` when the column value is `None`.
    pub fn inner_product(
        self,
        a: &mut PlanArena,
        target: impl Operand<crate::value::Vector<N>>,
    ) -> Ex<Option<f64>> {
        self.distance(a, VectorMetric::InnerProduct, target)
    }
}
