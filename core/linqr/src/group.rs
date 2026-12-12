//! Grouping, whole-query measures, and the unified [`AggregateSource`] contract.
//!
//! `source.group_by(|t| key)` partitions the rows a query yields. What is built from each group is
//! decided by what is asked for:
//!
//! * a portable projection `.select(|g| (g.key, g.count(), g.sum(|t| t.points), g.min(..), g.max(..), g.avg(..)))`
//!   lowers into [`LogicalStage::Group`](crate::ir::LogicalStage::Group) inside [`Plan`] / [`Query`],
//!   so subsequent filters, sorts, windows, and terminals run in memory or push down server-side
//!   on capable database adapters;
//! * on in-memory [`MemSource`] collections, member-retaining destinations (`Groups<K, _>`,
//!   `HashMap<K, Vec<_>>`, `BTreeMap<K, Vec<_>>`, `Vec<(K, Vec<_>)>`, iteration, or projections
//!   containing `g.rows()`) borrow or move the group members directly.

use crate::collections::{
    prepared::{prepare, ColumnVisitor, Selection},
    visit_selected, MemSource,
};
use crate::entity::{ColumnType, FromRow, Queryable};
use crate::join::QueryInput;
use crate::question::{Question, Measures};
use crate::ir::{
    eval_expr, eval_group_row, eval_post_group_stages, AggregateAcc, AggregateOp, EvalError,
    ExprId, ExprNode, FieldId, GroupFold, GroupSlot, GroupSpec, LogicalPlan, LogicalStage,
    Mean, OrderState, Plan, PlanArena, Projected, Real, Scalar, ValueKind, WholeRow, WholeRowMode,
};
use crate::query::{Collect, IntoSelect, LinqSource, MeasureExpr, Query};
use std::borrow::Borrow;
use std::cell::RefCell;
use std::collections::HashMap;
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
// Detached and bound `group_by`
// ============================================================================

/// A detached `Plan` partitioned by a key, awaiting `.select(|g| ..)`.
pub struct PlanGrouped<T: Queryable, K> {
    plan: Plan<T>,
    key: Vec<ExprId>,
    _key: PhantomData<fn() -> K>,
}

impl<T: Queryable, M: WholeRowMode> Plan<T, T, M> {
    /// Partitions the rows surviving preceding stages by `f`. Follow with `.select(|g| ..)` to
    /// produce a reusable grouped [`Plan<T, Out, Projected>`].
    pub fn group_by<P, F>(self, f: F) -> PlanGrouped<T, P::Out>
    where
        P: IntoSelect<T>,
        F: Fn(&T::Proxy) -> P,
    {
        let mut plan: Plan<T> = Plan::from_logical(self.logical);
        let key = P::lower(&mut plan.logical.data_mut().arena, f);
        PlanGrouped {
            plan,
            key,
            _key: PhantomData,
        }
    }
}

impl<T: Queryable, K> PlanGrouped<T, K> {
    /// Folds each group into one projected row of keys and aggregates, returning an ordinary
    /// [`Plan<T, Sh::Out, Projected>`] that supports further `.query`, `.order_by`, `.skip`,
    /// `.take`, `.select`, and adapter pushdown.
    pub fn select<Sh, F>(mut self, f: F) -> Plan<T, Sh::Out, Projected>
    where
        Sh: PortableGroupShape,
        F: FnOnce(&Group<T, K, ()>) -> Sh,
    {
        let group = Group {
            key: Key(PhantomData),
            arena: RefCell::new(std::mem::take(&mut self.plan.logical.data_mut().arena)),
            _marker: PhantomData,
        };
        let shape = f(&group);
        self.plan.logical.data_mut().arena = group.arena.into_inner();
        append_group_stage::<T, Sh::Out>(self.plan, self.key, &shape)
    }
}

/// A projected detached [`Plan<T, O, Projected>`] partitioned by a key `K`, awaiting `.select(|g| ..)`.
pub struct ProjectedPlanGrouped<T: Queryable, O: Queryable, K> {
    base: Plan<T, O, Projected>,
    inner: PlanGrouped<O, K>,
}

impl<T: Queryable, O: Queryable> Plan<T, O, Projected> {
    /// Partitions projected rows `O` by `f`, rewriting keys and subsequent group measures through
    /// the current projection into one fused [`Plan`].
    pub fn group_by<P, F>(self, f: F) -> ProjectedPlanGrouped<T, O, P::Out>
    where
        P: IntoSelect<O>,
        F: Fn(&O::Proxy) -> P,
    {
        ProjectedPlanGrouped {
            base: self,
            inner: O::plan().group_by(f),
        }
    }
}

impl<T: Queryable, O: Queryable, K> ProjectedPlanGrouped<T, O, K> {
    pub fn select<Sh, F>(mut self, f: F) -> Plan<T, Sh::Out, Projected>
    where
        Sh: PortableGroupShape,
        F: FnOnce(&Group<O, K, ()>) -> Sh,
    {
        let group = Group {
            key: Key(PhantomData),
            arena: RefCell::new(std::mem::take(&mut self.inner.plan.logical.data_mut().arena)),
            _marker: PhantomData,
        };
        let shape = f(&group);
        self.inner.plan.logical.data_mut().arena = group.arena.into_inner();
        let suffix = append_group_stage::<O, Sh::Out>(self.inner.plan, self.inner.key, &shape);
        self.base.then(&suffix)
    }
}

fn append_group_stage<T: Queryable, Out: FromRow>(
    mut plan: Plan<T>,
    keys: Vec<ExprId>,
    shape: &impl PortableGroupShape,
) -> Plan<T, Out, Projected> {
    let data = plan.logical.data_mut();
    let mut slots = Vec::new();
    shape.push_slots(
        &mut |fid| data.arena.intern(ExprNode::Field(fid)),
        keys.len(),
        &mut slots,
    );
    debug_assert_eq!(slots.len(), Out::WIDTH);
    append_slots(&mut plan.logical, keys, slots);
    Plan::from_logical(plan.logical)
}

pub(crate) fn append_slots<T: Queryable>(
    plan: &mut LogicalPlan<T>, keys: Vec<ExprId>, slots: Vec<GroupSlot>,
) {
    let data = plan.data_mut();
    let generation = data
        .stages
        .iter()
        .filter(|s| matches!(s, LogicalStage::Group(_)))
        .count() as u16;
    let projections: Vec<ExprId> = slots
        .iter()
        .enumerate()
        .map(|(i, slot)| {
            let ty = slot.output_type(&data.arena, &keys);
            data.arena.intern(ExprNode::GroupSlot {
                generation,
                slot: i as u16,
                ty,
            })
        })
        .collect();
    data.stages.push(LogicalStage::Group(GroupSpec {
        generation,
        keys,
        slots,
        distinct: false,
    }));
    data.projections = projections;
    data.projection_start = data.stages.len();
    data.refresh_mask();
}

/// A query whose rows are partitioned by a key. Built by `group_by`; consumed by `.select(..)`
/// (portable across all sources, or retaining `g.rows()` on in-memory sources) or by in-memory
/// member destinations (`Groups`, `HashMap`, `BTreeMap`, `Vec`, `for .. in`).
pub struct Grouped<S: LinqSource, K, I = S> {
    source: I,
    plan: Plan<S::Entity>,
    key: Vec<ExprId>,
    _key: PhantomData<fn() -> K>,
}

fn start<S, P, F, I: QueryInput<S>>(
    source: I,
    mut plan: Plan<S::Entity>,
    f: F,
) -> Grouped<S, P::Out, I>
where
    S: LinqSource,
    P: IntoSelect<S::Entity>,
    F: Fn(&<S::Entity as Queryable>::Proxy) -> P,
{
    let key = P::lower(&mut plan.logical.data_mut().arena, f);
    Grouped {
        source,
        plan,
        key,
        _key: PhantomData,
    }
}

/// `source.group_by(|t| key)` on any [`LinqSource`].
pub trait GroupBy: LinqSource {
    fn group_by<P, F>(self, f: F) -> Grouped<Self, P::Out>
    where
        P: IntoSelect<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        start(self, Plan::new(), f)
    }
}
impl<S: LinqSource> GroupBy for S {}

impl<S: LinqSource, M: WholeRowMode, I: QueryInput<S>> Query<S, S::Entity, (), M, I> {
    /// Groups the rows this query yields. Stages written before it run before the grouping.
    pub fn group_by<P, F>(self, f: F) -> Grouped<S, P::Out, I>
    where
        P: IntoSelect<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> P,
    {
        let (source, plan) = (self.source, self.plan);
        start(source, Plan::from_logical(plan.logical), f)
    }
}

/// A projected [`Query<S, O, (), Projected>`] (such as after `.select(..)` or `Joined::select(..)`)
/// partitioned by a key `K`. Portable `.select(|g| ..)` shapes fuse directly into `S`'s [`Plan`]
/// for full server-side pushdown; member-retaining destinations run in memory when `S: MemSource`.
pub struct ProjectedGrouped<S: LinqSource, O: Queryable, K, I = S> {
    source: I,
    base: Plan<S::Entity, O, Projected>,
    inner: PlanGrouped<O, K>,
}

impl<S: LinqSource, O: Queryable, I: QueryInput<S>> Query<S, O, (), Projected, I> {
    /// Groups projected rows `O`, preserving server-side pushdown when followed by a portable `.select(|g| ..)`.
    pub fn group_by<P, F>(self, f: F) -> ProjectedGrouped<S, O, P::Out, I>
    where
        P: IntoSelect<O>,
        F: Fn(&O::Proxy) -> P,
    {
        let (source, base) = (self.source, self.plan);
        ProjectedGrouped {
            source,
            base,
            inner: O::plan().group_by(f),
        }
    }
}

#[doc(hidden)]
pub trait BuildProjectedGroupSelect<S: LinqSource, O: Queryable, K, Sh, NextDest, I: QueryInput<S>>
{
    type Selected;
    fn build(
        source: I,
        base: Plan<S::Entity, O, Projected>,
        inner: PlanGrouped<O, K>,
        shape: Sh,
    ) -> Self::Selected;
}

impl<S: LinqSource, O: Queryable, K, Sh: PortableGroupShape, NextDest, I: QueryInput<S>>
    BuildProjectedGroupSelect<S, O, K, Sh, NextDest, I> for PortableKind
{
    type Selected = Query<S, Sh::Out, NextDest, Projected, I>;
    fn build(
        source: I,
        base: Plan<S::Entity, O, Projected>,
        inner: PlanGrouped<O, K>,
        shape: Sh,
    ) -> Self::Selected {
        let suffix = append_group_stage::<O, Sh::Out>(inner.plan, inner.key, &shape);
        Query::from_input(source, base.then(&suffix))
    }
}

impl<S, O, K, Sh, NextDest, I: QueryInput<S>> BuildProjectedGroupSelect<S, O, K, Sh, NextDest, I>
    for RowsKind
where
    S: LinqSource,
    O: Queryable,
    Query<S, O, (), Projected>: MemSource<Entity = O>,
    Sh: GroupShape<O, <Query<S, O, (), Projected> as MemSource>::Item>,
{
    type Selected = Aggregated<Query<S, O, (), Projected>, Sh, NextDest>;
    fn build(
        source: I,
        base: Plan<S::Entity, O, Projected>,
        inner: PlanGrouped<O, K>,
        shape: Sh,
    ) -> Self::Selected {
        Aggregated {
            source: Query::start(source.resolve(), base),
            plan: inner.plan,
            key: inner.key,
            shape,
            _dest: PhantomData,
        }
    }
}

impl<S: LinqSource, O: Queryable, K, I: QueryInput<S>> ProjectedGrouped<S, O, K, I> {
    pub fn select<Sh, NextDest, F>(
        mut self,
        f: F,
    ) -> <Sh::Kind as BuildProjectedGroupSelect<S, O, K, Sh, NextDest, I>>::Selected
    where
        Sh: SlotKind,
        Sh::Kind: BuildProjectedGroupSelect<S, O, K, Sh, NextDest, I>,
        F: FnOnce(&Group<O, K, Query<S, O, (), Projected>>) -> Sh,
    {
        let group = Group {
            key: Key(PhantomData),
            arena: RefCell::new(std::mem::take(&mut self.inner.plan.logical.data_mut().arena)),
            _marker: PhantomData,
        };
        let shape = f(&group);
        self.inner.plan.logical.data_mut().arena = group.arena.into_inner();
        <Sh::Kind as BuildProjectedGroupSelect<S, O, K, Sh, NextDest, I>>::build(
            self.source,
            self.base,
            self.inner,
            shape,
        )
    }

    fn into_mem_grouped(self) -> Grouped<Query<S, O, (), Projected>, K>
    where
        Query<S, O, (), Projected>: MemSource<Entity = O>,
    {
        Grouped {
            source: Query::start(self.source.resolve(), self.base),
            plan: self.inner.plan,
            key: self.inner.key,
            _key: PhantomData,
        }
    }
}

#[doc(hidden)]
pub struct PortableKind;
#[doc(hidden)]
pub struct RowsKind;

#[doc(hidden)]
#[diagnostic::on_unimplemented(message = "a group projection can include `g.rows()` at most once")]
pub trait CombineGroupKind<Rhs> {
    type Out;
}
impl CombineGroupKind<PortableKind> for PortableKind {
    type Out = PortableKind;
}
impl CombineGroupKind<RowsKind> for PortableKind {
    type Out = RowsKind;
}
impl CombineGroupKind<PortableKind> for RowsKind {
    type Out = RowsKind;
}

#[doc(hidden)]
pub trait SlotKind {
    type Kind;
}

#[doc(hidden)]
pub trait BuildGroupSelect<S: LinqSource, K, Sh, NextDest, I: QueryInput<S>> {
    type Selected;
    fn build(source: I, plan: Plan<S::Entity>, key: Vec<ExprId>, shape: Sh) -> Self::Selected;
}

impl<S: LinqSource, K, Sh: PortableGroupShape, NextDest,I:QueryInput<S>> BuildGroupSelect<S, K, Sh, NextDest,I>
    for PortableKind
{
    type Selected = Query<S, Sh::Out, NextDest, Projected, I>;
    fn build(source: I, plan: Plan<S::Entity>, key: Vec<ExprId>, shape: Sh) -> Self::Selected {
        let grouped_plan = append_group_stage::<S::Entity, Sh::Out>(plan, key, &shape);
        Query::from_input(source, grouped_plan)
    }
}

impl<S: MemSource, K, Sh: GroupShape<S::Entity, S::Item>, NextDest, I: QueryInput<S>>
    BuildGroupSelect<S, K, Sh, NextDest, I> for RowsKind
{
    type Selected = Aggregated<S, Sh, NextDest>;
    fn build(source: I, plan: Plan<S::Entity>, key: Vec<ExprId>, shape: Sh) -> Self::Selected {
        Aggregated {
            source: source.resolve(),
            plan,
            key,
            shape,
            _dest: PhantomData,
        }
    }
}

impl<S: LinqSource, K, I: QueryInput<S>> Grouped<S, K, I> {
    /// Folds each group into one row. Portable shapes (`g.key`, `g.count()`, `g.sum(..)`,
    /// `g.min(..)`, `g.max(..)`, `g.avg(..)`, and tuples thereof) return a [`Query`] usable across
    /// in-memory and database sources; shapes requesting `g.rows()` return an in-memory
    /// [`Aggregated`] result.
    pub fn select<Sh, NextDest, F>(
        self,
        f: F,
    ) -> <Sh::Kind as BuildGroupSelect<S, K, Sh, NextDest, I>>::Selected
    where
        Sh: SlotKind,
        Sh::Kind: BuildGroupSelect<S, K, Sh, NextDest, I>,
        F: FnOnce(&Group<S::Entity, K, S>) -> Sh,
    {
        let Grouped {
            source,
            mut plan,
            key,
            ..
        } = self;
        let group = Group {
            key: Key(PhantomData),
            arena: RefCell::new(std::mem::take(&mut plan.logical.data_mut().arena)),
            _marker: PhantomData,
        };
        let shape = f(&group);
        plan.logical.data_mut().arena = group.arena.into_inner();
        <Sh::Kind as BuildGroupSelect<S, K, Sh, NextDest, I>>::build(source, plan, key, shape)
    }
}

impl<S: MemSource, K, I: QueryInput<S>> Grouped<S, K, I> {
    fn with_members(self) -> Aggregated<S, (Key<K>, Rows<S::Item>)>
    where
        K: FromRow,
    {
        self.select(|g| (g.key, g.rows()))
    }
}

/// An in-memory grouped query retaining member slices (`g.rows()`).
pub struct Aggregated<S: MemSource, Sh, Dest = ()> {
    source: S,
    plan: Plan<S::Entity>,
    key: Vec<ExprId>,
    shape: Sh,
    _dest: PhantomData<fn() -> Dest>,
}

impl<S: MemSource, Sh: GroupShape<S::Entity, S::Item>, Dest> Aggregated<S, Sh, Dest> {
    fn eval_vec(self) -> Result<Vec<Sh::Out>, EvalError> {
        let Aggregated {
            source,
            plan,
            key,
            shape,
            ..
        } = self;
        let arena = plan.arena();
        let mut index: HashMap<Vec<Scalar>, usize> = HashMap::new();
        let mut groups: Vec<(Vec<Scalar>, Sh::Acc)> = Vec::new();
        visit_selected(source, &plan, |item| {
            let row: &S::Entity = item.borrow();
            let k: Vec<Scalar> = key
                .iter()
                .map(|&e| value(arena, e, row))
                .collect::<Result<_, _>>()?;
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
        groups
            .into_iter()
            .map(|(k, acc)| shape.finish(acc, &k))
            .collect()
    }
}

impl<S: MemSource, Sh: GroupShape<S::Entity, S::Item>> Aggregated<S, Sh> {
    /// Materializes the requested group rows, reporting expression and accumulation errors.
    pub fn to_vec(self) -> Result<Vec<Sh::Out>, EvalError> {
        self.eval_vec()
    }

    pub fn collect_into<Dest: Collect<Sh::Out>>(self) -> Result<Dest, EvalError> {
        self.to_vec().map(Dest::from_vec)
    }
}

fn value<T: Queryable>(arena: &PlanArena, e: ExprId, row: &T) -> Result<Scalar, EvalError> {
    eval_expr(&arena.nodes, &arena.params, e, row)
}

// ============================================================================
// What a group projection is made of
// ============================================================================

/// The group a `.select(|g| ..)` closure receives.
pub struct Group<T: Queryable, K, S = ()> {
    /// The group's key.
    pub key: Key<K>,
    arena: RefCell<PlanArena>,
    _marker: PhantomData<fn() -> (T, S)>,
}

impl<T: Queryable, K, S> Group<T, K, S> {
    fn lower<P: IntoSelect<T>, F: Fn(&T::Proxy) -> P>(&self, f: F) -> ExprId {
        let ids = P::lower(&mut self.arena.borrow_mut(), f);
        assert!(ids.len() == 1, "an aggregate takes one column expression");
        ids[0]
    }

    /// How many rows the group has.
    pub fn count(&self) -> Count {
        Count
    }

    /// The sum of a numeric expression over the group. Null values are skipped; a group with
    /// nothing to add sums to zero. Overflow is an error.
    pub fn sum<P, F>(&self, f: F) -> Sum<<<P::Out as Measure>::Base as Summable>::Total>
    where
        P: IntoSelect<T>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&T::Proxy) -> P,
    {
        Sum {
            measure: MeasureExpr::Expression(self.lower(f)),
            _value: PhantomData,
        }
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
        Avg {
            expr: self.lower(f),
        }
    }

    /// The smallest non-null value of an expression over the group, or `None` if there is none.
    pub fn min<P, F>(&self, f: F) -> Extreme<<P::Out as Measure>::Base>
    where
        P: IntoSelect<T>,
        P::Out: Measure,
        F: Fn(&T::Proxy) -> P,
    {
        Extreme {
            expr: self.lower(f),
            largest: false,
            _value: PhantomData,
        }
    }

    /// The largest non-null value of an expression over the group, or `None` if there is none.
    pub fn max<P, F>(&self, f: F) -> Extreme<<P::Out as Measure>::Base>
    where
        P: IntoSelect<T>,
        P::Out: Measure,
        F: Fn(&T::Proxy) -> P,
    {
        Extreme {
            expr: self.lower(f),
            largest: true,
            _value: PhantomData,
        }
    }
}

impl<T: Queryable, K, S: MemSource<Entity = T>> Group<T, K, S> {
    /// The group's members, in the stream's order: `&T` from a borrowed source, `T` from an
    /// owned one. Available on in-memory sources only; may appear once in a projection.
    pub fn rows(&self) -> Rows<S::Item> {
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

/// A numeric type `sum` and `avg` can fold. Narrower integers total as `i64`.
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
impl Summable for crate::value::Decimal {
    type Total = crate::value::Decimal;
}

/// The type a sum is held in.
pub trait SumTotal: ColumnType + Copy {
    const ZERO: Self;
    const KIND: ValueKind;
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
        self.add(&Scalar::F64(Real(value)))
            .ok_or(EvalError::ArithmeticOverflow)
    }
}
impl SumTotal for i64 {
    const ZERO: Self = 0;
    const KIND: ValueKind = ValueKind::I64;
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
    const KIND: ValueKind = ValueKind::F64;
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
    const KIND: ValueKind = ValueKind::U64;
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
impl SumTotal for crate::value::Decimal {
    const ZERO: Self = crate::value::Decimal::ZERO;
    const KIND: ValueKind = ValueKind::Decimal;
    #[inline]
    fn add(self, value: &Scalar) -> Option<Self> {
        match value {
            Scalar::Null => Some(self),
            Scalar::Decimal(v) => self.checked_add(*v),
            other => panic!("expected a decimal, got {:?}", other.kind()),
        }
    }
}

/// Portable group projection shape lowerable into [`GroupSlot`]s for in-memory and server pushdown.
pub trait PortableGroupShape {
    type Out: FromRow;
    #[doc(hidden)]
    fn push_slots(
        &self,
        intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        num_keys: usize,
        out: &mut Vec<GroupSlot>,
    );
}

/// Whole-query measure or tuple of measures lowerable into [`AggregateOp`]s for `.summarize(..)`.
pub trait SummaryShape {
    type Out: FromRow;
    #[doc(hidden)]
    fn push_ops(
        &self,
        intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        out: &mut Vec<AggregateOp>,
    );
}

/// One slot of an in-memory group projection, or a tuple of slots. `Acc` is the state kept per
/// group while rows are read; only `Rows` keeps the items themselves.
pub trait GroupShape<T: Queryable, I> {
    type Acc;
    type Out;
    fn init(&self) -> Self::Acc;
    fn observe(&self, acc: &mut Self::Acc, arena: &PlanArena, row: &T) -> Result<(), EvalError>;
    fn keep(&self, _acc: &mut Self::Acc, _item: &mut Option<I>) {}
    fn finish(&self, acc: Self::Acc, key: &[Scalar]) -> Result<Self::Out, EvalError>;
}

/// `g.key`.
pub struct Key<K>(PhantomData<fn() -> K>);
impl<K> Clone for Key<K> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<K> Copy for Key<K> {}
impl<K> SlotKind for Key<K> {
    type Kind = PortableKind;
}
impl<K: FromRow> PortableGroupShape for Key<K> {
    type Out = K;
    fn push_slots(
        &self,
        _intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        num_keys: usize,
        out: &mut Vec<GroupSlot>,
    ) {
        for idx in 0..num_keys {
            out.push(GroupSlot::Key(idx));
        }
    }
}
impl<T: Queryable, I, K: FromRow> GroupShape<T, I> for Key<K> {
    type Acc = ();
    type Out = K;
    fn init(&self) {}
    fn observe(&self, _acc: &mut (), _arena: &PlanArena, _row: &T) -> Result<(), EvalError> {
        Ok(())
    }
    fn finish(&self, _acc: (), key: &[Scalar]) -> Result<K, EvalError> {
        Ok(K::try_from_row(&mut key.iter().cloned())?)
    }
}

/// `g.count()`.
pub struct Count;
impl SlotKind for Count {
    type Kind = PortableKind;
}
impl PortableGroupShape for Count {
    type Out = u64;
    fn push_slots(
        &self,
        _intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        _num_keys: usize,
        out: &mut Vec<GroupSlot>,
    ) {
        out.push(GroupSlot::Aggregate(AggregateOp::Count));
    }
}
impl SummaryShape for Count {
    type Out = u64;
    fn push_ops(
        &self,
        _intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        out: &mut Vec<AggregateOp>,
    ) {
        out.push(AggregateOp::Count);
    }
}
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
    fn finish(&self, acc: u64, _key: &[Scalar]) -> Result<u64, EvalError> {
        Ok(acc)
    }
}

/// `g.sum(..)`.
pub struct Sum<V> {
    measure: MeasureExpr,
    _value: PhantomData<fn() -> V>,
}
impl<V> SlotKind for Sum<V> {
    type Kind = PortableKind;
}
impl<V: SumTotal> PortableGroupShape for Sum<V> {
    type Out = V;
    fn push_slots(
        &self,
        intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        _num_keys: usize,
        out: &mut Vec<GroupSlot>,
    ) {
        let expr = match self.measure {
            MeasureExpr::SourceField(fid) => intern_field(fid),
            MeasureExpr::Expression(e) => e,
        };
        out.push(GroupSlot::Aggregate(AggregateOp::Sum {
            expr,
            total: V::KIND,
        }));
    }
}
impl<V: SumTotal> SummaryShape for Sum<V> {
    type Out = V;
    fn push_ops(
        &self,
        intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        out: &mut Vec<AggregateOp>,
    ) {
        let expr = match self.measure {
            MeasureExpr::SourceField(fid) => intern_field(fid),
            MeasureExpr::Expression(e) => e,
        };
        out.push(AggregateOp::Sum {
            expr,
            total: V::KIND,
        });
    }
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
    fn finish(&self, acc: V, _key: &[Scalar]) -> Result<V, EvalError> {
        Ok(acc)
    }
}

/// `g.avg(..)`.
pub struct Avg {
    expr: ExprId,
}
impl SlotKind for Avg {
    type Kind = PortableKind;
}
impl PortableGroupShape for Avg {
    type Out = Option<f64>;
    fn push_slots(
        &self,
        _intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        _num_keys: usize,
        out: &mut Vec<GroupSlot>,
    ) {
        out.push(GroupSlot::Aggregate(AggregateOp::Avg { expr: self.expr }));
    }
}
impl SummaryShape for Avg {
    type Out = Option<f64>;
    fn push_ops(
        &self,
        _intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        out: &mut Vec<AggregateOp>,
    ) {
        out.push(AggregateOp::Avg { expr: self.expr });
    }
}

impl ObserveValue<Mean> for Avg {
    #[inline]
    fn observe_value(&self, acc: &mut Mean, v: Scalar) -> Result<(), EvalError> {
        acc.push(v)
    }
}
impl<T: Queryable, I> GroupShape<T, I> for Avg {
    type Acc = Mean;
    type Out = Option<f64>;
    fn init(&self) -> Mean {
        Mean::default()
    }
    fn observe(&self, acc: &mut Mean, arena: &PlanArena, row: &T) -> Result<(), EvalError> {
        self.observe_value(acc, value(arena, self.expr, row)?)
    }
    fn finish(&self, acc: Mean, _key: &[Scalar]) -> Result<Option<f64>, EvalError> {
        Ok(acc.finish())
    }
}

/// `g.min(..)` and `g.max(..)`.
pub struct Extreme<V> {
    expr: ExprId,
    largest: bool,
    _value: PhantomData<fn() -> V>,
}
impl<V> SlotKind for Extreme<V> {
    type Kind = PortableKind;
}
impl<V: ColumnType> PortableGroupShape for Extreme<V> {
    type Out = Option<V>;
    fn push_slots(
        &self,
        _intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        _num_keys: usize,
        out: &mut Vec<GroupSlot>,
    ) {
        let op = if self.largest {
            AggregateOp::Max { expr: self.expr }
        } else {
            AggregateOp::Min { expr: self.expr }
        };
        out.push(GroupSlot::Aggregate(op));
    }
}
impl<V: ColumnType> SummaryShape for Extreme<V> {
    type Out = Option<V>;
    fn push_ops(
        &self,
        _intern_field: &mut dyn FnMut(FieldId) -> ExprId,
        out: &mut Vec<AggregateOp>,
    ) {
        let op = if self.largest {
            AggregateOp::Max { expr: self.expr }
        } else {
            AggregateOp::Min { expr: self.expr }
        };
        out.push(op);
    }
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
    fn finish(&self, acc: Option<Scalar>, _key: &[Scalar]) -> Result<Option<V>, EvalError> {
        Ok(acc.map(V::try_from_scalar).transpose()?)
    }
}

/// `g.rows()`.
pub struct Rows<I>(PhantomData<fn() -> I>);
impl<I> SlotKind for Rows<I> {
    type Kind = RowsKind;
}
impl<T: Queryable, I> GroupShape<T, I> for Rows<I> {
    type Acc = Vec<I>;
    type Out = Vec<I>;
    fn init(&self) -> Vec<I> {
        Vec::new()
    }
    fn observe(&self, _acc: &mut Vec<I>, _arena: &PlanArena, _row: &T) -> Result<(), EvalError> {
        Ok(())
    }
    fn keep(&self, acc: &mut Vec<I>, item: &mut Option<I>) {
        acc.extend(item.take());
    }
    fn finish(&self, acc: Vec<I>, _key: &[Scalar]) -> Result<Vec<I>, EvalError> {
        Ok(acc)
    }
}

impl<A: SlotKind, B: SlotKind> SlotKind for (A, B)
where
    A::Kind: CombineGroupKind<B::Kind>,
{
    type Kind = <A::Kind as CombineGroupKind<B::Kind>>::Out;
}

impl<A: SlotKind, B: SlotKind, C: SlotKind> SlotKind for (A, B, C)
where
    A::Kind: CombineGroupKind<B::Kind>,
    <A::Kind as CombineGroupKind<B::Kind>>::Out: CombineGroupKind<C::Kind>,
{
    type Kind = <<A::Kind as CombineGroupKind<B::Kind>>::Out as CombineGroupKind<C::Kind>>::Out;
}

impl<A: SlotKind, B: SlotKind, C: SlotKind, D: SlotKind> SlotKind for (A, B, C, D)
where
    A::Kind: CombineGroupKind<B::Kind>,
    <A::Kind as CombineGroupKind<B::Kind>>::Out: CombineGroupKind<C::Kind>,
    <<A::Kind as CombineGroupKind<B::Kind>>::Out as CombineGroupKind<C::Kind>>::Out:
        CombineGroupKind<D::Kind>,
{
    type Kind =
        <<<A::Kind as CombineGroupKind<B::Kind>>::Out as CombineGroupKind<C::Kind>>::Out as CombineGroupKind<
            D::Kind,
        >>::Out;
}

impl<A: SlotKind, B: SlotKind, C: SlotKind, D: SlotKind, E: SlotKind> SlotKind for (A, B, C, D, E)
where
    A::Kind: CombineGroupKind<B::Kind>,
    <A::Kind as CombineGroupKind<B::Kind>>::Out: CombineGroupKind<C::Kind>,
    <<A::Kind as CombineGroupKind<B::Kind>>::Out as CombineGroupKind<C::Kind>>::Out:
        CombineGroupKind<D::Kind>,
    <<<A::Kind as CombineGroupKind<B::Kind>>::Out as CombineGroupKind<C::Kind>>::Out as CombineGroupKind<
        D::Kind,
    >>::Out: CombineGroupKind<E::Kind>,
{
    type Kind = <<<<A::Kind as CombineGroupKind<B::Kind>>::Out as CombineGroupKind<
        C::Kind,
    >>::Out as CombineGroupKind<D::Kind>>::Out as CombineGroupKind<E::Kind>>::Out;
}

impl<A: SlotKind, B: SlotKind, C: SlotKind, D: SlotKind, E: SlotKind, F: SlotKind> SlotKind
    for (A, B, C, D, E, F)
where
    A::Kind: CombineGroupKind<B::Kind>,
    <A::Kind as CombineGroupKind<B::Kind>>::Out: CombineGroupKind<C::Kind>,
    <<A::Kind as CombineGroupKind<B::Kind>>::Out as CombineGroupKind<C::Kind>>::Out:
        CombineGroupKind<D::Kind>,
    <<<A::Kind as CombineGroupKind<B::Kind>>::Out as CombineGroupKind<C::Kind>>::Out as CombineGroupKind<
        D::Kind,
    >>::Out: CombineGroupKind<E::Kind>,
    <<<<A::Kind as CombineGroupKind<B::Kind>>::Out as CombineGroupKind<
        C::Kind,
    >>::Out as CombineGroupKind<D::Kind>>::Out as CombineGroupKind<E::Kind>>::Out:
        CombineGroupKind<F::Kind>,
{
    type Kind = <<<<<A::Kind as CombineGroupKind<B::Kind>>::Out as CombineGroupKind<
        C::Kind,
    >>::Out as CombineGroupKind<D::Kind>>::Out as CombineGroupKind<E::Kind>>::Out as CombineGroupKind<
        F::Kind,
    >>::Out;
}

macro_rules! tuple_group_shape {
    ($($t:ident . $i:tt),+) => {
        impl<$($t: PortableGroupShape),+> PortableGroupShape for ($($t,)+) {
            type Out = ($($t::Out,)+);
            fn push_slots(
                &self,
                intern_field: &mut dyn FnMut(FieldId) -> ExprId,
                num_keys: usize,
                out: &mut Vec<GroupSlot>,
            ) {
                $(self.$i.push_slots(intern_field, num_keys, out);)+
            }
        }

        impl<$($t: SummaryShape),+> SummaryShape for ($($t,)+) {
            type Out = ($($t::Out,)+);
            fn push_ops(
                &self,
                intern_field: &mut dyn FnMut(FieldId) -> ExprId,
                out: &mut Vec<AggregateOp>,
            ) {
                $(self.$i.push_ops(intern_field, out);)+
            }
        }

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
            fn finish(&self, acc: Self::Acc, key: &[Scalar]) -> Result<Self::Out, EvalError> {
                Ok(($(self.$i.finish(acc.$i, key)?,)+))
            }
        }
    };
}
tuple_group_shape!(A.0, B.1);
tuple_group_shape!(A.0, B.1, C.2);
tuple_group_shape!(A.0, B.1, C.2, D.3);
tuple_group_shape!(A.0, B.1, C.2, D.3, E.4);
tuple_group_shape!(A.0, B.1, C.2, D.3, E.4, F.5);

/// An in-memory member-keeping grouped projection is a deferred source for the next stage.
impl<S, Sh> LinqSource for Aggregated<S, Sh>
where
    S: MemSource,
    Sh: GroupShape<S::Entity, S::Item>,
    Sh::Out: Queryable,
{
    type Entity = Sh::Out;
}
impl<S, Sh> MemSource for Aggregated<S, Sh>
where
    S: MemSource,
    Sh: GroupShape<S::Entity, S::Item>,
    Sh::Out: Queryable,
{
    type Item = Sh::Out;
    const ORDER: OrderState = S::ORDER;
    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        self.to_vec()
    }
}

// ============================================================================
// Unified `AggregateSource`
// ============================================================================

/// The widened accumulator type for a numeric column or an optional numeric column.
pub type TotalOf<C> = <<C as Measure>::Base as Summable>::Total;

/// A source capable of folding one or more [`AggregateOp`]s over the selected population.
pub trait AggregateSource: LinqSource {
    type AggregateResult<Out: FromRow>;

    fn run_aggregate<Out: FromRow>(
        self,
        plan: LogicalPlan<Self::Entity>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateResult<Out>;

    /// Fast path for single-field `.sum(|p| p.field)` (avoids detaching shared plan arenas).
    #[doc(hidden)]
    fn run_field_sum<V: SumTotal>(
        self,
        mut plan: LogicalPlan<Self::Entity>,
        field: FieldId,
    ) -> Self::AggregateResult<V> {
        let expr = plan.field_expr(field);
        self.run_aggregate(
            plan,
            vec![AggregateOp::Sum {
                expr,
                total: V::KIND,
            }],
        )
    }

    /// Fast path for single-expression `.sum(|p| ..)`.
    #[doc(hidden)]
    fn run_expr_sum<V: SumTotal>(
        self,
        plan: LogicalPlan<Self::Entity>,
        expr: ExprId,
    ) -> Self::AggregateResult<V> {
        self.run_aggregate(
            plan,
            vec![AggregateOp::Sum {
                expr,
                total: V::KIND,
            }],
        )
    }
}

/// Measures available to a whole-query `summarize` closure.
pub struct Summary<'a, T: Queryable, O = T, M = WholeRow> {
    plan: RefCell<&'a mut Plan<T, O, M>>,
}

impl<T: Queryable, O: Queryable, M> Summary<'_, T, O, M> {
    fn lower_one<P: IntoSelect<O>, F: Fn(&O::Proxy) -> P>(&self, f: F) -> ExprId {
        let mut plan = self.plan.borrow_mut();
        match plan.measure(f) {
            MeasureExpr::SourceField(fid) => plan.logical.field_expr(fid),
            MeasureExpr::Expression(expr) => expr,
        }
    }

    /// Counts every selected row, including those with null measure values.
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
        Sum {
            measure: self.plan.borrow_mut().measure(f),
            _value: PhantomData,
        }
    }

    /// The mean of non-null numeric values as `Option<f64>`.
    pub fn avg<P, F>(&self, f: F) -> Avg
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&O::Proxy) -> P,
    {
        Avg {
            expr: self.lower_one(f),
        }
    }

    /// The smallest non-null value, or `None`.
    pub fn min<P, F>(&self, f: F) -> Extreme<<P::Out as Measure>::Base>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        F: Fn(&O::Proxy) -> P,
    {
        Extreme {
            expr: self.lower_one(f),
            largest: false,
            _value: PhantomData,
        }
    }

    /// The largest non-null value, or `None`.
    pub fn max<P, F>(&self, f: F) -> Extreme<<P::Out as Measure>::Base>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        F: Fn(&O::Proxy) -> P,
    {
        Extreme {
            expr: self.lower_one(f),
            largest: true,
            _value: PhantomData,
        }
    }
}

/// Whole-query multi-measure summary requests.
pub trait Summarize: AggregateSource {
    /// Folds one or more measures (`count`, `sum`, `min`, `max`, `avg`, or tuples thereof) over
    /// the selected population in a single request.
    fn summarize<Sh: SummaryShape>(
        self,
        build: impl FnOnce(&Summary<'_, Self::Entity>) -> Sh,
    ) -> Self::AggregateResult<Sh::Out> {
        Query::<Self, Self::Entity>::start(self, Plan::new()).summarize(build)
    }
}
impl<S: AggregateSource> Summarize for S {}

/// Whole-query single-measure aggregate requests (`sum`, `avg`, `min`, `max`).
pub trait Aggregates: AggregateSource {
    fn sum<P, F>(self, f: F) -> Self::AggregateResult<TotalOf<P::Out>>
    where
        P: IntoSelect<Self::Entity>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        Query::<Self, Self::Entity>::start(self, Plan::new()).sum(f)
    }

    fn avg<P, F>(self, f: F) -> Self::AggregateResult<Option<f64>>
    where
        P: IntoSelect<Self::Entity>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        Query::<Self, Self::Entity>::start(self, Plan::new()).avg(f)
    }

    fn min<P, F>(self, f: F) -> Self::AggregateResult<Option<<P::Out as Measure>::Base>>
    where
        P: IntoSelect<Self::Entity>,
        P::Out: Measure,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        Query::<Self, Self::Entity>::start(self, Plan::new()).min(f)
    }

    fn max<P, F>(self, f: F) -> Self::AggregateResult<Option<<P::Out as Measure>::Base>>
    where
        P: IntoSelect<Self::Entity>,
        P::Out: Measure,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        Query::<Self, Self::Entity>::start(self, Plan::new()).max(f)
    }
}
impl<S: AggregateSource> Aggregates for S {}

impl<S: AggregateSource, O: Queryable, M, I: crate::join::QueryInput<S>> Query<S, O, (), M, I> {
    pub fn sum<P, F>(self, f: F) -> S::AggregateResult<TotalOf<P::Out>>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&O::Proxy) -> P,
    {
        let (source, mut plan) = self.into_parts();
        match plan.measure(f) {
            MeasureExpr::SourceField(field) => source.run_field_sum(plan.logical, field),
            MeasureExpr::Expression(expr) => source.run_expr_sum(plan.logical, expr),
        }
    }

    pub fn avg<P, F>(self, f: F) -> S::AggregateResult<Option<f64>>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&O::Proxy) -> P,
    {
        let (source, plan) = self.into_parts();
        plan.avg(f).execute(source)
    }

    pub fn min<P, F>(self, f: F) -> S::AggregateResult<Option<<P::Out as Measure>::Base>>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        F: Fn(&O::Proxy) -> P,
    {
        let (source, plan) = self.into_parts();
        plan.min(f).execute(source)
    }

    pub fn max<P, F>(self, f: F) -> S::AggregateResult<Option<<P::Out as Measure>::Base>>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        F: Fn(&O::Proxy) -> P,
    {
        let (source, plan) = self.into_parts();
        plan.max(f).execute(source)
    }

    pub fn summarize<Sh: SummaryShape>(
        self,
        build: impl FnOnce(&Summary<'_, S::Entity, O, M>) -> Sh,
    ) -> S::AggregateResult<Sh::Out> {
        let (source, plan) = self.into_parts();
        plan.summarize(build).execute(source)
    }
}

impl<T: Queryable, O: Queryable, M> Plan<T, O, M> {
    pub fn sum<P, F>(self, f: F) -> Question<T, Measures<TotalOf<P::Out>>>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&O::Proxy) -> P,
    {
        self.summarize(|g| g.sum(f))
    }

    pub fn avg<P, F>(self, f: F) -> Question<T, Measures<Option<f64>>>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        <P::Out as Measure>::Base: Summable,
        F: Fn(&O::Proxy) -> P,
    {
        self.summarize(|g| g.avg(f))
    }

    pub fn min<P, F>(self, f: F) -> Question<T, Measures<Option<<P::Out as Measure>::Base>>>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        F: Fn(&O::Proxy) -> P,
    {
        self.summarize(|g| g.min(f))
    }

    pub fn max<P, F>(self, f: F) -> Question<T, Measures<Option<<P::Out as Measure>::Base>>>
    where
        P: IntoSelect<O>,
        P::Out: Measure,
        F: Fn(&O::Proxy) -> P,
    {
        self.summarize(|g| g.max(f))
    }

    pub fn summarize<Sh: SummaryShape>(
        mut self,
        build: impl FnOnce(&Summary<'_, T, O, M>) -> Sh,
    ) -> Question<T, Measures<Sh::Out>> {
        let shape = {
            let summary = Summary {
                plan: RefCell::new(&mut self),
            };
            build(&summary)
        };
        let mut ops = Vec::new();
        shape.push_ops(&mut |fid| self.logical.field_expr(fid), &mut ops);
        Question::new(self.logical, Measures::new(ops))
    }
}

// ============================================================================
// In-memory `AggregateSource` implementation (with `SumRead` register fast paths)
// ============================================================================

impl<S: MemSource> AggregateSource for S {
    type AggregateResult<Out: FromRow> = Result<Out, EvalError>;

    #[inline]
    fn run_field_sum<V: SumTotal>(
        self,
        plan: LogicalPlan<S::Entity>,
        field: FieldId,
    ) -> Result<V, EvalError> {
        fold_sum::<_, V, false>(self, &plan, MeasureExpr::SourceField(field)).map(|(_, sum)| sum)
    }

    #[inline]
    fn run_expr_sum<V: SumTotal>(
        self,
        plan: LogicalPlan<S::Entity>,
        expr: ExprId,
    ) -> Result<V, EvalError> {
        if plan.has_group() {
            return eval_mem_grouped_aggregate(self, &plan, &[AggregateOp::Sum { expr, total: V::KIND }]);
        }
        fold_sum::<_, V, false>(self, &plan, MeasureExpr::Expression(expr)).map(|(_, sum)| sum)
    }

    fn run_aggregate<Out: FromRow>(
        self,
        plan: LogicalPlan<S::Entity>,
        ops: Vec<AggregateOp>,
    ) -> Result<Out, EvalError> {
        if plan.has_group() {
            return eval_mem_grouped_aggregate(self, &plan, &ops);
        }
        // A saved sum and a count/sum pair share the immediate checked fold.
        let single = match ops.as_slice() {
            [AggregateOp::Sum { expr, total }] => Some((*expr, *total, false)),
            [AggregateOp::Count, AggregateOp::Sum { expr, total }] => Some((*expr, *total, true)),
            _ => None,
        };
        if let Some((expr, total, count)) = single {
            fn reduce<S: MemSource, V: SumTotal>(
                source: S, plan: &LogicalPlan<S::Entity>, expr: ExprId, count: bool
            ) -> Result<impl Iterator<Item=Scalar>, EvalError> {
                let expr = MeasureExpr::Expression(expr);
                let (n, sum) = if count { fold_sum::<_, V, true>(source, plan, expr)? }
                               else { fold_sum::<_, V, false>(source, plan, expr)? };
                Ok(count.then_some(Scalar::U64(n)).into_iter().chain(std::iter::once(sum.to_scalar())))
            }
            return Ok(match total {
                ValueKind::I64 => Out::try_from_row(&mut reduce::<_, i64>(self, &plan, expr, count)?)?,
                ValueKind::U64 => Out::try_from_row(&mut reduce::<_, u64>(self, &plan, expr, count)?)?,
                ValueKind::F64 => Out::try_from_row(&mut reduce::<_, f64>(self, &plan, expr, count)?)?,
                ValueKind::Decimal => Out::try_from_row(&mut reduce::<_, crate::value::Decimal>(self, &plan, expr, count)?)?,
                other => unreachable!("unexpected sum total kind: {other:?}"),
            });
        }
        // Fast path for single-measure `min` / `max` / `avg` via `FoldColumn` direct field visitor.
        if let [op] = ops.as_slice() {
            if let Some(expr) = op.expr() {
                let mut acc = AggregateAcc::from_op(*op);
                let (source, selection) = prepare(self, &plan)?;
                let consumer = FoldColumn::<_, _, false> {
                    source,
                    selection,
                    observe: |val| acc.step_scalar(val),
                };
                consumer.measure(&plan, MeasureExpr::Expression(expr))?;
                let out_scalar = acc.finish();
                return Ok(Out::try_from_row(&mut std::iter::once(out_scalar))?);
            }
        }
        // General single-pass multi-measure fold over 64-row selection blocks.
        let arena = plan.arena();
        let mut accs: Vec<AggregateAcc> = ops.iter().copied().map(AggregateAcc::from_op).collect();
        let (source, mut selection) = prepare(self, &plan)?;
        selection.blocks(source, |rows, mask| {
            rows.visit(mask, |row| {
                for (acc, &op) in accs.iter_mut().zip(&ops) {
                    match op.expr() {
                        None => acc.step_scalar(Scalar::Null)?,
                        Some(expr) => acc.step_scalar(value(arena, expr, row)?)?,
                    }
                }
                Ok(())
            })?;
            Ok(true)
        })?;
        let scalars: Vec<Scalar> = accs.into_iter().map(AggregateAcc::finish).collect();
        Ok(Out::try_from_row(&mut scalars.into_iter())?)
    }
}

fn eval_mem_grouped_aggregate<S: MemSource, Out: FromRow>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    ops: &[AggregateOp],
) -> Result<Out, EvalError> {
    plan.validate()?;
    let group_pos = plan
        .stages()
        .iter()
        .position(|s| matches!(s, LogicalStage::Group(_)))
        .expect("grouped plan");
    let LogicalStage::Group(spec) = &plan.stages()[group_pos] else {
        unreachable!()
    };
    let arena = plan.arena();
    let mut fold = GroupFold::new(&arena.nodes, &arena.params, spec);
    if group_pos == 0 {
        source.try_for_each_item(|item| fold.observe_entity(item.borrow()))?;
    } else {
        let prefix = crate::collections::prefix_before_group(plan, group_pos);
        visit_selected(source, &prefix, |item| fold.observe_entity(item.borrow()))?;
    }
    let (gen, grouped) = eval_post_group_stages(
        &arena.nodes,
        &arena.params,
        &plan.stages()[group_pos + 1..],
        spec.generation,
        fold.finish(),
    )?;
    let mut accs: Vec<AggregateAcc> = ops.iter().copied().map(AggregateAcc::from_op).collect();
    for row in &grouped {
        for (acc, &op) in accs.iter_mut().zip(ops) {
            match op.expr() {
                None => acc.step_scalar(Scalar::Null)?,
                Some(expr) => {
                    acc.step_scalar(eval_group_row(&arena.nodes, &arena.params, expr, gen, row)?)?
                }
            }
        }
    }
    let scalars: Vec<Scalar> = accs.into_iter().map(AggregateAcc::finish).collect();
    Ok(Out::try_from_row(&mut scalars.into_iter())?)
}

struct FoldColumn<'a, S: MemSource, F, const COUNT: bool> {
    source: S,
    selection: Selection<'a, S::Entity>,
    observe: F,
}

impl<S: MemSource, F: FnMut(Scalar) -> Result<(), EvalError>, const COUNT: bool>
    FoldColumn<'_, S, F, COUNT>
{
    fn measure(self, plan: &LogicalPlan<S::Entity>, measure: MeasureExpr) -> Result<u64, EvalError> {
        match measure {
            MeasureExpr::SourceField(field) => S::Entity::visit_column(field, self),
            MeasureExpr::Expression(expr) => {
                let arena = plan.arena();
                match arena.node(expr) {
                    ExprNode::Field(field) => S::Entity::visit_column(*field, self),
                    ExprNode::Arith(op, left, right) => {
                        let binding = match (arena.node(*left), arena.node(*right)) {
                            (ExprNode::Field(field), ExprNode::Param(param)) => {
                                Some((*field, *param, true))
                            }
                            (ExprNode::Param(param), ExprNode::Field(field)) => {
                                Some((*field, *param, false))
                            }
                            _ => None,
                        };
                        if let Some((field, parameter, field_on_left)) = binding {
                            if let Scalar::I64(argument) = arena.params[parameter.0 as usize] {
                                let FoldColumn {
                                    source,
                                    selection,
                                    mut observe,
                                } = self;
                                return S::Entity::visit_column(
                                    field,
                                    FoldColumn::<_, _, COUNT> {
                                        source,
                                        selection,
                                        observe: |value| {
                                            observe(match value {
                                                Scalar::I64(n) if field_on_left => {
                                                    Scalar::I64(op.checked(n, argument)?)
                                                }
                                                Scalar::I64(n) => {
                                                    Scalar::I64(op.checked(argument, n)?)
                                                }
                                                Scalar::Null => Scalar::Null,
                                                _ => unreachable!(
                                                    "checked arithmetic has an integer operand"
                                                ),
                                            })
                                        },
                                    },
                                );
                            }
                        }
                        self.run(|row| value(arena, expr, row))
                    }
                    _ => self.run(|row| value(arena, expr, row)),
                }
            }
        }
    }

    fn run(
        mut self,
        read: impl Fn(&S::Entity) -> Result<Scalar, EvalError>,
    ) -> Result<u64, EvalError> {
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

impl<S: MemSource, F: FnMut(Scalar) -> Result<(), EvalError>, const COUNT: bool>
    ColumnVisitor<S::Entity> for FoldColumn<'_, S, F, COUNT>
{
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
    fn measure(
        self,
        plan: &LogicalPlan<S::Entity>,
        measure: MeasureExpr,
    ) -> Result<(u64, V), EvalError> {
        match measure {
            MeasureExpr::SourceField(field) => S::Entity::visit_column(field, self),
            MeasureExpr::Expression(expr) => {
                let arena = plan.arena();
                match arena.node(expr) {
                    ExprNode::Field(field) => S::Entity::visit_column(*field, self),
                    ExprNode::Arith(op, left, right) => {
                        let binding = match (arena.node(*left), arena.node(*right)) {
                            (ExprNode::Field(field), ExprNode::Param(param)) => {
                                Some((*field, *param, true))
                            }
                            (ExprNode::Param(param), ExprNode::Field(field)) => {
                                Some((*field, *param, false))
                            }
                            _ => None,
                        };
                        if let Some((field, parameter, field_on_left)) = binding {
                            if let Scalar::I64(argument) = arena.params[parameter.0 as usize] {
                                let FoldSum {
                                    source, selection, ..
                                } = self;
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
                                                _ => unreachable!(
                                                    "checked arithmetic has an integer operand"
                                                ),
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
    fn run_scalar(
        mut self,
        read: impl Fn(&S::Entity) -> Result<Scalar, EvalError>,
    ) -> Result<(u64, V), EvalError> {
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

impl<S: MemSource, V: SumTotal, const COUNT: bool> ColumnVisitor<S::Entity>
    for FoldSum<'_, S, V, COUNT>
{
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
    let consumer = FoldSum::<_, V, COUNT> {
        source,
        selection,
        _total: PhantomData,
    };
    consumer.measure(plan, measure)
}

// ============================================================================
// Destinations for member-retaining in-memory grouping (`Aggregated` and `Grouped`)
// ============================================================================

impl<S: MemSource, K: FromRow, I: QueryInput<S>> Grouped<S, K, I> {
    /// Materializes groups and their members in order of first appearance.
    pub fn to_vec(self) -> Result<Vec<(K, Vec<S::Item>)>, EvalError> {
        self.with_members().to_vec()
    }

    pub fn collect_into<Dest: Collect<(K, Vec<S::Item>)>>(self) -> Result<Dest, EvalError> {
        self.to_vec().map(Dest::from_vec)
    }
}

impl<K: GroupKey, I> Collect<(K, Vec<I>)> for Groups<K, I> {
    fn from_vec(entries: Vec<(K, Vec<I>)>) -> Self {
        let index = entries
            .iter()
            .enumerate()
            .map(|(at, (k, _))| (scalars(k), at))
            .collect();
        Groups { entries, index }
    }
}

impl<S: MemSource, O: Queryable, K: FromRow, I: QueryInput<S>> ProjectedGrouped<S, O, K, I> {
    /// Materializes groups and their projected members in order of first appearance.
    pub fn to_vec(self) -> Result<Vec<(K, Vec<O>)>, EvalError> {
        self.into_mem_grouped().to_vec()
    }

    pub fn collect_into<Dest: Collect<(K, Vec<O>)>>(self) -> Result<Dest, EvalError> {
        self.to_vec().map(Dest::from_vec)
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

/// The groups of a query, in order of first appearance, with lookup by key.
pub struct Groups<K, M> {
    entries: Vec<(K, Vec<M>)>,
    index: HashMap<Vec<Scalar>, usize>,
}

impl<K, M> Groups<K, M> {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.entries.iter().map(|(k, _)| k)
    }

    pub fn iter(&self) -> GroupsIter<'_, K, M> {
        GroupsIter(self.entries.iter())
    }
}

impl<K: GroupKey, M> Groups<K, M> {
    pub fn get(&self, key: &K) -> Members<'_, M> {
        Members(
            self.index
                .get(&scalars(key))
                .map_or(&[], |&at| &self.entries[at].1),
        )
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

/// The members of one group: a slice, in the stream's order.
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
    fn exact_len(&self) -> Option<usize> {
        Some(self.0.len())
    }
    fn try_visit_until(
        self,
        mut visit: impl FnMut(&'a T) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        for &row in self.0 {
            if !visit(row)? {
                break;
            }
        }
        Ok(())
    }
    fn as_rows(&self) -> Option<crate::collections::prepared::Rows<'_, T>> {
        Some(crate::collections::prepared::Rows::Refs(self.0))
    }
    fn try_into_items(self) -> Result<Vec<&'a T>, EvalError> {
        Ok(self.0.to_vec())
    }
}
