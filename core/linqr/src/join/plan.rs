//! A source is either a single handle or the result of binding a typed input plan.
//! Only the latter needs storage for an input description. No database handles,
//! collection borrows or execution state enter a saved plan.
use super::*;

#[doc(hidden)]
pub trait InputPlan: Clone {
    fn describe_input(&self, entity: &str) -> String;
    fn collect_touches(&self, _out: &mut Vec<RecordedTouch>) {}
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
impl<S: LinqSource, Out, M, P: InputPlan, H> Query<S, Out, M, Bound<P, H>> {
    #[cfg(feature = "guard")]
    pub(crate) fn collect_bound_input_touches(&self, out: &mut Vec<RecordedTouch>) {
        self.source.spec.collect_touches(out);
    }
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
/// let _ = tickets.apply(&missing).exists();
/// ```
pub struct MultiPlan<P, T: Queryable, O, M> {
    inputs: P,
    tail: Plan<T, O, M>,
}
impl<P: Clone, T: Queryable, O, M> Clone for MultiPlan<P, T, O, M> {
    fn clone(&self) -> Self {
        Self {
            inputs: self.inputs.clone(),
            tail: self.tail.clone(),
        }
    }
}
impl<P: InputPlan, T: Queryable, O, M> MultiPlan<P, T, O, M> {
    /// Describes the complete query, redacting captured values.
    pub fn describe(&self) -> String {
        self.tail
            .describe_from(self.inputs.describe_input(T::schema().entity))
    }

    /// Supply the inputs in query order. The types enforce arity, row types and a common backend.
    pub fn bind<H>(&self, handles: H) -> Query<P::Source, O, M, Bound<P, H>>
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
    /// Saves all inputs and stages. Rebind the plan with `.bind((left, right))`.
    pub fn plan(&self) -> MultiPlan<P, S::Entity, O, M> {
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
    pub(crate) fn collect_branch_touches(&self, out: &mut Vec<RecordedTouch>) {
        self.input.collect_touches(out);
        self.plan.collect_schema_stage_touches(true, out);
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

    fn collect_touches(&self, out: &mut Vec<RecordedTouch>) {
        self.left.collect_branch_touches(out);
        self.right.collect_branch_touches(out);
        if let Ok(on) = &self.on {
            on.collect_pair_touches(L::schema(), L::LEAVES, R::schema(), out);
        }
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
    /// Records every branch's touches (mapping branch-local `T_i` touches onto composite
    /// `RecordedTouch::Local(offset + fid, usage)` while keeping external semi-join `Schema`
    /// touches intact) and returns each branch's `(Schema, LEAVES)`.
    fn collect_composite_branch_touches(
        &self,
        out: &mut Vec<RecordedTouch>,
    ) -> Vec<(&'static Schema, usize)>;
}
#[doc(hidden)]
pub trait JoinLeaves<H>: Branches {
    type Backend: JoinBackend;
    fn leaves(self, handles: H) -> impl Iterator<Item = Self::Backend>;
}

fn push_branch_composite<T: Queryable, P: InputPlan, const L: bool>(
    branch: &Branch<T, P, L>,
    base_offset: usize,
    out: &mut Vec<RecordedTouch>,
) {
    // External inputs (e.g. semi-joins attached to this branch):
    let mut nested = Vec::new();
    branch.input.collect_touches(&mut nested);
    for touch in nested {
        match touch {
            RecordedTouch::Schema(s, fid, u) if s == T::schema() => {
                out.push(RecordedTouch::Local(base_offset as u16 + fid, u));
            }
            other => out.push(other),
        }
    }
    let mut local = Vec::new();
    branch.plan.collect_local_stage_touches(true, &mut local);
    for (fid, u) in local {
        out.push(RecordedTouch::Local(base_offset as u16 + fid, u));
    }
}

macro_rules! branches {
    ($($n:tt : $t:ident $p:ident $h:ident $l:ident),+) => {
        impl<$($t: Queryable, $p: InputPlan, const $l: bool),+> Branches for ($(Branch<$t,$p,$l>,)+) {
            fn descriptions(&self) -> impl Iterator<Item=String> {
                [$(self.$n.describe(),)+].into_iter()
            }
            fn collect_composite_branch_touches(
                &self,
                out: &mut Vec<RecordedTouch>,
            ) -> Vec<(&'static Schema, usize)> {
                let mut offset = 0usize;
                let mut slices = Vec::new();
                $(
                    push_branch_composite(&self.$n, offset, out);
                    slices.push(($t::schema(), $t::LEAVES));
                    offset += $t::LEAVES;
                )+
                let _ = offset;
                slices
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
    pub fn bind<H>(&self, handles: H) -> Joined<Ps::Backend, T, N, Ps, H>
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
    fn collect_touches(&self, out: &mut Vec<RecordedTouch>) {
        let _slices = self.branches.collect_composite_branch_touches(out);
        self.tree.collect_tree_condition_touches(out);
    }
}
impl<T: Queryable, const N: usize, Ps: JoinLeaves<H>, H> BindInput<H> for JoinPlan<T, N, Ps> {
    type Source = <Ps::Backend as JoinBackend>::Source<T>;
    fn attach(self, handles: H) -> Self::Source {
        Ps::Backend::into_source(self.into_tree(handles))
    }
}
