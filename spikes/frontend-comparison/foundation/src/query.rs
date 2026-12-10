//! Unified Pipeline `Query<S, Out, Dest = ()>`, Sealed `ScopedSqliteDb`, and Destination Materializers.
//!
//! # SPIKE CHANGE: one entry point for both frontends
//!
//! `.query(..)`, `.order_by(..)` and `.select(..)` each take ONE argument bounded as
//!
//! ```text
//! fn query<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(self, f: F) -> Self
//! ```
//!
//! and the frontend is chosen by the closure's RETURN type `R`:
//!
//! * an unadorned closure returns `bool` (or sort keys / a projection made of proxy fields) and is
//!   captured by concolic probing;
//! * `q!(|p| ..)` expands to a closure returning `Q<..>` and is run exactly once.
//!
//! The argument has to be bounded by `Fn` directly. rustc only gives an untyped `|p|` its
//! parameter type when the expected type carries an `Fn*` bound it can read the signature from;
//! it does not look through a user trait (`A: IntoFilter<T>` with one impl for closures and one
//! for a `q!` value leaves `p` untyped and `p.available` fails with E0282 — recorded in
//! `tests/ui/naive_arg_trait_loses_closure_inference.rs`). Putting the polymorphism on the return
//! type keeps the `Fn` bound, so `|p| p.available && p.price >= min` needs no annotation.

use crate::capture::*;
use crate::explicit::{run_explicit, Ex, ExShape, ExSortKeys, Q};
use crate::fixture::Product;
use crate::ir::*;
use crate::sqlite::*;
use std::collections::HashMap;
use std::future::{Future, IntoFuture};
use std::hash::Hash;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

impl<T> Val<T> {
    pub fn asc(self) -> SortSpec { SortSpec { expr: self.id, dir: SortDir::Asc } }
    pub fn desc(self) -> SortSpec { SortSpec { expr: self.id, dir: SortDir::Desc } }
}

// SPIKE CHANGE (closure parity): a sort key or projection slot of an unadorned closure is any
// `Leaf`: a `Val` column expression, or a NATIVE `bool` / enum proxy field. Native fields are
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
}
impl<K: SingleSortKey> IntoSortKeys for K {
    const ARITY: usize = 1;
    fn keys(&self) -> Vec<(LeafTerm, SortDir)> { vec![self.key()] }
}
impl<K1: SingleSortKey, K2: SingleSortKey> IntoSortKeys for (K1, K2) {
    const ARITY: usize = 2;
    fn keys(&self) -> Vec<(LeafTerm, SortDir)> { vec![self.0.key(), self.1.key()] }
}
impl<K1: SingleSortKey, K2: SingleSortKey, K3: SingleSortKey> IntoSortKeys for (K1, K2, K3) {
    const ARITY: usize = 3;
    fn keys(&self) -> Vec<(LeafTerm, SortDir)> { vec![self.0.key(), self.1.key(), self.2.key()] }
}

/// What an unadorned projection closure returns: one leaf, a tuple of up to six, or a
/// `#[derive(Projection)]` struct's `..Proj { .. }` literal.
pub trait SelectShape {
    type Out: FromRow;
    const ARITY: usize;
    fn terms(&self) -> Vec<LeafTerm>;
}
impl<L: Leaf> SelectShape for L
where
    L::Out: ColumnType,
{
    type Out = L::Out;
    const ARITY: usize = 1;
    fn terms(&self) -> Vec<LeafTerm> { vec![self.term()] }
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
        }
    };
}
tuple_select_shape!(2; A.0, B.1);
tuple_select_shape!(3; A.0, B.1, C.2);
tuple_select_shape!(4; A.0, B.1, C.2, D.3);
tuple_select_shape!(5; A.0, B.1, C.2, D.3, E.4);
tuple_select_shape!(6; A.0, B.1, C.2, D.3, E.4, F.5);

// ============================================================================
// FRONTEND TRAITS: implemented by closure RETURN types (see module docs)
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
        let dirs = std::cell::RefCell::new(None::<Vec<SortDir>>);
        let exprs = capture_values::<T, K, F, _>(arena, K::ARITY, f, |k| {
            let (terms, d): (Vec<LeafTerm>, Vec<SortDir>) = k.keys().into_iter().unzip();
            let mut seen = dirs.borrow_mut();
            match &*seen {
                None => *seen = Some(d),
                Some(prev) => assert!(*prev == d, "a sort direction must not depend on the row"),
            }
            terms
        });
        let dirs = dirs.into_inner().expect("the ordering closure ran at least once");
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
        capture_values::<T, P, F, _>(arena, P::ARITY, f, |p| p.terms())
    }
}
impl<T: Queryable, V: ExShape> IntoSelect<T> for Q<V> {
    type Out = V::Out;
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<ExprId> {
        run_explicit::<T, _>(arena, f).ids()
    }
}

// ============================================================================
// DETACHED PLAN BUILDER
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

    /// Predicate-level disjunction between two detached filter specifications (only valid when pure filters!).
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

        // SPIKE PATCH 4: collect first; two closures both borrowed `self.arena` mutably.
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
// SOURCES
// ============================================================================

/// Unified pipeline struct — `plan` is PRIVATE so callers can never mutate or strip `ScopedSqliteDb`!
/// `Out` is the element type (the entity, or a projected pair); `Dest` is the container the
/// destination asks for (`Vec`, `Option`, `HashMap`), left as `()` until then.
pub struct Query<S: LinqSource, Out, Dest = ()> {
    pub(crate) source: S,
    pub(crate) plan: Plan<S::Entity>,
    _marker: PhantomData<fn() -> (Out, Dest)>,
}

impl<S: LinqSource, Out, Dest> Query<S, Out, Dest> {
    fn start(source: S, plan: Plan<S::Entity>) -> Self {
        Query { source, plan, _marker: PhantomData }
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

    fn skip<Dest>(self, n: usize) -> Query<Self, Self::Entity, Dest> {
        Query::start(self, Plan::new().skip(n))
    }
}

impl<T: Queryable> LinqSource for &[T] {
    type Entity = T;
}
impl<T: Queryable> LinqSource for &Vec<T> {
    type Entity = T;
}

pub struct AsyncSqliteDb<T: Queryable = Product> {
    store: Arc<SqliteStore<T>>,
}
impl<T: Queryable> Clone for AsyncSqliteDb<T> {
    fn clone(&self) -> Self {
        Self { store: self.store.clone() }
    }
}

impl<T: Queryable> AsyncSqliteDb<T> {
    pub fn new(store: Arc<SqliteStore<T>>) -> Self {
        Self { store }
    }

    /// Creates a row-authorized capability handle whose mandatory scope is sealed separately from user queries!
    pub fn scoped<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(&self, f: F) -> ScopedSqliteDb<T> {
        ScopedSqliteDb {
            store: self.store.clone(),
            mandatory_scope: Plan::new().query(f),
        }
    }
}

// SPIKE PATCH 5: by-value impl removed so `db.query(..)` borrows the handle instead of consuming it.
impl<T: Queryable> LinqSource for &AsyncSqliteDb<T> {
    type Entity = T;
}

/// Sealed row-level capability handle — `mandatory_scope` is private and enforced ONLY at physical lowering!
pub struct ScopedSqliteDb<T: Queryable = Product> {
    store: Arc<SqliteStore<T>>,
    mandatory_scope: Plan<T>,
}
impl<T: Queryable> Clone for ScopedSqliteDb<T> {
    fn clone(&self) -> Self {
        Self { store: self.store.clone(), mandatory_scope: self.mandatory_scope.clone() }
    }
}

// SPIKE PATCH 5: by-value impl removed (see AsyncSqliteDb).
impl<T: Queryable> LinqSource for &ScopedSqliteDb<T> {
    type Entity = T;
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

    /// Disjoins `f` ONLY with the user's own trailing `Filter` stage (panics if called after `Take`/`Skip`,
    /// and NEVER touches `ScopedSqliteDb`'s sealed `mandatory_scope`!).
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
// EXPLICIT SCALAR TERMINALS: `.count()` / `.exists()`
// ============================================================================
//
// SPIKE CHANGE (locked decision 3): destination inference is kept for containers only. A row count
// and an existence check are different QUERIES (`COUNT(*)`, `EXISTS`), not different containers for
// the same rows, so they are spelled out. The archive's `let n: usize = q.await?` and
// `let b: bool = q.await?` are gone (see `tests/ui/usize_destination_removed.rs`).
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
// SYNC IN-MEMORY MATERIALIZERS (RFC 2451 `From` + Direct `IntoIterator`)
// ============================================================================

pub trait SyncSliceSource: LinqSource {
    fn slice(&self) -> &[Self::Entity];
}
impl<T: Queryable> SyncSliceSource for &[T] {
    fn slice(&self) -> &[T] { self }
}
impl<T: Queryable> SyncSliceSource for &Vec<T> {
    fn slice(&self) -> &[T] { self.as_slice() }
}

fn mem_rows<S: SyncSliceSource>(source: &S, plan: &Plan<S::Entity>) -> Vec<S::Entity> {
    eval_unfused_rows(None, plan, source.slice()).expect("in-memory query succeeded")
}

impl<T: Queryable> Terminals for &[T] {
    type Count = usize;
    type Exists = bool;
    fn run_count(self, plan: Plan<T>) -> usize { mem_rows(&self, &plan).len() }
    fn run_exists(self, plan: Plan<T>) -> bool { !mem_rows(&self, &plan).is_empty() }
}
impl<T: Queryable> Terminals for &Vec<T> {
    type Count = usize;
    type Exists = bool;
    fn run_count(self, plan: Plan<T>) -> usize { mem_rows(&self, &plan).len() }
    fn run_exists(self, plan: Plan<T>) -> bool { !mem_rows(&self, &plan).is_empty() }
}

/// Evaluates the plan's projection for one row (the row's own columns when there is none).
pub(crate) fn project_row<T: Queryable, Out: FromRow>(plan: &Plan<T>, row: &T) -> Out {
    if plan.projections.is_empty() {
        if let Some(same) = Out::from_entity(row) {
            return same;
        }
        return Out::from_row(&mut row.leaf_scalars().into_iter());
    }
    let mut vals = plan
        .projections
        .iter()
        .map(|&e| eval_expr(&plan.arena.nodes, &plan.arena.params, e, row).expect("projection evaluated"));
    Out::from_row(&mut vals)
}

fn mem_out<S: SyncSliceSource, Out: FromRow>(source: &S, plan: &Plan<S::Entity>) -> Vec<Out> {
    mem_rows(source, plan).iter().map(|r| project_row(plan, r)).collect()
}

impl<S: SyncSliceSource, Out: FromRow> From<Query<S, Out, Vec<Out>>> for Vec<Out> {
    fn from(q: Query<S, Out, Vec<Out>>) -> Vec<Out> {
        mem_out(&q.source, &q.plan)
    }
}

impl<S: SyncSliceSource, Out: FromRow> From<Query<S, Out, Option<Out>>> for Option<Out> {
    fn from(q: Query<S, Out, Option<Out>>) -> Option<Out> {
        mem_out(&q.source, &q.plan).into_iter().next()
    }
}

impl<S: SyncSliceSource, K: ColumnType + Eq + Hash, V: ColumnType> From<Query<S, (K, V), HashMap<K, V>>>
    for HashMap<K, V>
{
    fn from(q: Query<S, (K, V), HashMap<K, V>>) -> HashMap<K, V> {
        mem_out::<S, (K, V)>(&q.source, &q.plan).into_iter().collect()
    }
}

// Direct `for` loop via `IntoIterator` on `Dest = ()` — ZERO `.into()` and ZERO `E0282`!
impl<S: SyncSliceSource, Out: FromRow> IntoIterator for Query<S, Out, ()> {
    type Item = Out;
    type IntoIter = std::vec::IntoIter<Out>;
    fn into_iter(self) -> Self::IntoIter {
        mem_out(&self.source, &self.plan).into_iter()
    }
}

// ============================================================================
// ASYNC LIVE SQLITE MATERIALIZERS (`IntoFuture` — `Send + 'static` COMPATIBLE!)
// ============================================================================

pub trait SqliteSourceHandle: LinqSource {
    fn store(&self) -> &SqliteStore<Self::Entity>;
    fn mandatory_scope(&self) -> Option<&Plan<Self::Entity>>;
}

impl<T: Queryable> SqliteSourceHandle for &AsyncSqliteDb<T> {
    fn store(&self) -> &SqliteStore<T> { &self.store }
    fn mandatory_scope(&self) -> Option<&Plan<T>> { None }
}
impl<T: Queryable> SqliteSourceHandle for &ScopedSqliteDb<T> {
    fn store(&self) -> &SqliteStore<T> { &self.store }
    fn mandatory_scope(&self) -> Option<&Plan<T>> { Some(&self.mandatory_scope) }
}

pub struct ReadySendFuture<T>(Option<T>);
impl<T> Unpin for ReadySendFuture<T> {}
impl<T> Future for ReadySendFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<T> {
        Poll::Ready(self.0.take().expect("future polled after completion"))
    }
}

fn sqlite_scalar<S: SqliteSourceHandle>(
    source: &S,
    plan: &Plan<S::Entity>,
    demand: TerminalDemand,
) -> Result<u64, DriverError> {
    let (tpl, params) = lower_to_physical(source.mandatory_scope(), plan, demand);
    let (art, _) = compile_cached_sqlite(&tpl)?;
    source.store().exec_artifact_scalar_u64(&art, &params)
}

impl<T: Queryable> Terminals for &AsyncSqliteDb<T> {
    type Count = ReadySendFuture<Result<usize, DriverError>>;
    type Exists = ReadySendFuture<Result<bool, DriverError>>;
    fn run_count(self, plan: Plan<T>) -> Self::Count {
        ReadySendFuture(Some(sqlite_scalar(&self, &plan, TerminalDemand::Count).map(|n| n as usize)))
    }
    fn run_exists(self, plan: Plan<T>) -> Self::Exists {
        ReadySendFuture(Some(sqlite_scalar(&self, &plan, TerminalDemand::Exists).map(|n| n != 0)))
    }
}
impl<T: Queryable> Terminals for &ScopedSqliteDb<T> {
    type Count = ReadySendFuture<Result<usize, DriverError>>;
    type Exists = ReadySendFuture<Result<bool, DriverError>>;
    fn run_count(self, plan: Plan<T>) -> Self::Count {
        ReadySendFuture(Some(sqlite_scalar(&self, &plan, TerminalDemand::Count).map(|n| n as usize)))
    }
    fn run_exists(self, plan: Plan<T>) -> Self::Exists {
        ReadySendFuture(Some(sqlite_scalar(&self, &plan, TerminalDemand::Exists).map(|n| n != 0)))
    }
}

/// A container a SQLite query can be awaited into. Implemented for `Vec`, `Option` and `HashMap`
/// only: scalars go through `.count()` / `.exists()`.
#[diagnostic::on_unimplemented(
    message = "a query cannot be awaited into `{Self}`",
    note = "await into `Vec<_>`, `Option<_>` or `HashMap<_, _>`; for a row count or an existence check call `.count()` or `.exists()`"
)]
pub trait SqliteDest<T: Queryable, Out>: Sized {
    fn run<S: SqliteSourceHandle<Entity = T>>(source: &S, plan: &Plan<T>) -> Result<Self, DriverError>;
}

fn sqlite_out<T, S, Out>(source: &S, plan: &Plan<T>, first: bool) -> Result<Vec<Out>, DriverError>
where
    T: Queryable,
    S: SqliteSourceHandle<Entity = T>,
    Out: FromRow,
{
    let shape = ProjectionShape::AllEntityColumns; // replaced by the plan's projection, if any
    let demand = if first { TerminalDemand::First(shape) } else { TerminalDemand::Rows(shape) };
    let (tpl, params) = lower_to_physical(source.mandatory_scope(), plan, demand);
    let (art, _) = compile_cached_sqlite(&tpl)?;
    source.store().exec_artifact_out(&art, &params)
}

impl<T: Queryable, Out: FromRow> SqliteDest<T, Out> for Vec<Out> {
    fn run<S: SqliteSourceHandle<Entity = T>>(source: &S, plan: &Plan<T>) -> Result<Self, DriverError> {
        sqlite_out(source, plan, false)
    }
}

impl<T: Queryable, Out: FromRow> SqliteDest<T, Out> for Option<Out> {
    fn run<S: SqliteSourceHandle<Entity = T>>(source: &S, plan: &Plan<T>) -> Result<Self, DriverError> {
        Ok(sqlite_out(source, plan, true)?.into_iter().next())
    }
}

impl<T: Queryable, K: ColumnType + Eq + Hash, V: ColumnType> SqliteDest<T, (K, V)> for HashMap<K, V> {
    fn run<S: SqliteSourceHandle<Entity = T>>(source: &S, plan: &Plan<T>) -> Result<Self, DriverError> {
        Ok(sqlite_out::<T, S, (K, V)>(source, plan, false)?.into_iter().collect())
    }
}

impl<S, Out, Dest> IntoFuture for Query<S, Out, Dest>
where
    S: SqliteSourceHandle,
    Dest: SqliteDest<S::Entity, Out> + Send,
{
    type Output = Result<Dest, DriverError>;
    type IntoFuture = ReadySendFuture<Result<Dest, DriverError>>;

    fn into_future(self) -> Self::IntoFuture {
        ReadySendFuture(Some(Dest::run(&self.source, &self.plan)))
    }
}
