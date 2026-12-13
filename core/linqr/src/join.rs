//! Deferred joins and relationship filters. Each predicate uses a schema with separate field ranges
//! for the two inputs, including when both occurrences have the same entity type.
use crate::capture::{capture_predicate, capture_values, Leaf, Val};
use crate::collections::{try_run, MemSource};
use crate::entity::NotAColumn;
use crate::exec::{Exec, InMemory, MemClosureOp};
use crate::group::{SumTotal, Summable};
use crate::ir::*;
use crate::query::{LinqSource, Query, SelectShape};
use std::any::Any;
use std::borrow::Borrow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

mod plan;
mod qualify;
pub use qualify::{Qualified, RelatedSum};
pub use plan::*;

/// A reusable relationship predicate between two entity types.
pub struct Rel<
    A: Queryable,
    B: Queryable,
    PA = <A as Queryable>::Proxy,
    PB = <B as Queryable>::Proxy,
>(pub fn(&PA, &PB) -> bool, PhantomData<fn() -> (A, B)>);
impl<A: Queryable, B: Queryable, PA, PB> Copy for Rel<A, B, PA, PB> {}
impl<A: Queryable, B: Queryable, PA, PB> Clone for Rel<A, B, PA, PB> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<A: Queryable, B: Queryable, PA, PB> Rel<A, B, PA, PB> {
    pub const fn new(predicate: fn(&PA, &PB) -> bool) -> Self {
        Self(predicate, PhantomData)
    }
}

/// Declares a canonical join predicate between `Self` and `B` for `.has_rel(..)` / `.lacks_rel(..)`.
pub trait RelatedTo<B: Queryable>: Queryable {
    const REL: Rel<Self, B> = Rel::new(Self::rel);
    fn rel(a: &Self::Proxy, b: &B::Proxy) -> bool {
        (Self::REL.0)(a, b)
    }
}

/// Right input with a predicate whose signature is supplied by the consuming join.
pub struct Relationship<I, P, F, C = ()> {
    criterion: C,
    input: I,
    predicate: F,
    proxy: PhantomData<fn(&P)>,
}

pub trait On: JoinInput + Sized {
    /// Qualify each nonempty group before testing membership in the left input.
    fn having(self, f: impl FnOnce(qualify::Matches<Self::Row>) -> Qualified<Self::Row>) -> qualify::Having<Self> {
        qualify::Having(self, f(qualify::Matches(PhantomData)))
    }

    fn on<F>(self, predicate: F) -> Relationship<Self, <Self::Row as Queryable>::Proxy, F> {
        Relationship {
            criterion: (),
            input: self,
            predicate,
            proxy: PhantomData,
        }
    }

    fn via<A: Queryable>(
        self,
        rel: Rel<A, Self::Row>,
    ) -> Relationship<
        Self,
        <Self::Row as Queryable>::Proxy,
        fn(&A::Proxy, &<Self::Row as Queryable>::Proxy) -> bool,
    > {
        Relationship {
            criterion: (),
            input: self,
            predicate: rel.0,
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

    /// Lowers a [`Permitted`](crate::guard::Permitted) source into a join leaf while keeping its
    /// sealed mandatory row scope separate from user column-usage touches.
    fn permitted_join_leaf(
        self,
        permit: &crate::guard::Permit<Self::Entity>,
        mut prior_touches: Vec<RecordedTouch>,
        user_plan: LogicalPlan<Self::Entity>,
    ) -> Self::Backend {
        user_plan.collect_schema_stage_touches(true, &mut prior_touches);
        let scoped = crate::scoped::prepend_scope_logical(permit.__sealed_row_scope(), &user_plan);
        self.join_leaf(scoped)
            .apply_leaf_permit(prior_touches, permit.__leaf_column_checker())
    }
}

#[doc(hidden)]
pub trait JoinInput: Sized {
    type Row: Queryable;
    type Backend: JoinBackend;
    type Source: JoinSource<Entity = Self::Row, Backend = Self::Backend>;
    type Spec: BindInput<Self::Handles, Source = Self::Source>;
    type Handles;
    fn into_branch(self) -> (Branch<Self::Row, Self::Spec>, Self::Handles);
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

fn collect_expr_fields(expr: &JoinExpression, used: &mut BTreeSet<u16>) {
    fn walk(arena: &PlanArena, id: ExprId, used: &mut BTreeSet<u16>) {
        match arena.node(id) {
            ExprNode::Field(f) => {
                used.insert(f.0);
            }
            node => node.visit_children(|child| walk(arena, child, used)),
        }
    }
    walk(&expr.arena, expr.root, used);
}

impl<B> JoinTree<B> {
    /// Collects all `on` and post-join `Filter` expression touches (`RecordedTouch::Local`).
    pub fn collect_tree_condition_touches(&self, out: &mut Vec<RecordedTouch>) {
        match self {
            JoinTree::Source(_) | JoinTree::Invalid(_) => {}
            JoinTree::Filter(inner, condition) => {
                inner.collect_tree_condition_touches(out);
                let mut local = Vec::new();
                visit_resolved_touches(
                    &condition.arena,
                    &[],
                    condition.root,
                    ColumnUsage::Filter,
                    &mut local,
                );
                for (fid, usage) in local {
                    out.push(RecordedTouch::Local(fid, usage));
                }
            }
            JoinTree::Inner { left, on, .. } | JoinTree::Left { left, on, .. } => {
                left.collect_tree_condition_touches(out);
                let mut local = Vec::new();
                visit_resolved_touches(&on.arena, &[], on.root, ColumnUsage::Filter, &mut local);
                for (fid, usage) in local {
                    out.push(RecordedTouch::Local(fid, usage));
                }
            }
        }
    }

    /// Collects all leaf branch/semi-join touches (via [`JoinBackend::leaf_touches`]) alongside
    /// `on` and post-join `Filter` expression touches.
    pub fn collect_backend_touches(&self, out: &mut Vec<RecordedTouch>)
    where
        B: JoinBackend,
    {
        fn walk_leaves<B: JoinBackend>(
            tree: &JoinTree<B>,
            offset: &mut usize,
            out: &mut Vec<RecordedTouch>,
        ) {
            match tree {
                JoinTree::Invalid(_) => {}
                JoinTree::Source(leaf) => {
                    *offset += leaf.leaf_touches(*offset, out);
                }
                JoinTree::Filter(inner, _) => walk_leaves(inner, offset, out),
                JoinTree::Inner { left, right, .. } | JoinTree::Left { left, right, .. } => {
                    walk_leaves(left, offset, out);
                    *offset += right.leaf_touches(*offset, out);
                }
            }
        }
        let mut offset = 0usize;
        walk_leaves(self, &mut offset, out);
        self.collect_tree_condition_touches(out);
    }

    /// Collects the local `FieldId`s referenced by `on`, `Filter`, or `tail_mentions` for each
    /// branch in encounter order so storage compilers can prune unused columns per branch.
    pub fn needed_branch_fields(
        &self,
        branch_widths: &[usize],
        tail_mentions: impl Fn(FieldId) -> bool,
    ) -> Vec<Vec<FieldId>> {
        let mut used = BTreeSet::new();
        let total_width: usize = branch_widths.iter().sum();
        for raw in 0..total_width {
            if tail_mentions(FieldId(raw as u16)) {
                used.insert(raw as u16);
            }
        }
        fn walk_tree<B>(tree: &JoinTree<B>, used: &mut BTreeSet<u16>) {
            match tree {
                JoinTree::Source(_) | JoinTree::Invalid(_) => {}
                JoinTree::Filter(inner, cond) => {
                    walk_tree(inner, used);
                    collect_expr_fields(cond, used);
                }
                JoinTree::Inner { left, on, .. } | JoinTree::Left { left, on, .. } => {
                    walk_tree(left, used);
                    collect_expr_fields(on, used);
                }
            }
        }
        walk_tree(self, &mut used);

        let mut out = vec![Vec::new(); branch_widths.len()];
        for raw in used {
            let mut idx = raw as usize;
            for (branch_idx, &width) in branch_widths.iter().enumerate() {
                if idx < width {
                    out[branch_idx].push(FieldId(idx as u16));
                    break;
                }
                idx -= width;
            }
        }
        out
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

    /// Appends any user column touches embedded inside this leaf (mapping leaf-local columns onto
    /// `RecordedTouch::Local(base_offset + fid, usage)` and preserving external semi-join `Schema`
    /// touches) and returns this leaf's column width.
    fn leaf_touches(&self, _base_offset: usize, _out: &mut Vec<RecordedTouch>) -> usize {
        0
    }

    /// Replaces user touches and attaches a per-column [`Permit`](crate::guard::Permit) checker.
    fn apply_leaf_permit(
        self,
        _user_touches: Vec<RecordedTouch>,
        _checker: Option<LeafPermitChecker>,
    ) -> Self {
        self
    }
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

    fn prior_touches(&self, out: &mut Vec<RecordedTouch>) {
        self.tree.collect_backend_touches(out);
    }
}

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
    const KEY: Option<FieldId> = None;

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
    fn make_proxy_at(arena: &mut PlanArena, probe: crate::capture::Probe, field: u16) -> Self::Proxy {
        PairProxy(
            L::make_proxy_at(arena, probe, field),
            R::make_proxy_at(arena, probe, field + L::LEAVES as u16),
            ProxyCtx::default(),
        )
    }
    fn inert_proxy(arena: PlanArena) -> Self::Proxy {
        let rc = Rc::new(RefCell::new(arena));
        Self::inert_proxy_shared(rc, 0)
    }
    fn inert_proxy_shared(arena: Rc<RefCell<PlanArena>>, field_base: u16) -> Self::Proxy {
        PairProxy(
            L::inert_proxy_shared(Rc::clone(&arena), field_base),
            R::inert_proxy_shared(Rc::clone(&arena), field_base + L::LEAVES as u16),
            ProxyCtx::shared(arena, field_base),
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
    const KEY: Option<FieldId> = None;

    fn push_columns(prefix: &[&'static str], out: &mut Vec<ColumnDef>) {
        let _ = const { crate::entity::require_left_join_witness::<R>() };
        let start = out.len();
        R::push_columns(prefix, out);
        for c in &mut out[start..] {
            c.nullable = true;
        }
    }
    fn schema() -> &'static Schema {
        crate::flat::schema::<Self>()
    }
    fn make_proxy_at(
        arena: &mut PlanArena,
        probe: crate::capture::Probe,
        field_base: u16,
    ) -> Self::Proxy {
        R::make_opt_proxy_at(arena, probe, field_base)
    }
    fn inert_proxy(arena: PlanArena) -> Self::Proxy {
        let rc = Rc::new(RefCell::new(arena));
        Self::inert_proxy_shared(rc, 0)
    }
    fn inert_proxy_shared(arena: Rc<RefCell<PlanArena>>, field_base: u16) -> Self::Proxy {
        R::inert_opt_proxy_shared(arena, field_base)
    }
    fn field_scalar(&self, f: FieldId) -> Scalar {
        R::opt_scalar_at(&self.0, f.0 as usize)
    }
    fn duplicate(&self) -> Self {
        Self(R::opt_duplicate(&self.0))
    }
}

fn predicate<T: Queryable>(f: impl Fn(&T::Proxy) -> bool) -> Result<JoinExpression, EvalError> {
    let schema = T::schema();
    let mut arena = PlanArena::for_schema(schema);
    let root = capture_predicate::<T, _>(&mut arena, f);
    if let Some(error) = arena.capture_error() { return Err(EvalError::Capture(error)); }
    Ok(JoinExpression {
        schema,
        arena: Arc::new(arena),
        root,
    })
}

impl JoinExpression {
    fn evaluate(&self, row: &dyn Fn(FieldId) -> Scalar) -> Result<Scalar, EvalError> {
        eval_fields(&self.arena.nodes, &self.arena.params, self.root, row)
    }

    /// Splits a two-input `JoinExpression` into per-relation [`RecordedTouch::Schema`] entries.
    pub fn collect_pair_touches(
        &self,
        left_schema: &'static Schema,
        left_width: usize,
        right_schema: &'static Schema,
        out: &mut Vec<RecordedTouch>,
    ) {
        let mut local = Vec::new();
        visit_resolved_touches(&self.arena, &[], self.root, ColumnUsage::Filter, &mut local);
        for (fid, usage) in local {
            if usize::from(fid) < left_width {
                out.push(RecordedTouch::Schema(left_schema, fid, usage));
            } else {
                out.push(RecordedTouch::Schema(
                    right_schema,
                    fid - left_width as u16,
                    usage,
                ));
            }
        }
    }

    /// Accepts non-null equijoins (single `a == b` or conjunction of `a == b` predicates) between
    /// separate bindings. Return the local field IDs, including the left occurrence's offset.
    pub fn equality_key_pairs(&self, left_width: usize) -> Result<Vec<(FieldId, FieldId)>, EvalError> {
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

/// A join filter or `on` predicate may return `bool`, `Val<bool>`, or `q!(|a, b| ..)`.
pub trait IntoJoinFilter<Shape: Queryable>: Sized {
    #[doc(hidden)]
    fn lower_pred(f: impl Fn(&Shape::Proxy) -> Self) -> Result<JoinExpression, EvalError>;
}
impl<Shape: Queryable> IntoJoinFilter<Shape> for bool {
    fn lower_pred(f: impl Fn(&Shape::Proxy) -> Self) -> Result<JoinExpression, EvalError> {
        predicate::<Shape>(f)
    }
}
impl<Shape: Queryable> IntoJoinFilter<Shape> for Val<bool> {
    fn lower_pred(f: impl Fn(&Shape::Proxy) -> Self) -> Result<JoinExpression, EvalError> {
        let schema = Shape::schema();
        let mut arena = PlanArena::for_schema(schema);
        let ids = capture_values::<Shape, Self, _, _>(&mut arena, 1, f, |v, sink| {
            sink(v.term());
        });
        if let Some(error) = arena.capture_error() {
            return Err(EvalError::Capture(error));
        }
        Ok(JoinExpression {
            schema,
            arena: Arc::new(arena),
            root: ids[0],
        })
    }
}
impl<Shape: Queryable> IntoJoinFilter<Shape> for crate::explicit::Q<crate::explicit::Ex<bool>> {
    fn lower_pred(f: impl Fn(&Shape::Proxy) -> Self) -> Result<JoinExpression, EvalError> {
        let schema = Shape::schema();
        let mut arena = PlanArena::for_schema(schema);
        let root = crate::explicit::run_explicit::<Shape, _>(&mut arena, f).id;
        if let Some(error) = arena.capture_error() {
            return Err(EvalError::Capture(error));
        }
        Ok(JoinExpression {
            schema,
            arena: Arc::new(arena),
            root,
        })
    }
}

/// A joined projection may return a `SelectShape` (unadorned closure) or `Q<shape>` (`q!`).
pub trait IntoJoinSelect<Shape: Queryable>: Sized {
    type Out: FromRow;
    #[doc(hidden)]
    fn lower_select(arena: &mut PlanArena, f: impl Fn(&Shape::Proxy) -> Self) -> Vec<ExprId>;
}
impl<Shape: Queryable, P: SelectShape> IntoJoinSelect<Shape> for P {
    type Out = P::Out;
    fn lower_select(arena: &mut PlanArena, f: impl Fn(&Shape::Proxy) -> Self) -> Vec<ExprId> {
        capture_values::<Shape, P, _, _>(arena, P::ARITY, f, |v, sink| v.visit(sink))
    }
}
impl<Shape: Queryable, V: crate::explicit::ExShape> IntoJoinSelect<Shape>
    for crate::explicit::Q<V>
{
    type Out = V::Out;
    fn lower_select(arena: &mut PlanArena, f: impl Fn(&Shape::Proxy) -> Self) -> Vec<ExprId> {
        crate::explicit::run_explicit::<Shape, _>(arena, f).ids()
    }
}

/// A joined sum measure may return `Val<V>` (unadorned closure) or `Q<Ex<V>>` (`q!`).
pub trait IntoJoinMeasure<Shape: Queryable>: Sized {
    type Value: Summable;
    #[doc(hidden)]
    fn lower_measure(f: impl Fn(&Shape::Proxy) -> Self) -> (LogicalPlan<Shape>, ExprId);
}
impl<Shape: Queryable, V: crate::group::Measure> IntoJoinMeasure<Shape> for Val<V>
where
    V: ColumnType,
    V::Base: Summable,
{
    type Value = V::Base;
    fn lower_measure(f: impl Fn(&Shape::Proxy) -> Self) -> (LogicalPlan<Shape>, ExprId) {
        sum_measure::<Shape, V>(f)
    }
}
impl<Shape: Queryable, V: crate::group::Measure> IntoJoinMeasure<Shape>
    for crate::explicit::Q<crate::explicit::Ex<V>>
where
    V: ColumnType,
    V::Base: Summable,
{
    type Value = V::Base;
    fn lower_measure(f: impl Fn(&Shape::Proxy) -> Self) -> (LogicalPlan<Shape>, ExprId) {
        let mut plan = Shape::plan().logical;
        let id = crate::explicit::run_explicit::<Shape, _>(&mut plan.data_mut().arena, f).id;
        (plan, id)
    }
}

/// Flat natural-language inner and left joins accepting capturing closures and `q!(|a, b| ..)`.
pub trait FlatJoinExt: JoinStart + Sized {
    fn inner_join<J, Out, F>(
        self,
        right: J,
        on: F,
    ) -> Joined<
        Self::Backend,
        Pair<Self::Row, J::Row>,
        2,
        (Branch<Self::Row, Self::Spec, false>, Branch<J::Row, J::Spec, false>),
        (Self::Handles, J::Handles),
    >
    where
        J: JoinInput<Backend = Self::Backend>,
        Out: IntoJoinFilter<Pair<Self::Row, J::Row>>,
        F: Fn(&<Self::Row as Queryable>::Proxy, &<J::Row as Queryable>::Proxy) -> Out,
    {
        let on = Out::lower_pred(|p| on(&p.0, &p.1));
        let (left, lh) = self.into_branch();
        let (right, rh) = right.into_branch();
        Joined::new(
            JoinTree::Source(()).append(on, Self::Row::LEAVES),
            (left, right),
            (lh, rh),
        )
    }

    fn left_join<J, Out, F>(
        self,
        right: J,
        on: F,
    ) -> Joined<
        Self::Backend,
        Pair<Self::Row, NullableRow<J::Row>>,
        2,
        (Branch<Self::Row, Self::Spec, false>, Branch<J::Row, J::Spec, true>),
        (Self::Handles, J::Handles),
    >
    where
        J: JoinInput<Backend = Self::Backend>,
        J::Row: OptionalField,
        <J::Row as OptionalField>::OptProxy: QProxy,
        Out: IntoJoinFilter<Pair<Self::Row, J::Row>>,
        F: Fn(&<Self::Row as Queryable>::Proxy, &<J::Row as Queryable>::Proxy) -> Out,
    {
        let on = Out::lower_pred(|p| on(&p.0, &p.1));
        let (left, lh) = self.into_branch();
        let (right, rh) = right.into_branch();
        let right = right.into_left();
        Joined::new(
            JoinTree::Source(()).append_left(on, Self::Row::LEAVES, <J::Row as Queryable>::LEAVES),
            (left, right),
            (lh, rh),
        )
    }
}
impl<I: JoinStart> FlatJoinExt for I {}

/// Flat natural-language semi-joins and anti-joins.
pub trait HasExt: JoinInput + Sized
where
    Self::Backend: RelationshipBackend<Self::Source>,
{
    fn has<J, Out, F>(self, right: J, on: F) -> RelatedQuery<Self, J>
    where
        J: JoinInput<Backend = Self::Backend>,
        Out: IntoJoinFilter<Pair<Self::Row, J::Row>>,
        F: Fn(&<Self::Row as Queryable>::Proxy, &<J::Row as Queryable>::Proxy) -> Out,
    {
        related_expr::<Self, J, _, _>(self, right, on, None, true)
    }

    fn lacks<J, Out, F>(self, right: J, on: F) -> RelatedQuery<Self, J>
    where
        J: JoinInput<Backend = Self::Backend>,
        Out: IntoJoinFilter<Pair<Self::Row, J::Row>>,
        F: Fn(&<Self::Row as Queryable>::Proxy, &<J::Row as Queryable>::Proxy) -> Out,
    {
        related_expr::<Self, J, _, _>(self, right, on, None, false)
    }

    fn has_qualified<J, Out, F>(
        self,
        right: qualify::Having<J>,
        on: F,
    ) -> RelatedQuery<Self, J>
    where
        J: JoinInput<Backend = Self::Backend>,
        Out: IntoJoinFilter<Pair<Self::Row, J::Row>>,
        F: Fn(&<Self::Row as Queryable>::Proxy, &<J::Row as Queryable>::Proxy) -> Out,
    {
        related_expr::<Self, J, _, _>(self, right.0, on, right.1 .0, true)
    }

    fn lacks_qualified<J, Out, F>(
        self,
        right: qualify::Having<J>,
        on: F,
    ) -> RelatedQuery<Self, J>
    where
        J: JoinInput<Backend = Self::Backend>,
        Out: IntoJoinFilter<Pair<Self::Row, J::Row>>,
        F: Fn(&<Self::Row as Queryable>::Proxy, &<J::Row as Queryable>::Proxy) -> Out,
    {
        related_expr::<Self, J, _, _>(self, right.0, on, right.1 .0, false)
    }

    fn has_rel<J>(self, right: J) -> RelatedQuery<Self, J>
    where
        Self::Row: RelatedTo<J::Row>,
        J: JoinInput<Backend = Self::Backend>,
    {
        related_expr::<Self, J, bool, _>(self, right, Self::Row::rel, None, true)
    }

    fn lacks_rel<J>(self, right: J) -> RelatedQuery<Self, J>
    where
        Self::Row: RelatedTo<J::Row>,
        J: JoinInput<Backend = Self::Backend>,
    {
        related_expr::<Self, J, bool, _>(self, right, Self::Row::rel, None, false)
    }
}
impl<I: JoinInput> HasExt for I where I::Backend: RelationshipBackend<I::Source> {}

impl<I, J, L, R, P> Join<Relationship<J, P, fn(&L::Proxy, &P) -> bool>> for I
where
    I: JoinStart<Row = L>,
    J: JoinInput<Row = R, Backend = I::Backend>,
    L: Queryable,
    R: Queryable<Proxy = P>,
{
    type Output = Joined<
        I::Backend,
        Pair<L, R>,
        2,
        (Branch<L, I::Spec>, Branch<R, J::Spec>),
        (I::Handles, J::Handles),
    >;
    fn join(self, relationship: Relationship<J, P, fn(&L::Proxy, &P) -> bool>) -> Self::Output {
        let on = predicate::<Pair<L, R>>(|p| (relationship.predicate)(&p.0, &p.1));
        let (left, lh) = self.into_branch();
        let (right, rh) = relationship.input.into_branch();
        Joined::new(
            JoinTree::Source(()).append(on, L::LEAVES),
            (left, right),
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

impl<I, J, L, R, P, C: Into<Qualified<R>>> With<Relationship<J, P, fn(&L::Proxy, &P) -> bool, C>> for I
where
    I: JoinInput<Row = L>,
    I::Backend: RelationshipBackend<I::Source>,
    J: JoinInput<Row = R, Backend = I::Backend>,
    L: Queryable,
    R: Queryable<Proxy = P>,
{
    type Output = RelatedQuery<I, J>;

    fn with(self, relationship: Relationship<J, P, fn(&L::Proxy, &P) -> bool, C>) -> Self::Output {
        related(self, relationship, true)
    }

    fn without(self, relationship: Relationship<J, P, fn(&L::Proxy, &P) -> bool, C>) -> Self::Output {
        related(self, relationship, false)
    }
}

fn related_expr<I, J, Out, F>(
    left: I,
    right: J,
    predicate: F,
    qualifier: Option<qualify::Criterion>,
    presence: bool,
) -> RelatedQuery<I, J>
where
    I: JoinInput,
    I::Backend: RelationshipBackend<I::Source>,
    J: JoinInput<Backend = I::Backend>,
    Out: IntoJoinFilter<Pair<I::Row, J::Row>>,
    F: Fn(&<I::Row as Queryable>::Proxy, &<J::Row as Queryable>::Proxy) -> Out,
{
    let on = Out::lower_pred(|p| predicate(&p.0, &p.1));
    let (left, lh) = left.into_branch();
    let (mut right, rh) = right.into_branch();
    let on = on.and_then(|on| {
        if let Some(test) = qualifier {
            let pairs = on.equality_key_pairs(I::Row::LEAVES)?;
            let keys: Vec<FieldId> = pairs.into_iter().map(|(_, r)| r).collect();
            test.apply(&mut right.plan, &keys)?;
        }
        Ok(on)
    });
    Query::from_input(
        Bound {
            spec: RelatedPlan {
                left,
                right,
                on,
                presence,
            },
            handles: (lh, rh),
        },
        I::Row::plan(),
    )
}

fn related<I, J, L, R, P, C: Into<Qualified<R>>>(
    left: I,
    right: Relationship<J, P, fn(&L::Proxy, &P) -> bool, C>,
    presence: bool,
) -> RelatedQuery<I, J>
where
    I: JoinInput<Row = L>,
    I::Backend: RelationshipBackend<I::Source>,
    J: JoinInput<Row = R, Backend = I::Backend>,
    L: Queryable,
    R: Queryable<Proxy = P>,
{
    related_expr::<I, J, bool, _>(
        left,
        right.input,
        right.predicate,
        right.criterion.into().0,
        presence,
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

    pub(crate) fn into_joined_source(self) -> B::Source<T>
    where
        B: JoinBackend,
        T: Queryable,
        Ps: JoinLeaves<H, Backend = B>,
    {
        B::into_source::<T>(self.into_tree())
    }
    fn filter(mut self, condition: Result<JoinExpression, EvalError>) -> Self {
        self.plan.tree = match condition {
            Ok(condition) => JoinTree::Filter(Box::new(self.plan.tree), condition),
            Err(error) => JoinTree::Invalid(error),
        };
        self
    }
}

fn sum_measure<T, V>(f: impl Fn(&T::Proxy) -> Val<V>) -> (LogicalPlan<T>, ExprId)
where
    T: Queryable,
    V: ColumnType,
{
    let mut plan = T::plan().logical;
    let ids = capture_values::<T, Val<V>, _, _>(&mut plan.data_mut().arena, 1, f, |v, sink| {
        sink(v.term())
    });
    (plan, ids[0])
}

macro_rules! joined_scope {
    ($arity:literal, $shape:ty; $($ty:ident => $($field:tt),+);+) => {
        impl<Backend:JoinBackend, Ps: JoinLeaves<H,Backend=Backend>, H, $($ty: Queryable),+> Joined<Backend, $shape, $arity, Ps,H> {
            pub fn query<Out: IntoJoinFilter<$shape>>(self, f: impl Fn($(&$ty::Proxy),+) -> Out) -> Self {
                self.filter(Out::lower_pred(|p| f($(&p$(.$field)+),+)))
            }
        }

        impl<Backend: JoinBackend, Ps: JoinLeaves<H,Backend=Backend>, H, $($ty: Queryable),+> Joined<Backend, $shape, $arity, Ps,H> {
            /// Projects each matching joined tuple into a [`Queryable`] output `P::Out` (a value,
            /// tuple of up to six columns, or `#[derive(Projection)]` struct), returning an
            /// ordinary [`Query`] stream supporting `.query(..)`, `.group_by(..)`, `.summarize(..)`,
            /// `.order_by(..)`, `.skip(..)`, `.take(..)`, `.distinct()`, `.rows()`, and `.pages(..)`.
            pub fn select<P, F>(
                self,
                f: F,
            ) -> Query<Backend::Source<$shape>, P::Out, Projected, Bound<JoinPlan<$shape,$arity,Ps>,H>>
            where
                P: IntoJoinSelect<$shape>,
                F: Fn($(&$ty::Proxy),+) -> P,
            {
                let mut plan = <$shape>::plan();
                {
                    let data = plan.logical.data_mut();
                    let exprs = P::lower_select(&mut data.arena, |p| f($(&p$(.$field)+),+));
                    data.projections = exprs;
                    data.projection_start = data.stages.len();
                    data.refresh_mask();
                }
                Query::from_input(
                    Bound { spec: self.plan, handles: self.handles },
                    Plan::from_logical(plan.logical),
                )
            }

            /// Adds the selected values with checked arithmetic.
            pub fn sum<M: IntoJoinMeasure<$shape>>(
                self,
                f: impl Fn($(&$ty::Proxy),+) -> M,
            ) -> Exec<
                Backend::Source<$shape>,
                crate::Question<$shape, crate::question::Measures<<M::Value as Summable>::Total>>,
            > {
                let (plan, expr) = M::lower_measure(|p| f($(&p$(.$field)+),+));
                Exec::new(
                    Backend::into_source::<$shape>(self.into_tree()),
                    crate::Question::new(
                        plan,
                        crate::question::Measures::new(vec![AggregateOp::Sum {
                            expr,
                            total: <<M::Value as Summable>::Total as SumTotal>::KIND,
                        }]),
                    ),
                )
            }

            pub fn count(
                self,
            ) -> Exec<
                Backend::Source<$shape>,
                crate::Question<$shape, crate::question::RowCount>,
            > {
                Backend::into_source::<$shape>(self.into_tree()).count()
            }

            pub fn exists(
                self,
            ) -> Exec<
                Backend::Source<$shape>,
                crate::Question<$shape, crate::question::Exists>,
            > {
                Backend::into_source::<$shape>(self.into_tree()).exists()
            }
        }
    };
}

macro_rules! next_join {
    ($arity:literal, $shape:ty, $($n:tt : $ps:ident $h:ident),+; $($ty:ident => $($field:tt),+);+) => {
        impl<Backend, I, R, P, $($ps, $h,)+ $($ty),+> Join<Relationship<I, P, fn($(&$ty::Proxy,)+ &P) -> bool>>
            for Joined<Backend, $shape, $arity, ($($ps,)+),($($h,)+)>
        where
            Backend: JoinBackend,
            I: JoinInput<Row = R, Backend = Backend>,
            R: Queryable<Proxy = P>,
            $($ty: Queryable),+
        {
            type Output = Joined<Backend, Pair<$shape, R>, { $arity + 1 }, ($($ps,)+ InputBranch<I>), ($($h,)+ I::Handles)>;
            fn join(self, next: Relationship<I, P, fn($(&$ty::Proxy,)+ &P) -> bool>) -> Self::Output {
                let on = predicate::<Pair<$shape, R>>(|p| (next.predicate)($(&p.0$(.$field)+,)+ &p.1));
                let (right,rh) = next.input.into_branch();
                Joined::new(self.plan.tree.append(on, <$shape>::LEAVES), ($(self.plan.branches.$n,)+right), ($(self.handles.$n,)+rh))
            }
        }

        impl<Backend: JoinBackend, $($ps, $h,)+ $($ty: Queryable),+>
            Joined<Backend, $shape, $arity, ($($ps,)+), ($($h,)+)>
        {
            pub fn inner_join<I, R, Out, F>(
                self,
                right: I,
                on: F,
            ) -> Joined<
                Backend,
                Pair<$shape, R>,
                { $arity + 1 },
                ($($ps,)+ InputBranch<I>),
                ($($h,)+ I::Handles),
            >
            where
                I: JoinInput<Row = R, Backend = Backend>,
                R: Queryable,
                Out: IntoJoinFilter<Pair<$shape, R>>,
                F: Fn($(&$ty::Proxy,)+ &R::Proxy) -> Out,
            {
                let on = Out::lower_pred(|p| on($(&p.0$(.$field)+,)+ &p.1));
                let (right, rh) = right.into_branch();
                Joined::new(
                    self.plan.tree.append(on, <$shape>::LEAVES),
                    ($(self.plan.branches.$n,)+ right),
                    ($(self.handles.$n,)+ rh),
                )
            }

            pub fn left_join<I, R, Out, F>(
                self,
                right: I,
                on: F,
            ) -> Joined<
                Backend,
                Pair<$shape, NullableRow<R>>,
                { $arity + 1 },
                ($($ps,)+ Branch<R, I::Spec, true>),
                ($($h,)+ I::Handles),
            >
            where
                I: JoinInput<Row = R, Backend = Backend>,
                R: Queryable + OptionalField,
                R::OptProxy: QProxy,
                Out: IntoJoinFilter<Pair<$shape, R>>,
                F: Fn($(&$ty::Proxy,)+ &R::Proxy) -> Out,
            {
                let on = Out::lower_pred(|p| on($(&p.0$(.$field)+,)+ &p.1));
                let (right, rh) = right.into_branch();
                let right = right.into_left();
                Joined::new(
                    self.plan.tree.append_left(on, <$shape>::LEAVES, <R as Queryable>::LEAVES),
                    ($(self.plan.branches.$n,)+ right),
                    ($(self.handles.$n,)+ rh),
                )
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
pub type LeafPermitChecker =
    Arc<dyn Fn(&'static Schema, u16, ColumnUsage) -> Result<(), EvalError> + Send + Sync>;

#[doc(hidden)]
#[derive(Clone)]
pub struct LeafGuardSlot {
    pub schema: &'static Schema,
    pub width: usize,
    pub check: Option<LeafPermitChecker>,
}

#[doc(hidden)]
pub struct MemoryJoin<'a> {
    read: Box<dyn FnOnce() -> Result<Rows<'a>, EvalError> + 'a>,
    indexes: Option<&'a RelationshipIndexes>,
    pub(crate) schema: &'static Schema,
    pub(crate) width: usize,
    pub(crate) touches: Vec<RecordedTouch>,
    pub(crate) leaf_guard: Option<LeafPermitChecker>,
    pub(crate) extra_guards: Vec<(&'static Schema, LeafPermitChecker)>,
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
    type Family = InMemory;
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
        let mut user_touches = Vec::new();
        plan.collect_schema_stage_touches(true, &mut user_touches);
        let (inner, scope) = self.into_scoped_parts();
        let mut prior = Vec::new();
        inner.prior_touches(&mut prior);
        prior.extend(user_touches);
        let effective = crate::scoped::prepend_scope_logical(&scope, &plan);
        let mut leaf = inner.join_leaf(effective);
        leaf.touches = prior;
        leaf
    }
}

fn memory_leaf<'a, S: MemSource + 'a>(source: S, plan: LogicalPlan<S::Entity>) -> MemoryJoin<'a>
where
    S::Item: 'a,
{
    use crate::collections::MemItem;
    let mut touches = Vec::new();
    source.prior_touches(&mut touches);
    plan.collect_schema_stage_touches(true, &mut touches);
    let extra_guards = source_extra_guards(&source);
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
        schema: S::Entity::schema(),
        width: S::Entity::LEAVES,
        touches,
        leaf_guard: None,
        extra_guards,
    }
}

fn source_extra_guards<S: MemSource>(source: &S) -> Vec<(&'static Schema, LeafPermitChecker)> {
    let mut guards = Vec::new();
    source.collect_mem_guards(&mut guards);
    guards
}

#[doc(hidden)]
pub struct MemoryRelated<'a, S: MemSource> {
    left: S,
    plan: LogicalPlan<S::Entity>,
    right: MemoryJoin<'a>,
    on: Result<JoinExpression, EvalError>,
    presence: bool,
    extra_guards: Vec<(&'static Schema, LeafPermitChecker)>,
    touches: Vec<RecordedTouch>,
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
        let mut touches = Vec::new();
        left.prior_touches(&mut touches);
        plan.collect_schema_stage_touches(true, &mut touches);
        touches.extend(right.touches.iter().copied());
        if let Ok(ref on_expr) = on {
            on_expr.collect_pair_touches(
                S::Entity::schema(),
                S::Entity::LEAVES,
                right.schema,
                &mut touches,
            );
        }
        let mut extra_guards = source_extra_guards(&left);
        if let Some(ref rg) = right.leaf_guard {
            extra_guards.push((right.schema, Arc::clone(rg)));
        }
        extra_guards.extend(right.extra_guards.iter().cloned());
        MemoryRelated {
            left,
            plan,
            right,
            on,
            presence,
            extra_guards,
            touches,
        }
    }
}

impl<S: MemSource> LinqSource for MemoryRelated<'_, S> {
    type Entity = S::Entity;
    type Family = InMemory;

    fn prior_touches(&self, out: &mut Vec<RecordedTouch>) {
        out.extend_from_slice(&self.touches);
    }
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

    fn collect_mem_guards(&self, out: &mut Vec<(&'static Schema, LeafPermitChecker)>) {
        out.extend(self.extra_guards.iter().cloned());
    }

    fn authorize_mem_plan(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        projection: ProjectionAccess<'_>,
    ) -> Result<(), EvalError> {
        if self.extra_guards.is_empty() {
            return Ok(());
        }
        let mut touches = self.touches.clone();
        let mut post = Vec::new();
        plan.collect_plan_touches(projection, &mut post);
        let left_schema = S::Entity::schema();
        for t in post {
            match t {
                RecordedTouch::Local(fid, u) => {
                    touches.push(RecordedTouch::Schema(left_schema, fid, u));
                }
                other => touches.push(other),
            }
        }
        for touch in touches {
            if let RecordedTouch::Schema(s, fid, u) = touch {
                for (gs, checker) in &self.extra_guards {
                    if *gs == s {
                        checker(s, fid, u)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        let on = self.on?;
        let left_width = S::Entity::LEAVES;
        let pairs = on.equality_key_pairs(left_width)?;
        if pairs
            .iter()
            .any(|&(lk, _)| matches!(on.schema.col(lk).ty, ColType::F64))
        {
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

fn collect_mem_join_slots<'a>(
    tree: &JoinTree<MemoryJoin<'a>>,
    slots: &mut Vec<LeafGuardSlot>,
    extra: &mut Vec<(&'static Schema, LeafPermitChecker)>,
) {
    match tree {
        JoinTree::Invalid(_) => {}
        JoinTree::Source(leaf) => {
            slots.push(LeafGuardSlot {
                schema: leaf.schema,
                width: leaf.width,
                check: leaf.leaf_guard.clone(),
            });
            extra.extend(leaf.extra_guards.iter().cloned());
        }
        JoinTree::Filter(inner, _) => collect_mem_join_slots(inner, slots, extra),
        JoinTree::Inner { left, right, .. } | JoinTree::Left { left, right, .. } => {
            collect_mem_join_slots(left, slots, extra);
            slots.push(LeafGuardSlot {
                schema: right.schema,
                width: right.width,
                check: right.leaf_guard.clone(),
            });
            extra.extend(right.extra_guards.iter().cloned());
        }
    }
}

#[doc(hidden)]
pub fn authorize_join_slots(
    slots: &[LeafGuardSlot],
    extra: &[(&'static Schema, LeafPermitChecker)],
    touches: &[RecordedTouch],
) -> Result<(), EvalError> {
    if slots.iter().all(|s| s.check.is_none()) && extra.is_empty() {
        return Ok(());
    }
    for &touch in touches {
        match touch {
            RecordedTouch::Local(fid, usage) => {
                let mut rem = usize::from(fid);
                for slot in slots {
                    if rem < slot.width {
                        if let Some(ref check) = slot.check {
                            check(slot.schema, rem as u16, usage)?;
                        }
                        for (gs, check) in extra {
                            if *gs == slot.schema {
                                check(slot.schema, rem as u16, usage)?;
                            }
                        }
                        break;
                    }
                    rem -= slot.width;
                }
            }
            RecordedTouch::Schema(schema, fid, usage) => {
                for (gs, check) in extra {
                    if *gs == schema {
                        check(schema, fid, usage)?;
                    }
                }
                for slot in slots {
                    if slot.schema == schema {
                        if let Some(ref check) = slot.check {
                            check(schema, fid, usage)?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

impl<'a, Shape: Queryable> MemSource for JoinedSource<MemoryJoin<'a>, Shape> {
    type Item = Shape;
    const ORDER: OrderState = OrderState::TotalOrder;

    fn authorize_mem_plan(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        projection: ProjectionAccess<'_>,
    ) -> Result<(), EvalError> {
        let mut slots = Vec::new();
        let mut extra = Vec::new();
        collect_mem_join_slots(&self.tree, &mut slots, &mut extra);
        if slots.iter().all(|s| s.check.is_none()) && extra.is_empty() {
            return Ok(());
        }
        let mut touches = Vec::new();
        self.tree.collect_backend_touches(&mut touches);
        plan.collect_plan_touches(projection, &mut touches);
        authorize_join_slots(&slots, &extra, &touches)
    }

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

impl<
        'a,
        P0: BindInput<H0>,
        P1: BindInput<H1>,
        H0,
        H1,
        A: Queryable,
        B: Queryable,
    >
    Joined<
        MemoryJoin<'a>,
        Pair<A, B>,
        2,
        (Branch<A, P0, false>, Branch<B, P1, false>),
        (H0, H1),
    >
where
    P0::Source: JoinSource<Entity = A, Backend = MemoryJoin<'a>>,
    P1::Source: JoinSource<Entity = B, Backend = MemoryJoin<'a>>,
{
    fn eval_pairs(self) -> Result<Vec<(&'a A, &'a B)>, EvalError> {
        let tree = self.into_tree();
        let mut slots = Vec::new();
        let mut extra = Vec::new();
        collect_mem_join_slots(&tree, &mut slots, &mut extra);
        if slots.iter().any(|s| s.check.is_some()) || !extra.is_empty() {
            let mut touches = Vec::new();
            tree.collect_backend_touches(&mut touches);
            for fid in 0..Pair::<A, B>::LEAVES {
                touches.push(RecordedTouch::Local(fid as u16, ColumnUsage::Project));
            }
            authorize_join_slots(&slots, &extra, &touches)?;
        }
        let mut out = Vec::new();
        tree.visit_with_refs(&mut |_row, refs| {
            let a = refs
                .get(0)
                .and_then(|slot| slot.downcast_ref::<A>())
                .ok_or(EvalError::UnsupportedJoin("left join source does not lend borrowed references"))?;
            let b = refs.get(1)
                .and_then(|slot| slot.downcast_ref::<B>())
                .ok_or(EvalError::UnsupportedJoin("right join source does not lend borrowed references"))?;
            out.push((a, b));
            Ok(())
        })?;
        Ok(out)
    }

    /// Lazily materializes zero-copy borrowed entity reference pairs `(&A, &B)` without cloning rows.
    /// Available only on in-memory borrowed sources (`MemoryJoin`).
    pub fn pairs(
        self,
    ) -> Exec<
        Self,
        MemClosureOp<
            (&'a A, &'a B),
            Vec<(&'a A, &'a B)>,
            fn(Self) -> Result<Vec<(&'a A, &'a B)>, EvalError>,
            fn(Vec<(&'a A, &'a B)>) -> Vec<(&'a A, &'a B)>,
        >,
    > {
        Exec::new(self, MemClosureOp::new(Self::eval_pairs, std::convert::identity))
    }
}

impl<
        'a,
        P0: BindInput<H0>,
        P1: BindInput<H1>,
        H0,
        H1,
        A: Queryable,
        B: Queryable + OptionalField,
    >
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
        let mut slots = Vec::new();
        let mut extra = Vec::new();
        collect_mem_join_slots(&tree, &mut slots, &mut extra);
        if slots.iter().any(|s| s.check.is_some()) || !extra.is_empty() {
            let mut touches = Vec::new();
            tree.collect_backend_touches(&mut touches);
            for fid in 0..(A::LEAVES + <B as Queryable>::LEAVES) {
                touches.push(RecordedTouch::Local(fid as u16, ColumnUsage::Project));
            }
            authorize_join_slots(&slots, &extra, &touches)?;
        }
        let mut out = Vec::new();
        tree.visit_with_refs(&mut |_row, refs| {
            let a = refs
                .get(0)
                .and_then(|slot| slot.downcast_ref::<A>())
                .ok_or(EvalError::UnsupportedJoin("left join source does not lend borrowed references"))?;
            let slot1 = refs
                .get(1)
                .ok_or(EvalError::UnsupportedJoin("right join source does not lend borrowed references"))?;
            let b = if let Some(b) = slot1.downcast_ref::<B>() {
                Some(b)
            } else if slot1.downcast_ref::<Option<()>>().is_some() {
                None
            } else {
                return Err(EvalError::UnsupportedJoin("right join source does not lend borrowed references"));
            };
            out.push((a, b));
            Ok(())
        })?;
        Ok(out)
    }

    /// Lazily materializes zero-copy borrowed entity reference pairs `(&A, Option<&B>)` for a `left_join`.
    /// Available only on in-memory borrowed sources (`MemoryJoin`).
    pub fn pairs(
        self,
    ) -> Exec<
        Self,
        MemClosureOp<
            (&'a A, Option<&'a B>),
            Vec<(&'a A, Option<&'a B>)>,
            fn(Self) -> Result<Vec<(&'a A, Option<&'a B>)>, EvalError>,
            fn(Vec<(&'a A, Option<&'a B>)>) -> Vec<(&'a A, Option<&'a B>)>,
        >,
    > {
        Exec::new(self, MemClosureOp::new(Self::eval_pairs, std::convert::identity))
    }
}

impl<
        'a,
        Ps: JoinLeaves<H, Backend = MemoryJoin<'a>>,
        H,
        A: Queryable,
        B: Queryable,
        C: Queryable,
    > Joined<MemoryJoin<'a>, Pair<Pair<A, B>, C>, 3, Ps, H>
{
    fn eval_tuples(self) -> Result<Vec<(&'a A, &'a B, &'a C)>, EvalError> {
        let tree = self.into_tree();
        let mut slots = Vec::new();
        let mut extra = Vec::new();
        collect_mem_join_slots(&tree, &mut slots, &mut extra);
        if slots.iter().any(|s| s.check.is_some()) || !extra.is_empty() {
            let mut touches = Vec::new();
            tree.collect_backend_touches(&mut touches);
            for fid in 0..Pair::<Pair<A, B>, C>::LEAVES {
                touches.push(RecordedTouch::Local(fid as u16, ColumnUsage::Project));
            }
            authorize_join_slots(&slots, &extra, &touches)?;
        }
        let mut out = Vec::new();
        tree.visit_with_refs(&mut |_row, refs| {
            let a = refs
                .get(0)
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

    pub fn tuples(
        self,
    ) -> Exec<
        Self,
        MemClosureOp<
            (&'a A, &'a B, &'a C),
            Vec<(&'a A, &'a B, &'a C)>,
            fn(Self) -> Result<Vec<(&'a A, &'a B, &'a C)>, EvalError>,
            fn(Vec<(&'a A, &'a B, &'a C)>) -> Vec<(&'a A, &'a B, &'a C)>,
        >,
    > {
        Exec::new(self, MemClosureOp::new(Self::eval_tuples, std::convert::identity))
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
        let mut slots = Vec::new();
        let mut extra = Vec::new();
        collect_mem_join_slots(&tree, &mut slots, &mut extra);
        if slots.iter().any(|s| s.check.is_some()) || !extra.is_empty() {
            let mut touches = Vec::new();
            tree.collect_backend_touches(&mut touches);
            for fid in 0..Pair::<Pair<Pair<A, B>, C>, D>::LEAVES {
                touches.push(RecordedTouch::Local(fid as u16, ColumnUsage::Project));
            }
            authorize_join_slots(&slots, &extra, &touches)?;
        }
        let mut out = Vec::new();
        tree.visit_with_refs(&mut |_row, refs| {
            let a = refs
                .get(0)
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

    pub fn tuples(
        self,
    ) -> Exec<
        Self,
        MemClosureOp<
            (&'a A, &'a B, &'a C, &'a D),
            Vec<(&'a A, &'a B, &'a C, &'a D)>,
            fn(Self) -> Result<Vec<(&'a A, &'a B, &'a C, &'a D)>, EvalError>,
            fn(Vec<(&'a A, &'a B, &'a C, &'a D)>) -> Vec<(&'a A, &'a B, &'a C, &'a D)>,
        >,
    > {
        Exec::new(self, MemClosureOp::new(Self::eval_tuples, std::convert::identity))
    }
}

impl JoinBackend for MemoryJoin<'_> {
    type Family = InMemory;
    type Source<Shape: Queryable> = JoinedSource<Self, Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        JoinedSource::new(tree)
    }

    fn leaf_touches(&self, base_offset: usize, out: &mut Vec<RecordedTouch>) -> usize {
        for &touch in &self.touches {
            match touch {
                RecordedTouch::Schema(s, fid, u) if s == self.schema => {
                    out.push(RecordedTouch::Local(base_offset as u16 + fid, u));
                }
                RecordedTouch::Local(fid, u) => {
                    out.push(RecordedTouch::Local(base_offset as u16 + fid, u));
                }
                other => out.push(other),
            }
        }
        self.width
    }

    fn apply_leaf_permit(
        mut self,
        user_touches: Vec<RecordedTouch>,
        checker: Option<LeafPermitChecker>,
    ) -> Self {
        self.touches = user_touches;
        self.leaf_guard = match (self.leaf_guard, checker) {
            (None, g) => g,
            (Some(a), None) => Some(a),
            (Some(a), Some(b)) => Some(Arc::new(move |s, f, u| {
                a(s, f, u)?;
                b(s, f, u)
            })),
        };
        self
    }
}
type Visit<'a> = dyn FnMut(&dyn Fn(FieldId) -> Scalar) -> Result<(), EvalError> + 'a;
type VisitRefs<'r, 'a> =
    dyn FnMut(&dyn Fn(FieldId) -> Scalar, &[&'r dyn Any]) -> Result<(), EvalError> + 'a;

const NONE_SENTINEL: &Option<()> = &None;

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
            combined.push(NONE_SENTINEL as &'r dyn Any);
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
                if on.evaluate(&row)? == Scalar::Bool(true) {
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
            if lkey != Scalar::Null {
                if let Some(matches) = index.get(&lkey) {
                    for &i in matches {
                        let right = |field| (rows.read)(i, field);
                        combined.clear();
                        combined.extend_from_slice(left_refs);
                        if let Some(&r_ref) = rows.refs.get(i) {
                            combined.push(r_ref);
                        }
                        pass(&|field| read_pair(left, &right, left_width, field), &combined)?;
                    }
                    return Ok(());
                }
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
        if !has_null {
            if let Some(matches) = index.get(&key) {
                for &i in matches {
                    let right = |field| (rows.read)(i, field);
                    combined.clear();
                    combined.extend_from_slice(left_refs);
                    if let Some(&r_ref) = rows.refs.get(i) {
                        combined.push(r_ref);
                    }
                    pass(&|field| read_pair(left, &right, left_width, field), &combined)?;
                }
                return Ok(());
            }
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
                if condition.evaluate(row)? == Scalar::Bool(true) {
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
