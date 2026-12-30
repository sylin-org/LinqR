use super::*;

/// Captured logical expression evaluated against a composite joined schema.
#[derive(Clone)]
pub struct JoinExpression {
    /// Composite schema covering the joined row shape.
    pub schema: &'static Schema,
    /// Expression arena containing the captured nodes and parameters.
    pub arena: Arc<PlanArena>,
    /// Root expression node within `arena`.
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
    pub(super) tree: JoinTree<B>,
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
    pub(super) plan: JoinPlan<T, N, Ps>,
    pub(super) handles: H,
    pub(super) backend: PhantomData<fn() -> B>,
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
pub struct PairProxy<L, R>(pub(super) L::Proxy, pub(super) R::Proxy)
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
    fn source_leaf(field: FieldId) -> (&'static Schema, FieldId) {
        if usize::from(field.0) < L::LEAVES {
            L::source_leaf(field)
        } else {
            R::source_leaf(FieldId(field.0 - L::LEAVES as u16))
        }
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
    fn source_leaf(field: FieldId) -> (&'static Schema, FieldId) {
        R::source_leaf(field)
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

pub(super) fn predicate<T: Queryable, O: IntoFilter<T>>(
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

impl JoinTree<()> {
    pub(super) fn append(self, on: Result<JoinExpression, EvalError>, left_width: usize) -> Self {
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

    pub(super) fn append_left(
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
