//! Standard collections as query sources and destinations.
//!
//! Sources. A borrowed collection (`&[T]`, `&Vec<T>`, `&[T; N]`, `&VecDeque<T>`, `&HashSet<T>`,
//! `&BTreeSet<T>`, and the values of `&HashMap<K, T>` / `&BTreeMap<K, T>`) is queried through
//! references: rows are filtered, sorted and windowed as `&T` and nothing is cloned until the
//! destination asks for owned values. `vec.into_source()` is an owned source: surviving elements
//! are moved into the result.
//!
//! Destinations. `Vec`, `VecDeque`, `HashSet`, `BTreeSet`, `HashMap` and `BTreeMap`,
//! chosen by type. A borrowed source also materializes `Vec<&T>`, `VecDeque<&T>`,
//! `HashSet<&T>` and `BTreeSet<&T>` without cloning any row. Terminals return
//! `Result` so expression and decoding errors can reach the caller.

#[doc(hidden)]
pub mod prepared;

use crate::entity::{ColumnType, FromRow, Queryable};
use crate::ir::{
    EvalError, LogicalPlan, LogicalStage, OrderState, Plan, Projected, Scalar, ScalarRow, eval_expr,
};
use crate::monitor::{ActiveRun, Observe, RunFacts, RunReport, unmonitored_report};
use crate::query::{Collect, Executor, Fetch, IntoFilter, LinqSource};
use crate::question::{Measures, Question};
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
        None => Ok(Out::take_row(&mut row.leaf_scalars())?),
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
    /// Item yielded for each row of this source.
    type Item: MemItem<Self::Entity>;
    /// What is known about the source's row order before any `order_by`: `TotalOrder` for
    /// sequences and ordered collections (iteration order is deterministic), `UnorderedBag` for
    /// hash-based ones. A window over an unordered source without a total `order_by` selects
    /// arbitrary rows; `Plan::has_nondeterministic_window(S::ORDER)` reports it.
    const ORDER: OrderState;
    /// Consumes this source and materializes all items into a vector.
    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError>;

    /// Validate any upstream capture before demand can discard all rows.
    /// This must never pull input or evaluate a row.
    fn validate_input(&self) -> Result<(), EvalError> {
        Ok(())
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
    where
        Self: 'a,
        Self::Item: 'a,
    {
        Ok(Box::new(self.try_into_items()?.into_iter()))
    }

    /// Contiguous entity rows, when this source can lend them directly to a prepared scan.
    #[doc(hidden)]
    fn as_rows(&self) -> Option<prepared::Rows<'_, Self::Entity>> {
        None
    }

    /// Exact source length when it is already available without visiting any rows.
    #[doc(hidden)]
    fn exact_len(&self) -> Option<usize> {
        None
    }

    /// Whether the input a pull cursor counts is this source's own rows. A narrowed
    /// source hands its scan to the collection underneath, so that counter would also
    /// cover the rows outside its scope.
    #[doc(hidden)]
    fn cursor_counts_own_input(&self) -> bool {
        true
    }

    /// Visit source items until the consumer returns false, preserving source errors.
    fn try_visit_until(
        self,
        mut visit: impl FnMut(Self::Item) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        let mut more = true;
        self.try_for_each_item(|item| {
            if more {
                more = visit(item)?;
            }
            Ok(())
        })
    }

    /// Visit rows in source order when a terminal can fold them directly.
    fn try_for_each_item(
        self,
        visit: impl FnMut(Self::Item) -> Result<(), EvalError>,
    ) -> Result<(), EvalError> {
        self.try_into_items()?.into_iter().try_for_each(visit)
    }
}

fn visit_until<I>(
    items: impl IntoIterator<Item = I>,
    mut visit: impl FnMut(I) -> Result<bool, EvalError>,
) -> Result<(), EvalError> {
    for item in items {
        if !visit(item)? {
            break;
        }
    }
    Ok(())
}

macro_rules! borrowed_source {
    ($(impl[$($g:tt)*] $src:ty $(where $key:ident)?, $order:ident, |$s:ident| $items:expr $(, rows = $slice:expr)?;)+) => {$(
        impl<'a, T: Queryable, $($g)*> LinqSource for &'a $src {
            type Entity = T;
            type Family = crate::exec::InMemory;
        }
        impl<'a, T: Queryable + Sync, $($g)*> SendPages for &'a $src
        where $src: Sync, $($key: Sync)? {
            fn pages_for_join<'p>(self, plan: LogicalPlan<T>) -> Result<SendPull<'p>, EvalError>
            where Self: 'p {
                send_pages(self, plan, |$s| $items)
            }
        }
        impl<'a, T: Queryable, $($g)*> crate::scoped::BaseMemSource for &'a $src {}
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
    impl[K] BTreeMap<K, T> where K, TotalOrder, |s| s.values();
    impl[K, H] HashMap<K, T, H> where K, UnorderedBag, |s| s.values();
}

/// A vector can hold either declared rows or references to them. Both expose the same entity.
pub trait VecElement {
    /// Underlying queryable entity type exposed by each element.
    type Row: Queryable;
    /// Borrowed item representation produced from a reference to this element.
    type Borrowed<'a>: MemItem<Self::Row>
    where
        Self: 'a;
    /// Borrows this element as a row item.
    fn row(&self) -> Self::Borrowed<'_>;
    #[doc(hidden)]
    fn as_rows(_items: &[Self]) -> Option<prepared::Rows<'_, Self::Row>>
    where
        Self: Sized,
    {
        None
    }
}
impl<'row, T: Queryable> VecElement for &'row T {
    type Row = T;
    type Borrowed<'a>
        = &'row T
    where
        Self: 'a;
    fn row(&self) -> &'row T {
        self
    }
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
crate::expression::for_all_column_types!(primitives => scalar_vec_elements);
impl<T: crate::entity::ArrayElem> VecElement for Vec<T> {
    type Row = Self;
    type Borrowed<'a> = &'a Self;
    fn row(&self) -> &Self {
        self
    }
    fn as_rows(items: &[Self]) -> Option<prepared::Rows<'_, Self>> {
        Some(prepared::Rows::Values(items))
    }
}
impl<C: ColumnType> VecElement for Option<C> {
    type Row = Self;
    fn as_rows(items: &[Self]) -> Option<prepared::Rows<'_, Self>> {
        Some(prepared::Rows::Values(items))
    }
    type Borrowed<'a> = &'a Self;
    fn row(&self) -> &Self {
        self
    }
}
impl<E: VecElement> LinqSource for &Vec<E> {
    type Entity = E::Row;
    type Family = crate::exec::InMemory;
}
impl<E: VecElement> crate::scoped::BaseMemSource for &Vec<E> {}
impl<'a, E: VecElement> MemSource for &'a Vec<E> {
    type Item = E::Borrowed<'a>;
    const ORDER: OrderState = OrderState::TotalOrder;
    fn exact_len(&self) -> Option<usize> {
        Some(self.len())
    }
    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        Ok(self.iter().map(|item| item.row()).collect())
    }
    fn page_items<'p>(self) -> Result<Box<dyn Iterator<Item = Self::Item> + 'p>, EvalError>
    where
        Self: 'p,
        Self::Item: 'p,
    {
        Ok(Box::new(self.iter().map(|item| item.row())))
    }
    fn as_rows(&self) -> Option<prepared::Rows<'_, Self::Entity>> {
        E::as_rows(self)
    }
    fn try_visit_until(
        self,
        visit: impl FnMut(Self::Item) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        visit_until(self.iter().map(|item| item.row()), visit)
    }
    fn try_for_each_item(
        self,
        visit: impl FnMut(Self::Item) -> Result<(), EvalError>,
    ) -> Result<(), EvalError> {
        self.iter().map(|item| item.row()).try_for_each(visit)
    }
}

/// An owned collection used as a source: surviving rows are moved into the result.
pub struct Owned<C>(C);

impl<C> crate::FirstRow for Owned<C> where Self: LinqSource {}

/// `vec.into_source()`. A named method, because `vec.query(..)` already means "query by
/// reference" and must keep leaving the collection usable.
pub trait IntoSource: Sized {
    /// Wraps this collection as an owned in-memory source.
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
        impl<T: Queryable> crate::scoped::BaseMemSource for Owned<$src<T>> {}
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

pub(crate) fn try_run<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<Vec<S::Item>, EvalError> {
    let (input, mut scan) = prepared::prepare(source, plan)?;
    scan.collect(input)
}

/// Ownership-preserving consumer for grouping and collection destinations.
pub(crate) fn visit_selected<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    visit: impl FnMut(S::Item) -> Result<(), EvalError>,
) -> Result<(), EvalError> {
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
    use crate::ir::{GroupFold, LogicalStage, eval_analytic_by, eval_expr, select_scalar_rows};
    let group_pos = plan
        .stages()
        .iter()
        .position(|s| matches!(s, LogicalStage::Group(_) | LogicalStage::Analytic(_)))
        .expect("grouped or analytic plan");
    let arena = plan.arena();
    let (first_gen, first_rows) = match &plan.stages()[group_pos] {
        LogicalStage::Group(spec) => {
            let mut fold = GroupFold::new(&arena.nodes, &arena.params, spec);
            if let Some(observe) = on_scanned {
                let prefix = prefix_before_group(plan, group_pos);
                prepared::observe(source, &prefix, |event| {
                    match event {
                        prepared::ScanEvent::Scanned(n) => observe(n),
                        prepared::ScanEvent::Selected(item) => {
                            fold.observe_entity(item.borrow())?
                        }
                    }
                    Ok(())
                })?;
            } else if group_pos == 0 {
                source.try_for_each_item(|item| fold.observe_entity(item.borrow()))?;
            } else {
                let prefix = prefix_before_group(plan, group_pos);
                visit_selected(source, &prefix, |item| fold.observe_entity(item.borrow()))?;
            }
            (spec.generation, fold.finish()?)
        }
        LogicalStage::Analytic(spec) => {
            let mut items = Vec::new();
            if let Some(observe) = on_scanned {
                let prefix = prefix_before_group(plan, group_pos);
                prepared::observe(source, &prefix, |event| {
                    match event {
                        prepared::ScanEvent::Scanned(n) => observe(n),
                        prepared::ScanEvent::Selected(item) => items.push(item),
                    }
                    Ok(())
                })?;
            } else if group_pos == 0 {
                source.try_for_each_item(|item| {
                    items.push(item);
                    Ok(())
                })?;
            } else {
                let prefix = prefix_before_group(plan, group_pos);
                visit_selected(source, &prefix, |item| {
                    items.push(item);
                    Ok(())
                })?;
            }
            let rows = eval_analytic_by(items, spec, |id, item| {
                eval_expr(&arena.nodes, &arena.params, id, item.borrow())
            })?;
            (spec.generation, rows)
        }
        _ => unreachable!(),
    };
    let (generation, rows) = select_scalar_rows(
        arena,
        &plan.stages()[group_pos + 1..],
        Some(first_gen),
        first_rows,
        limit,
    )?;
    Ok((generation.expect("grouped input"), rows))
}

pub(crate) fn try_eval_grouped_scalars<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    let (generation, rows) = grouped_population(source, plan, usize::MAX, None)?;
    let arena = plan.arena();
    crate::ir::project_group_rows(
        &arena.nodes,
        &arena.params,
        generation,
        rows,
        plan.projections(),
    )
}

/// A checked projection observes both order and the terminal's stopping point.
/// Reuse the selected masks so no projected rows need to be materialized.
pub(crate) fn mem_count<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<usize, EvalError> {
    let limit = plan.count_limit().unwrap_or(usize::MAX);
    let checks: Vec<_> = plan.projection_checks().collect();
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
    if checks.is_empty() {
        let (input, mut scan) = prepared::prepare_unordered(source, plan)?;
        scan.count(input, limit)
    } else {
        let (input, mut scan) = prepared::prepare(source, plan)?;
        let arena = plan.arena();
        let mut selected = 0;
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
        Ok(selected)
    }
}

pub(crate) fn project_item<T: Queryable, I: MemItem<T>, O: FromRow>(
    item: I,
    plan: &LogicalPlan<T>,
    values: &mut Vec<Scalar>,
) -> Result<O, EvalError> {
    if plan.projections().is_empty() {
        return item.into_out();
    }
    let arena = plan.arena();
    values.clear();
    // A ScalarRow takes the allocation. The next row still knows its exact width.
    values.reserve_exact(plan.projections().len());
    for &id in plan.projections() {
        values.push(eval_expr(&arena.nodes, &arena.params, id, item.borrow())?);
    }
    Ok(O::take_row(values)?)
}

fn collect_projected<S: MemSource, Out: FromRow>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<Vec<Out>, EvalError> {
    if plan.has_group() {
        return try_eval_grouped_scalars(source, plan)?
            .into_iter()
            .map(|mut row| Ok(Out::take_row(&mut row)?))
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

/// Adapters that already hold a complete population can run the same terminal
/// against the slice. The normal collection API keeps its borrowed row types.
impl<S: crate::scoped::BaseMemSource + Copy> Executor for S {
    type Error = EvalError;

    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, EvalError> {
        if fetch == Fetch::First {
            return Ok(collect_projected_one(*self, plan)?.into_iter().collect());
        }
        collect_projected(*self, plan)
    }

    fn exec_count(&self, plan: &LogicalPlan<Self::Entity>) -> Result<usize, EvalError> {
        mem_count(*self, plan)
    }

    fn exec_aggregate<Out: FromRow>(
        &self,
        question: &Question<Self::Entity, Measures<Out>>,
    ) -> Result<Out, EvalError> {
        crate::group::eval_mem_aggregate(*self, question)
    }
}

pub(crate) fn limit_to_first<T: Queryable>(plan: &mut LogicalPlan<T>) {
    let data = plan.data_mut();
    data.stages.push(LogicalStage::Take(1));
}

pub(crate) fn mem_facts<S: MemSource>(source: &S, plan: &LogicalPlan<S::Entity>) -> RunFacts {
    let input = source.exact_len();
    let mut upper = input;
    let mut exact = input.is_some();
    if plan.known_filter().is_some() {
        exact = false;
    } else if !plan.is_empty_plan() {
        for stage in plan.stages() {
            match stage {
                LogicalStage::Filter(_) | LogicalStage::Group(_) => exact = false,
                LogicalStage::GroupWindow(spec) => {
                    exact = false;
                    if spec.take == Some(0) {
                        upper = Some(0);
                    }
                }
                LogicalStage::Sort(_) | LogicalStage::Analytic(_) => {}
                LogicalStage::Skip(n) => upper = upper.map(|limit| limit.saturating_sub(*n)),
                LogicalStage::Take(n) => upper = Some(upper.map_or(*n, |limit| limit.min(*n))),
            }
        }
    }
    let output = if exact || upper == Some(0) {
        upper
    } else {
        None
    };
    match (input, output) {
        (Some(input), output) => RunFacts::collection(input as u64, output.map(|n| n as u64)),
        (None, Some(output)) => RunFacts::stream().with_output_total(output as u64),
        (None, None) => RunFacts::stream(),
    }
}

/// Facts for a pull cursor. See [`MemSource::cursor_counts_own_input`].
fn mem_cursor_facts<S: MemSource>(source: &S, plan: &LogicalPlan<S::Entity>) -> RunFacts {
    let facts = mem_facts(source, plan);
    if source.cursor_counts_own_input() {
        facts
    } else {
        facts.without_input()
    }
}

pub(crate) fn collect_projected_one<S: MemSource, Out: FromRow>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<Option<Out>, EvalError> {
    if plan.has_group() {
        let mut limited = plan.clone();
        limit_to_first(&mut limited);
        return Ok(collect_projected(source, &limited)?.into_iter().next());
    }
    let (input, mut scan) = prepared::prepare(source, plan)?;
    let Some(item) = scan.first_item(input)? else {
        return Ok(None);
    };
    let mut values = Vec::new();
    project_item(item, plan, &mut values).map(Some)
}

pub(crate) fn exec_mem_whole_one<S: MemSource, Mon: Observe<S::Item>>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    monitor: Mon,
) -> Result<(Option<S::Item>, RunReport), EvalError> {
    if !Mon::ACTIVE {
        let facts = mem_facts(&source, plan);
        let (input, mut scan) = prepared::prepare(source, plan)?;
        let item = scan.first_item(input)?;
        let yielded = u64::from(item.is_some());
        return Ok((item, unmonitored_report(facts, yielded)));
    }
    let mut limited = plan.clone();
    limit_to_first(&mut limited);
    let (rows, report) = exec_mem_whole_all(source, &limited, monitor)?;
    Ok((rows.into_iter().next(), report))
}

pub(crate) fn exec_mem_projected_one<S: MemSource, Out: FromRow, Mon: Observe<Out>>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    monitor: Mon,
) -> Result<(Option<Out>, RunReport), EvalError> {
    if !Mon::ACTIVE {
        let facts = mem_facts(&source, plan);
        let item = collect_projected_one(source, plan)?;
        let yielded = u64::from(item.is_some());
        return Ok((item, unmonitored_report(facts, yielded)));
    }
    let mut limited = plan.clone();
    limit_to_first(&mut limited);
    let (rows, report) = exec_mem_projected_all(source, &limited, monitor)?;
    Ok((rows.into_iter().next(), report))
}

pub(crate) fn exec_mem_whole_all<S: MemSource, Mon: Observe<S::Item>>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    monitor: Mon,
) -> Result<(Vec<S::Item>, RunReport), EvalError> {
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
        for mut row in projected {
            match Out::take_row(&mut row) {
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

// Only member-retaining groups materialize their projected input. Ordinary
// projected queries remain plans and cannot be mistaken for a new source.
#[doc(hidden)]
pub struct ProjectedMembers<S: LinqSource, O: Queryable>(
    pub(crate) S,
    pub(crate) Plan<S::Entity, O, Projected>,
);
impl<S: MemSource, O: Queryable> LinqSource for ProjectedMembers<S, O> {
    type Entity = O;
    type Family = crate::exec::InMemory;
}

impl<S: MemSource, O: Queryable> crate::FirstRow for ProjectedMembers<S, O> {}
impl<S: MemSource, O: Queryable> MemSource for ProjectedMembers<S, O> {
    type Item = O;
    const ORDER: OrderState = S::ORDER;
    fn validate_input(&self) -> Result<(), EvalError> {
        self.0.validate_input()?;
        self.1.validate()
    }
    fn try_into_items(self) -> Result<Vec<O>, EvalError> {
        collect_projected(self.0, &self.1)
    }
}

/// Destination collection adapter for in-memory queries.
pub trait MemCollect<S: MemSource, Out, Mode>: Sized {
    /// Element type observed and collected into the destination.
    type Item;
    /// Executes `plan` over `source` and collects the resulting items into `Self`.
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
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(Self, RunReport), EvalError> {
                exec_mem_projected_all(source, &plan, monitor)
                    .map(|(rows, rep)| (<Self as Collect<$out>>::from_vec(rows), rep))
            }
        }
    )+};
}
owned_dest! {
    impl[Out: FromRow] Out => Vec<Out>;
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
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(Self, RunReport), EvalError> {
                exec_mem_whole_all(source, &plan, monitor)
                    .map(|(rows, rep)| (<Self as Collect<&'a T>>::from_vec(rows), rep))
            }
        }
    )+};
}
borrowed_dest! {
    impl[] Vec<&'a T>;
    impl[] VecDeque<&'a T>;
    impl[H: BuildHasher + Default] HashSet<&'a T, H> [where T: Eq + Hash];
    impl[] BTreeSet<&'a T> [where T: Ord];
}

type PullFn<'a, Item> = Box<dyn FnMut(&mut u64) -> Result<Option<Item>, EvalError> + 'a>;

enum MemPull<'a, Item> {
    Empty,
    Stream(PullFn<'a, Item>),
}

/// Pull-first synchronous cursor over an in-memory [`MemSource`].
pub struct MemRowCursor<'a, Item> {
    output_total: Option<u64>,
    seen_delta: u64,
    pull: MemPull<'a, Item>,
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

fn scan_pages<T: Queryable, I: MemItem<T>, Out>(
    mut iter: impl Iterator<Item = I>,
    mut position: prepared::ScanPosition,
    plan: LogicalPlan<T>,
    single_row: bool,
    direct_source: bool,
    mut map: impl FnMut(I, &LogicalPlan<T>) -> Result<Out, EvalError>,
) -> impl FnMut(&mut u64) -> Result<Option<Out>, EvalError> {
    let mut block = Vec::new();
    let mut pending = VecDeque::new();
    move |seen| loop {
        if let Some(item) = pending.pop_front() {
            return map(item, &plan).map(Some);
        }
        let Some(mask) = position.next_block(
            &plan,
            &mut iter,
            &mut block,
            single_row,
            if direct_source {
                Some(&mut *seen)
            } else {
                None
            },
        )?
        else {
            return Ok(None);
        };
        for (i, item) in block.drain(..).enumerate() {
            if mask & (1u64 << i) != 0 {
                pending.push_back(item);
            }
        }
    }
}

// A mixed local join may change threads between pulls. Preserve the concrete
// iterator's Send proof until after building the same scan as a local cursor.
pub(crate) type SendPull<'a> =
    Box<dyn FnMut(&mut u64) -> Result<Option<ScalarRow>, EvalError> + Send + 'a>;

pub(crate) trait SendPages: MemSource {
    fn pages_for_join<'a>(self, plan: LogicalPlan<Self::Entity>) -> Result<SendPull<'a>, EvalError>
    where
        Self: 'a;
}

fn send_pages<'a, S, I>(
    source: S,
    plan: LogicalPlan<S::Entity>,
    items: impl FnOnce(S) -> I,
) -> Result<SendPull<'a>, EvalError>
where
    S: MemSource + 'a,
    S::Item: Send + 'a,
    I: Iterator<Item = S::Item> + Send + 'a,
{
    source.validate_input()?;
    plan.validate()?;
    let (input, position, _, direct, single) = prepared::prepare_paging_observed(source, &plan)?;
    let iter: Box<dyn Iterator<Item = S::Item> + Send + 'a> = match input {
        prepared::Input::Source(s) => Box::new(items(s)),
        prepared::Input::Buffered(v) => Box::new(v.into_iter()),
    };
    let mut values = Vec::new();
    Ok(Box::new(scan_pages(
        iter,
        position,
        plan,
        single,
        direct,
        move |item, plan| project_item(item, plan, &mut values),
    )))
}

impl<'r, E: VecElement + Sync> SendPages for &'r Vec<E>
where
    E::Borrowed<'r>: Send,
{
    fn pages_for_join<'a>(self, plan: LogicalPlan<Self::Entity>) -> Result<SendPull<'a>, EvalError>
    where
        Self: 'a,
    {
        send_pages(self, plan, |s| s.iter().map(|item| item.row()))
    }
}

impl<S: SendPages + Clone> SendPages for &crate::scoped::Scoped<S> {
    fn pages_for_join<'a>(self, plan: LogicalPlan<Self::Entity>) -> Result<SendPull<'a>, EvalError>
    where
        Self: 'a,
    {
        let (source, scope) = self.clone().into_scoped_parts();
        source.pages_for_join(crate::scoped::prepend_scope_logical(&scope, &plan))
    }
}

fn open_mem_streaming_cursor<'a, S: MemSource + 'a, Out: 'a>(
    source: S,
    plan: LogicalPlan<S::Entity>,
    facts: RunFacts,
    map: impl FnMut(S::Item, &LogicalPlan<S::Entity>) -> Result<Out, EvalError> + 'a,
) -> Result<(RunFacts, MemRowCursor<'a, Out>), EvalError> {
    let (input, position, seen_delta, direct_source, single_row) =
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
    let pull = MemPull::Stream(Box::new(scan_pages(
        input.page_items()?,
        position,
        plan,
        single_row,
        direct_source,
        map,
    )));

    Ok((
        facts,
        MemRowCursor {
            output_total: facts.output_total,
            seen_delta,
            pull,
        },
    ))
}

// Count a one-shot selection by retaining just the surviving inputs. Leave
// final decoding lazy, and reuse an exact total when the source already has one.
fn selected_cursor<'a, S: MemSource + 'a, Out: 'a>(
    source: S,
    plan: LogicalPlan<S::Entity>,
    facts: RunFacts,
    with_total: bool,
    mut map: impl FnMut(S::Item, &LogicalPlan<S::Entity>) -> Result<Out, EvalError> + 'a,
) -> Result<(RunFacts, ReadyCursor<MemRowCursor<'a, Out>>), EvalError> {
    if !with_total || facts.output_total.is_some() {
        let (facts, cursor) = source.open_mem_cursor(plan, facts, map)?;
        return Ok((facts, ReadyCursor(cursor)));
    }
    let (facts, mut cursor) = source.open_mem_cursor(plan.clone(), facts, |item, _| Ok(item))?;
    let mut items = VecDeque::new();
    while let Some(item) = cursor.next_item()? {
        items.push_back(item);
    }
    let facts = facts.with_output_total(items.len() as u64);
    let pull = MemPull::Stream(Box::new(move |_| {
        items.pop_front().map(|item| map(item, &plan)).transpose()
    }));
    Ok((
        facts,
        ReadyCursor(MemRowCursor {
            output_total: facts.output_total,
            seen_delta: cursor.take_seen_input(),
            pull,
        }),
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
        mem_cursor_facts(self, plan)
    }

    fn open_rows<'a>(
        self,
        plan: Plan<Self::Entity, S::Entity, M>,
        with_total: bool,
    ) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        S::Entity: 'a,
        M: 'a,
    {
        std::future::ready(Self::open_rows_sync(self, plan, with_total))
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
        with_total: bool,
    ) -> Result<(RunFacts, Self::Cursor<'a>), EvalError>
    where
        Self: 'a,
        S::Entity: 'a,
        M: 'a,
    {
        self.validate_input()?;
        plan.logical.validate()?;
        let facts = mem_cursor_facts(&self, &plan.logical);
        selected_cursor(self, plan.logical, facts, with_total, |item, _| Ok(item))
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
        mem_cursor_facts(self, plan)
    }

    fn open_rows<'a>(
        self,
        plan: Plan<Self::Entity, Out, Projected>,
        with_total: bool,
    ) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
    {
        std::future::ready(Self::open_rows_sync(self, plan, with_total))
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
        with_total: bool,
    ) -> Result<(RunFacts, Self::Cursor<'a>), EvalError>
    where
        Self: 'a,
        Out: 'a,
    {
        self.validate_input()?;
        plan.logical.validate()?;
        let facts = mem_cursor_facts(&self, &plan.logical);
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
            let facts = facts.with_output_total(projected.len() as u64);
            let mut iter = projected.into_iter();
            let pull = MemPull::Stream(Box::new(move |_| match iter.next() {
                Some(mut row) => Out::take_row(&mut row).map(Some).map_err(EvalError::from),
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
        selected_cursor(self, plan.logical, facts, with_total, move |item, plan| {
            project_item(item, plan, &mut values)
        })
    }

    fn next_row_sync<'a>(cursor: &mut Self::Cursor<'a>) -> Result<Option<Self::Item>, EvalError>
    where
        Self: 'a,
        Out: 'a,
    {
        SyncCursor::next_item(cursor)
    }
}

/// In-place filtering with a query predicate: `tickets.retain_matching(|t| t.open)`.
pub trait RetainMatching<T: Queryable> {
    /// Keeps the elements the predicate accepts and returns how many were removed.
    /// If evaluating any element fails, the collection is left intact.
    fn retain_matching<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(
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
        impl<T: Queryable> RetainMatching<T> for $coll<T> {
            fn retain_matching<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(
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

impl<T: Queryable + Eq + Hash, H: BuildHasher> RetainMatching<T> for HashSet<T, H> {
    fn retain_matching<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(
        &mut self,
        f: F,
    ) -> Result<usize, EvalError> {
        let plan = crate::ir::Plan::<T>::new().query(f);
        let mut keep = keeper(plan.prepare()?);
        let mut error = None;
        let removed: Vec<_> = self
            .extract_if(|row| {
                if error.is_some() {
                    return false;
                }
                match keep(row) {
                    Ok(keep) => !keep,
                    Err(err) => {
                        error = Some(err);
                        false
                    }
                }
            })
            .collect();
        if let Some(err) = error {
            self.extend(removed);
            return Err(err);
        }
        Ok(removed.len())
    }
}
