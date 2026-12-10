//! SPIKE ADDITION: runtime support for the explicit `q!` frontend.
//!
//! `q!(|p| ...)` reads the predicate's syntax at compile time and expands to calls into this
//! module. Nothing here executes the user's predicate more than once and nothing probes: every
//! sub-expression is built into the same `PlanArena` the concolic frontend targets.
//!
//! Typing comes from ordinary Rust inference over `Ex<T>` (a typed handle to an arena node) and
//! `Operand<T>` (anything usable as a `T` value: another `Ex<T>`, or a captured Rust value).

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
}
impl<T> Operand<T> for Ex<T> {
    fn into_ex(self, _: &mut PlanArena) -> Ex<T> { self }
}
impl Operand<i64> for Cap<'_, i64> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<i64> { Ex::new(a.bind_param(Scalar::I64(*self.0))) }
}
impl Operand<u64> for Cap<'_, u64> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<u64> { Ex::new(a.bind_param(Scalar::U64(*self.0))) }
}
impl Operand<Tier> for Cap<'_, Tier> {
    fn into_ex(self, a: &mut PlanArena) -> Ex<Tier> { Ex::new(a.bind_param(Scalar::Tier(*self.0))) }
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
/// A captured `bool` is a structural constant, the same choice the foundation's `.when()` makes.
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

/// Equality semantics per type. Plain types compare directly; `Option<T>` uses the foundation's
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
plain_eq!(i64, u64, String, Tier);
impl EqSem for bool {
    fn eq(a: &mut PlanArena, l: Ex<bool>, r: Ex<bool>) -> ExprId {
        // (l && r) || (!l && !r), built from nodes every provider already supports.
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

/// Types with an ordering the foundation's evaluator and SQLite lowering agree on.
pub trait OrdSem {}
impl OrdSem for i64 {}
impl OrdSem for u64 {}

/// Types supporting checked arithmetic in the foundation IR.
pub trait NumSem {}
impl NumSem for i64 {}

fn mk_or(a: &mut PlanArena, l: ExprId, r: ExprId) -> ExprId {
    let mut flat = Vec::new();
    for x in [l, r] {
        match a.node(x).clone() {
            ExprNode::ConstBool(true) => return a.intern(ExprNode::ConstBool(true)),
            ExprNode::ConstBool(false) => {}
            ExprNode::Or(existing) => flat.extend(existing),
            _ => flat.push(x),
        }
    }
    if flat.is_empty() {
        return a.intern(ExprNode::ConstBool(false));
    }
    if !flat.iter().any(|&e| a.is_fallible(e)) {
        flat.sort_by_key(|&e| a.canonical_sort_key(e));
    }
    flat.dedup();
    if flat.len() == 1 { flat[0] } else { a.intern(ExprNode::Or(flat)) }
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
}

// Methods callable on row-dependent expressions inside `q!`. The macro forwards
// `recv.method(args)` as `recv.method(arena, args)`, so this list is the extension point.
impl Ex<String> {
    pub fn starts_with(self, a: &mut PlanArena, prefix: &str) -> Ex<bool> {
        let pid = a.alloc_param_id(Scalar::Str(prefix.to_owned()));
        Ex::new(a.intern(ExprNode::StartsWith(self.id, pid)))
    }
    pub fn trim(self, a: &mut PlanArena) -> Ex<String> {
        Ex::new(a.intern(ExprNode::Trim(self.id)))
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

/// Stand-in for what a `#[derive(Queryable)]` would emit: one typed accessor per column.
/// `p.price` inside `q!` expands to `fields.price(arena)`, so an unknown column is an ordinary
/// "no method named ..." compile error at the column's own span.
#[derive(Clone, Copy)]
pub struct ProductFields;
macro_rules! product_fields {
    ($($name:ident : $t:ty = $fid:ident),* $(,)?) => {
        impl ProductFields {$(
            pub fn $name(self, a: &mut PlanArena) -> Ex<$t> {
                Ex::new(a.intern(ExprNode::Field(Product::$fid)))
            }
        )*}
    };
}
product_fields! {
    id: u64 = F_ID,
    tenant_id: u64 = F_TENANT_ID,
    name: String = F_NAME,
    category: String = F_CATEGORY,
    available: bool = F_AVAILABLE,
    featured: bool = F_FEATURED,
    adult_only: bool = F_ADULT_ONLY,
    tier: Tier = F_TIER,
    price: i64 = F_PRICE,
    discount: Option<i64> = F_DISCOUNT,
    tag: Option<String> = F_TAG,
}

/// A reusable, composable predicate. `q!` returns one; helper functions can return
/// `impl Predicate` and be called from inside another `q!` as `helper(p, args..)`.
pub trait Predicate {
    fn build(&self, a: &mut PlanArena) -> Ex<bool>;
}
pub struct Pred<F>(pub F);
impl<F: Fn(&mut PlanArena) -> ExprId> Predicate for Pred<F> {
    fn build(&self, a: &mut PlanArena) -> Ex<bool> { Ex::new((self.0)(a)) }
}
impl<P: Predicate + ?Sized> Predicate for &P {
    fn build(&self, a: &mut PlanArena) -> Ex<bool> { (**self).build(a) }
}

impl Plan {
    /// Appends a filter stage from an explicit predicate. Counterpart of `Plan::query`.
    pub fn filter<P: Predicate>(mut self, p: P) -> Self {
        let e = p.build(&mut self.arena).id;
        self.stages.push(LogicalStage::Filter(e));
        self.refresh_mask();
        self
    }
}
