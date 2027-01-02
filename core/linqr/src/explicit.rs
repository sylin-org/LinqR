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

use crate::capture::Owner;
use crate::entity::ProxyCtx;
pub use crate::expression::{Cap, Ex, Operand};
use crate::ir::*;
use std::cell::{Cell, RefCell, RefMut};
use std::rc::Rc;

/// What a `q!` closure returns: the built value, tagged so the query methods can tell it from the
/// `bool` / `Val` results of an unadorned closure.
pub struct Q<V>(pub V);
/// The result type of a predicate helper usable inside `q!` as `helper(p, args..)`.
pub type Pred = Q<Ex<bool>>;

// Keep the original stages and bound values when a captured condition starts
// a query. Only an embedded condition needs to import a Boolean expression.
#[doc(hidden)]
pub struct Test<'a, T: Queryable> {
    rule: &'a Rule<T>,
    input: Result<ProxyCtx, CaptureError>,
}

impl<'a, T: Queryable> Test<'a, T> {
    pub(crate) fn new(rule: &'a Rule<T>, row: &T::Proxy) -> Self {
        Self {
            rule,
            input: row.checked_base().map(ProxyCtx::with_field_base),
        }
    }

    fn resolve(self) -> Result<(&'a Rule<T>, u16), CaptureError> {
        Ok((self.rule, self.input?.checked_base()?))
    }

    fn at_root(f: impl Fn(&T::Proxy) -> Self) -> Result<&'a Rule<T>, CaptureError> {
        match crate::capture::capture_direct::<T, _>(|proxy| f(proxy).resolve())? {
            (rule, 0) => Ok(rule),
            _ => Err(CaptureError::InvalidReference),
        }
    }

    fn import(arena: &mut PlanArena, input: Result<(&Rule<T>, u16), CaptureError>) -> ExprId {
        match input.and_then(|(rule, base)| Ok(rule.prepare()?.import_predicate(arena, base))) {
            Ok(id) => id,
            Err(error) => arena.refuse(error),
        }
    }
}

impl<T: Queryable> crate::query::IntoFilter<T> for Test<'_, T> {
    const SHAREABLE: bool = true;

    fn start(f: impl Fn(&T::Proxy) -> Self) -> Rule<T> {
        match Self::at_root(f) {
            Ok(rule) => rule.clone(),
            Err(error) => {
                let mut refused = Rule::empty();
                refused.logical.data_mut().arena.refuse(error);
                refused
            }
        }
    }

    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId {
        Self::import(arena, Self::at_root(f).map(|rule| (rule, 0)))
    }
}

impl<T: Queryable> QRoot for Test<'_, T> {
    type Out = Ex<bool>;
    fn root(self, arena: &mut PlanArena) -> Ex<bool> {
        Ex::new(Self::import(arena, self.resolve()))
    }
}

impl QRoot for Pred {
    type Out = Ex<bool>;
    fn root(self, _: &mut PlanArena) -> Ex<bool> {
        self.0
    }
}

/// Converts the root of a `q!` body into its built form.
pub trait QRoot {
    type Out;
    fn root(self, a: &mut PlanArena) -> Self::Out;
    /// Only a single leaf can use the deferred direct-field representation.
    #[doc(hidden)]
    fn direct(_id: ExprId) -> Option<Self>
    where
        Self: Sized,
    {
        None
    }
}
impl<T> QRoot for Ex<T> {
    type Out = Ex<T>;
    fn direct(id: ExprId) -> Option<Self> {
        Some(Ex::new(id))
    }
    fn root(self, _: &mut PlanArena) -> Ex<T> {
        self
    }
}
/// `q!(|_p| val)`: a body that is only a captured constant value.
impl<T: ColumnType> QRoot for Cap<'_, T>
where
    for<'a> Cap<'a, T>: Operand<T>,
{
    type Out = Ex<T>;
    fn root(self, a: &mut PlanArena) -> Ex<T> {
        self.into_ex(a)
    }
}
impl QRoot for Cap<'_, &str> {
    type Out = Ex<String>;
    fn root(self, a: &mut PlanArena) -> Ex<String> {
        self.into_ex(a)
    }
}
impl QRoot for Cap<'_, &[u8]> {
    type Out = Ex<Vec<u8>>;
    fn root(self, a: &mut PlanArena) -> Ex<Vec<u8>> {
        self.into_ex(a)
    }
}
/// The direction in a `(p.price, SortDir::Desc)` sort key.
impl QRoot for SortDir {
    type Out = Self;
    fn root(self, _: &mut PlanArena) -> Self {
        self
    }
}
impl QRoot for Cap<'_, SortDir> {
    type Out = SortDir;
    fn root(self, _: &mut PlanArena) -> SortDir {
        *self.0
    }
}
macro_rules! tuple_qroot {
    ($($t:ident . $i:tt),+) => {
        impl<$($t: QRoot),+> QRoot for ($($t,)+) {
            type Out = ($($t::Out,)+);
            fn root(self, a: &mut PlanArena) -> Self::Out { ($(self.$i.root(a),)+) }
        }
    };
}
tuple_qroot!(A.0);
tuple_qroot!(A.0, B.1);
tuple_qroot!(A.0, B.1, C.2);
tuple_qroot!(A.0, B.1, C.2, D.3);
tuple_qroot!(A.0, B.1, C.2, D.3, E.4);
tuple_qroot!(A.0, B.1, C.2, D.3, E.4, F.5);
tuple_qroot!(A.0, B.1, C.2, D.3, E.4, F.5, G.6);
tuple_qroot!(A.0, B.1, C.2, D.3, E.4, F.5, G.6, H.7);

/// A projection built by `q!`: one expression, a tuple of up to eight, or a
/// `#[derive(Projection)]` struct whose fields are expressions.
pub trait ProjectionLiteral {
    type Shape;
}

pub trait ExShape {
    #[doc(hidden)]
    fn first(&self, a: &mut PlanArena) -> ExprId {
        self.ids(a)[0]
    }
    #[doc(hidden)]
    fn pending(&self, _ctx: &Capture) -> Option<KnownExpr> {
        None
    }
    type Out: FromRow;
    fn ids(&self, a: &mut PlanArena) -> Vec<ExprId>;
}
impl<A: ColumnType> ExShape for Ex<A> {
    fn first(&self, a: &mut PlanArena) -> ExprId {
        self.resolve(a)
    }
    fn pending(&self, ctx: &Capture) -> Option<KnownExpr> {
        (*self).pending(ctx)
    }
    type Out = A;
    fn ids(&self, a: &mut PlanArena) -> Vec<ExprId> {
        vec![self.resolve(a)]
    }
}
macro_rules! tuple_ex_shape {
    ($($t:ident . $i:tt),+) => {
        impl<$($t: ColumnType),+> ExShape for ($(Ex<$t>,)+) {
            type Out = ($($t,)+);
            fn ids(&self, a: &mut PlanArena) -> Vec<ExprId> { vec![$(self.$i.resolve(a)),+] }
        }
    };
}
tuple_ex_shape!(A.0, B.1);
tuple_ex_shape!(A.0, B.1, C.2);
tuple_ex_shape!(A.0, B.1, C.2, D.3);
tuple_ex_shape!(A.0, B.1, C.2, D.3, E.4);
tuple_ex_shape!(A.0, B.1, C.2, D.3, E.4, F.5);
tuple_ex_shape!(A.0, B.1, C.2, D.3, E.4, F.5, G.6);
tuple_ex_shape!(A.0, B.1, C.2, D.3, E.4, F.5, G.6, H.7);

/// Sort keys built by `q!`: `p.id`, `(p.price, SortDir::Desc)`, or a tuple of up to eight of those.
pub trait ExSortKey {
    fn spec(self, a: &mut PlanArena) -> SortSpec;
}
impl<T: ColumnType> ExSortKey for Ex<T> {
    fn spec(self, a: &mut PlanArena) -> SortSpec {
        SortSpec {
            expr: self.resolve(a),
            dir: SortDir::Asc,
        }
    }
}
impl<T: ColumnType> ExSortKey for (Ex<T>, SortDir) {
    fn spec(self, a: &mut PlanArena) -> SortSpec {
        SortSpec {
            expr: self.0.resolve(a),
            dir: self.1,
        }
    }
}
pub trait ExSortKeys {
    fn specs(self, a: &mut PlanArena) -> Vec<SortSpec>;
}
// A runtime list of schema keys is one sort, just like a tuple of typed expressions.
impl ExSortKeys for &[(FieldId, SortDir)] {
    fn specs(self, a: &mut PlanArena) -> Vec<SortSpec> {
        self.iter()
            .map(|&(field, dir)| SortSpec {
                expr: a.intern(ExprNode::Field(field)),
                dir,
            })
            .collect()
    }
}
impl<T: ColumnType> ExSortKeys for Ex<T> {
    fn specs(self, a: &mut PlanArena) -> Vec<SortSpec> {
        vec![self.spec(a)]
    }
}
impl<T: ColumnType> ExSortKeys for (Ex<T>, SortDir) {
    fn specs(self, a: &mut PlanArena) -> Vec<SortSpec> {
        vec![self.spec(a)]
    }
}
macro_rules! tuple_ex_sort_keys {
    ($($k:ident . $i:tt),+) => {
        impl<$($k: ExSortKey),+> ExSortKeys for ($($k,)+) {
            fn specs(self, a: &mut PlanArena) -> Vec<SortSpec> {
                vec![$(self.$i.spec(a)),+]
            }
        }
    };
}
tuple_ex_sort_keys!(K1.0);
tuple_ex_sort_keys!(K1.0, K2.1);
tuple_ex_sort_keys!(K1.0, K2.1, K3.2);
tuple_ex_sort_keys!(K1.0, K2.1, K3.2, K4.3);
tuple_ex_sort_keys!(K1.0, K2.1, K3.2, K4.3, K5.4);
tuple_ex_sort_keys!(K1.0, K2.1, K3.2, K4.3, K5.4, K6.5);
tuple_ex_sort_keys!(K1.0, K2.1, K3.2, K4.3, K5.4, K6.5, K7.6);
tuple_ex_sort_keys!(K1.0, K2.1, K3.2, K4.3, K5.4, K6.5, K7.6, K8.7);

/// One explicit invocation owns one arena, including all the inputs of a join.
/// Field handles carry only their capture identity and position in that schema.
#[doc(hidden)]
#[derive(Default)]
pub struct Capture {
    owner: Owner,
    arena: RefCell<PlanArena>,
    initial: Cell<Option<&'static Schema>>,
    pending: Cell<Option<KnownExpr>>,
    error: Cell<Option<CaptureError>>,
}

impl Capture {
    fn defer(&self, expr: KnownExpr) -> bool {
        if self.initial.get().is_none() || self.pending.get().is_some() {
            return false;
        }
        self.pending.set(Some(expr));
        true
    }
    pub(crate) fn pending<T: ColumnType>(&self) -> Option<KnownExpr> {
        if self.error.get().is_some() {
            return None;
        }
        let expr = self.pending.get()?;
        let kind = match expr {
            KnownExpr::Field(f) => {
                self.initial
                    .get()?
                    .columns
                    .get(f.0 as usize)?
                    .value_type()
                    .kind
            }
            _ => ValueKind::Bool,
        };
        (T::COL.kind(T::VARIANTS) == kind).then_some(expr)
    }
    fn arena(&self) -> RefMut<'_, PlanArena> {
        let mut arena = self.arena.borrow_mut();
        if let Some(schema) = self.initial.take() {
            *arena = PlanArena::for_schema(schema);
            if let Some(expr) = self.pending.take() {
                let id = expr.lower(&mut arena);
                debug_assert_eq!(id, expr.root());
            }
        }
        if let Some(error) = self.error.take() {
            arena.refuse(error);
        }
        arena
    }
    pub(crate) fn take_arena(&self) -> PlanArena {
        std::mem::take(&mut *self.arena())
    }
}

thread_local! {
    static ACTIVE: RefCell<Option<Rc<Capture>>> = const { RefCell::new(None) };
}

fn with_proxy<T: Queryable, R>(arena: PlanArena, f: impl FnOnce(&T::Proxy, &Capture) -> R) -> R {
    struct Restore(Option<Rc<Capture>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ACTIVE.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _scope = Owner::enter();
    let ctx = Rc::new(Capture {
        owner: Owner::current(),
        arena: RefCell::new(arena),
        ..Capture::default()
    });
    let _restore = Restore(ACTIVE.with(|slot| slot.replace(Some(ctx.clone()))));
    f(&T::make_proxy(Default::default()), &ctx)
}

// Check every input, including secondary inputs that only supply column accessors.
// A helper may already be borrowing the arena, so record a refusal independently.
fn base<P: QProxy>(p: &P) -> Option<u16> {
    let error = match p.checked_base() {
        Ok(base) => return Some(base),
        Err(error) => error,
    };
    ACTIVE.with_borrow(|slot| {
        if let Some(ctx) = slot.as_ref().filter(|ctx| ctx.owner.check().is_ok())
            && ctx.error.get().is_none()
        {
            ctx.error.set(Some(error));
        }
    });
    None
}

/// The typed column accessors for a proxy passed to a `q!` closure.
pub fn fields_of<P: QProxy>(p: &P) -> P::Fields {
    P::fields_at(base(p).unwrap_or_default())
}

fn with_context<P: QProxy, R>(p: &P, f: impl FnOnce(&Capture, u16) -> R) -> R {
    let ctx = ACTIVE.with_borrow(Clone::clone);
    if let Some(ctx) = ctx.filter(|ctx| ctx.owner.check().is_ok())
        && let Some(base) = base(p)
    {
        return f(&ctx, base);
    }
    // A foreign helper must never borrow an enclosing arena or return a local handle.
    let _scope = Owner::enter();
    f(&Capture::default(), 0)
}

#[doc(hidden)]
pub fn with_input<P: QProxy, R>(p: &P, f: impl FnOnce(&mut PlanArena, u16) -> R) -> R {
    with_context(p, |ctx, base| f(&mut ctx.arena(), base))
}

/// The arena lent to a `q!` closure for the duration of its single call.
pub fn with_arena<P: QProxy, R>(p: &P, f: impl FnOnce(&mut PlanArena) -> R) -> R {
    with_input(p, |a, _| f(a))
}

/// Runs a macro closure once against the destination arena.
pub(crate) fn run_explicit<T: Queryable, V, R>(
    arena: &mut PlanArena,
    f: impl FnOnce(&T::Proxy) -> Q<V>,
    finish: impl FnOnce(V, &mut PlanArena) -> R,
) -> R {
    struct RestoreArena<'a> {
        dest: &'a mut PlanArena,
        ctx: &'a Capture,
    }
    impl Drop for RestoreArena<'_> {
        fn drop(&mut self) {
            *self.dest = self.ctx.take_arena();
        }
    }
    with_proxy::<T, _>(std::mem::take(arena), |p, ctx| {
        let out = {
            let _restore = RestoreArena { dest: arena, ctx };
            f(p).0
        };
        finish(out, arena)
    })
}

pub(crate) use crate::ir::KnownExpr;

#[doc(hidden)]
pub fn direct_field<P: QProxy, V: QRoot>(
    p: &P,
    path: &[&str],
    lower: impl FnOnce(&mut PlanArena) -> V,
) -> Q<V> {
    with_context(p, |ctx, base| {
        if let Some(field) = P::direct_field(path) {
            let expr = KnownExpr::Field(FieldId(base + field.0));
            if let Some(value) = V::direct(expr.root())
                && ctx.defer(expr)
            {
                return Q(value);
            }
        }
        Q(lower(&mut ctx.arena()))
    })
}

#[doc(hidden)]
pub fn direct_compare<P: QProxy, C, V: Operand<C>>(
    p: &P,
    path: &[&str],
    op: CmpOp,
    value: V,
    field_expr: impl FnOnce(&mut PlanArena) -> Ex<C>,
    lower: impl FnOnce(&mut PlanArena, Ex<C>, V) -> Ex<bool>,
) -> Q<Ex<bool>> {
    with_context(p, |ctx, base| {
        if let Some(expr) =
            P::direct_field(path).and_then(|f| value.integer_filter(FieldId(base + f.0), op))
            && ctx.defer(expr)
        {
            return Q(Ex::new(expr.root()));
        }
        let mut a = ctx.arena();
        let field = field_expr(&mut a);
        Q(lower(&mut a, field, value))
    })
}

/// Capture one explicit expression. An embedded helper materializes its pending root when
/// the enclosing expression next asks for the arena, preserving ordinary expression IDs.
pub(crate) fn initial<T: Queryable, V, R>(
    f: impl FnOnce(&T::Proxy) -> Q<V>,
    finish: impl FnOnce(V, &Capture) -> R,
) -> R {
    with_proxy::<T, _>(PlanArena::default(), |p, ctx| {
        ctx.initial.set(Some(T::schema()));
        finish(f(p).0, ctx)
    })
}

/// Never called: gives rustc a real `match` over the scrutinee's Rust type, so a `match` inside
/// `q!` gets the ordinary exhaustiveness and unknown-variant errors.
pub fn match_check<E>(_: &Ex<E>, _: impl Fn(E)) {}
/// Stand-in for an arm guard inside `match_check` (a guarded arm must not count as exhaustive).
pub fn guard() -> bool {
    true
}
