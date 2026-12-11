//! In-memory grouping, whole-query measures and the checked sum request.
//!
//! `source.group_by(|t| key)` partitions the rows a query yields. A group is a value: its key and
//! its members. What is built from it is decided by what is asked for:
//!
//! * a destination (`Groups<K, _>`, `HashMap<K, Vec<_>>`, `BTreeMap<K, Vec<_>>`,
//!   `Vec<(K, Vec<_>)>`, or iteration) receives every group with its members;
//! * `.select(|g| (g.key, g.count(), g.sum(|t| t.points)))` folds each group into one row. A
//!   member list exists only when the projection asks for one with `g.rows()`.
//!
//! Groups appear in the order their key first appears in the stream; members keep the stream's
//! order. `None` is a key like any other. A key is compared as the query engine compares values
//! (an enum by declaration position), so a key type needs no `Eq`, `Hash` or `Ord` of its own
//! unless the destination container requires it.
//!
//! Nothing runs until a result is asked for, and grouping then reads its whole input, like a
//! sort. Grouping is implemented for in-memory sources only.

use crate::collections::{visit_selected, MemSource, prepared::{prepare, ColumnVisitor, Selection}};
use crate::entity::{ColumnType, FromRow, Queryable};
use crate::ir::{eval_expr, EvalError, ExprId, ExprNode, FieldId, LogicalPlan, OrderState, Plan, PlanArena, Scalar};
use crate::query::{IntoSelect, LinqSource, MeasureExpr, Query};
use std::borrow::Borrow;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::{BuildHasher, Hash};
use std::marker::PhantomData;
use std::ops::Deref;

// ============================================================================
// Keys
// ============================================================================

/// A group key: one column value, or a tuple of up to three.
pub trait GroupKey: FromRow {
    /// The key as the engine compares it.
    fn key_scalars(&self, out: &mut Vec<Scalar>);
}
impl<C: ColumnType> GroupKey for C {
    fn key_scalars(&self, out: &mut Vec<Scalar>) {
        out.push(self.to_scalar());
    }
}
macro_rules! tuple_group_key {
    ($($t:ident . $i:tt),+) => {
        impl<$($t: ColumnType),+> GroupKey for ($($t,)+) {
            fn key_scalars(&self, out: &mut Vec<Scalar>) {
                $(out.push(self.$i.to_scalar());)+
            }
        }
    };
}
tuple_group_key!(A.0, B.1);
tuple_group_key!(A.0, B.1, C.2);

// ============================================================================
// The grouped query
// ============================================================================

/// A query whose rows are partitioned by a key. Built by `group_by`; consumed by a destination,
/// by iteration, or by `.select(..)`.
pub struct Grouped<S: MemSource, K> {
    source: S,
    plan: Plan<S::Entity>,
    key: Vec<ExprId>,
    _key: PhantomData<fn() -> K>,
}

fn start<S, P, F>(source: S, mut plan: Plan<S::Entity>, f: F) -> Grouped<S, P::Out>
where
    S: MemSource,
    P: IntoSelect<S::Entity>,
    F: Fn(&<S::Entity as Queryable>::Proxy) -> P,
{
    let key = P::lower(&mut plan.logical.data_mut().arena, f);
    Grouped { source, plan, key, _key: PhantomData }
}

/// `source.group_by(|t| key)` on any in-memory source. The key closure is a projection: an
/// unadorned closure or `q!(|t| ..)`, returning one column expression or a tuple.
pub trait GroupBy: MemSource {
    fn group_by<P, F>(self, f: F) -> Grouped<Self, P::Out>
    where
        P: IntoSelect<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        start(self, Plan::new(), f)
    }
}
impl<S: MemSource> GroupBy for S {}

impl<S: MemSource, M: crate::ir::WholeRowMode> Query<S, S::Entity, (), M> {
    /// Groups the rows this query yields. Stages written before it run before the grouping.
    pub fn group_by<P, F>(self, f: F) -> Grouped<S, P::Out>
    where
        P: IntoSelect<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> P,
    {
        let (source, plan) = self.into_parts();
        start(source, Plan::from_logical(plan.logical), f)
    }
}

impl<S: MemSource, K> Grouped<S, K> {
    /// Folds each group into one row. The closure receives the group and returns one slot or a
    /// tuple of slots (tuples may nest): `g.key`, `g.count()`, `g.sum(..)`, `g.min(..)`,
    /// `g.max(..)`, `g.rows()`. It runs once, when the query is built.
    pub fn select<Sh, F>(self, f: F) -> Aggregated<S, Sh>
    where
        Sh: GroupShape<S::Entity, S::Item>,
        F: FnOnce(&Group<S::Entity, K, S::Item>) -> Sh,
    {
        let Grouped { source, mut plan, key, .. } = self;
        let group = Group { key: Key(PhantomData), arena: RefCell::new(std::mem::take(&mut plan.logical.data_mut().arena)), _marker: PhantomData };
        let shape = f(&group);
        plan.logical.data_mut().arena = group.arena.into_inner();
        Aggregated { source, plan, key, shape }
    }

    fn with_members(self) -> Aggregated<S, (Key<K>, Rows<S::Item>)>
    where
        K: FromRow,
    {
        self.select(|g| (g.key, g.rows()))
    }
}

/// A grouped query folded to one row per group.
pub struct Aggregated<S: MemSource, Sh> {
    source: S,
    plan: Plan<S::Entity>,
    key: Vec<ExprId>,
    shape: Sh,
}

impl<S: MemSource, Sh: GroupShape<S::Entity, S::Item>> Aggregated<S, Sh> {
    fn run(self) -> Vec<Sh::Out> { self.try_to_vec().expect("in-memory query succeeded") }

    /// Materializes the requested group rows, reporting expression and accumulation errors.
    pub fn try_to_vec(self) -> Result<Vec<Sh::Out>, EvalError> {
        let Aggregated { source, plan, key, shape } = self;
        let arena = plan.arena();
        let mut index: HashMap<Vec<Scalar>, usize> = HashMap::new();
        let mut groups: Vec<(Vec<Scalar>, Sh::Acc)> = Vec::new();
        visit_selected(source, &plan, |item| {
            let row: &S::Entity = item.borrow();
            let k: Vec<Scalar> = key.iter().map(|&e| value(arena, e, row)).collect::<Result<_, _>>()?;
            let at = match index.get(&k) {
                Some(&at) => at,
                None => {
                    index.insert(k.clone(), groups.len());
                    groups.push((k, shape.init()));
                    groups.len() - 1
                }
            };
            let acc = &mut groups[at].1;
            shape.observe(acc, arena, row)?;
            shape.keep(acc, &mut Some(item));
            Ok(())
        })?;
        Ok(groups.into_iter().map(|(k, acc)| shape.finish(acc, &k)).collect())
    }
}

fn value<T: Queryable>(arena: &PlanArena, e: ExprId, row: &T) -> Result<Scalar, EvalError> {
    eval_expr(&arena.nodes, &arena.params, e, row)
}

// ============================================================================
// What a group projection is made of
// ============================================================================

/// The group a `.select(|g| ..)` closure receives.
pub struct Group<T: Queryable, K, I> {
    /// The group's key.
    pub key: Key<K>,
    arena: RefCell<PlanArena>,
    _marker: PhantomData<fn() -> (T, I)>,
}

impl<T: Queryable, K, I> Group<T, K, I> {
    fn lower<P: IntoSelect<T>, F: Fn(&T::Proxy) -> P>(&self, f: F) -> ExprId {
        let ids = P::lower(&mut self.arena.borrow_mut(), f);
        assert!(ids.len() == 1, "an aggregate takes one column expression");
        ids[0]
    }

    /// How many rows the group has.
    pub fn count(&self) -> Count {
        Count
    }

    /// The sum of an integer expression over the group. Null values are skipped; a group with
    /// nothing to add sums to zero. Overflow is an error.
    pub fn sum<P, F>(&self, f: F) -> Sum<<<P::Out as Measure>::Base as Summable>::Total>
    where
        P: IntoSelect<T>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&T::Proxy) -> P,
    {
        Sum { measure: MeasureExpr::Expression(self.lower(f)), _value: PhantomData }
    }

    /// The mean of a numeric expression over the group's non-null values, or `None` if there is
    /// none. Integers are averaged as `f64`.
    pub fn avg<P, F>(&self, f: F) -> Avg
    where
        P: IntoSelect<T>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&T::Proxy) -> P,
    {
        Avg { expr: self.lower(f) }
    }

    /// The smallest non-null value of an expression over the group, or `None` if there is none.
    pub fn min<P, F>(&self, f: F) -> Extreme<<P::Out as Measure>::Base>
    where
        P: IntoSelect<T>,
        P::Out: Measure,
        F: Fn(&T::Proxy) -> P,
    {
        Extreme { expr: self.lower(f), largest: false, _value: PhantomData }
    }

    /// The largest non-null value of an expression over the group, or `None` if there is none.
    pub fn max<P, F>(&self, f: F) -> Extreme<<P::Out as Measure>::Base>
    where
        P: IntoSelect<T>,
        P::Out: Measure,
        F: Fn(&T::Proxy) -> P,
    {
        Extreme { expr: self.lower(f), largest: true, _value: PhantomData }
    }

    /// The group's members, in the stream's order: `&T` from a borrowed source, `T` from an
    /// owned one. May appear once in a projection.
    pub fn rows(&self) -> Rows<I> {
        Rows(PhantomData)
    }
}

/// A value an aggregate can be taken over: a column type, or `Option` of one.
pub trait Measure: ColumnType {
    type Base: ColumnType;
}
macro_rules! measure {
    ($($t:ty),+) => {$(
        impl Measure for $t {
            type Base = $t;
        }
    )+};
}
measure!(u64, i64, bool, String, i8, i16, i32, u8, u16, u32, char, Vec<u8>, f64, f32);
impl<C: ColumnType> Measure for Option<C> {
    type Base = C;
}

/// An integer type `sum` can add up. Narrower integers total as `i64`, so a sum does not
/// overflow at the column's own width.
pub trait Summable: ColumnType {
    type Total: SumTotal;
}
impl Summable for i64 {
    type Total = i64;
}
impl Summable for u64 {
    type Total = u64;
}
macro_rules! narrow_summable {
    ($($t:ty),+) => {$(
        impl Summable for $t {
            type Total = i64;
        }
    )+};
}
narrow_summable!(i8, i16, i32, u8, u16, u32);
impl Summable for f64 {
    type Total = f64;
}
impl Summable for f32 {
    type Total = f64;
}

/// The type a sum is held in.
pub trait SumTotal: ColumnType + Copy {
    const ZERO: Self;
    /// `None` on overflow.
    fn add(self, value: &Scalar) -> Option<Self>;
    #[doc(hidden)]
    #[inline]
    fn add_i64(self, value: i64) -> Option<Self> {
        self.add(&Scalar::I64(value))
    }
    #[doc(hidden)]
    #[inline]
    fn add_u64(self, value: u64) -> Option<Self> {
        self.add(&Scalar::U64(value))
    }
    #[doc(hidden)]
    #[inline]
    fn add_f64(self, value: f64) -> Result<Self, EvalError> {
        if !value.is_finite() {
            return Err(EvalError::NonFiniteFloat);
        }
        self.add(&Scalar::F64(crate::ir::Real(value)))
            .ok_or(EvalError::ArithmeticOverflow)
    }
}
impl SumTotal for i64 {
    const ZERO: Self = 0;
    #[inline]
    fn add(self, value: &Scalar) -> Option<Self> {
        match value {
            Scalar::Null => Some(self),
            Scalar::I64(v) => self.checked_add(*v),
            Scalar::U64(v) => i64::try_from(*v).ok().and_then(|v| self.checked_add(v)),
            other => panic!("expected an integer, got {:?}", other.kind()),
        }
    }
    #[inline(always)]
    fn add_i64(self, value: i64) -> Option<Self> {
        self.checked_add(value)
    }
}
impl SumTotal for f64 {
    const ZERO: Self = 0.0;
    #[inline]
    fn add(self, value: &Scalar) -> Option<Self> {
        let next = match value {
            Scalar::Null => self,
            Scalar::F64(v) => self + v.0,
            other => panic!("expected a float, got {:?}", other.kind()),
        };
        next.is_finite().then_some(next)
    }
    #[inline(always)]
    fn add_f64(self, value: f64) -> Result<Self, EvalError> {
        if !value.is_finite() {
            return Err(EvalError::NonFiniteFloat);
        }
        let next = self + value;
        if !next.is_finite() {
            return Err(EvalError::ArithmeticOverflow);
        }
        Ok(next)
    }
}
impl SumTotal for u64 {
    const ZERO: Self = 0;
    #[inline]
    fn add(self, value: &Scalar) -> Option<Self> {
        match value {
            Scalar::Null => Some(self),
            Scalar::U64(v) => self.checked_add(*v),
            Scalar::I64(v) => u64::try_from(*v).ok().and_then(|v| self.checked_add(v)),
            other => panic!("expected an integer, got {:?}", other.kind()),
        }
    }
    #[inline(always)]
    fn add_u64(self, value: u64) -> Option<Self> {
        self.checked_add(value)
    }
}

/// One slot of a group projection, or a tuple of slots. `Acc` is the state kept per group while
/// the rows are read; only `Rows` keeps the rows themselves.
pub trait GroupShape<T: Queryable, I> {
    type Acc;
    type Out;
    fn init(&self) -> Self::Acc;
    /// Sees one member of the group.
    fn observe(&self, acc: &mut Self::Acc, arena: &PlanArena, row: &T) -> Result<(), EvalError>;
    /// Offered the member itself after every slot has observed it.
    fn keep(&self, _acc: &mut Self::Acc, _item: &mut Option<I>) {}
    fn finish(&self, acc: Self::Acc, key: &[Scalar]) -> Self::Out;
}

/// `g.key`.
pub struct Key<K>(PhantomData<fn() -> K>);
impl<K> Clone for Key<K> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<K> Copy for Key<K> {}
impl<T: Queryable, I, K: FromRow> GroupShape<T, I> for Key<K> {
    type Acc = ();
    type Out = K;
    fn init(&self) {}
    fn observe(&self, _acc: &mut (), _arena: &PlanArena, _row: &T) -> Result<(), EvalError> { Ok(()) }
    fn finish(&self, _acc: (), key: &[Scalar]) -> K {
        K::from_row(&mut key.iter().cloned())
    }
}

/// `g.count()`.
pub struct Count;
impl<T: Queryable, I> GroupShape<T, I> for Count {
    type Acc = u64;
    type Out = u64;
    fn init(&self) -> u64 {
        0
    }
    fn observe(&self, acc: &mut u64, _arena: &PlanArena, _row: &T) -> Result<(), EvalError> {
        *acc += 1;
        Ok(())
    }
    fn finish(&self, acc: u64, _key: &[Scalar]) -> u64 {
        acc
    }
}

/// `g.sum(..)`.
pub struct Sum<V> {
    measure: MeasureExpr,
    _value: PhantomData<fn() -> V>,
}
trait ObserveValue<A> {
    fn observe_value(&self, acc: &mut A, v: Scalar) -> Result<(), EvalError>;
}

impl<V: SumTotal> ObserveValue<V> for Sum<V> {
    #[inline]
    fn observe_value(&self, acc: &mut V, value: Scalar) -> Result<(), EvalError> {
        *acc = acc.add(&value).ok_or(EvalError::ArithmeticOverflow)?;
        Ok(())
    }
}

impl<T: Queryable, I, V: SumTotal> GroupShape<T, I> for Sum<V> {
    type Acc = V;
    type Out = V;
    fn init(&self) -> V {
        V::ZERO
    }
    fn observe(&self, acc: &mut V, arena: &PlanArena, row: &T) -> Result<(), EvalError> {
        let selected = match self.measure {
            MeasureExpr::SourceField(field) => row.field_scalar(field).finite()?,
            MeasureExpr::Expression(expr) => value(arena, expr, row)?,
        };
        self.observe_value(acc, selected)
    }
    fn finish(&self, acc: V, _key: &[Scalar]) -> V {
        acc
    }
}

/// `g.avg(..)`.
pub struct Avg {
    expr: ExprId,
}
/// The running state of a mean. The sum is the accurate path; the running mean never leaves the
/// range of the values, so it stands in when the sum overflows although the mean is finite.
pub struct Mean {
    sum: f64,
    running: f64,
    count: u64,
}
impl ObserveValue<Mean> for Avg {
    #[inline]
    fn observe_value(&self, acc: &mut Mean, v: Scalar) -> Result<(), EvalError> {
        let v = match v {
            Scalar::Null => return Ok(()),
            Scalar::I64(v) => v as f64,
            Scalar::U64(v) => v as f64,
            Scalar::F64(v) => v.0,
            other => panic!("expected a number, got {:?}", other.kind()),
        };
        acc.count += 1;
        acc.sum += v;
        let n = acc.count as f64;
        acc.running += v / n - acc.running / n;
        Ok(())
    }
}
impl<T: Queryable, I> GroupShape<T, I> for Avg {
    type Acc = Mean;
    type Out = Option<f64>;
    fn init(&self) -> Mean {
        Mean { sum: 0.0, running: 0.0, count: 0 }
    }
    fn observe(&self, acc: &mut Mean, arena: &PlanArena, row: &T) -> Result<(), EvalError> {
        self.observe_value(acc, value(arena, self.expr, row)?)
    }
    fn finish(&self, acc: Mean, _key: &[Scalar]) -> Option<f64> {
        (acc.count > 0).then(|| {
            let exact = acc.sum / acc.count as f64;
            if exact.is_finite() { exact } else { acc.running }
        })
    }
}

/// `g.min(..)` and `g.max(..)`.
pub struct Extreme<V> {
    expr: ExprId,
    largest: bool,
    _value: PhantomData<fn() -> V>,
}
impl<V> ObserveValue<Option<Scalar>> for Extreme<V> {
    #[inline]
    fn observe_value(&self, acc: &mut Option<Scalar>, v: Scalar) -> Result<(), EvalError> {
        if v == Scalar::Null {
            return Ok(());
        }
        let replace = match acc {
            None => true,
            Some(best) => {
                if self.largest {
                    v > *best
                } else {
                    v < *best
                }
            }
        };
        if replace {
            *acc = Some(v);
        }
        Ok(())
    }
}
impl<T: Queryable, I, V: ColumnType> GroupShape<T, I> for Extreme<V> {
    type Acc = Option<Scalar>;
    type Out = Option<V>;
    fn init(&self) -> Option<Scalar> {
        None
    }
    fn observe(&self, acc: &mut Option<Scalar>, arena: &PlanArena, row: &T) -> Result<(), EvalError> {
        self.observe_value(acc, value(arena, self.expr, row)?)
    }
    fn finish(&self, acc: Option<Scalar>, _key: &[Scalar]) -> Option<V> {
        acc.map(V::from_scalar)
    }
}

/// `g.rows()`.
pub struct Rows<I>(PhantomData<fn() -> I>);
impl<T: Queryable, I> GroupShape<T, I> for Rows<I> {
    type Acc = Vec<I>;
    type Out = Vec<I>;
    fn init(&self) -> Vec<I> {
        Vec::new()
    }
    fn observe(&self, _acc: &mut Vec<I>, _arena: &PlanArena, _row: &T) -> Result<(), EvalError> { Ok(()) }
    fn keep(&self, acc: &mut Vec<I>, item: &mut Option<I>) {
        acc.push(item.take().expect("`g.rows()` may appear once in a group projection"));
    }
    fn finish(&self, acc: Vec<I>, _key: &[Scalar]) -> Vec<I> {
        acc
    }
}

macro_rules! tuple_group_shape {
    ($($t:ident . $i:tt),+) => {
        impl<T: Queryable, I, $($t: GroupShape<T, I>),+> GroupShape<T, I> for ($($t,)+) {
            type Acc = ($($t::Acc,)+);
            type Out = ($($t::Out,)+);
            fn init(&self) -> Self::Acc {
                ($(self.$i.init(),)+)
            }
            fn observe(&self, acc: &mut Self::Acc, arena: &PlanArena, row: &T) -> Result<(), EvalError> {
                $(self.$i.observe(&mut acc.$i, arena, row)?;)+
                Ok(())
            }
            fn keep(&self, acc: &mut Self::Acc, item: &mut Option<I>) {
                $(self.$i.keep(&mut acc.$i, item);)+
            }
            fn finish(&self, acc: Self::Acc, key: &[Scalar]) -> Self::Out {
                ($(self.$i.finish(acc.$i, key),)+)
            }
        }
    };
}
tuple_group_shape!(A.0, B.1);
tuple_group_shape!(A.0, B.1, C.2);
tuple_group_shape!(A.0, B.1, C.2, D.3);
tuple_group_shape!(A.0, B.1, C.2, D.3, E.4);
tuple_group_shape!(A.0, B.1, C.2, D.3, E.4, F.5);

impl<S: MemSource, K: FromRow> crate::collections::DefaultVec for Grouped<S, K> {
    type Item = (K, Vec<S::Item>);
    fn materialize(self) -> Vec<Self::Item> { self.into() }
}
impl<S: MemSource, Sh: GroupShape<S::Entity, S::Item>> crate::collections::DefaultVec for Aggregated<S, Sh> {
    type Item = Sh::Out;
    fn materialize(self) -> Vec<Self::Item> { self.run() }
}

/// A grouped projection is a deferred source for the next stage.
impl<S, Sh> LinqSource for Aggregated<S, Sh>
where S: MemSource, Sh: GroupShape<S::Entity, S::Item>, Sh::Out: Queryable {
    type Entity = Sh::Out;
}
impl<S, Sh> MemSource for Aggregated<S, Sh>
where S: MemSource, Sh: GroupShape<S::Entity, S::Item>, Sh::Out: Queryable {
    type Item = Sh::Out;
    const ORDER: OrderState = S::ORDER;
    fn into_items(self) -> Vec<Self::Item> { self.run() }
    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> { self.try_to_vec() }
}

/// A source capable of producing a checked total for a captured numeric expression.
pub trait SumSource: LinqSource {
    type SumResult<V: SumTotal>;
    /// Fold the numeric expression over the ordered rows of this plan. Nulls contribute
    /// nothing, empty input yields zero and an overflowing addition fails immediately.
    fn run_sum<V: SumTotal>(self, plan: LogicalPlan<Self::Entity>, expr: ExprId) -> Self::SumResult<V>;

    /// A direct source field can be read without constructing a selector expression.
    #[doc(hidden)]
    fn run_field_sum<V: SumTotal>(self, mut plan: LogicalPlan<Self::Entity>, field: FieldId) -> Self::SumResult<V> {
        let expr = plan.field_expr(field);
        self.run_sum(plan, expr)
    }
}

/// The widened accumulator type for a numeric column or an optional numeric column.
pub type TotalOf<C> = <<C as Measure>::Base as Summable>::Total;

/// A source capable of returning a count and checked sum over the same selected rows.
pub trait SummarySource: LinqSource {
    type SummaryResult<V: SumTotal>;
    fn run_summary<V: SumTotal>(
        self,
        plan: LogicalPlan<Self::Entity>,
        expr: ExprId,
    ) -> Self::SummaryResult<V>;

    #[doc(hidden)]
    fn run_field_summary<V: SumTotal>(
        self,
        mut plan: LogicalPlan<Self::Entity>,
        field: FieldId,
    ) -> Self::SummaryResult<V> {
        let expr = plan.field_expr(field);
        self.run_summary(plan, expr)
    }
}

/// Measures available to a whole-query `summarize` closure.
pub struct Summary<'a, T: Queryable, O = T, M = crate::ir::WholeRow> {
    plan: RefCell<&'a mut Plan<T, O, M>>,
}

impl<T: Queryable, O: Queryable, M> Summary<'_, T, O, M> {
    /// Counts every selected row, including those with null sum values.
    pub fn count(&self) -> Count {
        Count
    }

    /// Adds the non-null values of the selector with checked arithmetic.
    pub fn sum<P, F>(&self, f: F) -> Sum<TotalOf<P::Out>>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&O::Proxy) -> P,
    {
        Sum { measure: self.plan.borrow_mut().measure(f), _value: PhantomData }
    }
}

/// Whole-query summary requests.
pub trait Summarize: SummarySource {
    /// Returns a count and checked sum over the same rows. An empty input yields two zeros.
    fn summarize<V: SumTotal>(
        self,
        build: impl FnOnce(&Summary<'_, Self::Entity>) -> (Count, Sum<V>),
    ) -> Self::SummaryResult<V> {
        Query::<Self, Self::Entity>::start(self, Plan::new()).summarize(build)
    }
}
impl<S: SummarySource> Summarize for S {}

/// Whole-query aggregate requests.
pub trait Aggregates: SumSource {
    fn sum<P, F>(self, f: F) -> Self::SumResult<TotalOf<P::Out>>
    where
        P: IntoSelect<Self::Entity>, P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        Query::<Self, Self::Entity>::start(self, Plan::new()).sum(f)
    }
    fn avg<P, F>(self, f: F) -> Result<Option<f64>, EvalError>
    where
        Self: MemSource,
        P: IntoSelect<Self::Entity>, P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        Query::<Self, Self::Entity>::start(self, Plan::new()).avg(f)
    }
    fn min<P, F>(self, f: F) -> Result<Option<<P::Out as Measure>::Base>, EvalError>
    where
        Self: MemSource,
        P: IntoSelect<Self::Entity>, P::Out: Measure,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        Query::<Self, Self::Entity>::start(self, Plan::new()).min(f)
    }
    fn max<P, F>(self, f: F) -> Result<Option<<P::Out as Measure>::Base>, EvalError>
    where
        Self: MemSource,
        P: IntoSelect<Self::Entity>, P::Out: Measure,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        Query::<Self, Self::Entity>::start(self, Plan::new()).max(f)
    }
}
impl<S: SumSource> Aggregates for S {}

impl<S: SumSource, O: Queryable, M> Query<S, O, (), M> {
    pub fn sum<P, F>(self, f: F) -> S::SumResult<TotalOf<P::Out>>
    where P: IntoSelect<O>, P::Out: Measure, <P::Out as Measure>::Base: Summable, F: Fn(&O::Proxy) -> P {
        let (source, mut plan) = self.into_parts();
        match plan.measure(f) {
            MeasureExpr::SourceField(field) => source.run_field_sum(plan.logical, field),
            MeasureExpr::Expression(expr) => source.run_sum(plan.logical, expr),
        }
    }
}

impl<S: SummarySource, O: Queryable, M> Query<S, O, (), M> {
    /// Returns `(count, sum)` over the population remaining after the query's stages.
    /// The result of an empty population is `(0, 0)` in the requested numeric types.
    pub fn summarize<V: SumTotal>(
        self,
        build: impl FnOnce(&Summary<'_, S::Entity, O, M>) -> (Count, Sum<V>),
    ) -> S::SummaryResult<V> {
        let (source, mut plan) = self.into_parts();
        let (_, sum) = build(&Summary { plan: RefCell::new(&mut plan) });
        match sum.measure {
            MeasureExpr::SourceField(field) => source.run_field_summary(plan.logical, field),
            MeasureExpr::Expression(expr) => source.run_summary(plan.logical, expr),
        }
    }
}

impl<S: MemSource> SummarySource for S {
    type SummaryResult<V: SumTotal> = Result<(u64, V), EvalError>;

    fn run_summary<V: SumTotal>(self, plan: LogicalPlan<S::Entity>, expr: ExprId) -> Result<(u64, V), EvalError> {
        fold_sum::<_, V, true>(self, &plan, MeasureExpr::Expression(expr))
    }

    fn run_field_summary<V: SumTotal>(self, plan: LogicalPlan<S::Entity>, field: FieldId) -> Result<(u64, V), EvalError> {
        fold_sum::<_, V, true>(self, &plan, MeasureExpr::SourceField(field))
    }
}

impl<S: MemSource> SumSource for S {
    type SumResult<V: SumTotal> = Result<V, EvalError>;
    fn run_sum<V: SumTotal>(self, plan: LogicalPlan<S::Entity>, expr: ExprId) -> Result<V, EvalError> {
        fold_sum::<_, V, false>(self, &plan, MeasureExpr::Expression(expr)).map(|(_, sum)| sum)
    }

    fn run_field_sum<V: SumTotal>(self, plan: LogicalPlan<S::Entity>, field: FieldId) -> Result<V, EvalError> {
        fold_sum::<_, V, false>(self, &plan, MeasureExpr::SourceField(field)).map(|(_, sum)| sum)
    }
}

// Resolve a selector outside the batch loop. A direct read can inline into the consumer,
// independently of the predicate that produced the selection mask.
struct FoldColumn<'a, S: MemSource, F, const COUNT: bool> {
    source: S,
    selection: Selection<'a, S::Entity>,
    observe: F,
}

impl<S: MemSource, F: FnMut(Scalar) -> Result<(), EvalError>, const COUNT: bool> FoldColumn<'_, S, F, COUNT> {
    fn measure(self, plan: &LogicalPlan<S::Entity>, measure: MeasureExpr) -> Result<u64, EvalError> {
        match measure {
            MeasureExpr::SourceField(field) => S::Entity::visit_column(field, self),
            MeasureExpr::Expression(expr) => {
                let arena = plan.arena();
                match arena.node(expr) {
                    ExprNode::Field(field) => S::Entity::visit_column(*field, self),
                    ExprNode::Arith(op, left, right) => {
                        // Bind one field and one current parameter before entering the scan.
                        let binding = match (arena.node(*left), arena.node(*right)) {
                            (ExprNode::Field(field), ExprNode::Param(param)) => Some((*field, *param, true)),
                            (ExprNode::Param(param), ExprNode::Field(field)) => Some((*field, *param, false)),
                            _ => None,
                        };
                        if let Some((field, parameter, field_on_left)) = binding {
                            if let Scalar::I64(argument) = arena.params[parameter.0 as usize] {
                                let FoldColumn { source, selection, mut observe } = self;
                                return S::Entity::visit_column(field, FoldColumn::<_, _, COUNT> {
                                    source,
                                    selection,
                                    observe: |value| observe(match value {
                                        Scalar::I64(n) if field_on_left => Scalar::I64(op.checked(n, argument)?),
                                        Scalar::I64(n) => Scalar::I64(op.checked(argument, n)?),
                                        Scalar::Null => Scalar::Null,
                                        _ => unreachable!("checked arithmetic has an integer operand"),
                                    }),
                                });
                            }
                        }
                        self.run(|row| value(arena, expr, row))
                    }
                    _ => self.run(|row| value(arena, expr, row)),
                }
            }
        }
    }

    fn run(mut self, read: impl Fn(&S::Entity) -> Result<Scalar, EvalError>) -> Result<u64, EvalError> {
        let mut count = 0;
        self.selection.blocks(self.source, |rows, mask| {
            if COUNT {
                count += u64::from(mask.count_ones());
            }
            rows.visit(mask, |row| (self.observe)(read(row)?))?;
            Ok(true)
        })?;
        Ok(count)
    }
}

impl<S: MemSource, F: FnMut(Scalar) -> Result<(), EvalError>, const COUNT: bool> ColumnVisitor<S::Entity> for FoldColumn<'_, S, F, COUNT> {
    type Out = Result<u64, EvalError>;
    fn column<C: ColumnType>(self, read: impl Fn(&S::Entity) -> &C) -> Self::Out {
        self.run(|row| read(row).to_scalar().finite())
    }
    fn indirect(self, field: crate::ir::FieldId) -> Self::Out {
        self.run(|row| row.field_scalar(field).finite())
    }
}

struct FoldSum<'a, S: MemSource, V: SumTotal, const COUNT: bool> {
    source: S,
    selection: Selection<'a, S::Entity>,
    _total: PhantomData<fn() -> V>,
}

impl<S: MemSource, V: SumTotal, const COUNT: bool> FoldSum<'_, S, V, COUNT> {
    #[inline]
    fn measure(self, plan: &LogicalPlan<S::Entity>, measure: MeasureExpr) -> Result<(u64, V), EvalError> {
        match measure {
            MeasureExpr::SourceField(field) => S::Entity::visit_column(field, self),
            MeasureExpr::Expression(expr) => {
                let arena = plan.arena();
                match arena.node(expr) {
                    ExprNode::Field(field) => S::Entity::visit_column(*field, self),
                    ExprNode::Arith(op, left, right) => {
                        let binding = match (arena.node(*left), arena.node(*right)) {
                            (ExprNode::Field(field), ExprNode::Param(param)) => Some((*field, *param, true)),
                            (ExprNode::Param(param), ExprNode::Field(field)) => Some((*field, *param, false)),
                            _ => None,
                        };
                        if let Some((field, parameter, field_on_left)) = binding {
                            if let Scalar::I64(argument) = arena.params[parameter.0 as usize] {
                                let FoldSum { source, selection, .. } = self;
                                let mut total = V::ZERO;
                                let count = S::Entity::visit_column(
                                    field,
                                    FoldColumn::<_, _, COUNT> {
                                        source,
                                        selection,
                                        observe: |value| {
                                            match value {
                                                Scalar::I64(n) => {
                                                    let computed = if field_on_left {
                                                        op.checked(n, argument)?
                                                    } else {
                                                        op.checked(argument, n)?
                                                    };
                                                    total = total
                                                        .add_i64(computed)
                                                        .ok_or(EvalError::ArithmeticOverflow)?;
                                                }
                                                Scalar::Null => {}
                                                _ => unreachable!("checked arithmetic has an integer operand"),
                                            }
                                            Ok(())
                                        },
                                    },
                                )?;
                                return Ok((count, total));
                            }
                        }
                        self.run_scalar(|row| value(arena, expr, row))
                    }
                    _ => self.run_scalar(|row| value(arena, expr, row)),
                }
            }
        }
    }

    #[inline]
    fn run_scalar(mut self, read: impl Fn(&S::Entity) -> Result<Scalar, EvalError>) -> Result<(u64, V), EvalError> {
        let mut count = 0;
        let mut total = V::ZERO;
        self.selection.blocks(self.source, |rows, mask| {
            if COUNT {
                count += u64::from(mask.count_ones());
            }
            rows.visit(mask, |row| {
                let val = read(row)?;
                total = total.add(&val).ok_or(EvalError::ArithmeticOverflow)?;
                Ok(())
            })?;
            Ok(true)
        })?;
        Ok((count, total))
    }
}

impl<S: MemSource, V: SumTotal, const COUNT: bool> ColumnVisitor<S::Entity> for FoldSum<'_, S, V, COUNT> {
    type Out = Result<(u64, V), EvalError>;
    #[inline]
    fn column<C: ColumnType>(mut self, read: impl Fn(&S::Entity) -> &C) -> Self::Out {
        use crate::entity::SumRead;
        match C::SUM_READ {
            Some(SumRead::Signed(get)) => {
                let mut count = 0;
                let mut total = V::ZERO;
                self.selection.blocks(self.source, |rows, mask| {
                    if COUNT {
                        count += u64::from(mask.count_ones());
                    }
                    rows.visit(mask, |row| {
                        if let Some(n) = get(read(row)) {
                            total = total.add_i64(n).ok_or(EvalError::ArithmeticOverflow)?;
                        }
                        Ok(())
                    })?;
                    Ok(true)
                })?;
                Ok((count, total))
            }
            Some(SumRead::Unsigned(get)) => {
                let mut count = 0;
                let mut total = V::ZERO;
                self.selection.blocks(self.source, |rows, mask| {
                    if COUNT {
                        count += u64::from(mask.count_ones());
                    }
                    rows.visit(mask, |row| {
                        if let Some(n) = get(read(row)) {
                            total = total.add_u64(n).ok_or(EvalError::ArithmeticOverflow)?;
                        }
                        Ok(())
                    })?;
                    Ok(true)
                })?;
                Ok((count, total))
            }
            Some(SumRead::Float(get)) => {
                let mut count = 0;
                let mut total = V::ZERO;
                self.selection.blocks(self.source, |rows, mask| {
                    if COUNT {
                        count += u64::from(mask.count_ones());
                    }
                    rows.visit(mask, |row| {
                        if let Some(n) = get(read(row)) {
                            total = total.add_f64(n)?;
                        }
                        Ok(())
                    })?;
                    Ok(true)
                })?;
                Ok((count, total))
            }
            None => self.run_scalar(|row| read(row).to_scalar().finite()),
        }
    }
    #[inline]
    fn indirect(self, field: crate::ir::FieldId) -> Self::Out {
        self.run_scalar(|row| row.field_scalar(field).finite())
    }
}

fn fold_sum<S: MemSource, V: SumTotal, const COUNT: bool>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    measure: MeasureExpr,
) -> Result<(u64, V), EvalError> {
    let (source, selection) = prepare(source, plan)?;
    let consumer = FoldSum::<_, V, COUNT> { source, selection, _total: PhantomData };
    consumer.measure(plan, measure)
}

fn fold_rows<S, Sh>(source: S, plan: &LogicalPlan<S::Entity>, expr: ExprId, shape: Sh) -> Result<Sh::Out, EvalError>
where S: MemSource, Sh: GroupShape<S::Entity, S::Item> + ObserveValue<Sh::Acc> {
    let mut acc = shape.init();
    let (source, selection) = prepare(source, plan)?;
    let consumer = FoldColumn::<_, _, false> { source, selection, observe: |v| shape.observe_value(&mut acc, v) };
    consumer.measure(plan, MeasureExpr::Expression(expr))?;
    Ok(shape.finish(acc, &[]))
}

impl<S: MemSource, O: Queryable, M> Query<S, O, (), M> {
    fn fold_measure<P, F, Sh>(self, f: F, shape: impl FnOnce(ExprId) -> Sh) -> Result<Sh::Out, EvalError>
    where P: IntoSelect<O>, P::Out: Measure, F: Fn(&O::Proxy) -> P, Sh: GroupShape<S::Entity, S::Item> + ObserveValue<Sh::Acc> {
        let (source, mut plan) = self.into_parts();
        let expr = match plan.measure(f) {
            MeasureExpr::SourceField(field) => plan.logical.field_expr(field),
            MeasureExpr::Expression(expr) => expr,
        };
        fold_rows(source, &plan, expr, shape(expr))
    }
    pub fn avg<P, F>(self, f: F) -> Result<Option<f64>, EvalError>
    where
        P: IntoSelect<O>, P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&<O as Queryable>::Proxy) -> P,
    {
        self.fold_measure(f, |expr| Avg { expr })
    }
    pub fn min<P, F>(self, f: F) -> Result<Option<<P::Out as Measure>::Base>, EvalError>
    where
        P: IntoSelect<O>, P::Out: Measure,
        F: Fn(&<O as Queryable>::Proxy) -> P,
    {
        self.fold_measure(f, |expr| Extreme { expr, largest: false, _value: PhantomData })
    }
    pub fn max<P, F>(self, f: F) -> Result<Option<<P::Out as Measure>::Base>, EvalError>
    where
        P: IntoSelect<O>, P::Out: Measure,
        F: Fn(&<O as Queryable>::Proxy) -> P,
    {
        self.fold_measure(f, |expr| Extreme { expr, largest: true, _value: PhantomData })
    }
}

// ============================================================================
// Destinations
// ============================================================================

impl<S: MemSource, Sh: GroupShape<S::Entity, S::Item>> IntoIterator for Aggregated<S, Sh> {
    type Item = Sh::Out;
    type IntoIter = std::vec::IntoIter<Sh::Out>;
    fn into_iter(self) -> Self::IntoIter {
        self.run().into_iter()
    }
}

impl<O, S: MemSource, Sh: GroupShape<S::Entity, S::Item, Out = O>> From<Aggregated<S, Sh>> for Vec<O> {
    fn from(a: Aggregated<S, Sh>) -> Self {
        a.run()
    }
}
impl<O, S: MemSource, Sh: GroupShape<S::Entity, S::Item, Out = O>> From<Aggregated<S, Sh>> for VecDeque<O> {
    fn from(a: Aggregated<S, Sh>) -> Self {
        a.run().into()
    }
}
impl<A: Eq + Hash, B, H: BuildHasher + Default, S: MemSource, Sh: GroupShape<S::Entity, S::Item, Out = (A, B)>>
    From<Aggregated<S, Sh>> for HashMap<A, B, H>
{
    fn from(a: Aggregated<S, Sh>) -> Self {
        a.run().into_iter().collect()
    }
}
impl<A: Ord, B, S: MemSource, Sh: GroupShape<S::Entity, S::Item, Out = (A, B)>> From<Aggregated<S, Sh>> for BTreeMap<A, B> {
    fn from(a: Aggregated<S, Sh>) -> Self {
        a.run().into_iter().collect()
    }
}

/// `for (key, members) in source.group_by(..)`.
impl<S: MemSource, K: FromRow> IntoIterator for Grouped<S, K> {
    type Item = (K, Vec<S::Item>);
    type IntoIter = std::vec::IntoIter<(K, Vec<S::Item>)>;
    fn into_iter(self) -> Self::IntoIter {
        self.with_members().run().into_iter()
    }
}
impl<I, K: FromRow, S: MemSource<Item = I>> From<Grouped<S, K>> for Vec<(K, Vec<I>)> {
    fn from(g: Grouped<S, K>) -> Self {
        g.with_members().run()
    }
}
impl<I, K: FromRow + Eq + Hash, H: BuildHasher + Default, S: MemSource<Item = I>> From<Grouped<S, K>> for HashMap<K, Vec<I>, H> {
    fn from(g: Grouped<S, K>) -> Self {
        g.with_members().run().into_iter().collect()
    }
}
impl<I, K: FromRow + Ord, S: MemSource<Item = I>> From<Grouped<S, K>> for BTreeMap<K, Vec<I>> {
    fn from(g: Grouped<S, K>) -> Self {
        g.with_members().run().into_iter().collect()
    }
}
impl<I, K: GroupKey, S: MemSource<Item = I>> From<Grouped<S, K>> for Groups<K, I> {
    fn from(g: Grouped<S, K>) -> Self {
        let entries = g.with_members().run();
        let index = entries.iter().enumerate().map(|(at, (k, _))| (scalars(k), at)).collect();
        Groups { entries, index }
    }
}

fn scalars<K: GroupKey>(key: &K) -> Vec<Scalar> {
    let mut out = Vec::with_capacity(K::WIDTH);
    key.key_scalars(&mut out);
    out
}

// ============================================================================
// `Groups`: the grouped result
// ============================================================================

/// The groups of a query, in order of first appearance, with lookup by key. Read-only: it hands
/// out its keys and members and has no method that changes them.
pub struct Groups<K, M> {
    entries: Vec<(K, Vec<M>)>,
    index: HashMap<Vec<Scalar>, usize>,
}

impl<K, M> Groups<K, M> {
    /// How many groups there are.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The keys, in order of first appearance.
    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.entries.iter().map(|(k, _)| k)
    }

    /// Every group, in order of first appearance.
    pub fn iter(&self) -> GroupsIter<'_, K, M> {
        GroupsIter(self.entries.iter())
    }
}

impl<K: GroupKey, M> Groups<K, M> {
    /// The members of the group with this key. A key that has no group has no members: the
    /// result is empty, not an error.
    pub fn get(&self, key: &K) -> Members<'_, M> {
        Members(self.index.get(&scalars(key)).map_or(&[], |&at| &self.entries[at].1))
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.index.contains_key(&scalars(key))
    }
}

pub struct GroupsIter<'g, K, M>(std::slice::Iter<'g, (K, Vec<M>)>);
impl<'g, K, M> Iterator for GroupsIter<'g, K, M> {
    type Item = (&'g K, Members<'g, M>);
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, members)| (k, Members(members)))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}
impl<K, M> ExactSizeIterator for GroupsIter<'_, K, M> {}

impl<'g, K, M> IntoIterator for &'g Groups<K, M> {
    type Item = (&'g K, Members<'g, M>);
    type IntoIter = GroupsIter<'g, K, M>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<K, M> IntoIterator for Groups<K, M> {
    type Item = (K, Vec<M>);
    type IntoIter = std::vec::IntoIter<(K, Vec<M>)>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

/// The members of one group: a slice, in the stream's order. Members that are references are
/// also a query source, so a group can be queried again: `groups.get(&k).query(|t| t.open)`.
pub struct Members<'g, M>(&'g [M]);
impl<M> Clone for Members<'_, M> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<M> Copy for Members<'_, M> {}
impl<'g, M> Members<'g, M> {
    pub fn as_slice(&self) -> &'g [M] {
        self.0
    }
}
impl<M> Deref for Members<'_, M> {
    type Target = [M];
    fn deref(&self) -> &[M] {
        self.0
    }
}
impl<'g, M> IntoIterator for Members<'g, M> {
    type Item = &'g M;
    type IntoIter = std::slice::Iter<'g, M>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}
impl<'a, T: Queryable> LinqSource for Members<'_, &'a T> {
    type Entity = T;
}
impl<'a, T: Queryable> MemSource for Members<'_, &'a T> {
    type Item = &'a T;
    const ORDER: OrderState = OrderState::TotalOrder;
    fn exact_len(&self) -> Option<usize> { Some(self.0.len()) }
    fn try_visit_until(self, mut visit: impl FnMut(&'a T) -> Result<bool, EvalError>) -> Result<(), EvalError> {
        for &row in self.0 {
            if !visit(row)? { break; }
        }
        Ok(())
    }
    fn as_rows(&self) -> Option<crate::collections::prepared::Rows<'_, T>> {
        Some(crate::collections::prepared::Rows::Refs(self.0))
    }
    fn into_items(self) -> Vec<&'a T> {
        self.0.to_vec()
    }
}
