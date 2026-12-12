//! Deferred joins and relationship filters. Each predicate uses a schema with separate field ranges
//! for the two inputs, including when both occurrences have the same entity type.
use crate::capture::{capture_predicate, capture_values, Val};
use crate::collections::{try_run, MemSource};
use crate::entity::{EncodeError, NotAColumn};
use crate::group::{SumTotal, Summable};
use crate::ir::*;
use crate::query::{LinqSource, Query, SelectShape, Terminals};
use std::any::{Any, TypeId};
use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, OnceLock};

/// Right input with a predicate whose signature is supplied by the consuming join.
pub struct Relationship<I, P, F> {
    input: I,
    predicate: F,
    proxy: PhantomData<fn(&P)>,
}

pub trait On: JoinInput + Sized {
    fn on<F>(self, predicate: F) -> Relationship<Self, <Self::Row as Queryable>::Proxy, F> {
        Relationship {
            input: self,
            predicate,
            proxy: PhantomData,
        }
    }
}
impl<I: JoinInput> On for I {}

pub trait Join<D>: Sized {
    type Output;
    fn join(self, relationship: D) -> Self::Output;
}

/// Filters the left input by the existence of a match in the right input.
pub trait With<D>: Sized {
    type Output;
    /// Keeps every left occurrence that has at least one related row.
    fn with(self, relationship: D) -> Self::Output;
    /// Keeps every left occurrence that has no related rows.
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
    fn into_join_parts(self) -> (Self::Source, LogicalPlan<Self::Row>);
    fn into_join_leaf(self) -> Self::Backend {
        let (source, plan) = self.into_join_parts();
        source.join_leaf(plan)
    }
}
impl<S: JoinSource> JoinInput for S {
    type Row = S::Entity;
    type Backend = S::Backend;
    type Source = S;
    fn into_join_parts(self) -> (S, LogicalPlan<Self::Row>) {
        (self, S::Entity::plan().logical)
    }
}
impl<S: JoinSource, M: crate::ir::WholeRowMode> JoinInput for Query<S, S::Entity, (), M> {
    type Row = S::Entity;
    type Backend = S::Backend;
    type Source = S;
    fn into_join_parts(self) -> (S, LogicalPlan<Self::Row>) {
        let (source, plan) = self.into_parts();
        (source, plan.logical)
    }
}

/// Receivers for the initial join. Raw vectors enter through derived struct rows
/// so the prelude preserves the standard library's string and slice join methods.
#[doc(hidden)]
pub trait JoinStart: JoinInput {}
impl<S: JoinSource, M: crate::ir::WholeRowMode> JoinStart for Query<S, S::Entity, (), M> {}
impl<'a, E: crate::collections::VecElement + 'a> JoinStart for &'a Vec<E> where
    E::Row: Field<Leaf = NotAColumn>
{
}
impl<'a, T: Queryable + Field<Leaf = NotAColumn>> JoinStart for &'a VecDeque<T> {}
impl<'a, T: Queryable + Field<Leaf = NotAColumn>, const N: usize> JoinStart for &'a [T; N] {}
impl<'a, T: Queryable + Field<Leaf = NotAColumn>> JoinStart for &'a BTreeSet<T> {}
impl<'a, T: Queryable + Field<Leaf = NotAColumn>> JoinStart for &'a HashSet<T> {}
impl<'a, K, T: Queryable + Field<Leaf = NotAColumn>> JoinStart for &'a BTreeMap<K, T> {}
impl<'a, K, T: Queryable + Field<Leaf = NotAColumn>> JoinStart for &'a HashMap<K, T> {}
impl<'a, S: MemSource + JoinSource<Backend = MemoryJoin<'a>> + 'a> JoinStart
    for crate::scoped::Scoped<S>
where
    S::Entity: Field<Leaf = NotAColumn>,
    S::Item: 'a,
{
}

/// A typed expression with concrete field occurrences and its own bound parameters.
#[doc(hidden)]
#[derive(Clone)]
pub struct JoinExpression {
    pub schema: &'static Schema,
    pub arena: PlanArena,
    pub root: ExprId,
}

#[doc(hidden)]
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
}

#[doc(hidden)]
pub trait JoinedTreeSource: LinqSource {
    type Backend;
    fn join_tree(&self) -> Option<&JoinTree<Self::Backend>>;
}

#[doc(hidden)]
pub trait JoinBackend: Sized {
    type Error: From<EvalError>;
    type Source<Shape: Queryable>: JoinedTreeSource<Entity = Shape, Backend = Self>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape>;

    fn sum<V: SumTotal>(tree: JoinTree<Self>, measure: JoinExpression) -> Result<V, Self::Error>;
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

impl<B: Clone> Clone for JoinTree<B> {
    fn clone(&self) -> Self {
        match self {
            Self::Source(b) => Self::Source(b.clone()),
            Self::Invalid(e) => Self::Invalid(e.clone()),
            Self::Filter(inner, expr) => Self::Filter(
                Box::new((**inner).clone()),
                JoinExpression {
                    schema: expr.schema,
                    arena: expr.arena.clone(),
                    root: expr.root,
                },
            ),
            Self::Inner {
                left,
                right,
                on,
                left_width,
            } => Self::Inner {
                left: Box::new((**left).clone()),
                right: right.clone(),
                on: JoinExpression {
                    schema: on.schema,
                    arena: on.arena.clone(),
                    root: on.root,
                },
                left_width: *left_width,
            },
        }
    }
}

impl<B, Shape: Queryable> LinqSource for JoinedSource<B, Shape> {
    type Entity = Shape;
}

impl<B, Shape: Queryable> JoinedTreeSource for JoinedSource<B, Shape> {
    type Backend = B;
    fn join_tree(&self) -> Option<&JoinTree<Self::Backend>> {
        Some(&self.tree)
    }
}

/// A deferred query over two or more row bindings.
pub struct Joined<B, T, const N: usize> {
    tree: JoinTree<B>,
    shape: PhantomData<fn() -> T>,
}

// A synthetic scope row gives the existing capture frontends separate field IDs
// and native-state offsets for both occurrences. Executors read the input rows directly.
#[doc(hidden)]
pub struct Pair<L, R>(L, R);
impl<L: Queryable, R: Queryable> FromRow for Pair<L, R> {
    const WIDTH: usize = L::LEAVES + R::LEAVES;
    fn try_from_row(it: &mut dyn Iterator<Item = Scalar>) -> Result<Self, DecodeError> {
        Ok(Self(L::try_from_row(it)?, R::try_from_row(it)?))
    }
    fn from_row(it: &mut dyn Iterator<Item = Scalar>) -> Self {
        Self::try_from_row(it).unwrap_or_else(|e| panic!("{e}"))
    }
}
#[doc(hidden)]
pub struct PairProxy<L, R>(L::Proxy, R::Proxy, ProxyCtx)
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
    fn with_ctx<T>(&self, f: impl FnOnce(&ProxyCtx) -> T) -> T {
        f(&self.2)
    }
}

impl<L: Queryable, R: Queryable> Queryable for Pair<L, R> {
    type Proxy = PairProxy<L, R>;
    const NAME: &'static str = "Join";
    const LEAVES: usize = L::LEAVES + R::LEAVES;
    const DIMS: usize = L::DIMS + R::DIMS;
    const STATIC_STATES: usize = L::STATIC_STATES.saturating_mul(R::STATIC_STATES);
    const KEY: Option<FieldId> = None;

    fn push_columns(prefix: &[&'static str], out: &mut Vec<ColumnDef>) {
        let mut path = prefix.to_vec();
        path.push("left");
        L::push_columns(&path, out);
        *path.last_mut().unwrap() = "right";
        R::push_columns(&path, out);
    }
    fn push_static_dims(base: u16, out: &mut Vec<StaticDim>) {
        L::push_static_dims(base, out);
        R::push_static_dims(base + L::LEAVES as u16, out);
    }
    fn schema() -> &'static Schema {
        crate::flat::schema::<Self>()
    }
    fn static_dims() -> &'static [StaticDim] {
        static DIMS: OnceLock<Mutex<HashMap<TypeId, &'static [StaticDim]>>> = OnceLock::new();
        DIMS.get_or_init(Default::default)
            .lock()
            .unwrap()
            .entry(TypeId::of::<Self>())
            .or_insert_with(|| {
                let mut dims = Vec::new();
                Self::push_static_dims(0, &mut dims);
                Box::leak(dims.into_boxed_slice())
            })
    }
    fn make_proxy_at(
        arena: &mut PlanArena,
        picks: &[usize],
        field: u16,
        dim: usize,
    ) -> Self::Proxy {
        PairProxy(
            L::make_proxy_at(arena, picks, field, dim),
            R::make_proxy_at(arena, picks, field + L::LEAVES as u16, dim + L::DIMS),
            ProxyCtx::default(),
        )
    }
    fn inert_proxy(arena: PlanArena) -> Self::Proxy {
        PairProxy(
            L::inert_proxy(PlanArena::default()),
            R::inert_proxy(PlanArena::default()),
            ProxyCtx::new(arena),
        )
    }
    fn field_scalar(&self, field: FieldId) -> Scalar {
        if usize::from(field.0) < L::LEAVES {
            self.0.field_scalar(field)
        } else {
            self.1.field_scalar(FieldId(field.0 - L::LEAVES as u16))
        }
    }
    fn duplicate(&self) -> Self {
        Self(self.0.duplicate(), self.1.duplicate())
    }
}

fn check_scope<T: Queryable>() -> Result<(), EvalError> {
    // With up to four bindings, ordinary capture can otherwise revisit millions
    // of combinations of native bool and enum fields before seeing a comparison.
    if T::STATIC_STATES > 256 {
        return Err(EvalError::UnsupportedJoin(
            "joined closures support at most 256 native bool/enum states; use #[linqr(val)] on fields that do not need native branching",
        ));
    }
    Ok(())
}

fn predicate<T: Queryable>(f: impl Fn(&T::Proxy) -> bool) -> Result<JoinExpression, EvalError> {
    check_scope::<T>()?;
    let schema = T::schema();
    let mut arena = PlanArena::for_schema(schema);
    let root = capture_predicate::<T, _>(&mut arena, f);
    Ok(JoinExpression {
        schema,
        arena,
        root,
    })
}

impl JoinExpression {
    fn evaluate(&self, row: &dyn Fn(FieldId) -> Scalar) -> Result<Scalar, EvalError> {
        eval_fields(&self.arena.nodes, &self.arena.params, self.root, row)
    }

    /// The first join contract accepts non-null equijoins between separate bindings.
    /// Return the local field IDs, including the left occurrence's offset.
    pub fn equality_keys(&self, left_width: usize) -> Result<(FieldId, FieldId), EvalError> {
        let problem = EvalError::UnsupportedJoin(
            "join requires equality between non-null fields from the two inputs",
        );
        let ExprNode::Cmp(CmpOp::Eq, a, b) = *self.arena.node(self.root) else {
            return Err(problem);
        };
        let (ExprNode::Field(a), ExprNode::Field(b)) = (self.arena.node(a), self.arena.node(b))
        else {
            return Err(problem);
        };
        let (a, b) = if a < b { (*a, *b) } else { (*b, *a) };
        if usize::from(a.0) >= left_width
            || usize::from(b.0) < left_width
            || self.schema.col(a).nullable
            || self.schema.col(b).nullable
        {
            return Err(problem);
        }
        Ok((a, FieldId(b.0 - left_width as u16)))
    }
}

impl<I, J, L, R, P> Join<Relationship<J, P, fn(&L::Proxy, &P) -> bool>> for I
where
    I: JoinStart<Row = L>,
    J: JoinInput<Row = R, Backend = I::Backend>,
    L: Queryable,
    R: Queryable<Proxy = P>,
{
    type Output = Joined<I::Backend, Pair<L, R>, 2>;
    fn join(self, relationship: Relationship<J, P, fn(&L::Proxy, &P) -> bool>) -> Self::Output {
        let on = predicate::<Pair<L, R>>(|p| (relationship.predicate)(&p.0, &p.1));
        Joined::append(
            JoinTree::Source(self.into_join_leaf()),
            relationship.input.into_join_leaf(),
            on,
            L::LEAVES,
        )
    }
}

impl<I, J, L, R, P> With<Relationship<J, P, fn(&L::Proxy, &P) -> bool>> for I
where
    I: JoinInput<Row = L>,
    I::Backend: RelationshipBackend<I::Source>,
    J: JoinInput<Row = R, Backend = I::Backend>,
    L: Queryable,
    R: Queryable<Proxy = P>,
{
    type Output = Query<<I::Backend as RelationshipBackend<I::Source>>::Filtered, L>;

    fn with(self, relationship: Relationship<J, P, fn(&L::Proxy, &P) -> bool>) -> Self::Output {
        related(self, relationship, true)
    }

    fn without(self, relationship: Relationship<J, P, fn(&L::Proxy, &P) -> bool>) -> Self::Output {
        related(self, relationship, false)
    }
}

fn related<I, J, L, R, P>(
    left: I,
    right: Relationship<J, P, fn(&L::Proxy, &P) -> bool>,
    presence: bool,
) -> Query<<I::Backend as RelationshipBackend<I::Source>>::Filtered, L>
where
    I: JoinInput<Row = L>,
    I::Backend: RelationshipBackend<I::Source>,
    J: JoinInput<Row = R, Backend = I::Backend>,
    L: Queryable,
    R: Queryable<Proxy = P>,
{
    let on = predicate::<Pair<L, R>>(|p| (right.predicate)(&p.0, &p.1));
    let (left, plan) = left.into_join_parts();
    let source = I::Backend::related(left, plan, right.input.into_join_leaf(), on, presence);
    Query::start(source, L::plan())
}

impl<B, T, const N: usize> Joined<B, T, N> {
    fn append(
        left: JoinTree<B>,
        right: B,
        on: Result<JoinExpression, EvalError>,
        left_width: usize,
    ) -> Self {
        let tree = match on {
            Ok(on) => JoinTree::Inner {
                left: Box::new(left),
                right,
                on,
                left_width,
            },
            Err(error) => JoinTree::Invalid(error),
        };
        Self {
            tree,
            shape: PhantomData,
        }
    }
    fn filter(self, condition: Result<JoinExpression, EvalError>) -> Self {
        let tree = match condition {
            Ok(condition) => JoinTree::Filter(Box::new(self.tree), condition),
            Err(error) => JoinTree::Invalid(error),
        };
        Self {
            tree,
            shape: PhantomData,
        }
    }
}

fn sum_expression<T, V>(f: impl Fn(&T::Proxy) -> Val<V>) -> JoinExpression
where
    T: Queryable,
    V: ColumnType,
{
    use crate::capture::{capture_values, Leaf};
    let schema = T::schema();
    let mut arena = PlanArena::for_schema(schema);
    let ids = capture_values::<T, Val<V>, _, _>(&mut arena, 1, f, |v, sink| sink(v.term()));
    JoinExpression {
        schema,
        arena,
        root: ids[0],
    }
}

macro_rules! joined_scope {
    ($arity:literal, $shape:ty; $($ty:ident => $($field:tt),+);+) => {
        impl<Backend, $($ty: Queryable),+> Joined<Backend, $shape, $arity> {
            pub fn query(self, f: impl Fn($(&$ty::Proxy),+) -> bool) -> Self {
                self.filter(predicate::<$shape>(|p| f($(&p$(.$field)+),+)))
            }
        }

        impl<Backend: JoinBackend, $($ty: Queryable),+> Joined<Backend, $shape, $arity> {
            /// Projects each matching joined tuple into a [`Queryable`] output `P::Out` (a value,
            /// tuple of up to six columns, or `#[derive(Projection)]` struct), returning an
            /// ordinary [`Query`] stream supporting `.query(..)`, `.group_by(..)`, `.summarize(..)`,
            /// `.order_by(..)`, `.skip(..)`, `.take(..)`, `.distinct()`, `.watch()`, and `.paging()`.
            pub fn select<P, NextDest, F>(
                self,
                f: F,
            ) -> Query<Backend::Source<$shape>, P::Out, NextDest, Projected>
            where
                P: SelectShape,
                F: Fn($(&$ty::Proxy),+) -> P,
            {
                if let Err(err) = check_scope::<$shape>() {
                    let mut dummy = <$shape>::plan();
                    let data = dummy.logical.data_mut();
                    data.projections = (0..P::Out::WIDTH)
                        .map(|_| data.arena.intern(ExprNode::ConstBool(false)))
                        .collect();
                    return Query::start(
                        Backend::into_source::<$shape>(JoinTree::Invalid(err)),
                        Plan::from_logical(dummy.logical),
                    );
                }
                let mut plan = <$shape>::plan();
                {
                    let data = plan.logical.data_mut();
                    let exprs = capture_values::<$shape, P, _, _>(
                        &mut data.arena,
                        P::ARITY,
                        |p| f($(&p$(.$field)+),+),
                        |v, sink| v.visit(sink),
                    );
                    data.projections = exprs;
                    data.projection_start = data.stages.len();
                    data.refresh_mask();
                }
                Query::start(
                    Backend::into_source::<$shape>(self.tree),
                    Plan::from_logical(plan.logical),
                )
            }

            pub fn sum<V: Summable>(self, f: impl Fn($(&$ty::Proxy),+) -> Val<V>)
                -> Result<V::Total, Backend::Error> {
                check_scope::<$shape>()?;
                Backend::sum(self.tree, sum_expression::<$shape, V>(|p| f($(&p$(.$field)+),+)))
            }
        }

        impl<Backend: JoinBackend, $($ty: Queryable),+> Joined<Backend, $shape, $arity>
        where
            Backend::Source<$shape>: Terminals<Entity = $shape>,
        {
            pub fn count(self) -> <Backend::Source<$shape> as Terminals>::Count {
                Backend::into_source::<$shape>(self.tree).run_count(<$shape>::plan().logical)
            }

            pub fn exists(self) -> <Backend::Source<$shape> as Terminals>::Exists {
                Backend::into_source::<$shape>(self.tree).run_exists(<$shape>::plan().logical)
            }
        }
    };
}

macro_rules! next_join {
    ($arity:literal, $shape:ty; $($ty:ident => $($field:tt),+);+) => {
        impl<Backend, I, R, P, $($ty),+> Join<Relationship<I, P, fn($(&$ty::Proxy,)+ &P) -> bool>>
            for Joined<Backend, $shape, $arity>
        where
            Backend: JoinBackend,
            I: JoinInput<Row = R, Backend = Backend>,
            R: Queryable<Proxy = P>,
            $($ty: Queryable),+
        {
            type Output = Joined<Backend, Pair<$shape, R>, { $arity + 1 }>;
            fn join(self, next: Relationship<I, P, fn($(&$ty::Proxy,)+ &P) -> bool>) -> Self::Output {
                let on = predicate::<Pair<$shape, R>>(|p| (next.predicate)($(&p.0$(.$field)+,)+ &p.1));
                Joined::append(self.tree, next.input.into_join_leaf(), on, <$shape>::LEAVES)
            }
        }
    };
}

joined_scope!(2, Pair<A, B>; A => 0; B => 1);
joined_scope!(3, Pair<Pair<A, B>, C>; A => 0,0; B => 0,1; C => 1);
joined_scope!(4, Pair<Pair<Pair<A, B>, C>, D>; A => 0,0,0; B => 0,0,1; C => 0,1; D => 1);
next_join!(2, Pair<A, B>; A => 0; B => 1);
next_join!(3, Pair<Pair<A, B>, C>; A => 0,0; B => 0,1; C => 1);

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
        Indexed { source: self, indexes: Mutex::default() }
    }
}

impl<S: MemSource + Copy> IndexRelationships for S {}

impl<S: MemSource> LinqSource for &Indexed<S> {
    type Entity = S::Entity;
}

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
            Ok(Arc::new((0..rows.len)
                .map(|i| (rows.read)(i, field))
                .filter(|key| *key != Scalar::Null)
                .collect()))
        };
        if let Some(indexes) = self.indexes {
            let mut indexes = indexes.lock().expect("relationship index lock");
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
impl<'a, T: Queryable> JoinSource for &'a HashSet<T> {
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
impl<'a, K, T: Queryable> JoinSource for &'a HashMap<K, T> {
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<T>) -> Self::Backend {
        memory_leaf(self, plan)
    }
}
impl<'a, S: MemSource + JoinSource<Backend = MemoryJoin<'a>> + 'a> JoinSource
    for crate::scoped::Scoped<S>
where
    S::Item: 'a,
{
    type Backend = MemoryJoin<'a>;
    fn join_leaf(self, plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        let (inner, scope) = self.into_scoped_parts();
        let effective = crate::scoped::prepend_scope_logical(&scope, &plan);
        inner.join_leaf(effective)
    }
}

fn memory_leaf<'a, S: MemSource + 'a>(source: S, plan: LogicalPlan<S::Entity>) -> MemoryJoin<'a>
where
    S::Item: 'a,
{
    use crate::collections::MemItem;
    let read = Box::new(move || {
        let items = try_run(source, &plan)?;
        let refs: Vec<&'a dyn Any> = items.iter().filter_map(|it| it.borrowed_any()).collect();
        Ok(Rows {
            len: items.len(),
            read: Box::new(move |i, field| items[i].borrow().field_scalar(field)),
            refs,
        })
    });
    MemoryJoin { read, indexes: None }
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
}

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

    fn into_items(self) -> Vec<Self::Item> {
        self.try_into_items().expect("in-memory query succeeded")
    }

    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        let on = self.on?;
        let left_width = S::Entity::LEAVES;
        let (left_key, right_key) = on.equality_keys(left_width)?;
        if matches!(on.schema.col(left_key).ty, ColType::F64) {
            let rows = (self.right.read)()?;
            let left = try_run(self.left, &self.plan)?;
            let mut selected = Vec::new();
            for item in left {
                let read_left = |field| item.borrow().field_scalar(field);
                let mut matched = false;
                for i in 0..rows.len {
                    let read_right = |field| (rows.read)(i, field);
                    let row = |field| read_pair(&read_left, &read_right, left_width, field);
                    if on.evaluate(&row)? == Scalar::Bool(true) {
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
        let keys = self.right.keys(right_key)?;
        let mut left = try_run(self.left, &self.plan)?;
        left.retain(|item| keys.contains(&item.borrow().field_scalar(left_key)) == self.presence);
        Ok(left)
    }
}

impl<'a, Shape: Queryable> MemSource for JoinedSource<MemoryJoin<'a>, Shape> {
    type Item = Shape;
    const ORDER: OrderState = OrderState::TotalOrder;

    fn into_items(self) -> Vec<Self::Item> {
        self.try_into_items().expect("in-memory joined query succeeded")
    }

    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        let mut out = Vec::new();
        self.tree.visit(&mut |row| {
            let mut scalars = Vec::with_capacity(Shape::LEAVES);
            for i in 0..Shape::LEAVES {
                scalars.push(row(FieldId(i as u16)).checked()?);
            }
            let item = Shape::try_from_row(&mut scalars.into_iter())
                .map_err(|e| EvalError::InvalidValue(EncodeError(e.0)))?;
            out.push(item);
            Ok(())
        })?;
        Ok(out)
    }
}

impl<'a, A: Queryable, B: Queryable> Joined<MemoryJoin<'a>, Pair<A, B>, 2> {
    /// Materializes zero-copy borrowed entity reference pairs `(&A, &B)` without cloning rows.
    /// Available only on in-memory borrowed sources (`MemoryJoin`).
    pub fn try_pairs(self) -> Result<Vec<(&'a A, &'a B)>, EvalError> {
        let mut out = Vec::new();
        self.tree.visit_with_refs(&mut |_row, refs| {
            let a = refs[0]
                .downcast_ref::<A>()
                .ok_or(EvalError::UnsupportedJoin("left join source does not lend borrowed references"))?;
            let b = refs[1]
                .downcast_ref::<B>()
                .ok_or(EvalError::UnsupportedJoin("right join source does not lend borrowed references"))?;
            out.push((a, b));
            Ok(())
        })?;
        Ok(out)
    }

    /// Materializes zero-copy borrowed entity reference pairs `(&A, &B)` without cloning rows.
    pub fn pairs(self) -> Vec<(&'a A, &'a B)> {
        self.try_pairs().expect("in-memory joined pairs succeeded")
    }
}

impl<'a, A: Queryable, B: Queryable, C: Queryable> Joined<MemoryJoin<'a>, Pair<Pair<A, B>, C>, 3> {
    pub fn try_tuples(self) -> Result<Vec<(&'a A, &'a B, &'a C)>, EvalError> {
        let mut out = Vec::new();
        self.tree.visit_with_refs(&mut |_row, refs| {
            let a = refs[0].downcast_ref::<A>().ok_or(EvalError::UnsupportedJoin("join input 0 is not borrowed"))?;
            let b = refs[1].downcast_ref::<B>().ok_or(EvalError::UnsupportedJoin("join input 1 is not borrowed"))?;
            let c = refs[2].downcast_ref::<C>().ok_or(EvalError::UnsupportedJoin("join input 2 is not borrowed"))?;
            out.push((a, b, c));
            Ok(())
        })?;
        Ok(out)
    }

    pub fn tuples(self) -> Vec<(&'a A, &'a B, &'a C)> {
        self.try_tuples().expect("in-memory joined tuples succeeded")
    }
}

impl<'a, A: Queryable, B: Queryable, C: Queryable, D: Queryable>
    Joined<MemoryJoin<'a>, Pair<Pair<Pair<A, B>, C>, D>, 4>
{
    pub fn try_tuples(self) -> Result<Vec<(&'a A, &'a B, &'a C, &'a D)>, EvalError> {
        let mut out = Vec::new();
        self.tree.visit_with_refs(&mut |_row, refs| {
            let a = refs[0].downcast_ref::<A>().ok_or(EvalError::UnsupportedJoin("join input 0 is not borrowed"))?;
            let b = refs[1].downcast_ref::<B>().ok_or(EvalError::UnsupportedJoin("join input 1 is not borrowed"))?;
            let c = refs[2].downcast_ref::<C>().ok_or(EvalError::UnsupportedJoin("join input 2 is not borrowed"))?;
            let d = refs[3].downcast_ref::<D>().ok_or(EvalError::UnsupportedJoin("join input 3 is not borrowed"))?;
            out.push((a, b, c, d));
            Ok(())
        })?;
        Ok(out)
    }

    pub fn tuples(self) -> Vec<(&'a A, &'a B, &'a C, &'a D)> {
        self.try_tuples().expect("in-memory joined tuples succeeded")
    }
}

impl JoinBackend for MemoryJoin<'_> {
    type Error = EvalError;
    type Source<Shape: Queryable> = JoinedSource<Self, Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        JoinedSource::new(tree)
    }

    fn sum<V: SumTotal>(tree: JoinTree<Self>, measure: JoinExpression) -> Result<V, EvalError> {
        let mut total = V::ZERO;
        tree.visit(&mut |row| {
            let value = measure.evaluate(row)?;
            total = total.add(&value).ok_or(EvalError::ArithmeticOverflow)?;
            Ok(())
        })?;
        Ok(total)
    }
}
type Visit<'a> = dyn FnMut(&dyn Fn(FieldId) -> Scalar) -> Result<(), EvalError> + 'a;
type VisitRefs<'r, 'a> =
    dyn FnMut(&dyn Fn(FieldId) -> Scalar, &[&'r dyn Any]) -> Result<(), EvalError> + 'a;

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
                if condition.evaluate(row)? == Scalar::Bool(true) {
                    pass(row, refs)?;
                }
                Ok(())
            }),
            Self::Inner {
                left,
                right: MemoryJoin { read: rows, .. },
                on,
                left_width,
            } => {
                let (left_key, right_key) = on.equality_keys(left_width)?;
                let rows = rows()?;
                let mut combined: Vec<&'r dyn Any> = Vec::with_capacity(4);
                // Keep row offsets in input order so a multi-match bucket expands stably.
                // Fallible keys are evaluated by the reference loop in encounter order.
                if matches!(on.schema.col(left_key).ty, ColType::F64) {
                    return left.visit_with_refs(&mut |left, left_refs| {
                        for i in 0..rows.len {
                            let right = |field| (rows.read)(i, field);
                            let row = |field| read_pair(left, &right, left_width, field);
                            if on.evaluate(&row)? == Scalar::Bool(true) {
                                combined.clear();
                                combined.extend_from_slice(left_refs);
                                if let Some(&r_ref) = rows.refs.get(i) {
                                    combined.push(r_ref);
                                }
                                pass(&row, &combined)?;
                            }
                        }
                        Ok(())
                    });
                }
                let mut index: HashMap<Scalar, Vec<usize>> = HashMap::new();
                for i in 0..rows.len {
                    let key = (rows.read)(i, right_key);
                    if key != Scalar::Null {
                        index.entry(key).or_default().push(i);
                    }
                }
                left.visit_with_refs(&mut |left, left_refs| {
                    if let Some(matches) = index.get(&left(left_key)) {
                        for &i in matches {
                            let right = |field| (rows.read)(i, field);
                            combined.clear();
                            combined.extend_from_slice(left_refs);
                            if let Some(&r_ref) = rows.refs.get(i) {
                                combined.push(r_ref);
                            }
                            pass(&|field| read_pair(left, &right, left_width, field), &combined)?;
                        }
                    }
                    Ok(())
                })
            }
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
