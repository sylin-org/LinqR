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
mod paging;
mod watch;

use crate::entity::{ColumnType, FromRow, Queryable};
use crate::ir::{EvalError, eval_expr, LogicalPlan, OrderState, Projected, Scalar};
use crate::cardinality::{Cardinality, CardinalitySource};
use crate::query::{Collect, Fetch, IntoFilter, LinqSource, Query, Terminals};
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
impl<E: VecElement> LinqSource for &Vec<E> { type Entity = E::Row; }
impl<'a, E: VecElement> MemSource for &'a Vec<E> {
    type Item = E::Borrowed<'a>;
    const ORDER: OrderState = OrderState::TotalOrder;
    fn exact_len(&self) -> Option<usize> { Some(self.len()) }
    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> { Ok(self.iter().map(E::row).collect()) }
    fn page_items<'p>(self) -> Result<Box<dyn Iterator<Item = Self::Item> + 'p>, EvalError>
    where Self: 'p, Self::Item: 'p {
        Ok(Box::new(self.iter().map(E::row)))
    }
    fn as_rows(&self) -> Option<prepared::Rows<'_, Self::Entity>> { E::as_rows(self) }
    fn try_visit_until(self, visit: impl FnMut(Self::Item) -> Result<bool, EvalError>) -> Result<(), EvalError> {
        visit_until(self.iter().map(E::row), visit)
    }
    fn try_for_each_item(self, visit: impl FnMut(Self::Item) -> Result<(), EvalError>) -> Result<(), EvalError> {
        self.iter().map(E::row).try_for_each(visit)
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

pub(crate) fn try_eval_grouped_observed<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
    mut on_scanned: impl FnMut(usize),
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    plan.validate()?;
    use crate::ir::{eval_post_group_stages, project_group_rows, GroupFold, LogicalStage};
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
    let prefix = prefix_before_group(plan, group_pos);
    prepared::observe(source, &prefix, |event| {
        match event {
            prepared::ScanEvent::Scanned(n) => on_scanned(n),
            prepared::ScanEvent::Selected(item) => fold.observe_entity(item.borrow())?,
        }
        Ok(())
    })?;
    let (gen, grouped) = eval_post_group_stages(
        &arena.nodes,
        &arena.params,
        &plan.stages()[group_pos + 1..],
        spec.generation,
        fold.finish(),
    )?;
    project_group_rows(&arena.nodes, &arena.params, gen, grouped, plan.projections())
}

fn grouped_population<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<(u16, Vec<Vec<Scalar>>), EvalError> {
    plan.validate()?;
    use crate::ir::{eval_post_group_stages, GroupFold, LogicalStage};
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
        let prefix = prefix_before_group(plan, group_pos);
        visit_selected(source, &prefix, |item| fold.observe_entity(item.borrow()))?;
    }
    eval_post_group_stages(
        &arena.nodes,
        &arena.params,
        &plan.stages()[group_pos + 1..],
        spec.generation,
        fold.finish(),
    )
}

pub(crate) fn try_eval_grouped_scalars<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    let (generation, rows) = grouped_population(source, plan)?;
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
    if plan.has_group() {
        let (generation, rows) = grouped_population(source, plan)?;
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

impl<S: MemSource> Terminals for S {
    type Count = Result<usize, EvalError>;
    type Exists = Result<bool, EvalError>;
    fn run_count(self, plan: LogicalPlan<S::Entity>) -> Self::Count {
        selected_count(self, &plan, usize::MAX)
    }
    fn run_exists(self, plan: LogicalPlan<S::Entity>) -> Self::Exists {
        selected_count(self, &plan, 1).map(|count| count != 0)
    }
}

impl<S: MemSource> CardinalitySource for S {
    type Decision = Result<bool, EvalError>;

    fn run_cardinality(
        self,
        plan: LogicalPlan<S::Entity>,
        question: Cardinality,
    ) -> Self::Decision {
        let cap = question.bound();
        if cap == 0 {
            plan.validate()?;
            return Ok(true);
        }
        selected_count(self, &plan, cap).map(|n| question.finish(n))
    }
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

/// Fallible materialization for in-memory queries.
pub trait CollectionResults: Sized {
    type Item;

    /// The first selected row in the query's established order.
    fn first(self) -> Result<Option<Self::Item>, EvalError>;

    /// The selected rows. A whole-row query over a borrowed collection yields references.
    fn to_vec(self) -> Result<Vec<Self::Item>, EvalError>;

    /// Runs the query into the requested destination, borrowing or copying entities as specified.
    fn collect_into<Dest: CollectionDestination<Self>>(self) -> Result<Dest, EvalError> {
        Dest::collect_query(self)
    }
}

fn limit_to_first<T: Queryable>(plan: &mut LogicalPlan<T>) {
    let data = plan.data_mut();
    data.stages.push(crate::ir::LogicalStage::Take(1));
    data.refresh_mask();
}

impl<S: MemSource, Out: FromRow, I: crate::join::QueryInput<S>> CollectionResults
    for Query<S, Out, (), Projected, I>
{
    type Item = Out;

    fn first(mut self) -> Result<Option<Out>, EvalError> {
        limit_to_first(&mut self.plan.logical);
        Ok(self.to_vec()?.into_iter().next())
    }

    fn to_vec(self) -> Result<Vec<Out>, EvalError> {
        let (source, plan) = self.into_parts();
        collect_projected(source, &plan)
    }
}

impl<S: MemSource, M: crate::ir::WholeRowMode, I: crate::join::QueryInput<S>> CollectionResults
    for Query<S, S::Entity, (), M, I>
{
    type Item = S::Item;

    fn first(mut self) -> Result<Option<S::Item>, EvalError> {
        limit_to_first(&mut self.plan.logical);
        Ok(self.to_vec()?.into_iter().next())
    }

    fn to_vec(self) -> Result<Vec<S::Item>, EvalError> {
        let (source, plan) = self.into_parts();
        try_run(source, &plan)
    }
}

// Grouping consumes the actual output rows (including projected group members).
impl<S: MemSource, O: Queryable> LinqSource for Query<S, O, (), Projected> {
    type Entity = O;
}
impl<S: MemSource, O: Queryable> MemSource for Query<S, O, (), Projected> {
    type Item = O;
    const ORDER: OrderState = S::ORDER;
    fn try_into_items(self) -> Result<Vec<O>, EvalError> {
        self.to_vec()
    }
}

/// A destination for an in-memory query.
pub trait CollectionDestination<Q>: Sized {
    fn collect_query(query: Q) -> Result<Self, EvalError>;
}

// Owned destinations can also copy complete entities from borrowed sources.
macro_rules! owned_dest {
    ($(impl[$($g:tt)*] $out:ty => $dest:ty;)+) => {$(
        impl<S: MemSource, M, I: crate::join::QueryInput<S>, $($g)*> CollectionDestination<Query<S, $out, (), M, I>> for $dest {
            fn collect_query(q: Query<S, $out, (), M, I>) -> Result<Self, EvalError> {
                let (source, mut plan) = q.into_parts();
                if let Fetch::First = <Self as Collect<$out>>::FETCH {
                    limit_to_first(&mut plan.logical);
                }
                collect_projected(source, &plan).map(<Self as Collect<$out>>::from_vec)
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
    ($(impl[$($b:tt)*] $dest:ty;)+) => {$(
        impl<'a, T: Queryable + $($b)*, M: crate::ir::WholeRowMode, S: MemSource<Entity = T, Item = &'a T>, I: crate::join::QueryInput<S>>
            CollectionDestination<Query<S, T, (), M, I>> for $dest
        {
            fn collect_query(q: Query<S, T, (), M, I>) -> Result<Self, EvalError> {
                let (source, mut plan) = q.into_parts();
                if let Fetch::First = <Self as Collect<&'a T>>::FETCH {
                    limit_to_first(&mut plan.logical);
                }
                try_run(source, &plan).map(<Self as Collect<&'a T>>::from_vec)
            }
        }
    )+};
}
borrowed_dest! {
    impl[] Vec<&'a T>;
    impl[] Option<&'a T>;
    impl[] VecDeque<&'a T>;
    impl[Eq + Hash] HashSet<&'a T>;
    impl[Ord] BTreeSet<&'a T>;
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

fn keeper<T: Queryable>(
    plan: &crate::ir::Plan<T>,
) -> impl FnMut(&T) -> Result<bool, EvalError> + '_ {
    let mut scan = prepared::filters(plan);
    move |row: &T| {
        let keep = scan.mask(prepared::Rows::Values(std::slice::from_ref(row))) != 0;
        scan.finish()?;
        Ok(keep)
    }
}

macro_rules! retain_sequence {
    ($($coll:ident),+ $(,)?) => {$(
        impl<T: Queryable> RetainQuery<T> for $coll<T> {
            fn retain_query<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(
                &mut self,
                f: F,
            ) -> Result<usize, EvalError> {
                let plan = crate::ir::Plan::<T>::new().query(f);
                plan.validate()?;
                let decisions: Vec<bool> = self.iter().map(keeper(&plan)).collect::<Result<_, _>>()?;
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
        plan.validate()?;
        let mut keep = keeper(&plan);
        let mut removed = Vec::new();
        for row in &*self {
            if !keep(row)? {
                removed.push(row.duplicate());
            }
        }
        Ok(removed.into_iter().filter(|row| self.remove(row)).count())
    }
}
