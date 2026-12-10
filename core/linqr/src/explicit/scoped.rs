//! Method dispatch for direct expressions under `#[queries]`. A type witness identifies
//! the source while leaving the receiver and its closure's captures intact.
use super::{initial, KnownExpr, KnownFilter, Q};
use crate::collections::VecElement;
use crate::entity::{ColType, QProxy, Queryable, Schema};
use crate::ir::{CmpOp, ExprId, Plan, PlanArena};
use crate::query::{InitialFilter, IntoFilter, IntoSelect, LinqSource, Query, SelectorCapture};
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
    pub fn value<R>(self, f: impl FnOnce() -> R) -> R { f() }
}
#[derive(Clone, Copy)]
pub struct Source;
pub struct Row<R>(pub R);
impl Source { pub fn row<R>(self, row: &R) -> Row<&R> { Row(row) } }
pub trait OtherRow {
    fn field(self, _: &[&str]) -> Native where Self: Sized { Native }
    fn comparison(self, _: &[&str], _: CmpOp, _: Option<i128>) -> Native where Self: Sized { Native }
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
    impl[T: Queryable, O: Queryable, M] Plan<T, O, M>;
    impl[S: LinqSource, O: Queryable, D, M] Query<S, O, D, M>;
}

pub struct Operand<T>(pub T);
pub trait OtherOperand { fn integer(&self) -> Option<i128> { None } }
impl<T> OtherOperand for Operand<T> {}
pub trait Integer { fn as_i128(&self) -> i128; }
macro_rules! integers { ($($ty:ty),+) => {$(
    impl Integer for $ty { fn as_i128(&self) -> i128 { *self as i128 } }
)+}; }
integers!(i8, i16, i32, i64, u8, u16, u32, u64);
impl<T: Integer> Operand<&T> { pub fn integer(&self) -> Option<i128> { Some(self.0.as_i128()) } }

pub struct Value<V> { shape: Option<KnownExpr>, value: Option<V> }
impl<V> Value<V> {
    fn original(self) -> V { self.value.expect("an ordinary probe evaluates the original expression") }
}
pub struct Probe { initial: bool, shape: Option<KnownExpr> }
impl Probe {
    pub fn value<V>(self, read: impl FnOnce() -> V) -> Value<V> {
        Value { shape: self.shape, value: if self.initial { None } else { Some(read()) } }
    }
}
impl<P: QProxy> Row<&&P> {
    fn capture(self, shape: impl FnOnce(&Schema) -> Option<KnownExpr>) -> Probe {
        let schema = super::initial_schema(*self.0);
        Probe { initial: schema.is_some(), shape: schema.and_then(shape) }
    }
    pub fn field(self, path: &[&str]) -> Probe {
        self.capture(|_| P::direct_field(path).map(KnownExpr::Field))
    }
    pub fn comparison(self, path: &[&str], op: CmpOp, rhs: Option<i128>) -> Probe {
        self.capture(|schema| {
            let id = P::direct_integer_field(path)?;
            let column = schema.col(id);
            match (column.nullable, column.ty, rhs?) {
                (false, ColType::I64, n) => Some(KnownExpr::Compare(KnownFilter::Signed(id, op, n.try_into().ok()?))),
                (false, ColType::U64, n) => Some(KnownExpr::Compare(KnownFilter::Unsigned(id, op, n.try_into().ok()?))),
                _ => None,
            }
        })
    }
}

impl<T: Queryable, V: IntoFilter<T>> IntoFilter<T> for Value<V> {
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId {
        V::lower(arena, |p| f(p).original())
    }
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> InitialFilter<F> {
        match initial::<T, _, _>(|p| Q(f(p).shape), |s, _| s) {
            Some(KnownExpr::Field(id)) if V::DIRECT_FLAG => InitialFilter::Known(KnownFilter::Flag(id)),
            Some(KnownExpr::Compare(filter)) => InitialFilter::Known(filter),
            _ => InitialFilter::Original(f),
        }
    }
}
impl<T: Queryable, V: IntoSelect<T>> IntoSelect<T> for Value<V> {
    type Out = V::Out;
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<ExprId> {
        V::lower(arena, |p| f(p).original())
    }
    fn capture_selector<F: Fn(&T::Proxy) -> Self>(f: F) -> SelectorCapture<F> {
        match initial::<T, _, _>(|p| Q(f(p).shape), |s, _| s) {
            Some(KnownExpr::Field(id)) => SelectorCapture::Field(id),
            _ => SelectorCapture::Original(f),
        }
    }
}
