//! Standard collections as query sources and destinations.
//!
//! Sources. A borrowed collection (`&[T]`, `&Vec<T>`, `&[T; N]`, `&VecDeque<T>`, `&HashSet<T>`,
//! `&BTreeSet<T>`, and the values of `&HashMap<K, T>` / `&BTreeMap<K, T>`) is queried through
//! references: rows are filtered, sorted and windowed as `&T` and nothing is cloned until the
//! destination asks for owned values. `vec.into_source()` is an owned source: surviving elements
//! are moved into the result.
//!
//! Destinations. `Vec`, `VecDeque`, `Option`, `HashSet`, `BTreeSet`, `HashMap` and `BTreeMap`,
//! chosen by type. A borrowed source also materializes `Vec<&T>`, `VecDeque<&T>`, `Option<&T>`,
//! `HashSet<&T>` and `BTreeSet<&T>` without cloning any row. Terminals return
//! `Result` so expression and decoding errors can reach the caller.

#[doc(hidden)]
pub mod prepared;

use crate::cardinality::Cardinality;
use crate::entity::{ColumnType, FromRow, Queryable};
use crate::ir::{eval_expr, EvalError, LogicalPlan, LogicalStage, OrderState, Plan, Projected, Scalar};
use crate::monitor::{unmonitored_report, ActiveRun, Observe, RunFacts, RunReport};
use crate::query::{Collect, Fetch, IntoFilter, LinqSource, Query};
use crate::rows::{ReadyCursor, RowSource, SyncCursor, SyncRowSource};
use std::any::Any;
use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, Hash};

/// What an in-memory source yields per row: `&T` or `T`.
pub trait MemItem<T: Queryable>: Borrow<T> {
    /// The row as the destination's element type, for a query without a projection.
    fn into_out<Out: FromRow>(self) -> Result<Out, EvalError>;
    #[doc(hidden)]
    fn borrowed_any<'a>(&self) -> Option<&'a dyn Any>
    where
        Self: 'a,
    {
        None
    }
}

fn decode<T: Queryable, Out: FromRow>(row: &T) -> Result<Out, EvalError> {
    match Out::from_entity(row) {
        Some(entity) => Ok(entity),
        None => Ok(Out::try_from_row(&mut row.leaf_scalars().into_iter())?),
    }
}

impl<T: Queryable> MemItem<T> for &T {
    fn into_out<Out: FromRow>(self) -> Result<Out, EvalError> {
        decode(self)
    }
    fn borrowed_any<'a>(&self) -> Option<&'a dyn Any>
    where
        Self: 'a,
    {
        Some(*self as &'a dyn Any)
    }
}

impl<T: Queryable> MemItem<T> for T {
    /// Moves the row out when the destination's element type is the entity itself.
    fn into_out<Out: FromRow>(self) -> Result<Out, EvalError> {
        let mut slot = Some(self);
        if let Some(same) = (&mut slot as &mut dyn Any).downcast_mut::<Option<Out>>() {
            return Ok(same.take().expect("the slot was just filled"));
        }
        decode(slot.as_ref().expect("the slot was not taken"))
    }
}

/// A source whose rows are in memory.
pub trait MemSource: LinqSource {
    type Item: MemItem<Self::Entity>;
    /// What is known about the source's row order before any `order_by`: `TotalOrder` for
    /// sequences and ordered collections (iteration order is deterministic), `UnorderedBag` for
    /// hash-based ones. A window over an unordered source without a total `order_by` selects
    /// arbitrary rows; `Plan::has_nondeterministic_window(S::ORDER)` reports it.
    const ORDER: OrderState;
    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError>;

    /// Validate any upstream capture before demand can discard all rows.
    /// This must never pull input or evaluate a row.
    fn validate_input(&self) -> Result<(), EvalError> { Ok(()) }

    /// Enforces any embedded leaf [`Permit`](crate::guard::Permit) column guards against `plan`.
    #[doc(hidden)]
    fn authorize_mem_plan(
        &self,
        _plan: &LogicalPlan<Self::Entity>,
        _projection: crate::ir::ProjectionAccess<'_>,
    ) -> Result<(), EvalError> {
        Ok(())
    }

    #[doc(hidden)]
    fn collect_mem_guards(
        &self,
        _out: &mut Vec<(&'static crate::entity::Schema, crate::join::LeafPermitChecker)>,
    ) {
    }

    #[doc(hidden)]
    fn open_mem_cursor<'a, Out: 'a>(
        self,
        plan: LogicalPlan<Self::Entity>,
        facts: RunFacts,
        map: impl FnMut(Self::Item, &LogicalPlan<Self::Entity>) -> Result<Out, EvalError> + 'a,
    ) -> Result<(RunFacts, MemRowCursor<'a, Out>), EvalError>
    where
        Self: 'a,
        Self::Item: 'a,
    {
        open_mem_streaming_cursor(self, plan, facts, map)
    }

    #[doc(hidden)]
    fn page_items<'a>(self) -> Result<Box<dyn Iterator<Item = Self::Item> + 'a>, EvalError>
    where Self: 'a, Self::Item: 'a {
        Ok(Box::new(self.try_into_items()?.into_iter()))
    }

    /// Contiguous entity rows, when this source can lend them directly to a prepared scan.
    #[doc(hidden)]
    fn as_rows(&self) -> Option<prepared::Rows<'_, Self::Entity>> { None }

    /// Exact source length when it is already available without visiting any rows.
    #[doc(hidden)]
    fn exact_len(&self) -> Option<usize> { None }

    /// Visit source items until the consumer returns false, preserving source errors.
    fn try_visit_until(self, mut visit: impl FnMut(Self::Item) -> Result<bool, EvalError>) -> Result<(), EvalError> {
        let mut more = true;
        self.try_for_each_item(|item| {
            if more { more = visit(item)?; }
            Ok(())
        })
    }

    /// Visit rows in source order when a terminal can fold them directly.
    fn try_for_each_item(self, visit: impl FnMut(Self::Item) -> Result<(), EvalError>) -> Result<(), EvalError> {
        self.try_into_items()?.into_iter().try_for_each(visit)
    }
}

fn visit_until<I>(items: impl IntoIterator<Item=I>, mut visit: impl FnMut(I) -> Result<bool, EvalError>) -> Result<(), EvalError> {
    for item in items { if !visit(item)? { break; } }
    Ok(())
}

macro_rules! borrowed_source {
    ($(impl[$($g:tt)*] $src:ty, $order:ident, |$s:ident| $items:expr $(, rows = $slice:expr)?;)+) => {$(
        impl<'a, T: Queryable, $($g)*> LinqSource for &'a $src {
            type Entity = T;
            type Family = crate::exec::InMemory;
        }
        impl<'a, T: Queryable, $($g)*> MemSource for &'a $src {
            type Item = &'a T;
            const ORDER: OrderState = OrderState::$order;
            fn exact_len(&self) -> Option<usize> { Some(self.len()) }
            $(fn as_rows(&self) -> Option<prepared::Rows<'_, T>> {
                let $s = *self;
                Some(prepared::Rows::Values($slice))
            })?
            fn try_into_items(self) -> Result<Vec<&'a T>, EvalError> {
                let $s = self;
                Ok($items.collect())
            }
            fn page_items<'p>(self) -> Result<Box<dyn Iterator<Item = Self::Item> + 'p>, EvalError>
            where Self: 'p, Self::Item: 'p {
                let $s = self;
                Ok(Box::new($items))
            }
            fn try_visit_until(self, visit: impl FnMut(Self::Item) -> Result<bool, EvalError>) -> Result<(), EvalError> {
                let $s = self;
                visit_until($items, visit)
            }
            fn try_for_each_item(self, visit: impl FnMut(Self::Item) -> Result<(), EvalError>) -> Result<(), EvalError> {
                let $s = self;
                $items.try_for_each(visit)
            }
        }
    )+};
}
borrowed_source! {
    impl[] [T], TotalOrder, |s| s.iter(), rows = s;
    impl[const N: usize] [T; N], TotalOrder, |s| s.iter(), rows = s;
    impl[] VecDeque<T>, TotalOrder, |s| s.iter();
    impl[] BTreeSet<T>, TotalOrder, |s| s.iter();
    impl[H] HashSet<T, H>, UnorderedBag, |s| s.iter();
    impl[K] BTreeMap<K, T>, TotalOrder, |s| s.values();
    impl[K, H] HashMap<K, T, H>, UnorderedBag, |s| s.values();
}

/// A vector can hold either declared rows or references to them. Both expose the same entity.
pub trait VecElement {
    type Row: Queryable;
    type Borrowed<'a>: MemItem<Self::Row> where Self: 'a;
    fn row(&self) -> Self::Borrowed<'_>;
    #[doc(hidden)]
    fn as_rows(_items: &[Self]) -> Option<prepared::Rows<'_, Self::Row>> where Self: Sized { None }
}
impl<'row, T: Queryable> VecElement for &'row T {
    type Row = T;
    type Borrowed<'a> = &'row T where Self: 'a;
    fn row(&self) -> &'row T { self }
    fn as_rows(items: &[Self]) -> Option<prepared::Rows<'_, T>> {
        Some(prepared::Rows::Refs(items))
    }
}
macro_rules! scalar_vec_elements {
    ($($t:ty),+) => {$(
        impl VecElement for $t {
            type Row = Self;
            type Borrowed<'a> = &'a Self;
            fn row(&self) -> &Self { self }
            fn as_rows(items: &[Self]) -> Option<prepared::Rows<'_, Self>> { Some(prepared::Rows::Values(items)) }
        }
    )+};
}
scalar_vec_elements!(bool, char, i8, i16, i32, i64, u8, u16, u32, u64, f32, f64, String, Vec<u8>,
    crate::Date, crate::Timestamp, crate::Uuid, crate::Decimal);
impl<C: ColumnType> VecElement for Option<C> {
    type Row = Self;
    fn as_rows(items: &[Self]) -> Option<prepared::Rows<'_, Self>> { Some(prepared::Rows::Values(items)) }
    type Borrowed<'a> = &'a Self;
    fn row(&self) -> &Self { self }
}
impl<E: VecElement> LinqSource for &Vec<E> {
    type Entity = E::Row;
    type Family = crate::exec::InMemory;
}
impl<'a, E: VecElement> MemSource for &'a Vec<E> {
    type Item = E::Borrowed<'a>;
    const ORDER: OrderState = OrderState::TotalOrder;
    fn exact_len(&self) -> Option<usize> { Some(self.len()) }
    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> { Ok(self.iter().map(|item| item.row()).collect()) }
    fn page_items<'p>(self) -> Result<Box<dyn Iterator<Item = Self::Item> + 'p>, EvalError>
    where Self: 'p, Self::Item: 'p {
        Ok(Box::new(self.iter().map(|item| item.row())))
    }
    fn as_rows(&self) -> Option<prepared::Rows<'_, Self::Entity>> { E::as_rows(self) }
    fn try_visit_until(self, visit: impl FnMut(Self::Item) -> Result<bool, EvalError>) -> Result<(), EvalError> {
        visit_until(self.iter().map(|item| item.row()), visit)
    }
    fn try_for_each_item(self, visit: impl FnMut(Self::Item) -> Result<(), EvalError>) -> Result<(), EvalError> {
        self.iter().map(|item| item.row()).try_for_each(visit)
    }
}

/// An owned collection used as a source: surviving rows are moved into the result.
pub struct Owned<C>(C);

/// `vec.into_source()`. A named method, because `vec.query(..)` already means "query by
/// reference" and must keep leaving the collection usable.
pub trait IntoSource: Sized {
    fn into_source(self) -> Owned<Self>;
}

macro_rules! owned_source {
    ($($src:ident $(=> $slice:expr)?),+) => {$(
        impl<T: Queryable> IntoSource for $src<T> {
            fn into_source(self) -> Owned<Self> {
                Owned(self)
            }
        }
        impl<T: Queryable> LinqSource for Owned<$src<T>> {
            type Entity = T;
            type Family = crate::exec::InMemory;
        }
        impl<T: Queryable> MemSource for Owned<$src<T>> {
            type Item = T;
            const ORDER: OrderState = OrderState::TotalOrder;
            fn exact_len(&self) -> Option<usize> { Some(self.0.len()) }
            $(fn as_rows(&self) -> Option<prepared::Rows<'_, T>> {
                Some(prepared::Rows::Values($slice(&self.0)))
            })?
            fn try_into_items(self) -> Result<Vec<T>, EvalError> {
                Ok(self.0.into())
            }
            fn page_items<'a>(self) -> Result<Box<dyn Iterator<Item = T> + 'a>, EvalError>
            where Self: 'a {
                Ok(Box::new(self.0.into_iter()))
            }
            fn try_visit_until(self, visit: impl FnMut(T) -> Result<bool, EvalError>) -> Result<(), EvalError> {
                visit_until(self.0, visit)
            }
            fn try_for_each_item(self, visit: impl FnMut(T) -> Result<(), EvalError>) -> Result<(), EvalError> {
                self.0.into_iter().try_for_each(visit)
            }
        }
    )+};
}
owned_source!(Vec => Vec::as_slice, VecDeque);

pub(crate) fn try_run<S: MemSource>(source: S, plan: &LogicalPlan<S::Entity>) -> Result<Vec<S::Item>, EvalError> {
    let (input, mut scan) = prepared::prepare(source, plan)?;
    scan.collect(input)
}

/// Ownership-preserving consumer for grouping and collection destinations.
pub(crate) fn visit_selected<S: MemSource>(source: S, plan: &LogicalPlan<S::Entity>,
    visit: impl FnMut(S::Item) -> Result<(), EvalError>) -> Result<(), EvalError> {
    let (input, mut scan) = prepared::prepare(source, plan)?;
    scan.items(input, visit)
}

pub(crate) fn prefix_before_group<T: Queryable>(
    plan: &LogicalPlan<T>,
    group_pos: usize,
) -> LogicalPlan<T> {
    let mut prefix = crate::ir::Plan::<T>::new();
    let p = prefix.logical.data_mut();
    p.arena = plan.arena().clone();
    p.stages = plan.stages()[..group_pos].to_vec();
    p.refresh_mask();
    prefix.logical
}

pub(crate) fn grouped_population<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    limit: usize,
    on_scanned: Option<&mut dyn FnMut(usize)>,
) -> Result<(u16, Vec<Vec<Scalar>>), EvalError> {
    source.validate_input()?;
    plan.validate()?;
    use crate::ir::{eval_post_group_stages, GroupFold, LogicalStage};
    let group_pos = plan.stages().iter().position(|s| matches!(s, LogicalStage::Group(_)))
        .expect("grouped plan");
    let LogicalStage::Group(spec) = &plan.stages()[group_pos] else { unreachable!() };
    let arena = plan.arena();
    let mut fold = GroupFold::new(&arena.nodes, &arena.params, spec);
    if let Some(observe) = on_scanned {
        let prefix = prefix_before_group(plan, group_pos);
        prepared::observe(source, &prefix, |event| {
            match event {
                prepared::ScanEvent::Scanned(n) => observe(n),
                prepared::ScanEvent::Selected(item) => fold.observe_entity(item.borrow())?,
            }
            Ok(())
        })?;
    } else if group_pos == 0 {
        source.try_for_each_item(|item| fold.observe_entity(item.borrow()))?;
    } else {
        let prefix = prefix_before_group(plan, group_pos);
        visit_selected(source, &prefix, |item| fold.observe_entity(item.borrow()))?;
    }
    eval_post_group_stages(
        &arena.nodes, &arena.params, &plan.stages()[group_pos + 1..],
        spec.generation, fold.finish()?, limit,
    )
}

pub(crate) fn try_eval_grouped_scalars<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    let (generation, rows) = grouped_population(source, plan, usize::MAX, None)?;
    let arena = plan.arena();
    crate::ir::project_group_rows(&arena.nodes, &arena.params, generation, rows, plan.projections())
}

/// A checked projection observes both order and the terminal's stopping point.
/// Reuse the selected masks so no projected rows need to be materialized.
fn selected_count<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    limit: usize,
) -> Result<usize, EvalError> {
    let checks: Vec<_> = plan.projection_checks().collect();
    source.authorize_mem_plan(plan, crate::ir::ProjectionAccess::Cardinality)?;
    if plan.has_group() {
        let (generation, rows) = grouped_population(source, plan, limit, None)?;
        let arena = plan.arena();
        if !checks.is_empty() {
            for row in rows.iter().take(limit) {
                for &id in &checks {
                    crate::ir::eval_group_row(&arena.nodes, &arena.params, id, generation, row)?;
                }
            }
        }
        return Ok(rows.len().min(limit));
    }
    let mut selected = 0;
    if checks.is_empty() {
        let (input, mut scan) = prepared::prepare_unordered(source, plan)?;
        if limit == 1 {
            return scan.has_match(input).map(usize::from);
        }
        scan.blocks(input, |_, mask| {
            selected += mask.count_ones() as usize;
            Ok(selected < limit)
        })?;
    } else {
        let (input, mut scan) = prepared::prepare(source, plan)?;
        let arena = plan.arena();
        scan.blocks(input, |rows, mask| {
            rows.visit(mask, |row| {
                if selected < limit {
                    for &id in &checks {
                        eval_expr(&arena.nodes, &arena.params, id, row)?;
                    }
                    selected += 1;
                }
                Ok(())
            })?;
            Ok(selected < limit)
        })?;
    }
    Ok(selected.min(limit))
}

pub(crate) fn mem_count<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<usize, EvalError> {
    selected_count(source, plan, usize::MAX)
}

pub(crate) fn mem_exists<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<bool, EvalError> {
    selected_count(source, plan, 1).map(|n| n != 0)
}

pub(crate) fn mem_cardinality<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    question: Cardinality,
) -> Result<bool, EvalError> {
    let cap = question.bound();
    if cap == 0 {
        source.validate_input()?;
        source.authorize_mem_plan(plan, crate::ir::ProjectionAccess::StagesOnly)?;
        plan.validate()?;
        return Ok(true);
    }
    selected_count(source, plan, cap).map(|n| question.finish(n))
}

pub(crate) fn project_item<T: Queryable, I: MemItem<T>, O: FromRow>(
    item: I, plan: &LogicalPlan<T>, values: &mut Vec<Scalar>,
) -> Result<O, EvalError> {
    if plan.projections().is_empty() {
        return item.into_out();
    }
    let arena = plan.arena();
    values.clear();
    for &id in plan.projections() {
        values.push(eval_expr(&arena.nodes, &arena.params, id, item.borrow())?);
    }
    Ok(O::try_from_row(&mut values.drain(..))?)
}

fn collect_projected<S: MemSource, Out: FromRow>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<Vec<Out>, EvalError> {
    source.authorize_mem_plan(plan, crate::ir::ProjectionAccess::Rows)?;
    if plan.has_group() {
        return try_eval_grouped_scalars(source, plan)?
            .into_iter()
            .map(|row| Ok(Out::try_from_row(&mut row.into_iter())?))
            .collect();
    }
    let mut values = Vec::new();
    let mut results = Vec::new();
    visit_selected(source, plan, |item| {
        results.push(project_item(item, plan, &mut values)?);
        Ok(())
    })?;
    Ok(results)
}

pub(crate) fn limit_to_first<T: Queryable>(plan: &mut LogicalPlan<T>) {
    let data = plan.data_mut();
    data.stages.push(LogicalStage::Take(1));
    data.refresh_mask();
}

pub(crate) fn mem_facts<S: MemSource>(
    source: &S,
    plan: &LogicalPlan<S::Entity>,
) -> RunFacts {
    let input = source.exact_len();
    let mut upper = input;
    let mut exact = input.is_some();
    if plan.known_filter().is_some() {
        exact = false;
    } else if !plan.is_empty_plan() {
        for stage in plan.stages() {
            match stage {
                LogicalStage::Filter(_) | LogicalStage::Group(_) => exact = false,
                LogicalStage::Sort(_) => {}
                LogicalStage::Skip(n) => upper = upper.map(|limit| limit.saturating_sub(*n)),
                LogicalStage::Take(n) => upper = Some(upper.map_or(*n, |limit| limit.min(*n))),
            }
        }
    }
    let output = if exact || upper == Some(0) { upper } else { None };
    match (input, output) {
        (Some(input), output) => RunFacts::collection(input as u64, output.map(|n| n as u64)),
        (None, Some(output)) => RunFacts::stream().with_output_total(output as u64),
        (None, None) => RunFacts::stream(),
    }
}

pub(crate) fn exec_mem_whole_all<S: MemSource, Mon: Observe<S::Item>>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    monitor: Mon,
) -> Result<(Vec<S::Item>, RunReport), EvalError> {
    if let Err(err) = source.authorize_mem_plan(plan, crate::ir::ProjectionAccess::Rows) {
        if Mon::ACTIVE {
            ActiveRun::begin(monitor, std::time::Instant::now(), RunFacts::unknown()).fail(&err);
        }
        return Err(err);
    }
    let facts = mem_facts(&source, plan);
    if !Mon::ACTIVE {
        let rows = try_run(source, plan)?;
        let len = rows.len() as u64;
        return Ok((rows, unmonitored_report(facts, len)));
    }
    let mut run = ActiveRun::begin(monitor, std::time::Instant::now(), facts);
    let mut out = Vec::new();
    let res = prepared::observe(source, plan, |event| match event {
        prepared::ScanEvent::Scanned(n) => {
            run.advance_input(n as u64);
            Ok(())
        }
        prepared::ScanEvent::Selected(item) => {
            run.observe_item(&item);
            out.push(item);
            Ok(())
        }
    });
    match res {
        Ok(()) => Ok((out, run.complete())),
        Err(err) => {
            run.fail(&err);
            Err(err)
        }
    }
}

pub(crate) fn exec_mem_projected_all<S: MemSource, Out: FromRow, Mon: Observe<Out>>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    monitor: Mon,
) -> Result<(Vec<Out>, RunReport), EvalError> {
    if let Err(err) = source.authorize_mem_plan(plan, crate::ir::ProjectionAccess::Rows) {
        if Mon::ACTIVE {
            ActiveRun::begin(monitor, std::time::Instant::now(), RunFacts::unknown()).fail(&err);
        }
        return Err(err);
    }
    let facts = mem_facts(&source, plan);
    if !Mon::ACTIVE {
        let rows = collect_projected(source, plan)?;
        let len = rows.len() as u64;
        return Ok((rows, unmonitored_report(facts, len)));
    }
    let mut run = ActiveRun::begin(monitor, std::time::Instant::now(), facts);
    if plan.has_group() {
        let (generation, rows) = match grouped_population(
            source,
            plan,
            usize::MAX,
            Some(&mut |n| run.advance_input(n as u64)),
        ) {
            Ok(res) => res,
            Err(err) => {
                run.fail(&err);
                return Err(err);
            }
        };
        let arena = plan.arena();
        let projected = match crate::ir::project_group_rows(
            &arena.nodes,
            &arena.params,
            generation,
            rows,
            plan.projections(),
        ) {
            Ok(rows) => rows,
            Err(err) => {
                run.fail(&err);
                return Err(err);
            }
        };
        let mut out = Vec::with_capacity(projected.len());
        for row in projected {
            match Out::try_from_row(&mut row.into_iter()) {
                Ok(val) => {
                    run.observe_item(&val);
                    out.push(val);
                }
                Err(err) => {
                    let err = EvalError::from(err);
                    run.fail(&err);
                    return Err(err);
                }
            }
        }
        return Ok((out, run.complete()));
    }
    let mut values = Vec::new();
    let mut out = Vec::new();
    let res = prepared::observe(source, plan, |event| match event {
        prepared::ScanEvent::Scanned(n) => {
            run.advance_input(n as u64);
            Ok(())
        }
        prepared::ScanEvent::Selected(item) => {
            let val = project_item(item, plan, &mut values)?;
            run.observe_item(&val);
            out.push(val);
            Ok(())
        }
    });
    match res {
        Ok(()) => Ok((out, run.complete())),
        Err(err) => {
            run.fail(&err);
            Err(err)
        }
    }
}

// Grouping consumes the actual output rows (including projected group members).
impl<S: MemSource, O: Queryable> LinqSource for Query<S, O, Projected> {
    type Entity = O;
    type Family = crate::exec::InMemory;

    fn prior_touches(&self, out: &mut Vec<crate::ir::RecordedTouch>) {
        self.source.prior_touches(out);
        let schema = S::Entity::schema();
        self.plan.collect_schema_stage_touches(true, out);
        let arena = self.plan.arena();
        let groups: Vec<&_> = self
            .plan
            .stages()
            .iter()
            .filter_map(|s| match s {
                LogicalStage::Group(spec) => Some(spec),
                _ => None,
            })
            .collect();
        let mut proj_touches = Vec::new();
        for &expr in self.plan.projections() {
            crate::ir::visit_resolved_touches(
                arena,
                &groups,
                expr,
                crate::ir::ColumnUsage::Project,
                &mut proj_touches,
            );
        }
        for (fid, usage) in proj_touches {
            out.push(crate::ir::RecordedTouch::Schema(schema, fid, usage));
        }
    }
}
impl<S: MemSource, O: Queryable> MemSource for Query<S, O, Projected> {
    type Item = O;
    const ORDER: OrderState = S::ORDER;
    fn validate_input(&self) -> Result<(), EvalError> {
        self.source.validate_input()?;
        self.plan.validate()
    }
    fn try_into_items(self) -> Result<Vec<O>, EvalError> {
        let (source, plan) = self.into_parts();
        collect_projected(source, &plan)
    }
}

/// Destination collection adapter for in-memory queries executed via [`Exec`](crate::Exec).
pub trait MemCollect<S: MemSource, Out, Mode>: Sized {
    type Item;
    fn collect_mem<Mon: Observe<Self::Item>>(
        source: S,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Self, RunReport), EvalError>;
}

// Owned destinations can also copy complete entities from borrowed sources.
macro_rules! owned_dest {
    ($(impl[$($g:tt)*] $out:ty => $dest:ty;)+) => {$(
        impl<S: MemSource, Mode, $($g)*> MemCollect<S, $out, Mode> for $dest {
            type Item = $out;
            fn collect_mem<Mon: Observe<$out>>(
                source: S,
                mut plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(Self, RunReport), EvalError> {
                if let Fetch::First = <Self as Collect<$out>>::FETCH {
                    limit_to_first(&mut plan);
                }
                exec_mem_projected_all(source, &plan, monitor)
                    .map(|(rows, rep)| (<Self as Collect<$out>>::from_vec(rows), rep))
            }
        }
    )+};
}
owned_dest! {
    impl[Out: FromRow] Out => Vec<Out>;
    impl[Out: FromRow] Out => Option<Out>;
    impl[Out: FromRow] Out => VecDeque<Out>;
    impl[Out: FromRow + Eq + Hash, H: BuildHasher + Default] Out => HashSet<Out, H>;
    impl[Out: FromRow + Ord] Out => BTreeSet<Out>;
    impl[K: FromRow + Eq + Hash, V: FromRow, H: BuildHasher + Default] (K, V) => HashMap<K, V, H>;
    impl[K: FromRow + Ord, V: FromRow] (K, V) => BTreeMap<K, V>;
}

// Borrowed destinations are available for a whole-row query over borrowed entities.
macro_rules! borrowed_dest {
    ($(impl[$($g:tt)*] $dest:ty $([where $($w:tt)*])?;)+) => {$(
        impl<'a, T: Queryable, Mode: crate::ir::WholeRowMode, S: MemSource<Entity = T, Item = &'a T>, $($g)*>
            MemCollect<S, T, Mode> for $dest
        $(where $($w)*)?
        {
            type Item = &'a T;
            fn collect_mem<Mon: Observe<&'a T>>(
                source: S,
                mut plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(Self, RunReport), EvalError> {
                if let Fetch::First = <Self as Collect<&'a T>>::FETCH {
                    limit_to_first(&mut plan);
                }
                exec_mem_whole_all(source, &plan, monitor)
                    .map(|(rows, rep)| (<Self as Collect<&'a T>>::from_vec(rows), rep))
            }
        }
    )+};
}
borrowed_dest! {
    impl[] Vec<&'a T>;
    impl[] Option<&'a T>;
    impl[] VecDeque<&'a T>;
    impl[H: BuildHasher + Default] HashSet<&'a T, H> [where T: Eq + Hash];
    impl[] BTreeSet<&'a T> [where T: Ord];
}

enum MemPull<'a, Item> {
    Empty,
    Stream(Box<dyn FnMut(&mut u64) -> Result<Option<Item>, EvalError> + 'a>),
}

/// Pull-first synchronous cursor over an in-memory [`MemSource`].
pub struct MemRowCursor<'a, Item> {
    output_total: Option<u64>,
    seen_delta: u64,
    pull: MemPull<'a, Item>,
}

impl<'a, Item> MemRowCursor<'a, Item> {
    fn empty(output_total: Option<u64>) -> Self {
        Self {
            output_total,
            seen_delta: 0,
            pull: MemPull::Empty,
        }
    }
}

impl<Item> SyncCursor for MemRowCursor<'_, Item> {
    type Item = Item;
    type Error = EvalError;

    fn output_total(&self) -> Option<u64> {
        self.output_total
    }

    fn take_seen_input(&mut self) -> u64 {
        std::mem::take(&mut self.seen_delta)
    }

    fn next_item(&mut self) -> Result<Option<Self::Item>, Self::Error> {
        match &mut self.pull {
            MemPull::Empty => Ok(None),
            MemPull::Stream(next) => match next(&mut self.seen_delta) {
                Ok(Some(item)) => Ok(Some(item)),
                Ok(None) => {
                    self.pull = MemPull::Empty;
                    Ok(None)
                }
                Err(err) => {
                    self.pull = MemPull::Empty;
                    Err(err)
                }
            },
        }
    }
}

fn open_mem_streaming_cursor<'a, S: MemSource + 'a, Out: 'a>(
    source: S,
    plan: LogicalPlan<S::Entity>,
    facts: RunFacts,
    mut map: impl FnMut(S::Item, &LogicalPlan<S::Entity>) -> Result<Out, EvalError> + 'a,
) -> Result<(RunFacts, MemRowCursor<'a, Out>), EvalError> {
    let (input, mut position, seen_delta, direct_source, single_row) =
        prepared::prepare_paging_observed(source, &plan)?;
    if position.done {
        return Ok((
            facts,
            MemRowCursor {
                output_total: facts.output_total,
                seen_delta,
                pull: MemPull::Empty,
            },
        ));
    }
    let mut iter = input.page_items()?;
    let mut block = Vec::new();
    let mut pending = VecDeque::new();
    let pull = MemPull::Stream(Box::new(move |seen| loop {
        if let Some(item) = pending.pop_front() {
            return map(item, &plan).map(Some);
        }
        let Some(mask) = position.next_block(
            &plan,
            &mut *iter,
            &mut block,
            single_row,
            if direct_source { Some(&mut *seen) } else { None },
        )? else {
            return Ok(None);
        };
        for (i, item) in block.drain(..).enumerate() {
            if mask & (1u64 << i) != 0 {
                pending.push_back(item);
            }
        }
    }));
    Ok((
        facts,
        MemRowCursor {
            output_total: facts.output_total,
            seen_delta,
            pull,
        },
    ))
}

impl<S, M> RowSource<S::Entity, M> for S
where
    S: MemSource,
    M: crate::ir::WholeRowMode,
{
    type Item = S::Item;
    type Error = EvalError;
    type Cursor<'a>
        = ReadyCursor<MemRowCursor<'a, S::Item>>
    where
        Self: 'a,
        S::Entity: 'a,
        M: 'a;
    type OpenFuture<'a>
        = std::future::Ready<Result<(RunFacts, Self::Cursor<'a>), EvalError>>
    where
        Self: 'a,
        S::Entity: 'a,
        M: 'a;

    fn initial_facts(&self, plan: &LogicalPlan<Self::Entity>) -> RunFacts {
        mem_facts(self, plan)
    }

    fn open_rows<'a>(self, plan: Plan<Self::Entity, S::Entity, M>) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        S::Entity: 'a,
        M: 'a,
    {
        std::future::ready(Self::open_rows_sync(self, plan))
    }
}

impl<S, M> SyncRowSource<S::Entity, M> for S
where
    S: MemSource,
    M: crate::ir::WholeRowMode,
{
    fn open_rows_sync<'a>(
        self,
        plan: Plan<Self::Entity, S::Entity, M>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), EvalError>
    where
        Self: 'a,
        S::Entity: 'a,
        M: 'a,
    {
        self.validate_input()?;
        self.authorize_mem_plan(&plan.logical, crate::ir::ProjectionAccess::Rows)?;
        plan.logical.validate()?;
        let facts = mem_facts(&self, &plan.logical);
        if facts.output_total == Some(0) {
            return Ok((facts, ReadyCursor(MemRowCursor::empty(facts.output_total))));
        }
        let (facts, cursor) =
            self.open_mem_cursor(plan.logical, facts, |item, _| Ok(item))?;
        Ok((facts, ReadyCursor(cursor)))
    }

    fn next_row_sync<'a>(cursor: &mut Self::Cursor<'a>) -> Result<Option<Self::Item>, EvalError>
    where
        Self: 'a,
        S::Entity: 'a,
        M: 'a,
    {
        SyncCursor::next_item(cursor)
    }
}

impl<S, Out> RowSource<Out, Projected> for S
where
    S: MemSource,
    Out: FromRow,
{
    type Item = Out;
    type Error = EvalError;
    type Cursor<'a>
        = ReadyCursor<MemRowCursor<'a, Out>>
    where
        Self: 'a,
        Out: 'a;
    type OpenFuture<'a>
        = std::future::Ready<Result<(RunFacts, Self::Cursor<'a>), EvalError>>
    where
        Self: 'a,
        Out: 'a;

    fn initial_facts(&self, plan: &LogicalPlan<Self::Entity>) -> RunFacts {
        mem_facts(self, plan)
    }

    fn open_rows<'a>(self, plan: Plan<Self::Entity, Out, Projected>) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
    {
        std::future::ready(Self::open_rows_sync(self, plan))
    }
}

impl<S, Out> SyncRowSource<Out, Projected> for S
where
    S: MemSource,
    Out: FromRow,
{
    fn open_rows_sync<'a>(
        self,
        plan: Plan<Self::Entity, Out, Projected>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), EvalError>
    where
        Self: 'a,
        Out: 'a,
    {
        self.validate_input()?;
        self.authorize_mem_plan(&plan.logical, crate::ir::ProjectionAccess::Rows)?;
        plan.logical.validate()?;
        let facts = mem_facts(&self, &plan.logical);
        if facts.output_total == Some(0) {
            return Ok((facts, ReadyCursor(MemRowCursor::empty(facts.output_total))));
        }
        if plan.logical.has_group() {
            let mut seen_delta = 0u64;
            let (generation, rows) = grouped_population(
                self,
                &plan.logical,
                usize::MAX,
                Some(&mut |n| seen_delta = seen_delta.saturating_add(n as u64)),
            )?;
            let arena = plan.logical.arena();
            let projected = crate::ir::project_group_rows(
                &arena.nodes,
                &arena.params,
                generation,
                rows,
                plan.logical.projections(),
            )?;
            let mut iter = projected.into_iter();
            let pull = MemPull::Stream(Box::new(move |_| match iter.next() {
                Some(row) => Out::try_from_row(&mut row.into_iter())
                    .map(Some)
                    .map_err(EvalError::from),
                None => Ok(None),
            }));
            return Ok((
                facts,
                ReadyCursor(MemRowCursor {
                    output_total: facts.output_total,
                    seen_delta,
                    pull,
                }),
            ));
        }
        let mut values = Vec::new();
        let (facts, cursor) =
            self.open_mem_cursor(plan.logical, facts, move |item, plan| {
                project_item(item, plan, &mut values)
            })?;
        Ok((facts, ReadyCursor(cursor)))
    }

    fn next_row_sync<'a>(cursor: &mut Self::Cursor<'a>) -> Result<Option<Self::Item>, EvalError>
    where
        Self: 'a,
        Out: 'a,
    {
        SyncCursor::next_item(cursor)
    }
}

/// In-place filtering with a query predicate: `tickets.retain_query(|t| t.open)`.
pub trait RetainQuery<T: Queryable> {
    /// Keeps the elements the predicate accepts and returns how many were removed.
    /// If evaluating any element fails, the collection is left intact.
    fn retain_query<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(
        &mut self,
        f: F,
    ) -> Result<usize, EvalError>;
}

pub(crate) fn keeper<T: Queryable>(
    plan: crate::ir::PreparedPlan<'_, T>,
) -> impl FnMut(&T) -> Result<bool, EvalError> + '_ {
    let mut scan = prepared::filters(plan);
    move |row: &T| Ok(scan.mask(prepared::Rows::Values(std::slice::from_ref(row)))? != 0)
}

macro_rules! retain_sequence {
    ($($coll:ident),+ $(,)?) => {$(
        impl<T: Queryable> RetainQuery<T> for $coll<T> {
            fn retain_query<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(
                &mut self,
                f: F,
            ) -> Result<usize, EvalError> {
                let plan = crate::ir::Plan::<T>::new().query(f);
                let decisions: Vec<bool> = self.iter().map(keeper(plan.prepare()?)).collect::<Result<_, _>>()?;
                let before = self.len();
                let mut decisions = decisions.into_iter();
                self.retain(|_| decisions.next().expect("one decision per original row"));
                Ok(before - self.len())
            }
        }
    )+};
}
retain_sequence!(Vec, VecDeque);

impl<T: Queryable + Eq + Hash, H: BuildHasher> RetainQuery<T> for HashSet<T, H> {
    fn retain_query<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(
        &mut self,
        f: F,
    ) -> Result<usize, EvalError> {
        let plan = crate::ir::Plan::<T>::new().query(f);
        let mut keep = keeper(plan.prepare()?);
        let mut removed = Vec::new();
        for row in &*self {
            if !keep(row)? {
                removed.push(row.duplicate());
            }
        }
        Ok(removed.into_iter().filter(|row| self.remove(row)).count())
    }
}
