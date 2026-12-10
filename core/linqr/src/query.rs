//! The query surface: `Query<S, Out, Dest = ()>`, the `LinqSource` entry point, the frontend
//! traits that accept either kind of closure, the in-memory materializers for slices, and
//! `DriverSource`, the execution contract of a provider handle.
//!
//! # One entry point for both frontends
//!
//! `.query(..)`, `.order_by(..)` and `.select(..)` each take one argument bounded as
//!
//! ```text
//! fn query<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(self, f: F) -> Self
//! ```
//!
//! and the frontend is chosen by the closure's return type `R`:
//!
//! * an unadorned closure returns `bool` (or sort keys / a projection made of proxy fields) and is
//!   captured by concolic probing;
//! * `q!(|p| ..)` expands to a closure returning `Q<..>` and is run exactly once.
//!
//! The argument has to be bounded by `Fn` directly. rustc only gives an untyped `|p|` its
//! parameter type when the expected type carries an `Fn*` bound it can read the signature from;
//! it does not look through a user trait (`A: IntoFilter<T>` with one impl for closures and one
//! for a `q!` value leaves `p` untyped and `p.available` fails with E0282; see
//! `core/linqr/tests/ui/naive_arg_trait_loses_closure_inference.rs`). Putting the polymorphism on the return
//! type keeps the `Fn` bound, so `|p| p.available && p.price >= min` needs no annotation.

use crate::capture::*;
use crate::explicit::{run_explicit, Ex, ExShape, ExSortKeys, Q};
use crate::ir::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::future::{ready, IntoFuture, Ready};
use std::hash::{BuildHasher, Hash};
use std::marker::PhantomData;

impl<T> Val<T> {
    pub fn asc(self) -> SortSpec { SortSpec { expr: self.id, dir: SortDir::Asc } }
    pub fn desc(self) -> SortSpec { SortSpec { expr: self.id, dir: SortDir::Desc } }
}

// A sort key or projection slot of an unadorned closure is any
// `Leaf`: a `Val` column expression, or a native `bool` / enum proxy field. Native fields are
// concrete values on each probe, so these closures are probed over every path like a predicate
// and each slot is reduced by the MDD value reducer (`capture_values`). That is also what makes a
// computed key work: `|p| if p.featured { 0.into() } else { p.price }`.

pub trait SingleSortKey {
    fn key(&self) -> (LeafTerm, SortDir);
}
impl<L: Leaf> SingleSortKey for L {
    fn key(&self) -> (LeafTerm, SortDir) { (self.term(), SortDir::Asc) }
}
impl<L: Leaf> SingleSortKey for (L, SortDir) {
    fn key(&self) -> (LeafTerm, SortDir) { (self.0.term(), self.1) }
}
impl SingleSortKey for SortSpec {
    fn key(&self) -> (LeafTerm, SortDir) { (LeafTerm::Expr(self.expr), self.dir) }
}

pub trait IntoSortKeys {
    const ARITY: usize;
    fn keys(&self) -> Vec<(LeafTerm, SortDir)>;
    /// Hands each key to `sink`, primary first. Tuples override this to avoid allocating.
    fn visit(&self, sink: &mut dyn FnMut(LeafTerm, SortDir)) {
        for (term, dir) in self.keys() {
            sink(term, dir);
        }
    }
}
impl<K: SingleSortKey> IntoSortKeys for K {
    const ARITY: usize = 1;
    fn keys(&self) -> Vec<(LeafTerm, SortDir)> { vec![self.key()] }
    fn visit(&self, sink: &mut dyn FnMut(LeafTerm, SortDir)) {
        let (term, dir) = self.key();
        sink(term, dir);
    }
}
impl<K1: SingleSortKey, K2: SingleSortKey> IntoSortKeys for (K1, K2) {
    const ARITY: usize = 2;
    fn keys(&self) -> Vec<(LeafTerm, SortDir)> { vec![self.0.key(), self.1.key()] }
    fn visit(&self, sink: &mut dyn FnMut(LeafTerm, SortDir)) {
        for (term, dir) in [self.0.key(), self.1.key()] {
            sink(term, dir);
        }
    }
}
impl<K1: SingleSortKey, K2: SingleSortKey, K3: SingleSortKey> IntoSortKeys for (K1, K2, K3) {
    const ARITY: usize = 3;
    fn keys(&self) -> Vec<(LeafTerm, SortDir)> { vec![self.0.key(), self.1.key(), self.2.key()] }
    fn visit(&self, sink: &mut dyn FnMut(LeafTerm, SortDir)) {
        for (term, dir) in [self.0.key(), self.1.key(), self.2.key()] {
            sink(term, dir);
        }
    }
}

/// What an unadorned projection closure returns: one leaf, a tuple of up to six, or a
/// `#[derive(Projection)]` struct's `..Proj { .. }` literal.
pub trait SelectShape {
    type Out: FromRow;
    const ARITY: usize;
    fn terms(&self) -> Vec<LeafTerm>;
    /// Hands each slot to `sink` in order. Tuples override this to avoid allocating.
    fn visit(&self, sink: &mut dyn FnMut(LeafTerm)) {
        for term in self.terms() {
            sink(term);
        }
    }
}
impl<L: Leaf> SelectShape for L
where
    L::Out: ColumnType,
{
    type Out = L::Out;
    const ARITY: usize = 1;
    fn terms(&self) -> Vec<LeafTerm> { vec![self.term()] }
    fn visit(&self, sink: &mut dyn FnMut(LeafTerm)) { sink(self.term()) }
}
macro_rules! tuple_select_shape {
    ($n:expr; $($t:ident . $i:tt),+) => {
        impl<$($t: Leaf),+> SelectShape for ($($t,)+)
        where
            $($t::Out: ColumnType),+
        {
            type Out = ($($t::Out,)+);
            const ARITY: usize = $n;
            fn terms(&self) -> Vec<LeafTerm> { vec![$(self.$i.term()),+] }
            fn visit(&self, sink: &mut dyn FnMut(LeafTerm)) { $(sink(self.$i.term());)+ }
        }
    };
}
tuple_select_shape!(2; A.0, B.1);
tuple_select_shape!(3; A.0, B.1, C.2);
tuple_select_shape!(4; A.0, B.1, C.2, D.3);
tuple_select_shape!(5; A.0, B.1, C.2, D.3, E.4);
tuple_select_shape!(6; A.0, B.1, C.2, D.3, E.4, F.5);

// ============================================================================
// Frontend traits: implemented by closure return types (see module docs)
// ============================================================================

/// What a filter closure may return: `bool` (unadorned closure) or `Q<Ex<bool>>` (`q!`).
#[diagnostic::on_unimplemented(
    message = "a filter closure must return `bool`, or be written with `q!(|p| ..)`; this one returns `{Self}`"
)]
pub trait IntoFilter<T: Queryable>: Sized {
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId;
}
impl<T: Queryable> IntoFilter<T> for bool {
    fn lower<F: Fn(&T::Proxy) -> bool>(arena: &mut PlanArena, f: F) -> ExprId {
        capture_predicate::<T, F>(arena, f)
    }
}
impl<T: Queryable> IntoFilter<T> for Q<Ex<bool>> {
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId {
        run_explicit::<T, _>(arena, f).id
    }
}

/// What an ordering closure may return: proxy-field keys (unadorned closure) or `Q<keys>` (`q!`).
/// Keys inside one tuple are primary-to-secondary, left to right.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a sort key: return a column, `(column, SortDir)`, or a tuple of up to three of those"
)]
pub trait IntoOrder<T: Queryable>: Sized {
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<SortSpec>;
}
impl<T: Queryable, K: IntoSortKeys> IntoOrder<T> for K {
    fn lower<F: Fn(&T::Proxy) -> K>(arena: &mut PlanArena, f: F) -> Vec<SortSpec> {
        // Directions are plain Rust values in the key; they must be the same on every path.
        let dirs = std::cell::RefCell::new(Vec::<SortDir>::with_capacity(K::ARITY));
        let seeded = std::cell::Cell::new(false);
        let exprs = capture_values::<T, K, F, _>(arena, K::ARITY, f, |k, sink| {
            let mut dirs = dirs.borrow_mut();
            let (first, mut i) = (!seeded.get(), 0);
            k.visit(&mut |term, dir| {
                if first {
                    dirs.push(dir);
                } else {
                    assert!(dirs[i] == dir, "a sort direction must not depend on the row");
                }
                i += 1;
                sink(term);
            });
            seeded.set(true);
        });
        let dirs = dirs.into_inner();
        assert!(seeded.get(), "the ordering closure ran at least once");
        exprs.into_iter().zip(dirs).map(|(expr, dir)| SortSpec { expr, dir }).collect()
    }
}
impl<T: Queryable, K: ExSortKeys> IntoOrder<T> for Q<K> {
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<SortSpec> {
        run_explicit::<T, _>(arena, f).specs()
    }
}

/// What a projection closure may return: a `SelectShape` (unadorned closure) or `Q<shape>` (`q!`).
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a projection: return one column expression, a tuple of up to six, or a `#[derive(Projection)]` struct literal (`NameProj {{ .. }}`)"
)]
pub trait IntoSelect<T: Queryable>: Sized {
    type Out: FromRow;
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<ExprId>;
}
impl<T: Queryable, P: SelectShape> IntoSelect<T> for P {
    type Out = P::Out;
    fn lower<F: Fn(&T::Proxy) -> P>(arena: &mut PlanArena, f: F) -> Vec<ExprId> {
        capture_values::<T, P, F, _>(arena, P::ARITY, f, |p, sink| p.visit(sink))
    }
}
impl<T: Queryable, V: ExShape> IntoSelect<T> for Q<V> {
    type Out = V::Out;
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<ExprId> {
        run_explicit::<T, _>(arena, f).ids()
    }
}

// ============================================================================
// Detached plan builder
// ============================================================================

impl<T: Queryable> Plan<T> {
    pub fn query<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(mut self, f: F) -> Self {
        let e = R::lower(&mut self.arena, f);
        self.stages.push(LogicalStage::Filter(e));
        self.refresh_mask();
        self
    }

    /// Stable stream precedence: `.order_by(A).order_by(B)` is a stable sort by `B` of a sequence
    /// ordered by `A`, so `B` is primary and `A` breaks its ties. There is no `.then_by()`.
    pub fn order_by<K: IntoOrder<T>, F: Fn(&T::Proxy) -> K>(mut self, f: F) -> Self {
        let specs = K::lower(&mut self.arena, f);
        self.stages.push(LogicalStage::Sort(specs));
        self.refresh_mask();
        self
    }

    pub fn skip(mut self, n: usize) -> Self {
        self.stages.push(LogicalStage::Skip(n));
        self
    }

    pub fn take(mut self, n: usize) -> Self {
        self.stages.push(LogicalStage::Take(n));
        self
    }

    /// Appends the stages of another detached plan, in order.
    pub fn then(mut self, other: &Plan<T>) -> Self {
        for stage in &other.stages {
            let stage = match stage {
                LogicalStage::Filter(e) => LogicalStage::Filter(self.arena.import_expr(&other.arena, *e)),
                LogicalStage::Sort(keys) => LogicalStage::Sort(
                    keys.iter()
                        .map(|k| SortSpec { expr: self.arena.import_expr(&other.arena, k.expr), dir: k.dir })
                        .collect(),
                ),
                LogicalStage::Skip(n) => LogicalStage::Skip(*n),
                LogicalStage::Take(n) => LogicalStage::Take(*n),
            };
            self.stages.push(stage);
        }
        self.refresh_mask();
        self
    }

    /// Predicate-level disjunction between two detached filter specifications (valid only when both are pure filters).
    pub fn or_plan(mut self, other: &Plan<T>) -> Self {
        assert!(
            self.stages.iter().all(|s| matches!(s, LogicalStage::Filter(_)))
                && other.stages.iter().all(|s| matches!(s, LogicalStage::Filter(_))),
            "or_plan requires pure filter plans without window/sort stages"
        );
        let lhs = self
            .stages
            .drain(..)
            .filter_map(|s| match s {
                LogicalStage::Filter(e) => Some(e),
                _ => None,
            })
            .reduce(|a, b| self.arena.mk_and(a, b))
            .unwrap_or_else(|| self.arena.intern(ExprNode::ConstBool(true)));

        // Collected first, so `self.arena` is borrowed mutably by one closure at a time.
        let rhs_parts: Vec<_> = other
            .stages
            .iter()
            .filter_map(|s| match s {
                LogicalStage::Filter(e) => Some(self.arena.import_expr(&other.arena, *e)),
                _ => None,
            })
            .collect();
        let rhs = rhs_parts
            .into_iter()
            .reduce(|a, b| self.arena.mk_and(a, b))
            .unwrap_or_else(|| self.arena.intern(ExprNode::ConstBool(true)));

        let disj = self.arena.intern(ExprNode::Or(vec![lhs, rhs]));
        self.stages.push(LogicalStage::Filter(disj));
        self.refresh_mask();
        self
    }
}

// ============================================================================
// Sources
// ============================================================================

/// Unified pipeline struct. `plan` is private, so callers cannot mutate it or strip a handle's mandatory scope.
/// `Out` is the element type (the entity, or a projected pair); `Dest` is the container the
/// destination asks for (`Vec`, `Option`, `HashMap`), left as `()` until then.
pub struct Query<S: LinqSource, Out, Dest = ()> {
    pub(crate) source: S,
    pub(crate) plan: Plan<S::Entity>,
    _marker: PhantomData<fn() -> (Out, Dest)>,
}

impl<S: LinqSource, Out, Dest> Query<S, Out, Dest> {
    pub(crate) fn start(source: S, plan: Plan<S::Entity>) -> Self {
        Query { source, plan, _marker: PhantomData }
    }

    pub(crate) fn into_parts(self) -> (S, Plan<S::Entity>) {
        (self.source, self.plan)
    }

    /// Read-only inspection of the user's logical plan.
    pub fn plan(&self) -> &Plan<S::Entity> {
        &self.plan
    }

    pub fn skip(mut self, n: usize) -> Self {
        self.plan = self.plan.skip(n);
        self
    }

    pub fn take(mut self, n: usize) -> Self {
        self.plan = self.plan.take(n);
        self
    }
}

pub trait LinqSource: Sized {
    type Entity: Queryable;

    fn query<Dest, R, F>(self, f: F) -> Query<Self, Self::Entity, Dest>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
    {
        Query::start(self, Plan::new().query(f))
    }

    fn order_by<Dest, K, F>(self, f: F) -> Query<Self, Self::Entity, Dest>
    where
        K: IntoOrder<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> K,
    {
        Query::start(self, Plan::new().order_by(f))
    }

    fn select<P, NextDest, F>(self, f: F) -> Query<Self, P::Out, NextDest>
    where
        P: IntoSelect<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        Query::<Self, Self::Entity, ()>::start(self, Plan::new()).select(f)
    }

    fn take<Dest>(self, n: usize) -> Query<Self, Self::Entity, Dest> {
        Query::start(self, Plan::new().take(n))
    }

    /// Runs a detached plan on this source: `source.apply(&spec)`. The same `Plan<T>` value can be
    /// applied to a slice, a set, or any provider handle.
    fn apply<Dest>(self, plan: &Plan<Self::Entity>) -> Query<Self, Self::Entity, Dest> {
        Query::start(self, plan.clone())
    }

    fn skip<Dest>(self, n: usize) -> Query<Self, Self::Entity, Dest> {
        Query::start(self, Plan::new().skip(n))
    }
}


impl<S: LinqSource, Dest> Query<S, S::Entity, Dest> {
    /// Appends an ordered `Filter` stage. Takes an unadorned closure or `q!(|p| ..)`.
    pub fn query<R, F>(mut self, f: F) -> Self
    where
        R: IntoFilter<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> R,
    {
        self.plan = self.plan.query(f);
        self
    }

    pub fn and<R, F>(self, f: F) -> Self
    where
        R: IntoFilter<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> R,
    {
        self.query(f)
    }

    /// Disjoins `f` only with the user's own trailing `Filter` stage (panics if called after `Take`/`Skip`,
    /// and never touches a scoped handle's sealed `mandatory_scope`).
    pub fn or<R, F>(mut self, f: F) -> Self
    where
        R: IntoFilter<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> R,
    {
        let rhs = R::lower(&mut self.plan.arena, f);
        match self.plan.stages.last_mut() {
            Some(LogicalStage::Filter(prev)) => {
                let disj = self.plan.arena.intern(ExprNode::Or(vec![*prev, rhs]));
                *prev = disj;
            }
            None => {
                self.plan.stages.push(LogicalStage::Filter(rhs));
            }
            Some(_) => panic!(
                "Query::or() cannot follow a Sort/Skip/Take stage barrier; compose disjunctions inside .query(|p| a || b)"
            ),
        }
        self.plan.refresh_mask();
        self
    }

    pub fn unless<R, F>(mut self, f: F) -> Self
    where
        R: IntoFilter<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> R,
    {
        let e = R::lower(&mut self.plan.arena, f);
        let neg = self.plan.arena.mk_negated(e);
        self.plan.stages.push(LogicalStage::Filter(neg));
        self.plan.refresh_mask();
        self
    }

    pub fn when<R, F>(self, cond: bool, f: F) -> Self
    where
        R: IntoFilter<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> R,
    {
        if cond { self.query(f) } else { self }
    }

    pub fn when_some<V, R, F>(self, opt: Option<V>, f: F) -> Self
    where
        V: Clone,
        R: IntoFilter<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy, V) -> R,
    {
        match opt {
            Some(v) => self.query(|p| f(p, v.clone())),
            None => self,
        }
    }

    /// Appends the stages of a detached plan to this query.
    pub fn apply(mut self, plan: &Plan<S::Entity>) -> Self {
        self.plan = self.plan.then(plan);
        self
    }

    /// See `Plan::order_by` for the ordering law.
    pub fn order_by<K, F>(mut self, f: F) -> Self
    where
        K: IntoOrder<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> K,
    {
        self.plan = self.plan.order_by(f);
        self
    }
}

impl<S: LinqSource> Query<S, S::Entity, ()> {
    pub fn select<P, NextDest, F>(mut self, f: F) -> Query<S, P::Out, NextDest>
    where
        P: IntoSelect<S::Entity>,
        F: Fn(&<S::Entity as Queryable>::Proxy) -> P,
    {
        self.plan.projections = P::lower(&mut self.plan.arena, f);
        self.plan.refresh_mask();
        Query::start(self.source, self.plan)
    }
}

// --- Generic pins on `Dest = ()` ---
impl<S: LinqSource, Out> Query<S, Out, ()> {
    pub fn all(self) -> Query<S, Out, Vec<Out>> {
        Query::start(self.source, self.plan)
    }
    pub fn one(self) -> Query<S, Out, Option<Out>> {
        Query::start(self.source, self.plan)
    }
}

// ============================================================================
// Explicit scalar terminals: `.count()` / `.exists()`
// ============================================================================
//
// Destination inference covers containers only. A row count
// and an existence check are different queries (`COUNT(*)`, `EXISTS`), not different containers for
// the same rows, so they are spelled out: `let n: usize = q.await?` and `let b: bool = q.await?`
// do not compile (see `adapters/linqr-sqlite/tests/ui/usize_destination_removed.rs`).
//
// Defined on `Dest = ()` so the method call pins `Dest` and nothing is left to infer:
// `let n = db.query(..).count().await?;` needs no annotation.

/// How a source answers `.count()` / `.exists()`: immediately for slices, as a future for a database.
pub trait Terminals: LinqSource {
    type Count;
    type Exists;
    fn run_count(self, plan: Plan<Self::Entity>) -> Self::Count;
    fn run_exists(self, plan: Plan<Self::Entity>) -> Self::Exists;
}

impl<S: Terminals, Out> Query<S, Out, ()> {
    /// Number of rows the pipeline yields (after its `skip`/`take` windows).
    pub fn count(self) -> S::Count {
        self.source.run_count(self.plan)
    }
    /// Whether the pipeline yields at least one row.
    pub fn exists(self) -> S::Exists {
        self.source.run_exists(self.plan)
    }
}

// ============================================================================
// Driver-backed sources
// ============================================================================

/// A source backed by a driver. This is the whole execution contract a provider handle implements.
///
/// The handle receives the caller's logical plan and lowers it itself
/// (`lower_to_physical(scope, plan, demand)`). A handle that carries a mandatory row scope passes
/// it as `scope` there; the scope never leaves the handle and is applied ahead of stage 0.
pub trait DriverSource: LinqSource {
    /// Rows for `demand` (`TerminalDemand::Rows` or `TerminalDemand::First`), decoded as `Out`.
    fn fetch<Out: FromRow>(&self, plan: &Plan<Self::Entity>, demand: TerminalDemand) -> Result<Vec<Out>, DriverError>;
    fn count(&self, plan: &Plan<Self::Entity>) -> Result<usize, DriverError>;
    fn exists(&self, plan: &Plan<Self::Entity>) -> Result<bool, DriverError>;
}

/// A container a driver-backed query can be awaited into. Implemented for `Vec`, `Option` and
/// `HashMap` only: scalars go through `.count()` / `.exists()`.
#[diagnostic::on_unimplemented(
    message = "a query cannot be awaited into `{Self}`",
    note = "await into `Vec<_>`, `Option<_>` or `HashMap<_, _>`; for a row count or an existence check call `.count()` or `.exists()`"
)]
pub trait Collect<Out>: Sized {
    fn collect<S: DriverSource>(source: &S, plan: &Plan<S::Entity>) -> Result<Self, DriverError>;
}

const ALL: ProjectionShape = ProjectionShape::AllEntityColumns; // replaced by the plan's projection, if any

impl<Out: FromRow> Collect<Out> for Vec<Out> {
    fn collect<S: DriverSource>(source: &S, plan: &Plan<S::Entity>) -> Result<Self, DriverError> {
        source.fetch(plan, TerminalDemand::Rows(ALL))
    }
}
impl<Out: FromRow> Collect<Out> for Option<Out> {
    fn collect<S: DriverSource>(source: &S, plan: &Plan<S::Entity>) -> Result<Self, DriverError> {
        Ok(source.fetch(plan, TerminalDemand::First(ALL))?.into_iter().next())
    }
}
/// Every other container is "all rows, collected".
macro_rules! collect_all {
    ($(impl[$($g:tt)*] $out:ty => $dest:ty;)+) => {$(
        impl<$($g)*> Collect<$out> for $dest {
            fn collect<S: DriverSource>(source: &S, plan: &Plan<S::Entity>) -> Result<Self, DriverError> {
                Ok(source.fetch::<$out>(plan, TerminalDemand::Rows(ALL))?.into_iter().collect())
            }
        }
    )+};
}
collect_all! {
    impl[Out: FromRow] Out => VecDeque<Out>;
    impl[Out: FromRow + Eq + Hash, H: BuildHasher + Default] Out => HashSet<Out, H>;
    impl[Out: FromRow + Ord] Out => BTreeSet<Out>;
    impl[K: ColumnType + Eq + Hash, V: ColumnType, H: BuildHasher + Default] (K, V) => HashMap<K, V, H>;
    impl[K: ColumnType + Ord, V: ColumnType] (K, V) => BTreeMap<K, V>;
}

/// `let rows: Vec<_> = db.query(..).await?`. The future is ready on first poll and is
/// `Send + 'static`, so a query can be awaited inside a spawned task.
impl<S, Out, Dest> IntoFuture for Query<S, Out, Dest>
where
    S: DriverSource,
    Dest: Collect<Out> + Send,
{
    type Output = Result<Dest, DriverError>;
    type IntoFuture = Ready<Result<Dest, DriverError>>;

    fn into_future(self) -> Self::IntoFuture {
        ready(Dest::collect(&self.source, &self.plan))
    }
}

/// Blocking terminals for driver-backed sources: `store.query(..).to_vec()?`.
impl<S: DriverSource, Out: FromRow> Query<S, Out, ()> {
    pub fn to_vec(self) -> Result<Vec<Out>, DriverError> {
        Vec::collect(&self.source, &self.plan)
    }
    pub fn first(self) -> Result<Option<Out>, DriverError> {
        Option::collect(&self.source, &self.plan)
    }
}
