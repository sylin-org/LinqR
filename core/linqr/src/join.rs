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

mod plan;
mod qualify;
pub use plan::*;
pub use qualify::RelatedSum;

type SplitSemiJoin = (Vec<(FieldId, FieldId)>, Option<JoinExpression>);

/// A captured join condition with two distinct row roles and no data handles.
pub struct Rel<L, R> {
    on: Result<JoinExpression, EvalError>,
    roles: PhantomData<fn(L, R)>,
}

impl<L: Queryable, R: Queryable> Rel<L, R> {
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

pub trait On: JoinInput + Sized {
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
    type Output;
    fn join(self, relationship: D) -> Self::Output;
}

/// Keep unmatched left rows with an absent right side.
pub trait LeftJoin<D>: Sized {
    type Output;
    fn left_join(self, relationship: D) -> Self::Output;
}

/// Filter left rows by a relationship without multiplying them.
pub trait With<D>: Sized {
    type Output;
    fn with(self, relationship: D) -> Self::Output;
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
#[derive(Clone)]
pub struct JoinExpression {
    pub schema: &'static Schema,
    pub arena: Arc<PlanArena>,
    pub root: ExprId,
}

#[doc(hidden)]
#[derive(Clone)]
pub enum JoinTree<B> {
    Source(B),
    Invalid(EvalError),
    Filter(Box<Self>, JoinExpression),
    Inner {
        left: Box<Self>,
        right: B,
        on: JoinExpression,
        left_width: usize,
    },
    Left {
        left: Box<Self>,
        right: B,
        on: JoinExpression,
        left_width: usize,
        right_width: usize,
    },
}

/// Translate the sorted field demand of a flat join into one input's coordinates.
pub(crate) fn local_fields(used: &BTreeSet<FieldId>, offset: usize, width: usize) -> Vec<FieldId> {
    let Ok(first) = u16::try_from(offset) else {
        return Vec::new();
    };
    used.range(FieldId(first)..)
        .map(|id| usize::from(id.0) - offset)
        .take_while(|&i| i < width)
        .map(|i| FieldId(i as u16))
        .collect()
}

impl<B> JoinTree<B> {
    pub(crate) fn visit_fields(&self, visit: &mut impl FnMut(FieldId)) {
        let (left, expr) = match self {
            Self::Source(_) | Self::Invalid(_) => return,
            Self::Filter(left, expr) => (left, expr),
            Self::Inner { left, on, .. } | Self::Left { left, on, .. } => (left, on),
        };
        left.visit_fields(visit);
        expr.arena.visit_fields(expr.root, visit);
    }

    /// Collects the local `FieldId`s referenced by `on`, `Filter`, or `tail_mentions` for each
    /// branch in encounter order so storage compilers can prune unused columns per branch.
    pub fn needed_branch_fields(
        &self,
        branch_widths: &[usize],
        tail_mentions: impl Fn(FieldId) -> bool,
    ) -> Vec<Vec<FieldId>> {
        let total: usize = branch_widths.iter().sum();
        let mut used: BTreeSet<_> = (0..total)
            .map(|i| FieldId(i as u16))
            .filter(|&id| tail_mentions(id))
            .collect();
        self.visit_fields(&mut |id| {
            used.insert(id);
        });

        let mut offset = 0;
        branch_widths
            .iter()
            .map(|&width| {
                let fields = local_fields(&used, offset, width);
                offset += width;
                fields
            })
            .collect()
    }
}

#[doc(hidden)]
pub trait JoinedTreeSource: LinqSource {
    type Backend;
    fn join_tree(&self) -> Option<&JoinTree<Self::Backend>>;
}

#[doc(hidden)]
pub trait JoinBackend: Sized {
    type Family;
    type Source<Shape: Queryable>: JoinedTreeSource<Entity = Shape, Backend = Self>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape>;
}

/// Source integration for relationship filters that preserve the left row type.
#[doc(hidden)]
pub trait RelationshipBackend<S: JoinSource<Backend = Self>>: JoinBackend {
    type Filtered: LinqSource<Entity = S::Entity>;

    fn related(
        left: S,
        plan: LogicalPlan<S::Entity>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self::Filtered;
}

/// A joined multi-relation source over a synthetic [`Pair`] schema (`Shape`), produced when a
/// [`Joined`] query projects via `.select(..)` or executes a pipeline terminal.
pub struct JoinedSource<B, Shape> {
    tree: JoinTree<B>,
    shape: PhantomData<fn() -> Shape>,
}

impl<B, Shape> JoinedSource<B, Shape> {
    #[doc(hidden)]
    pub fn new(tree: JoinTree<B>) -> Self {
        Self {
            tree,
            shape: PhantomData,
        }
    }

    #[doc(hidden)]
    pub fn tree(&self) -> &JoinTree<B> {
        &self.tree
    }

    #[doc(hidden)]
    pub fn into_tree(self) -> JoinTree<B> {
        self.tree
    }
}

impl<B: Clone, Shape> Clone for JoinedSource<B, Shape> {
    fn clone(&self) -> Self {
        Self::new(self.tree.clone())
    }
}

impl<B: JoinBackend, Shape: Queryable> LinqSource for JoinedSource<B, Shape> {
    type Entity = Shape;
    type Family = B::Family;
}

impl<B: JoinBackend, Shape: Queryable> crate::FirstRow for JoinedSource<B, Shape> {}

impl<B: JoinBackend, Shape: Queryable> JoinedTreeSource for JoinedSource<B, Shape> {
    type Backend = B;
    fn join_tree(&self) -> Option<&JoinTree<Self::Backend>> {
        Some(&self.tree)
    }
}

/// A deferred query over two or more row bindings.
pub struct Joined<B, T, const N: usize, Ps, H> {
    plan: JoinPlan<T, N, Ps>,
    handles: H,
    backend: PhantomData<fn() -> B>,
}

// Each occurrence gets its own field range in a synthetic scope row.
// Unreferenced columns remain raw `Scalar`s so column pruning never decodes unused fields.
#[doc(hidden)]
pub struct Pair<L, R>(Vec<Scalar>, PhantomData<fn() -> (L, R)>);
impl<L: Queryable, R: Queryable> FromRow for Pair<L, R> {
    const WIDTH: usize = L::LEAVES + R::LEAVES;
    fn try_from_row(it: &mut dyn Iterator<Item = Scalar>) -> Result<Self, DecodeError> {
        let mut vals = Vec::with_capacity(Self::WIDTH);
        for _ in 0..Self::WIDTH {
            vals.push(
                it.next()
                    .ok_or_else(|| DecodeError("joined row shorter than schema width".into()))?,
            );
        }
        Ok(Self(vals, PhantomData))
    }
}
#[doc(hidden)]
pub struct PairProxy<L, R>(L::Proxy, R::Proxy)
where
    L: Queryable,
    R: Queryable;
impl<L: Queryable, R: Queryable> QProxy for PairProxy<L, R> {
    type Fields = (<L::Proxy as QProxy>::Fields, <R::Proxy as QProxy>::Fields);
    fn fields_at(base: u16) -> Self::Fields {
        (
            L::Proxy::fields_at(base),
            R::Proxy::fields_at(base + L::LEAVES as u16),
        )
    }
    fn checked_base(&self) -> Result<u16, CaptureError> {
        self.0.checked_base()
    }
}

impl<L: Queryable, R: Queryable> Queryable for Pair<L, R> {
    type Proxy = PairProxy<L, R>;
    const NAME: &'static str = "Join";
    const LEAVES: usize = L::LEAVES + R::LEAVES;
    const KEY: &'static [FieldId] = &[];

    fn push_columns(prefix: &[&'static str], out: &mut Vec<ColumnDef>) {
        let mut path = prefix.to_vec();
        path.push("left");
        L::push_columns(&path, out);
        *path.last_mut().unwrap() = "right";
        R::push_columns(&path, out);
    }
    fn schema() -> &'static Schema {
        crate::flat::schema::<Self>()
    }
    fn make_proxy_at(probe: crate::capture::Probe, field: u16) -> Self::Proxy {
        PairProxy(
            L::make_proxy_at(probe, field),
            R::make_proxy_at(probe, field + L::LEAVES as u16),
        )
    }
    fn field_scalar(&self, field: FieldId) -> Scalar {
        self.0[usize::from(field.0)].clone()
    }
    fn duplicate(&self) -> Self {
        Self(self.0.clone(), PhantomData)
    }
}

/// Null-padded right-side row wrapper produced by `left_join`.
#[doc(hidden)]
pub struct NullableRow<R>(pub Option<R>);

impl<R> FromRow for NullableRow<R>
where
    R: Queryable + OptionalField,
    R::OptProxy: QProxy,
{
    const WIDTH: usize = {
        let _ = crate::entity::require_left_join_witness::<R>();
        <R as Queryable>::LEAVES
    };
    fn try_from_row(it: &mut dyn Iterator<Item = Scalar>) -> Result<Self, DecodeError> {
        let _ = const { crate::entity::require_left_join_witness::<R>() };
        R::opt_try_from_row(it).map(Self)
    }
}

impl<R> Queryable for NullableRow<R>
where
    R: Queryable + OptionalField,
    R::OptProxy: QProxy,
{
    type Proxy = R::OptProxy;
    const NAME: &'static str = R::NAME;
    const LEAVES: usize = <R as Queryable>::LEAVES;
    const KEY: &'static [FieldId] = &[];

    fn push_columns(prefix: &[&'static str], out: &mut Vec<ColumnDef>) {
        let _ = const { crate::entity::require_left_join_witness::<R>() };
        let start = out.len();
        R::push_columns(prefix, out);
        ColumnDef::optional_object(&mut out[start..], prefix.len());
    }
    fn schema() -> &'static Schema {
        crate::flat::schema::<Self>()
    }
    fn make_proxy_at(probe: crate::capture::Probe, field_base: u16) -> Self::Proxy {
        R::make_opt_proxy_at(probe, field_base)
    }
    fn field_scalar(&self, f: FieldId) -> Scalar {
        R::opt_scalar_at(&self.0, f.0 as usize)
    }
    fn duplicate(&self) -> Self {
        Self(R::opt_duplicate(&self.0))
    }
}

fn predicate<T: Queryable, O: IntoFilter<T>>(
    f: impl Fn(&T::Proxy) -> O,
) -> Result<JoinExpression, EvalError> {
    let schema = T::schema();
    let mut arena = PlanArena::for_schema(schema);
    let root = O::lower(&mut arena, f);
    if let Some(error) = arena.capture_error() {
        return Err(EvalError::Capture(error));
    }
    Ok(JoinExpression {
        schema,
        arena: Arc::new(arena),
        root,
    })
}

impl JoinExpression {
    pub(crate) fn matches<'a>(
        &'a self,
        row: &dyn Fn(FieldId) -> FieldValue<'a>,
    ) -> Result<bool, EvalError> {
        Ok(
            eval_fields(&self.arena.nodes, &self.arena.params, self.root, row)?
                == Scalar::Bool(true),
        )
    }

    /// Splits a semi-join predicate into non-null equijoin key pairs `(left, right)` plus an
    /// optional correlated residual predicate over `(left, right)`.
    pub fn split_semi_join_predicate(&self, left_width: usize) -> Result<SplitSemiJoin, EvalError> {
        if let Some(error) = self.arena.capture_error() {
            return Err(EvalError::Capture(error));
        }
        fn collect(
            expr: &JoinExpression,
            id: ExprId,
            left_width: usize,
            pairs: &mut Vec<(FieldId, FieldId)>,
            rest: &mut Vec<ExprId>,
        ) {
            match expr.arena.node(id) {
                ExprNode::And(items) if !items.is_empty() => {
                    for &item in items {
                        collect(expr, item, left_width, pairs, rest);
                    }
                }
                ExprNode::Cmp(CmpOp::Eq, a, b) => {
                    if let (ExprNode::Field(a), ExprNode::Field(b)) =
                        (expr.arena.node(*a), expr.arena.node(*b))
                    {
                        let (a, b) = if a < b { (*a, *b) } else { (*b, *a) };
                        if usize::from(a.0) < left_width
                            && usize::from(b.0) >= left_width
                            && !expr.schema.col(a).nullable
                            && !expr.schema.col(b).nullable
                        {
                            pairs.push((a, FieldId(b.0 - left_width as u16)));
                            return;
                        }
                    }
                    rest.push(id);
                }
                _ => rest.push(id),
            }
        }
        let mut pairs = Vec::new();
        let mut rest = Vec::new();
        collect(self, self.root, left_width, &mut pairs, &mut rest);
        let residual = if rest.is_empty() {
            None
        } else {
            let mut arena = PlanArena::for_schema(self.schema);
            let mut root = arena.import_expr(&self.arena, rest[0]);
            for &id in &rest[1..] {
                let next = arena.import_expr(&self.arena, id);
                root = arena.mk_and(root, next);
            }
            if let Some(error) = arena.capture_error() {
                return Err(EvalError::Capture(error));
            }
            Some(JoinExpression {
                schema: self.schema,
                arena: Arc::new(arena),
                root,
            })
        };
        Ok((pairs, residual))
    }

    /// Accepts non-null equijoins (single `a == b` or conjunction of `a == b` predicates) between
    /// separate bindings. Return the local field IDs, including the left occurrence's offset.
    pub fn equality_key_pairs(
        &self,
        left_width: usize,
    ) -> Result<Vec<(FieldId, FieldId)>, EvalError> {
        let problem = EvalError::UnsupportedJoin(
            "join requires equality between non-null fields from the two inputs",
        );
        fn collect(
            expr: &JoinExpression,
            id: ExprId,
            left_width: usize,
            problem: EvalError,
            out: &mut Vec<(FieldId, FieldId)>,
        ) -> Result<(), EvalError> {
            match expr.arena.node(id) {
                ExprNode::And(items) if !items.is_empty() => {
                    for &item in items {
                        collect(expr, item, left_width, problem.clone(), out)?;
                    }
                    Ok(())
                }
                ExprNode::Cmp(CmpOp::Eq, a, b) => {
                    let (ExprNode::Field(a), ExprNode::Field(b)) =
                        (expr.arena.node(*a), expr.arena.node(*b))
                    else {
                        return Err(problem);
                    };
                    let (a, b) = if a < b { (*a, *b) } else { (*b, *a) };
                    if usize::from(a.0) >= left_width
                        || usize::from(b.0) < left_width
                        || expr.schema.col(a).nullable
                        || expr.schema.col(b).nullable
                    {
                        return Err(problem);
                    }
                    out.push((a, FieldId(b.0 - left_width as u16)));
                    Ok(())
                }
                _ => Err(problem),
            }
        }
        let mut pairs = Vec::new();
        collect(self, self.root, left_width, problem, &mut pairs)?;
        if pairs.is_empty() {
            return Err(EvalError::UnsupportedJoin(
                "join requires equality between non-null fields from the two inputs",
            ));
        }
        Ok(pairs)
    }

    /// The first join contract accepts non-null equijoins between separate bindings.
    /// Return the local field IDs, including the left occurrence's offset.
    pub fn equality_keys(&self, left_width: usize) -> Result<(FieldId, FieldId), EvalError> {
        let pairs = self.equality_key_pairs(left_width)?;
        if pairs.len() == 1 {
            Ok(pairs[0])
        } else {
            Err(EvalError::UnsupportedJoin(
                "join requires equality between non-null fields from the two inputs",
            ))
        }
    }
}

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

impl JoinTree<()> {
    fn append(self, on: Result<JoinExpression, EvalError>, left_width: usize) -> Self {
        match on {
            Ok(on) => JoinTree::Inner {
                left: Box::new(self),
                right: (),
                on,
                left_width,
            },
            Err(error) => JoinTree::Invalid(error),
        }
    }

    fn append_left(
        self,
        on: Result<JoinExpression, EvalError>,
        left_width: usize,
        right_width: usize,
    ) -> Self {
        match on {
            Ok(on) => JoinTree::Left {
                left: Box::new(self),
                right: (),
                on,
                left_width,
                right_width,
            },
            Err(error) => JoinTree::Invalid(error),
        }
    }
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
            pub fn query<Out: IntoFilter<$shape>>(self, f: impl Fn($(&$ty::Proxy),+) -> Out) -> Self {
                self.filter(predicate::<$shape, Out>(|p| f($(&p$(.$field)+),+)))
            }

            /// Projects each matching joined tuple into a [`Queryable`] output `P::Out` (a value,
            /// tuple of up to eight columns, or `#[derive(Projection)]` struct), returning an
            /// ordinary [`Query`] stream supporting `.query(..)`, `.group_by(..)`, `.aggregate(..)`,
            /// `.order_by(..)`, `.skip(..)`, `.take(..)`, `.distinct()`, `.rows()`, and `.pages(..)`.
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

            pub fn count(
                self,
            ) -> AnswerOf<Backend::Source<$shape>, crate::Question<$shape, crate::question::RowCount>>
            where
                (): Answer<Backend::Source<$shape>, crate::Question<$shape, crate::question::RowCount>>,
            {
                Backend::into_source::<$shape>(self.into_tree()).count()
            }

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

struct Rows<'a> {
    len: usize,
    read: Box<dyn Fn(usize, FieldId) -> Scalar + 'a>,
    refs: Vec<&'a dyn Any>,
}

#[doc(hidden)]
pub struct MemoryJoin<'a> {
    read: Box<dyn FnOnce() -> Result<Rows<'a>, EvalError> + 'a>,
    indexes: Option<&'a RelationshipIndexes>,
}

type RelationshipIndex = Arc<HashSet<Scalar>>;
type RelationshipIndexes = Mutex<HashMap<FieldId, RelationshipIndex>>;

/// An immutable in-memory right input with lazily built relationship key indexes.
pub struct Indexed<S> {
    source: S,
    indexes: RelationshipIndexes,
}

/// Reuse right-side key indexes across relationship filters.
pub trait IndexRelationships: MemSource + Copy {
    /// Retain a shared view of the source. Its row values must stay fixed while indexed.
    fn indexed(self) -> Indexed<Self> {
        Indexed {
            source: self,
            indexes: Mutex::default(),
        }
    }
}

impl<S: MemSource + Copy> IndexRelationships for S {}

impl<S: MemSource> LinqSource for &Indexed<S> {
    type Entity = S::Entity;
    type Family = InMemory;
}

impl<S: MemSource> crate::FirstRow for &Indexed<S> {}

impl<'a, S: MemSource + Copy + 'a> JoinSource for &'a Indexed<S> {
    type Backend = MemoryJoin<'a>;

    fn join_leaf(self, plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        let unmodified = plan.is_empty_plan();
        let mut leaf = memory_leaf(self.source, plan);
        if unmodified {
            leaf.indexes = Some(&self.indexes);
        }
        leaf
    }
}

impl MemoryJoin<'_> {
    fn keys(self, field: FieldId) -> Result<RelationshipIndex, EvalError> {
        let build = || {
            let rows = (self.read)()?;
            let mut keys = HashSet::new();
            for i in 0..rows.len {
                let key = (rows.read)(i, field).checked()?;
                if key != Scalar::Null {
                    keys.insert(key);
                }
            }
            Ok(Arc::new(keys))
        };
        if let Some(indexes) = self.indexes {
            let mut indexes = indexes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(index) = indexes.get(&field) {
                return Ok(Arc::clone(index));
            }
            let index = build()?;
            indexes.insert(field, Arc::clone(&index));
            Ok(index)
        } else {
            build()
        }
    }
}

impl<'a, E: crate::collections::VecElement + 'a> JoinSource for &'a Vec<E> {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, T: Queryable> JoinSource for &'a VecDeque<T> {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, T: Queryable> JoinSource for &'a [T] {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, T: Queryable, const N: usize> JoinSource for &'a [T; N] {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, T: Queryable> JoinSource for &'a BTreeSet<T> {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, T: Queryable, H> JoinSource for &'a HashSet<T, H> {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, K, T: Queryable> JoinSource for &'a BTreeMap<K, T> {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, K, T: Queryable, H> JoinSource for &'a HashMap<K, T, H> {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, S: MemSource + JoinSource<Backend = MemoryJoin<'a>> + 'a> JoinSource
    for crate::scoped::OwnedScoped<S>
where
    S::Item: 'a,
{
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        let (inner, scope) = self.0.into_scoped_parts();
        inner.join_leaf(crate::scoped::prepend_scope_logical(&scope, &plan))
    }
}
impl<'a, S: MemSource + JoinSource<Backend = MemoryJoin<'a>> + Clone + 'a> JoinSource
    for &crate::scoped::Scoped<S>
where
    S::Item: 'a,
{
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        crate::scoped::OwnedScoped(self.clone()).join_leaf(plan)
    }
}

fn memory_leaf<'a, S: MemSource + 'a>(source: S, plan: LogicalPlan<S::Entity>) -> MemoryJoin<'a>
where
    S::Item: 'a,
{
    use crate::collections::MemItem;
    let read = Box::new(move || {
        if plan.has_group() {
            // A qualified right branch projects just the matching group keys.
            let key_fields: Vec<FieldId> = plan
                .stages()
                .iter()
                .rev()
                .find_map(|stage| match stage {
                    LogicalStage::Group(spec) => Some(
                        spec.keys
                            .iter()
                            .map(|&k| match plan.arena().node(k) {
                                ExprNode::Field(f) => *f,
                                _ => unreachable!("qualified join group key must be a field"),
                            })
                            .collect(),
                    ),
                    _ => None,
                })
                .unwrap_or_default();
            let keys = crate::collections::try_eval_grouped_scalars(source, &plan)?;
            return Ok(Rows {
                len: keys.len(),
                read: Box::new(move |i, field| {
                    let pos = key_fields
                        .iter()
                        .position(|&f| f == field)
                        .expect("qualified join key field");
                    keys[i][pos].clone()
                }),
                refs: Vec::new(),
            });
        }
        let items = try_run(source, &plan)?;
        let refs: Vec<&'a dyn Any> = items.iter().filter_map(|it| it.borrowed_any()).collect();
        Ok(Rows {
            len: items.len(),
            read: Box::new(move |i, field| items[i].borrow().field_scalar(field)),
            refs,
        })
    });
    MemoryJoin {
        read,
        indexes: None,
    }
}

#[doc(hidden)]
pub struct MemoryRelated<'a, S: MemSource> {
    left: S,
    plan: LogicalPlan<S::Entity>,
    right: MemoryJoin<'a>,
    on: Result<JoinExpression, EvalError>,
    presence: bool,
}

impl<'a, S: JoinSource<Backend = MemoryJoin<'a>> + MemSource> RelationshipBackend<S>
    for MemoryJoin<'a>
{
    type Filtered = MemoryRelated<'a, S>;

    fn related(
        left: S,
        plan: LogicalPlan<S::Entity>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self::Filtered {
        MemoryRelated {
            left,
            plan,
            right,
            on,
            presence,
        }
    }
}

impl<S: MemSource> LinqSource for MemoryRelated<'_, S> {
    type Entity = S::Entity;
    type Family = InMemory;
}

impl<S: MemSource> crate::FirstRow for MemoryRelated<'_, S> {}

impl<'a, S: MemSource + 'a> JoinSource for MemoryRelated<'a, S>
where
    S::Item: 'a,
{
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}

impl<'a, S: MemSource + 'a> JoinStart for MemoryRelated<'a, S>
where
    S::Entity: Field<Leaf = NotAColumn>,
    S::Item: 'a,
{
}

impl<S: MemSource> MemSource for MemoryRelated<'_, S> {
    type Item = S::Item;
    const ORDER: OrderState = S::ORDER;

    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        let on = self.on?;
        let left_width = S::Entity::LEAVES;
        let (pairs, residual) = on.split_semi_join_predicate(left_width)?;
        let has_float_key = pairs
            .iter()
            .any(|&(lk, _)| matches!(on.schema.col(lk).ty, ColType::F64));
        if pairs.is_empty() || has_float_key {
            let rows = (self.right.read)()?;
            let left = try_run(self.left, &self.plan)?;
            let mut selected = Vec::new();
            for item in left {
                let read_left = |field| item.borrow().field_scalar(field);
                let mut matched = false;
                for i in 0..rows.len {
                    let read_right = |field| (rows.read)(i, field);
                    let row = |field| read_pair(&read_left, &read_right, left_width, field);
                    if on.matches(&|f| FieldValue::owned(row(f)))? {
                        matched = true;
                        break;
                    }
                }
                if matched == self.presence {
                    selected.push(item);
                }
            }
            return Ok(selected);
        }
        if let Some(residual) = residual {
            let rows = (self.right.read)()?;
            let mut buckets: HashMap<Vec<Scalar>, Vec<usize>> = HashMap::new();
            for i in 0..rows.len {
                let mut key = Vec::with_capacity(pairs.len());
                let mut has_null = false;
                for &(_, rk) in &pairs {
                    let s = (rows.read)(i, rk).checked()?;
                    has_null |= s == Scalar::Null;
                    key.push(s);
                }
                if !has_null {
                    buckets.entry(key).or_default().push(i);
                }
            }
            let left = try_run(self.left, &self.plan)?;
            let mut selected = Vec::new();
            let mut key = Vec::with_capacity(pairs.len());
            for item in left {
                key.clear();
                let mut has_null = false;
                for &(lk, _) in &pairs {
                    let s = item.borrow().field_scalar(lk).checked()?;
                    has_null |= s == Scalar::Null;
                    key.push(s);
                }
                let mut matched = false;
                if !has_null && let Some(candidates) = buckets.get(&key) {
                    let read_left = |field| item.borrow().field_scalar(field);
                    for &i in candidates {
                        let read_right = |field| (rows.read)(i, field);
                        let row = |field| read_pair(&read_left, &read_right, left_width, field);
                        if residual.matches(&|f| FieldValue::owned(row(f)))? {
                            matched = true;
                            break;
                        }
                    }
                }
                if matched == self.presence {
                    selected.push(item);
                }
            }
            return Ok(selected);
        }
        if pairs.len() == 1 {
            let (left_key, right_key) = pairs[0];
            let keys = self.right.keys(right_key)?;
            let mut selected = Vec::new();
            crate::collections::visit_selected(self.left, &self.plan, |item| {
                let key = item.borrow().field_scalar(left_key).checked()?;
                if keys.contains(&key) == self.presence {
                    selected.push(item);
                }
                Ok(())
            })?;
            return Ok(selected);
        }
        let rows = (self.right.read)()?;
        let mut keys: HashSet<Vec<Scalar>> = HashSet::new();
        for i in 0..rows.len {
            let mut key = Vec::with_capacity(pairs.len());
            let mut has_null = false;
            for &(_, rk) in &pairs {
                let s = (rows.read)(i, rk).checked()?;
                has_null |= s == Scalar::Null;
                key.push(s);
            }
            if !has_null {
                keys.insert(key);
            }
        }
        let mut selected = Vec::new();
        crate::collections::visit_selected(self.left, &self.plan, |item| {
            let mut key = Vec::with_capacity(pairs.len());
            let mut has_null = false;
            for &(lk, _) in &pairs {
                let s = item.borrow().field_scalar(lk).checked()?;
                has_null |= s == Scalar::Null;
                key.push(s);
            }
            let matched = !has_null && keys.contains(&key);
            if matched == self.presence {
                selected.push(item);
            }
            Ok(())
        })?;
        Ok(selected)
    }
}

impl<Shape: Queryable> MemSource for JoinedSource<MemoryJoin<'_>, Shape> {
    type Item = Shape;
    const ORDER: OrderState = OrderState::TotalOrder;

    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        let mut out = Vec::new();
        self.tree.visit(&mut |row| {
            let mut scalars = (0..Shape::LEAVES).map(|i| row(FieldId(i as u16)));
            let item = Shape::try_from_row(&mut scalars)?;
            out.push(item);
            Ok(())
        })?;
        Ok(out)
    }
}

impl<'a, P0: BindInput<H0>, P1: BindInput<H1>, H0, H1, A: Queryable, B: Queryable>
    Joined<MemoryJoin<'a>, Pair<A, B>, 2, (Branch<A, P0, false>, Branch<B, P1, false>), (H0, H1)>
where
    P0::Source: JoinSource<Entity = A, Backend = MemoryJoin<'a>>,
    P1::Source: JoinSource<Entity = B, Backend = MemoryJoin<'a>>,
{
    fn eval_pairs(self) -> Result<Vec<(&'a A, &'a B)>, EvalError> {
        let tree = self.into_tree();
        let mut out = Vec::new();
        tree.visit_with_refs(&mut |_row, refs| {
            let a = refs
                .first()
                .and_then(|slot| slot.downcast_ref::<A>())
                .ok_or(EvalError::UnsupportedJoin(
                    "left join source does not lend borrowed references",
                ))?;
            let b = refs
                .get(1)
                .and_then(|slot| slot.downcast_ref::<B>())
                .ok_or(EvalError::UnsupportedJoin(
                    "right join source does not lend borrowed references",
                ))?;
            out.push((a, b));
            Ok(())
        })?;
        Ok(out)
    }

    /// Materializes zero-copy borrowed entity reference pairs `(&A, &B)` without cloning rows.
    /// Available only on in-memory borrowed sources (`MemoryJoin`).
    pub fn pairs(self) -> Result<Vec<(&'a A, &'a B)>, EvalError> {
        self.eval_pairs()
    }
}

impl<'a, P0: BindInput<H0>, P1: BindInput<H1>, H0, H1, A: Queryable, B: Queryable + OptionalField>
    Joined<
        MemoryJoin<'a>,
        Pair<A, NullableRow<B>>,
        2,
        (Branch<A, P0, false>, Branch<B, P1, true>),
        (H0, H1),
    >
where
    B::OptProxy: QProxy,
    P0::Source: JoinSource<Entity = A, Backend = MemoryJoin<'a>>,
    P1::Source: JoinSource<Entity = B, Backend = MemoryJoin<'a>>,
{
    fn eval_pairs(self) -> Result<Vec<(&'a A, Option<&'a B>)>, EvalError> {
        let tree = self.into_tree();
        let mut out = Vec::new();
        tree.visit_with_refs(&mut |_row, refs| {
            let a = refs
                .first()
                .and_then(|slot| slot.downcast_ref::<A>())
                .ok_or(EvalError::UnsupportedJoin(
                    "left join source does not lend borrowed references",
                ))?;
            let slot1 = refs.get(1).ok_or(EvalError::UnsupportedJoin(
                "right join source does not lend borrowed references",
            ))?;
            let b = if let Some(b) = slot1.downcast_ref::<B>() {
                Some(b)
            } else if slot1.is::<Absent>() {
                None
            } else {
                return Err(EvalError::UnsupportedJoin(
                    "right join source does not lend borrowed references",
                ));
            };
            out.push((a, b));
            Ok(())
        })?;
        Ok(out)
    }

    /// Materializes zero-copy borrowed entity reference pairs `(&A, Option<&B>)` for a `left_join`.
    /// Available only on in-memory borrowed sources (`MemoryJoin`).
    pub fn pairs(self) -> Result<Vec<(&'a A, Option<&'a B>)>, EvalError> {
        self.eval_pairs()
    }
}

impl<'a, Ps: JoinLeaves<H, Backend = MemoryJoin<'a>>, H, A: Queryable, B: Queryable, C: Queryable>
    Joined<MemoryJoin<'a>, Pair<Pair<A, B>, C>, 3, Ps, H>
{
    fn eval_tuples(self) -> Result<Vec<(&'a A, &'a B, &'a C)>, EvalError> {
        let tree = self.into_tree();
        let mut out = Vec::new();
        tree.visit_with_refs(&mut |_row, refs| {
            let a = refs
                .first()
                .and_then(|slot| slot.downcast_ref::<A>())
                .ok_or(EvalError::UnsupportedJoin("join input 0 is not borrowed"))?;
            let b = refs
                .get(1)
                .and_then(|slot| slot.downcast_ref::<B>())
                .ok_or(EvalError::UnsupportedJoin("join input 1 is not borrowed"))?;
            let c = refs
                .get(2)
                .and_then(|slot| slot.downcast_ref::<C>())
                .ok_or(EvalError::UnsupportedJoin("join input 2 is not borrowed"))?;
            out.push((a, b, c));
            Ok(())
        })?;
        Ok(out)
    }

    pub fn tuples(self) -> Result<Vec<(&'a A, &'a B, &'a C)>, EvalError> {
        self.eval_tuples()
    }
}

impl<
    'a,
    Ps: JoinLeaves<H, Backend = MemoryJoin<'a>>,
    H,
    A: Queryable,
    B: Queryable,
    C: Queryable,
    D: Queryable,
> Joined<MemoryJoin<'a>, Pair<Pair<Pair<A, B>, C>, D>, 4, Ps, H>
{
    fn eval_tuples(self) -> Result<Vec<(&'a A, &'a B, &'a C, &'a D)>, EvalError> {
        let tree = self.into_tree();
        let mut out = Vec::new();
        tree.visit_with_refs(&mut |_row, refs| {
            let a = refs
                .first()
                .and_then(|slot| slot.downcast_ref::<A>())
                .ok_or(EvalError::UnsupportedJoin("join input 0 is not borrowed"))?;
            let b = refs
                .get(1)
                .and_then(|slot| slot.downcast_ref::<B>())
                .ok_or(EvalError::UnsupportedJoin("join input 1 is not borrowed"))?;
            let c = refs
                .get(2)
                .and_then(|slot| slot.downcast_ref::<C>())
                .ok_or(EvalError::UnsupportedJoin("join input 2 is not borrowed"))?;
            let d = refs
                .get(3)
                .and_then(|slot| slot.downcast_ref::<D>())
                .ok_or(EvalError::UnsupportedJoin("join input 3 is not borrowed"))?;
            out.push((a, b, c, d));
            Ok(())
        })?;
        Ok(out)
    }

    pub fn tuples(self) -> Result<Vec<(&'a A, &'a B, &'a C, &'a D)>, EvalError> {
        self.eval_tuples()
    }
}

impl JoinBackend for MemoryJoin<'_> {
    type Family = InMemory;
    type Source<Shape: Queryable> = JoinedSource<Self, Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        JoinedSource::new(tree)
    }
}
type Visit<'a> = dyn FnMut(&dyn Fn(FieldId) -> Scalar) -> Result<(), EvalError> + 'a;
type VisitRefs<'r, 'a> =
    dyn FnMut(&dyn Fn(FieldId) -> Scalar, &[&'r dyn Any]) -> Result<(), EvalError> + 'a;

struct Absent;

fn visit_join_step<'r>(
    left: JoinTree<MemoryJoin<'r>>,
    right: MemoryJoin<'r>,
    on: JoinExpression,
    left_width: usize,
    pad_right_width: Option<usize>,
    pass: &mut VisitRefs<'r, '_>,
) -> Result<(), EvalError> {
    let pairs = on.equality_key_pairs(left_width)?;
    let rows = (right.read)()?;
    let mut combined: Vec<&'r dyn Any> = Vec::with_capacity(4);
    let emit_unmatched = |left: &dyn Fn(FieldId) -> Scalar,
                          left_refs: &[&'r dyn Any],
                          combined: &mut Vec<&'r dyn Any>,
                          pass: &mut VisitRefs<'r, '_>|
     -> Result<(), EvalError> {
        if let Some(right_width) = pad_right_width {
            combined.clear();
            combined.extend_from_slice(left_refs);
            combined.push(&Absent as &'r dyn Any);
            pass(
                &|field| {
                    let idx = usize::from(field.0);
                    if idx < left_width {
                        left(field)
                    } else {
                        debug_assert!(idx < left_width + right_width);
                        Scalar::Null
                    }
                },
                combined,
            )?;
        }
        Ok(())
    };

    // Keep row offsets in input order so a multi-match bucket expands stably.
    // Fallible keys are evaluated by the reference loop in encounter order.
    if pairs
        .iter()
        .any(|&(lk, _)| matches!(on.schema.col(lk).ty, ColType::F64))
    {
        return left.visit_with_refs(&mut |left, left_refs| {
            let mut matched = false;
            for i in 0..rows.len {
                let right = |field| (rows.read)(i, field);
                let row = |field| read_pair(left, &right, left_width, field);
                if on.matches(&|f| FieldValue::owned(row(f)))? {
                    matched = true;
                    combined.clear();
                    combined.extend_from_slice(left_refs);
                    if let Some(&r_ref) = rows.refs.get(i) {
                        combined.push(r_ref);
                    }
                    pass(&row, &combined)?;
                }
            }
            if !matched {
                emit_unmatched(left, left_refs, &mut combined, pass)?;
            }
            Ok(())
        });
    }

    if pairs.len() == 1 {
        let (left_key, right_key) = pairs[0];
        let mut index: HashMap<Scalar, Vec<usize>> = HashMap::new();
        for i in 0..rows.len {
            let key = (rows.read)(i, right_key).checked()?;
            if key != Scalar::Null {
                index.entry(key).or_default().push(i);
            }
        }
        return left.visit_with_refs(&mut |left, left_refs| {
            let lkey = left(left_key).checked()?;
            if lkey != Scalar::Null
                && let Some(matches) = index.get(&lkey)
            {
                for &i in matches {
                    let right = |field| (rows.read)(i, field);
                    combined.clear();
                    combined.extend_from_slice(left_refs);
                    if let Some(&r_ref) = rows.refs.get(i) {
                        combined.push(r_ref);
                    }
                    pass(
                        &|field| read_pair(left, &right, left_width, field),
                        &combined,
                    )?;
                }
                return Ok(());
            }
            emit_unmatched(left, left_refs, &mut combined, pass)
        });
    }

    let mut index: HashMap<Vec<Scalar>, Vec<usize>> = HashMap::new();
    for i in 0..rows.len {
        let mut key = Vec::with_capacity(pairs.len());
        let mut has_null = false;
        for &(_, rk) in &pairs {
            let s = (rows.read)(i, rk).checked()?;
            has_null |= s == Scalar::Null;
            key.push(s);
        }
        if !has_null {
            index.entry(key).or_default().push(i);
        }
    }
    left.visit_with_refs(&mut |left, left_refs| {
        let mut key = Vec::with_capacity(pairs.len());
        let mut has_null = false;
        for &(lk, _) in &pairs {
            let s = left(lk).checked()?;
            has_null |= s == Scalar::Null;
            key.push(s);
        }
        if !has_null && let Some(matches) = index.get(&key) {
            for &i in matches {
                let right = |field| (rows.read)(i, field);
                combined.clear();
                combined.extend_from_slice(left_refs);
                if let Some(&r_ref) = rows.refs.get(i) {
                    combined.push(r_ref);
                }
                pass(
                    &|field| read_pair(left, &right, left_width, field),
                    &combined,
                )?;
            }
            return Ok(());
        }
        emit_unmatched(left, left_refs, &mut combined, pass)
    })
}

impl<'r> JoinTree<MemoryJoin<'r>> {
    fn visit(self, pass: &mut Visit<'_>) -> Result<(), EvalError> {
        self.visit_with_refs(&mut |row, _refs| pass(row))
    }

    fn visit_with_refs(self, pass: &mut VisitRefs<'r, '_>) -> Result<(), EvalError> {
        match self {
            Self::Invalid(error) => Err(error),
            Self::Source(MemoryJoin { read: rows, .. }) => {
                let rows = rows()?;
                for i in 0..rows.len {
                    let slice = rows.refs.get(i..=i).unwrap_or(&[]);
                    pass(&|field| (rows.read)(i, field), slice)?;
                }
                Ok(())
            }
            Self::Filter(input, condition) => input.visit_with_refs(&mut |row, refs| {
                if condition.matches(&|f| FieldValue::owned(row(f)))? {
                    pass(row, refs)?;
                }
                Ok(())
            }),
            Self::Inner {
                left,
                right,
                on,
                left_width,
            } => visit_join_step(*left, right, on, left_width, None, pass),
            Self::Left {
                left,
                right,
                on,
                left_width,
                right_width,
            } => visit_join_step(*left, right, on, left_width, Some(right_width), pass),
        }
    }
}

fn read_pair(
    left: &dyn Fn(FieldId) -> Scalar,
    right: &dyn Fn(FieldId) -> Scalar,
    width: usize,
    field: FieldId,
) -> Scalar {
    if usize::from(field.0) < width {
        left(field)
    } else {
        right(FieldId(field.0 - width as u16))
    }
}
