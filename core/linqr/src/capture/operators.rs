use super::*;

// Operator overloads recover typed operands. Both capture modes build the same operations.
macro_rules! arithmetic {
    ($trait:ident, $op:ident) => {
        impl<T: NumSem> $trait for Val<T> {
            type Output = Self;
            fn $op(self, rhs: Self) -> Self {
                build(|a| ops::$op(a, self, rhs))
            }
        }
        impl<T: NumSem> $trait<T> for Val<T> {
            type Output = Self;
            fn $op(self, rhs: T) -> Self {
                build(|a| ops::$op(a, self, Cap(&rhs)))
            }
        }
    };
}
arithmetic!(Add, add);
arithmetic!(Sub, sub);
arithmetic!(Mul, mul);
arithmetic!(Div, div);

impl std::ops::Add<Val<crate::value::Duration>> for Val<crate::value::Duration> {
    type Output = Val<crate::value::Duration>;
    fn add(self, rhs: Val<crate::value::Duration>) -> Self::Output {
        build(|a| ops::add(a, self, rhs))
    }
}
impl std::ops::Add<crate::value::Duration> for Val<crate::value::Duration> {
    type Output = Val<crate::value::Duration>;
    fn add(self, rhs: crate::value::Duration) -> Self::Output {
        build(|a| ops::add(a, self, Cap(&rhs)))
    }
}
impl std::ops::Add<Val<crate::value::Duration>> for crate::value::Duration {
    type Output = Val<crate::value::Duration>;
    fn add(self, rhs: Val<crate::value::Duration>) -> Self::Output {
        build(|a| ops::add(a, Cap(&self), rhs))
    }
}
impl std::ops::Sub<Val<crate::value::Duration>> for Val<crate::value::Duration> {
    type Output = Val<crate::value::Duration>;
    fn sub(self, rhs: Val<crate::value::Duration>) -> Self::Output {
        build(|a| ops::sub(a, self, rhs))
    }
}
impl std::ops::Sub<crate::value::Duration> for Val<crate::value::Duration> {
    type Output = Val<crate::value::Duration>;
    fn sub(self, rhs: crate::value::Duration) -> Self::Output {
        build(|a| ops::sub(a, self, Cap(&rhs)))
    }
}
impl std::ops::Sub<Val<crate::value::Duration>> for crate::value::Duration {
    type Output = Val<crate::value::Duration>;
    fn sub(self, rhs: Val<crate::value::Duration>) -> Self::Output {
        build(|a| ops::sub(a, Cap(&self), rhs))
    }
}
impl std::ops::Neg for Val<crate::value::Duration> {
    type Output = Val<crate::value::Duration>;
    fn neg(self) -> Self::Output {
        build(|a| ops::neg(a, self))
    }
}
impl std::ops::Add<Val<crate::value::Duration>> for Val<crate::value::Timestamp> {
    type Output = Val<crate::value::Timestamp>;
    fn add(self, rhs: Val<crate::value::Duration>) -> Self::Output {
        build(|a| ops::add(a, self, rhs))
    }
}
impl std::ops::Add<crate::value::Duration> for Val<crate::value::Timestamp> {
    type Output = Val<crate::value::Timestamp>;
    fn add(self, rhs: crate::value::Duration) -> Self::Output {
        build(|a| ops::add(a, self, Cap(&rhs)))
    }
}
impl std::ops::Add<Val<crate::value::Duration>> for crate::value::Timestamp {
    type Output = Val<crate::value::Timestamp>;
    fn add(self, rhs: Val<crate::value::Duration>) -> Self::Output {
        build(|a| ops::add(a, Cap(&self), rhs))
    }
}
impl std::ops::Add<Val<crate::value::Timestamp>> for Val<crate::value::Duration> {
    type Output = Val<crate::value::Timestamp>;
    fn add(self, rhs: Val<crate::value::Timestamp>) -> Self::Output {
        build(|a| ops::add(a, self, rhs))
    }
}
impl std::ops::Add<crate::value::Timestamp> for Val<crate::value::Duration> {
    type Output = Val<crate::value::Timestamp>;
    fn add(self, rhs: crate::value::Timestamp) -> Self::Output {
        build(|a| ops::add(a, self, Cap(&rhs)))
    }
}
impl std::ops::Add<Val<crate::value::Timestamp>> for crate::value::Duration {
    type Output = Val<crate::value::Timestamp>;
    fn add(self, rhs: Val<crate::value::Timestamp>) -> Self::Output {
        build(|a| ops::add(a, Cap(&self), rhs))
    }
}
impl std::ops::Sub<Val<crate::value::Duration>> for Val<crate::value::Timestamp> {
    type Output = Val<crate::value::Timestamp>;
    fn sub(self, rhs: Val<crate::value::Duration>) -> Self::Output {
        build(|a| ops::sub(a, self, rhs))
    }
}
impl std::ops::Sub<crate::value::Duration> for Val<crate::value::Timestamp> {
    type Output = Val<crate::value::Timestamp>;
    fn sub(self, rhs: crate::value::Duration) -> Self::Output {
        build(|a| ops::sub(a, self, Cap(&rhs)))
    }
}
impl std::ops::Sub<Val<crate::value::Duration>> for crate::value::Timestamp {
    type Output = Val<crate::value::Timestamp>;
    fn sub(self, rhs: Val<crate::value::Duration>) -> Self::Output {
        build(|a| ops::sub(a, Cap(&self), rhs))
    }
}
impl std::ops::Sub<Val<crate::value::Timestamp>> for Val<crate::value::Timestamp> {
    type Output = Val<crate::value::Duration>;
    fn sub(self, rhs: Val<crate::value::Timestamp>) -> Self::Output {
        build(|a| ops::sub(a, self, rhs))
    }
}
impl std::ops::Sub<crate::value::Timestamp> for Val<crate::value::Timestamp> {
    type Output = Val<crate::value::Duration>;
    fn sub(self, rhs: crate::value::Timestamp) -> Self::Output {
        build(|a| ops::sub(a, self, Cap(&rhs)))
    }
}
impl std::ops::Sub<Val<crate::value::Timestamp>> for crate::value::Timestamp {
    type Output = Val<crate::value::Duration>;
    fn sub(self, rhs: Val<crate::value::Timestamp>) -> Self::Output {
        build(|a| ops::sub(a, Cap(&self), rhs))
    }
}

// A foreign operator with the literal on the left needs a concrete Rust type.
#[doc(hidden)]
pub fn literal_add<T: NumSem>(lhs: T, rhs: Val<T>) -> Val<T> {
    build(|a| ops::add(a, Cap(&lhs), rhs))
}
#[doc(hidden)]
pub fn literal_sub<T: NumSem>(lhs: T, rhs: Val<T>) -> Val<T> {
    build(|a| ops::sub(a, Cap(&lhs), rhs))
}
#[doc(hidden)]
pub fn literal_mul<T: NumSem>(lhs: T, rhs: Val<T>) -> Val<T> {
    build(|a| ops::mul(a, Cap(&lhs), rhs))
}
#[doc(hidden)]
pub fn literal_div<T: NumSem>(lhs: T, rhs: Val<T>) -> Val<T> {
    build(|a| ops::div(a, Cap(&lhs), rhs))
}

macro_rules! literal_arithmetic {
    ($t:ty; $($trait:ident $op:ident),+) => {$(
        impl $trait<Val<$t>> for $t {
            type Output = Val<$t>;
            fn $op(self, rhs: Val<$t>) -> Self::Output {
                build(|a| ops::$op(a, Cap(&self), rhs))
            }
        }
    )+};
    ($($t:ty),+) => {$(
        literal_arithmetic!($t; Add add, Sub sub, Mul mul, Div div);
    )+};
}
literal_arithmetic!(
    i64,
    i32,
    i16,
    i8,
    u64,
    u32,
    u16,
    u8,
    usize,
    f64,
    f32,
    crate::value::Decimal
);
#[cfg(feature = "rust_decimal")]
literal_arithmetic!(rust_decimal::Decimal; Add add, Sub sub, Mul mul, Div div);

impl<T: ColumnType> Val<T> {
    fn compare(self, op: CmpOp, rhs: impl Operand<T>) -> bool {
        if let Handle::Field(field) = self.handle()
            && let Some(expr) = rhs.integer_filter(field, op)
        {
            return decide(Atom::Known(expr));
        }
        probe(|a| ops::compare(a, op, self, rhs))
    }
}

macro_rules! proxy_comparison {
    ($eq_bound:ident, $ord_bound:ident, $rhs:ty, $other:ident, $operand:expr) => {
        impl<T: $eq_bound> PartialEq<$rhs> for Val<T> {
            fn eq(&self, $other: &$rhs) -> bool {
                self.compare(CmpOp::Eq, $operand)
            }
            #[expect(
                clippy::partialeq_ne_impl,
                reason = "records CmpOp::Ne directly instead of Not(Eq)"
            )]
            fn ne(&self, $other: &$rhs) -> bool {
                self.compare(CmpOp::Ne, $operand)
            }
        }
        impl<T: $ord_bound> PartialOrd<$rhs> for Val<T> {
            fn partial_cmp(&self, other: &$rhs) -> Option<Ordering> {
                if self.lt(other) {
                    Some(Ordering::Less)
                } else if self.eq(other) {
                    Some(Ordering::Equal)
                } else {
                    Some(Ordering::Greater)
                }
            }
            fn lt(&self, $other: &$rhs) -> bool {
                self.compare(CmpOp::Lt, $operand)
            }
            fn le(&self, $other: &$rhs) -> bool {
                self.compare(CmpOp::Le, $operand)
            }
            fn gt(&self, $other: &$rhs) -> bool {
                self.compare(CmpOp::Gt, $operand)
            }
            fn ge(&self, $other: &$rhs) -> bool {
                self.compare(CmpOp::Ge, $operand)
            }
        }
    };
}
proxy_comparison!(OrdSem, OrdSem, T, other, Cap(other));
proxy_comparison!(ColumnType, Ordered, Val<T>, other, *other);

macro_rules! reversed_comparison {
    ($($t:ty),+) => { $(
        $crate::capture::reversed_comparison!(@pair [] $t => $t);
    )+ };
    (@pair [$($generics:tt)*] $literal:ty => $t:ty) => {
        impl $($generics)* PartialEq<crate::capture::Val<$t>> for $literal {
            fn eq(&self, other: &crate::capture::Val<$t>) -> bool { other.eq(self) }
            #[expect(clippy::partialeq_ne_impl, reason = "records CmpOp::Ne directly instead of Not(Eq)")]
            fn ne(&self, other: &crate::capture::Val<$t>) -> bool { other.ne(self) }
        }
        impl $($generics)* PartialOrd<crate::capture::Val<$t>> for $literal {
            fn partial_cmp(&self, other: &crate::capture::Val<$t>) -> Option<std::cmp::Ordering> {
                other.partial_cmp(self).map(std::cmp::Ordering::reverse)
            }
            fn lt(&self, other: &crate::capture::Val<$t>) -> bool { other.gt(self) }
            fn le(&self, other: &crate::capture::Val<$t>) -> bool { other.ge(self) }
            fn gt(&self, other: &crate::capture::Val<$t>) -> bool { other.lt(self) }
            fn ge(&self, other: &crate::capture::Val<$t>) -> bool { other.le(self) }
        }
    };
}
pub(crate) use reversed_comparison;
reversed_comparison!(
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
    f32,
    f64,
    char,
    String,
    Vec<u8>
);
reversed_comparison!(@pair [] &str => String);
reversed_comparison!(@pair [] &[u8] => Vec<u8>);
reversed_comparison!(@pair [<const N: usize>] &[u8; N] => Vec<u8>);

macro_rules! scalar_proxy {
    ($($t:ty),+) => {$(
        impl IntoScalar for $t {
            fn into_scalar(self) -> Scalar { self.to_scalar() }
        }
    )+};
}
scalar_proxy!(i8, i16, i32, u8, u16, u32, f32, f64, char, Vec<u8>);

// Offer exactly one optional literal per column so bare None remains inferable.
// Text literals are borrowed, including Some("text").
macro_rules! literal_comparison {
    ($($col:ty => $rhs:ty),+ $(,)?) => {$(
        impl PartialEq<$rhs> for Val<$col> {
            fn eq(&self, other: &$rhs) -> bool { self.compare(CmpOp::Eq, Cap(other)) }
            #[expect(clippy::partialeq_ne_impl, reason = "records CmpOp::Ne directly instead of Not(Eq)")]
            fn ne(&self, other: &$rhs) -> bool { self.compare(CmpOp::Ne, Cap(other)) }
        }
        impl PartialOrd<$rhs> for Val<$col> {
            fn partial_cmp(&self, other: &$rhs) -> Option<Ordering> {
                if self.lt(other) { Some(Ordering::Less) }
                else if self.eq(other) { Some(Ordering::Equal) }
                else { Some(Ordering::Greater) }
            }
            fn lt(&self, other: &$rhs) -> bool { self.compare(CmpOp::Lt, Cap(other)) }
            fn le(&self, other: &$rhs) -> bool { self.compare(CmpOp::Le, Cap(other)) }
            fn gt(&self, other: &$rhs) -> bool { self.compare(CmpOp::Gt, Cap(other)) }
            fn ge(&self, other: &$rhs) -> bool { self.compare(CmpOp::Ge, Cap(other)) }
        }
    )+};
}
literal_comparison!(
    String => &str, String => String, Option<String> => Option<&str>,
    Vec<u8> => &[u8],
);
impl PartialEq<&Option<String>> for Val<Option<String>> {
    fn eq(&self, other: &&Option<String>) -> bool {
        self.compare(CmpOp::Eq, Cap(&other.as_deref()))
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, other: &&Option<String>) -> bool {
        self.compare(CmpOp::Ne, Cap(&other.as_deref()))
    }
}
impl<const N: usize> PartialEq<&[u8; N]> for Val<Vec<u8>> {
    fn eq(&self, other: &&[u8; N]) -> bool {
        self.compare(CmpOp::Eq, Cap(other))
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, other: &&[u8; N]) -> bool {
        self.compare(CmpOp::Ne, Cap(other))
    }
}
impl<const N: usize> PartialOrd<&[u8; N]> for Val<Vec<u8>> {
    fn partial_cmp(&self, other: &&[u8; N]) -> Option<Ordering> {
        if self.lt(other) {
            Some(Ordering::Less)
        } else if self.eq(other) {
            Some(Ordering::Equal)
        } else {
            Some(Ordering::Greater)
        }
    }
    fn lt(&self, other: &&[u8; N]) -> bool {
        self.compare(CmpOp::Lt, Cap(other))
    }
    fn le(&self, other: &&[u8; N]) -> bool {
        self.compare(CmpOp::Le, Cap(other))
    }
    fn gt(&self, other: &&[u8; N]) -> bool {
        self.compare(CmpOp::Gt, Cap(other))
    }
    fn ge(&self, other: &&[u8; N]) -> bool {
        self.compare(CmpOp::Ge, Cap(other))
    }
}

impl Val<String> {
    /// Whole-text, case-sensitive wildcard match. A separator confines * and ? to
    /// one component, and a complete ** component spans zero or more components.
    pub fn matches_pattern(self, pattern: &str, separator: Option<char>) -> bool {
        probe(|a| self.expr(a).matches_pattern(a, pattern, separator))
    }
    pub fn starts_with(self, prefix: &str) -> bool {
        probe(|a| self.expr(a).starts_with(a, prefix))
    }
    pub fn ends_with(self, suffix: &str) -> bool {
        probe(|a| self.expr(a).ends_with(a, suffix))
    }
    pub fn contains(self, needle: &str) -> bool {
        probe(|a| self.expr(a).contains(a, needle))
    }
    /// Tests whether at least `minimum` entries in `needles` occur in this text.
    /// Like `str::contains`, this is case sensitive and an empty needle always matches.
    /// Repeated needles contribute once per occurrence in the input.
    pub fn contains_at_least<N: AsRef<str>>(
        self,
        needles: impl IntoIterator<Item = N>,
        minimum: usize,
    ) -> bool {
        let terms = expression::capture_needles(needles);
        probe(|a| {
            let id = self.expr(a).resolve(a);
            Ex::new(expression::contains_at_least(a, id, terms, minimum))
        })
    }
    pub fn trim(self) -> Val<String> {
        build(|a| self.expr(a).trim(a))
    }
    pub fn to_lowercase(self) -> Val<String> {
        build(|a| self.expr(a).to_lowercase(a))
    }
    pub fn to_uppercase(self) -> Val<String> {
        build(|a| self.expr(a).to_uppercase(a))
    }
    pub fn icontains(self, needle: &str) -> bool {
        probe(|a| self.expr(a).icontains(a, needle))
    }
    pub fn istarts_with(self, prefix: &str) -> bool {
        probe(|a| self.expr(a).istarts_with(a, prefix))
    }
    pub fn iends_with(self, suffix: &str) -> bool {
        probe(|a| self.expr(a).iends_with(a, suffix))
    }
    pub fn ieq(self, other: &str) -> bool {
        probe(|a| self.expr(a).ieq(a, other))
    }
    /// Rust `str::len()` semantics: UTF-8 byte length (`"é".len() == 2`).
    pub fn len(self) -> Val<usize> {
        build(|a| self.expr(a).len(a))
    }
    pub fn is_empty(self) -> bool {
        probe(|a| self.expr(a).is_empty(a))
    }
    /// Rust `str::chars()` iterator proxy (`p.name.chars().count()`).
    pub fn chars(self) -> CharsVal {
        CharsVal { text: self }
    }
    pub fn as_str(self) -> Val<String> {
        self
    }
    pub fn to_string(self) -> Val<String> {
        self
    }
    pub fn to_owned(self) -> Val<String> {
        self
    }
}

/// Output accepted by [`Val::<Option<T>>::map`] (`Val<U>` or `bool`).
#[doc(hidden)]
pub trait OptionMapOut {
    type Inner: ColumnType;
    fn into_expr_id(self) -> ExprId;
}

impl<U: ColumnType> OptionMapOut for Val<U> {
    type Inner = U;
    fn into_expr_id(self) -> ExprId {
        self.id()
    }
}

impl OptionMapOut for bool {
    type Inner = bool;
    fn into_expr_id(self) -> ExprId {
        DRIVER.with_borrow_mut(|ctx| ctx.arena().intern(ExprNode::ConstBool(self)))
    }
}

impl<T: ColumnType> Val<Option<T>> {
    pub fn is_none(self) -> bool {
        probe(|a| self.expr(a).is_none(a))
    }
    pub fn is_some(self) -> bool {
        !self.is_none()
    }
    pub fn is_some_and<F: Fn(Val<T>) -> bool>(self, f: F) -> bool {
        self.is_some() && f(Val::new(self.id()))
    }
    pub fn is_none_or<F: Fn(Val<T>) -> bool>(self, f: F) -> bool {
        self.is_none() || f(Val::new(self.id()))
    }
    pub fn unwrap_or<V>(self, fallback: V) -> Val<T>
    where
        for<'c> Cap<'c, V>: Operand<T>,
    {
        build(|a| self.expr(a).unwrap_or(a, Cap(&fallback)))
    }
    pub fn unwrap_or_default(self) -> Val<T>
    where
        T: Default,
    {
        build(|a| self.expr(a).unwrap_or_default(a))
    }
    pub fn map<O: OptionMapOut, F: Fn(Val<T>) -> O>(self, f: F) -> Val<Option<O::Inner>> {
        if self.is_some() {
            Val::new(f(Val::new(self.id())).into_expr_id())
        } else {
            Val::new(driver_bind_param(Scalar::Null))
        }
    }
    pub fn and_then<U: ColumnType, F: Fn(Val<T>) -> Val<Option<U>>>(self, f: F) -> Val<Option<U>> {
        if self.is_some() {
            f(Val::new(self.id()))
        } else {
            Val::new(driver_bind_param(Scalar::Null))
        }
    }
}

macro_rules! val_vector_distance {
    ($recv:ty => $ret:ty) => {
        impl<const N: usize> Val<$recv> {
            /// Euclidean (L2) distance `sqrt(sum_i (a_i - b_i)^2)`.
            pub fn l2_distance<V>(self, target: V) -> Val<$ret>
            where
                for<'c> Cap<'c, V>: Operand<crate::value::Vector<N>>,
            {
                build(|a| self.expr(a).l2_distance(a, Cap(&target)))
            }

            /// Cosine distance `1 - (a · b) / (||a|| * ||b||)`, returning an error on zero-norm vectors.
            pub fn cosine_distance<V>(self, target: V) -> Val<$ret>
            where
                for<'c> Cap<'c, V>: Operand<crate::value::Vector<N>>,
            {
                build(|a| self.expr(a).cosine_distance(a, Cap(&target)))
            }

            /// Exact inner product `sum_i (a_i * b_i)`.
            pub fn inner_product<V>(self, target: V) -> Val<$ret>
            where
                for<'c> Cap<'c, V>: Operand<crate::value::Vector<N>>,
            {
                build(|a| self.expr(a).inner_product(a, Cap(&target)))
            }
        }
    };
}

val_vector_distance!(crate::value::Vector<N> => f64);
val_vector_distance!(Option<crate::value::Vector<N>> => Option<f64>);

impl<const N: usize> PartialEq<crate::value::Vector<N>> for Val<crate::value::Vector<N>> {
    fn eq(&self, other: &crate::value::Vector<N>) -> bool {
        self.compare(CmpOp::Eq, Cap(other))
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, other: &crate::value::Vector<N>) -> bool {
        self.compare(CmpOp::Ne, Cap(other))
    }
}

impl<const N: usize> PartialEq<Option<crate::value::Vector<N>>>
    for Val<Option<crate::value::Vector<N>>>
{
    fn eq(&self, other: &Option<crate::value::Vector<N>>) -> bool {
        self.compare(CmpOp::Eq, Cap(other))
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, other: &Option<crate::value::Vector<N>>) -> bool {
        self.compare(CmpOp::Ne, Cap(other))
    }
}

impl<const N: usize> PartialEq<Val<crate::value::Vector<N>>> for crate::value::Vector<N> {
    fn eq(&self, rhs: &Val<crate::value::Vector<N>>) -> bool {
        rhs.eq(self)
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, rhs: &Val<crate::value::Vector<N>>) -> bool {
        rhs.ne(self)
    }
}

impl<const N: usize> PartialEq<Val<Option<crate::value::Vector<N>>>>
    for Option<crate::value::Vector<N>>
{
    fn eq(&self, rhs: &Val<Option<crate::value::Vector<N>>>) -> bool {
        rhs.eq(self)
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, rhs: &Val<Option<crate::value::Vector<N>>>) -> bool {
        rhs.ne(self)
    }
}

impl<T: crate::entity::ArrayElem> Val<Vec<T>> {
    /// Tests whether this array contains `elem`.
    pub fn contains<V>(self, elem: V) -> bool
    where
        for<'c> Cap<'c, V>: Operand<T>,
    {
        probe(|a| self.expr(a).contains(a, Cap(&elem)))
    }

    /// Returns the number of elements in this array.
    pub fn len(self) -> Val<usize> {
        build(|a| self.expr(a).len(a))
    }

    /// Returns `true` when this array has zero elements (`self.len() == 0`).
    pub fn is_empty(self) -> bool {
        probe(|a| self.expr(a).is_empty(a))
    }

    /// Existential quantifier: `true` if at least one element satisfies `f`.
    pub fn any<F: Fn(Val<T>) -> bool>(self, f: F) -> bool {
        capture_array_quantifier(self, false, f)
    }

    /// Universal quantifier: `true` if every element satisfies `f` (vacuously `true` on `[]`).
    pub fn all<F: Fn(Val<T>) -> bool>(self, f: F) -> bool {
        capture_array_quantifier(self, true, f)
    }
}

impl<T: crate::entity::ArrayElem> PartialEq<Vec<T>> for Val<Vec<T>> {
    fn eq(&self, other: &Vec<T>) -> bool {
        self.compare(CmpOp::Eq, Cap(other))
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, other: &Vec<T>) -> bool {
        self.compare(CmpOp::Ne, Cap(other))
    }
}

impl<T: crate::entity::ArrayElem> PartialEq<&[T]> for Val<Vec<T>> {
    fn eq(&self, other: &&[T]) -> bool {
        self.compare(CmpOp::Eq, Cap(other))
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, other: &&[T]) -> bool {
        self.compare(CmpOp::Ne, Cap(other))
    }
}

impl<T: crate::entity::ArrayElem, const N: usize> PartialEq<&[T; N]> for Val<Vec<T>> {
    fn eq(&self, other: &&[T; N]) -> bool {
        self.compare(CmpOp::Eq, Cap(other))
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, other: &&[T; N]) -> bool {
        self.compare(CmpOp::Ne, Cap(other))
    }
}

impl PartialEq<&[&str]> for Val<Vec<String>> {
    fn eq(&self, other: &&[&str]) -> bool {
        self.compare(CmpOp::Eq, Cap(other))
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, other: &&[&str]) -> bool {
        self.compare(CmpOp::Ne, Cap(other))
    }
}

impl<const N: usize> PartialEq<&[&str; N]> for Val<Vec<String>> {
    fn eq(&self, other: &&[&str; N]) -> bool {
        self.compare(CmpOp::Eq, Cap(other))
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, other: &&[&str; N]) -> bool {
        self.compare(CmpOp::Ne, Cap(other))
    }
}

impl<T: crate::entity::ArrayElem> PartialEq<Option<Vec<T>>> for Val<Option<Vec<T>>> {
    fn eq(&self, other: &Option<Vec<T>>) -> bool {
        self.compare(CmpOp::Eq, Cap(other))
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, other: &Option<Vec<T>>) -> bool {
        self.compare(CmpOp::Ne, Cap(other))
    }
}

impl<T: crate::entity::ArrayElem> PartialEq<Val<Vec<T>>> for Vec<T> {
    fn eq(&self, rhs: &Val<Vec<T>>) -> bool {
        rhs.eq(self)
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, rhs: &Val<Vec<T>>) -> bool {
        rhs.ne(self)
    }
}

impl<T: crate::entity::ArrayElem> PartialEq<Val<Vec<T>>> for &[T] {
    fn eq(&self, rhs: &Val<Vec<T>>) -> bool {
        rhs.eq(self)
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, rhs: &Val<Vec<T>>) -> bool {
        rhs.ne(self)
    }
}

impl<T: crate::entity::ArrayElem, const N: usize> PartialEq<Val<Vec<T>>> for &[T; N] {
    fn eq(&self, rhs: &Val<Vec<T>>) -> bool {
        rhs.eq(self)
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, rhs: &Val<Vec<T>>) -> bool {
        rhs.ne(self)
    }
}

impl<T: crate::entity::ArrayElem> PartialEq<Val<Option<Vec<T>>>> for Option<Vec<T>> {
    fn eq(&self, rhs: &Val<Option<Vec<T>>>) -> bool {
        rhs.eq(self)
    }
    #[expect(
        clippy::partialeq_ne_impl,
        reason = "records CmpOp::Ne directly instead of Not(Eq)"
    )]
    fn ne(&self, rhs: &Val<Option<Vec<T>>>) -> bool {
        rhs.ne(self)
    }
}

#[doc(hidden)]
pub fn opt_struct_is_none(proxy: &impl QProxy, leaves: usize, witness: Option<usize>) -> bool {
    probe(|a| match proxy.checked_base() {
        Ok(base) => expression::opt_struct_is_none(a, base, leaves, witness),
        Err(error) => Ex::new(a.refuse(error)),
    })
}

#[doc(hidden)]
pub fn opt_struct_is_some_and<T: Queryable>(
    proxy: &impl QProxy,
    witness: Option<usize>,
    f: impl Fn(&T::Proxy) -> bool,
) -> bool {
    if opt_struct_is_none(proxy, T::LEAVES, witness) {
        return false;
    }
    let base = match proxy.checked_base() {
        Ok(base) => base,
        Err(error) => return probe(|a| Ex::new(a.refuse(error))),
    };
    let inner = DRIVER.with_borrow(|ctx| T::make_proxy_at(Probe(Some(&ctx.path)), base));
    f(&inner)
}

#[doc(hidden)]
pub fn opt_struct_is_none_or<T: Queryable>(
    proxy: &impl QProxy,
    witness: Option<usize>,
    f: impl Fn(&T::Proxy) -> bool,
) -> bool {
    if opt_struct_is_none(proxy, T::LEAVES, witness) {
        return true;
    }
    let base = match proxy.checked_base() {
        Ok(base) => base,
        Err(error) => return probe(|a| Ex::new(a.refuse(error))),
    };
    let inner = DRIVER.with_borrow(|ctx| T::make_proxy_at(Probe(Some(&ctx.path)), base));
    f(&inner)
}
