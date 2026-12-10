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

use crate::entity::{ColumnType, FromRow, Queryable};
use crate::ir::{eval_expr, eval_unfused_items, LogicalStage, OrderState, Plan, Scalar};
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
}

fn decode<T: Queryable, Out: FromRow>(row: &T) -> Out {
    Out::from_entity(row).unwrap_or_else(|| Out::from_row(&mut row.leaf_scalars().into_iter()))
}

impl<T: Queryable> MemItem<T> for &T {
    fn into_out<Out: FromRow>(self) -> Out {
        decode(self)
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
}

macro_rules! borrowed_source {
    ($(impl[$($g:tt)*] $src:ty, $order:ident, |$s:ident| $items:expr;)+) => {$(
        impl<'a, T: Queryable, $($g)*> LinqSource for &'a $src {
            type Entity = T;
        }
        impl<'a, T: Queryable, $($g)*> MemSource for &'a $src {
            type Item = &'a T;
            const ORDER: OrderState = OrderState::$order;
            fn into_items(self) -> Vec<&'a T> {
                let $s = self;
                $items
            }
        }
    )+};
}
borrowed_source! {
    impl[] [T], TotalOrder, |s| s.iter().collect();
    impl[] Vec<T>, TotalOrder, |s| s.iter().collect();
    impl[const N: usize] [T; N], TotalOrder, |s| s.iter().collect();
    impl[] VecDeque<T>, TotalOrder, |s| s.iter().collect();
    impl[] BTreeSet<T>, TotalOrder, |s| s.iter().collect();
    impl[H] HashSet<T, H>, UnorderedBag, |s| s.iter().collect();
    impl[K] BTreeMap<K, T>, TotalOrder, |s| s.values().collect();
    impl[K, H] HashMap<K, T, H>, UnorderedBag, |s| s.values().collect();
}

/// An owned collection used as a source: surviving rows are moved into the result.
pub struct Owned<C>(C);

/// `vec.into_source()`. A named method, because `vec.query(..)` already means "query by
/// reference" and must keep leaving the collection usable.
pub trait IntoSource: Sized {
    fn into_source(self) -> Owned<Self>;
}

macro_rules! owned_source {
    ($($src:ident),+) => {$(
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
            fn into_items(self) -> Vec<T> {
                self.0.into()
            }
        }
    )+};
}
owned_source!(Vec, VecDeque);

pub(crate) fn run<S: MemSource>(source: S, plan: &Plan<S::Entity>) -> Vec<S::Item> {
    eval_unfused_items(None, plan, source.into_items()).expect("in-memory query succeeded")
}

impl<S: MemSource> Terminals for S {
    type Count = usize;
    type Exists = bool;
    fn run_count(self, plan: Plan<S::Entity>) -> usize {
        run(self, &plan).len()
    }
    fn run_exists(self, plan: Plan<S::Entity>) -> bool {
        !run(self, &plan).is_empty()
    }
}

/// The rows of an in-memory query. Filtering, sorting and windowing are done when the iterator is
/// created; each item is projected (or moved, or cloned) when it is asked for.
pub struct MemIter<S: MemSource, Out> {
    items: std::vec::IntoIter<S::Item>,
    plan: Plan<S::Entity>,
    _out: PhantomData<fn() -> Out>,
}

impl<S: MemSource, Out: FromRow> Iterator for MemIter<S, Out> {
    type Item = Out;
    fn next(&mut self) -> Option<Out> {
        let item = self.items.next()?;
        if self.plan.projections().is_empty() {
            return Some(item.into_out());
        }
        let (arena, row) = (self.plan.arena(), item.borrow());
        let mut vals = self
            .plan
            .projections()
            .iter()
            .map(|&e| eval_expr(&arena.nodes, &arena.params, e, row).expect("projection evaluated"));
        Some(Out::from_row(&mut vals))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.items.size_hint()
    }
}

impl<S: MemSource, Out: FromRow> ExactSizeIterator for MemIter<S, Out> {}

fn rows<S: MemSource, Out: FromRow, Dest>(q: Query<S, Out, Dest>) -> MemIter<S, Out> {
    let (source, plan) = q.into_parts();
    MemIter { items: run(source, &plan).into_iter(), plan, _out: PhantomData }
}

/// `for row in query { .. }` and `query.into_iter().map(..).sum()`.
impl<S: MemSource, Out: FromRow> IntoIterator for Query<S, Out, ()> {
    type Item = Out;
    type IntoIter = MemIter<S, Out>;
    fn into_iter(self) -> MemIter<S, Out> {
        rows(self)
    }
}

// Owned destinations: the element type is the query's own `Out`.
macro_rules! owned_dest {
    ($(impl[$($g:tt)*] $out:ty => $dest:ty;)+) => {$(
        impl<S: MemSource, $($g)*> From<Query<S, $out, $dest>> for $dest {
            fn from(q: Query<S, $out, $dest>) -> Self {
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
    impl[K: ColumnType + Eq + Hash, V: ColumnType, H: BuildHasher + Default] (K, V) => HashMap<K, V, H>;
    impl[K: ColumnType + Ord, V: ColumnType] (K, V) => BTreeMap<K, V>;
}
impl<S: MemSource, Out: FromRow> From<Query<S, Out, Option<Out>>> for Option<Out> {
    fn from(q: Query<S, Out, Option<Out>>) -> Self {
        rows(q).next()
    }
}

// Borrowed destinations: references into the source, for a query without a projection.
macro_rules! borrowed_dest {
    ($(impl[$($b:tt)*] $dest:ty;)+) => {$(
        impl<'a, T: Queryable + $($b)*, S: MemSource<Entity = T, Item = &'a T>> From<Query<S, T, $dest>> for $dest {
            fn from(q: Query<S, T, $dest>) -> Self {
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
impl<'a, T: Queryable, S: MemSource<Entity = T, Item = &'a T>> From<Query<S, T, Option<&'a T>>> for Option<&'a T> {
    fn from(q: Query<S, T, Option<&'a T>>) -> Self {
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

fn keeper<T: Queryable, R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(f: F) -> impl Fn(&T) -> bool {
    let plan = Plan::<T>::new().query(f);
    move |row: &T| {
        plan.stages().iter().all(|stage| match stage {
            LogicalStage::Filter(e) => {
                let arena = plan.arena();
                eval_expr(&arena.nodes, &arena.params, *e, row).expect("predicate evaluated") == Scalar::Bool(true)
            }
            _ => true,
        })
    }
}

macro_rules! retain_query {
    ($(impl[$($g:tt)*] [$($bound:tt)*] $coll:ty;)+) => {$(
        impl<T: Queryable $($bound)*, $($g)*> RetainQuery<T> for $coll {
            fn retain_query<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(&mut self, f: F) -> usize {
                let (keep, before) = (keeper(f), self.len());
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
