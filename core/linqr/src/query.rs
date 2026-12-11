//! The query surface: `Query<S, Out, Dest = ()>`, the `LinqSource` entry point, the frontend
//! traits that accept either kind of closure, the in-memory materializers for slices, and
//! `Executor`, the one thing asked of a source that runs a plan itself.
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
use crate::cardinality::{Cardinality, CardinalitySource};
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

/// Direction for native enum and boolean fields, including non-Copy enums.
pub trait SortDirection: Leaf {
    fn desc(&self) -> DirectedKey { DirectedKey(self.term(), SortDir::Desc) }
    fn asc(&self) -> DirectedKey { DirectedKey(self.term(), SortDir::Asc) }
}
impl<T: Leaf> SortDirection for T {}
pub struct DirectedKey(LeafTerm, SortDir);
impl SingleSortKey for DirectedKey {
    fn key(&self) -> (LeafTerm, SortDir) { (self.0.clone(), self.1) }
}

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

/// A predicate may return a Rust boolean, a boolean column, or an explicit `q!` expression.
#[diagnostic::on_unimplemented(
    message = "a filter closure must return `bool`, or be written with `q!(|p| ..)`; this one returns `{Self}`"
)]
pub trait IntoFilter<T: Queryable>: Sized {
    /// A direct field returning this type represents the boolean value of that field.
    #[doc(hidden)]
    const DIRECT_FLAG: bool = false;
    #[doc(hidden)]
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> InitialFilter<F> {
        InitialFilter::Original(f)
    }
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId;
}
#[doc(hidden)]
pub enum InitialFilter<F> {
    Known(crate::explicit::KnownFilter),
    Original(F),
    Built(PlanArena, ExprId),
}
impl<T: Queryable> IntoFilter<T> for bool {
    const DIRECT_FLAG: bool = true;
    fn lower<F: Fn(&T::Proxy) -> bool>(arena: &mut PlanArena, f: F) -> ExprId {
        capture_predicate::<T, F>(arena, f)
    }
}
impl<T: Queryable> IntoFilter<T> for Val<bool> {
    const DIRECT_FLAG: bool = true;
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId {
        <Self as IntoSelect<T>>::lower(arena, f)[0]
    }
}
impl<T: Queryable> IntoFilter<T> for Q<Ex<bool>> {
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> InitialFilter<F> {
        use crate::explicit::{initial, KnownExpr, KnownFilter};
        initial::<T, _, _>(f, |out, ctx| {
            if let Some(expr) = ctx.pending().filter(|e| e.root() == out.id) {
                let filter = match expr {
                    KnownExpr::Field(f) => KnownFilter::Flag(f),
                    KnownExpr::Compare(filter) => filter,
                };
                InitialFilter::Known(filter)
            } else {
                InitialFilter::Built(ctx.take_arena(), out.id)
            }
        })
    }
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
    #[doc(hidden)]
    fn capture_selector<F: Fn(&T::Proxy) -> Self>(f: F) -> SelectorCapture<F> {
        SelectorCapture::Original(f)
    }
    type Out: FromRow;
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<ExprId>;
}
#[doc(hidden)]
pub enum SelectorCapture<F> {
    Field(FieldId),
    Original(F),
    Built(PlanArena, Vec<ExprId>),
}

pub(crate) enum MeasureExpr {
    SourceField(FieldId),
    Expression(ExprId),
}
impl<T: Queryable, P: SelectShape> IntoSelect<T> for P {
    type Out = P::Out;
    fn lower<F: Fn(&T::Proxy) -> P>(arena: &mut PlanArena, f: F) -> Vec<ExprId> {
        capture_values::<T, P, F, _>(arena, P::ARITY, f, |p, sink| p.visit(sink))
    }
}
impl<T: Queryable, V: ExShape> IntoSelect<T> for Q<V> {
    fn capture_selector<F: Fn(&T::Proxy) -> Self>(f: F) -> SelectorCapture<F> {
        use crate::explicit::{initial, KnownExpr};
        initial::<T, _, _>(f, |out, ctx| {
            if let Some(KnownExpr::Field(field)) = ctx.pending() {
                if out.single_id() == Some(ExprId(0)) { return SelectorCapture::Field(field); }
            }
            SelectorCapture::Built(ctx.take_arena(), out.ids())
        })
    }
    type Out = V::Out;
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<ExprId> {
        run_explicit::<T, _>(arena, f).ids()
    }
}

// ============================================================================
// Detached plan builder
// ============================================================================

impl<T: Queryable, Out, M> Plan<T, Out, M> {
    pub fn skip(mut self, n: usize) -> Self {
        self.logical.data_mut().stages.push(LogicalStage::Skip(n));
        self
    }
    pub fn take(mut self, n: usize) -> Self {
        self.logical.data_mut().stages.push(LogicalStage::Take(n));
        self
    }
}

impl<T: Queryable, Out: Queryable, M> Plan<T, Out, M> {
    fn capture<V>(&mut self, build: impl FnOnce(&mut PlanArena) -> V, map: impl FnOnce(V, &mut dyn FnMut(ExprId) -> ExprId) -> V) -> V {
        let plan = self.logical.data_mut();
        if plan.projections.is_empty() { return build(&mut plan.arena); }
        let mut output = PlanArena::for_schema(Out::schema());
        let result = build(&mut output);
        map(result, &mut |id| plan.arena.import_mapped(&output, id, &plan.projections))
    }

    fn predicate<R: IntoFilter<Out>, F: Fn(&Out::Proxy) -> R>(&mut self, f: F) -> ExprId {
        self.capture(|a| R::lower(a, f), |id, map| map(id))
    }
    pub(crate) fn selection<P: IntoSelect<Out>, F: Fn(&Out::Proxy) -> P>(&mut self, f: F) -> Vec<ExprId> {
        self.capture(|a| P::lower(a, f), |ids, map| ids.into_iter().map(map).collect())
    }

    /// A saved filter often already names the measured column. Capture the selector separately
    /// so a read-only aggregate can keep sharing the filter's arena and bound operations.
    pub(crate) fn measure<P: IntoSelect<Out>, F: Fn(&Out::Proxy) -> P>(&mut self, f: F) -> MeasureExpr {
        let map_field = |plan: &Self, field: FieldId| {
            if plan.projections().is_empty() { MeasureExpr::SourceField(field) }
            else { MeasureExpr::Expression(plan.projections()[field.0 as usize]) }
        };
        let (selector, id) = match P::capture_selector(f) {
            SelectorCapture::Field(field) => return map_field(self, field),
            SelectorCapture::Original(f) if !self.logical.is_shared() && self.logical.known_filter().is_none() => {
                return MeasureExpr::Expression(self.selection(f)[0]);
            }
            SelectorCapture::Original(f) => {
                let mut selector = PlanArena::for_schema(Out::schema());
                let id = P::lower(&mut selector, f)[0];
                (selector, id)
            }
            SelectorCapture::Built(selector, ids) => (selector, ids[0]),
        };
        if let ExprNode::Field(field) = selector.node(id) {
            return map_field(self, *field);
        }
        let data = self.logical.data_mut();
        MeasureExpr::Expression(data.arena.import_mapped(&selector, id, &data.projections))
    }
    pub fn select<P: IntoSelect<Out>, F: Fn(&Out::Proxy) -> P>(mut self, f: F) -> Plan<T, P::Out, Projected> {
        let projections = self.selection(f);
        let plan = self.logical.data_mut();
        plan.projections = projections;
        plan.projection_start = plan.stages.len();
        plan.refresh_mask();
        Plan::from_logical(self.logical)
    }
    pub fn query<R: IntoFilter<Out>, F: Fn(&Out::Proxy) -> R>(mut self, f: F) -> Self {
        let e = if self.logical.is_empty_plan() && std::any::TypeId::of::<T>() == std::any::TypeId::of::<Out>() {
            match R::initial(f) {
                InitialFilter::Known(filter) => {
                    return Plan::from_logical(LogicalPlan::from_known_filter(filter));
                }
                InitialFilter::Original(f) => self.predicate(f),
                InitialFilter::Built(arena, e) => {
                    self.logical.data_mut().arena = arena;
                    e
                }
            }
        } else {
            self.predicate(f)
        };
        let plan = self.logical.data_mut();
        plan.stages.push(LogicalStage::Filter(e));
        plan.refresh_mask();
        self
    }
    pub fn order_by<K: IntoOrder<Out>, F: Fn(&Out::Proxy) -> K>(mut self, f: F) -> Self {
        let keys = self.capture(|a| K::lower(a, f), |mut keys, map| {
            for key in &mut keys { key.expr = map(key.expr); }
            keys
        });
        let plan = self.logical.data_mut();
        plan.stages.push(LogicalStage::Sort(keys));
        plan.refresh_mask();
        self
    }
}
/// A filter-only suffix keeps the incoming row ownership. A new projection yields values.
#[doc(hidden)]
pub trait ComposeMode<Previous> { type Output; }
impl<M> ComposeMode<M> for WholeRow { type Output = M; }
impl<M> ComposeMode<M> for Projected { type Output = Projected; }

impl<T: Queryable, O: Queryable, M> Plan<T, O, M> {
    /// Appends a specification written against the current output type.
    pub fn then<N, Next: ComposeMode<M>>(mut self, other: &Plan<O, N, Next>) -> Plan<T, N, Next::Output> {
        let plan = self.logical.data_mut();
        let start = plan.stages.len();
        let mut import = |id| plan.arena.import_mapped(other.arena(), id, &plan.projections);
        for stage in other.stages() {
            plan.stages.push(match stage {
                LogicalStage::Filter(id) => LogicalStage::Filter(import(*id)),
                LogicalStage::Sort(keys) => LogicalStage::Sort(keys.iter().map(|k| SortSpec {
                    expr: import(k.expr), dir: k.dir,
                }).collect()),
                LogicalStage::Skip(n) => LogicalStage::Skip(*n),
                LogicalStage::Take(n) => LogicalStage::Take(*n),
            });
        }
        if !other.projections().is_empty() {
            plan.projections = other.projections().iter().copied().map(import).collect();
            plan.projection_start = start + other.projection_start();
        }
        plan.refresh_mask();
        Plan::from_logical(self.logical)
    }
}

impl<T: Queryable> Plan<T> {
    /// Predicate-level disjunction between two detached filter specifications (valid only when both are pure filters).
    pub fn or_plan(mut self, other: &Plan<T>) -> Self {
        let plan = self.logical.data_mut();
        assert!(
            plan.stages.iter().all(|s| matches!(s, LogicalStage::Filter(_)))
                && other.stages().iter().all(|s| matches!(s, LogicalStage::Filter(_))),
            "or_plan requires pure filter plans without window/sort stages"
        );
        let lhs = plan
            .stages
            .drain(..)
            .filter_map(|s| match s {
                LogicalStage::Filter(e) => Some(e),
                _ => None,
            })
            .reduce(|a, b| plan.arena.mk_and(a, b))
            .unwrap_or_else(|| plan.arena.intern(ExprNode::ConstBool(true)));

        // Collected first, so `plan.arena` is borrowed mutably by one closure at a time.
        let rhs_parts: Vec<_> = other
            .stages()
            .iter()
            .filter_map(|s| match s {
                LogicalStage::Filter(e) => Some(plan.arena.import_expr(other.arena(), *e)),
                _ => None,
            })
            .collect();
        let rhs = rhs_parts
            .into_iter()
            .reduce(|a, b| plan.arena.mk_and(a, b))
            .unwrap_or_else(|| plan.arena.intern(ExprNode::ConstBool(true)));

        let disj = plan.arena.intern(ExprNode::Or(vec![lhs, rhs]));
        plan.stages.push(LogicalStage::Filter(disj));
        plan.refresh_mask();
        self
    }
}

// ============================================================================
// Sources
// ============================================================================

/// Unified pipeline struct. `plan` is private, so callers cannot mutate it or strip a handle's mandatory scope.
/// `Out` is the element type (the entity, or a projected pair); `Dest` is the container the
/// destination asks for (`Vec`, `Option`, `HashMap`), left as `()` until then.
pub struct Query<S: LinqSource, Out, Dest = (), Mode = WholeRow> {
    pub(crate) source: S,
    pub(crate) plan: Plan<S::Entity, Out, Mode>,
    _marker: PhantomData<fn() -> (Out, Dest)>,
}

impl<S: LinqSource, Out, Dest, M> Query<S, Out, Dest, M> {
    pub(crate) fn start(source: S, plan: Plan<S::Entity, Out, M>) -> Self {
        Query { source, plan, _marker: PhantomData }
    }

    pub(crate) fn into_parts(self) -> (S, Plan<S::Entity, Out, M>) {
        (self.source, self.plan)
    }

    /// Read-only inspection of the user's logical plan.
    pub fn plan(&self) -> &Plan<S::Entity, Out, M> {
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

    fn when_some<Dest, V: Clone, R: IntoFilter<Self::Entity>, F>(self, value: Option<V>, f: F) -> Query<Self, Self::Entity, Dest>
    where F: Fn(&<Self::Entity as Queryable>::Proxy, V) -> R {
        Query::start(self, Plan::new()).when_some(value, f)
    }

    fn order_by<Dest, K, F>(self, f: F) -> Query<Self, Self::Entity, Dest>
    where
        K: IntoOrder<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> K,
    {
        Query::start(self, Plan::new().order_by(f))
    }

    fn select<P, NextDest, F>(self, f: F) -> Query<Self, P::Out, NextDest, Projected>
    where
        P: IntoSelect<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        Query::<Self, Self::Entity, ()>::start(self, Plan::new()).select(f)
    }

    fn take<Dest>(self, n: usize) -> Query<Self, Self::Entity, Dest> {
        Query::start(self, Plan::new().take(n))
    }

    /// Binds a detached plan to this source. A terminal such as `.exists()` requests the result.
    fn apply<Dest, O, M>(self, plan: &Plan<Self::Entity, O, M>) -> Query<Self, O, Dest, M> {
        Query::start(self, plan.clone())
    }

    fn skip<Dest>(self, n: usize) -> Query<Self, Self::Entity, Dest> {
        Query::start(self, Plan::new().skip(n))
    }
}


impl<S: LinqSource, O: Queryable, Dest, M> Query<S, O, Dest, M> {
    /// Appends an ordered `Filter` stage. Takes an unadorned closure or `q!(|p| ..)`.
    pub fn query<R, F>(mut self, f: F) -> Self
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        self.plan = self.plan.query(f);
        self
    }

    pub fn and<R, F>(self, f: F) -> Self
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        self.query(f)
    }

    /// Disjoins `f` only with the user's own trailing `Filter` stage (panics if called after `Take`/`Skip`,
    /// and never touches a scoped handle's sealed `mandatory_scope`).
    pub fn or<R, F>(mut self, f: F) -> Self
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        let rhs = self.plan.predicate(f);
        let plan = self.plan.logical.data_mut();
        let start = plan.projection_start;
        match plan.stages[start..].last_mut() {
            Some(LogicalStage::Filter(prev)) => {
                let disj = plan.arena.intern(ExprNode::Or(vec![*prev, rhs]));
                *prev = disj;
            }
            None => {
                plan.stages.push(LogicalStage::Filter(rhs));
            }
            Some(_) => panic!(
                "Query::or() cannot follow a Sort/Skip/Take stage barrier; compose disjunctions inside .query(|p| a || b)"
            ),
        }
        plan.refresh_mask();
        self
    }

    pub fn unless<R, F>(mut self, f: F) -> Self
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        let e = self.plan.predicate(f);
        let plan = self.plan.logical.data_mut();
        let neg = plan.arena.mk_negated(e);
        plan.stages.push(LogicalStage::Filter(neg));
        plan.refresh_mask();
        self
    }

    pub fn when<R, F>(self, cond: bool, f: F) -> Self
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        if cond { self.query(f) } else { self }
    }

    pub fn when_some<V, R, F>(self, opt: Option<V>, f: F) -> Self
    where
        V: Clone,
        R: IntoFilter<O>,
        F: Fn(&O::Proxy, V) -> R,
    {
        match opt {
            Some(v) => self.query(|p| f(p, v.clone())),
            None => self,
        }
    }

    /// See `Plan::order_by` for the ordering law.
    pub fn order_by<K, F>(mut self, f: F) -> Self
    where
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
    {
        self.plan = self.plan.order_by(f);
        self
    }
}

impl<S: LinqSource, O: Queryable, M> Query<S, O, (), M> {
    pub fn select<P, NextDest, F>(self, f: F) -> Query<S, P::Out, NextDest, Projected>
    where P: IntoSelect<O>, F: Fn(&O::Proxy) -> P {
        Query::start(self.source, self.plan.select(f))
    }
}
impl<S: LinqSource, O: Queryable, Dest, M> Query<S, O, Dest, M> {
    pub fn apply<N, Next: ComposeMode<M>>(self, spec: &Plan<O, N, Next>) -> Query<S, N, Dest, Next::Output> {
        Query::start(self.source, self.plan.then(spec))
    }
}

// --- Generic pins on `Dest = ()` ---
impl<S: LinqSource, Out, M> Query<S, Out, (), M> {
    pub fn all(self) -> Query<S, Out, Vec<Out>, M> {
        Query::start(self.source, self.plan)
    }
    pub fn one(self) -> Query<S, Out, Option<Out>, M> {
        Query::start(self.source, self.plan)
    }
}

// ============================================================================
// Explicit scalar terminals: `.count()` / `.exists()`
// ============================================================================
//
// Destination inference covers containers only. A row count
// and an existence check are different queries, not different containers for
// the same rows, so they are spelled out: `let n: usize = q.await?` and `let b: bool = q.await?`
// do not compile.
//
// Defined on `Dest = ()` so the method call pins `Dest` and nothing is left to infer:
// `let n = db.query(..).count().await?;` needs no annotation.

/// How a source answers `.count()` / `.exists()`: immediately for a collection, as a future for a source that runs the plan elsewhere.
pub trait Terminals: LinqSource {
    type Count;
    type Exists;
    fn run_count(self, plan: LogicalPlan<Self::Entity>) -> Self::Count;
    fn run_exists(self, plan: LogicalPlan<Self::Entity>) -> Self::Exists;
}

impl<S: Terminals, Out, M> Query<S, Out, (), M> {
    /// Number of rows the pipeline yields (after its `skip`/`take` windows).
    pub fn count(self) -> S::Count {
        self.source.run_count(self.plan.logical)
    }
    /// Whether the pipeline yields at least one row.
    pub fn exists(self) -> S::Exists {
        self.source.run_exists(self.plan.logical)
    }
}

// ============================================================================
// Bounded cardinality decisions
// ============================================================================

impl<S: CardinalitySource, Out, M> Query<S, Out, (), M> {
    /// Whether at least `n` rows qualify after the query's stages.
    /// A zero threshold succeeds without reading the source.
    pub fn at_least(self, n: usize) -> S::Decision {
        self.source.run_cardinality(self.plan.logical, Cardinality::AtLeast(n))
    }

    /// Whether exactly one row qualifies after the query's stages.
    /// Equal projected values still count as separate rows.
    pub fn is_unique(self) -> S::Decision {
        self.source.run_cardinality(self.plan.logical, Cardinality::ExactlyOne)
    }
}

// ============================================================================
// Sources that run a plan themselves
// ============================================================================

/// How many rows a query is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetch {
    All,
    First,
}

/// A source that is handed a finished plan and runs it itself, somewhere this crate knows
/// nothing about, and may fail. This is the whole of what `linqr` asks of such a source: how the
/// plan is carried out, and what its errors mean, are the source's own business.
pub trait Executor: LinqSource {
    type Error;
    /// The rows of `plan`, or its projection if it has one, decoded as `Out`.
    fn fetch<Out: FromRow>(&self, plan: &LogicalPlan<Self::Entity>, fetch: Fetch) -> Result<Vec<Out>, Self::Error>;
    fn count(&self, plan: &LogicalPlan<Self::Entity>) -> Result<usize, Self::Error>;
    fn exists(&self, plan: &LogicalPlan<Self::Entity>) -> Result<bool, Self::Error>;
}

/// A container such a query can be awaited into. Implemented for `Vec`, `Option`, sets and maps
/// only: scalars go through `.count()` / `.exists()`.
#[diagnostic::on_unimplemented(
    message = "a query cannot be awaited into `{Self}`",
    note = "await into `Vec<_>`, `Option<_>` or `HashMap<_, _>`; for a row count or an existence check call `.count()` or `.exists()`"
)]
pub trait Collect<Out>: Sized {
    fn collect<S: Executor>(source: &S, plan: &LogicalPlan<S::Entity>) -> Result<Self, S::Error>;
}

impl<Out: FromRow> Collect<Out> for Vec<Out> {
    fn collect<S: Executor>(source: &S, plan: &LogicalPlan<S::Entity>) -> Result<Self, S::Error> {
        source.fetch(plan, Fetch::All)
    }
}
impl<Out: FromRow> Collect<Out> for Option<Out> {
    fn collect<S: Executor>(source: &S, plan: &LogicalPlan<S::Entity>) -> Result<Self, S::Error> {
        Ok(source.fetch(plan, Fetch::First)?.into_iter().next())
    }
}
/// Every other container is "all rows, collected".
macro_rules! collect_all {
    ($(impl[$($g:tt)*] $out:ty => $dest:ty;)+) => {$(
        impl<$($g)*> Collect<$out> for $dest {
            fn collect<S: Executor>(source: &S, plan: &LogicalPlan<S::Entity>) -> Result<Self, S::Error> {
                Ok(source.fetch::<$out>(plan, Fetch::All)?.into_iter().collect())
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

/// `let rows: Vec<_> = db.query(..).await?`. The future is ready on first poll.
impl<S, Out, Dest, M> IntoFuture for Query<S, Out, Dest, M>
where
    S: Executor,
    Dest: Collect<Out> + Send,
{
    type Output = Result<Dest, S::Error>;
    type IntoFuture = Ready<Result<Dest, S::Error>>;

    fn into_future(self) -> Self::IntoFuture {
        ready(Dest::collect(&self.source, &self.plan))
    }
}

/// Blocking terminals: `store.query(..).to_vec()?`.
impl<S: Executor, Out: FromRow, M> Query<S, Out, (), M> {
    pub fn to_vec(self) -> Result<Vec<Out>, S::Error> {
        Vec::collect(&self.source, &self.plan)
    }
    pub fn first(self) -> Result<Option<Out>, S::Error> {
        Option::collect(&self.source, &self.plan)
    }
}
