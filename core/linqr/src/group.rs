//! Grouping, whole-query measures, and aggregate execution.
//!
//! `source.group_by(|t| key)` partitions the rows a query yields. What is built from each group is
//! decided by what is asked for:
//!
//! * a portable projection `.select(|g| (g.key(), g.count(), g.points.sum(), g.points.min(), g.points.max(), g.points.avg()))`
//!   lowers into [`LogicalStage::Group`] inside [`Plan`] / [`Query`],
//!   so subsequent filters, sorts, windows, and terminals run in memory or push down server-side
//!   on capable database adapters;
//! * on in-memory [`MemSource`] collections, member-retaining destinations (`Groups<K, _>`,
//!   `HashMap<K, Vec<_>>`, `BTreeMap<K, Vec<_>>`, `Vec<(K, Vec<_>)>`, iteration, or projections
//!   containing `g.rows()`) borrow or move the group members directly.

use crate::capture::{BuilderId, LeafTerm, Val, capture_values};
use crate::collections::{
    MemSource, ProjectedMembers,
    prepared::{ColumnVisitor, Selection, prepare},
    visit_selected,
};
use crate::entity::{ColumnType, FromRow, Queryable};
use crate::ir::{
    AggregateAcc, AggregateOp, CaptureError, EvalError, ExprId, ExprNode, GroupSlot, GroupSpec,
    GroupWindowSpec, LogicalPlan, LogicalStage, Mean, OrderState, Plan, PlanArena, Projected,
    Scalar, SortDir, SortSpec, ValueKind, WholeRow, WholeRowMode, eval_expr, eval_group_row,
};
use crate::join::QueryInput;
use crate::query::{Collect, IntoSelect, LinqSource, MeasureExpr, Query};
use crate::question::{Measures, Question};
use std::borrow::{Borrow, Cow};
use std::collections::HashMap;
use std::marker::PhantomData;
use std::ops::Deref;

// ============================================================================
// Keys
// ============================================================================

/// A group key: one column value, or a tuple of up to eight.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be used as a `.group_by(...)` key",
    note = "group keys must be a single non-vector, non-float column or a tuple of up to eight columns"
)]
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
tuple_group_key!(A.0, B.1, C.2, D.3);
tuple_group_key!(A.0, B.1, C.2, D.3, E.4);
tuple_group_key!(A.0, B.1, C.2, D.3, E.4, F.5);
tuple_group_key!(A.0, B.1, C.2, D.3, E.4, F.5, G.6);
tuple_group_key!(A.0, B.1, C.2, D.3, E.4, F.5, G.6, H.7);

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
    pub fn group_by<P, F>(&self, f: F) -> PlanGrouped<T, P::Out>
    where
        P: IntoSelect<T>,
        F: Fn(&T::Proxy) -> P,
    {
        let mut plan: Plan<T> = Plan::from_logical(self.logical.clone());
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
        F: Fn(Group<T, K, ()>) -> Sh,
    {
        let shape = Group::build(&mut self.plan, f);
        append_group_stage::<T, Sh::Out>(self.plan, self.key, shape)
    }

    /// Orders rows inside each partition before slicing per group with `.skip(..)` / `.take(..)`.
    pub fn order_by<O, F>(self, f: F) -> PlanGroupWindow<T, K>
    where
        O: crate::query::IntoOrder<T>,
        F: Fn(&T::Proxy) -> O,
    {
        PlanGroupWindow {
            plan: self.plan,
            key: self.key,
            order: Vec::new(),
            skip: 0,
            _key: PhantomData,
        }
        .order_by(f)
    }

    /// Skips the first `n` rows inside each partition.
    pub fn skip(self, n: usize) -> PlanGroupWindow<T, K> {
        PlanGroupWindow {
            plan: self.plan,
            key: self.key,
            order: Vec::new(),
            skip: n,
            _key: PhantomData,
        }
    }

    /// Keeps up to `n` rows inside each partition, returning an ordinary [`Plan<T>`].
    pub fn take(self, n: usize) -> Plan<T> {
        PlanGroupWindow::<T, K> {
            plan: self.plan,
            key: self.key,
            order: Vec::new(),
            skip: 0,
            _key: PhantomData,
        }
        .take(n)
    }

    /// Keeps the highest `n` rows per partition ordered descending by `f`.
    pub fn top<O, F>(self, n: usize, f: F) -> Plan<T>
    where
        O: crate::query::IntoOrder<T>,
        F: Fn(&T::Proxy) -> O,
    {
        let mut window = self.order_by(f);
        for spec in &mut window.order {
            spec.dir = match spec.dir {
                SortDir::Asc => SortDir::Desc,
                SortDir::Desc => SortDir::Asc,
            };
        }
        window.take(n)
    }

    /// Keeps the lowest `n` rows per partition ordered ascending by `f`.
    pub fn bottom<O, F>(self, n: usize, f: F) -> Plan<T>
    where
        O: crate::query::IntoOrder<T>,
        F: Fn(&T::Proxy) -> O,
    {
        self.order_by(f).take(n)
    }
}

/// A detached per-group window builder (`group_by(..).order_by(..).skip(..).take(..)`).
pub struct PlanGroupWindow<T: Queryable, K> {
    plan: Plan<T>,
    key: Vec<ExprId>,
    order: Vec<SortSpec>,
    skip: usize,
    _key: PhantomData<fn() -> K>,
}

impl<T: Queryable, K> PlanGroupWindow<T, K> {
    /// Refines the within-partition sort stably (later `.order_by` becomes primary, matching `Plan::order_by`).
    pub fn order_by<O, F>(mut self, f: F) -> Self
    where
        O: crate::query::IntoOrder<T>,
        F: Fn(&T::Proxy) -> O,
    {
        let mut next = O::lower(&mut self.plan.logical.data_mut().arena, f);
        next.extend(self.order);
        self.order = next;
        self
    }

    /// Skips an additional `n` rows within each partition.
    pub fn skip(mut self, n: usize) -> Self {
        self.skip = self.skip.saturating_add(n);
        self
    }

    /// Keeps up to `n` rows per partition after any `skip`, returning an ordinary [`Plan<T>`].
    pub fn take(self, n: usize) -> Plan<T> {
        self.finish(Some(n))
    }

    /// Finalizes an unbounded per-group window (such as `.skip(1)` without a `.take(..)`).
    pub fn into_plan(self) -> Plan<T> {
        self.finish(None)
    }

    fn finish(mut self, take: Option<usize>) -> Plan<T> {
        if self.plan.capture_error().is_none() {
            let data = self.plan.logical.data_mut();
            let invalid_key = self
                .key
                .iter()
                .any(|&k| matches!(data.arena.ty(k).kind, ValueKind::Vector(_)));
            let invalid_order = self
                .order
                .iter()
                .any(|s| matches!(data.arena.ty(s.expr).kind, ValueKind::Vector(_)));
            if invalid_key || invalid_order {
                data.arena.refuse(CaptureError::InvalidOperands);
            } else {
                data.stages.push(LogicalStage::GroupWindow(GroupWindowSpec {
                    keys: self.key,
                    order: self.order,
                    skip: self.skip,
                    take,
                }));
            }
        }
        self.plan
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
    pub fn group_by<P, F>(&self, f: F) -> ProjectedPlanGrouped<T, O, P::Out>
    where
        P: IntoSelect<O>,
        F: Fn(&O::Proxy) -> P,
    {
        ProjectedPlanGrouped {
            base: self.clone(),
            inner: O::plan().group_by(f),
        }
    }
}

impl<T: Queryable, O: Queryable, K> ProjectedPlanGrouped<T, O, K> {
    /// Projects each group using a portable group shape, producing a projected plan on `T`.
    pub fn select<Sh, F>(self, f: F) -> Plan<T, Sh::Out, Projected>
    where
        Sh: PortableGroupShape,
        F: Fn(Group<O, K, ()>) -> Sh,
    {
        self.base.then(&self.inner.select(f))
    }
}

fn append_group_stage<T: Queryable, Out: FromRow>(
    mut plan: Plan<T>,
    keys: Vec<ExprId>,
    shape: Result<impl PortableGroupShape, CaptureError>,
) -> Plan<T, Out, Projected> {
    let Ok(shape) = shape else {
        return Plan::from_logical(plan.logical);
    };
    let mut slots = Vec::with_capacity(Out::WIDTH);
    shape.push_slots(&mut |slot| slots.push(slot));
    debug_assert_eq!(slots.len(), Out::WIDTH);
    append_slots(&mut plan.logical, keys, slots, false);
    Plan::from_logical(plan.logical)
}

pub(crate) fn append_slots<T: Queryable>(
    plan: &mut LogicalPlan<T>,
    keys: Vec<ExprId>,
    slots: Vec<GroupSlot>,
    distinct: bool,
) {
    if plan.capture_error().is_some() {
        return;
    }
    let data = plan.data_mut();
    let generation = data
        .stages
        .iter()
        .filter(|s| matches!(s, LogicalStage::Group(_) | LogicalStage::Analytic(_)))
        .count() as u16;
    let projections: Vec<ExprId> = slots
        .iter()
        .enumerate()
        .map(|(i, slot)| {
            let ty = slot.output_type(&data.arena, &keys);
            data.arena.intern_checked(ExprNode::GroupSlot {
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
        distinct,
    }));
    data.projections = projections;
}

/// A bound per-group window builder (`source.group_by(..).order_by(..).skip(..).take(..)`).
pub struct GroupWindow<S: LinqSource, K, I = S> {
    source: I,
    inner: PlanGroupWindow<S::Entity, K>,
}

impl<S: LinqSource, K, I: QueryInput<S>> GroupWindow<S, K, I> {
    /// Refines the within-partition sort stably (later `.order_by` becomes primary).
    pub fn order_by<O, F>(mut self, f: F) -> Self
    where
        O: crate::query::IntoOrder<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> O,
    {
        self.inner = self.inner.order_by(f);
        self
    }

    /// Skips an additional `n` rows within each partition.
    pub fn skip(mut self, n: usize) -> Self {
        self.inner = self.inner.skip(n);
        self
    }

    /// Keeps up to `n` rows per partition, returning an ordinary [`Query`].
    pub fn take(self, n: usize) -> Query<S, S::Entity, WholeRow, I> {
        Query::from_input(self.source, self.inner.take(n))
    }

    /// Finalizes an unbounded per-group window, returning an ordinary [`Query`].
    pub fn into_query(self) -> Query<S, S::Entity, WholeRow, I> {
        Query::from_input(self.source, self.inner.into_plan())
    }
}

impl<S: LinqSource, K, I: QueryInput<S>> Grouped<S, K, I> {
    fn into_detached(self) -> (I, PlanGrouped<S::Entity, K>) {
        (
            self.source,
            PlanGrouped {
                plan: self.plan,
                key: self.key,
                _key: PhantomData,
            },
        )
    }

    /// Orders rows inside each partition before slicing per group with `.skip(..)` / `.take(..)`.
    pub fn order_by<O, F>(self, f: F) -> GroupWindow<S, K, I>
    where
        O: crate::query::IntoOrder<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> O,
    {
        let (source, detached) = self.into_detached();
        GroupWindow {
            source,
            inner: detached.order_by(f),
        }
    }

    /// Skips the first `n` rows inside each partition.
    pub fn skip(self, n: usize) -> GroupWindow<S, K, I> {
        let (source, detached) = self.into_detached();
        GroupWindow {
            source,
            inner: detached.skip(n),
        }
    }

    /// Keeps up to `n` rows inside each partition, returning an ordinary [`Query`].
    pub fn take(self, n: usize) -> Query<S, S::Entity, WholeRow, I> {
        let (source, detached) = self.into_detached();
        Query::from_input(source, detached.take(n))
    }

    /// Keeps the highest `n` rows per partition ordered descending by `f`.
    pub fn top<O, F>(self, n: usize, f: F) -> Query<S, S::Entity, WholeRow, I>
    where
        O: crate::query::IntoOrder<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> O,
    {
        let (source, detached) = self.into_detached();
        Query::from_input(source, detached.top(n, f))
    }

    /// Keeps the lowest `n` rows per partition ordered ascending by `f`.
    pub fn bottom<O, F>(self, n: usize, f: F) -> Query<S, S::Entity, WholeRow, I>
    where
        O: crate::query::IntoOrder<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> O,
    {
        let (source, detached) = self.into_detached();
        Query::from_input(source, detached.bottom(n, f))
    }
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
    /// Partitions rows from this source into groups keyed by `f`.
    fn group_by<P, F>(self, f: F) -> Grouped<Self, P::Out>
    where
        P: IntoSelect<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        start(self, Plan::new(), f)
    }
}
impl<S: LinqSource> GroupBy for S {}

impl<S: LinqSource, M: WholeRowMode, I: QueryInput<S>> Query<S, S::Entity, M, I> {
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

/// A projected [`Query<S, O, Projected>`] (such as after `.select(..)` or `Joined::select(..)`)
/// partitioned by a key `K`. Portable `.select(|g| ..)` shapes fuse directly into `S`'s [`Plan`]
/// for full server-side pushdown; member-retaining destinations run in memory when `S: MemSource`.
pub struct ProjectedGrouped<S: LinqSource, O: Queryable, K, I = S> {
    source: I,
    base: Plan<S::Entity, O, Projected>,
    inner: PlanGrouped<O, K>,
}

impl<S: LinqSource, O: Queryable, I: QueryInput<S>> Query<S, O, Projected, I> {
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
pub trait BuildProjectedGroupSelect<S: LinqSource, O: Queryable, K, Sh, I: QueryInput<S>> {
    type Selected;
    fn build(
        source: I,
        base: Plan<S::Entity, O, Projected>,
        inner: PlanGrouped<O, K>,
        shape: Result<Sh, CaptureError>,
    ) -> Self::Selected;
}

impl<S: LinqSource, O: Queryable, K, Sh: PortableGroupShape, I: QueryInput<S>>
    BuildProjectedGroupSelect<S, O, K, Sh, I> for PortableKind
{
    type Selected = Query<S, Sh::Out, Projected, I>;
    fn build(
        source: I,
        base: Plan<S::Entity, O, Projected>,
        inner: PlanGrouped<O, K>,
        shape: Result<Sh, CaptureError>,
    ) -> Self::Selected {
        let suffix = append_group_stage::<O, Sh::Out>(inner.plan, inner.key, shape);
        Query::from_input(source, base.then(&suffix))
    }
}

impl<S, O, K, Sh, I: QueryInput<S>> BuildProjectedGroupSelect<S, O, K, Sh, I> for RowsKind
where
    S: LinqSource,
    O: Queryable,
    ProjectedMembers<S, O>: MemSource<Entity = O>,
    Sh: GroupShape<O, <ProjectedMembers<S, O> as MemSource>::Item>,
{
    type Selected = Aggregated<ProjectedMembers<S, O>, Sh>;
    fn build(
        source: I,
        base: Plan<S::Entity, O, Projected>,
        inner: PlanGrouped<O, K>,
        shape: Result<Sh, CaptureError>,
    ) -> Self::Selected {
        Aggregated {
            source: ProjectedMembers(source.resolve(), base),
            plan: inner.plan,
            key: inner.key,
            shape,
        }
    }
}

impl<S: LinqSource, O: Queryable, K, I: QueryInput<S>> ProjectedGrouped<S, O, K, I> {
    /// Projects each group using `f`, fusing portable shapes into the query plan or
    /// evaluating member-retaining shapes in memory.
    pub fn select<Sh, F>(
        mut self,
        f: F,
    ) -> <Sh::Kind as BuildProjectedGroupSelect<S, O, K, Sh, I>>::Selected
    where
        Sh: SlotKind,
        Sh::Kind: BuildProjectedGroupSelect<S, O, K, Sh, I>,
        F: Fn(Group<O, K, ProjectedMembers<S, O>>) -> Sh,
    {
        let shape = Group::build(&mut self.inner.plan, f);
        <Sh::Kind as BuildProjectedGroupSelect<S, O, K, Sh, I>>::build(
            self.source,
            self.base,
            self.inner,
            shape,
        )
    }

    fn into_mem_grouped(self) -> Grouped<ProjectedMembers<S, O>, K>
    where
        ProjectedMembers<S, O>: MemSource<Entity = O>,
    {
        Grouped {
            source: ProjectedMembers(self.source.resolve(), self.base),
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
    const INPUTS: usize;
    fn inputs(&mut self, owner: BuilderId, visit: &mut dyn FnMut(&mut ExprId)) -> bool;
}

#[doc(hidden)]
pub trait BuildGroupSelect<S: LinqSource, K, Sh, I: QueryInput<S>> {
    type Selected;
    fn build(
        source: I,
        plan: Plan<S::Entity>,
        key: Vec<ExprId>,
        shape: Result<Sh, CaptureError>,
    ) -> Self::Selected;
}

impl<S: LinqSource, K, Sh: PortableGroupShape, I: QueryInput<S>> BuildGroupSelect<S, K, Sh, I>
    for PortableKind
{
    type Selected = Query<S, Sh::Out, Projected, I>;
    fn build(
        source: I,
        plan: Plan<S::Entity>,
        key: Vec<ExprId>,
        shape: Result<Sh, CaptureError>,
    ) -> Self::Selected {
        let grouped_plan = append_group_stage::<S::Entity, Sh::Out>(plan, key, shape);
        Query::from_input(source, grouped_plan)
    }
}

impl<S: MemSource, K, Sh: GroupShape<S::Entity, S::Item>, I: QueryInput<S>>
    BuildGroupSelect<S, K, Sh, I> for RowsKind
{
    type Selected = Aggregated<S, Sh>;
    fn build(
        source: I,
        plan: Plan<S::Entity>,
        key: Vec<ExprId>,
        shape: Result<Sh, CaptureError>,
    ) -> Self::Selected {
        Aggregated {
            source: source.resolve(),
            plan,
            key,
            shape,
        }
    }
}

impl<S: LinqSource, K, I: QueryInput<S>> Grouped<S, K, I> {
    /// Folds each group into one row. Portable shapes (`g.key()`, `g.count()`, `g.points.sum()`,
    /// `g.points.min()`, `g.points.max()`, `g.points.avg()`, and tuples thereof) return a [`Query`] usable across
    /// in-memory and database sources; shapes requesting `g.rows()` return an in-memory
    /// [`Aggregated`] result.
    pub fn select<Sh, F>(self, f: F) -> <Sh::Kind as BuildGroupSelect<S, K, Sh, I>>::Selected
    where
        Sh: SlotKind,
        Sh::Kind: BuildGroupSelect<S, K, Sh, I>,
        F: Fn(Group<S::Entity, K, S>) -> Sh,
    {
        let Grouped {
            source,
            mut plan,
            key,
            ..
        } = self;
        let shape = Group::build(&mut plan, f);
        <Sh::Kind as BuildGroupSelect<S, K, Sh, I>>::build(source, plan, key, shape)
    }
}

impl<S: MemSource, K, I: QueryInput<S>> Grouped<S, K, I> {
    fn with_members(self) -> Aggregated<S, (Key<K>, Rows<S::Item>)>
    where
        K: FromRow,
    {
        self.select(|g| (g.key(), g.rows()))
    }
}

/// An in-memory grouped query retaining member slices (`g.rows()`).
pub struct Aggregated<S: MemSource, Sh> {
    source: S,
    plan: Plan<S::Entity>,
    key: Vec<ExprId>,
    shape: Result<Sh, CaptureError>,
}

impl<S: MemSource, Sh: GroupShape<S::Entity, S::Item>> Aggregated<S, Sh> {
    fn eval_vec(self) -> Result<Vec<Sh::Out>, EvalError> {
        let Aggregated {
            source,
            plan,
            key,
            shape,
        } = self;
        let shape = shape.map_err(EvalError::Capture)?;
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

    /// Materializes the requested group rows, reporting expression and accumulation errors.
    pub fn all(self) -> Result<Vec<Sh::Out>, EvalError> {
        self.eval_vec()
    }

    /// Collects the requested group rows into `Dest`.
    pub fn collect<Dest: Collect<Sh::Out>>(self) -> Result<Dest, EvalError> {
        self.all().map(Dest::from_vec)
    }
}

fn value<T: Queryable>(arena: &PlanArena, e: ExprId, row: &T) -> Result<Scalar, EvalError> {
    eval_expr(&arena.nodes, &arena.params, e, row)
}

mod destinations;
mod eval;
mod shapes;

pub use destinations::Groups;
pub(crate) use eval::eval_mem_aggregate;
pub use eval::{MeasureFold, TotalOf};
pub use shapes::{
    Avg, Count, Extreme, Group, GroupShape, Key, Measure, PortableGroupShape, Rows, Sum, SumTotal,
    Summable,
};
