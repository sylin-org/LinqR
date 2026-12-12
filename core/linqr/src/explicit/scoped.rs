//! Method dispatch for direct and compound expressions under `#[queries]`. A type witness
//! identifies the source while leaving foreign receivers and custom fields intact.
use super::{initial, KnownExpr, KnownFilter, Q};
use crate::capture::Val;
use crate::collections::VecElement;
use crate::entity::{ColType, ColumnType, QProxy, Queryable, Schema};
use crate::ir::{CmpOp, ExprId, ExprNode, Plan, PlanArena, Scalar};
use crate::query::{InitialFilter, IntoFilter, IntoSelect, LinqSource, Query, SelectorCapture};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::BuildHasher;
use std::marker::PhantomData;

pub struct Witness<T: ?Sized>(PhantomData<fn(&T)>);
pub fn witness<T: ?Sized>() -> Witness<T> { Witness(PhantomData) }
pub fn returned<T>(_: impl FnOnce() -> T) -> Witness<T> { Witness(PhantomData) }

#[derive(Clone, Copy)]
pub struct Native;
pub trait OtherSource { fn expression_mode(&self) -> Native { Native } }
impl<S: ?Sized> OtherSource for Witness<S> {}
impl Native {
    pub fn row<R>(&self, _: &R) -> Self { Native }
    pub fn field(self, _: &[&str]) -> Self { self }
    pub fn comparison(self, _: &[&str], _: CmpOp, _: Option<i128>) -> Self { self }
    pub fn predicate(self, _: ScopedNode<'_>) -> Self { self }
    pub fn value<R>(self, f: impl FnOnce() -> R) -> R { f() }
}

#[derive(Clone, Copy)]
pub struct Source;
pub struct Row<R>(pub R);
impl Source { pub fn row<R>(self, row: &R) -> Row<&R> { Row(row) } }
pub trait OtherRow {
    fn field(self, _: &[&str]) -> Native where Self: Sized { Native }
    fn comparison(self, _: &[&str], _: CmpOp, _: Option<i128>) -> Native where Self: Sized { Native }
    fn predicate(self, _: ScopedNode<'_>) -> Native where Self: Sized { Native }
}
impl<R> OtherRow for Row<R> {}

macro_rules! sources {
    ($(impl[$($bounds:tt)*] $source:ty;)+) => {$(
        impl<$($bounds)*> Witness<$source> {
            pub fn expression_mode(&self) -> Source { Source }
        }
    )+};
}
sources! {
    impl[E: VecElement] Vec<E>;
    impl[E: VecElement] &Vec<E>;
    impl[T: Queryable] &[T];
    impl[T: Queryable, const N: usize] [T; N];
    impl[T: Queryable, const N: usize] &[T; N];
    impl[T: Queryable] VecDeque<T>;
    impl[T: Queryable] &VecDeque<T>;
    impl[T: Queryable, H: BuildHasher] HashSet<T, H>;
    impl[T: Queryable, H: BuildHasher] &HashSet<T, H>;
    impl[T: Queryable] BTreeSet<T>;
    impl[T: Queryable] &BTreeSet<T>;
    impl[K, T: Queryable, H: BuildHasher] HashMap<K, T, H>;
    impl[K, T: Queryable, H: BuildHasher] &HashMap<K, T, H>;
    impl[K, T: Queryable] BTreeMap<K, T>;
    impl[K, T: Queryable] &BTreeMap<K, T>;
    impl[T: Queryable, O: Queryable, M] Plan<T, O, M>;
    impl[S: LinqSource, O: Queryable, D, M, I] Query<S, O, D, M, I>;
}

pub struct Operand<T>(pub T);
pub trait OtherOperand {
    fn integer(&self) -> Option<i128> { None }
    fn scalar(&self) -> Option<Scalar> { None }
}
impl<T> OtherOperand for Operand<T> {}

pub trait Integer { fn as_i128(&self) -> i128; }
macro_rules! integers { ($($ty:ty),+) => {$(
    impl Integer for $ty { fn as_i128(&self) -> i128 { *self as i128 } }
)+}; }
integers!(i8, i16, i32, i64, u8, u16, u32, u64);
impl<T: Integer> Operand<&T> { pub fn integer(&self) -> Option<i128> { Some(self.0.as_i128()) } }

pub trait ScopedScalar {
    fn to_scoped_scalar(&self) -> Scalar;
}
impl<T: ColumnType> ScopedScalar for T {
    fn to_scoped_scalar(&self) -> Scalar { self.to_scalar() }
}
impl ScopedScalar for &str {
    fn to_scoped_scalar(&self) -> Scalar { Scalar::Str((*self).to_owned()) }
}
impl ScopedScalar for Option<&str> {
    fn to_scoped_scalar(&self) -> Scalar {
        self.map_or(Scalar::Null, |s| Scalar::Str(s.to_owned()))
    }
}
impl<T: ScopedScalar> Operand<&T> {
    pub fn scalar(&self) -> Option<Scalar> { Some(self.0.to_scoped_scalar()) }
}

pub enum ScopedNode<'a> {
    ConstBool(bool),
    Field(&'a [&'a str]),
    CmpScalar {
        path: &'a [&'a str],
        op: CmpOp,
        int_rhs: Option<i128>,
        rhs: Option<Scalar>,
    },
    CmpFields(&'a [&'a str], CmpOp, &'a [&'a str]),
    IsNull(&'a [&'a str]),
    IsNotNull(&'a [&'a str]),
    StartsWith(&'a [&'a str], Option<Scalar>),
    Contains(&'a [&'a str], Option<Scalar>),
    Not(Box<Self>),
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
}

impl ScopedNode<'_> {
    fn lower_node<P: QProxy>(&self, schema: &Schema, arena: &mut PlanArena) -> Option<ExprId> {
        match self {
            Self::ConstBool(b) => Some(arena.intern(ExprNode::ConstBool(*b))),
            Self::Field(path) => {
                let id = P::direct_field(path)?;
                let col = schema.col(id);
                if col.ty != ColType::Bool || col.nullable {
                    return None;
                }
                Some(arena.intern(ExprNode::Field(id)))
            }
            Self::CmpScalar { path, op, int_rhs, rhs } => {
                let id = P::direct_field(path)?;
                let col = schema.col(id);
                if col.nullable {
                    if !matches!(op, CmpOp::Eq | CmpOp::Ne) {
                        return None;
                    }
                    let val = rhs.clone()?;
                    let lhs = arena.intern(ExprNode::Field(id));
                    return Some(match (op, val) {
                        (CmpOp::Eq, Scalar::Null) => arena.intern(ExprNode::IsNull(lhs)),
                        (CmpOp::Ne, Scalar::Null) => arena.intern(ExprNode::IsNotNull(lhs)),
                        (CmpOp::Eq, v) => {
                            let p = arena.bind_param(v);
                            arena.intern(ExprNode::EqNullable(lhs, p))
                        }
                        (CmpOp::Ne, v) => {
                            let p = arena.bind_param(v);
                            arena.intern(ExprNode::NeNullable(lhs, p))
                        }
                        _ => unreachable!(),
                    });
                }
                match col.ty {
                    ColType::I64 => {
                        P::direct_integer_field(path)?;
                        let v = match (int_rhs, rhs) {
                            (Some(n), _) => i64::try_from(*n).ok()?,
                            (_, Some(Scalar::I64(v))) => *v,
                            _ => return None,
                        };
                        let lhs = arena.intern(ExprNode::Field(id));
                        let p = arena.bind_param(Scalar::I64(v));
                        Some(arena.intern(ExprNode::Cmp(*op, lhs, p)))
                    }
                    ColType::U64 => {
                        P::direct_integer_field(path)?;
                        let v = match (int_rhs, rhs) {
                            (Some(n), _) => u64::try_from(*n).ok()?,
                            (_, Some(Scalar::U64(v))) => *v,
                            _ => return None,
                        };
                        let lhs = arena.intern(ExprNode::Field(id));
                        let p = arena.bind_param(Scalar::U64(v));
                        Some(arena.intern(ExprNode::Cmp(*op, lhs, p)))
                    }
                    ColType::Bool if matches!(op, CmpOp::Eq | CmpOp::Ne) => {
                        let Some(Scalar::Bool(b)) = rhs else { return None };
                        let want_true = (*op == CmpOp::Eq) == *b;
                        let f = arena.intern(ExprNode::Field(id));
                        Some(if want_true { f } else { arena.mk_negated(f) })
                    }
                    _ => {
                        let val = rhs.clone()?;
                        let lhs = arena.intern(ExprNode::Field(id));
                        let p = arena.bind_param(val);
                        Some(arena.intern(ExprNode::Cmp(*op, lhs, p)))
                    }
                }
            }
            Self::CmpFields(lp, op, rp) => {
                let (lid, rid) = (P::direct_field(lp)?, P::direct_field(rp)?);
                let (lc, rc) = (schema.col(lid), schema.col(rid));
                if lc.ty != rc.ty {
                    return None;
                }
                if matches!(lc.ty, ColType::I64 | ColType::U64)
                    && (P::direct_integer_field(lp).is_none() || P::direct_integer_field(rp).is_none())
                {
                    return None;
                }
                let l = arena.intern(ExprNode::Field(lid));
                let r = arena.intern(ExprNode::Field(rid));
                if lc.nullable || rc.nullable {
                    match op {
                        CmpOp::Eq => Some(arena.intern(ExprNode::EqNullable(l, r))),
                        CmpOp::Ne => Some(arena.intern(ExprNode::NeNullable(l, r))),
                        _ => None,
                    }
                } else {
                    Some(arena.intern(ExprNode::Cmp(*op, l, r)))
                }
            }
            Self::IsNull(path) => {
                let id = P::direct_field(path)?;
                if !schema.col(id).nullable { return None; }
                let f = arena.intern(ExprNode::Field(id));
                Some(arena.intern(ExprNode::IsNull(f)))
            }
            Self::IsNotNull(path) => {
                let id = P::direct_field(path)?;
                if !schema.col(id).nullable { return None; }
                let f = arena.intern(ExprNode::Field(id));
                Some(arena.intern(ExprNode::IsNotNull(f)))
            }
            Self::StartsWith(path, rhs) => {
                let id = P::direct_field(path)?;
                if schema.col(id).ty != ColType::Text { return None; }
                let Some(Scalar::Str(prefix)) = rhs else { return None };
                let f = arena.intern(ExprNode::Field(id));
                let pid = arena.alloc_param_id(Scalar::Str(prefix.clone()));
                Some(arena.intern(ExprNode::StartsWith(f, pid)))
            }
            Self::Contains(path, rhs) => {
                let id = P::direct_field(path)?;
                if schema.col(id).ty != ColType::Text { return None; }
                let Some(Scalar::Str(needle)) = rhs else { return None };
                let f = arena.intern(ExprNode::Field(id));
                let pid = arena.alloc_param_id(Scalar::Str(needle.clone()));
                Some(arena.intern(ExprNode::Contains(f, pid)))
            }
            Self::Not(inner) => {
                let x = inner.lower_node::<P>(schema, arena)?;
                Some(arena.mk_negated(x))
            }
            Self::And(l, r) => {
                let a = l.lower_node::<P>(schema, arena)?;
                let b = r.lower_node::<P>(schema, arena)?;
                Some(arena.mk_and(a, b))
            }
            Self::Or(l, r) => {
                let a = l.lower_node::<P>(schema, arena)?;
                let b = r.lower_node::<P>(schema, arena)?;
                Some(arena.mk_or(a, b))
            }
        }
    }
}

enum ScopedShape {
    Known(KnownExpr),
    Built(PlanArena, ExprId),
}

pub struct Value<V> { shape: Option<ScopedShape>, value: Option<V> }
impl<V> Value<V> {
    fn original(self) -> V { self.value.expect("an ordinary probe evaluates the original expression") }
}
pub struct Probe { initial: bool, shape: Option<ScopedShape> }
impl Probe {
    pub fn value<V>(self, read: impl FnOnce() -> V) -> Value<V> {
        Value { shape: self.shape, value: if self.initial { None } else { Some(read()) } }
    }
}

impl<P: QProxy> Row<&&P> {
    fn capture(self, shape: impl FnOnce(&'static Schema) -> Option<ScopedShape>) -> Probe {
        let schema = super::initial_schema(*self.0);
        Probe { initial: schema.is_some(), shape: schema.and_then(shape) }
    }
    pub fn field(self, path: &[&str]) -> Probe {
        self.capture(|_| P::direct_field(path).map(|f| ScopedShape::Known(KnownExpr::Field(f))))
    }
    pub fn comparison(self, path: &[&str], op: CmpOp, rhs: Option<i128>) -> Probe {
        self.capture(|schema| {
            let id = P::direct_integer_field(path)?;
            let column = schema.col(id);
            let filter = match (column.nullable, column.ty, rhs?) {
                (false, ColType::I64, n) => KnownFilter::Signed(id, op, n.try_into().ok()?),
                (false, ColType::U64, n) => KnownFilter::Unsigned(id, op, n.try_into().ok()?),
                _ => return None,
            };
            Some(ScopedShape::Known(KnownExpr::Compare(filter)))
        })
    }
    pub fn predicate(self, node: ScopedNode<'_>) -> Probe {
        self.capture(|schema| {
            let mut arena = PlanArena::for_schema(schema);
            let root = node.lower_node::<P>(schema, &mut arena)?;
            Some(ScopedShape::Built(arena, root))
        })
    }
}

impl<T: Queryable> IntoFilter<T> for Value<bool> {
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId {
        match initial::<T, _, _>(|p| Q(f(p).shape), |s, _| s) {
            Some(ScopedShape::Known(expr)) => expr.lower(arena),
            Some(ScopedShape::Built(built, root)) => arena.import_expr(&built, root),
            None => {
                assert!(
                    T::STATIC_STATES <= crate::ir::MAX_STATIC_BRANCH_STATES,
                    "`{}` has too many native bool/enum combinations ({} > {}) for fallback concolic capture",
                    T::NAME,
                    T::STATIC_STATES,
                    crate::ir::MAX_STATIC_BRANCH_STATES,
                );
                crate::capture::capture_predicate::<T, _>(arena, |p| f(p).original())
            }
        }
    }
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> InitialFilter<F> {
        match initial::<T, _, _>(|p| Q(f(p).shape), |s, _| s) {
            Some(ScopedShape::Known(KnownExpr::Field(id))) => InitialFilter::Known(KnownFilter::Flag(id)),
            Some(ScopedShape::Known(KnownExpr::Compare(filter))) => InitialFilter::Known(filter),
            Some(ScopedShape::Built(arena, root)) => InitialFilter::Built(arena, root),
            None => InitialFilter::Original(f),
        }
    }
}

impl<T: Queryable, C: 'static> IntoFilter<T> for Value<Val<C>>
where
    Val<C>: IntoFilter<T>,
{
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId {
        if <Val<C> as IntoFilter<T>>::DIRECT_FLAG {
            if let Some(ScopedShape::Known(KnownExpr::Field(id))) =
                initial::<T, _, _>(|p| Q(f(p).shape), |s, _| s)
            {
                return arena.intern(ExprNode::Field(id));
            }
        }
        <Val<C> as IntoFilter<T>>::lower(arena, |p| f(p).original())
    }
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> InitialFilter<F> {
        if <Val<C> as IntoFilter<T>>::DIRECT_FLAG {
            if let Some(ScopedShape::Known(KnownExpr::Field(id))) =
                initial::<T, _, _>(|p| Q(f(p).shape), |s, _| s)
            {
                return InitialFilter::Known(KnownFilter::Flag(id));
            }
        }
        InitialFilter::Original(f)
    }
}

impl<T: Queryable, V: IntoSelect<T>> IntoSelect<T> for Value<V> {
    type Out = V::Out;
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<ExprId> {
        V::lower(arena, |p| f(p).original())
    }
    fn capture_selector<F: Fn(&T::Proxy) -> Self>(f: F) -> SelectorCapture<F> {
        match initial::<T, _, _>(|p| Q(f(p).shape), |s, _| s) {
            Some(ScopedShape::Known(KnownExpr::Field(id))) => SelectorCapture::Field(id),
            _ => SelectorCapture::Original(f),
        }
    }
}
