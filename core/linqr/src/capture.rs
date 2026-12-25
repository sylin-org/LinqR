//! Concolic capture of unadorned closures: the `Val<T>` proxy values that mirror `std`
//! operators and methods, the path tracer that replays a closure over every decision, and the
//! binary decision diagram that reduces the recorded outcomes to one expression.

use crate::expression::{self, Cap, Ex, NumSem, Operand, OrdSem, Ordered, ops};
use crate::ir::*;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::ops::{Add, Div, Mul, Sub};

// A proxy is a thread-local capability. IDs in two live (or successive)
// captures can be identical. Only the owning capture may interpret them.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Owner(u64, PhantomData<*const ()>);

impl Owner {
    pub(crate) fn current() -> Self {
        ACTIVE.get()
    }

    fn next() -> u64 {
        let id = NEXT
            .get()
            .checked_add(1)
            .expect("capture identity exhausted");
        NEXT.set(id);
        id
    }

    pub(crate) fn enter() -> CaptureScope {
        CaptureScope(ACTIVE.replace(Self(Self::next(), PhantomData)))
    }

    pub(crate) fn check(self) -> Result<(), CaptureError> {
        if self == Self::current() {
            Ok(())
        } else {
            Err(CaptureError::ForeignCapture)
        }
    }
}

/// A slot may cross threads after capture. Include the thread that issued
/// the proxy so identical local capture numbers cannot alias.
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct BuilderId(std::thread::ThreadId, u64);

impl BuilderId {
    pub(crate) fn current() -> Self {
        Self(std::thread::current().id(), Owner::current().0)
    }
}

pub(crate) struct CaptureScope(Owner);
impl Drop for CaptureScope {
    fn drop(&mut self) {
        ACTIVE.set(self.0);
    }
}

/// A proxy field only needs a column number until an operation builds a tree.
#[derive(Clone, Copy)]
enum Handle {
    Field(FieldId),
    Expr(ExprId),
}

pub struct Val<T> {
    handle: Handle,
    owner: Owner,
    _ty: PhantomData<fn() -> T>,
}

impl<T> Copy for Val<T> {}
impl<T> Clone for Val<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Val<T> {
    #[doc(hidden)]
    pub fn new(id: ExprId) -> Self {
        Self {
            owner: Owner::current(),
            handle: Handle::Expr(id),
            _ty: PhantomData,
        }
    }

    #[doc(hidden)]
    pub fn field(field: FieldId) -> Self {
        Self {
            owner: Owner::current(),
            handle: Handle::Field(field),
            _ty: PhantomData,
        }
    }
}

impl<T: ColumnType> Val<T> {
    pub(crate) fn field_base(&self) -> Result<u16, CaptureError> {
        self.owner.check()?;
        match self.handle {
            Handle::Field(field) => Ok(field.0),
            Handle::Expr(_) => Err(CaptureError::InvalidReference),
        }
    }

    fn handle(self) -> Handle {
        DRIVER.with_borrow_mut(|ctx| {
            if let Err(error) = self.owner.check() {
                return Handle::Expr(ctx.arena.refuse(error));
            }
            ctx.finish_lookup();
            match self.handle {
                Handle::Field(f) if ctx.arena.accepts_field::<T>(f) => Handle::Field(f),
                Handle::Field(_) => Handle::Expr(ctx.arena.refuse(CaptureError::InvalidReference)),
                Handle::Expr(id) => Handle::Expr(ctx.arena.resolve::<T>(id)),
            }
        })
    }

    fn expr(self, a: &mut PlanArena) -> Ex<T> {
        if let Err(error) = self.owner.check() {
            return Ex::new(a.refuse(error));
        }
        Ex::new(match self.handle {
            Handle::Field(f) => a.intern(ExprNode::Field(f)),
            Handle::Expr(id) => id,
        })
    }

    pub(crate) fn id(self) -> ExprId {
        DRIVER.with_borrow_mut(|ctx| {
            let a = ctx.arena();
            self.expr(a).resolve(a)
        })
    }
}

impl<T: ColumnType> Operand<T> for Val<T> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<T> {
        self.expr(a)
    }
}

impl<T: ColumnType> Operand<T> for Cap<'_, Val<T>> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<T> {
        self.0.expr(a)
    }
}

impl<T: Ordered> Val<T> {
    pub fn between<L, H>(self, lo: L, hi: H) -> bool
    where
        for<'v> Cap<'v, L>: Operand<T>,
        for<'v> Cap<'v, H>: Operand<T>,
    {
        probe(|a| self.expr(a).between(a, Cap(&lo), Cap(&hi)))
    }
}

impl<T: ColumnType> Val<T> {
    /// Match a member of a supplied list on a direct column.
    pub fn is_in(self, values: impl AsRef<[T]>) -> bool {
        let values = values.as_ref().iter().map(T::to_scalar).collect();
        probe(|a| {
            let id = self.expr(a).resolve(a);
            Ex::new(expression::in_set(a, id, values))
        })
    }
}

/// Mirror for `p.name.chars().count()`, distinct from `p.name.len()` (UTF-8 octets).
#[derive(Clone, Copy)]
pub struct CharsVal {
    text: Val<String>,
}

impl CharsVal {
    pub fn count(self) -> Val<usize> {
        build(|a| self.text.expr(a).chars(a).count(a))
    }
}

/// A branch may still be compact, or already belong to the destination arena.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Atom {
    Known(KnownExpr),
    Built(ExprId),
}

impl Atom {
    fn lower(self, arena: &mut PlanArena) -> ExprId {
        match self {
            Self::Known(expr) => expr.lower(arena),
            Self::Built(id) => id,
        }
    }
}

// Both the replay path and the diagram often hold exactly one decision.
// Spill once on the second entry. Backtracking reuses the same allocation.
enum Entries<T> {
    First([T; 1]),
    Many(Vec<T>),
}

impl<T> Default for Entries<T> {
    fn default() -> Self {
        Self::Many(Vec::new())
    }
}
impl<T> std::ops::Deref for Entries<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        match self {
            Self::First(one) => one,
            Self::Many(items) => items,
        }
    }
}
impl<T: Copy> Entries<T> {
    fn push(&mut self, value: T) {
        match self {
            Self::Many(items) if items.capacity() == 0 => *self = Self::First([value]),
            Self::Many(items) => items.push(value),
            Self::First([first]) => *self = Self::Many(vec![*first, value]),
        }
    }
    fn pop(&mut self) {
        match self {
            Self::First(_) => *self = Self::default(),
            Self::Many(items) => {
                items.pop();
            }
        }
    }
    fn last_mut(&mut self) -> Option<&mut T> {
        match self {
            Self::First([first]) => Some(first),
            Self::Many(items) => items.last_mut(),
        }
    }
}

/// Decisions already made on this path. Only a previously read flag can be true.
#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct Probe<'a>(Option<&'a [(Atom, bool)]>);

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Flag(Owner, FieldId);

impl Probe<'_> {
    #[doc(hidden)]
    #[inline]
    pub fn flag(self, field: u16) -> Option<Flag> {
        self.0.map(|_| Flag(Owner::current(), FieldId(field)))
    }

    pub(crate) fn value(self, field: FieldId) -> bool {
        self.0
            .is_some_and(|path| path.contains(&(Atom::Known(KnownExpr::Field(field)), true)))
    }
}

#[derive(Default)]
struct DriverCtx {
    arena: PlanArena,
    // Replay the prefix, then keep the entire new false suffix for backtracking.
    path: Entries<(Atom, bool)>,
    cursor: usize,
    lowered: usize,
    pending_flag: Option<Flag>,
    decisions: usize,
    total_decisions: usize,
}

/// Installs a fresh `DriverCtx` for one capture call and restores any enclosing capture on exit,
/// including during unwinds.
struct DriverScope<'a> {
    arena: &'a mut PlanArena,
    saved: DriverCtx,
    _scope: CaptureScope,
}

impl<'a> DriverScope<'a> {
    fn enter(arena: &'a mut PlanArena) -> Self {
        let mut scope = Self {
            arena,
            saved: DriverCtx::default(),
            _scope: Owner::enter(),
        };
        std::mem::swap(&mut scope.saved.arena, scope.arena);
        DRIVER.with_borrow_mut(|ctx| std::mem::swap(ctx, &mut scope.saved));
        scope
    }
}

impl Drop for DriverScope<'_> {
    fn drop(&mut self) {
        DRIVER.with_borrow_mut(|ctx| std::mem::swap(ctx, &mut self.saved));
        std::mem::swap(&mut self.saved.arena, self.arena);
    }
}

/// Run a closure that must return its result directly without reading any
/// row field or emitting decisions/expressions into the active capture.
pub(crate) fn capture_direct<T: Queryable, R>(
    f: impl FnOnce(&T::Proxy) -> Result<R, CaptureError>,
) -> Result<R, CaptureError> {
    let mut arena = PlanArena::for_schema(T::schema());
    let (out, touched) = {
        let _scope = DriverScope::enter(&mut arena);
        let proxy = T::make_proxy(Probe(Some(&[])));
        let out = f(&proxy);
        let touched = DRIVER.with_borrow_mut(|ctx| {
            ctx.finish_lookup();
            ctx.decisions > 0
                || !ctx.path.is_empty()
                || ctx.arena.capture_error().is_some()
                || !ctx.arena.nodes.is_empty()
        });
        (out, touched)
    };
    if touched || !arena.nodes.is_empty() {
        return Err(match arena.capture_error() {
            Some(CaptureError::InvalidReference) | None => CaptureError::InvalidOperands,
            Some(err) => err,
        });
    }
    if let Some(err) = arena.capture_error() {
        return Err(err);
    }
    out
}

thread_local! {
    static ACTIVE: Cell<Owner> = const { Cell::new(Owner(0, PhantomData)) };
    static NEXT: Cell<u64> = const { Cell::new(0) };
    static DRIVER: RefCell<DriverCtx> = RefCell::new(DriverCtx::default());
}

pub(crate) fn driver_bind_param(val: Scalar) -> ExprId {
    DRIVER.with_borrow_mut(|ctx| ctx.arena().bind_param(val))
}

fn build<T: ColumnType>(make: impl FnOnce(&mut PlanArena) -> Ex<T>) -> Val<T> {
    Val::new(DRIVER.with_borrow_mut(|ctx| {
        let a = ctx.arena();
        make(a).resolve(a)
    }))
}

pub(crate) fn selected<T: Queryable, P: crate::query::IntoSelect<T>>(
    owner: BuilderId,
    f: impl Fn(&T::Proxy) -> P,
) -> Val<P::Out>
where
    P::Out: ColumnType,
{
    if owner != BuilderId::current() {
        return build(|arena| Ex::new(arena.refuse(CaptureError::ForeignCapture)));
    }
    let mut selector = PlanArena::for_schema(T::schema());
    let ids = P::lower(&mut selector, f);
    build(|arena| {
        Ex::new(match ids.as_slice() {
            [id] => arena.import_mapped(&selector, *id, FieldMap::Offset(0)),
            _ => arena.refuse(CaptureError::InvalidReference),
        })
    })
}

fn probe(make: impl FnOnce(&mut PlanArena) -> Ex<bool>) -> bool {
    build(make).is_true()
}

impl DriverCtx {
    // A later operation needs a real node. Lower the preceding decisions in
    // encounter order so their parameters come before the new operation's.
    fn arena(&mut self) -> &mut PlanArena {
        self.finish_lookup();
        for &(atom, _) in &self.path[self.lowered..] {
            atom.lower(&mut self.arena);
        }
        self.lowered = self.path.len();
        &mut self.arena
    }

    fn backtrack(&mut self) {
        self.path.pop();
        self.lowered = self.lowered.min(self.path.len());
    }

    fn decide(&mut self, atom: Atom) -> bool {
        self.decisions = self.decisions.saturating_add(1);
        self.total_decisions = self.total_decisions.saturating_add(1);
        if self.total_decisions > MAX_TOTAL_DECISIONS {
            self.arena.refuse(CaptureError::TotalDecisions);
        } else if self.decisions > MAX_DECISIONS_PER_PROBE {
            self.arena.refuse(CaptureError::DecisionsPerProbe);
        }
        // A repeated test has one answer in a pure closure. It cannot fork again.
        if let Some(&(_, answer)) = self.path[..self.cursor].iter().find(|&&(id, _)| id == atom) {
            return answer;
        }
        if let Some(&(expected, choice)) = self.path.get(self.cursor) {
            if expected != atom {
                self.arena.refuse(CaptureError::ReplayDrift);
            }
            self.cursor += 1;
            choice
        } else {
            if self.arena.capture_error().is_none() {
                self.path.push((atom, false));
                self.cursor += 1;
            }
            false
        }
    }

    // Deref can walk past earlier flags. Only its destination is a read.
    fn finish_lookup(&mut self) {
        if let Some(Flag(owner, field)) = self.pending_flag.take() {
            if let Err(error) = owner.check() {
                self.arena.refuse(error);
                return;
            }
            self.decide(Atom::Known(KnownExpr::Field(field)));
        }
    }
}

/// A step of Rust's automatic field lookup in a derived proxy.
#[doc(hidden)]
#[inline]
pub fn lookup_flag(continuation: bool, candidate: Option<Flag>) {
    DRIVER.with_borrow_mut(|ctx| {
        if !continuation {
            ctx.finish_lookup();
        }
        ctx.pending_flag = candidate;
    });
}

fn decide(atom: Atom) -> bool {
    DRIVER.with_borrow_mut(|ctx| {
        ctx.finish_lookup();
        ctx.decide(atom)
    })
}

impl Val<bool> {
    pub fn is_true(self) -> bool {
        decide(match self.handle() {
            Handle::Field(field) => Atom::Known(KnownExpr::Field(field)),
            Handle::Expr(id) => Atom::Built(id),
        })
    }
    pub fn is_false(self) -> bool {
        !self.is_true()
    }
}
impl std::ops::Not for Val<bool> {
    type Output = bool;
    fn not(self) -> bool {
        self.is_false()
    }
}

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

// A foreign operator with the literal on the left needs a concrete Rust type.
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

// ============================================================================
// Binary decision diagram in evaluation order

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct BddId(u32);
impl BddId {
    // The first two IDs are fixed Boolean terminals.
    fn entry(index: usize) -> Self {
        Self(index as u32 + 2)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum BddNode {
    BoolTerm(bool),
    ExprTerm(Atom),
    Binary { cond: Atom, low: BddId, high: BddId },
}

struct BddTable {
    nodes: Entries<BddNode>,
    dedup: HashMap<BddNode, BddId>,
    work_left: Cell<usize>,
}

impl BddTable {
    fn new() -> Self {
        Self {
            nodes: Entries::default(),
            dedup: HashMap::new(),
            work_left: Cell::new(MAX_TOTAL_DECISIONS * MAX_DECISIONS_PER_PROBE),
        }
    }
    fn exhausted(&self) -> bool {
        self.work_left.get() == 0
    }
    fn step(&self) -> bool {
        let remaining = self.work_left.get();
        self.work_left.set(remaining.saturating_sub(1));
        remaining != 0
    }
    // The two terminals occupy no entries in the diagram.
    fn false_id(&self) -> BddId {
        BddId(0)
    }
    fn true_id(&self) -> BddId {
        BddId(1)
    }
    fn node(&self, id: BddId) -> &BddNode {
        match id.0 {
            0 => &BddNode::BoolTerm(false),
            1 => &BddNode::BoolTerm(true),
            n => &self.nodes[n as usize - 2],
        }
    }

    fn leaf(&mut self, term: LeafTerm) -> BddId {
        let value = match term {
            LeafTerm::Bool(b) => return if b { self.true_id() } else { self.false_id() },
            LeafTerm::Field(id) => Atom::Known(KnownExpr::Field(id)),
            LeafTerm::Expr(id) => Atom::Built(id),
        };
        self.intern(BddNode::ExprTerm(value))
    }

    fn intern(&mut self, node: BddNode) -> BddId {
        // Small diagrams already have all their keys in the node vector. Only build the
        // second index when the diagram grows, preserving IDs across the transition.
        const LINEAR_LIMIT: usize = 8;
        if self.dedup.is_empty() {
            if let Some(i) = self.nodes.iter().position(|n| n == &node) {
                return BddId::entry(i);
            }
            if self.nodes.len() < LINEAR_LIMIT {
                let id = BddId::entry(self.nodes.len());
                self.nodes.push(node);
                return id;
            }
            self.dedup.extend(
                self.nodes
                    .iter()
                    .copied()
                    .enumerate()
                    .map(|(i, n)| (n, BddId::entry(i))),
            );
        }
        if let Some(&id) = self.dedup.get(&node) {
            return id;
        }
        let id = BddId::entry(self.nodes.len());
        self.nodes.push(node);
        self.dedup.insert(node, id);
        id
    }

    fn lower(&self, id: BddId, arena: &mut PlanArena) -> ExprId {
        self.root(id, arena).lower(arena)
    }

    fn lower_bool(&self, id: BddId, arena: &mut PlanArena) -> ExprId {
        let expr = self.lower(id, arena);
        if arena.ty(expr) == ValueType::of(ValueKind::Bool, true) {
            arena.compare_literal(CmpOp::Eq, expr, Scalar::Bool(true))
        } else {
            expr
        }
    }

    // All output slots use the same reducer. Only Boolean terminals enable
    // logical rewrites. Value branches retain their ordered CASE expression.
    fn root(&self, id: BddId, arena: &mut PlanArena) -> Atom {
        if let Some(error) = arena.capture_error() {
            return Atom::Built(arena.refuse(error));
        }
        if !self.step() {
            return Atom::Built(arena.refuse(CaptureError::DecisionDiagram));
        }
        Atom::Built(match self.node(id) {
            BddNode::BoolTerm(b) => arena.intern(ExprNode::ConstBool(*b)),
            BddNode::ExprTerm(e) => return *e,
            BddNode::Binary { cond, low, high } => {
                let f = self.false_id();
                let t = self.true_id();
                // Only identity can pass the decision through. Equal outcomes
                // must still evaluate a potentially checked condition.
                if *low == f && *high == t {
                    return *cond;
                }
                let cond_raw = cond.lower(arena);
                let cond = if arena.ty(cond_raw) == ValueType::of(ValueKind::Bool, true) {
                    arena.compare_literal(CmpOp::Eq, cond_raw, Scalar::Bool(true))
                } else {
                    cond_raw
                };
                if *low == t && *high == f {
                    arena.mk_negated(cond)
                } else if low == high {
                    let value = self.lower(*low, arena);
                    arena.intern(ExprNode::CaseWhen {
                        arms: vec![(cond, value)],
                        else_expr: value,
                    })
                } else if *low == f {
                    let h = self.lower_bool(*high, arena);
                    arena.mk_and(cond, h)
                } else if *high == f {
                    let nc = arena.mk_negated(cond);
                    let l = self.lower_bool(*low, arena);
                    arena.mk_and(nc, l)
                } else if *low == t {
                    let nc = arena.mk_negated(cond);
                    let h = self.lower_bool(*high, arena);
                    arena.mk_or(nc, h)
                } else if *high == t {
                    let l = self.lower_bool(*low, arena);
                    arena.mk_or(cond, l)
                } else {
                    // Both arms read the same second test, with opposite polarity.
                    // Recover the same comparison that an explicit expression emits.
                    if let (
                        BddNode::Binary {
                            cond: a,
                            low: ll,
                            high: lh,
                        },
                        BddNode::Binary {
                            cond: b,
                            low: hl,
                            high: hh,
                        },
                    ) = (self.node(*low), self.node(*high))
                        && a == b
                        && ll == hh
                        && lh == hl
                    {
                        let op = match (*hl, *hh) {
                            pair if pair == (f, t) => Some(CmpOp::Eq),
                            pair if pair == (t, f) => Some(CmpOp::Ne),
                            _ => None,
                        };
                        if let Some(op) = op {
                            let right = a.lower(arena);
                            return Atom::Built(arena.compare(op, cond, right));
                        }
                    }
                    let h = self.lower(*high, arena);
                    let l = self.lower(*low, arena);
                    arena.intern(ExprNode::CaseWhen {
                        arms: vec![(cond, h)],
                        else_expr: l,
                    })
                }
            }
        })
    }
}

struct Trace<'t, T: Queryable, F, MapOut> {
    f: &'t F,
    map_out: &'t mut MapOut,
    _entity: PhantomData<fn() -> T>,
}

impl<T, Out, F, MapOut, Roots> Trace<'_, T, F, MapOut>
where
    T: Queryable,
    F: Fn(&T::Proxy) -> Out,
    MapOut: FnMut(Out, &mut BddTable) -> Result<Roots, CaptureError>,
    Roots: AsRef<[BddId]> + AsMut<[BddId]>,
{
    // A predicate has one root on the stack. A projection carries one per output slot.
    fn join_binary(bdd: &mut BddTable, cond: Atom, mut low: Roots, high: Roots) -> Roots {
        // A branch that contributes to one output must not wrap independent
        // siblings. If it changes no result, retain its check once.
        let observable = low.as_ref() != high.as_ref();
        for (slot, (low, &high)) in low.as_mut().iter_mut().zip(high.as_ref()).enumerate() {
            if *low == high && (observable || slot != 0) {
                continue;
            }
            *low = bdd.intern(BddNode::Binary {
                cond,
                low: *low,
                high,
            });
        }
        low
    }

    // Each call visits one new leaf. The path already contains the false answers
    // we just observed, so only the true siblings require another invocation.
    fn walk(&mut self, bdd: &mut BddTable) -> Result<Roots, CaptureError> {
        let (depth, proxy) = DRIVER.with_borrow_mut(|ctx| {
            ctx.cursor = 0;
            ctx.decisions = 0;
            let proxy = T::make_proxy(Probe(Some(&ctx.path)));
            ctx.arena
                .capture_error()
                .map_or(Ok((ctx.path.len(), proxy)), Err)
        })?;
        let out = (self.f)(&proxy);
        DRIVER.with_borrow_mut(|ctx| {
            ctx.finish_lookup();
            if let Some(error) = ctx.arena.capture_error() {
                return Err(error);
            }
            if ctx.cursor < depth {
                return Err(CaptureError::ReplayDrift);
            }
            Ok(())
        })?;
        let mut roots = (self.map_out)(out, bdd)?;
        while let Some(atom) = DRIVER.with_borrow_mut(|ctx| {
            if ctx.path.len() == depth {
                return None;
            }
            let (atom, choice) = ctx.path.last_mut().unwrap();
            *choice = true;
            Some(*atom)
        }) {
            // A branch must belong to a row expression. Keys, counts and
            // retained rows alone have nowhere to preserve a fallible test.
            if roots.as_ref().is_empty() {
                return Err(CaptureError::InvalidOperands);
            }
            let high = self.walk(bdd)?;
            DRIVER.with_borrow_mut(|ctx| ctx.backtrack());
            roots = Self::join_binary(bdd, atom, roots, high);
        }
        Ok(roots)
    }
}

fn trace_bdds<T, Out, F, MapOut, Roots>(
    arena: &mut PlanArena,
    bdd: &mut BddTable,
    f: &F,
    map_out: &mut MapOut,
) -> Result<Roots, CaptureError>
where
    T: Queryable,
    F: Fn(&T::Proxy) -> Out,
    MapOut: FnMut(Out, &mut BddTable) -> Result<Roots, CaptureError>,
    Roots: AsRef<[BddId]> + AsMut<[BddId]>,
{
    let _scope = DriverScope::enter(arena);

    let mut trace = Trace::<T, F, MapOut> {
        f,
        map_out,
        _entity: PhantomData,
    };
    trace.walk(bdd)
}

pub fn capture_predicate<T: Queryable, F: Fn(&T::Proxy) -> bool>(
    arena: &mut PlanArena,
    f: F,
) -> ExprId {
    capture_atom::<T>(arena, |p| LeafTerm::Bool(f(p))).lower(arena)
}

pub(crate) fn capture_atom<T: Queryable>(
    arena: &mut PlanArena,
    f: impl Fn(&T::Proxy) -> LeafTerm,
) -> Atom {
    let mut bdd = BddTable::new();
    let roots =
        trace_bdds::<T, _, _, _, _>(arena, &mut bdd, &f, &mut |term, tbl: &mut BddTable| {
            Ok([tbl.leaf(term)])
        });
    let roots = match roots {
        Ok(roots) => roots,
        Err(error) => return Atom::Built(arena.refuse(error)),
    };
    let atom = bdd.root(roots[0], arena);
    if bdd.exhausted() {
        Atom::Built(arena.refuse(CaptureError::DecisionDiagram))
    } else {
        atom
    }
}

/// What one output slot of an unadorned closure is on one
/// probe. A `Val` is an expression; a native `bool` field is a concrete value for that
/// probe, and the BDD reducer turns the per-probe values back into one expression.
#[derive(Clone, Copy)]
pub enum LeafTerm {
    Field(FieldId),
    Bool(bool),
    Expr(ExprId),
}

/// A value an unadorned closure may return in a sort-key or projection slot.
pub trait Leaf {
    type Out;
    fn term(&self) -> LeafTerm;
}
impl<T: ColumnType> Leaf for Val<T> {
    type Out = T;
    fn term(&self) -> LeafTerm {
        match self.handle() {
            Handle::Field(field) => LeafTerm::Field(field),
            Handle::Expr(id) => LeafTerm::Expr(id),
        }
    }
}
impl Leaf for bool {
    type Out = bool;
    fn term(&self) -> LeafTerm {
        LeafTerm::Bool(*self)
    }
}
impl<E: QueryableEnum> Leaf for E {
    type Out = E;
    fn term(&self) -> LeafTerm {
        LeafTerm::Expr(driver_bind_param(Scalar::Sym(self.to_sym())))
    }
}

/// Probes `f` over every path and reduces each of its `arity` output slots to one expression.
pub(crate) fn capture_values<T, Out, F, Extract>(
    arena: &mut PlanArena,
    arity: usize,
    f: F,
    mut extract: Extract,
) -> Vec<ExprId>
where
    T: Queryable,
    F: Fn(&T::Proxy) -> Out,
    Extract: FnMut(Out, &mut dyn FnMut(LeafTerm)) -> Result<(), CaptureError>,
{
    let mut bdd = BddTable::new();
    let roots = trace_bdds::<T, _, _, _, _>(arena, &mut bdd, &f, &mut |out, tbl: &mut BddTable| {
        let mut ids = Vec::with_capacity(arity);
        extract(out, &mut |term| ids.push(tbl.leaf(term)))?;
        assert_eq!(
            ids.len(),
            arity,
            "a captured result must supply its declared number of slots"
        );
        Ok(ids)
    });
    let roots = match roots {
        Ok(roots) => roots,
        Err(error) => return vec![arena.refuse(error); arity],
    };
    let exprs = roots.into_iter().map(|r| bdd.lower(r, arena)).collect();
    if bdd.exhausted() {
        vec![arena.refuse(CaptureError::DecisionDiagram); arity]
    } else {
        exprs
    }
}

/// A literal as a `Val`, for a branch that has to have the same type as a column:
/// `if p.featured { 0.into() } else { p.price }`.
impl<T: IntoScalar> From<T> for Val<T> {
    fn from(v: T) -> Self {
        Val::new(driver_bind_param(v.into_scalar()))
    }
}
impl<T: IntoScalar> Val<T> {
    pub fn lit(v: T) -> Self {
        v.into()
    }
}

// Conversion of a Rust literal into a bound `Scalar` (`Val::from`, `Val<Option<T>>::unwrap_or`).
pub trait IntoScalar {
    fn into_scalar(self) -> Scalar;
}
impl IntoScalar for i64 {
    fn into_scalar(self) -> Scalar {
        Scalar::I64(self)
    }
}
impl IntoScalar for u64 {
    fn into_scalar(self) -> Scalar {
        Scalar::U64(self)
    }
}
impl IntoScalar for usize {
    fn into_scalar(self) -> Scalar {
        Scalar::U64(self as u64)
    }
}
impl IntoScalar for String {
    fn into_scalar(self) -> Scalar {
        Scalar::Str(self)
    }
}
impl<T: IntoScalar> IntoScalar for Option<T> {
    fn into_scalar(self) -> Scalar {
        self.map_or(Scalar::Null, T::into_scalar)
    }
}

/// Return conversion for single-pass `#[rules]` proxy methods lowered via `q!`.
#[doc(hidden)]
pub trait RuleOutput: Sized {
    type Proxy;
    fn from_expr(id: ExprId) -> Self::Proxy;
}

impl RuleOutput for bool {
    type Proxy = bool;
    fn from_expr(id: ExprId) -> bool {
        decide(Atom::Built(id))
    }
}

macro_rules! val_rule_output {
    ($($t:ty),+) => {$(
        impl RuleOutput for $t {
            type Proxy = Val<$t>;
            fn from_expr(id: ExprId) -> Val<$t> {
                Val::new(id)
            }
        }
    )+};
}

val_rule_output!(
    u64,
    u32,
    u16,
    u8,
    usize,
    i64,
    i32,
    i16,
    i8,
    f64,
    f32,
    char,
    String,
    Vec<u8>
);

impl<T> RuleOutput for Option<T> {
    type Proxy = Val<Option<T>>;
    fn from_expr(id: ExprId) -> Val<Option<T>> {
        Val::new(id)
    }
}

/// Evaluates an explicit `q!`-lowered domain rule method once and imports its expression node
/// directly into the active concolic capture arena.
#[doc(hidden)]
pub fn eval_explicit_rule<T, Col, F>(caller_proxy: &T::Proxy, f: F) -> Col::Proxy
where
    T: crate::entity::Queryable,
    Col: RuleOutput + ColumnType,
    F: FnOnce(&T::Proxy) -> crate::explicit::Q<crate::explicit::Ex<Col>>,
{
    use crate::entity::QProxy;
    let base = match caller_proxy.checked_base() {
        Ok(base) => base,
        Err(error) => return Col::from_expr(DRIVER.with_borrow_mut(|ctx| ctx.arena.refuse(error))),
    };
    let mut tmp = PlanArena::for_schema(T::schema());
    let ex = crate::explicit::run_explicit::<T, _, _>(&mut tmp, f, Ex::resolve);
    let id = DRIVER.with_borrow_mut(|ctx| {
        ctx.arena()
            .import_mapped(&tmp, ex, crate::ir::FieldMap::Offset(base))
    });
    Col::from_expr(id)
}
