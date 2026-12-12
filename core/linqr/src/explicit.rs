//! Runtime support for the explicit `q!` frontend.
//!
//! `q!(|p| ...)` reads the closure's syntax at compile time and expands to calls into this
//! module and the shared expression operations. Nothing here executes the user's code more than once and nothing probes: every
//! sub-expression is built into the same `PlanArena` the concolic frontend targets.
//!
//! The expansion is itself a closure `|p: &T::Proxy| -> Q<..>`. That is what lets `.query(..)`,
//! `.order_by(..)` and `.select(..)` take either frontend through one `Fn(&T::Proxy) -> R` bound
//! (see `query.rs`): the two frontends differ only in the closure's return type.
//!
//! Both frontends use the same typed expressions. Rust infers types from `Ex<T>` (a typed handle to an arena node) and
//! `Operand<T>` (anything usable as a `T` value: another `Ex<T>`, or a captured Rust value).

#[doc(hidden)]
pub mod scoped;

use crate::ir::*;
pub use crate::expression::{Cap, Ex, Operand};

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

/// Never called: gives rustc a real `match` over the scrutinee's Rust type, so a `match` inside
/// `q!` gets the ordinary exhaustiveness and unknown-variant errors.
pub fn match_check<E>(_: &Ex<E>, _: impl Fn(E)) {}
/// Stand-in for an arm guard inside `match_check` (a guarded arm must not count as exhaustive).
pub fn guard() -> bool { true }
