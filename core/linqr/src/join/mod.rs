//! Deferred joins and relationship filters. Each predicate uses a schema with separate field ranges
//! for the two inputs, including when both occurrences have the same entity type.
use crate::collections::{MemSource, try_run};
use crate::entity::NotAColumn;
use crate::exec::{Answer, AnswerOf, InMemory};
use crate::group::{Measure, SumTotal, Summable, TotalOf};
use crate::ir::*;
use crate::query::{IntoFilter, IntoSelect, LinqSource, Query};
use std::any::Any;
use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

mod memory;
mod plan;
mod qualify;
mod tree;
pub use memory::*;
pub use plan::*;
pub use qualify::RelatedSum;
pub use tree::*;

pub(super) type SplitSemiJoin = (Vec<(FieldId, FieldId)>, Option<JoinExpression>);

/// A captured join condition with two distinct row roles and no data handles.
pub struct Rel<L, R> {
    on: Result<JoinExpression, EvalError>,
    roles: PhantomData<fn(L, R)>,
}

impl<L: Queryable, R: Queryable> Rel<L, R> {
    /// Captures a reusable join predicate between a left entity `L` and a right entity `R`.
    pub fn new<O: IntoFilter<Pair<L, R>>>(f: impl Fn(&L::Proxy, &R::Proxy) -> O) -> Self {
        Self {
            on: predicate::<Pair<L, R>, O>(|p| f(&p.0, &p.1)),
            roles: PhantomData,
        }
    }

    /// Bind the right role. The same declaration can be used on other sources.
    pub fn on<I: JoinInput<Row = R>>(&self, input: I) -> Edge<I, L, R::Proxy, bool, (), L> {
        Relationship {
            input,
            key: Key::Saved(self.on.clone()),
            criterion: (),
            proxy: PhantomData,
            left: PhantomData,
        }
    }
}

// Only the enclosing join knows the complete signature of an inline predicate.
// A saved two-row declaration has already lowered it with both row types known.
enum Key<F> {
    Inline(F),
    Saved(Result<JoinExpression, EvalError>),
}

/// A right input, its join condition and any per-parent requirement.
pub struct Relationship<I, P, F, C = (), L = ()> {
    input: I,
    key: Key<F>,
    criterion: C,
    proxy: PhantomData<fn(&P)>,
    left: PhantomData<fn(L)>,
}

type Edge<I, L, P, O, C = (), Tag = ()> =
    Relationship<I, P, fn(&<L as Queryable>::Proxy, &P) -> O, C, Tag>;

impl<I, P, F, C, Tag> Relationship<I, P, F, C, Tag> {
    fn split<Shape: Queryable, O: IntoFilter<Shape>>(
        self,
        apply: impl Fn(&F, &Shape::Proxy) -> O,
    ) -> (I, Result<JoinExpression, EvalError>, C) {
        let on = match self.key {
            Key::Inline(f) => predicate::<Shape, O>(|p| apply(&f, p)),
            Key::Saved(on) => on,
        };
        (self.input, on, self.criterion)
    }
}

/// Attaches an inline join predicate to a right-hand join input.
pub trait On: JoinInput + Sized {
    /// Pairs this input with a join predicate `predicate` to form a [`Relationship`].
    fn on<F>(self, predicate: F) -> Relationship<Self, <Self::Row as Queryable>::Proxy, F> {
        Relationship {
            input: self,
            key: Key::Inline(predicate),
            criterion: (),
            proxy: PhantomData,
            left: PhantomData,
        }
    }
}
impl<I: JoinInput> On for I {}

/// Emit one result per matching pair.
pub trait Join<D>: Sized {
    /// Resulting joined query or plan.
    type Output;
    /// Performs an inner join with `relationship`.
    fn join(self, relationship: D) -> Self::Output;
}

/// Keep unmatched left rows with an absent right side.
pub trait LeftJoin<D>: Sized {
    /// Resulting left-joined query or plan.
    type Output;
    /// Performs a left outer join with `relationship`.
    fn left_join(self, relationship: D) -> Self::Output;
}

/// Filter left rows by a relationship without multiplying them.
pub trait With<D>: Sized {
    /// Resulting semi-joined or anti-joined query or plan.
    type Output;
    /// Keeps left rows that satisfy `relationship` (semi-join).
    fn with(self, relationship: D) -> Self::Output;
    /// Keeps left rows that do not satisfy `relationship` (anti-join).
    fn without(self, relationship: D) -> Self::Output;
}

/// Source integration for joined queries.
#[doc(hidden)]
pub trait JoinSource: LinqSource {
    type Backend: JoinBackend;
    fn join_leaf(self, plan: LogicalPlan<Self::Entity>) -> Self::Backend;
}

#[doc(hidden)]
pub trait JoinInput: Sized {
    type Row: Queryable;
    type Backend: JoinBackend;
    type Source: JoinSource<Entity = Self::Row, Backend = Self::Backend>;
    type Spec: BindInput<Self::Handles, Source = Self::Source>;
    type Handles;
    fn into_branch(self) -> (Branch<Self::Row, Self::Spec>, Self::Handles);

    fn into_source_plan(self) -> (Self::Source, Plan<Self::Row>) {
        let (branch, handles) = self.into_branch();
        (
            branch.input.attach(handles),
            Plan::from_logical(branch.plan),
        )
    }
}
impl<S: JoinSource> JoinInput for S {
    type Row = S::Entity;
    type Backend = S::Backend;
    type Source = S;
    type Spec = ();
    type Handles = S;
    fn into_branch(self) -> (Branch<Self::Row, ()>, S) {
        (
            Branch {
                input: (),
                plan: S::Entity::plan().logical,
            },
            self,
        )
    }
}
impl<S: JoinSource, M: WholeRowMode, I: QueryInput<S>> JoinInput for Query<S, S::Entity, M, I> {
    type Row = S::Entity;
    type Backend = S::Backend;
    type Source = S;
    type Spec = I::Spec;
    type Handles = I::Handles;
    fn into_branch(self) -> (Branch<Self::Row, I::Spec>, I::Handles) {
        let (input, handles) = self.source.split();
        (
            Branch {
                input,
                plan: self.plan.logical,
            },
            handles,
        )
    }
}

/// Receivers for the initial join. Raw vectors enter through derived struct rows
/// so the prelude preserves the standard library's string and slice join methods.
#[doc(hidden)]
pub trait JoinStart: JoinInput {}
impl<S: JoinSource, M: WholeRowMode, I: QueryInput<S>> JoinStart for Query<S, S::Entity, M, I> {}
impl<'a, E: crate::collections::VecElement + 'a> JoinStart for &'a Vec<E> where
    E::Row: Field<Leaf = NotAColumn>
{
}
impl<T: Queryable + Field<Leaf = NotAColumn>> JoinStart for &VecDeque<T> {}
impl<T: Queryable + Field<Leaf = NotAColumn>, const N: usize> JoinStart for &[T; N] {}
impl<T: Queryable + Field<Leaf = NotAColumn>> JoinStart for &BTreeSet<T> {}
impl<T: Queryable + Field<Leaf = NotAColumn>, H> JoinStart for &HashSet<T, H> {}
impl<K, T: Queryable + Field<Leaf = NotAColumn>> JoinStart for &BTreeMap<K, T> {}
impl<K, T: Queryable + Field<Leaf = NotAColumn>, H> JoinStart for &HashMap<K, T, H> {}
impl<S: MemSource + Clone> JoinStart for &crate::scoped::Scoped<S>
where
    Self: JoinSource,
    S::Entity: Field<Leaf = NotAColumn>,
{
}

/// A typed expression with concrete field occurrences and its own bound parameters.
#[doc(hidden)]
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "cannot implicitly join sources from different backends (`{Self}` vs `{B}`)",
    label = "this source uses a different execution backend than the left side",
    note = "use locally((left, right), max_rows) to execute an explicit cross-source join with column pruning and key pushdown"
)]
pub trait SameBackend<B> {}
impl<B> SameBackend<B> for B {}

impl<I, J, L, R, P, O, Tag> Join<Edge<J, L, P, O, (), Tag>> for I
where
    I: JoinStart<Row = L>,
    J: JoinInput<Row = R, Backend = I::Backend>,
    J::Backend: SameBackend<I::Backend>,
    L: Queryable,
    R: Queryable<Proxy = P>,
    O: IntoFilter<Pair<L, R>>,
{
    type Output = Joined<
        I::Backend,
        Pair<L, R>,
        2,
        (InputBranch<I>, InputBranch<J>),
        (I::Handles, J::Handles),
    >;

    fn join(self, edge: Edge<J, L, P, O, (), Tag>) -> Self::Output {
        let (right, on, ()) = edge.split::<Pair<L, R>, _>(|f, p| f(&p.0, &p.1));
        let (left, lh) = self.into_branch();
        let (right, rh) = right.into_branch();
        Joined::new(
            JoinTree::Source(()).append(on, L::LEAVES),
            (left, right),
            (lh, rh),
        )
    }
}

impl<I, J, L, R, P, O, Tag> LeftJoin<Edge<J, L, P, O, (), Tag>> for I
where
    I: JoinStart<Row = L>,
    J: JoinInput<Row = R, Backend = I::Backend>,
    J::Backend: SameBackend<I::Backend>,
    L: Queryable,
    R: Queryable<Proxy = P> + OptionalField,
    R::OptProxy: QProxy,
    O: IntoFilter<Pair<L, R>>,
{
    type Output = Joined<
        I::Backend,
        Pair<L, NullableRow<R>>,
        2,
        (InputBranch<I>, Branch<R, J::Spec, true>),
        (I::Handles, J::Handles),
    >;

    fn left_join(self, edge: Edge<J, L, P, O, (), Tag>) -> Self::Output {
        let (right, on, ()) = edge.split::<Pair<L, R>, _>(|f, p| f(&p.0, &p.1));
        let (left, lh) = self.into_branch();
        let (right, rh) = right.into_branch();
        Joined::new(
            JoinTree::Source(()).append_left(on, L::LEAVES, <R as Queryable>::LEAVES),
            (left, right.into_left()),
            (lh, rh),
        )
    }
}

type InputBranch<I> = Branch<<I as JoinInput>::Row, <I as JoinInput>::Spec>;
type RelatedQuery<I, J> = Query<
    <<I as JoinInput>::Backend as RelationshipBackend<<I as JoinInput>::Source>>::Filtered,
    <I as JoinInput>::Row,
    WholeRow,
    Bound<
        RelatedPlan<InputBranch<I>, InputBranch<J>>,
        (<I as JoinInput>::Handles, <J as JoinInput>::Handles),
    >,
>;

impl<I, J, L, R, P, O, C, Tag> With<Edge<J, L, P, O, C, Tag>> for I
where
    I: JoinInput<Row = L>,
    I::Backend: RelationshipBackend<I::Source>,
    J: JoinInput<Row = R, Backend = I::Backend>,
    J::Backend: SameBackend<I::Backend>,
    L: Queryable,
    R: Queryable<Proxy = P>,
    O: IntoFilter<Pair<L, R>>,
    C: Into<qualify::Test<R>>,
{
    type Output = RelatedQuery<I, J>;

    fn with(self, edge: Edge<J, L, P, O, C, Tag>) -> Self::Output {
        related(self, edge, true)
    }

    fn without(self, edge: Edge<J, L, P, O, C, Tag>) -> Self::Output {
        related(self, edge, false)
    }
}

fn related<I, J, P, O, C, Tag>(
    left: I,
    edge: Edge<J, I::Row, P, O, C, Tag>,
    presence: bool,
) -> RelatedQuery<I, J>
where
    I: JoinInput,
    I::Backend: RelationshipBackend<I::Source>,
    J: JoinInput<Backend = I::Backend>,
    J::Row: Queryable<Proxy = P>,
    O: IntoFilter<Pair<I::Row, J::Row>>,
    C: Into<qualify::Test<J::Row>>,
{
    let (right, on, criterion) = edge.split::<Pair<I::Row, J::Row>, _>(|f, p| f(&p.0, &p.1));
    let (left, lh) = left.into_branch();
    let (right, rh) = right.into_branch();
    Query::from_input(
        Bound {
            spec: RelatedPlan::new(left, right, on, criterion.into(), presence),
            handles: (lh, rh),
        },
        I::Row::plan(),
    )
}

impl<B, T, const N: usize, Ps, H> Joined<B, T, N, Ps, H> {
    fn new(tree: JoinTree<()>, branches: Ps, handles: H) -> Self {
        Self {
            plan: JoinPlan {
                tree,
                branches,
                shape: PhantomData,
            },
            handles,
            backend: PhantomData,
        }
    }
    /// The complete join, independent of the original source handles.
    pub fn plan(&self) -> JoinPlan<T, N, Ps>
    where
        Ps: Clone,
    {
        self.plan.clone()
    }

    fn into_tree(self) -> JoinTree<B>
    where
        Ps: JoinLeaves<H, Backend = B>,
    {
        self.plan.into_tree(self.handles)
    }

    fn filter(mut self, condition: Result<JoinExpression, EvalError>) -> Self {
        self.plan.tree = match condition {
            Ok(condition) => JoinTree::Filter(Box::new(self.plan.tree), condition),
            Err(error) => JoinTree::Invalid(error),
        };
        self
    }
}

macro_rules! joined_scope {
    ($arity:literal, $shape:ty; $($ty:ident => $($field:tt),+);+) => {
        impl<Backend: JoinBackend, Ps: JoinLeaves<H,Backend=Backend>, H, $($ty: Queryable),+> Joined<Backend, $shape, $arity, Ps,H> {
            /// Filters joined rows using a predicate over each joined side's proxy.
            pub fn query<Out: IntoFilter<$shape>>(self, f: impl Fn($(&$ty::Proxy),+) -> Out) -> Self {
                self.filter(predicate::<$shape, Out>(|p| f($(&p$(.$field)+),+)))
            }

            /// Projects each matching joined tuple into a [`Queryable`] output `P::Out` (a value,
            /// tuple of up to eight columns, or `#[derive(Projection)]` struct), returning an
            /// ordinary [`Query`] stream supporting `.query(..)`, `.group_by(..)`, `.aggregate(..)`,
            /// `.order_by(..)`, `.skip(..)`, `.take(..)`, `.distinct()`, `.stream()`, and `.chunks(..)`.
            pub fn select<P, F>(
                self,
                f: F,
            ) -> Query<Backend::Source<$shape>, P::Out, Projected, Bound<JoinPlan<$shape,$arity,Ps>,H>>
            where
                P: IntoSelect<$shape>,
                F: Fn($(&$ty::Proxy),+) -> P,
            {
                Query::from_input(
                    Bound { spec: self.plan, handles: self.handles },
                    <$shape>::plan().select(|p| f($(&p$(.$field)+),+)),
                )
            }

            /// Adds the selected values with checked arithmetic.
            pub fn sum<M: IntoSelect<$shape>>(
                self,
                f: impl Fn($(&$ty::Proxy),+) -> M,
            ) -> AnswerOf<Backend::Source<$shape>, crate::Question<$shape, crate::question::Measures<TotalOf<M::Out>>>>
            where
                M::Out: Measure,
                <M::Out as Measure>::Base: Summable,
                (): Answer<Backend::Source<$shape>, crate::Question<$shape, crate::question::Measures<TotalOf<M::Out>>>>,
            {
                Backend::into_source::<$shape>(self.into_tree()).sum(|p| f($(&p$(.$field)+),+))
            }

            /// Counts matching joined rows.
            pub fn count(
                self,
            ) -> AnswerOf<Backend::Source<$shape>, crate::Question<$shape, crate::question::RowCount>>
            where
                (): Answer<Backend::Source<$shape>, crate::Question<$shape, crate::question::RowCount>>,
            {
                Backend::into_source::<$shape>(self.into_tree()).count()
            }

            /// Returns whether at least one matching joined row exists.
            pub fn exists(
                self,
            ) -> AnswerOf<Backend::Source<$shape>, crate::Question<$shape, crate::question::Exists>>
            where
                (): Answer<Backend::Source<$shape>, crate::Question<$shape, crate::question::Exists>>,
            {
                Backend::into_source::<$shape>(self.into_tree()).exists()
            }
        }
    };
}

macro_rules! next_join {
    ($arity:literal, $shape:ty, $($n:tt : $ps:ident $h:ident),+; $($ty:ident => $($field:tt),+);+) => {
        impl<Backend, I, R, P, O, $($ps, $h,)+ $($ty),+> Join<Relationship<I, P, fn($(&$ty::Proxy,)+ &P) -> O>>
            for Joined<Backend, $shape, $arity, ($($ps,)+),($($h,)+)>
        where
            Backend: JoinBackend,
            I: JoinInput<Row = R, Backend = Backend>,
            R: Queryable<Proxy = P>,
            O: IntoFilter<Pair<$shape, R>>,
            $($ty: Queryable),+
        {
            type Output = Joined<Backend, Pair<$shape, R>, { $arity + 1 }, ($($ps,)+ InputBranch<I>), ($($h,)+ I::Handles)>;
            fn join(self, next: Relationship<I, P, fn($(&$ty::Proxy,)+ &P) -> O>) -> Self::Output {
                let (right, on, ()) = next.split::<Pair<$shape, R>, _>(|f, p| f($(&p.0$(.$field)+,)+ &p.1));
                let (right, rh) = right.into_branch();
                Joined::new(self.plan.tree.append(on, <$shape>::LEAVES), ($(self.plan.branches.$n,)+ right), ($(self.handles.$n,)+ rh))
            }
        }

        impl<Backend, I, R, P, O, $($ps, $h,)+ $($ty),+> LeftJoin<Relationship<I, P, fn($(&$ty::Proxy,)+ &P) -> O>>
            for Joined<Backend, $shape, $arity, ($($ps,)+),($($h,)+)>
        where
            Backend: JoinBackend,
            I: JoinInput<Row = R, Backend = Backend>,
            R: Queryable<Proxy = P> + OptionalField,
            R::OptProxy: QProxy,
            O: IntoFilter<Pair<$shape, R>>,
            $($ty: Queryable),+
        {
            type Output = Joined<Backend, Pair<$shape, NullableRow<R>>, { $arity + 1 },
                ($($ps,)+ Branch<R, I::Spec, true>), ($($h,)+ I::Handles)>;
            fn left_join(self, next: Relationship<I, P, fn($(&$ty::Proxy,)+ &P) -> O>) -> Self::Output {
                let (right, on, ()) = next.split::<Pair<$shape, R>, _>(|f, p| f($(&p.0$(.$field)+,)+ &p.1));
                let (right, rh) = right.into_branch();
                Joined::new(self.plan.tree.append_left(on, <$shape>::LEAVES, <R as Queryable>::LEAVES),
                    ($(self.plan.branches.$n,)+ right.into_left()), ($(self.handles.$n,)+ rh))
            }
        }
    };
}

joined_scope!(2, Pair<A, B>; A => 0; B => 1);
joined_scope!(3, Pair<Pair<A, B>, C>; A => 0,0; B => 0,1; C => 1);
joined_scope!(4, Pair<Pair<Pair<A, B>, C>, D>; A => 0,0,0; B => 0,0,1; C => 0,1; D => 1);
next_join!(2, Pair<A, B>, 0:P0 H0, 1:P1 H1; A => 0; B => 1);
next_join!(3, Pair<Pair<A, B>, C>, 0:P0 H0, 1:P1 H1, 2:P2 H2; A => 0,0; B => 0,1; C => 1);
