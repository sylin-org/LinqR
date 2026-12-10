//! Unified Pipeline `Query<S, Out, Dest = ()>`, Sealed `ScopedSqliteDb`, and Destination Materializers.

use crate::capture::*;
use crate::ir::*;
use crate::sqlite::*;
use std::collections::HashMap;
use std::future::{Future, IntoFuture};
use std::hash::Hash;
use std::marker::PhantomData;
use std::panic::Location;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

impl<T> Val<T> {
    pub fn asc(self) -> SortSpec { SortSpec { expr: self.id, dir: SortDir::Asc } }
    pub fn desc(self) -> SortSpec { SortSpec { expr: self.id, dir: SortDir::Desc } }
}

pub trait SingleSortKey {
    fn into_spec(self) -> SortSpec;
}
impl<T> SingleSortKey for Val<T> {
    fn into_spec(self) -> SortSpec { SortSpec { expr: self.id, dir: SortDir::Asc } }
}
impl<T> SingleSortKey for (Val<T>, SortDir) {
    fn into_spec(self) -> SortSpec { SortSpec { expr: self.0.id, dir: self.1 } }
}
impl SingleSortKey for SortSpec {
    fn into_spec(self) -> SortSpec { self }
}

pub trait IntoSortKeys {
    fn collect_sorts(self) -> Vec<SortSpec>;
}
impl<T> IntoSortKeys for Val<T> {
    fn collect_sorts(self) -> Vec<SortSpec> { vec![self.into_spec()] }
}
impl<T> IntoSortKeys for (Val<T>, SortDir) {
    fn collect_sorts(self) -> Vec<SortSpec> { vec![self.into_spec()] }
}
impl IntoSortKeys for SortSpec {
    fn collect_sorts(self) -> Vec<SortSpec> { vec![self] }
}
impl<K1: SingleSortKey, K2: SingleSortKey> IntoSortKeys for (K1, K2) {
    fn collect_sorts(self) -> Vec<SortSpec> { vec![self.0.into_spec(), self.1.into_spec()] }
}
impl<K1: SingleSortKey, K2: SingleSortKey, K3: SingleSortKey> IntoSortKeys for (K1, K2, K3) {
    fn collect_sorts(self) -> Vec<SortSpec> {
        vec![self.0.into_spec(), self.1.into_spec(), self.2.into_spec()]
    }
}

impl Product {
    pub fn plan() -> Plan {
        Plan::default()
    }
}

impl Plan {
    pub fn query<F: Fn(&ProductProxy) -> bool>(mut self, f: F) -> Self {
        let e = capture_predicate(&mut self.arena, f);
        self.stages.push(LogicalStage::Filter(e));
        self.refresh_mask();
        self
    }

    pub fn order_by<K: IntoSortKeys, F: Fn(&ProductProxy) -> K>(mut self, f: F) -> Self {
        let specs = capture_sort_specs(&mut self.arena, f, |k| k.collect_sorts());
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
    pub fn or_plan(mut self, other: &Plan) -> Self {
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

/// Unified pipeline struct — `plan` is PRIVATE so callers can never mutate or strip `ScopedSqliteDb`!
pub struct Query<S, Out, Dest = ()> {
    pub(crate) source: S,
    pub(crate) plan: Plan,
    pub(crate) call_site: &'static Location<'static>,
    _marker: PhantomData<fn() -> (Out, Dest)>,
}

impl<S, Out, Dest> Query<S, Out, Dest> {
    /// Read-only inspection of the user's logical plan.
    pub fn plan(&self) -> &Plan {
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
    #[track_caller]
    fn query<Dest, F: Fn(&ProductProxy) -> bool>(self, f: F) -> Query<Self, Product, Dest> {
        let loc = Location::caller();
        let plan = Plan::default().query(f);
        Query { source: self, plan, call_site: loc, _marker: PhantomData }
    }

    /// SPIKE ADDITION: explicit-frontend entry. Takes a predicate built by `q!` (no probing).
    #[track_caller]
    fn filter<Dest, P: crate::explicit::Predicate>(self, p: P) -> Query<Self, Product, Dest> {
        let loc = Location::caller();
        let plan = Plan::default().filter(p);
        Query { source: self, plan, call_site: loc, _marker: PhantomData }
    }

    #[track_caller]
    fn order_by<Dest, K: IntoSortKeys, F: Fn(&ProductProxy) -> K>(self, f: F) -> Query<Self, Product, Dest> {
        let loc = Location::caller();
        let plan = Plan::default().order_by(f);
        Query { source: self, plan, call_site: loc, _marker: PhantomData }
    }

    #[track_caller]
    fn take<Dest>(self, n: usize) -> Query<Self, Product, Dest> {
        let loc = Location::caller();
        let plan = Plan::default().take(n);
        Query { source: self, plan, call_site: loc, _marker: PhantomData }
    }

    #[track_caller]
    fn skip<Dest>(self, n: usize) -> Query<Self, Product, Dest> {
        let loc = Location::caller();
        let plan = Plan::default().skip(n);
        Query { source: self, plan, call_site: loc, _marker: PhantomData }
    }
}

impl LinqSource for &[Product] {}
impl LinqSource for &Vec<Product> {}

#[derive(Clone)]
pub struct AsyncSqliteDb {
    store: Arc<SqliteStore>,
}

impl AsyncSqliteDb {
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self { store }
    }

    /// Creates a row-authorized capability handle whose mandatory scope is sealed separately from user queries!
    pub fn scoped<F: Fn(&ProductProxy) -> bool>(&self, f: F) -> ScopedSqliteDb {
        ScopedSqliteDb {
            store: self.store.clone(),
            mandatory_scope: Plan::default().query(f),
        }
    }
}

// SPIKE PATCH 5: by-value impl removed so `db.query(..)` borrows the handle instead of consuming it.
impl LinqSource for &AsyncSqliteDb {}

/// Sealed row-level capability handle — `mandatory_scope` is private and enforced ONLY at physical lowering!
#[derive(Clone)]
pub struct ScopedSqliteDb {
    store: Arc<SqliteStore>,
    mandatory_scope: Plan,
}

// SPIKE PATCH 5: by-value impl removed (see AsyncSqliteDb).
impl LinqSource for &ScopedSqliteDb {}

impl<S, Dest> Query<S, Product, Dest> {
    /// Appends an ordered `Filter` stage (`.query()` / `.and()` / `.where_()`).
    pub fn query<F: Fn(&ProductProxy) -> bool>(mut self, f: F) -> Self {
        self.plan = self.plan.query(f);
        self
    }

    pub fn and<F: Fn(&ProductProxy) -> bool>(self, f: F) -> Self {
        self.query(f)
    }

    /// SPIKE ADDITION: append a filter stage from an explicit (`q!`) predicate.
    pub fn filter<P: crate::explicit::Predicate>(mut self, p: P) -> Self {
        self.plan = self.plan.filter(p);
        self
    }

    /// Disjoins `f` ONLY with the user's own trailing `Filter` stage (panics if called after `Take`/`Skip`,
    /// and NEVER touches `ScopedSqliteDb`'s sealed `mandatory_scope`!).
    pub fn or<F: Fn(&ProductProxy) -> bool>(mut self, f: F) -> Self {
        let rhs = capture_predicate(&mut self.plan.arena, f);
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

    pub fn unless<F: Fn(&ProductProxy) -> bool>(mut self, f: F) -> Self {
        let e = capture_predicate(&mut self.plan.arena, f);
        let neg = self.plan.arena.mk_negated(e);
        self.plan.stages.push(LogicalStage::Filter(neg));
        self.plan.refresh_mask();
        self
    }

    pub fn when<F: Fn(&ProductProxy) -> bool>(self, cond: bool, f: F) -> Self {
        if cond { self.query(f) } else { self }
    }

    pub fn when_some<V: Clone, F: Fn(&ProductProxy, V) -> bool>(self, opt: Option<V>, f: F) -> Self {
        match opt {
            Some(v) => self.query(|p| f(p, v.clone())),
            None => self,
        }
    }

    pub fn order_by<K: IntoSortKeys, F: Fn(&ProductProxy) -> K>(mut self, f: F) -> Self {
        self.plan = self.plan.order_by(f);
        self
    }
}

// --- Projections & Generic Pins on `Dest = ()` ---
pub trait FromScalar: Sized {
    fn from_scalar(s: &Scalar) -> Self;
}
impl FromScalar for u64 {
    fn from_scalar(s: &Scalar) -> Self {
        match s {
            Scalar::U64(v) => *v,
            Scalar::I64(v) => *v as u64,
            _ => panic!("expected u64 scalar"),
        }
    }
}
impl FromScalar for i64 {
    fn from_scalar(s: &Scalar) -> Self {
        match s {
            Scalar::I64(v) => *v,
            _ => panic!("expected i64 scalar"),
        }
    }
}
impl FromScalar for String {
    fn from_scalar(s: &Scalar) -> Self {
        match s {
            Scalar::Str(v) => v.clone(),
            _ => panic!("expected String scalar"),
        }
    }
}

pub trait SelectPair {
    type A: FromScalar + rusqlite::types::FromSql + Send + 'static;
    type B: FromScalar + rusqlite::types::FromSql + Send + 'static;
    fn expr_ids(&self) -> Vec<ExprId>;
}

impl<A, B> SelectPair for (Val<A>, Val<B>)
where
    A: FromScalar + rusqlite::types::FromSql + Send + 'static,
    B: FromScalar + rusqlite::types::FromSql + Send + 'static,
{
    type A = A;
    type B = B;
    fn expr_ids(&self) -> Vec<ExprId> {
        vec![self.0.id, self.1.id]
    }
}

impl<S> Query<S, Product, ()> {
    #[track_caller]
    pub fn select<P: SelectPair, NextDest, F: Fn(&ProductProxy) -> P>(
        mut self,
        f: F,
    ) -> Query<S, (P::A, P::B), NextDest> {
        let loc = Location::caller();
        let proj = capture_projections(&mut self.plan.arena, 2, f, |p| p.expr_ids());
        self.plan.projections = proj;
        self.plan.refresh_mask();
        Query { source: self.source, plan: self.plan, call_site: loc, _marker: PhantomData }
    }
}

impl<S, Out> Query<S, Out, ()> {
    pub fn all(self) -> Query<S, Out, Vec<Out>> {
        Query { source: self.source, plan: self.plan, call_site: self.call_site, _marker: PhantomData }
    }
    pub fn one(self) -> Query<S, Out, Option<Out>> {
        Query { source: self.source, plan: self.plan, call_site: self.call_site, _marker: PhantomData }
    }
}

// ============================================================================
// SYNC IN-MEMORY MATERIALIZERS (RFC 2451 `From` + Direct `IntoIterator`)
// ============================================================================

pub trait SyncSliceSource {
    fn slice(&self) -> &[Product];
}
impl SyncSliceSource for &[Product] {
    fn slice(&self) -> &[Product] { self }
}
impl SyncSliceSource for &Vec<Product> {
    fn slice(&self) -> &[Product] { self.as_slice() }
}

impl<S: SyncSliceSource> From<Query<S, Product, Vec<Product>>> for Vec<Product> {
    fn from(q: Query<S, Product, Vec<Product>>) -> Vec<Product> {
        eval_unfused_rows(None, &q.plan, q.source.slice()).expect("in-memory query succeeded")
    }
}

impl<S: SyncSliceSource> From<Query<S, Product, Option<Product>>> for Option<Product> {
    fn from(q: Query<S, Product, Option<Product>>) -> Option<Product> {
        eval_unfused_rows(None, &q.plan, q.source.slice())
            .expect("in-memory query succeeded")
            .into_iter()
            .next()
    }
}

impl<S: SyncSliceSource> From<Query<S, Product, usize>> for usize {
    fn from(q: Query<S, Product, usize>) -> usize {
        eval_unfused_rows(None, &q.plan, q.source.slice())
            .expect("in-memory query succeeded")
            .len()
    }
}

impl<S: SyncSliceSource> From<Query<S, Product, bool>> for bool {
    fn from(q: Query<S, Product, bool>) -> bool {
        !eval_unfused_rows(None, &q.plan, q.source.slice())
            .expect("in-memory query succeeded")
            .is_empty()
    }
}

impl<S: SyncSliceSource, A: FromScalar, B: FromScalar> From<Query<S, (A, B), Vec<(A, B)>>>
    for Vec<(A, B)>
{
    fn from(q: Query<S, (A, B), Vec<(A, B)>>) -> Vec<(A, B)> {
        let rows = eval_unfused_rows(None, &q.plan, q.source.slice()).expect("in-memory query succeeded");
        rows.into_iter()
            .map(|r| {
                let va = eval_expr(&q.plan.arena.nodes, &q.plan.arena.params, q.plan.projections[0], &r).unwrap();
                let vb = eval_expr(&q.plan.arena.nodes, &q.plan.arena.params, q.plan.projections[1], &r).unwrap();
                (A::from_scalar(&va), B::from_scalar(&vb))
            })
            .collect()
    }
}

impl<S: SyncSliceSource, K: FromScalar + Eq + Hash, V: FromScalar>
    From<Query<S, (K, V), HashMap<K, V>>> for HashMap<K, V>
{
    fn from(q: Query<S, (K, V), HashMap<K, V>>) -> HashMap<K, V> {
        let rows = eval_unfused_rows(None, &q.plan, q.source.slice()).expect("in-memory query succeeded");
        rows.into_iter()
            .map(|r| {
                let vk = eval_expr(&q.plan.arena.nodes, &q.plan.arena.params, q.plan.projections[0], &r).unwrap();
                let vv = eval_expr(&q.plan.arena.nodes, &q.plan.arena.params, q.plan.projections[1], &r).unwrap();
                (K::from_scalar(&vk), V::from_scalar(&vv))
            })
            .collect()
    }
}

// Direct `for` loop via `IntoIterator` on `Dest = ()` — ZERO `.into()` and ZERO `E0282`!
impl<S: SyncSliceSource> IntoIterator for Query<S, Product, ()> {
    type Item = Product;
    type IntoIter = std::vec::IntoIter<Product>;
    fn into_iter(self) -> Self::IntoIter {
        let v: Vec<Product> = self.all().into();
        v.into_iter()
    }
}

// ============================================================================
// ASYNC LIVE SQLITE MATERIALIZERS (`IntoFuture` — `Send + 'static` COMPATIBLE!)
// ============================================================================

pub trait SqliteSourceHandle {
    fn store(&self) -> &SqliteStore;
    fn mandatory_scope(&self) -> Option<&Plan>;
}

impl SqliteSourceHandle for AsyncSqliteDb {
    fn store(&self) -> &SqliteStore { &self.store }
    fn mandatory_scope(&self) -> Option<&Plan> { None }
}
impl SqliteSourceHandle for &AsyncSqliteDb {
    fn store(&self) -> &SqliteStore { &self.store }
    fn mandatory_scope(&self) -> Option<&Plan> { None }
}
impl SqliteSourceHandle for ScopedSqliteDb {
    fn store(&self) -> &SqliteStore { &self.store }
    fn mandatory_scope(&self) -> Option<&Plan> { Some(&self.mandatory_scope) }
}
impl SqliteSourceHandle for &ScopedSqliteDb {
    fn store(&self) -> &SqliteStore { &self.store }
    fn mandatory_scope(&self) -> Option<&Plan> { Some(&self.mandatory_scope) }
}

pub struct ReadySendFuture<T>(Option<T>);
impl<T> Unpin for ReadySendFuture<T> {}
impl<T> Future for ReadySendFuture<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<T> {
        Poll::Ready(self.0.take().expect("future polled after completion"))
    }
}

pub trait AsyncSqliteExec<Out, Dest> {
    fn run_sqlite(
        self,
        plan: Plan,
        call_site: &'static Location<'static>,
    ) -> Result<Dest, DriverError>;
}

impl<S: SqliteSourceHandle> AsyncSqliteExec<Product, Vec<Product>> for S {
    fn run_sqlite(
        self,
        plan: Plan,
        call_site: &'static Location<'static>,
    ) -> Result<Vec<Product>, DriverError> {
        let (tpl, params) = lower_to_physical(
            self.mandatory_scope(),
            &plan,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        );
        let (art, _) = compile_cached_sqlite(call_site, 1, &tpl)?;
        self.store().exec_artifact_products(&art, &params)
    }
}

impl<S: SqliteSourceHandle> AsyncSqliteExec<Product, Option<Product>> for S {
    fn run_sqlite(
        self,
        plan: Plan,
        call_site: &'static Location<'static>,
    ) -> Result<Option<Product>, DriverError> {
        let (tpl, params) = lower_to_physical(
            self.mandatory_scope(),
            &plan,
            TerminalDemand::First(ProjectionShape::AllEntityColumns),
        );
        let (art, _) = compile_cached_sqlite(call_site, 2, &tpl)?;
        Ok(self.store().exec_artifact_products(&art, &params)?.into_iter().next())
    }
}

impl<S: SqliteSourceHandle> AsyncSqliteExec<Product, usize> for S {
    fn run_sqlite(
        self,
        plan: Plan,
        call_site: &'static Location<'static>,
    ) -> Result<usize, DriverError> {
        let (tpl, params) = lower_to_physical(self.mandatory_scope(), &plan, TerminalDemand::Count);
        let (art, _) = compile_cached_sqlite(call_site, 3, &tpl)?;
        Ok(self.store().exec_artifact_scalar_u64(&art, &params)? as usize)
    }
}

impl<S: SqliteSourceHandle> AsyncSqliteExec<Product, bool> for S {
    fn run_sqlite(
        self,
        plan: Plan,
        call_site: &'static Location<'static>,
    ) -> Result<bool, DriverError> {
        let (tpl, params) = lower_to_physical(self.mandatory_scope(), &plan, TerminalDemand::Exists);
        let (art, _) = compile_cached_sqlite(call_site, 4, &tpl)?;
        Ok(self.store().exec_artifact_scalar_u64(&art, &params)? != 0)
    }
}

impl<S, A, B> AsyncSqliteExec<(A, B), Vec<(A, B)>> for S
where
    S: SqliteSourceHandle,
    A: rusqlite::types::FromSql + Send + 'static,
    B: rusqlite::types::FromSql + Send + 'static,
{
    fn run_sqlite(
        self,
        plan: Plan,
        call_site: &'static Location<'static>,
    ) -> Result<Vec<(A, B)>, DriverError> {
        let (tpl, params) = lower_to_physical(
            self.mandatory_scope(),
            &plan,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        );
        let (art, _) = compile_cached_sqlite(call_site, 5, &tpl)?;
        self.store().exec_artifact_pairs(&art, &params)
    }
}

impl<S, K, V> AsyncSqliteExec<(K, V), HashMap<K, V>> for S
where
    S: SqliteSourceHandle,
    K: rusqlite::types::FromSql + Eq + Hash + Send + 'static,
    V: rusqlite::types::FromSql + Send + 'static,
{
    fn run_sqlite(
        self,
        plan: Plan,
        call_site: &'static Location<'static>,
    ) -> Result<HashMap<K, V>, DriverError> {
        let (tpl, params) = lower_to_physical(
            self.mandatory_scope(),
            &plan,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        );
        let (art, _) = compile_cached_sqlite(call_site, 6, &tpl)?;
        let pairs: Vec<(K, V)> = self.store().exec_artifact_pairs(&art, &params)?;
        Ok(pairs.into_iter().collect())
    }
}

impl<S, Out, Dest> IntoFuture for Query<S, Out, Dest>
where
    S: AsyncSqliteExec<Out, Dest>,
    Dest: Send,
{
    type Output = Result<Dest, DriverError>;
    type IntoFuture = ReadySendFuture<Result<Dest, DriverError>>;

    fn into_future(self) -> Self::IntoFuture {
        ReadySendFuture(Some(self.source.run_sqlite(self.plan, self.call_site)))
    }
}
