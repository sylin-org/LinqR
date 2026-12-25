//! Build queries over a [`LinqSource`] and read answers directly or with [`Rows`](crate::Rows).
//!
//! A [`Query`] combines a source with the relational stages the caller has composed.
//! [`Executor`] and [`AsyncExecutor`] describe how sources execute finished plans.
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
//! * `rule.test()` lends a captured predicate. It shares the original plan at the source
//!   and imports the expression when it forms part of another condition.
//!
//! The argument has to be bounded by `Fn` directly. rustc only gives an untyped `|p|` its
//! parameter type when the expected type carries an `Fn*` bound it can read the signature from;
//! it does not look through a user trait (`A: IntoFilter<T>` with one impl for closures and one
//! for a `q!` value leaves `p` untyped and `p.available` fails with E0282; see
//! `core/linqr/tests/ui/naive_arg_trait_loses_closure_inference.rs`). Putting the polymorphism on the return
//! type keeps the `Fn` bound, so `|p| p.available && p.price >= min` needs no annotation.

use crate::capture::*;
use crate::entity::HasKey;
use crate::exec::{AllOp, Answer, AnswerOf, CollectOp, FirstOp, KeyArg, SeekOp};
use crate::explicit::{Ex, ExShape, ExSortKeys, Q, run_explicit};
use crate::ir::*;
use crate::join::QueryInput;
use crate::question::{Cardinality, Exists, Measures, NotExists, Question, RowCount};
use crate::seek::Cursor;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Display;
use std::future::Future;
use std::hash::{BuildHasher, Hash};
use std::marker::PhantomData;

impl<T: ColumnType> Val<T> {
    pub fn asc(self) -> SortSpec {
        SortSpec {
            expr: self.id(),
            dir: SortDir::Asc,
        }
    }
    pub fn desc(self) -> SortSpec {
        SortSpec {
            expr: self.id(),
            dir: SortDir::Desc,
        }
    }
}

// A slot can be a symbolic expression, a native flag, or a captured enum literal.
// The decision diagram reduces each slot separately, including conditional keys.

/// Direction for a sort key, including fields of non-Copy enums.
pub trait SortDirection: Leaf {
    fn desc(&self) -> DirectedKey {
        DirectedKey(self.term(), SortDir::Desc)
    }
    fn asc(&self) -> DirectedKey {
        DirectedKey(self.term(), SortDir::Asc)
    }
}
impl<T: Leaf> SortDirection for T {}
pub struct DirectedKey(LeafTerm, SortDir);
impl SingleSortKey for DirectedKey {
    fn key(&self) -> (LeafTerm, SortDir) {
        (self.0, self.1)
    }
}

pub trait SingleSortKey {
    fn key(&self) -> (LeafTerm, SortDir);
}
impl<L: Leaf> SingleSortKey for L {
    fn key(&self) -> (LeafTerm, SortDir) {
        (self.term(), SortDir::Asc)
    }
}
impl<L: Leaf> SingleSortKey for (L, SortDir) {
    fn key(&self) -> (LeafTerm, SortDir) {
        (self.0.term(), self.1)
    }
}
impl SingleSortKey for SortSpec {
    fn key(&self) -> (LeafTerm, SortDir) {
        (LeafTerm::Expr(self.expr), self.dir)
    }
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
    fn keys(&self) -> Vec<(LeafTerm, SortDir)> {
        vec![self.key()]
    }
    fn visit(&self, sink: &mut dyn FnMut(LeafTerm, SortDir)) {
        let (term, dir) = self.key();
        sink(term, dir);
    }
}
macro_rules! tuple_sort_keys {
    ($n:expr; $($k:ident . $i:tt),+) => {
        impl<$($k: SingleSortKey),+> IntoSortKeys for ($($k,)+) {
            const ARITY: usize = $n;
            fn keys(&self) -> Vec<(LeafTerm, SortDir)> {
                vec![$(self.$i.key()),+]
            }
            fn visit(&self, sink: &mut dyn FnMut(LeafTerm, SortDir)) {
                $(
                    let (term, dir) = self.$i.key();
                    sink(term, dir);
                )+
            }
        }
    };
}
tuple_sort_keys!(1; K1.0);
tuple_sort_keys!(2; K1.0, K2.1);
tuple_sort_keys!(3; K1.0, K2.1, K3.2);
tuple_sort_keys!(4; K1.0, K2.1, K3.2, K4.3);
tuple_sort_keys!(5; K1.0, K2.1, K3.2, K4.3, K5.4);
tuple_sort_keys!(6; K1.0, K2.1, K3.2, K4.3, K5.4, K6.5);
tuple_sort_keys!(7; K1.0, K2.1, K3.2, K4.3, K5.4, K6.5, K7.6);
tuple_sort_keys!(8; K1.0, K2.1, K3.2, K4.3, K5.4, K6.5, K7.6, K8.7);

/// What an unadorned projection closure returns: one leaf, a tuple of up to eight, or a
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
    fn terms(&self) -> Vec<LeafTerm> {
        vec![self.term()]
    }
    fn visit(&self, sink: &mut dyn FnMut(LeafTerm)) {
        sink(self.term())
    }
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
tuple_select_shape!(7; A.0, B.1, C.2, D.3, E.4, F.5, G.6);
tuple_select_shape!(8; A.0, B.1, C.2, D.3, E.4, F.5, G.6, H.7);

// ============================================================================
// Frontend traits: implemented by closure return types (see module docs)
// ============================================================================

/// A predicate may return a Rust boolean, a boolean column, or an explicit `q!` expression.
#[diagnostic::on_unimplemented(
    message = "a filter closure must return `bool`, or be written with `q!(|p| ..)`; this one returns `{Self}`"
)]
pub trait IntoFilter<T: Queryable>: Sized {
    /// True when `start` returns a pre-built `Rule<T>` directly without calling `filter_by`.
    #[doc(hidden)]
    const SHAREABLE: bool = false;
    #[doc(hidden)]
    fn start(f: impl Fn(&T::Proxy) -> Self) -> Rule<T> {
        Rule::empty().filter_by(f)
    }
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
    fn explicit<V: ExShape>(out: V, ctx: &crate::explicit::Capture) -> Self {
        if let Some(expr) = out.pending(ctx) {
            return Self::Known(expr);
        }
        let mut arena = ctx.take_arena();
        let id = out.first(&mut arena);
        Self::Built(arena, id)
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
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        initial_scalar::<T, _, _>(f)
    }
    fn lower<F: Fn(&T::Proxy) -> bool>(arena: &mut PlanArena, f: F) -> ExprId {
        capture_predicate::<T, F>(arena, f)
    }
}
impl<T: Queryable> IntoFilter<T> for Val<bool> {
    const DIRECT_FLAG: bool = true;
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        initial_scalar::<T, _, _>(f)
    }
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId {
        <Self as IntoSelect<T>>::lower(arena, f)[0]
    }
}
impl<T: Queryable> IntoFilter<T> for Q<Ex<bool>> {
    fn initial<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        crate::explicit::initial::<T, _, _>(f, Initial::explicit)
    }
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> ExprId {
        run_explicit::<T, _, _>(arena, f, Ex::resolve)
    }
}

/// What an ordering closure may return: proxy-field keys (unadorned closure) or `Q<keys>` (`q!`).
/// Keys inside one tuple are primary-to-secondary, left to right.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a sort key: return a column, `(column, SortDir)`, or a tuple of up to eight of those"
)]
pub trait IntoOrder<T: Queryable>: Sized {
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<SortSpec>;
}
impl<T: Queryable, K: IntoSortKeys> IntoOrder<T> for K {
    fn lower<F: Fn(&T::Proxy) -> K>(arena: &mut PlanArena, f: F) -> Vec<SortSpec> {
        // Directions are plain Rust values in the key; they must be the same on every path.
        let mut dirs = Vec::<SortDir>::with_capacity(K::ARITY);
        let exprs = capture_values::<T, K, F, _>(arena, K::ARITY, f, |k, sink| {
            let mut inconsistent = false;
            let (first, mut i) = (dirs.is_empty(), 0);
            k.visit(&mut |term, dir| {
                if first {
                    dirs.push(dir);
                } else if dirs.get(i) != Some(&dir) {
                    inconsistent = true;
                }
                i += 1;
                sink(term);
            });
            if inconsistent {
                Err(CaptureError::RowDependentDirection)
            } else {
                Ok(())
            }
        });
        exprs
            .into_iter()
            .zip(dirs)
            .map(|(expr, dir)| SortSpec { expr, dir })
            .collect()
    }
}
impl<T: Queryable, K: ExSortKeys> IntoOrder<T> for Q<K> {
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<SortSpec> {
        run_explicit::<T, _, _>(arena, f, ExSortKeys::specs)
    }
}

/// What a projection closure may return: a `SelectShape` (unadorned closure) or `Q<shape>` (`q!`).
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a projection: return one column expression, a tuple of up to eight, or a `#[derive(Projection)]` struct literal (`NameProj {{ .. }}`)"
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
        if P::ARITY == 1 {
            initial_scalar::<T, _, _>(f)
        } else {
            Initial::Original(f)
        }
    }
    fn lower<F: Fn(&T::Proxy) -> P>(arena: &mut PlanArena, f: F) -> Vec<ExprId> {
        lower_selector::<T, P>(arena, f)
    }
}
pub(crate) fn lower_selector<T: Queryable, P: SelectShape>(
    arena: &mut PlanArena,
    f: impl Fn(&T::Proxy) -> P,
) -> Vec<ExprId> {
    capture_values::<T, P, _, _>(arena, P::ARITY, f, |p, sink| {
        p.visit(sink);
        Ok(())
    })
}
impl<T: Queryable, V: ExShape> IntoSelect<T> for Q<V> {
    fn capture_selector<F: Fn(&T::Proxy) -> Self>(f: F) -> Initial<F> {
        crate::explicit::initial::<T, _, _>(f, Initial::explicit)
    }
    type Out = V::Out;
    fn lower<F: Fn(&T::Proxy) -> Self>(arena: &mut PlanArena, f: F) -> Vec<ExprId> {
        run_explicit::<T, _, _>(arena, f, |out, a| out.ids(a))
    }
}

// ============================================================================
// Detached plan builder
// ============================================================================

/// Adding a sort or window transitions a pure `Predicate` into a `WholeRow` pipeline while
/// preserving `WholeRow` and `Projected` as themselves.
#[doc(hidden)]
pub trait StagedMode {
    type Staged: StagedMode<Staged = Self::Staged>;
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
    fn window(mut self, stage: Option<LogicalStage>) -> Plan<T, Out, M::Staged> {
        if let Some(stage) = stage {
            self.logical.data_mut().stages.push(stage);
        }
        Plan::from_logical(self.logical)
    }

    /// Skip this many rows. An absent count leaves the plan unchanged.
    pub fn skip(&self, n: impl Into<Option<usize>>) -> Plan<T, Out, M::Staged> {
        self.clone().window(n.into().map(LogicalStage::Skip))
    }

    /// Limit the result. `None` leaves the plan unchanged. Zero selects no rows.
    pub fn take(&self, n: impl Into<Option<usize>>) -> Plan<T, Out, M::Staged> {
        self.clone().window(n.into().map(LogicalStage::Take))
    }
}

impl<T: Queryable, Out: Queryable, M> Plan<T, Out, M> {
    /// Deduplicates surviving rows across all current output columns using two-valued `Scalar`
    /// equality (`None == None`, `-0.0 == 0.0`, normalized `Decimal`).
    pub fn distinct(&self) -> Plan<T, Out, Projected> {
        self.clone().deduplicate()
    }

    fn deduplicate(mut self) -> Plan<T, Out, Projected> {
        if self.capture_error().is_some() {
            return Plan::from_logical(self.logical);
        }
        let data = self.logical.data_mut();
        let keys: Vec<ExprId> = if data.projections.is_empty() {
            (0..T::LEAVES)
                .map(|i| data.arena.intern(ExprNode::Field(FieldId(i as u16))))
                .collect()
        } else {
            data.projections.clone()
        };
        let slots: Vec<crate::ir::GroupSlot> =
            (0..keys.len()).map(crate::ir::GroupSlot::Key).collect();
        crate::group::append_slots(&mut self.logical, keys, slots, true);
        Plan::from_logical(self.logical)
    }

    // The arena retains the first refusal for the terminal. A later operation
    // cannot probe its closure or install a stage built from a refused value.
    pub(crate) fn capture<V>(
        &mut self,
        build: impl FnOnce(&mut PlanArena) -> V,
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
            map(value, &mut |id| {
                plan.arena
                    .import_mapped(&output, id, FieldMap::Projection(&plan.projections))
            })
        };
        self.logical.prepare()?;
        Ok(result)
    }

    fn predicate<R: IntoFilter<Out>, F: Fn(&Out::Proxy) -> R>(
        &mut self,
        f: F,
    ) -> Result<ExprId, CaptureError> {
        self.capture_expr(|a| R::lower(a, f))
    }
    fn capture_expr(
        &mut self,
        build: impl FnOnce(&mut PlanArena) -> ExprId,
    ) -> Result<ExprId, CaptureError> {
        self.capture(build, |id, map| map(id))
    }
    fn selection<P: IntoSelect<Out>, F: Fn(&Out::Proxy) -> P>(
        &mut self,
        f: F,
    ) -> Result<Vec<ExprId>, CaptureError> {
        self.capture(
            |a| P::lower(a, f),
            |ids, map| ids.into_iter().map(map).collect(),
        )
    }

    /// A saved filter often already names the measured column. Capture the selector separately
    /// so a read-only aggregate can keep sharing the filter's arena and bound operations.
    pub(crate) fn measure<P: IntoSelect<Out>, F: Fn(&Out::Proxy) -> P>(
        &mut self,
        f: F,
    ) -> MeasureExpr {
        if let Some(error) = self.capture_error() {
            return MeasureExpr::Expression(self.logical.data_mut().arena.refuse(error));
        }
        let map_field = |plan: &Self, field: FieldId| {
            if plan.projections().is_empty() {
                MeasureExpr::SourceField(field)
            } else {
                MeasureExpr::Expression(plan.projections()[field.0 as usize])
            }
        };
        let (selector, id) = match P::capture_selector(f) {
            Initial::Known(KnownExpr::Field(field)) => return map_field(self, field),
            Initial::Known(expr) => {
                let mut arena = PlanArena::for_schema(Out::schema());
                let id = expr.lower(&mut arena);
                (arena, id)
            }
            Initial::Original(f)
                if !self.logical.is_shared() && self.logical.known_filter().is_none() =>
            {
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
        MeasureExpr::Expression(data.arena.import_mapped(
            &selector,
            id,
            FieldMap::Projection(&data.projections),
        ))
    }
    pub fn select<P: IntoSelect<Out>>(
        &self,
        f: impl Fn(&Out::Proxy) -> P,
    ) -> Plan<T, P::Out, Projected> {
        self.clone().project(f)
    }

    fn project<P: IntoSelect<Out>>(
        mut self,
        f: impl Fn(&Out::Proxy) -> P,
    ) -> Plan<T, P::Out, Projected> {
        let Ok(projections) = self.selection(f) else {
            return Plan::from_logical(self.logical);
        };
        let plan = self.logical.data_mut();
        plan.projections = projections;
        Plan::from_logical(self.logical)
    }
    pub fn query<R: IntoFilter<Out>>(&self, f: impl Fn(&Out::Proxy) -> R) -> Self {
        self.clone().filter_by(f)
    }

    fn filter_by<R: IntoFilter<Out>>(mut self, f: impl Fn(&Out::Proxy) -> R) -> Self {
        let e = if self.logical.is_empty_plan()
            && std::any::TypeId::of::<T>() == std::any::TypeId::of::<Out>()
        {
            if R::SHAREABLE {
                let mut shared = Some(R::start(f));
                if let Some(rule) =
                    (&mut shared as &mut dyn std::any::Any).downcast_mut::<Option<Rule<T>>>()
                {
                    return Plan::from_logical(rule.take().unwrap().logical);
                }
                unreachable!("matching TypeId guarantees Rule<T>")
            }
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
        self.with_filter(e)
    }

    // Key equality is an ordinary conjunctive predicate over the current output schema.
    pub(crate) fn filter_key(mut self, values: Vec<Scalar>) -> Self
    where
        Out: HasKey,
    {
        if self.logical.is_empty_plan()
            && Out::KEY_FIELDS.len() == 1
            && values.len() == 1
            && let Some(known) =
                crate::ir::KnownExpr::integer(Out::KEY_FIELDS[0], CmpOp::Eq, &values[0])
        {
            return Plan::from_logical(LogicalPlan::from_known_filter(known));
        }
        let key = self.capture_expr(|arena| {
            let mut acc = None;
            for (&fid, value) in Out::KEY_FIELDS.iter().zip(values) {
                let field = arena.intern(ExprNode::Field(fid));
                let eq = arena.compare_literal(CmpOp::Eq, field, value);
                acc = Some(match acc {
                    None => eq,
                    Some(prev) => arena.mk_and(prev, eq),
                });
            }
            acc.unwrap_or_else(|| arena.intern(ExprNode::ConstBool(true)))
        });
        self.with_filter(key)
    }

    fn with_filter(mut self, predicate: Result<ExprId, CaptureError>) -> Self {
        let Ok(expr) = predicate else { return self };
        let plan = self.logical.data_mut();
        plan.stages.push(LogicalStage::Filter(expr));
        self
    }
    /// Adds a predicate, returning capture refusal before the plan can be bound.
    pub fn try_query<R: IntoFilter<Out>>(
        &self,
        f: impl Fn(&Out::Proxy) -> R,
    ) -> Result<Self, CaptureError> {
        self.query(f).checked()
    }

    pub(crate) fn checked(self) -> Result<Self, CaptureError> {
        match self.capture_error() {
            Some(error) => Err(error),
            None => Ok(self),
        }
    }
    /// Appends the two-valued negation of `f` as an ordered `Filter` stage.
    pub fn unless<R: IntoFilter<Out>>(&self, f: impl Fn(&Out::Proxy) -> R) -> Self {
        self.clone().exclude(f)
    }

    fn exclude<R: IntoFilter<Out>>(mut self, f: impl Fn(&Out::Proxy) -> R) -> Self {
        let Ok(e) = self.predicate(f) else {
            return self;
        };
        let neg = self.logical.data_mut().arena.mk_negated(e);
        self.with_filter(Ok(neg))
    }
    pub fn order_by<K: IntoOrder<Out>>(
        &self,
        f: impl Fn(&Out::Proxy) -> K,
    ) -> Plan<T, Out, M::Staged>
    where
        M: StagedMode,
    {
        self.clone().sort(f)
    }

    pub(crate) fn sort<K: IntoOrder<Out>>(
        mut self,
        f: impl Fn(&Out::Proxy) -> K,
    ) -> Plan<T, Out, M::Staged>
    where
        M: StagedMode,
    {
        let keys = self.capture(
            |a| K::lower(a, f),
            |mut keys, map| {
                for key in &mut keys {
                    key.expr = map(key.expr);
                }
                keys
            },
        );
        let Ok(keys) = keys else {
            return Plan::from_logical(self.logical);
        };
        let plan = self.logical.data_mut();
        plan.stages.push(LogicalStage::Sort(keys));
        Plan::from_logical(self.logical)
    }
}
impl<T: Queryable, O, M: StagedMode> Plan<T, O, M> {
    /// Bind a saved rule or pipeline to a source.
    pub fn on<S: LinqSource<Entity = T>>(&self, source: S) -> Query<S, O, M::Staged> {
        Query::start(source, Plan::from_logical(self.logical.clone()))
    }
}

/// A filter-only suffix keeps the incoming row ownership. A new projection yields values.
#[doc(hidden)]
pub trait ComposeMode<Previous> {
    type Output;
}
impl<M> ComposeMode<M> for Predicate {
    type Output = M;
}
impl ComposeMode<Predicate> for WholeRow {
    type Output = WholeRow;
}
impl ComposeMode<WholeRow> for WholeRow {
    type Output = WholeRow;
}
impl ComposeMode<Projected> for WholeRow {
    type Output = Projected;
}
impl<M> ComposeMode<M> for Projected {
    type Output = Projected;
}

impl<T: Queryable, O: Queryable, M> Plan<T, O, M> {
    /// Appends a specification written against the current output type.
    pub fn then<N, Next: ComposeMode<M>>(
        &self,
        other: &Plan<O, N, Next>,
    ) -> Plan<T, N, Next::Output> {
        Plan::from_logical(self.clone().append_logical(other))
    }
}

/// A condition could not be formed from the supplied expression or stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanAlgebraError {
    Capture(CaptureError),
    ExpectedFilterOnly,
    ExpectedBooleanExpression,
}

impl std::fmt::Display for PlanAlgebraError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capture(error) => std::fmt::Display::fmt(error, f),
            Self::ExpectedFilterOnly => f.write_str("set composition requires a filter-only plan"),
            Self::ExpectedBooleanExpression => {
                f.write_str("a filter requires a Boolean expression in its own arena")
            }
        }
    }
}
impl std::error::Error for PlanAlgebraError {}

impl<T: Queryable> TryFrom<Plan<T>> for Rule<T> {
    type Error = PlanAlgebraError;
    fn try_from(plan: Plan<T>) -> Result<Self, Self::Error> {
        Self::try_from(plan.logical)
    }
}

impl<T: Queryable> TryFrom<LogicalPlan<T>> for Rule<T> {
    type Error = PlanAlgebraError;
    fn try_from(logical: LogicalPlan<T>) -> Result<Self, Self::Error> {
        if !logical.is_filter_only() {
            return Err(PlanAlgebraError::ExpectedFilterOnly);
        }
        Ok(Plan::from_logical(logical))
    }
}

impl<T: Queryable> Rule<T> {
    /// Build a predicate over this schema. Handles cannot be transferred between builds.
    ///
    /// ```compile_fail,E0521
    /// use linqr::ir::{ExprNode, Rule};
    /// let _ = Rule::<i64>::try_from_expr(|outer| {
    ///     let foreign = outer.intern(ExprNode::ConstBool(true));
    ///     let _ = Rule::<i64>::try_from_expr(|inner| {
    ///         let _local = inner.intern(ExprNode::ConstBool(false));
    ///         foreign
    ///     });
    ///     foreign
    /// });
    /// ```
    pub fn try_from_expr(
        build: impl for<'id> FnOnce(&mut PredicateBuilder<'id>) -> PredicateExpr<'id>,
    ) -> Result<Self, PlanAlgebraError> {
        Self::try_build(|arena| Ok(build(arena)))
    }

    /// A fallible adapter can return its own translation errors directly.
    /// If the arena refused an operation, that refusal takes precedence over
    /// any later error the adapter reports while handling a placeholder.
    pub fn try_build<E: From<PlanAlgebraError>>(
        build: impl for<'id> FnOnce(&mut PredicateBuilder<'id>) -> Result<PredicateExpr<'id>, E>,
    ) -> Result<Self, E> {
        Self::from_arena(|arena| arena.predicate(build))
    }

    pub(crate) fn from_arena<E: From<PlanAlgebraError>>(
        build: impl FnOnce(&mut PlanArena) -> Result<ExprId, E>,
    ) -> Result<Self, E> {
        let mut result = Self::empty();
        let data = result.logical.data_mut();
        let built = build(&mut data.arena);
        if let Some(error) = data.arena.capture_error() {
            return Err(PlanAlgebraError::Capture(error).into());
        }
        let expr = built?;
        if data.arena.ty(expr) != ValueType::BOOL {
            return Err(PlanAlgebraError::ExpectedBooleanExpression.into());
        }
        data.stages.push(LogicalStage::Filter(expr));
        Ok(result)
    }

    /// Narrow this rule without changing the original.
    pub fn and<R: IntoFilter<T>>(&self, f: impl Fn(&T::Proxy) -> R) -> Self {
        self.query(f)
    }

    /// Accept either this entire rule or the alternative.
    pub fn or<R: IntoFilter<T>>(&self, f: impl Fn(&T::Proxy) -> R) -> Self {
        if self.capture_error().is_some() {
            return self.clone();
        }
        self | T::rule(f)
    }

    /// Match the rows that fail this rule, preserving evaluation errors.
    pub fn failing(&self) -> Self {
        !self
    }

    /// Rows accepted by this rule and rejected by `other`.
    /// Ask `proposed.except(&current).count()` for actual additions. With
    /// `verify`, `is_satisfiable()` on the same difference checks for possible additions.
    pub fn except(&self, other: &Self) -> Self {
        self & !other
    }

    /// Lend this rule to a predicate position, e.g. `tickets.every(open.test())`.
    /// `tickets.query(open.test())` shares the captured rule. Inside another
    /// expression its fields and bindings refer to the row at that point.
    pub fn test<'a>(&'a self) -> impl Fn(&T::Proxy) -> crate::explicit::Test<'a, T> {
        move |row| crate::explicit::Test::new(self, row)
    }

    /// Evaluates this rule against a single in-memory row.
    pub fn matches(&self, row: &T) -> Result<bool, EvalError> {
        self.matcher()?(row)
    }

    /// Capture is validated before any row-dependent short circuit.
    pub(crate) fn matcher(&self) -> Result<impl Fn(&T) -> Result<bool, EvalError> + '_, EvalError> {
        self.validate()?;
        Ok(move |row: &T| self.matches_validated(row))
    }

    fn matches_validated(&self, row: &T) -> Result<bool, EvalError> {
        if let Some(known) = self.known_filter() {
            return eval_known(known, row);
        }
        if self.is_empty_plan() {
            return Ok(true);
        }
        let arena = self.arena();
        for stage in self.stages() {
            if let LogicalStage::Filter(id) = stage
                && eval_expr(&arena.nodes, &arena.params, *id, row)? != Scalar::Bool(true)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) fn members<R: std::borrow::Borrow<T>>(
        &self,
        before: Option<R>,
        after: Option<R>,
    ) -> Result<(Option<R>, Option<R>), EvalError> {
        let matches = self.matcher()?;
        let member = |row: Option<R>| -> Result<_, EvalError> {
            match row {
                Some(row) if matches(row.borrow())? => Ok(Some(row)),
                _ => Ok(None),
            }
        };
        Ok((member(before)?, member(after)?))
    }
}

fn eval_known<T: Queryable>(known: KnownExpr, row: &T) -> Result<bool, EvalError> {
    match known {
        KnownExpr::Field(fid) => Ok(row.field_scalar(fid).checked()? == Scalar::Bool(true)),
        KnownExpr::Signed(fid, op, n) => {
            let Scalar::I64(a) = row.field_scalar(fid).checked()? else {
                unreachable!("signed known filter requires i64 scalar");
            };
            Ok(op.test(a, n))
        }
        KnownExpr::Unsigned(fid, op, n) => {
            let Scalar::U64(a) = row.field_scalar(fid).checked()? else {
                unreachable!("unsigned known filter requires u64 scalar");
            };
            Ok(op.test(a, n))
        }
    }
}

impl<T: Queryable, R: std::borrow::Borrow<Rule<T>>> std::ops::BitAnd<R> for Rule<T> {
    type Output = Self;
    fn bitand(self, rhs: R) -> Self {
        Self::from_logical(self.append_logical(rhs.borrow()))
    }
}

impl<T: Queryable, R: std::borrow::Borrow<Rule<T>>> std::ops::BitAnd<R> for &Rule<T> {
    type Output = Rule<T>;
    fn bitand(self, rhs: R) -> Rule<T> {
        self.then(rhs.borrow())
    }
}

impl<T: Queryable, R: std::borrow::Borrow<Rule<T>>> std::ops::BitOr<R> for Rule<T> {
    type Output = Self;
    fn bitor(self, rhs: R) -> Self {
        &self | rhs
    }
}

impl<T: Queryable, R: std::borrow::Borrow<Rule<T>>> std::ops::BitOr<R> for &Rule<T> {
    type Output = Rule<T>;
    fn bitor(self, rhs: R) -> Rule<T> {
        self.combine_filters(Some(rhs.borrow()))
    }
}

impl<T: Queryable> std::ops::Not for Rule<T> {
    type Output = Rule<T>;
    fn not(self) -> Rule<T> {
        self.combine_filters(None)
    }
}

impl<T: Queryable> std::ops::Not for &Rule<T> {
    type Output = Rule<T>;
    fn not(self) -> Rule<T> {
        self.combine_filters(None)
    }
}

impl<T: Queryable> Rule<T> {
    fn combine_filters(&self, alternative: Option<&Self>) -> Self {
        let mut result = Plan::<T>::new();
        let data = result.logical.data_mut();
        let mut build = || -> Result<ExprId, CaptureError> {
            let lhs = self.prepare()?.import_predicate(&mut data.arena, 0);
            Ok(match alternative {
                Some(other) => {
                    let rhs = other.prepare()?.import_predicate(&mut data.arena, 0);
                    data.arena.mk_or(lhs, rhs)
                }
                None => data.arena.mk_negated(lhs),
            })
        };
        match build() {
            Ok(id) => data.stages.push(LogicalStage::Filter(id)),
            Err(error) => {
                data.arena.refuse(error);
            }
        }
        Self::from_logical(result.logical)
    }
}

// `PreparedPlan` guarantees that even a refusal with no stages cannot be
// mistaken for a successful, empty predicate.
impl<T: Queryable> PreparedPlan<'_, T> {
    pub(crate) fn import_predicate(&self, arena: &mut PlanArena, base: u16) -> ExprId {
        let plan = self.plan();
        let mut result = None;
        for stage in plan.stages() {
            if let LogicalStage::Filter(expr) = stage {
                let expr = arena.import_mapped(plan.arena(), *expr, FieldMap::Offset(base));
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

/// Pure relational query pipeline bound to a source `I` resolving to `S`.
/// `plan` is private so callers cannot mutate it directly or strip a handle's mandatory scope.
/// Terminals return a result on synchronous sources and a future on async sources.
pub struct Query<S: LinqSource, Out = <S as LinqSource>::Entity, Mode = WholeRow, I = S, D = ()> {
    pub(crate) delivery: D,
    pub(crate) source: I,
    pub(crate) plan: Plan<S::Entity, Out, Mode>,
    _marker: PhantomData<fn() -> Out>,
}

impl<S: LinqSource, O, M, I, D> Query<S, O, M, I, D> {
    pub(crate) fn map_delivery<N>(self, f: impl FnOnce(D) -> N) -> Query<S, O, M, I, N> {
        Query {
            delivery: f(self.delivery),
            source: self.source,
            plan: self.plan,
            _marker: PhantomData,
        }
    }
}

impl<S: LinqSource, Out, M> Query<S, Out, M> {
    pub(crate) fn start(source: S, plan: Plan<S::Entity, Out, M>) -> Self {
        Self::from_input(source, plan)
    }

    /// Save a reusable plan. The stages are shared until an edit and scopes stay on the handle.
    pub fn plan(&self) -> Plan<S::Entity, Out, M> {
        self.plan.clone()
    }
}

impl<S: LinqSource, Out, M, I: QueryInput<S>> Query<S, Out, M, I> {
    /// Include the execution report with the answer.
    pub fn measure(self) -> Query<S, Out, M, I, crate::monitor::Reporting<()>> {
        self.observe(())
    }

    /// Observe execution and return the report alongside the answer.
    pub fn observe<Mon>(
        self,
        observer: Mon,
    ) -> Query<S, Out, M, I, crate::monitor::Reporting<Mon>> {
        self.map_delivery(|_| crate::monitor::Reporting(observer))
    }

    /// Observe progress without retaining rows.
    pub fn on_progress<'p>(
        self,
        f: impl FnMut(crate::Progress) + Send + 'p,
    ) -> Query<S, Out, M, I, crate::monitor::Reporting<crate::Monitor<'p>>> {
        self.observe(crate::Monitor::new().on_progress(f))
    }

    /// Resolves the input graph for execution and returns its remaining output stages.
    pub fn into_parts(self) -> (S, Plan<S::Entity, Out, M>) {
        (self.source.resolve(), self.plan)
    }

    #[doc(hidden)]
    pub fn from_input(source: I, plan: Plan<S::Entity, Out, M>) -> Self {
        Query {
            source,
            plan,
            delivery: (),
            _marker: PhantomData,
        }
    }

    pub fn skip(self, n: impl Into<Option<usize>>) -> Query<S, Out, M::Staged, I>
    where
        M: StagedMode,
    {
        Query::from_input(
            self.source,
            self.plan.window(n.into().map(LogicalStage::Skip)),
        )
    }

    pub fn take(self, n: impl Into<Option<usize>>) -> Query<S, Out, M::Staged, I>
    where
        M: StagedMode,
    {
        Query::from_input(
            self.source,
            self.plan.window(n.into().map(LogicalStage::Take)),
        )
    }
}

pub trait LinqSource: Sized {
    type Entity: Queryable;

    /// Execution family marker for coherence-safe sync/async dispatch.
    #[doc(hidden)]
    type Family;

    /// Ask a saved question without taking ownership of it.
    fn ask<'q, Q>(self, question: &'q Q) -> AnswerOf<Self, &'q Q>
    where
        (): Answer<Self, &'q Q>,
    {
        ().answer(self, question)
    }

    /// Include a report alongside the answer.
    fn measure(self) -> Query<Self, Self::Entity, WholeRow, Self, crate::monitor::Reporting<()>> {
        Query::start(self, Plan::new()).measure()
    }

    /// Observe this execution and return its report with the answer.
    fn observe<Mon>(
        self,
        observer: Mon,
    ) -> Query<Self, Self::Entity, WholeRow, Self, crate::monitor::Reporting<Mon>> {
        Query::start(self, Plan::new()).observe(observer)
    }

    /// Observe the progress of a single execution.
    fn on_progress<'p>(
        self,
        f: impl FnMut(crate::Progress) + Send + 'p,
    ) -> Query<Self, Self::Entity, WholeRow, Self, crate::monitor::Reporting<crate::Monitor<'p>>>
    {
        Query::start(self, Plan::new()).on_progress(f)
    }

    /// Select rows using an inline condition or a named calculation.
    /// For a saved rule, bind it with `rule.on(source)` or lend it with
    /// `source.query(rule.test())` after another stage.
    fn query<R, F>(self, f: F) -> Query<Self, Self::Entity>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
    {
        Query::start(self, Self::Entity::rule(f).into())
    }

    /// Starts a query, returning capture refusal before any terminal runs.
    fn try_query<R, F>(self, f: F) -> Result<Query<Self, Self::Entity>, CaptureError>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
    {
        Ok(Query::start(self, Self::Entity::try_rule(f)?.into()))
    }

    fn unless<R, F>(self, f: F) -> Query<Self, Self::Entity>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
    {
        Query::start(self, Plan::new().unless(f))
    }

    fn when<R, F>(self, cond: bool, f: F) -> Query<Self, Self::Entity>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
    {
        Query::start(self, Plan::new()).when(cond, f)
    }

    fn when_some<V: Clone, R: IntoFilter<Self::Entity>, F>(
        self,
        value: Option<V>,
        f: F,
    ) -> Query<Self, Self::Entity>
    where
        F: Fn(&<Self::Entity as Queryable>::Proxy, V) -> R,
    {
        Query::start(self, Plan::new()).when_some(value, f)
    }

    fn order_by<K, F>(self, f: F) -> Query<Self, Self::Entity>
    where
        K: IntoOrder<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> K,
    {
        Query::start(self, Plan::new().sort(f))
    }

    fn select<P, F>(self, f: F) -> Query<Self, P::Out, Projected>
    where
        P: IntoSelect<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
    {
        Query::<Self, Self::Entity>::start(self, Plan::new()).select(f)
    }

    fn distinct(self) -> Query<Self, Self::Entity, Projected> {
        Query::start(self, Plan::new().distinct())
    }

    fn take(self, n: impl Into<Option<usize>>) -> Query<Self, Self::Entity> {
        Query::start(self, Plan::new().take(n))
    }

    fn skip(self, n: impl Into<Option<usize>>) -> Query<Self, Self::Entity> {
        Query::start(self, Plan::new().skip(n))
    }

    // --- Direct terminals on `LinqSource` (delegating to canonical `Query` terminals) ---

    fn all(self) -> SourceAnswer<Self, AllOp<Self::Entity, WholeRow>>
    where
        (): Answer<Self, Question<Self::Entity, AllOp<Self::Entity, WholeRow>>>,
    {
        Query::start(self, Plan::new()).all()
    }

    fn collect<Dest>(self) -> SourceAnswer<Self, CollectOp<Self::Entity, Dest, WholeRow>>
    where
        (): Answer<Self, Question<Self::Entity, CollectOp<Self::Entity, Dest, WholeRow>>>,
    {
        Query::start(self, Plan::new()).collect()
    }

    fn count(self) -> SourceAnswer<Self, RowCount>
    where
        (): Answer<Self, Question<Self::Entity, RowCount>>,
    {
        Query::start(self, Plan::new()).count()
    }

    fn exists(self) -> SourceAnswer<Self, Exists>
    where
        (): Answer<Self, Question<Self::Entity, Exists>>,
    {
        Query::start(self, Plan::new()).exists()
    }

    fn at_least(self, n: usize) -> SourceAnswer<Self, Cardinality>
    where
        (): Answer<Self, Question<Self::Entity, Cardinality>>,
    {
        Query::start(self, Plan::new()).at_least(n)
    }

    fn exactly(self, n: usize) -> SourceAnswer<Self, Cardinality>
    where
        (): Answer<Self, Question<Self::Entity, Cardinality>>,
    {
        Query::start(self, Plan::new()).exactly(n)
    }

    fn find<K: KeyArg<<Self::Entity as HasKey>::Key>>(
        self,
        key: K,
    ) -> SourceAnswer<Self, FirstOp<Self::Entity, WholeRow>>
    where
        Self::Entity: HasKey,
        (): Answer<Self, Question<Self::Entity, FirstOp<Self::Entity, WholeRow>>>,
    {
        Query::start(self, Plan::new()).find(key)
    }

    fn every<R, F>(self, f: F) -> SourceAnswer<Self, NotExists>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
        (): Answer<Self, Question<Self::Entity, NotExists>>,
    {
        Query::start(self, Plan::new()).every(f)
    }

    fn none<R, F>(self, f: F) -> SourceAnswer<Self, NotExists>
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
        (): Answer<Self, Question<Self::Entity, NotExists>>,
    {
        Query::start(self, Plan::new()).none(f)
    }

    fn top<K, F>(self, n: usize, f: F) -> SourceAnswer<Self, AllOp<Self::Entity, WholeRow>>
    where
        K: IntoOrder<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> K,
        (): Answer<Self, Question<Self::Entity, AllOp<Self::Entity, WholeRow>>>,
    {
        Query::start(self, Plan::new()).top(n, f)
    }

    fn bottom<K, F>(self, n: usize, f: F) -> SourceAnswer<Self, AllOp<Self::Entity, WholeRow>>
    where
        K: IntoOrder<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> K,
        (): Answer<Self, Question<Self::Entity, AllOp<Self::Entity, WholeRow>>>,
    {
        Query::start(self, Plan::new()).bottom(n, f)
    }

    fn sum<P, F>(self, f: F) -> SourceMeasure<Self, crate::group::TotalOf<P::Out>>
    where
        P: IntoSelect<Self::Entity>,
        P::Out: crate::group::Measure,
        <P::Out as crate::group::Measure>::Base: crate::group::Summable,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
        (): Answer<Self, Question<Self::Entity, Measures<crate::group::TotalOf<P::Out>>>>,
    {
        Query::start(self, Plan::new()).sum(f)
    }

    fn avg<P, F>(self, f: F) -> SourceMeasure<Self, Option<f64>>
    where
        P: IntoSelect<Self::Entity>,
        P::Out: crate::group::Measure,
        <P::Out as crate::group::Measure>::Base: crate::group::Summable,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
        (): Answer<Self, Question<Self::Entity, Measures<Option<f64>>>>,
    {
        Query::start(self, Plan::new()).avg(f)
    }

    fn min<P, F>(self, f: F) -> SourceExtrema<Self, P>
    where
        P: IntoSelect<Self::Entity>,
        P::Out: crate::group::Measure,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
        (): Answer<
                Self,
                Question<Self::Entity, Measures<Option<<P::Out as crate::group::Measure>::Base>>>,
            >,
    {
        Query::start(self, Plan::new()).min(f)
    }

    fn max<P, F>(self, f: F) -> SourceExtrema<Self, P>
    where
        P: IntoSelect<Self::Entity>,
        P::Out: crate::group::Measure,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> P,
        (): Answer<
                Self,
                Question<Self::Entity, Measures<Option<<P::Out as crate::group::Measure>::Base>>>,
            >,
    {
        Query::start(self, Plan::new()).max(f)
    }

    fn aggregate<Sh: crate::group::PortableGroupShape>(
        self,
        build: impl Fn(crate::group::Group<Self::Entity>) -> Sh,
    ) -> SourceMeasure<Self, Sh::Out>
    where
        (): Answer<Self, Question<Self::Entity, Measures<Sh::Out>>>,
    {
        Query::start(self, Plan::new()).aggregate(build)
    }

    fn seek_after(
        self,
        cursor: Option<&Cursor>,
        limit: usize,
    ) -> SourceAnswer<Self, SeekOp<Self::Entity>>
    where
        Self::Entity: FromRow,
        (): Answer<Self, Question<Self::Entity, SeekOp<Self::Entity>>>,
    {
        Query::start(self, Plan::new()).seek_after(cursor, limit)
    }

    #[cfg(feature = "policy")]
    fn audit(
        self,
        policy: &crate::policy::Policy<Self::Entity>,
    ) -> SourceAnswer<Self, crate::policy::Policy<Self::Entity>>
    where
        (): Answer<Self, Question<Self::Entity, crate::policy::Policy<Self::Entity>>>,
    {
        Query::start(self, Plan::new()).audit(policy)
    }
}

type SourceAnswer<S, Op> = AnswerOf<S, Question<<S as LinqSource>::Entity, Op>>;
type SourceMeasure<S, Out> = SourceAnswer<S, Measures<Out>>;
type SourceExtrema<S, P> = SourceMeasure<
    S,
    Option<<<P as IntoSelect<<S as LinqSource>::Entity>>::Out as crate::group::Measure>::Base>,
>;

/// Source handles that can answer `.first()` directly.
///
/// Borrowed standard collections keep their own methods. For a vector,
/// `tickets.first()` gives an `Option<&Ticket>`. To ask for the first match,
/// use `tickets.query(|t| t.open).first()?` or `tickets.query(open.test()).first()?`.
/// Generic sources can use `source.ask(&T::plan().first())`.
#[diagnostic::on_unimplemented(
    message = "`.first()` on `{Self}` is reserved for the standard collection method or requires a query pipeline",
    note = "call `.query(...)` or `.plan().on(source)` first, or use `LinqSource::ask(&source, &Entity::plan().first())`"
)]
pub trait FirstRow: LinqSource {
    /// Return the first matching row, or `None` if there is no match.
    fn first(self) -> SourceAnswer<Self, FirstOp<Self::Entity, WholeRow>>
    where
        (): Answer<Self, Question<Self::Entity, FirstOp<Self::Entity, WholeRow>>>,
    {
        Query::start(self, Plan::new()).first()
    }
}

impl<S: LinqSource, O: Queryable, M, I: QueryInput<S>> Query<S, O, M, I> {
    /// Appends an ordered `Filter` stage. Takes an unadorned closure or `q!(|p| ..)`.
    pub fn query<R, F>(mut self, f: F) -> Self
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        self.plan = self.plan.filter_by(f);
        self
    }

    /// Appends a predicate, returning capture refusal before any terminal runs.
    pub fn try_query<R, F>(mut self, f: F) -> Result<Self, CaptureError>
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        self.plan = self.plan.filter_by(f).checked()?;
        Ok(self)
    }

    pub fn unless<R, F>(mut self, f: F) -> Self
    where
        R: IntoFilter<O>,
        F: Fn(&O::Proxy) -> R,
    {
        self.plan = self.plan.exclude(f);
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
    pub fn order_by<K, F>(self, f: F) -> Query<S, O, M::Staged, I>
    where
        M: StagedMode,
        K: IntoOrder<O>,
        F: Fn(&O::Proxy) -> K,
    {
        Query::from_input(self.source, self.plan.sort(f))
    }

    pub fn select<P, F>(self, f: F) -> Query<S, P::Out, Projected, I>
    where
        P: IntoSelect<O>,
        F: Fn(&O::Proxy) -> P,
    {
        Query::from_input(self.source, self.plan.project(f))
    }

    pub fn distinct(self) -> Query<S, O, Projected, I> {
        Query::from_input(self.source, self.plan.deduplicate())
    }

    pub fn then<N, Next: ComposeMode<M>>(
        self,
        spec: &Plan<O, N, Next>,
    ) -> Query<S, N, Next::Output, I> {
        Query::from_input(
            self.source,
            Plan::from_logical(self.plan.append_logical(spec)),
        )
    }
}

// ============================================================================
// Sources that run a plan themselves (`Executor` and `AsyncExecutor`)
// ============================================================================

/// How many rows a query is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetch {
    All,
    First,
}

/// A boxed `'a` future that is `Send` across threads.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Synchronous execution contract for sources that run a finished plan themselves.
pub trait Executor: LinqSource {
    type Error: Display;

    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error>;

    /// Return the selected count up to `plan.count_limit()`, respecting earlier
    /// materialization boundaries and checked output expressions.
    fn exec_count(&self, plan: &LogicalPlan<Self::Entity>) -> Result<usize, Self::Error>;

    fn exec_aggregate<Out: FromRow>(
        &self,
        question: &Question<Self::Entity, Measures<Out>>,
    ) -> Result<Out, Self::Error>;
}

/// Asynchronous execution contract for sources that resolve plans without blocking the caller's executor.
///
/// Fetched rows and aggregate results can cross threads after decoding.
/// This bound belongs to async delivery, leaving local entity types unconstrained.
/// Return movable future handles. If a computation needs a stable address,
/// pin it at the source (for example with `Pin<Box<F>>`). A ready answer
/// can use [`std::future::Ready`] inline, even for a `!Unpin` output.
pub trait AsyncExecutor: LinqSource {
    type Error: Display;
    type FetchFuture<Out: FromRow>: Future<Output = Result<Vec<Out>, Self::Error>> + Unpin;
    type CountFuture: Future<Output = Result<usize, Self::Error>> + Unpin;
    type AggregateFuture<Out: FromRow>: Future<Output = Result<Out, Self::Error>> + Unpin;

    fn fetch_async<Out: FromRow + Send>(
        self,
        plan: LogicalPlan<Self::Entity>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out>;

    /// Async equivalent of [`Executor::exec_count`]. A sequential adapter can
    /// consume [`LogicalPlan::into_count_input`] through its usual stage evaluator.
    fn count_async(self, plan: LogicalPlan<Self::Entity>) -> Self::CountFuture;

    fn aggregate_async<Out: FromRow + Send>(
        self,
        question: Question<Self::Entity, Measures<Out>>,
    ) -> Self::AggregateFuture<Out>;
}

/// A container that rows can be collected into via `.collect::<Dest>()`.
#[diagnostic::on_unimplemented(
    message = "a query cannot be collected into `{Self}`",
    note = "collect into `Vec<_>`, `VecDeque<_>`, `HashSet<_>`, `BTreeSet<_>`, `HashMap<_, _>`, `BTreeMap<_, _>`, or `Groups<_, _>`; for an optional row call `.first()`"
)]
pub trait Collect<Out>: Sized {
    fn from_vec(rows: Vec<Out>) -> Self;
}

impl<Out> Collect<Out> for Vec<Out> {
    fn from_vec(rows: Vec<Out>) -> Self {
        rows
    }
}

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
