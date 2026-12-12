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
//! `HashSet<&T>` and `BTreeSet<&T>` without cloning any row. `for` loops and iterator chains take
//! the query directly; projection happens lazily, one item per `next()`.

#[doc(hidden)]
pub mod prepared;
mod paging;
mod watch;

use crate::entity::{ColumnType, FromRow, Queryable};
use crate::ir::{EvalError, eval_expr, LogicalPlan, OrderState, Projected, Scalar};
use crate::cardinality::{Cardinality, CardinalitySource};
use crate::query::{IntoFilter, LinqSource, Query, Terminals};
use std::any::Any;
use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, Hash};
use std::marker::PhantomData;

/// What an in-memory source yields per row: `&T` or `T`.
pub trait MemItem<T: Queryable>: Borrow<T> {
    /// The row as the destination's element type, for a query without a projection.
    fn into_out<Out: FromRow>(self) -> Out;
    #[doc(hidden)]
    fn borrowed_any<'a>(&self) -> Option<&'a dyn Any>
    where
        Self: 'a,
    {
        None
    }
}

fn decode<T: Queryable, Out: FromRow>(row: &T) -> Out {
    Out::from_entity(row).unwrap_or_else(|| Out::from_row(&mut row.leaf_scalars().into_iter()))
}

impl<T: Queryable> MemItem<T> for &T {
    fn into_out<Out: FromRow>(self) -> Out {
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
    fn into_out<Out: FromRow>(self) -> Out {
        let mut slot = Some(self);
        if let Some(same) = (&mut slot as &mut dyn Any).downcast_mut::<Option<Out>>() {
            return same.take().expect("the slot was just filled");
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
    fn into_items(self) -> Vec<Self::Item>;
    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> { Ok(self.into_items()) }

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

    /// Test source items in order. Collections with a native iterator can stop at the first match.
    fn any_item(self, test: impl FnMut(Self::Item) -> bool) -> bool {
        self.try_into_items().expect("in-memory query succeeded").into_iter().any(test)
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
            fn into_items(self) -> Vec<&'a T> {
                let $s = self;
                $items.collect()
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
            fn any_item(self, test: impl FnMut(Self::Item) -> bool) -> bool {
                let $s = self;
                $items.any(test)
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
    fn into_items(self) -> Vec<Self::Item> { self.iter().map(E::row).collect() }
    fn page_items<'p>(self) -> Result<Box<dyn Iterator<Item = Self::Item> + 'p>, EvalError>
    where Self: 'p, Self::Item: 'p {
        Ok(Box::new(self.iter().map(E::row)))
    }
    fn as_rows(&self) -> Option<prepared::Rows<'_, Self::Entity>> { E::as_rows(self) }
    fn any_item(self, test: impl FnMut(Self::Item) -> bool) -> bool {
        self.iter().map(E::row).any(test)
    }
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
            fn into_items(self) -> Vec<T> {
                self.0.into()
            }
            fn page_items<'a>(self) -> Result<Box<dyn Iterator<Item = T> + 'a>, EvalError>
            where Self: 'a {
                Ok(Box::new(self.0.into_iter()))
            }
            fn try_visit_until(self, visit: impl FnMut(T) -> Result<bool, EvalError>) -> Result<(), EvalError> {
                visit_until(self.0, visit)
            }
            fn any_item(self, test: impl FnMut(T) -> bool) -> bool {
                self.0.into_iter().any(test)
            }
            fn try_for_each_item(self, visit: impl FnMut(T) -> Result<(), EvalError>) -> Result<(), EvalError> {
                self.0.into_iter().try_for_each(visit)
            }
        }
    )+};
}
owned_source!(Vec => Vec::as_slice, VecDeque);

pub(crate) fn run<S: MemSource>(source: S, plan: &LogicalPlan<S::Entity>) -> Vec<S::Item> {
    try_run(source, plan).expect("in-memory query succeeded")
}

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

pub(crate) fn try_eval_grouped_scalars<S: MemSource>(
    source: S,
    plan: &LogicalPlan<S::Entity>,
) -> Result<Vec<Vec<Scalar>>, EvalError> {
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
    if group_pos == 0 {
        source.try_for_each_item(|item| fold.observe_entity(item.borrow()))?;
    } else {
        let prefix = prefix_before_group(plan, group_pos);
        visit_selected(source, &prefix, |item| fold.observe_entity(item.borrow()))?;
    }
    let (gen, grouped) = eval_post_group_stages(
        &arena.nodes,
        &arena.params,
        &plan.stages()[group_pos + 1..],
        spec.generation,
        fold.finish(),
    )?;
    project_group_rows(&arena.nodes, &arena.params, gen, grouped, plan.projections())
}

impl<S: MemSource> Terminals for S {
    type Count = usize;
    type Exists = bool;
    fn run_count(self, plan: LogicalPlan<S::Entity>) -> usize {
        if plan.has_group() {
            return try_eval_grouped_scalars(self, &plan)
                .expect("in-memory query succeeded")
                .len();
        }
        let (input, mut scan) = prepared::prepare_unordered(self, &plan).expect("in-memory query succeeded");
        let mut n = 0;
        scan.blocks(input, |_, mask| { n += mask.count_ones() as usize; Ok(true) }).expect("in-memory query succeeded");
        n
    }
    fn run_exists(self, plan: LogicalPlan<S::Entity>) -> bool {
        if plan.has_group() {
            return !try_eval_grouped_scalars(self, &plan)
                .expect("in-memory query succeeded")
                .is_empty();
        }
        let (input, mut scan) = prepared::prepare_unordered(self, &plan).expect("in-memory query succeeded");
        scan.has_match(input).expect("in-memory query succeeded")
    }
}

impl<S: MemSource> CardinalitySource for S {
    type Decision = bool;

    fn run_cardinality(self, plan: LogicalPlan<S::Entity>, question: Cardinality) -> bool {
        let cap = question.bound();
        if cap == 0 {
            return true;
        }
        if plan.has_group() {
            let selected = try_eval_grouped_scalars(self, &plan)
                .expect("in-memory query succeeded")
                .len();
            return question.finish(selected);
        }
        let (input, mut scan) = prepared::prepare_unordered(self, &plan).expect("in-memory query succeeded");
        let mut selected = 0usize;
        scan.blocks(input, |_, mask| {
            selected = selected.saturating_add(mask.count_ones() as usize).min(cap);
            Ok(selected < cap)
        }).expect("in-memory query succeeded");
        question.finish(selected)
    }
}

enum MemIterInner<S: MemSource> {
    Items {
        items: std::vec::IntoIter<S::Item>,
        plan: LogicalPlan<S::Entity>,
        values: Vec<Scalar>,
    },
    Grouped(std::vec::IntoIter<Vec<Scalar>>),
}

/// The rows of an in-memory query. Filtering, sorting and windowing are done when the iterator is
/// created; each item is projected (or moved, or cloned) when it is asked for.
pub struct MemIter<S: MemSource, Out> {
    inner: MemIterInner<S>,
    _out: PhantomData<fn() -> Out>,
}

pub(crate) fn project_item<T: Queryable, I: MemItem<T>, O: FromRow>(
    item: I, plan: &LogicalPlan<T>, values: &mut Vec<Scalar>,
) -> Result<O, EvalError> {
    if plan.projections().is_empty() {
        return Ok(item.into_out());
    }
    let arena = plan.arena();
    values.clear();
    for &id in plan.projections() {
        values.push(eval_expr(&arena.nodes, &arena.params, id, item.borrow())?);
    }
    Ok(O::from_row(&mut values.drain(..)))
}

impl<S: MemSource, Out: FromRow> Iterator for MemIter<S, Out> {
    type Item = Out;
    fn next(&mut self) -> Option<Out> {
        match &mut self.inner {
            MemIterInner::Items { items, plan, values } => {
                let item = items.next()?;
                Some(project_item(item, plan, values).expect("projection evaluated"))
            }
            MemIterInner::Grouped(rows) => {
                let row = rows.next()?;
                Some(Out::from_row(&mut row.into_iter()))
            }
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.inner {
            MemIterInner::Items { items, .. } => items.size_hint(),
            MemIterInner::Grouped(rows) => rows.size_hint(),
        }
    }
}

impl<S: MemSource, Out: FromRow> ExactSizeIterator for MemIter<S, Out> {}

fn rows<S: MemSource, Out: FromRow, Dest, M>(q: Query<S, Out, Dest, M>) -> MemIter<S, Out> {
    let (source, plan) = q.into_parts();
    let inner = if plan.has_group() {
        MemIterInner::Grouped(
            try_eval_grouped_scalars(source, &plan)
                .expect("in-memory query succeeded")
                .into_iter(),
        )
    } else {
        MemIterInner::Items {
            items: run(source, &plan).into_iter(),
            plan: plan.logical,
            values: Vec::new(),
        }
    };
    MemIter { inner, _out: PhantomData }
}

/// `for row in query { .. }` and `query.into_iter().map(..).sum()`.
impl<S: MemSource, Out: FromRow> IntoIterator for Query<S, Out, (), Projected> {
    type Item = Out;
    type IntoIter = MemIter<S, Out>;
    fn into_iter(self) -> MemIter<S, Out> {
        rows(self)
    }
}

impl<S: MemSource, M: crate::ir::WholeRowMode> IntoIterator for Query<S, S::Entity, (), M> {
    type Item = S::Item;
    type IntoIter = std::vec::IntoIter<S::Item>;
    fn into_iter(self) -> Self::IntoIter {
        let (source, plan) = self.into_parts();
        run(source, &plan).into_iter()
    }
}

// Grouping consumes the actual output rows (including projected group members).
impl<S: MemSource, O: Queryable> LinqSource for Query<S, O, (), Projected> {
    type Entity = O;
}
impl<S: MemSource, O: Queryable> MemSource for Query<S, O, (), Projected> {
    type Item = O;
    const ORDER: OrderState = S::ORDER;
    fn into_items(self) -> Vec<O> { self.into_iter().collect() }
    fn try_into_items(self) -> Result<Vec<O>, EvalError> {
        self.try_to_vec()
    }
}

impl<S: MemSource, Out: FromRow> Query<S, Out, (), Projected> {
    /// Materializes projected or grouped in-memory rows, returning [`EvalError`] on failure.
    pub fn try_to_vec(self) -> Result<Vec<Out>, EvalError> {
        let (source, plan) = self.into_parts();
        if plan.has_group() {
            let rows = try_eval_grouped_scalars(source, &plan)?;
            return Ok(rows
                .into_iter()
                .map(|r| Out::from_row(&mut r.into_iter()))
                .collect());
        }
        let mut values = Vec::new();
        let mut results = Vec::new();
        visit_selected(source, &plan, |item| {
            results.push(project_item(item, &plan, &mut values)?);
            Ok(())
        })?;
        Ok(results)
    }
}

impl<S: MemSource, M: crate::ir::WholeRowMode> Query<S, S::Entity, (), M> {
    /// Materializes selected in-memory items, returning [`EvalError`] on failure.
    pub fn try_to_vec(self) -> Result<Vec<S::Item>, EvalError> {
        let (source, plan) = self.into_parts();
        try_run(source, &plan)
    }
}

/// The first item in the query's established order.
pub trait CollectionResults: IntoIterator + Sized {
    fn first(self) -> Option<Self::Item>;
    fn to_vec(self) -> Vec<Self::Item> { self.into_iter().collect() }
}
impl<S: MemSource, O, M> CollectionResults for Query<S, O, (), M>
where Self: IntoIterator {
    fn first(mut self) -> Option<Self::Item> {
        self.plan.logical.data_mut().stages.push(crate::ir::LogicalStage::Take(1));
        self.into_iter().next()
    }
}

/// Default vector materialization used by the destination-directed query context.
#[doc(hidden)]
pub trait DefaultVec {
    type Item;
    fn materialize(self) -> Vec<Self::Item>;
}
// In the attribute expansion, method resolution can see the receiver's actual type.
// Only a LinqR query gets the default row ownership; other expressions keep normal Into inference.
#[doc(hidden)]
pub struct Binding<T>(pub T);
impl<T: DefaultVec> Binding<T> {
    pub fn resolve(self) -> Vec<T::Item> { self.0.materialize() }
}
#[doc(hidden)]
pub trait ConvertBinding<O> { fn resolve(self) -> O; }
impl<T: Into<O>, O> ConvertBinding<O> for Binding<T> {
    fn resolve(self) -> O { self.0.into() }
}
impl<S: MemSource, O, M> DefaultVec for Query<S, O, (), M>
where Self: IntoIterator {
    type Item = <Self as IntoIterator>::Item;
    fn materialize(self) -> Vec<Self::Item> { self.into_iter().collect() }
}
// Owned destinations: the element type is the query's own `Out`.
macro_rules! owned_dest {
    ($(impl[$($g:tt)*] $out:ty => $dest:ty;)+) => {$(
        impl<S: MemSource, M, $($g)*> From<Query<S, $out, $dest, M>> for $dest {
            fn from(q: Query<S, $out, $dest, M>) -> Self {
                rows(q).collect()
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
impl<S: MemSource, Out: FromRow, M> From<Query<S, Out, Option<Out>, M>> for Option<Out> {
    fn from(q: Query<S, Out, Option<Out>, M>) -> Self {
        rows(q).next()
    }
}

// Borrowed destinations: references into the source, for a query without a projection.
macro_rules! borrowed_dest {
    ($(impl[$($b:tt)*] $dest:ty;)+) => {$(
        impl<'a, T: Queryable + $($b)*, M: crate::ir::WholeRowMode, S: MemSource<Entity = T, Item = &'a T>> From<Query<S, T, $dest, M>> for $dest {
            fn from(q: Query<S, T, $dest, M>) -> Self {
                let (source, plan) = q.into_parts();
                run(source, &plan).into_iter().collect()
            }
        }
    )+};
}
borrowed_dest! {
    impl[] Vec<&'a T>;
    impl[] VecDeque<&'a T>;
    impl[Eq + Hash] HashSet<&'a T>;
    impl[Ord] BTreeSet<&'a T>;
}
impl<'a, T: Queryable, M: crate::ir::WholeRowMode, S: MemSource<Entity = T, Item = &'a T>> From<Query<S, T, Option<&'a T>, M>> for Option<&'a T> {
    fn from(q: Query<S, T, Option<&'a T>, M>) -> Self {
        let (source, plan) = q.into_parts();
        run(source, &plan).into_iter().next()
    }
}

/// In-place filtering with a query predicate: `tickets.retain_query(|t| t.open)`.
pub trait RetainQuery<T: Queryable> {
    /// Keeps the elements the predicate accepts and returns how many were removed. Takes an
    /// unadorned closure or `q!(|p| ..)`, like `.query(..)`.
    fn retain_query<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(&mut self, f: F) -> usize;
}

fn keeper<T: Queryable>(plan: &crate::ir::Plan<T>) -> impl FnMut(&T) -> bool + '_ {
    let mut scan = prepared::filters(plan);
    move |row: &T| {
        let keep = scan.mask(prepared::Rows::Values(std::slice::from_ref(row))) != 0;
        scan.finish().expect("predicate evaluated");
        keep
    }
}

macro_rules! retain_query {
    ($(impl[$($g:tt)*] [$($bound:tt)*] $coll:ty;)+) => {$(
        impl<T: Queryable $($bound)*, $($g)*> RetainQuery<T> for $coll {
            fn retain_query<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(&mut self, f: F) -> usize {
                let plan = crate::ir::Plan::<T>::new().query(f);
                let (mut keep, before) = (keeper(&plan), self.len());
                self.retain(|row| keep(row));
                before - self.len()
            }
        }
    )+};
}
retain_query! {
    impl[] [] Vec<T>;
    impl[] [] VecDeque<T>;
    impl[H: BuildHasher] [+ Eq + Hash] HashSet<T, H>;
}
