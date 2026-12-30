//! A source is either a single handle or the result of binding a typed input plan.
//! Only the latter needs storage for an input description. No database handles,
//! collection borrows or execution state enter a saved plan.
use super::*;

type MultiMeasures<P, T, Out> = MultiPlan<P, Question<T, Measures<Out>>>;
use crate::exec::{AllOp, FirstOp};
use crate::group::{Group, Measure, PortableGroupShape, TotalOf};
use crate::query::{IntoFilter, IntoOrder, IntoSelect, StagedMode};
use crate::question::{Exists, Measures, Question, RowCount};

#[doc(hidden)]
pub trait InputPlan: Clone {
    fn describe_input(&self, entity: &str) -> String;
}

#[doc(hidden)]
pub trait BindInput<H>: InputPlan {
    type Source: LinqSource;
    fn attach(self, handles: H) -> Self::Source;
}

impl InputPlan for () {
    fn describe_input(&self, entity: &str) -> String {
        entity.to_owned()
    }
}
impl<S: LinqSource> BindInput<S> for () {
    type Source = S;
    fn attach(self, handle: S) -> S {
        handle
    }
}

#[doc(hidden)]
pub trait QueryInput<S: LinqSource>: Sized {
    type Spec: BindInput<Self::Handles, Source = S>;
    type Handles;
    fn split(self) -> (Self::Spec, Self::Handles);
    fn resolve(self) -> S {
        let (spec, handles) = self.split();
        spec.attach(handles)
    }
}

impl<S: LinqSource> QueryInput<S> for S {
    type Spec = ();
    type Handles = S;
    fn split(self) -> ((), S) {
        ((), self)
    }
}

#[doc(hidden)]
#[derive(Clone)]
pub struct Bound<P, H> {
    pub(super) spec: P,
    pub(super) handles: H,
}
impl<S, P, H> QueryInput<S> for Bound<P, H>
where
    S: LinqSource,
    P: BindInput<H, Source = S>,
{
    type Spec = P;
    type Handles = H;
    fn split(self) -> (P, H) {
        (self.spec, self.handles)
    }
}

/// An input graph and all the subsequent stages, independent of the original sources.
///
/// Rebinding needs every input. A single source cannot silently discard a relationship.
///
/// ```compile_fail
/// use linqr::prelude::*;
/// #[derive(Queryable)]
/// struct Ticket { id: i64 }
/// #[derive(Queryable)]
/// struct Work { ticket: i64 }
/// let tickets = vec![Ticket { id: 1 }];
/// let work = vec![Work { ticket: 1 }];
/// let missing = tickets.without(work.on(|t, w| t.id == w.ticket)).plan();
/// let _ = missing.on(&tickets).exists();
/// ```
#[derive(Clone)]
pub struct MultiPlan<P, Q> {
    inputs: P,
    tail: Q,
}

/// Ask a question that needs each of the named input roles.
pub trait AskInputs: Sized {
    /// Answers a multi-input question using `self` as its bound inputs.
    fn ask<'q, P, T: Queryable, K>(
        self,
        question: &'q MultiPlan<P, Question<T, K>>,
    ) -> AnswerOf<P::Source, &'q Question<T, K>>
    where
        P: BindInput<Self>,
        P::Source: LinqSource<Entity = T>,
        (): Answer<P::Source, &'q Question<T, K>>,
    {
        question.inputs.clone().attach(self).ask(&question.tail)
    }
}

impl<P: InputPlan, T: Queryable, O, M> MultiPlan<P, Plan<T, O, M>> {
    /// Classify the output slots using the original input schemas.
    pub fn projection_origins(
        &self,
    ) -> impl ExactSizeIterator<Item = crate::ir::ColumnOrigin> + '_ {
        self.tail.projection_origins()
    }

    /// Visit the original input leaves referenced by an output slot.
    pub fn visit_projection_sources(
        &self,
        slot: usize,
        visit: impl FnMut(&'static crate::ir::Schema, crate::ir::FieldId),
    ) -> bool {
        self.tail.visit_projection_sources(slot, visit)
    }

    fn map<Q>(&self, f: impl FnOnce(&Plan<T, O, M>) -> Q) -> MultiPlan<P, Q> {
        MultiPlan {
            inputs: self.inputs.clone(),
            tail: f(&self.tail),
        }
    }

    /// Appends a filter stage to this multi-input plan.
    pub fn query<R: IntoFilter<O>>(&self, f: impl Fn(&O::Proxy) -> R) -> Self
    where
        O: Queryable,
    {
        self.map(|p| p.query(f))
    }

    /// Appends a sort stage to this multi-input plan.
    pub fn order_by<K: IntoOrder<O>>(
        &self,
        f: impl Fn(&O::Proxy) -> K,
    ) -> MultiPlan<P, Plan<T, O, M::Staged>>
    where
        O: Queryable,
        M: StagedMode,
    {
        self.map(|p| p.order_by(f))
    }

    /// Appends an offset stage skipping `n` rows to this multi-input plan.
    pub fn skip(&self, n: impl Into<Option<usize>>) -> MultiPlan<P, Plan<T, O, M::Staged>>
    where
        M: StagedMode,
    {
        self.map(|p| p.skip(n))
    }

    /// Appends a limit stage capping results at `n` rows to this multi-input plan.
    pub fn take(&self, n: impl Into<Option<usize>>) -> MultiPlan<P, Plan<T, O, M::Staged>>
    where
        M: StagedMode,
    {
        self.map(|p| p.take(n))
    }

    /// Turns this multi-input plan into a question fetching at most the first matching row.
    pub fn first(&self) -> MultiPlan<P, Question<T, FirstOp<O, M>>> {
        self.map(Plan::first)
    }

    /// Turns this multi-input plan into a question summing the expression selected by `f`.
    pub fn sum<V: IntoSelect<O>>(
        &self,
        f: impl Fn(&O::Proxy) -> V,
    ) -> MultiMeasures<P, T, TotalOf<V::Out>>
    where
        O: Queryable,
        V::Out: Measure,
        <V::Out as Measure>::Base: Summable,
    {
        self.map(|p| p.sum(f))
    }

    /// Turns this multi-input plan into a question computing aggregate measures built by `build`.
    pub fn aggregate<Sh: PortableGroupShape>(
        &self,
        build: impl Fn(Group<O>) -> Sh,
    ) -> MultiPlan<P, Question<T, Measures<Sh::Out>>>
    where
        O: Queryable,
    {
        self.map(|p| p.aggregate(build))
    }

    /// Appends a projection stage to this multi-input plan.
    pub fn select<V: IntoSelect<O>>(
        &self,
        f: impl Fn(&O::Proxy) -> V,
    ) -> MultiPlan<P, Plan<T, V::Out, Projected>>
    where
        O: Queryable,
    {
        self.map(|p| p.select(f))
    }

    /// Turns this multi-input plan into a question fetching all matching rows.
    pub fn all(&self) -> MultiPlan<P, Question<T, AllOp<O, M>>> {
        self.map(Plan::all)
    }

    /// Turns this multi-input plan into a question counting matching rows.
    pub fn count(&self) -> MultiPlan<P, Question<T, RowCount>> {
        self.map(Plan::count)
    }

    /// Turns this multi-input plan into a question testing whether any matching row exists.
    pub fn exists(&self) -> MultiPlan<P, Question<T, Exists>> {
        self.map(Plan::exists)
    }

    /// Describes the complete query, redacting captured values.
    pub fn describe(&self) -> String {
        self.tail
            .describe_from(self.inputs.describe_input(T::schema().entity))
    }

    /// Supply the inputs in query order. The types enforce arity, row types and a common backend.
    pub fn on<H>(&self, handles: H) -> Query<P::Source, O, M, Bound<P, H>>
    where
        P: BindInput<H>,
        P::Source: LinqSource<Entity = T>,
    {
        Query::from_input(
            Bound {
                spec: self.inputs.clone(),
                handles,
            },
            self.tail.clone(),
        )
    }
}
impl<S: LinqSource, O, M, P: BindInput<H, Source = S>, H> Query<S, O, M, Bound<P, H>> {
    /// Saves all inputs and stages. Rebind the plan with `.on((left, right))`.
    pub fn plan(&self) -> MultiPlan<P, Plan<S::Entity, O, M>> {
        MultiPlan {
            inputs: self.source.spec.clone(),
            tail: self.plan.clone(),
        }
    }
}

#[doc(hidden)]
pub struct Branch<T: Queryable, P, const LEFT: bool = false> {
    pub(super) input: P,
    pub(super) plan: LogicalPlan<T>,
}
impl<T: Queryable, P: Clone, const LEFT: bool> Clone for Branch<T, P, LEFT> {
    fn clone(&self) -> Self {
        Self {
            input: self.input.clone(),
            plan: self.plan.clone(),
        }
    }
}
impl<T: Queryable> Branch<T, (), false> {
    #[doc(hidden)]
    pub fn empty() -> Self {
        Self {
            input: (),
            plan: T::plan().logical,
        }
    }
}
impl<T: Queryable, P, const LEFT: bool> Branch<T, P, LEFT> {
    pub(super) fn into_left(self) -> Branch<T, P, true> {
        Branch {
            input: self.input,
            plan: self.plan,
        }
    }
}
impl<T: Queryable, P: InputPlan, const LEFT: bool> Branch<T, P, LEFT> {
    fn describe(&self) -> String {
        self.plan
            .describe_from(self.input.describe_input(T::schema().entity))
    }
    fn leaf<H>(self, handle: H) -> <P::Source as JoinSource>::Backend
    where
        P: BindInput<H>,
        P::Source: JoinSource<Entity = T>,
    {
        self.input.attach(handle).join_leaf(self.plan)
    }
}

impl JoinExpression {
    fn describe(&self) -> String {
        struct Redact;
        impl crate::ScalarPresenter for Redact {}
        self.arena
            .describe_expression(self.schema, self.root, &Redact)
    }
}

#[doc(hidden)]
pub struct RelatedPlan<L, R> {
    pub(super) left: L,
    pub(super) right: R,
    pub(super) on: Result<JoinExpression, EvalError>,
    pub(super) presence: bool,
}

type ParentPlan<L, R> = MultiPlan<RelatedPlan<Branch<L, ()>, Branch<R, ()>>, Plan<L>>;

impl<L: Queryable, R: Queryable, M: WholeRowMode> With<&Rel<L, R>> for &Plan<L, L, M> {
    type Output = ParentPlan<L, R>;

    fn with(self, relation: &Rel<L, R>) -> Self::Output {
        relation.select_parents(self, true)
    }

    fn without(self, relation: &Rel<L, R>) -> Self::Output {
        relation.select_parents(self, false)
    }
}

impl<L: Queryable, R: Queryable> Rel<L, R> {
    fn select_parents(&self, left: &LogicalPlan<L>, presence: bool) -> ParentPlan<L, R> {
        let left = Branch {
            input: (),
            plan: left.clone(),
        };
        MultiPlan {
            inputs: RelatedPlan::new(
                left,
                Branch::empty(),
                self.on.clone(),
                qualify::Test::Exists,
                presence,
            ),
            tail: L::plan(),
        }
    }
}

impl<L: Clone, R: Clone> Clone for RelatedPlan<L, R> {
    fn clone(&self) -> Self {
        Self {
            left: self.left.clone(),
            right: self.right.clone(),
            on: self.on.clone(),
            presence: self.presence,
        }
    }
}
impl<L: Queryable, R: Queryable, P: InputPlan, Q: InputPlan> InputPlan
    for RelatedPlan<Branch<L, P>, Branch<R, Q>>
{
    fn describe_input(&self, _: &str) -> String {
        let op = if self.presence { "with" } else { "without" };
        let on = self
            .on
            .as_ref()
            .map(JoinExpression::describe)
            .unwrap_or_else(|_| "<invalid>".into());
        format!(
            "{} | {op} ({}) on {on}",
            self.left.describe(),
            self.right.describe()
        )
    }
}
impl<L: Queryable, R: Queryable, P, Q, H, K> BindInput<(H, K)>
    for RelatedPlan<Branch<L, P>, Branch<R, Q>>
where
    P: BindInput<H>,
    P::Source: JoinSource<Entity = L>,
    Q: BindInput<K>,
    Q::Source: JoinSource<Entity = R, Backend = <P::Source as JoinSource>::Backend>,
    <P::Source as JoinSource>::Backend: RelationshipBackend<P::Source>,
{
    type Source = <<P::Source as JoinSource>::Backend as RelationshipBackend<P::Source>>::Filtered;
    fn attach(self, (left, right): (H, K)) -> Self::Source {
        <P::Source as JoinSource>::Backend::related(
            self.left.input.attach(left),
            self.left.plan,
            self.right.leaf(right),
            self.on,
            self.presence,
        )
    }
}

// The tree owns the operation order. The tuple carries the row type of each occurrence.
// Both inspection and execution visit the exact same tree in left-to-right order.
#[doc(hidden)]
pub trait Branches: Clone {
    fn descriptions(&self) -> impl Iterator<Item = String>;
}
#[doc(hidden)]
pub trait JoinLeaves<H>: Branches {
    type Backend: JoinBackend;
    fn leaves(self, handles: H) -> impl Iterator<Item = Self::Backend>;
}

macro_rules! branches {
    ($($n:tt : $t:ident $p:ident $h:ident $l:ident),+) => {
        impl<$($h,)+> AskInputs for ($($h,)+) {}
        impl<$($t: Queryable, $p: InputPlan, const $l: bool),+> Branches for ($(Branch<$t,$p,$l>,)+) {
            fn descriptions(&self) -> impl Iterator<Item=String> {
                [$(self.$n.describe(),)+].into_iter()
            }
        }
        impl<B: JoinBackend, $($t: Queryable, $p: BindInput<$h>, $h, const $l: bool),+> JoinLeaves<($($h,)+)> for ($(Branch<$t,$p,$l>,)+)
        where $($p::Source: JoinSource<Entity=$t, Backend=B>,)+
        {
            type Backend = B;
            fn leaves(self, handles: ($($h,)+)) -> impl Iterator<Item=B> {
                [$(self.$n.leaf(handles.$n),)+].into_iter()
            }
        }
    }
}
branches!(0:T0 P0 H0 L0, 1:T1 P1 H1 L1);
branches!(0:T0 P0 H0 L0, 1:T1 P1 H1 L1, 2:T2 P2 H2 L2);
branches!(0:T0 P0 H0 L0, 1:T1 P1 H1 L1, 2:T2 P2 H2 L2, 3:T3 P3 H3 L3);

/// A source-independent join, including input stages, predicates and filters.
pub struct JoinPlan<T, const N: usize, Ps> {
    pub(super) tree: JoinTree<()>,
    pub(super) branches: Ps,
    pub(super) shape: PhantomData<fn() -> T>,
}
impl<T, const N: usize, Ps: Clone> Clone for JoinPlan<T, N, Ps> {
    fn clone(&self) -> Self {
        Self {
            tree: self.tree.clone(),
            branches: self.branches.clone(),
            shape: PhantomData,
        }
    }
}
impl<T, const N: usize, Ps: Branches> JoinPlan<T, N, Ps> {
    /// Bind the input handles in encounter order.
    pub fn on<H>(&self, handles: H) -> Joined<Ps::Backend, T, N, Ps, H>
    where
        Ps: JoinLeaves<H>,
    {
        Joined {
            plan: self.clone(),
            handles,
            backend: PhantomData,
        }
    }
    /// Render the complete join with captured values redacted.
    pub fn describe(&self) -> String {
        fn render(tree: &JoinTree<()>, inputs: &mut impl Iterator<Item = String>) -> String {
            match tree {
                JoinTree::Source(()) => inputs.next().expect("source slot"),
                JoinTree::Inner { left, on, .. } => format!(
                    "{} | join ({}) on {}",
                    render(left, inputs),
                    inputs.next().expect("join slot"),
                    on.describe()
                ),
                JoinTree::Left { left, on, .. } => format!(
                    "{} | left_join ({}) on {}",
                    render(left, inputs),
                    inputs.next().expect("join slot"),
                    on.describe()
                ),
                JoinTree::Filter(child, condition) => format!(
                    "{} | filter {}",
                    render(child, inputs),
                    condition.describe()
                ),
                JoinTree::Invalid(_) => "<invalid join>".into(),
            }
        }
        render(&self.tree, &mut self.branches.descriptions())
    }
    pub(super) fn into_tree<H>(self, handles: H) -> JoinTree<Ps::Backend>
    where
        Ps: JoinLeaves<H>,
    {
        fn fill<B>(tree: JoinTree<()>, inputs: &mut impl Iterator<Item = B>) -> JoinTree<B> {
            match tree {
                JoinTree::Source(()) => JoinTree::Source(inputs.next().expect("source slot")),
                JoinTree::Inner {
                    left,
                    on,
                    left_width,
                    ..
                } => JoinTree::Inner {
                    left: Box::new(fill(*left, inputs)),
                    right: inputs.next().expect("join slot"),
                    on,
                    left_width,
                },
                JoinTree::Left {
                    left,
                    on,
                    left_width,
                    right_width,
                    ..
                } => JoinTree::Left {
                    left: Box::new(fill(*left, inputs)),
                    right: inputs.next().expect("join slot"),
                    on,
                    left_width,
                    right_width,
                },
                JoinTree::Filter(child, condition) => {
                    JoinTree::Filter(Box::new(fill(*child, inputs)), condition)
                }
                JoinTree::Invalid(err) => JoinTree::Invalid(err),
            }
        }
        fill(self.tree, &mut self.branches.leaves(handles))
    }
}
impl<T, const N: usize, Ps: Branches> InputPlan for JoinPlan<T, N, Ps> {
    fn describe_input(&self, _: &str) -> String {
        self.describe()
    }
}
impl<T: Queryable, const N: usize, Ps: JoinLeaves<H>, H> BindInput<H> for JoinPlan<T, N, Ps> {
    type Source = <Ps::Backend as JoinBackend>::Source<T>;
    fn attach(self, handles: H) -> Self::Source {
        Ps::Backend::into_source(self.into_tree(handles))
    }
}
