//! Runtime support for the explicit `q!` frontend.
//!
//! `q!(|p| ...)` reads the closure's syntax at compile time and expands to calls into this
//! module. Nothing here executes the user's code more than once and nothing probes: every
//! sub-expression is built into the same `PlanArena` the concolic frontend targets.
//!
//! The expansion is itself a closure `|p: &T::Proxy| -> Q<..>`. That is what lets `.query(..)`,
//! `.order_by(..)` and `.select(..)` take either frontend through one `Fn(&T::Proxy) -> R` bound
//! (see `query.rs`): the two frontends differ only in the closure's return type.
//!
//! Typing comes from ordinary Rust inference over `Ex<T>` (a typed handle to an arena node) and
//! `Operand<T>` (anything usable as a `T` value: another `Ex<T>`, or a captured Rust value).

#[doc(hidden)]
pub mod scoped;

use crate::ir::*;
use std::marker::PhantomData;

/// Typed handle to an expression node. `T` is the Rust type the expression evaluates to.
pub struct Ex<T> {
    pub id: ExprId,
    _m: PhantomData<fn() -> T>,
}
impl<T> Clone for Ex<T> {
    fn clone(&self) -> Self { *self }
}
impl<T> Copy for Ex<T> {}
impl<T> Ex<T> {
    pub fn new(id: ExprId) -> Self { Self { id, _m: PhantomData } }
    pub fn desc(self, _: &mut PlanArena) -> (Self, SortDir) { (self, SortDir::Desc) }
    pub fn asc(self, _: &mut PlanArena) -> (Self, SortDir) { (self, SortDir::Asc) }
}
impl<T: ColumnType> Ex<T> {
    /// Tests whether this column equals any supplied value, including `None` for null columns.
    /// An empty list matches no rows. The receiver must be a column.
    pub fn is_in(self, a: &mut PlanArena, values: impl AsRef<[T]>) -> Ex<bool> {
        let values = values.as_ref().iter().map(T::to_scalar).collect();
        Ex::new(crate::capture::in_set(a, self.id, values))
    }
}
impl<T: OrdSem> Ex<T> {
    /// Tests an inclusive range using the column's ordering.
    pub fn between(self, a: &mut PlanArena, lo: T, hi: T) -> Ex<bool>
    where
        for<'v> Cap<'v, T>: Operand<T>,
    {
        let lower = ops::ge(a, self, Cap(&lo));
        let upper = ops::le(a, self, Cap(&hi));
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
    fn integer_filter(&self, _field: FieldId, _op: CmpOp) -> Option<KnownFilter> { None }
}
impl<T> Operand<T> for Ex<T> {
    fn into_ex(self, _: &mut PlanArena) -> Ex<T> { self }
}
impl Operand<i64> for Cap<'_, i64> {
    fn integer_filter(&self, field: FieldId, op: CmpOp) -> Option<KnownFilter> {
        Some(KnownFilter::Signed(field, op, *self.0))
    }
    fn into_ex(self, a: &mut PlanArena) -> Ex<i64> { Ex::new(a.bind_param(Scalar::I64(*self.0))) }
}
impl Operand<u64> for Cap<'_, u64> {
    fn integer_filter(&self, field: FieldId, op: CmpOp) -> Option<KnownFilter> {
        Some(KnownFilter::Unsigned(field, op, *self.0))
    }
    fn into_ex(self, a: &mut PlanArena) -> Ex<u64> { Ex::new(a.bind_param(Scalar::U64(*self.0))) }
}
impl Operand<usize> for Cap<'_, usize> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<usize> {
        Ex::new(a.bind_param(self.0.to_scalar()))
    }
}
impl Operand<String> for Cap<'_, &str> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<String> {
        Ex::new(a.bind_param(Scalar::Str((*self.0).to_owned())))
    }
}
impl Operand<String> for Cap<'_, String> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<String> {
        Ex::new(a.bind_param(Scalar::Str(self.0.clone())))
    }
}
macro_rules! narrow_int_operand {
    ($($t:ty),+) => {$(
        impl Operand<$t> for Cap<'_, $t> {
            fn into_ex(self, a: &mut PlanArena) -> Ex<$t> { Ex::new(a.bind_param(Scalar::I64(*self.0 as i64))) }
            fn integer_filter(&self, field: FieldId, op: CmpOp) -> Option<KnownFilter> {
                Some(KnownFilter::Signed(field, op, *self.0 as i64))
            }
        }
        impl Operand<Option<$t>> for Cap<'_, Option<$t>> {
            fn into_ex(self, a: &mut PlanArena) -> Ex<Option<$t>> {
                Ex::new(a.bind_param(self.0.map_or(Scalar::Null, |v| Scalar::I64(v as i64))))
            }
        }
        impl OrdSem for $t {}
    )+};
}
narrow_int_operand!(i8, i16, i32, u8, u16, u32);
macro_rules! float_operand {
    ($($t:ty),+) => {$(
        impl Operand<$t> for Cap<'_, $t> {
            fn into_ex(self, a: &mut PlanArena) -> Ex<$t> { Ex::new(a.bind_param(Scalar::F64(Real(f64::from(*self.0))))) }
        }
        impl Operand<Option<$t>> for Cap<'_, Option<$t>> {
            fn into_ex(self, a: &mut PlanArena) -> Ex<Option<$t>> {
                Ex::new(a.bind_param(self.0.map_or(Scalar::Null, |v| Scalar::F64(Real(f64::from(v))))))
            }
        }
        impl OrdSem for $t {}
    )+};
}
float_operand!(f64, f32);
impl Operand<char> for Cap<'_, char> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<char> { Ex::new(a.bind_param(Scalar::Str(self.0.to_string()))) }
}
impl Operand<Option<char>> for Cap<'_, Option<char>> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Option<char>> {
        Ex::new(a.bind_param(self.0.map_or(Scalar::Null, |c| Scalar::Str(c.to_string()))))
    }
}
impl Operand<Vec<u8>> for Cap<'_, Vec<u8>> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Vec<u8>> { Ex::new(a.bind_param(Scalar::Bytes(self.0.clone()))) }
}
impl Operand<Vec<u8>> for Cap<'_, &[u8]> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Vec<u8>> { Ex::new(a.bind_param(Scalar::Bytes(self.0.to_vec()))) }
}
impl<const N: usize> Operand<Vec<u8>> for Cap<'_, &[u8; N]> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Vec<u8>> { Ex::new(a.bind_param(Scalar::Bytes(self.0.to_vec()))) }
}
impl Operand<Option<u64>> for Cap<'_, Option<u64>> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Option<u64>> {
        Ex::new(a.bind_param(self.0.map_or(Scalar::Null, Scalar::U64)))
    }
}
/// A captured `bool` is a structural constant, the same choice `.when()` makes.
impl Operand<bool> for Cap<'_, bool> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<bool> { Ex::new(a.intern(ExprNode::ConstBool(*self.0))) }
}
impl Operand<Option<i64>> for Cap<'_, Option<i64>> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Option<i64>> {
        Ex::new(a.bind_param(self.0.map_or(Scalar::Null, Scalar::I64)))
    }
}
impl Operand<Option<String>> for Cap<'_, Option<&str>> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Option<String>> {
        Ex::new(a.bind_param(self.0.map_or(Scalar::Null, |s| Scalar::Str(s.to_owned()))))
    }
}
impl Operand<Option<String>> for Cap<'_, Option<String>> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Option<String>> {
        Ex::new(a.bind_param(self.0.as_ref().map_or(Scalar::Null, |s| Scalar::Str(s.clone()))))
    }
}
impl Operand<Option<Vec<u8>>> for Cap<'_, Option<Vec<u8>>> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Option<Vec<u8>>> {
        Ex::new(a.bind_param(self.0.as_ref().map_or(Scalar::Null, |b| Scalar::Bytes(b.clone()))))
    }
}
impl Operand<Option<bool>> for Cap<'_, Option<bool>> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Option<bool>> {
        Ex::new(a.bind_param(self.0.map_or(Scalar::Null, Scalar::Bool)))
    }
}
impl Operand<Option<usize>> for Cap<'_, Option<usize>> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Option<usize>> {
        Ex::new(a.bind_param(self.0.map_or(Scalar::Null, |v| Scalar::U64(v as u64))))
    }
}
impl<E: crate::entity::QueryableEnum> Operand<Option<E>> for Cap<'_, Option<E>> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Option<E>> {
        Ex::new(a.bind_param(self.0.as_ref().map_or(Scalar::Null, |v| Scalar::Sym(v.to_sym()))))
    }
}

/// Equality semantics per type. Plain types compare directly; `Option<T>` uses the
/// two-valued null-safe nodes, exactly as the concolic `Val<Option<T>>` impls do.
pub trait EqSem: Sized {
    fn eq(a: &mut PlanArena, l: Ex<Self>, r: Ex<Self>) -> ExprId;
}
macro_rules! plain_eq {
    ($($t:ty),*) => {$(
        impl EqSem for $t {
            fn eq(a: &mut PlanArena, l: Ex<Self>, r: Ex<Self>) -> ExprId {
                a.intern(ExprNode::Cmp(CmpOp::Eq, l.id, r.id))
            }
        }
    )*};
}
plain_eq!(i64, u64, usize, String, i8, i16, i32, u8, u16, u32, char, Vec<u8>, f64, f32);
// Unit enums get `Operand` and `EqSem` from `#[derive(Queryable)]`.
impl EqSem for bool {
    fn eq(a: &mut PlanArena, l: Ex<bool>, r: Ex<bool>) -> ExprId {
        // (l && r) || (!l && !r), built from nodes that already exist.
        let both = a.mk_and(l.id, r.id);
        let (nl, nr) = (a.mk_negated(l.id), a.mk_negated(r.id));
        let neither = a.mk_and(nl, nr);
        mk_or(a, both, neither)
    }
}
impl<T> EqSem for Option<T> {
    fn eq(a: &mut PlanArena, l: Ex<Self>, r: Ex<Self>) -> ExprId {
        let is_null_param = |a: &PlanArena, id: ExprId| {
            matches!(a.node(id), ExprNode::Param(pid) if *a.param(*pid) == Scalar::Null)
        };
        if is_null_param(a, r.id) {
            a.intern(ExprNode::IsNull(l.id))
        } else if is_null_param(a, l.id) {
            a.intern(ExprNode::IsNull(r.id))
        } else {
            a.intern(ExprNode::EqNullable(l.id, r.id))
        }
    }
}

/// Types with a defined ordering. Unit enums get it from
/// `#[derive(Queryable)]` (declaration order).
pub trait OrdSem {}
impl OrdSem for i64 {}
impl OrdSem for u64 {}
impl OrdSem for usize {}

/// Types supporting checked addition, subtraction, multiplication, and division in the IR.
pub trait NumSem {}
impl NumSem for i64 {}

fn mk_or(a: &mut PlanArena, l: ExprId, r: ExprId) -> ExprId {
    a.mk_or(l, r)
}

/// What a `q!` closure returns: the built value, tagged so the query methods can tell it from the
/// `bool` / `Val` results of an unadorned closure.
pub struct Q<V>(pub V);
/// The result type of a predicate helper usable inside `q!` as `helper(p, args..)`.
pub type Pred = Q<Ex<bool>>;

/// Converts the root of a `q!` body into its built form.
pub trait QRoot {
    type Out;
    fn root(self, a: &mut PlanArena) -> Self::Out;
}
impl<T> QRoot for Ex<T> {
    type Out = Ex<T>;
    fn root(self, _: &mut PlanArena) -> Ex<T> { self }
}
/// `q!(|_p| val)`: a body that is only a captured constant value.
impl<T: ColumnType> QRoot for Cap<'_, T>
where
    for<'a> Cap<'a, T>: Operand<T>,
{
    type Out = Ex<T>;
    fn root(self, a: &mut PlanArena) -> Ex<T> { self.into_ex(a) }
}
impl QRoot for Cap<'_, &str> {
    type Out = Ex<String>;
    fn root(self, a: &mut PlanArena) -> Ex<String> { self.into_ex(a) }
}
impl QRoot for Cap<'_, &[u8]> {
    type Out = Ex<Vec<u8>>;
    fn root(self, a: &mut PlanArena) -> Ex<Vec<u8>> { self.into_ex(a) }
}
/// The direction in a `(p.price, SortDir::Desc)` sort key.
impl QRoot for SortDir {
    type Out = Self;
    fn root(self, _: &mut PlanArena) -> Self { self }
}
impl QRoot for Cap<'_, SortDir> {
    type Out = SortDir;
    fn root(self, _: &mut PlanArena) -> SortDir { *self.0 }
}
macro_rules! tuple_qroot {
    ($($t:ident . $i:tt),+) => {
        impl<$($t: QRoot),+> QRoot for ($($t,)+) {
            type Out = ($($t::Out,)+);
            fn root(self, a: &mut PlanArena) -> Self::Out { ($(self.$i.root(a),)+) }
        }
    };
}
tuple_qroot!(A.0, B.1);
tuple_qroot!(A.0, B.1, C.2);
tuple_qroot!(A.0, B.1, C.2, D.3);
tuple_qroot!(A.0, B.1, C.2, D.3, E.4);
tuple_qroot!(A.0, B.1, C.2, D.3, E.4, F.5);

/// A projection built by `q!`: one expression, a tuple of up to six, or a
/// `#[derive(Projection)]` struct whose fields are expressions.
pub trait ProjectionLiteral { type Shape; }

pub trait ExShape {
    #[doc(hidden)]
    fn single_id(&self) -> Option<ExprId> { None }
    type Out: FromRow;
    fn ids(&self) -> Vec<ExprId>;
}
impl<A: ColumnType> ExShape for Ex<A> {
    fn single_id(&self) -> Option<ExprId> { Some(self.id) }
    type Out = A;
    fn ids(&self) -> Vec<ExprId> { vec![self.id] }
}
macro_rules! tuple_ex_shape {
    ($($t:ident . $i:tt),+) => {
        impl<$($t: ColumnType),+> ExShape for ($(Ex<$t>,)+) {
            type Out = ($($t,)+);
            fn ids(&self) -> Vec<ExprId> { vec![$(self.$i.id),+] }
        }
    };
}
tuple_ex_shape!(A.0, B.1);
tuple_ex_shape!(A.0, B.1, C.2);
tuple_ex_shape!(A.0, B.1, C.2, D.3);
tuple_ex_shape!(A.0, B.1, C.2, D.3, E.4);
tuple_ex_shape!(A.0, B.1, C.2, D.3, E.4, F.5);

/// Sort keys built by `q!`: `p.id`, `(p.price, SortDir::Desc)`, or a tuple of two or three of those.
pub trait ExSortKey {
    fn spec(self) -> SortSpec;
}
impl<T> ExSortKey for Ex<T> {
    fn spec(self) -> SortSpec { SortSpec { expr: self.id, dir: SortDir::Asc } }
}
impl<T> ExSortKey for (Ex<T>, SortDir) {
    fn spec(self) -> SortSpec { SortSpec { expr: self.0.id, dir: self.1 } }
}
pub trait ExSortKeys {
    fn specs(self) -> Vec<SortSpec>;
}
impl<T> ExSortKeys for Ex<T> {
    fn specs(self) -> Vec<SortSpec> { vec![self.spec()] }
}
impl<T> ExSortKeys for (Ex<T>, SortDir) {
    fn specs(self) -> Vec<SortSpec> { vec![self.spec()] }
}
impl<K1: ExSortKey, K2: ExSortKey> ExSortKeys for (K1, K2) {
    fn specs(self) -> Vec<SortSpec> { vec![self.0.spec(), self.1.spec()] }
}
impl<K1: ExSortKey, K2: ExSortKey, K3: ExSortKey> ExSortKeys for (K1, K2, K3) {
    fn specs(self) -> Vec<SortSpec> { vec![self.0.spec(), self.1.spec(), self.2.spec()] }
}

/// The typed column accessors for the proxy a `q!` closure received.
pub fn fields_of<P: QProxy>(_: &P) -> P::Fields {
    P::fields()
}
/// The arena lent to a `q!` closure for the duration of its single call.
pub fn with_arena<P: QProxy, R>(p: &P, f: impl FnOnce(&mut PlanArena) -> R) -> R {
    p.with_ctx(|ctx| f(&mut ctx.arena()))
}

// Flat proxies have no slot for a context. Scope one to the synchronous capture call,
// restoring the outer context even when an inner capture unwinds.
thread_local! {
    static FLAT_CTX: std::cell::RefCell<Option<std::rc::Rc<ProxyCtx>>> = const { std::cell::RefCell::new(None) };
}
pub(crate) fn flat_ctx<R>(f: impl FnOnce(&ProxyCtx) -> R) -> R {
    let ctx = FLAT_CTX.with(|slot| slot.borrow().clone()).expect("a flat query capture is active");
    f(&ctx)
}

// Plain scalar/tuple probes have no explicit arena, while an initial explicit call
// (including a nested one) has a context scoped to that call.
pub(crate) fn initial_schema<P: QProxy>(p: &P) -> Option<&'static crate::entity::Schema> {
    if P::FLAT {
        FLAT_CTX.with_borrow(|ctx| ctx.as_ref().and_then(|ctx| ctx.initial_schema()))
    } else {
        p.with_ctx(|ctx| ctx.initial_schema())
    }
}

/// Flat proxies use a scoped context. Derived proxies own the context for this call.
fn with_proxy<T: Queryable, R>(arena: PlanArena, f: impl FnOnce(&T::Proxy, &ProxyCtx) -> R) -> R {
    if T::Proxy::FLAT {
        struct Restore(Option<std::rc::Rc<ProxyCtx>>);
        impl Drop for Restore {
            fn drop(&mut self) { FLAT_CTX.with(|slot| slot.replace(self.0.take())); }
        }
        let ctx = std::rc::Rc::new(ProxyCtx::new(arena));
        let _restore = Restore(FLAT_CTX.with(|slot| slot.replace(Some(ctx.clone()))));
        return f(&T::inert_proxy(PlanArena::default()), &ctx);
    }
    let proxy = T::inert_proxy(arena);
    proxy.with_ctx(|ctx| f(&proxy, ctx))
}

/// Runs a macro closure once against the destination arena.
pub fn run_explicit<T: Queryable, V>(arena: &mut PlanArena, f: impl FnOnce(&T::Proxy) -> Q<V>) -> V {
    with_proxy::<T, _>(std::mem::take(arena), |p, ctx| {
        let out = f(p).0;
        *arena = ctx.take_arena();
        out
    })
}

#[doc(hidden)]
pub use crate::ir::KnownFilter;

#[derive(Clone, Copy)]
pub(crate) enum KnownExpr { Field(FieldId), Compare(KnownFilter) }
impl KnownExpr {
    pub(crate) fn root(self) -> ExprId {
        // The first expression in an empty arena has either one field node or field, parameter, comparison.
        match self { Self::Field(_) => ExprId(0), Self::Compare(_) => ExprId(2) }
    }
    pub(crate) fn lower(self, a: &mut PlanArena) -> ExprId {
        match self { Self::Field(f) => a.intern(ExprNode::Field(f)), Self::Compare(p) => p.lower(a) }
    }
}

#[doc(hidden)]
pub fn direct_field<P: QProxy, C>(p: &P, path: &[&str], lower: impl FnOnce(&mut PlanArena) -> Ex<C>) -> Q<Ex<C>> {
    p.with_ctx(|ctx| {
        if let Some(field) = P::direct_field(path) {
            let expr = KnownExpr::Field(field);
            if ctx.defer(expr) { return Q(Ex::new(expr.root())); }
        }
        Q(lower(&mut ctx.arena()))
    })
}

#[doc(hidden)]
pub fn direct_compare<P: QProxy, C, V: Operand<C>>(
    p: &P, path: &[&str], op: CmpOp, value: V, field_expr: impl FnOnce(&mut PlanArena) -> Ex<C>,
    lower: impl FnOnce(&mut PlanArena, Ex<C>, V) -> Ex<bool>,
) -> Q<Ex<bool>> {
    p.with_ctx(|ctx| {
        if let Some(expr) = P::direct_field(path).and_then(|f| value.integer_filter(f, op)).map(KnownExpr::Compare) {
            if ctx.defer(expr) { return Q(Ex::new(expr.root())); }
        }
        let mut a = ctx.arena();
        let field = field_expr(&mut a);
        Q(lower(&mut a, field, value))
    })
}

/// Capture one explicit expression. An embedded helper materializes its pending root when
/// the enclosing expression next asks for the arena, preserving ordinary expression IDs.
pub(crate) fn initial<T: Queryable, V, R>(
    f: impl FnOnce(&T::Proxy) -> Q<V>, finish: impl FnOnce(V, &ProxyCtx) -> R,
) -> R {
    with_proxy::<T, _>(PlanArena::default(), |p, ctx| {
        ctx.begin(T::schema());
        finish(f(p).0, ctx)
    })
}

/// The functions `q!` expands operators into.
pub mod ops {
    use super::*;

    pub fn and(a: &mut PlanArena, l: impl Operand<bool>, r: impl Operand<bool>) -> Ex<bool> {
        let (l, r) = (l.into_ex(a), r.into_ex(a));
        Ex::new(a.mk_and(l.id, r.id))
    }
    pub fn or(a: &mut PlanArena, l: impl Operand<bool>, r: impl Operand<bool>) -> Ex<bool> {
        let (l, r) = (l.into_ex(a), r.into_ex(a));
        Ex::new(mk_or(a, l.id, r.id))
    }
    pub fn not(a: &mut PlanArena, x: impl Operand<bool>) -> Ex<bool> {
        let x = x.into_ex(a);
        Ex::new(a.mk_negated(x.id))
    }
    pub fn eq<T: EqSem>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<bool> {
        let (l, r) = (l.into_ex(a), r.into_ex(a));
        Ex::new(T::eq(a, l, r))
    }
    pub fn ne<T: EqSem>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<bool> {
        let e = eq(a, l, r);
        Ex::new(a.mk_negated(e.id))
    }
    fn ord<T: OrdSem>(a: &mut PlanArena, op: CmpOp, l: impl Operand<T>, r: impl Operand<T>) -> Ex<bool> {
        let (l, r) = (l.into_ex(a), r.into_ex(a));
        Ex::new(a.intern(ExprNode::Cmp(op, l.id, r.id)))
    }
    pub fn lt<T: OrdSem>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<bool> { ord(a, CmpOp::Lt, l, r) }
    pub fn le<T: OrdSem>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<bool> { ord(a, CmpOp::Le, l, r) }
    pub fn gt<T: OrdSem>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<bool> { ord(a, CmpOp::Gt, l, r) }
    pub fn ge<T: OrdSem>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<bool> { ord(a, CmpOp::Ge, l, r) }

    fn arith<T: NumSem>(a: &mut PlanArena, op: ArithOp, l: impl Operand<T>, r: impl Operand<T>) -> Ex<T> {
        let (l, r) = (l.into_ex(a), r.into_ex(a));
        Ex::new(a.intern(ExprNode::Arith(op, l.id, r.id)))
    }
    pub fn add<T: NumSem>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<T> { arith(a, ArithOp::Add, l, r) }
    pub fn sub<T: NumSem>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<T> { arith(a, ArithOp::Sub, l, r) }
    pub fn mul<T: NumSem>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<T> { arith(a, ArithOp::Mul, l, r) }
    pub fn div<T: NumSem>(a: &mut PlanArena, l: impl Operand<T>, r: impl Operand<T>) -> Ex<T> { arith(a, ArithOp::Div, l, r) }

    /// Pins an operand to an `Ex<V>` (the `else` value of an `if` / `match`).
    pub fn value<V>(a: &mut PlanArena, x: impl Operand<V>) -> Ex<V> { x.into_ex(a) }

    /// `if c { t } else { e }` and one `match` arm. Lowered to `ExprNode::CaseWhen`; when `e` is
    /// already a CASE (an `else if`, or the remaining arms of a `match`) its arms are appended, so
    /// a chain becomes one `CASE WHEN .. WHEN .. ELSE .. END` evaluated top to bottom.
    pub fn case<V>(a: &mut PlanArena, c: impl Operand<bool>, t: impl Operand<V>, e: impl Operand<V>) -> Ex<V> {
        let (c, t, e) = (c.into_ex(a), t.into_ex(a), e.into_ex(a));
        let (mut arms, else_expr) = match a.node(e.id) {
            ExprNode::CaseWhen { arms, else_expr } => (arms.clone(), *else_expr),
            _ => (Vec::new(), e.id),
        };
        arms.insert(0, (c.id, t.id));
        Ex::new(a.intern(ExprNode::CaseWhen { arms, else_expr }))
    }

    /// Never called: gives rustc a real `match` over the scrutinee's Rust type, so a `match` inside
    /// `q!` gets the ordinary exhaustiveness and unknown-variant errors.
    pub fn match_check<E>(_: &Ex<E>, _: impl Fn(E)) {}
    /// Stand-in for an arm guard inside `match_check` (a guarded arm must not count as exhaustive).
    pub fn guard() -> bool { true }
}

// Methods callable on row-dependent expressions inside `q!`. The macro forwards
// `recv.method(args)` as `recv.method(arena, args)`, so this list is the extension point.
impl Ex<String> {
    pub fn matches_pattern(self, a: &mut PlanArena, pattern: &str, separator: Option<char>) -> Ex<bool> {
        let pid = a.alloc_param_id(Scalar::Str(pattern.to_owned()));
        Ex::new(a.intern(ExprNode::Matches(self.id, pid, separator)))
    }
    pub fn starts_with(self, a: &mut PlanArena, prefix: &str) -> Ex<bool> {
        let pid = a.alloc_param_id(Scalar::Str(prefix.to_owned()));
        Ex::new(a.intern(ExprNode::StartsWith(self.id, pid)))
    }
    pub fn contains(self, a: &mut PlanArena, needle: &str) -> Ex<bool> {
        let pid = a.alloc_param_id(Scalar::Str(needle.to_owned()));
        Ex::new(a.intern(ExprNode::Contains(self.id, pid)))
    }
    /// Tests whether at least `minimum` entries in `needles` occur in this text.
    pub fn contains_at_least<N: AsRef<str>>(
        self,
        a: &mut PlanArena,
        needles: impl IntoIterator<Item = N>,
        minimum: usize,
    ) -> Ex<bool> {
        let needles = crate::capture::capture_needles(needles);
        Ex::new(crate::capture::contains_at_least(a, self.id, needles, minimum))
    }
    pub fn trim(self, a: &mut PlanArena) -> Ex<String> {
        Ex::new(a.intern(ExprNode::Trim(self.id)))
    }
    /// Returns the UTF-8 byte length.
    pub fn len(self, a: &mut PlanArena) -> Ex<usize> {
        Ex::new(a.intern(ExprNode::ByteLen(self.id)))
    }
    pub fn is_empty(self, a: &mut PlanArena) -> Ex<bool> {
        let len = self.len(a);
        ops::eq(a, len, Cap(&0usize))
    }
    /// Exposes `chars().count()` as a count of Unicode scalar values.
    pub fn chars(self, _: &mut PlanArena) -> ExChars {
        ExChars(self.id)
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
pub struct ExChars(ExprId);

impl ExChars {
    pub fn count(self, a: &mut PlanArena) -> Ex<usize> {
        Ex::new(a.intern(ExprNode::CharCount(self.0)))
    }
}
impl<T> Ex<Option<T>> {
    pub fn is_none(self, a: &mut PlanArena) -> Ex<bool> {
        Ex::new(a.intern(ExprNode::IsNull(self.id)))
    }
    pub fn is_some(self, a: &mut PlanArena) -> Ex<bool> {
        Ex::new(a.intern(ExprNode::IsNotNull(self.id)))
    }
    pub fn unwrap_or<'v, V>(self, a: &mut PlanArena, fallback: V) -> Ex<T>
    where
        V: 'v,
        for<'c> Cap<'c, V>: Operand<T>,
    {
        let fb = Cap(&fallback).into_ex(a);
        Ex::new(a.intern(ExprNode::Coalesce(self.id, fb.id)))
    }
}
