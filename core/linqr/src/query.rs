//! Build queries over a [`LinqSource`] and request results through [`Terminals`].
//!
//! A [`Query`] combines a source with the stages the caller has composed.
//! [`Executor`] and [`AsyncExecutor`] describe how sources answer row, count and
//! existence requests. Aggregates use [`crate::AggregateSource`].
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
use crate::cardinality::CardinalitySource;
use crate::explicit::{run_explicit, Ex, ExShape, ExSortKeys, Q};
use crate::join::QueryInput;
use crate::ir::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::future::{Future, IntoFuture};
use std::hash::{BuildHasher, Hash};
use std::marker::PhantomData;

impl<T> Val<T> {
    pub fn asc(self) -> SortSpec { SortSpec { expr: self.id(), dir: SortDir::Asc } }
    pub fn desc(self) -> SortSpec { SortSpec { expr: self.id(), dir: SortDir::Desc } }
}

// A slot can be a symbolic expression, a native flag, or a captured enum literal.
// The decision diagram reduces each slot separately, including conditional keys.

/// Direction for a sort key, including fields of non-Copy enums.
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
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        Initial::Original(f)
    }
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId;
}
#[doc(hidden)]
pub enum Initial<F> {
    Known(KnownExpr),
    Original(F),
    Built(PlanArena, ExprId),
}
impl<F> Initial<F> {
    fn explicit(ctx: &ProxyCtx, id: ExprId) -> Self {
        match ctx.pending() {
            Some(expr) if expr.root() == id => Self::Known(expr),
            _ => Self::Built(ctx.take_arena(), id),
        }
    }
}

// A predicate and a scalar measure each have one output. Both keep it inline
// until a consumer actually needs the tree. Capture runs exactly once.
fn initial_scalar<T: Queryable, P: SelectShape, F: Fn(&T::Proxy) -> P>(f: F) -> Initial<F> {
    let mut arena = PlanArena::for_schema(T::schema());
    let root = capture_atom::<T>(&mut arena, |p| {
        let mut term = None;
        f(p).visit(&mut |value| term = Some(value));
        term.expect("a scalar selector supplies one value")
    });
    match root {
        Atom::Known(expr) => Initial::Known(expr),
        Atom::Built(id) => Initial::Built(arena, id),
    }
}
impl<T: Queryable> IntoFilter<T> for bool {
    const DIRECT_FLAG: bool = true;
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> { initial_scalar::<T, _, _>(f) }
    fn lower<F: Fn(&T::Proxy) -> bool>(arena: &mut PlanArena, f: F) -> ExprId {
        capture_predicate::<T, F>(arena, f)
    }
}
impl<T: Queryable> IntoFilter<T> for Val<bool> {
    const DIRECT_FLAG: bool = true;
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> { initial_scalar::<T, _, _>(f) }
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId {
        <Self as IntoSelect<T>>::lower(arena, f)[0]
    }
}
impl<T: Queryable> IntoFilter<T> for Q<Ex<bool>> {
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        crate::explicit::initial::<T, _, _>(f, |out, ctx| Initial::explicit(ctx, out.id))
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
        let inconsistent = std::cell::Cell::new(false);
        let exprs = capture_values::<T, K, F, _>(arena, K::ARITY, f, |k, sink| {
            let mut dirs = dirs.borrow_mut();
            let (first, mut i) = (dirs.is_empty(), 0);
            k.visit(&mut |term, dir| {
                if first {
                    dirs.push(dir);
                } else if dirs.get(i) != Some(&dir) {
                    inconsistent.set(true);
                }
                i += 1;
                sink(term);
            });
        });
        if inconsistent.get() { arena.refuse(CaptureError::RowDependentDirection); }
        let dirs = dirs.into_inner();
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
    fn capture_selector<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        Initial::Original(f)
    }
    type Out: FromRow;
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<ExprId>;
}
pub(crate) enum MeasureExpr {
    SourceField(FieldId),
    Expression(ExprId),
}
impl<T: Queryable, P: SelectShape> IntoSelect<T> for P {
    type Out = P::Out;
    fn capture_selector<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        if P::ARITY == 1 { initial_scalar::<T, _, _>(f) } else { Initial::Original(f) }
    }
    fn lower<F: Fn(&T::Proxy) -> P>(arena: &mut PlanArena, f: F) -> Vec<ExprId> {
        lower_selector::<T,P>(arena, f)
    }
}
pub(crate) fn lower_selector<T: Queryable, P: SelectShape>(
    arena: &mut PlanArena, f: impl Fn(&T::Proxy) -> P,
) -> Vec<ExprId> {
    capture_values::<T, P, _, _>(arena, P::ARITY, f, |p, sink| p.visit(sink))
}
impl<T: Queryable, V: ExShape> IntoSelect<T> for Q<V> {
    fn capture_selector<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        crate::explicit::initial::<T, _, _>(f, |out, ctx| {
            let id = out.single_id().unwrap_or_else(|| out.ids()[0]);
            Initial::explicit(ctx, id)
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

/// Adding a sort or window transitions a pure `Predicate` into a `WholeRow` pipeline while
/// preserving `WholeRow` and `Projected` as themselves.
#[doc(hidden)]
pub trait StagedMode {
    type Staged;
}
impl StagedMode for Predicate {
    type Staged = WholeRow;
}
impl StagedMode for WholeRow {
    type Staged = WholeRow;
}
impl StagedMode for Projected {
    type Staged = Projected;
}

impl<T: Queryable, Out, M: StagedMode> Plan<T, Out, M> {
    pub fn skip(mut self, n: usize) -> Plan<T, Out, M::Staged> {
        self.logical.data_mut().stages.push(LogicalStage::Skip(n));
        Plan::from_logical(self.logical)
    }
    pub fn take(mut self, n: usize) -> Plan<T, Out, M::Staged> {
        self.logical.data_mut().stages.push(LogicalStage::Take(n));
        Plan::from_logical(self.logical)
    }

    pub fn take_opt(self, count: Option<usize>) -> Plan<T, Out, M::Staged> {
        match count {
            Some(count) => self.take(count),
            None => Plan::from_logical(self.logical),
        }
    }

    pub fn skip_opt(self, count: Option<usize>) -> Plan<T, Out, M::Staged> {
        match count {
            Some(count) => self.skip(count),
            None => Plan::from_logical(self.logical),
        }
    }
}

impl<T: Queryable, Out: Queryable, M> Plan<T, Out, M> {
    /// Deduplicates surviving rows across all current output columns using two-valued `Scalar`
    /// equality (`None == None`, `-0.0 == 0.0`, normalized `Decimal`).
    pub fn distinct(mut self) -> Plan<T, Out, Projected> {
        let data = self.logical.data_mut();
        let generation = data
            .stages
            .iter()
            .filter(|s| matches!(s, LogicalStage::Group(_)))
            .count() as u16;
        let keys: Vec<ExprId> = if data.projections.is_empty() {
            (0..T::LEAVES)
                .map(|i| data.arena.intern(ExprNode::Field(FieldId(i as u16))))
                .collect()
        } else {
            data.projections.clone()
        };
        let slots: Vec<crate::ir::GroupSlot> =
            (0..keys.len()).map(crate::ir::GroupSlot::Key).collect();
        let projections: Vec<ExprId> = slots
            .iter()
            .enumerate()
            .map(|(i, slot)| {
                let ty = slot.output_type(&data.arena, &keys);
                data.arena.intern(ExprNode::GroupSlot {
                    generation,
                    slot: i as u16,
                    ty,
                })
            })
            .collect();
        data.stages.push(LogicalStage::Group(crate::ir::GroupSpec {
            generation,
            keys,
            slots,
            distinct: true,
        }));
        data.projections = projections;
        data.projection_start = data.stages.len();
        data.refresh_mask();
        Plan::from_logical(self.logical)
    }

    // The arena retains the first refusal for the terminal. A later operation
    // cannot probe its closure or install a stage built from a refused value.
    fn capture<V>(&mut self, build: impl FnOnce(&mut PlanArena) -> V,
        map: impl FnOnce(V, &mut dyn FnMut(ExprId) -> ExprId) -> V,
    ) -> Result<V, CaptureError> {
        self.logical.prepare()?;
        let plan = self.logical.data_mut();
        let result = if plan.projections.is_empty() {
            build(&mut plan.arena)
        } else {
            let mut output = PlanArena::for_schema(Out::schema());
            let value = build(&mut output);
            if let Some(error) = output.capture_error() {
                plan.arena.refuse(error);
                return Err(error);
            }
            map(value, &mut |id| plan.arena.import_mapped(&output, id, &plan.projections))
        };
        self.logical.prepare()?;
        Ok(result)
    }

    fn predicate<R: IntoFilter<Out>, F: Fn(&Out::Proxy) -> R>(&mut self, f: F) -> Result<ExprId, CaptureError> {
        self.capture(|a| R::lower(a, f), |id, map| map(id))
    }
    fn selection<P: IntoSelect<Out>, F: Fn(&Out::Proxy) -> P>(&mut self, f: F) -> Result<Vec<ExprId>, CaptureError> {
        self.capture(|a| P::lower(a, f), |ids, map| ids.into_iter().map(map).collect())
    }

    /// A saved filter often already names the measured column. Capture the selector separately
    /// so a read-only aggregate can keep sharing the filter's arena and bound operations.
    pub(crate) fn measure<P: IntoSelect<Out>, F: Fn(&Out::Proxy) -> P>(&mut self, f: F) -> MeasureExpr {
        if let Some(error) = self.capture_error() {
            return MeasureExpr::Expression(self.logical.data_mut().arena.refuse(error));
        }
        let map_field = |plan: &Self, field: FieldId| {
            if plan.projections().is_empty() { MeasureExpr::SourceField(field) }
            else { MeasureExpr::Expression(plan.projections()[field.0 as usize]) }
        };
        let (selector, id) = match P::capture_selector(f) {
            Initial::Known(KnownExpr::Field(field)) => return map_field(self, field),
            Initial::Known(expr) => {
                let mut arena = PlanArena::for_schema(Out::schema());
                let id = expr.lower(&mut arena);
                (arena, id)
            }
            Initial::Original(f) if !self.logical.is_shared() && self.logical.known_filter().is_none() => {
                return MeasureExpr::Expression(match self.selection(f) {
                    Ok(ids) => ids[0],
                    Err(error) => self.logical.data_mut().arena.refuse(error),
                });
            }
            Initial::Original(f) => {
                let mut selector = PlanArena::for_schema(Out::schema());
                let id = P::lower(&mut selector, f)[0];
                (selector, id)
            }
            Initial::Built(selector, id) => (selector, id),
        };
        if let Some(error) = selector.capture_error() {
            return MeasureExpr::Expression(self.logical.data_mut().arena.refuse(error));
        }
        if let ExprNode::Field(field) = selector.node(id) {
            return map_field(self, *field);
        }
        let data = self.logical.data_mut();
        MeasureExpr::Expression(data.arena.import_mapped(&selector, id, &data.projections))
    }
    pub fn select<P: IntoSelect<Out>, F: Fn(&Out::Proxy) -> P>(mut self, f: F) -> Plan<T, P::Out, Projected> {
        let Ok(projections) = self.selection(f) else { return Plan::from_logical(self.logical) };
        let plan = self.logical.data_mut();
        plan.projections = projections;
        plan.projection_start = plan.stages.len();
        plan.refresh_mask();
        Plan::from_logical(self.logical)
    }
    pub fn query<R: IntoFilter<Out>, F: Fn(&Out::Proxy) -> R>(mut self, f: F) -> Self {
        let e = if self.logical.is_empty_plan() && std::any::TypeId::of::<T>() == std::any::TypeId::of::<Out>() {
            match R::initial(f) {
                Initial::Known(filter) => {
                    return Plan::from_logical(LogicalPlan::from_known_filter(filter));
                }
                Initial::Original(f) => self.predicate(f),
                Initial::Built(arena, e) => {
                    self.logical.data_mut().arena = arena;
                    self.logical.prepare().map(|_| e)
                }
            }
        } else {
            self.predicate(f)
        };
        let Ok(e) = e else { return self };
        let plan = self.logical.data_mut();
        plan.stages.push(LogicalStage::Filter(e));
        plan.refresh_mask();
        self
    }
    /// Adds a predicate, returning capture refusal before the plan can be bound.
    pub fn try_query<R: IntoFilter<Out>, F: Fn(&Out::Proxy) -> R>(self, f: F) -> Result<Self, CaptureError> {
        let plan = self.query(f);
        match plan.capture_error() { Some(error) => Err(error), None => Ok(plan) }
    }
    pub fn order_by<K: IntoOrder<Out>, F: Fn(&Out::Proxy) -> K>(mut self, f: F) -> Plan<T, Out, M::Staged>
    where
        M: StagedMode,
    {
        let keys = self.capture(|a| K::lower(a, f), |mut keys, map| {
            for key in &mut keys { key.expr = map(key.expr); }
            keys
        });
        let Ok(keys) = keys else { return Plan::from_logical(self.logical) };
        let plan = self.logical.data_mut();
        plan.stages.push(LogicalStage::Sort(keys));
        plan.refresh_mask();
        Plan::from_logical(self.logical)
    }
}
/// A filter-only suffix keeps the incoming row ownership. A new projection yields values.
#[doc(hidden)]
pub trait ComposeMode<Previous> { type Output; }
impl<M> ComposeMode<M> for Predicate { type Output = M; }
impl ComposeMode<Predicate> for WholeRow { type Output = WholeRow; }
impl ComposeMode<WholeRow> for WholeRow { type Output = WholeRow; }
impl ComposeMode<Projected> for WholeRow { type Output = Projected; }
impl<M> ComposeMode<M> for Projected { type Output = Projected; }

impl<T: Queryable, O: Queryable, M> Plan<T, O, M> {
    /// Appends a specification written against the current output type.
    pub fn then<N, Next: ComposeMode<M>>(mut self, other: &Plan<O, N, Next>) -> Plan<T, N, Next::Output> {
        let plan = self.logical.data_mut();
        if let Some(error) = plan.arena.capture_error().or_else(|| other.capture_error()) {
            plan.arena.refuse(error);
            return Plan::from_logical(self.logical);
        }
        let start = plan.stages.len();
        let gen_offset = plan
            .stages
            .iter()
            .filter_map(|s| match s {
                LogicalStage::Group(spec) => Some(spec.generation + 1),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let mut import =
            |id| plan.arena.import_mapped_shifted(other.arena(), id, &plan.projections, gen_offset);
        for stage in other.stages() {
            plan.stages.push(match stage {
                LogicalStage::Filter(id) => LogicalStage::Filter(import(*id)),
                LogicalStage::Sort(keys) => LogicalStage::Sort(keys.iter().map(|k| SortSpec {
                    expr: import(k.expr), dir: k.dir,
                }).collect()),
                LogicalStage::Skip(n) => LogicalStage::Skip(*n),
                LogicalStage::Take(n) => LogicalStage::Take(*n),
                LogicalStage::Group(spec) => {
                    let keys = spec.keys.iter().map(|&k| import(k)).collect();
                    let slots = spec
                        .slots
                        .iter()
                        .map(|&slot| match slot {
                            crate::ir::GroupSlot::Key(i) => crate::ir::GroupSlot::Key(i),
                            crate::ir::GroupSlot::Aggregate(op) => {
                                crate::ir::GroupSlot::Aggregate(match op {
                                    crate::ir::AggregateOp::Count => crate::ir::AggregateOp::Count,
                                    crate::ir::AggregateOp::Sum { expr, total } => {
                                        crate::ir::AggregateOp::Sum { expr: import(expr), total }
                                    }
                                    crate::ir::AggregateOp::Min { expr } => {
                                        crate::ir::AggregateOp::Min { expr: import(expr) }
                                    }
                                    crate::ir::AggregateOp::Max { expr } => {
                                        crate::ir::AggregateOp::Max { expr: import(expr) }
                                    }
                                    crate::ir::AggregateOp::Avg { expr } => {
                                        crate::ir::AggregateOp::Avg { expr: import(expr) }
                                    }
                                })
                            }
                        })
                        .collect();
                    LogicalStage::Group(crate::ir::GroupSpec {
                        generation: spec.generation + gen_offset,
                        keys,
                        slots,
                        distinct: spec.distinct,
                    })
                }
            });
        }
        if !other.projections().is_empty() {
            plan.projections = other.projections().iter().copied().map(import).collect();
            plan.projection_start = start + other.projection_start();
        }
        plan.refresh_mask();
        Plan::from_logical(self.logical)
    }

    pub fn apply_if<Next: ComposeMode<M, Output = M>>(
        self,
        condition: bool,
        spec: &Plan<O, O, Next>,
    ) -> Self {
        if condition { self.then(spec) } else { self }
    }

    pub fn apply_when_some<V, Next: ComposeMode<M, Output = M>>(
        self,
        value: Option<V>,
        spec: impl FnOnce(V) -> Plan<O, O, Next>,
    ) -> Self {
        match value { Some(value) => self.then(&spec(value)), None => self }
    }

}

/// The requested logical composition would cross an ordered stage boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanAlgebraError {
    Capture(CaptureError),
    ExpectedFilterOnly,
    TrailingStageBarrier,
    ExpectedBooleanExpression,
}

impl std::fmt::Display for PlanAlgebraError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capture(error) => std::fmt::Display::fmt(error, f),
            Self::ExpectedFilterOnly => f.write_str("set composition requires a filter-only plan"),
            Self::TrailingStageBarrier => f.write_str("disjunction cannot cross a sort or window"),
            Self::ExpectedBooleanExpression => f.write_str("a filter requires a Boolean expression in its own arena"),
        }
    }
}
impl std::error::Error for PlanAlgebraError {}

impl<T: Queryable> Plan<T> {
    /// Builds a filter-only plan from the public typed expression arena.
    pub fn try_filter_expr(build: impl FnOnce(&mut PlanArena) -> ExprId) -> Result<Self, PlanAlgebraError> {
        let mut result = Self::new();
        let data = result.logical.data_mut();
        let expr = build(&mut data.arena);
        if let Some(error) = data.arena.capture_error() { return Err(PlanAlgebraError::Capture(error)); }
        if !data.arena.nodes.get(expr.0 as usize).is_some_and(|node| node.ty.kind == ValueKind::Bool && !node.ty.nullable) {
            return Err(PlanAlgebraError::ExpectedBooleanExpression);
        }
        data.stages.push(LogicalStage::Filter(expr));
        data.refresh_mask();
        Ok(result)
    }

    /// Complements the selected population of a filter-only plan.
    pub fn try_not(&self) -> Result<Self, PlanAlgebraError> {
        if !self.is_filter_only() { return Err(PlanAlgebraError::ExpectedFilterOnly); }
        Ok(self.combine_filters(None))
    }

    /// Complements a known filter-only plan. Use `try_not` for composed input.
    pub fn not(self) -> Self {
        self.try_not().expect("not requires a filter-only plan")
    }

    /// Disjoins two filter-only populations.
    pub fn try_or_plan(&self, other: &Self) -> Result<Self, PlanAlgebraError> {
        if !self.is_filter_only() || !other.is_filter_only() {
            return Err(PlanAlgebraError::ExpectedFilterOnly);
        }
        Ok(self.combine_filters(Some(other)))
    }

    /// Disjoins two known filter-only populations.
    pub fn or_plan(self, other: &Self) -> Self {
        self.try_or_plan(other).expect("or_plan requires filter-only plans")
    }
}

impl<T: Queryable> TryFrom<Plan<T>> for Filter<T> {
    type Error = PlanAlgebraError;
    fn try_from(plan: Plan<T>) -> Result<Self, Self::Error> {
        if !plan.is_filter_only() {
            return Err(PlanAlgebraError::ExpectedFilterOnly);
        }
        Ok(Plan::from_logical(plan.logical))
    }
}

impl<T: Queryable> Filter<T> {
    /// Builds a statically typed `Filter<T>` from the public expression arena.
    pub fn try_from_expr(
        build: impl FnOnce(&mut PlanArena) -> ExprId,
    ) -> Result<Self, PlanAlgebraError> {
        Plan::<T>::try_filter_expr(build).map(|p| Plan::from_logical(p.logical))
    }

    /// Infallibly complements a typed `Filter<T>`.
    pub fn not(self) -> Self { self.combine_filters(None) }

    /// Infallibly disjoins two typed `Filter<T>` predicates.
    pub fn or_plan(self, other: &Self) -> Self { self.combine_filters(Some(other)) }
}

impl<T: Queryable, M> Plan<T, T, M> {
    // The two public modes differ only in how they establish filter-only input.
    fn combine_filters(&self, alternative: Option<&Self>) -> Self {
        let mut result = Plan::<T>::new();
        let data = result.logical.data_mut();
        let mut build = || -> Result<ExprId, CaptureError> {
            let lhs = self.prepare()?.import_predicate(&mut data.arena);
            Ok(match alternative {
                Some(other) => {
                    let rhs = other.prepare()?.import_predicate(&mut data.arena);
                    data.arena.mk_or(lhs, rhs)
                }
                None => data.arena.mk_negated(lhs),
            })
        };
        match build() {
            Ok(id) => data.stages.push(LogicalStage::Filter(id)),
            Err(error) => { data.arena.refuse(error); }
        }
        data.refresh_mask();
        Self::from_logical(result.logical)
    }
}

// `PreparedPlan` guarantees that even a refusal with no stages cannot be
// mistaken for a successful, empty predicate.
impl<T: Queryable> PreparedPlan<'_, T> {
    fn import_predicate(&self, arena: &mut PlanArena) -> ExprId {
        let plan = self.plan();
        let mut result = None;
        for stage in plan.stages() {
            if let LogicalStage::Filter(expr) = stage {
                let expr = arena.import_expr(plan.arena(), *expr);
                result = Some(match result {
                    Some(before) => arena.mk_and(before, expr),
                    None => expr,
                });
            }
        }
        result.unwrap_or_else(|| arena.intern(ExprNode::ConstBool(true)))
    }
}

// ============================================================================
// Sources
// ============================================================================

/// Unified pipeline struct. `plan` is private, so callers cannot mutate it or strip a handle's mandatory scope.
/// `Out` is the element type (the entity, or a projected pair); `Dest` is the container the
/// destination asks for (`Vec`, `Option`, `HashMap`), left as `()` until then.
pub struct Query<S: LinqSource, Out, Dest = (), Mode = WholeRow, I = S> {
    pub(crate) source: I,
    pub(crate) plan: Plan<S::Entity, Out, Mode>,
    _marker: PhantomData<fn() -> (Out, Dest)>,
}

impl<S: LinqSource, Out, Dest, M> Query<S, Out, Dest, M> {
    pub(crate) fn start(source: S, plan: Plan<S::Entity, Out, M>) -> Self {
        Self::from_input(source, plan)
    }
}

impl<S: LinqSource, Out, M> Query<S, Out, (), M> {
    /// Save a reusable plan. The stages are shared until an edit and scopes stay on the handle.
    pub fn plan(&self) -> Plan<S::Entity, Out, M> {
        self.plan.clone()
    }
}

impl<S: LinqSource, Out, Dest, M, I: QueryInput<S>> Query<S, Out, Dest, M, I> {
    /// Resolves the input graph for execution and returns its remaining output stages.
    pub fn into_parts(self) -> (S, Plan<S::Entity, Out, M>) {
        (self.source.resolve(), self.plan)
    }

    #[doc(hidden)]
    pub fn from_input(source: I, plan: Plan<S::Entity, Out, M>) -> Self {
        Query {
            source,
            plan,
            _marker: PhantomData,
        }
    }

    pub fn skip(self, n: usize) -> Query<S, Out, Dest, M::Staged, I>
    where
        M: StagedMode,
    {
        Query::from_input(self.source, self.plan.skip(n))
    }

    pub fn take(self, n: usize) -> Query<S, Out, Dest, M::Staged, I>
    where
        M: StagedMode,
    {
        Query::from_input(self.source, self.plan.take(n))
    }

    pub fn take_opt(self, count: Option<usize>) -> Query<S, Out, Dest, M::Staged, I>
    where
        M: StagedMode,
    {
        Query::from_input(self.source, self.plan.take_opt(count))
    }

    pub fn skip_opt(self, count: Option<usize>) -> Query<S, Out, Dest, M::Staged, I>
    where
        M: StagedMode,
    {
        Query::from_input(self.source, self.plan.skip_opt(count))
    }

}

pub trait LinqSource: Sized {
    type Entity: Queryable;

    /// Execute a complete question using this source's native terminal.
    fn run<K: crate::question::Answer<Self>>(self, question: &crate::Question<Self::Entity, K>) -> K::Output {
        question.clone().execute(self)
    }

    /// Deliver a terminal answer through the ordinary watcher. No work until run.
    fn observe<'a, K, M>(self, question: &crate::Question<Self::Entity, K>)
        -> crate::watch::Observation<'a, crate::question::Single<Self, K, M>,
            <K::Output as crate::question::Response<M>>::Value>
    where K: crate::question::Answer<Self>, K::Output: crate::question::Response<M> {
        crate::watch::Observation::new(crate::question::Single::new(self, question.clone()))
    }

    fn query<Dest, R, F>(self, f: F) -> Query<Self, Self::Entity, Dest>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
    {
        Query::start(self, Plan::new().query(f))
    }

    /// Starts a query, returning capture refusal before any terminal runs.
    fn try_query<Dest, R, F>(self, f: F) -> Result<Query<Self, Self::Entity, Dest>, CaptureError>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
    {
        Ok(Query::start(self, Plan::new().try_query(f)?))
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

    fn distinct<NextDest>(self) -> Query<Self, Self::Entity, NextDest, Projected> {
        Query::start(self, Plan::new().distinct())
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

    fn all(self) -> Query<Self, Self::Entity, Vec<Self::Entity>> {
        Query::start(self, Plan::new())
    }

    fn one(self) -> Query<Self, Self::Entity, Option<Self::Entity>> {
        Query::start(self, Plan::new())
    }
}


impl<S: LinqSource, O: Queryable, Dest, M, I: QueryInput<S>> Query<S, O, Dest, M, I> {
    /// Appends an ordered `Filter` stage. Takes an unadorned closure or `q!(|p| ..)`.
    pub fn query<R, F>(mut self, f: F) -> Self
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        self.plan = self.plan.query(f);
        self
    }

    /// Appends a predicate, returning capture refusal before any terminal runs.
    pub fn try_query<R, F>(mut self, f: F) -> Result<Self, CaptureError>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        self.plan = self.plan.try_query(f)?;
        Ok(self)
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
    pub fn or<R, F>(self, f: F) -> Self
    where R: IntoFilter<O>, F: Fn(&O::Proxy) -> R,
    {
        self.try_or(f).expect("or cannot cross a stage barrier")
    }

    pub fn try_or<R, F>(mut self, f: F) -> Result<Self, PlanAlgebraError>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        if self.plan.capture_error().is_some() { return Ok(self); }
        let start = self.plan.projection_start();
        if self.plan.stages()[start..].last().is_some_and(|stage| !matches!(stage, LogicalStage::Filter(_))) {
            return Err(PlanAlgebraError::TrailingStageBarrier);
        }
        let Ok(rhs) = self.plan.predicate(f) else { return Ok(self) };
        let plan = self.plan.logical.data_mut();
        let start = plan.projection_start;
        match plan.stages[start..].last_mut() {
            Some(LogicalStage::Filter(prev)) => {
                let disj = plan.arena.mk_or(*prev, rhs);
                *prev = disj;
            }
            None => {
                plan.stages.push(LogicalStage::Filter(rhs));
            }
            Some(_) => unreachable!("stage checked before capture"),
        }
        plan.refresh_mask();
        Ok(self)
    }

    pub fn unless<R, F>(mut self, f: F) -> Self
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        let Ok(e) = self.plan.predicate(f) else { return self };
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
    pub fn order_by<K, F>(self, f: F) -> Query<S, O, Dest, M::Staged, I>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
    {
        Query::from_input(self.source, self.plan.order_by(f))
    }
}

impl<S: LinqSource, O: Queryable, M, I: QueryInput<S>> Query<S, O, (), M, I> {
    pub fn select<P, NextDest, F>(self, f: F) -> Query<S, P::Out, NextDest, Projected, I>
    where P: IntoSelect<O>, F: Fn(&O::Proxy) -> P {
        Query::from_input(self.source, self.plan.select(f))
    }

    pub fn distinct<NextDest>(self) -> Query<S, O, NextDest, Projected, I> {
        Query::from_input(self.source, self.plan.distinct())
    }
}
impl<S: LinqSource, O: Queryable, Dest, M, I: QueryInput<S>> Query<S, O, Dest, M, I> {
    pub fn apply<N, Next: ComposeMode<M>>(
        self,
        spec: &Plan<O, N, Next>,
    ) -> Query<S, N, Dest, Next::Output, I> {
        Query::from_input(self.source, self.plan.then(spec))
    }

    pub fn apply_if<Next: ComposeMode<M, Output = M>>(
        mut self,
        condition: bool,
        spec: &Plan<O, O, Next>,
    ) -> Self {
        self.plan = self.plan.apply_if(condition, spec);
        self
    }

    pub fn apply_when_some<V, Next: ComposeMode<M, Output = M>>(
        mut self,
        value: Option<V>,
        spec: impl FnOnce(V) -> Plan<O, O, Next>,
    ) -> Self {
        self.plan = self.plan.apply_when_some(value, spec);
        self
    }

}

// --- Generic pins on `Dest = ()` ---
impl<S: LinqSource, Out, M, I: QueryInput<S>> Query<S, Out, (), M, I> {
    pub fn all(self) -> Query<S, Out, Vec<Out>, M, I> {
        Query::from_input(self.source, self.plan)
    }
    pub fn one(self) -> Query<S, Out, Option<Out>, M, I> {
        Query::from_input(self.source, self.plan)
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

    /// Count the entire source using the same terminal as a filtered query.
    fn count(self) -> Self::Count {
        self.run_count(Plan::new().logical)
    }

    /// Does this source have at least one row?
    fn exists(self) -> Self::Exists {
        self.run_exists(Plan::new().logical)
    }
}

impl<S: Terminals, Out, M, I: QueryInput<S>> Query<S, Out, (), M, I> {
    /// Number of rows the pipeline yields (after its `skip`/`take` windows).
    pub fn count(self) -> S::Count {
        self.plan.count().execute(self.source.resolve())
    }
    /// Whether the pipeline yields at least one row.
    pub fn exists(self) -> S::Exists {
        self.plan.exists().execute(self.source.resolve())
    }
}

// ============================================================================
// Bounded cardinality decisions
// ============================================================================

impl<S: CardinalitySource, Out, M, I: QueryInput<S>> Query<S, Out, (), M, I> {
    /// Whether at least `n` rows qualify after the query's stages.
    /// A zero threshold succeeds without reading the source.
    pub fn at_least(self, n: usize) -> S::Decision {
        self.plan.at_least(n).execute(self.source.resolve())
    }

    /// Whether exactly one row qualifies after the query's stages.
    /// Equal projected values still count as separate rows.
    pub fn is_unique(self) -> S::Decision {
        self.plan.is_unique().execute(self.source.resolve())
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

/// A boxed `'a` future that is `Send` across threads.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Concrete destination-preserving future returned by [`Query::into_future`].
/// Keeping `Dest` as a direct type parameter (rather than behind an associated type on `Dest`)
/// allows `let rows: Vec<_> = db.query(..).await?` to back-propagate `Dest` across `.await`.
pub struct CollectFuture<F, Out, Dest> {
    fut: F,
    map: fn(Vec<Out>) -> Dest,
}

impl<F, Out, E, Dest> Future for CollectFuture<F, Out, Dest>
where
    F: Future<Output = Result<Vec<Out>, E>>,
{
    type Output = Result<Dest, E>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let map = self.map;
        let inner = unsafe { self.map_unchecked_mut(|s| &mut s.fut) };
        inner.poll(cx).map(|res| res.map(map))
    }
}

/// Fallibly maps the `Ok` value of a `Result`-producing [`Future`] without an extra heap box.
pub struct TryMapFuture<F, Map> {
    fut: F,
    map: Option<Map>,
}

impl<F, Map> TryMapFuture<F, Map> {
    pub fn new(fut: F, map: Map) -> Self {
        Self {
            fut,
            map: Some(map),
        }
    }
}

impl<F, T, E, Dest, Map> Future for TryMapFuture<F, Map>
where
    F: Future<Output = Result<T, E>>,
    Map: FnOnce(T) -> Result<Dest, E>,
{
    type Output = Result<Dest, E>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        match unsafe { std::pin::Pin::new_unchecked(&mut this.fut) }.poll(cx) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(Err(err)) => {
                this.map = None;
                std::task::Poll::Ready(Err(err))
            }
            std::task::Poll::Ready(Ok(val)) => {
                let map = this
                    .map
                    .take()
                    .expect("TryMapFuture polled after completion");
                std::task::Poll::Ready(map(val))
            }
        }
    }
}

/// Zero-allocation immediate future wrapping a synchronous [`Executor`] fetch.
pub struct SyncFetchFuture<S: LinqSource, Out> {
    state: Option<(S, LogicalPlan<S::Entity>, Fetch)>,
    _out: PhantomData<fn() -> Out>,
}

impl<S: LinqSource, Out> SyncFetchFuture<S, Out> {
    pub fn new(source: S, plan: LogicalPlan<S::Entity>, fetch: Fetch) -> Self {
        Self {
            state: Some((source, plan, fetch)),
            _out: PhantomData,
        }
    }
}

impl<S: Executor, Out: FromRow> Future for SyncFetchFuture<S, Out> {
    type Output = Result<Vec<Out>, S::Error>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        let (source, plan, fetch) = this
            .state
            .take()
            .expect("SyncFetchFuture polled after completion");
        std::task::Poll::Ready(source.fetch(&plan, fetch))
    }
}

/// A source that is handed a finished plan and runs it itself, somewhere this crate knows
/// nothing about, and may fail. This is the whole of what `linqr` asks of a synchronous source:
/// how the plan is carried out, and what its errors mean, are the source's own business.
pub trait Executor: LinqSource {
    type Error;
    /// The rows of `plan`, or its projection if it has one, decoded as `Out`.
    fn fetch<Out: FromRow>(&self, plan: &LogicalPlan<Self::Entity>, fetch: Fetch) -> Result<Vec<Out>, Self::Error>;
    fn count(&self, plan: &LogicalPlan<Self::Entity>) -> Result<usize, Self::Error>;
    fn exists(&self, plan: &LogicalPlan<Self::Entity>) -> Result<bool, Self::Error>;
}

/// An asynchronous source that executes a finished plan and resolves without blocking the caller's executor.
pub trait AsyncExecutor: LinqSource {
    type Error;
    type FetchFuture<Out: FromRow>: Future<Output = Result<Vec<Out>, Self::Error>> + Send;
    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<Self::Entity>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out>;
}

/// A container such a query can be awaited into. Implemented for `Vec`, `Option`, sets and maps
/// only: scalars go through `.count()` / `.exists()`.
#[diagnostic::on_unimplemented(
    message = "a query cannot be awaited into `{Self}`",
    note = "await into `Vec<_>`, `Option<_>` or `HashMap<_, _>`; for a row count or an existence check call `.count()` or `.exists()`"
)]
pub trait Collect<Out>: Sized {
    const FETCH: Fetch = Fetch::All;
    fn from_vec(rows: Vec<Out>) -> Self;
    fn collect<S: Executor>(source: &S, plan: &LogicalPlan<S::Entity>) -> Result<Self, S::Error>
    where
        Out: FromRow,
    {
        source.fetch(plan, Self::FETCH).map(Self::from_vec)
    }
}

impl<Out> Collect<Out> for Vec<Out> {
    fn from_vec(rows: Vec<Out>) -> Self {
        rows
    }
}
impl<Out> Collect<Out> for Option<Out> {
    const FETCH: Fetch = Fetch::First;
    fn from_vec(rows: Vec<Out>) -> Self {
        rows.into_iter().next()
    }
}
/// Every other container is "all rows, collected".
macro_rules! collect_all {
    ($(impl[$($g:tt)*] $out:ty => $dest:ty;)+) => {$(
        impl<$($g)*> Collect<$out> for $dest {
            fn from_vec(rows: Vec<$out>) -> Self {
                rows.into_iter().collect()
            }
        }
    )+};
}
collect_all! {
    impl[Out] Out => VecDeque<Out>;
    impl[Out: Eq + Hash, H: BuildHasher + Default] Out => HashSet<Out, H>;
    impl[Out: Ord] Out => BTreeSet<Out>;
    impl[K: Eq + Hash, V, H: BuildHasher + Default] (K, V) => HashMap<K, V, H>;
    impl[K: Ord, V] (K, V) => BTreeMap<K, V>;
}

/// `let rows: Vec<_> = db.query(..).await?`.
impl<S, Out, Dest, M, I: QueryInput<S>> IntoFuture for Query<S, Out, Dest, M, I>
where
    S: AsyncExecutor,
    Out: FromRow,
    Dest: Collect<Out> + Send,
{
    type Output = Result<Dest, S::Error>;
    type IntoFuture = CollectFuture<S::FetchFuture<Out>, Out, Dest>;

    fn into_future(self) -> Self::IntoFuture {
        let (source, plan) = self.into_parts();
        CollectFuture {
            fut: source.fetch_async::<Out>(plan.logical, Dest::FETCH),
            map: Dest::from_vec,
        }
    }
}

/// Blocking terminals: `store.query(..).to_vec()?`.
impl<S: Executor, Out: FromRow, M, I: QueryInput<S>> Query<S, Out, (), M, I> {
    pub fn to_vec(self) -> Result<Vec<Out>, S::Error> {
        Vec::collect(&self.source.resolve(), &self.plan)
    }
    pub fn first(self) -> Result<Option<Out>, S::Error> {
        Option::collect(&self.source.resolve(), &self.plan)
    }
    pub fn collect_into<Dest: Collect<Out>>(self) -> Result<Dest, S::Error> {
        Dest::collect(&self.source.resolve(), &self.plan)
    }
}
