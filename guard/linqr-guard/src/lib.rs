//! Contributor-driven access checks, demand-aware column permissions, flow source guards,
//! multi-relation guard composition, and veiled presentation for LinqR plans.

use linqr::cardinality::{Cardinality, CardinalitySource};
use linqr::collections::MemSource;
use linqr::entity::{ColumnDef, FromRow, Schema};
use linqr::group::AggregateSource;
use linqr::ir::{
    AggregateOp, EvalError, ExprId, ExprNode, FieldId, Filter, GroupSlot, GroupSpec, LogicalPlan,
    LogicalStage, PlanArena, Projected, Scalar,
};
use linqr::join::{JoinExpression, JoinTree, JoinedTreeSource, Pair};
use linqr::query::{AsyncExecutor, Executor, Fetch, LinqSource, Query, Terminals};
use linqr::scoped::{prepend_scope_logical, prepend_scope_logical_ops, prepend_scope_plan};
use linqr::Queryable;
use std::collections::BTreeSet;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

pub use linqr::ScalarPresenter;
pub use linqr_guard_macros::guard;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ColumnUsage {
    Filter,
    Sort,
    Project,
    Explain,
}

/// Terminal demand shape inspected by [`Guard::check_demand`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardDemand {
    /// Output rows or projected column values leave the query (`all`, `one`, `to_vec`, `paging`, `watch`).
    Rows,
    /// Only row cardinality or existence leaves the query (`count`, `exists`, `at_least`, `is_unique`).
    /// Unreferenced classified columns are not treated as projected.
    ScalarAggregate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessDecision {
    Abstain,
    Permit,
    Deny(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denied {
    pub field: String,
    pub usage: ColumnUsage,
    pub reason: String,
}

impl std::fmt::Display for Denied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "access to {} as {:?} was denied", self.field, self.usage)
    }
}
impl std::error::Error for Denied {}

/// Error returned when running a query through a [`Guarded`] flow source.
#[derive(Debug, PartialEq, Eq)]
pub enum GuardedError<E> {
    Denied(Denied),
    Source(E),
}

impl<E> From<Denied> for GuardedError<E> {
    fn from(denied: Denied) -> Self {
        Self::Denied(denied)
    }
}

impl<E: std::fmt::Display> std::fmt::Display for GuardedError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Denied(denied) => denied.fmt(f),
            Self::Source(err) => err.fmt(f),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for GuardedError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Denied(denied) => Some(denied),
            Self::Source(err) => Some(err),
        }
    }
}

pub trait GuardContributor<Ctx> {
    fn check_column(
        &self,
        _column: &ColumnDef,
        _usage: ColumnUsage,
        _context: &Ctx,
    ) -> AccessDecision {
        AccessDecision::Abstain
    }
    fn veil_scalar(&self, _column: &ColumnDef, _value: &Scalar, _context: &Ctx) -> Option<String> {
        None
    }
    fn on_access(&self, _column: &ColumnDef, _usage: ColumnUsage, _context: &Ctx) {}
}

/// Default entity marker for schema-agnostic [`Guard`] instances.
pub struct AnyEntity;

/// Entity-scoped marker for single-relation [`Guard`] instances built via [`Guard::for_entity`].
pub struct Entity<T>(PhantomData<fn() -> T>);

mod sealed {
    use linqr::join::Pair;
    use linqr::Queryable;

    pub trait GuardScope<E: Queryable> {}
    impl<E: Queryable> GuardScope<E> for super::AnyEntity {}
    impl<E: Queryable> GuardScope<E> for super::Entity<E> {}
    impl<L: Queryable, R: Queryable> GuardScope<Pair<L, R>> for Pair<L, R> {}

    pub trait GuardedRelation {
        type Target: Queryable;
    }
    impl<T: Queryable> GuardedRelation for super::Entity<T> {
        type Target = T;
    }
    impl<L: Queryable, R: Queryable> GuardedRelation for Pair<L, R> {
        type Target = Pair<L, R>;
    }
}

/// Marker trait indicating that a [`Guard<Ctx, Self>`] may guard plans over entity `E`.
pub trait GuardScope<E: Queryable>: sealed::GuardScope<E> {}
impl<T: sealed::GuardScope<E>, E: Queryable> GuardScope<E> for T {}

enum GuardPolicy<Ctx> {
    Leaf {
        contributors: Vec<Arc<dyn GuardContributor<Ctx> + Send + Sync>>,
    },
    Joined {
        left_leaves: usize,
        left_schema: &'static Schema,
        right_schema: &'static Schema,
        left: Arc<GuardPolicy<Ctx>>,
        right: Arc<GuardPolicy<Ctx>>,
    },
}

impl<Ctx> Clone for GuardPolicy<Ctx> {
    fn clone(&self) -> Self {
        match self {
            Self::Leaf { contributors } => Self::Leaf {
                contributors: contributors.clone(),
            },
            Self::Joined {
                left_leaves,
                left_schema,
                right_schema,
                left,
                right,
            } => Self::Joined {
                left_leaves: *left_leaves,
                left_schema,
                right_schema,
                left: Arc::clone(left),
                right: Arc::clone(right),
            },
        }
    }
}

impl<Ctx> GuardPolicy<Ctx> {
    fn leaf() -> Self {
        Self::Leaf {
            contributors: Vec::new(),
        }
    }

    fn allowed_column(
        contributors: &[Arc<dyn GuardContributor<Ctx> + Send + Sync>],
        column: &ColumnDef,
        usage: ColumnUsage,
        context: &Ctx,
    ) -> Result<(), Denied> {
        let deny = |reason| Denied {
            field: column.path.join("."),
            usage,
            reason,
        };
        let mut permit = false;
        for contributor in contributors {
            match contributor.check_column(column, usage, context) {
                AccessDecision::Abstain => {}
                AccessDecision::Permit => permit = true,
                AccessDecision::Deny(reason) => return Err(deny(reason)),
            }
        }
        if permit || column.note("guard", "class").is_none() {
            Ok(())
        } else {
            Err(deny("classified column requires a permit".into()))
        }
    }

    fn access_column(
        contributors: &[Arc<dyn GuardContributor<Ctx> + Send + Sync>],
        column: &ColumnDef,
        usage: ColumnUsage,
        context: &Ctx,
    ) {
        for contributor in contributors {
            contributor.on_access(column, usage, context);
        }
    }

    fn allowed_field(
        &self,
        id: u16,
        schema: &Schema,
        usage: ColumnUsage,
        context: &Ctx,
    ) -> Result<(), Denied> {
        match self {
            Self::Leaf { contributors } => {
                Self::allowed_column(contributors, schema.col(FieldId(id)), usage, context)
            }
            Self::Joined {
                left_leaves,
                left_schema,
                right_schema,
                left,
                right,
            } => {
                if usize::from(id) < *left_leaves {
                    left.allowed_field(id, left_schema, usage, context)
                } else {
                    right.allowed_field(id - *left_leaves as u16, right_schema, usage, context)
                }
            }
        }
    }

    fn access_field(&self, id: u16, schema: &Schema, usage: ColumnUsage, context: &Ctx) {
        match self {
            Self::Leaf { contributors } => {
                Self::access_column(contributors, schema.col(FieldId(id)), usage, context);
            }
            Self::Joined {
                left_leaves,
                left_schema,
                right_schema,
                left,
                right,
            } => {
                if usize::from(id) < *left_leaves {
                    left.access_field(id, left_schema, usage, context);
                } else {
                    right.access_field(id - *left_leaves as u16, right_schema, usage, context);
                }
            }
        }
    }

    fn resolve_by_path<'a>(
        &'a self,
        path: &[&str],
    ) -> (
        &'a [Arc<dyn GuardContributor<Ctx> + Send + Sync>],
        Option<&'static ColumnDef>,
    ) {
        match self {
            Self::Leaf { contributors } => (contributors.as_slice(), None),
            Self::Joined {
                left_schema,
                right_schema,
                left,
                right,
                ..
            } => {
                if let Some((&"left", rest)) = path.split_first() {
                    let (contributors, col) = left.resolve_by_path(rest);
                    let col = col.or_else(|| {
                        left_schema
                            .columns
                            .iter()
                            .find(|c| c.path.as_slice() == rest)
                    });
                    (contributors, col)
                } else if let Some((&"right", rest)) = path.split_first() {
                    let (contributors, col) = right.resolve_by_path(rest);
                    let col = col.or_else(|| {
                        right_schema
                            .columns
                            .iter()
                            .find(|c| c.path.as_slice() == rest)
                    });
                    (contributors, col)
                } else {
                    (&[], None)
                }
            }
        }
    }
}

pub struct Guard<Ctx, T = AnyEntity> {
    policy: Arc<GuardPolicy<Ctx>>,
    _target: PhantomData<fn() -> T>,
}

impl<Ctx, T> Clone for Guard<Ctx, T> {
    fn clone(&self) -> Self {
        Self {
            policy: Arc::clone(&self.policy),
            _target: PhantomData,
        }
    }
}

impl<Ctx> Default for Guard<Ctx, AnyEntity> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Ctx> Guard<Ctx, AnyEntity> {
    pub fn new() -> Self {
        Self {
            policy: Arc::new(GuardPolicy::leaf()),
            _target: PhantomData,
        }
    }

    /// Creates a typed single-entity guard over `E` that can be composed with other entity guards
    /// via [`Guard::join`].
    pub fn for_entity<E: Queryable>() -> Guard<Ctx, Entity<E>> {
        Guard {
            policy: Arc::new(GuardPolicy::leaf()),
            _target: PhantomData,
        }
    }

    /// Attaches a contributor to this guard.
    pub fn with(mut self, contributor: impl GuardContributor<Ctx> + Send + Sync + 'static) -> Self {
        if let GuardPolicy::Leaf { contributors } = Arc::make_mut(&mut self.policy) {
            contributors.push(Arc::new(contributor));
        }
        self
    }

    /// Specializes a schema-agnostic guard to a specific entity `E` for multi-relation composition.
    pub fn into_entity<E: Queryable>(self) -> Guard<Ctx, Entity<E>> {
        Guard {
            policy: self.policy,
            _target: PhantomData,
        }
    }

    /// Composes two schema-agnostic guards for a `Pair<L, R>` join, routing `0..L::LEAVES` to
    /// `self` and `L::LEAVES..L::LEAVES + R::LEAVES` to `right`.
    pub fn join_pair<L: Queryable, R: Queryable>(
        &self,
        right: &Guard<Ctx, AnyEntity>,
    ) -> Guard<Ctx, Pair<L, R>> {
        Guard {
            policy: Arc::new(GuardPolicy::Joined {
                left_leaves: L::LEAVES,
                left_schema: L::schema(),
                right_schema: R::schema(),
                left: Arc::clone(&self.policy),
                right: Arc::clone(&right.policy),
            }),
            _target: PhantomData,
        }
    }
}

impl<Ctx, E: Queryable> Default for Guard<Ctx, Entity<E>> {
    fn default() -> Self {
        Guard::for_entity::<E>()
    }
}

impl<Ctx, E: Queryable> Guard<Ctx, Entity<E>> {
    /// Attaches a contributor to this entity guard.
    pub fn with(mut self, contributor: impl GuardContributor<Ctx> + Send + Sync + 'static) -> Self {
        if let GuardPolicy::Leaf { contributors } = Arc::make_mut(&mut self.policy) {
            contributors.push(Arc::new(contributor));
        }
        self
    }
}

impl<Ctx, L> Guard<Ctx, L>
where
    L: sealed::GuardedRelation,
{
    /// Composes two relation guards into a multi-relation guard over `Pair<L, R>`, mapping
    /// `0..L::LEAVES` to `self` and `L::LEAVES..L::LEAVES + R::LEAVES` to `right`.
    pub fn join<R>(
        &self,
        right: &Guard<Ctx, R>,
    ) -> Guard<Ctx, Pair<L::Target, R::Target>>
    where
        R: sealed::GuardedRelation,
    {
        Guard {
            policy: Arc::new(GuardPolicy::Joined {
                left_leaves: <L::Target as Queryable>::LEAVES,
                left_schema: <L::Target as Queryable>::schema(),
                right_schema: <R::Target as Queryable>::schema(),
                left: Arc::clone(&self.policy),
                right: Arc::clone(&right.policy),
            }),
            _target: PhantomData,
        }
    }
}

fn visit_resolved(
    arena: &PlanArena,
    groups: &[&GroupSpec],
    id: ExprId,
    usage: ColumnUsage,
    touches: &mut BTreeSet<(u16, ColumnUsage)>,
) {
    match arena.node(id) {
        ExprNode::Field(fid) | ExprNode::InSet(fid, _) => {
            touches.insert((fid.0, usage));
        }
        ExprNode::GroupSlot {
            generation, slot, ..
        } => {
            if let Some(spec) = groups.iter().find(|g| g.generation == *generation) {
                if let Some(gs) = spec.slots.get(*slot as usize) {
                    match gs {
                        GroupSlot::Key(k) => {
                            visit_resolved(arena, groups, spec.keys[*k], usage, touches);
                        }
                        GroupSlot::Aggregate(op) => {
                            if let Some(expr) = op.expr() {
                                visit_resolved(arena, groups, expr, usage, touches);
                            }
                        }
                    }
                }
            }
        }
        ExprNode::Not(x)
        | ExprNode::IsNull(x)
        | ExprNode::IsNotNull(x)
        | ExprNode::Trim(x)
        | ExprNode::ByteLen(x)
        | ExprNode::CharCount(x)
        | ExprNode::StartsWith(x, _)
        | ExprNode::Contains(x, _) => visit_resolved(arena, groups, *x, usage, touches),
        ExprNode::And(items) | ExprNode::Or(items) => {
            for &c in items {
                visit_resolved(arena, groups, c, usage, touches);
            }
        }
        ExprNode::Cmp(_, l, r)
        | ExprNode::Arith(_, l, r)
        | ExprNode::EqNullable(l, r)
        | ExprNode::NeNullable(l, r)
        | ExprNode::Coalesce(l, r) => {
            visit_resolved(arena, groups, *l, usage, touches);
            visit_resolved(arena, groups, *r, usage, touches);
        }
        ExprNode::CaseWhen { arms, else_expr } => {
            for &(c, v) in arms {
                visit_resolved(arena, groups, c, usage, touches);
                visit_resolved(arena, groups, v, usage, touches);
            }
            visit_resolved(arena, groups, *else_expr, usage, touches);
        }
        ExprNode::ConstBool(_) | ExprNode::Param(_) => {}
    }
}

fn collect_join_expr_touches(expr: &JoinExpression, touches: &mut BTreeSet<(u16, ColumnUsage)>) {
    visit_resolved(&expr.arena, &[], expr.root, ColumnUsage::Filter, touches);
}

fn collect_join_tree_touches<B>(tree: &JoinTree<B>, touches: &mut BTreeSet<(u16, ColumnUsage)>) {
    match tree {
        JoinTree::Source(_) | JoinTree::Invalid(_) => {}
        JoinTree::Filter(inner, condition) => {
            collect_join_tree_touches(inner, touches);
            collect_join_expr_touches(condition, touches);
        }
        JoinTree::Inner { left, on, .. } => {
            collect_join_tree_touches(left, touches);
            collect_join_expr_touches(on, touches);
        }
    }
}

impl<Ctx, T> Guard<Ctx, T> {
    /// Inspects all explicit filter, sort, and projection references before row execution.
    /// A whole-row result implicitly projects every leaf.
    pub fn check<E: Queryable>(&self, plan: &LogicalPlan<E>, context: &Ctx) -> Result<(), Denied>
    where
        T: GuardScope<E>,
    {
        self.check_demand(plan, GuardDemand::Rows, context)
    }

    /// Demand-aware column access check. Under [`GuardDemand::ScalarAggregate`] (`count`, `exists`,
    /// `at_least`, `is_unique`), no column values leave the query, so unreferenced classified
    /// columns are not charged [`ColumnUsage::Project`].
    pub fn check_demand<E: Queryable>(
        &self,
        plan: &LogicalPlan<E>,
        demand: GuardDemand,
        context: &Ctx,
    ) -> Result<(), Denied>
    where
        T: GuardScope<E>,
    {
        self.check_demand_with_ops_and_extra(plan, demand, &[], &[], context)
    }

    /// Checks a whole-query aggregate request (`sum`, `min`, `max`, `avg`, `summarize`), charging
    /// [`ColumnUsage::Project`] for each referenced measure column while keeping unreferenced
    /// columns unprojected.
    pub fn check_aggregate<E: Queryable>(
        &self,
        plan: &LogicalPlan<E>,
        ops: &[AggregateOp],
        context: &Ctx,
    ) -> Result<(), Denied>
    where
        T: GuardScope<E>,
    {
        self.check_demand_with_ops_and_extra(
            plan,
            GuardDemand::ScalarAggregate,
            ops,
            &[],
            context,
        )
    }

    fn check_demand_with_ops_and_extra<E: Queryable>(
        &self,
        plan: &LogicalPlan<E>,
        demand: GuardDemand,
        ops: &[AggregateOp],
        extra_touches: &[(u16, ColumnUsage)],
        context: &Ctx,
    ) -> Result<(), Denied>
    where
        T: GuardScope<E>,
    {
        let mut touches: BTreeSet<(u16, ColumnUsage)> = extra_touches.iter().copied().collect();
        let arena = plan.arena();
        let group_specs: Vec<&GroupSpec> = plan
            .stages()
            .iter()
            .filter_map(|s| match s {
                LogicalStage::Group(spec) => Some(spec),
                _ => None,
            })
            .collect();
        for stage in plan.stages() {
            match stage {
                LogicalStage::Filter(expr) => {
                    visit_resolved(
                        arena,
                        &group_specs,
                        *expr,
                        ColumnUsage::Filter,
                        &mut touches,
                    );
                }
                LogicalStage::Sort(keys) => {
                    for key in keys {
                        visit_resolved(
                            arena,
                            &group_specs,
                            key.expr,
                            ColumnUsage::Sort,
                            &mut touches,
                        );
                    }
                }
                LogicalStage::Group(spec) => {
                    for &key in &spec.keys {
                        visit_resolved(arena, &group_specs, key, ColumnUsage::Sort, &mut touches);
                    }
                }
                LogicalStage::Skip(_) | LogicalStage::Take(_) => {}
            }
        }
        if demand == GuardDemand::Rows {
            if plan.projections().is_empty() {
                for id in 0..E::LEAVES {
                    touches.insert((id as u16, ColumnUsage::Project));
                }
            } else {
                for &expr in plan.projections() {
                    visit_resolved(
                        arena,
                        &group_specs,
                        expr,
                        ColumnUsage::Project,
                        &mut touches,
                    );
                }
            }
        }
        for op in ops {
            if let Some(expr) = op.expr() {
                visit_resolved(
                    arena,
                    &group_specs,
                    expr,
                    ColumnUsage::Project,
                    &mut touches,
                );
            }
        }
        let schema = plan.schema();
        for &(id, usage) in &touches {
            self.policy.allowed_field(id, schema, usage, context)?;
        }
        for (id, usage) in touches {
            self.policy.access_field(id, schema, usage, context);
        }
        Ok(())
    }

    pub fn presenter<'a>(&'a self, context: &'a Ctx) -> impl ScalarPresenter + 'a {
        Presentation(self, context)
    }

    /// Applies the display or egress view granted to the context.
    pub fn present(&self, column: &ColumnDef, value: &Scalar, context: &Ctx) -> String {
        let (contributors, resolved) = self.policy.resolve_by_path(&column.path);
        let col = resolved.unwrap_or(column);
        if GuardPolicy::allowed_column(contributors, col, ColumnUsage::Explain, context).is_err() {
            return "[REDACTED]".into();
        }
        GuardPolicy::access_column(contributors, col, ColumnUsage::Explain, context);
        contributors
            .iter()
            .find_map(|contributor| contributor.veil_scalar(col, value, context))
            .unwrap_or_else(|| value.display_human())
    }
}

struct Presentation<'a, Ctx, T>(&'a Guard<Ctx, T>, &'a Ctx);

impl<Ctx, T> ScalarPresenter for Presentation<'_, Ctx, T> {
    fn scalar(&self, column: Option<&ColumnDef>, value: &Scalar) -> String {
        column.map_or_else(
            || "[REDACTED]".into(),
            |column| self.0.present(column, value, self.1),
        )
    }
}

/// Redacts values of classified columns, even for contexts allowed to inspect them.
pub struct Redact;
impl<Ctx> GuardContributor<Ctx> for Redact {
    fn veil_scalar(&self, column: &ColumnDef, _value: &Scalar, _context: &Ctx) -> Option<String> {
        column.note("guard", "class").map(|_| "[REDACTED]".into())
    }
}

/// Applies the `last4`, `email`, or `zero` mask declared in the column's guard note.
pub struct Mask;
impl<Ctx> GuardContributor<Ctx> for Mask {
    fn veil_scalar(&self, column: &ColumnDef, value: &Scalar, _context: &Ctx) -> Option<String> {
        let mode = column.note("guard", "veil")?;
        if mode == "zero" {
            return match value {
                Scalar::Decimal(_) => Some(linqr::Decimal::ZERO.to_string()),
                Scalar::I64(_) | Scalar::U64(_) => Some("0".into()),
                Scalar::F64(_) => Some("0.0".into()),
                _ => Some("[REDACTED]".into()),
            };
        }
        let Scalar::Str(value) = value else {
            return Some("[REDACTED]".into());
        };
        match mode {
            "last4" if value.chars().count() > 4 => {
                let start = value.char_indices().rev().nth(3).map_or(0, |(i, _)| i);
                Some(format!("***-{}", &value[start..]))
            }
            "email" => value
                .split_once('@')
                .filter(|(local, domain)| !local.is_empty() && !domain.is_empty())
                .map(|(_, domain)| format!("***@{domain}"))
                .or_else(|| Some("[REDACTED]".into())),
            _ => Some("[REDACTED]".into()),
        }
    }
}

// ============================================================================
// Flow-integrated `Guarded<'g, S, Ctx, T>` source contributor
// ============================================================================

/// Wraps any [`LinqSource`] so every query checks [`Guard::check_demand`] and fires `on_access`
/// audit hooks before execution, optionally prepending a sealed row scope ahead of stage 0.
pub struct Guarded<'g, S: LinqSource, Ctx, T = AnyEntity> {
    source: S,
    guard: &'g Guard<Ctx, T>,
    context: &'g Ctx,
    mandatory_scope: Option<Filter<S::Entity>>,
    extra_touches: Vec<(u16, ColumnUsage)>,
}

impl<'g, S: LinqSource + Clone, Ctx, T> Clone for Guarded<'g, S, Ctx, T> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            guard: self.guard,
            context: self.context,
            mandatory_scope: self.mandatory_scope.clone(),
            extra_touches: self.extra_touches.clone(),
        }
    }
}

impl<'g, S: LinqSource, Ctx, T> Guarded<'g, S, Ctx, T> {
    /// Attaches a sealed mandatory row scope ahead of stage 0 without charging caller column checks
    /// against the security scope itself.
    pub fn with_row_scope(mut self, scope: Filter<S::Entity>) -> Self {
        self.mandatory_scope = Some(match self.mandatory_scope.take() {
            Some(prev) => prev.then(&scope),
            None => scope,
        });
        self
    }

    fn effective_plan(&self, user_plan: &LogicalPlan<S::Entity>) -> LogicalPlan<S::Entity> {
        match &self.mandatory_scope {
            Some(scope) => prepend_scope_logical(scope, user_plan),
            None => user_plan.clone(),
        }
    }

    fn effective_typed_plan<Out, M>(
        &self,
        user_plan: &linqr::Plan<S::Entity, Out, M>,
    ) -> linqr::Plan<S::Entity, Out, M> {
        match &self.mandatory_scope {
            Some(scope) => prepend_scope_plan(scope, user_plan),
            None => user_plan.clone(),
        }
    }
}

/// Extension attaching a [`Guard`] and caller context to any [`LinqSource`] or projected joined
/// [`Query`].
pub trait GuardSourceExt<G, Ctx>: Sized {
    type Output<'g>
    where
        Self: 'g,
        G: 'g,
        Ctx: 'g;

    fn guarded<'g>(self, guard: &'g G, context: &'g Ctx) -> Self::Output<'g>
    where
        Self: 'g;
}

impl<S: LinqSource, Ctx> GuardSourceExt<Guard<Ctx, AnyEntity>, Ctx> for S {
    type Output<'g>
        = Guarded<'g, Self, Ctx, AnyEntity>
    where
        Self: 'g,
        Ctx: 'g;

    fn guarded<'g>(
        self,
        guard: &'g Guard<Ctx, AnyEntity>,
        context: &'g Ctx,
    ) -> Self::Output<'g>
    where
        Self: 'g,
    {
        Guarded {
            source: self,
            guard,
            context,
            mandatory_scope: None,
            extra_touches: Vec::new(),
        }
    }
}

impl<S: LinqSource, Ctx> GuardSourceExt<Guard<Ctx, Entity<S::Entity>>, Ctx> for S {
    type Output<'g>
        = Guarded<'g, Self, Ctx, Entity<S::Entity>>
    where
        Self: 'g,
        Ctx: 'g;

    fn guarded<'g>(
        self,
        guard: &'g Guard<Ctx, Entity<S::Entity>>,
        context: &'g Ctx,
    ) -> Self::Output<'g>
    where
        Self: 'g,
    {
        Guarded {
            source: self,
            guard,
            context,
            mandatory_scope: None,
            extra_touches: Vec::new(),
        }
    }
}

impl<B, L: Queryable, R: Queryable, Ctx> GuardSourceExt<Guard<Ctx, Pair<L, R>>, Ctx>
    for linqr::join::JoinedSource<B, Pair<L, R>>
{
    type Output<'g>
        = Guarded<'g, Self, Ctx, Pair<L, R>>
    where
        Self: 'g,
        Ctx: 'g;

    fn guarded<'g>(
        self,
        guard: &'g Guard<Ctx, Pair<L, R>>,
        context: &'g Ctx,
    ) -> Self::Output<'g>
    where
        Self: 'g,
    {
        let mut touches = BTreeSet::new();
        collect_join_tree_touches(self.tree(), &mut touches);
        Guarded {
            source: self,
            guard,
            context,
            mandatory_scope: None,
            extra_touches: touches.into_iter().collect(),
        }
    }
}

impl<S: JoinedTreeSource<Entity = Pair<L, R>>, L: Queryable, R: Queryable, Out, M, Ctx>
    GuardSourceExt<Guard<Ctx, Pair<L, R>>, Ctx> for Query<S, Out, (), M>
{
    type Output<'g>
        = Query<Guarded<'g, S, Ctx, Pair<L, R>>, Out, (), M>
    where
        Self: 'g,
        Ctx: 'g;

    fn guarded<'g>(
        self,
        guard: &'g Guard<Ctx, Pair<L, R>>,
        context: &'g Ctx,
    ) -> Self::Output<'g>
    where
        Self: 'g,
    {
        let (source, plan) = self.into_parts();
        let mut touches = BTreeSet::new();
        if let Some(tree) = source.join_tree() {
            collect_join_tree_touches(tree, &mut touches);
        }
        let guarded = Guarded {
            source,
            guard,
            context,
            mandatory_scope: None,
            extra_touches: touches.into_iter().collect(),
        };
        guarded.apply(&plan)
    }
}

impl<S: LinqSource, Ctx, T> LinqSource for Guarded<'_, S, Ctx, T> {
    type Entity = S::Entity;
}

impl<S: Executor, Ctx, T: GuardScope<S::Entity>> Executor for Guarded<'_, S, Ctx, T> {
    type Error = GuardedError<S::Error>;

    fn fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<S::Entity>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error> {
        self.guard.check_demand_with_ops_and_extra(
            plan,
            GuardDemand::Rows,
            &[],
            &self.extra_touches,
            self.context,
        )?;
        let effective = self.effective_plan(plan);
        self.source
            .fetch(&effective, fetch)
            .map_err(GuardedError::Source)
    }

    fn count(&self, plan: &LogicalPlan<S::Entity>) -> Result<usize, Self::Error> {
        self.guard.check_demand_with_ops_and_extra(
            plan,
            GuardDemand::ScalarAggregate,
            &[],
            &self.extra_touches,
            self.context,
        )?;
        let effective = self.effective_plan(plan);
        self.source.count(&effective).map_err(GuardedError::Source)
    }

    fn exists(&self, plan: &LogicalPlan<S::Entity>) -> Result<bool, Self::Error> {
        self.guard.check_demand_with_ops_and_extra(
            plan,
            GuardDemand::ScalarAggregate,
            &[],
            &self.extra_touches,
            self.context,
        )?;
        let effective = self.effective_plan(plan);
        self.source.exists(&effective).map_err(GuardedError::Source)
    }
}

/// Polls an inner source future or immediately resolves an upfront [`Denied`] guard check.
pub enum GuardedFuture<F, T> {
    Denied(Option<Denied>),
    Running(F, PhantomData<fn() -> T>),
}

impl<F, T, E> Future for GuardedFuture<F, T>
where
    F: Future<Output = Result<T, E>>,
{
    type Output = Result<T, GuardedError<E>>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        match this {
            GuardedFuture::Denied(slot) => std::task::Poll::Ready(Err(GuardedError::Denied(
                slot.take().expect("GuardedFuture polled after completion"),
            ))),
            GuardedFuture::Running(fut, _) => unsafe { std::pin::Pin::new_unchecked(fut) }
                .poll(cx)
                .map(|res| res.map_err(GuardedError::Source)),
        }
    }
}

/// Result returned by [`AggregateSource`] on [`Guarded`].
///
/// For asynchronous sources (`R: Future<Output = Result<Out, E>>`), this implements
/// [`Future<Output = Result<Out, GuardedError<E>>>`] directly so `.sum(..).await?` /
/// `.summarize(..).await?` works in-flow. For synchronous sources (`R = Result<Out, E>`), call
/// [`GuardedAggregate::into_result`] (or `Result::from(..)`) to obtain
/// `Result<Out, GuardedError<E>>`.
pub enum GuardedAggregate<R, Out> {
    Denied(Option<Denied>),
    Inner(R, PhantomData<fn() -> Out>),
}

impl<Out, E> GuardedAggregate<Result<Out, E>, Out> {
    /// Extracts the synchronous `Result<Out, GuardedError<E>>`.
    pub fn into_result(self) -> Result<Out, GuardedError<E>> {
        match self {
            Self::Denied(slot) => Err(GuardedError::Denied(
                slot.expect("GuardedAggregate already consumed"),
            )),
            Self::Inner(res, _) => res.map_err(GuardedError::Source),
        }
    }

    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Inner(Ok(_), _))
    }

    pub fn is_err(&self) -> bool {
        !self.is_ok()
    }

    pub fn unwrap(self) -> Out
    where
        E: std::fmt::Debug,
    {
        self.into_result().unwrap()
    }

    pub fn unwrap_err(self) -> GuardedError<E>
    where
        Out: std::fmt::Debug,
    {
        self.into_result().unwrap_err()
    }
}

impl<Out, E> From<GuardedAggregate<Result<Out, E>, Out>> for Result<Out, GuardedError<E>> {
    fn from(agg: GuardedAggregate<Result<Out, E>, Out>) -> Self {
        agg.into_result()
    }
}

impl<F, Out, E> Future for GuardedAggregate<F, Out>
where
    F: Future<Output = Result<Out, E>>,
{
    type Output = Result<Out, GuardedError<E>>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        match this {
            GuardedAggregate::Denied(slot) => std::task::Poll::Ready(Err(GuardedError::Denied(
                slot.take()
                    .expect("GuardedAggregate polled after completion"),
            ))),
            GuardedAggregate::Inner(fut, _) => unsafe { std::pin::Pin::new_unchecked(fut) }
                .poll(cx)
                .map(|res| res.map_err(GuardedError::Source)),
        }
    }
}

impl<'g, S: AggregateSource, Ctx, T: GuardScope<S::Entity>> AggregateSource
    for Guarded<'g, S, Ctx, T>
{
    type AggregateResult<Out: FromRow> = GuardedAggregate<S::AggregateResult<Out>, Out>;

    fn run_aggregate<Out: FromRow>(
        self,
        plan: LogicalPlan<S::Entity>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateResult<Out> {
        if let Err(denied) = self.guard.check_demand_with_ops_and_extra(
            &plan,
            GuardDemand::ScalarAggregate,
            &ops,
            &self.extra_touches,
            self.context,
        ) {
            return GuardedAggregate::Denied(Some(denied));
        }
        let (effective, effective_ops) = match &self.mandatory_scope {
            Some(scope) => prepend_scope_logical_ops(scope, &plan, &ops),
            None => (plan, ops),
        };
        GuardedAggregate::Inner(
            self.source.run_aggregate(effective, effective_ops),
            PhantomData,
        )
    }
}

impl<'g, S: AsyncExecutor, Ctx: Sync, T: GuardScope<S::Entity>> AsyncExecutor
    for Guarded<'g, S, Ctx, T>
{
    type Error = GuardedError<S::Error>;
    type FetchFuture<Out: FromRow> = GuardedFuture<S::FetchFuture<Out>, Vec<Out>>;

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<S::Entity>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        if let Err(denied) = self.guard.check_demand_with_ops_and_extra(
            &plan,
            GuardDemand::Rows,
            &[],
            &self.extra_touches,
            self.context,
        ) {
            return GuardedFuture::Denied(Some(denied));
        }
        let effective = self.effective_plan(&plan);
        GuardedFuture::Running(
            self.source.fetch_async::<Out>(effective, fetch),
            PhantomData,
        )
    }
}

impl<'g, S, E, Ctx: Sync, T: GuardScope<S::Entity>> Terminals for Guarded<'g, S, Ctx, T>
where
    S: Terminals,
    S::Count: Future<Output = Result<usize, E>>,
    S::Exists: Future<Output = Result<bool, E>>,
{
    type Count = GuardedFuture<S::Count, usize>;
    type Exists = GuardedFuture<S::Exists, bool>;

    fn run_count(self, plan: LogicalPlan<S::Entity>) -> Self::Count {
        if let Err(denied) = self.guard.check_demand_with_ops_and_extra(
            &plan,
            GuardDemand::ScalarAggregate,
            &[],
            &self.extra_touches,
            self.context,
        ) {
            return GuardedFuture::Denied(Some(denied));
        }
        let effective = self.effective_plan(&plan);
        GuardedFuture::Running(self.source.run_count(effective), PhantomData)
    }

    fn run_exists(self, plan: LogicalPlan<S::Entity>) -> Self::Exists {
        if let Err(denied) = self.guard.check_demand_with_ops_and_extra(
            &plan,
            GuardDemand::ScalarAggregate,
            &[],
            &self.extra_touches,
            self.context,
        ) {
            return GuardedFuture::Denied(Some(denied));
        }
        let effective = self.effective_plan(&plan);
        GuardedFuture::Running(self.source.run_exists(effective), PhantomData)
    }
}

impl<'g, S, E, Ctx: Sync, T: GuardScope<S::Entity>> CardinalitySource for Guarded<'g, S, Ctx, T>
where
    S: CardinalitySource,
    S::Decision: Future<Output = Result<bool, E>>,
{
    type Decision = GuardedFuture<S::Decision, bool>;

    fn run_cardinality(
        self,
        plan: LogicalPlan<S::Entity>,
        question: Cardinality,
    ) -> Self::Decision {
        if let Err(denied) = self.guard.check_demand_with_ops_and_extra(
            &plan,
            GuardDemand::ScalarAggregate,
            &[],
            &self.extra_touches,
            self.context,
        ) {
            return GuardedFuture::Denied(Some(denied));
        }
        let effective = self.effective_plan(&plan);
        GuardedFuture::Running(
            self.source.run_cardinality(effective, question),
            PhantomData,
        )
    }
}

/// Fallible synchronous execution methods for in-memory [`MemSource`] collections wrapped in [`Guarded`].
pub trait GuardedCollectionQuery<Out, E> {
    fn try_collect_vec(self) -> Result<Vec<Out>, GuardedError<E>>;
    fn try_count(self) -> Result<usize, GuardedError<E>>;
    fn try_exists(self) -> Result<bool, GuardedError<E>>;
}

macro_rules! impl_guarded_whole_row {
    ($($mode:ty),+) => {$(
        impl<'g, S: MemSource, Ctx, T: GuardScope<S::Entity>> GuardedCollectionQuery<S::Item, EvalError>
            for Query<Guarded<'g, S, Ctx, T>, S::Entity, (), $mode>
        where
            S::Item: Send,
        {
            fn try_collect_vec(self) -> Result<Vec<S::Item>, GuardedError<EvalError>> {
                let (guarded, plan) = self.into_parts();
                guarded.guard.check_demand_with_ops_and_extra(
                    &plan,
                    GuardDemand::Rows,
                    &[],
                    &guarded.extra_touches,
                    guarded.context,
                )?;
                let effective = guarded.effective_typed_plan(&plan);
                guarded
                    .source
                    .apply::<(), _, _>(&effective)
                    .watch()
                    .try_to_vec()
                    .map_err(GuardedError::Source)
            }

            fn try_count(self) -> Result<usize, GuardedError<EvalError>> {
                let (guarded, plan) = self.into_parts();
                guarded.guard.check_demand_with_ops_and_extra(
                    &plan,
                    GuardDemand::ScalarAggregate,
                    &[],
                    &guarded.extra_touches,
                    guarded.context,
                )?;
                let effective = guarded.effective_typed_plan(&plan);
                let progress = guarded
                    .source
                    .apply::<(), _, _>(&effective)
                    .watch()
                    .run()
                    .map_err(GuardedError::Source)?;
                Ok(progress.yielded as usize)
            }

            fn try_exists(self) -> Result<bool, GuardedError<EvalError>> {
                let (guarded, plan) = self.into_parts();
                guarded.guard.check_demand_with_ops_and_extra(
                    &plan,
                    GuardDemand::ScalarAggregate,
                    &[],
                    &guarded.extra_touches,
                    guarded.context,
                )?;
                let effective = guarded.effective_typed_plan(&plan).take(1);
                let progress = guarded
                    .source
                    .apply::<(), _, _>(&effective)
                    .watch()
                    .run()
                    .map_err(GuardedError::Source)?;
                Ok(progress.yielded > 0)
            }
        }
    )+};
}

impl_guarded_whole_row!(linqr::WholeRow, linqr::Predicate);

impl<'g, S: MemSource, Out: FromRow + Send, Ctx, T: GuardScope<S::Entity>>
    GuardedCollectionQuery<Out, EvalError> for Query<Guarded<'g, S, Ctx, T>, Out, (), Projected>
{
    fn try_collect_vec(self) -> Result<Vec<Out>, GuardedError<EvalError>> {
        let (guarded, plan) = self.into_parts();
        guarded.guard.check_demand_with_ops_and_extra(
            &plan,
            GuardDemand::Rows,
            &[],
            &guarded.extra_touches,
            guarded.context,
        )?;
        let effective = guarded.effective_typed_plan(&plan);
        guarded
            .source
            .apply::<(), _, _>(&effective)
            .watch()
            .try_to_vec()
            .map_err(GuardedError::Source)
    }

    fn try_count(self) -> Result<usize, GuardedError<EvalError>> {
        let (guarded, plan) = self.into_parts();
        guarded.guard.check_demand_with_ops_and_extra(
            &plan,
            GuardDemand::ScalarAggregate,
            &[],
            &guarded.extra_touches,
            guarded.context,
        )?;
        let effective = guarded.effective_typed_plan(&plan);
        let progress = guarded
            .source
            .apply::<(), _, _>(&effective)
            .watch()
            .run()
            .map_err(GuardedError::Source)?;
        Ok(progress.yielded as usize)
    }

    fn try_exists(self) -> Result<bool, GuardedError<EvalError>> {
        let (guarded, plan) = self.into_parts();
        guarded.guard.check_demand_with_ops_and_extra(
            &plan,
            GuardDemand::ScalarAggregate,
            &[],
            &guarded.extra_touches,
            guarded.context,
        )?;
        let effective = guarded.effective_typed_plan(&plan).take(1);
        let progress = guarded
            .source
            .apply::<(), _, _>(&effective)
            .watch()
            .run()
            .map_err(GuardedError::Source)?;
        Ok(progress.yielded > 0)
    }
}

#[cfg(test)]
mod tests {
    extern crate self as linqr_guard;

    use super::*;
    use linqr::prelude::*;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

    fn noop_waker() -> Waker {
        fn clone(_: *const ()) -> RawWaker {
            RawWaker::new(std::ptr::null(), &VTABLE)
        }
        fn noop(_: *const ()) {}
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
        unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
    }

    fn block_on_ready<F: Future>(fut: F) -> F::Output {
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut pinned = Box::pin(fut);
        match pinned.as_mut().poll(&mut cx) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("test future did not resolve immediately"),
        }
    }

    #[guard]
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct Order {
        id: u64,
        region: String,
        #[guard(class = "pii.note", veil = "last4")]
        customer_note: String,
        #[guard(class = "finance.budget", veil = "zero")]
        budget: Decimal,
    }

    #[guard]
    #[derive(Queryable, Clone, Debug, PartialEq)]
    struct LineItem {
        order_id: u64,
        sku: String,
        price: Decimal,
        #[guard(class = "finance.cost", veil = "zero")]
        unit_cost: Decimal,
    }

    #[derive(Default)]
    struct Ctx {
        allow_pii: bool,
        allow_budget: bool,
        allow_cost: bool,
        order_audits: AtomicUsize,
        line_audits: AtomicUsize,
    }

    struct OrderPolicy;
    impl GuardContributor<Ctx> for OrderPolicy {
        fn check_column(
            &self,
            column: &ColumnDef,
            _usage: ColumnUsage,
            ctx: &Ctx,
        ) -> AccessDecision {
            match column.note("guard", "class") {
                Some("pii.note") => {
                    if ctx.allow_pii {
                        AccessDecision::Permit
                    } else {
                        AccessDecision::Deny("pii clearance required".into())
                    }
                }
                Some("finance.budget") => {
                    if ctx.allow_budget {
                        AccessDecision::Permit
                    } else {
                        AccessDecision::Deny("budget clearance required".into())
                    }
                }
                _ => AccessDecision::Abstain,
            }
        }

        fn on_access(&self, column: &ColumnDef, _usage: ColumnUsage, ctx: &Ctx) {
            if column.note("guard", "class").is_some() {
                ctx.order_audits.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    struct LinePolicy;
    impl GuardContributor<Ctx> for LinePolicy {
        fn check_column(
            &self,
            column: &ColumnDef,
            _usage: ColumnUsage,
            ctx: &Ctx,
        ) -> AccessDecision {
            match column.note("guard", "class") {
                Some("finance.cost") => {
                    if ctx.allow_cost {
                        AccessDecision::Permit
                    } else {
                        AccessDecision::Deny("cost clearance required".into())
                    }
                }
                _ => AccessDecision::Abstain,
            }
        }

        fn on_access(&self, column: &ColumnDef, _usage: ColumnUsage, ctx: &Ctx) {
            if column.note("guard", "class").is_some() {
                ctx.line_audits.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    struct AsyncMockSource<T: Queryable> {
        rows: Vec<T>,
        invocations: Arc<AtomicUsize>,
    }

    impl<T: Queryable> LinqSource for AsyncMockSource<T> {
        type Entity = T;
    }

    struct ReadyAggregate<Out>(Option<Result<Out, EvalError>>);

    impl<Out> Unpin for ReadyAggregate<Out> {}

    impl<Out> Future for ReadyAggregate<Out> {
        type Output = Result<Out, EvalError>;
        fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            Poll::Ready(self.0.take().expect("polled after completion"))
        }
    }

    impl<T: Queryable> AggregateSource for AsyncMockSource<T> {
        type AggregateResult<Out: FromRow> = ReadyAggregate<Out>;

        fn run_aggregate<Out: FromRow>(
            self,
            plan: LogicalPlan<Self::Entity>,
            ops: Vec<AggregateOp>,
        ) -> Self::AggregateResult<Out> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            ReadyAggregate(Some(self.rows.run_aggregate(plan, ops)))
        }
    }

    fn sample_orders() -> Vec<Order> {
        vec![
            Order {
                id: 1,
                region: "NA".into(),
                customer_note: "VIP-9876".into(),
                budget: Decimal::new(15050, 2),
            },
            Order {
                id: 2,
                region: "EU".into(),
                customer_note: "STD-1234".into(),
                budget: Decimal::new(24950, 2),
            },
        ]
    }

    fn sample_lines() -> Vec<LineItem> {
        vec![
            LineItem {
                order_id: 1,
                sku: "WIDGET-PRO".into(),
                price: Decimal::new(5000, 2),
                unit_cost: Decimal::new(2000, 2),
            },
            LineItem {
                order_id: 1,
                sku: "CABLE-USB".into(),
                price: Decimal::new(1250, 2),
                unit_cost: Decimal::new(350, 2),
            },
            LineItem {
                order_id: 2,
                sku: "WIDGET-LITE".into(),
                price: Decimal::new(3000, 2),
                unit_cost: Decimal::new(1100, 2),
            },
        ]
    }

    #[test]
    fn contains_predicate_charges_filter_usage_and_blocks_classified_columns() {
        let guard = Guard::new().with(OrderPolicy);
        let denied_ctx = Ctx::default();
        let allowed_ctx = Ctx {
            allow_pii: true,
            ..Ctx::default()
        };

        let plan_inline = Order::plan()
            .query(|o| o.customer_note.contains("VIP"))
            .select(|o| o.id);
        let plan_q = Order::plan()
            .query(q!(|o| o.customer_note.contains("VIP")))
            .select(q!(|o| o.id));

        for plan in [&plan_inline, &plan_q] {
            let err = guard.check(plan, &denied_ctx).unwrap_err();
            assert_eq!(err.field, "customer_note");
            assert_eq!(err.usage, ColumnUsage::Filter);
            assert_eq!(denied_ctx.order_audits.load(Ordering::SeqCst), 0);

            guard.check(plan, &allowed_ctx).unwrap();
        }
        assert_eq!(allowed_ctx.order_audits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn in_flow_guarded_aggregate_source_works_for_sync_and_async_and_short_circuits() {
        let orders = sample_orders();
        let guard = Guard::new().with(OrderPolicy);
        let low = Ctx::default();
        let finance = Ctx {
            allow_budget: true,
            ..Ctx::default()
        };

        // Sync MemSource: public aggregate succeeds even though classified fields exist:
        let id_sum = orders
            .clone()
            .guarded(&guard, &low)
            .sum(|o| o.id)
            .into_result()
            .unwrap();
        assert_eq!(id_sum, 3);

        // Sync MemSource: classified `budget` aggregate is denied upfront:
        let denied = orders
            .clone()
            .guarded(&guard, &low)
            .sum(|o| o.budget)
            .into_result()
            .unwrap_err();
        assert!(matches!(
            denied,
            GuardedError::Denied(ref d) if d.field == "budget" && d.usage == ColumnUsage::Project
        ));

        // Sync MemSource: permitted with finance clearance + sealed row scope:
        let summary = orders
            .clone()
            .guarded(&guard, &finance)
            .with_row_scope(Order::filter(|o| o.region == "NA"))
            .summarize(|g| (
                g.count(),
                g.sum(|o| o.budget),
                g.min(|o| o.budget),
                g.max(|o| o.budget),
                g.avg(|o| o.budget),
            ))
            .into_result()
            .unwrap();
        assert_eq!(
            summary,
            (
                1,
                Decimal::new(15050, 2),
                Some(Decimal::new(15050, 2)),
                Some(Decimal::new(15050, 2)),
                Some(150.5),
            )
        );
        assert_eq!(finance.order_audits.load(Ordering::SeqCst), 1);

        // Async source: denied filter OR denied aggregate op short-circuits with ZERO invocations!
        let calls = Arc::new(AtomicUsize::new(0));
        let mock_denied_op = AsyncMockSource {
            rows: orders.clone(),
            invocations: Arc::clone(&calls),
        };
        let err = block_on_ready(
            mock_denied_op
                .guarded(&guard, &low)
                .summarize(|g| (g.count(), g.sum(|o| o.budget))),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            GuardedError::Denied(ref d) if d.field == "budget" && d.usage == ColumnUsage::Project
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let mock_denied_filter = AsyncMockSource {
            rows: orders.clone(),
            invocations: Arc::clone(&calls),
        };
        let err = block_on_ready(
            mock_denied_filter
                .guarded(&guard, &low)
                .query(|o| o.customer_note.contains("VIP"))
                .sum(|o| o.id),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            GuardedError::Denied(ref d) if d.field == "customer_note" && d.usage == ColumnUsage::Filter
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Async source: permitted aggregate executes and resolves via Future!
        let mock_ok = AsyncMockSource {
            rows: orders,
            invocations: Arc::clone(&calls),
        };
        let total = block_on_ready(mock_ok.guarded(&guard, &finance).sum(|o| o.budget)).unwrap();
        assert_eq!(total, Decimal::new(400, 0));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn multi_relation_guard_join_enforces_policies_across_both_relations() {
        let orders = sample_orders();
        let lines = sample_lines();

        let order_guard = Guard::for_entity::<Order>().with(OrderPolicy);
        let line_guard = Guard::for_entity::<LineItem>().with(LinePolicy);
        let joined_guard = order_guard.join(&line_guard);

        // 1. Public columns across both relations succeed with zero clearances:
        let low = Ctx::default();
        let public_rows = (&orders)
            .join((&lines).on(|o, l| o.id == l.order_id))
            .select(|o, l| (o.id, l.sku, l.price))
            .guarded(&joined_guard, &low)
            .try_collect_vec()
            .unwrap();
        assert_eq!(public_rows.len(), 3);
        assert_eq!(low.order_audits.load(Ordering::SeqCst), 0);
        assert_eq!(low.line_audits.load(Ordering::SeqCst), 0);

        // 2. Projecting classified right-side `unit_cost` is denied by `line_guard`:
        let err_right = (&orders)
            .join((&lines).on(|o, l| o.id == l.order_id))
            .select(|o, l| (o.id, l.unit_cost))
            .guarded(&joined_guard, &low)
            .try_collect_vec()
            .unwrap_err();
        assert!(matches!(
            err_right,
            GuardedError::Denied(ref d) if d.field == "unit_cost" && d.usage == ColumnUsage::Project
        ));

        // 3. Filtering classified left-side `customer_note` pre-select is denied by `order_guard`:
        let err_left_filter = (&orders)
            .join((&lines).on(|o, l| o.id == l.order_id))
            .query(|o, _| o.customer_note.contains("VIP"))
            .select(|o, l| (o.id, l.price))
            .guarded(&joined_guard, &low)
            .try_collect_vec()
            .unwrap_err();
        assert!(matches!(
            err_left_filter,
            GuardedError::Denied(ref d)
                if d.field == "customer_note" && d.usage == ColumnUsage::Filter
        ));

        // 4. Joined in-flow aggregate: denied without cost clearance, succeeds with cost clearance
        //    and routes audit hook specifically to `line_audits`!
        let err_agg = (&orders)
            .join((&lines).on(|o, l| o.id == l.order_id))
            .select(|o, l| (o.id, l.unit_cost))
            .guarded(&joined_guard, &low)
            .sum(|r| r.1)
            .into_result()
            .unwrap_err();
        assert!(matches!(
            err_agg,
            GuardedError::Denied(ref d) if d.field == "unit_cost" && d.usage == ColumnUsage::Project
        ));

        let cost_only = Ctx {
            allow_cost: true,
            ..Ctx::default()
        };
        let total_cost = (&orders)
            .join((&lines).on(|o, l| o.id == l.order_id))
            .select(|o, l| (o.id, l.unit_cost))
            .guarded(&joined_guard, &cost_only)
            .sum(|r| r.1)
            .into_result()
            .unwrap();
        assert_eq!(total_cost, Decimal::new(3450, 2));
        assert_eq!(cost_only.order_audits.load(Ordering::SeqCst), 0);
        assert_eq!(cost_only.line_audits.load(Ordering::SeqCst), 1);

        // 5. Partial clearance (budget allowed, cost denied) still rejects when both are touched:
        let budget_only = Ctx {
            allow_budget: true,
            ..Ctx::default()
        };
        let err_mixed = (&orders)
            .join((&lines).on(|o, l| o.id == l.order_id))
            .select(|o, l| (o.budget, l.unit_cost))
            .guarded(&joined_guard, &budget_only)
            .try_collect_vec()
            .unwrap_err();
        assert!(matches!(
            err_mixed,
            GuardedError::Denied(ref d) if d.field == "unit_cost"
        ));
        assert_eq!(budget_only.order_audits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn decimal_redaction_and_veiling_work_with_default_zero_redact_and_custom_veil() {
        struct BandVeil;
        impl GuardContributor<Ctx> for BandVeil {
            fn veil_scalar(
                &self,
                column: &ColumnDef,
                value: &Scalar,
                _ctx: &Ctx,
            ) -> Option<String> {
                if column.note("guard", "class") == Some("finance.budget") {
                    if let Scalar::Decimal(d) = value {
                        return Some(if *d >= Decimal::new(200, 0) {
                            ">=200".into()
                        } else {
                            "<200".into()
                        });
                    }
                }
                None
            }
        }

        let budget_col = Order::schema()
            .columns
            .iter()
            .find(|c| c.path == ["budget"])
            .unwrap();
        let val = Scalar::Decimal(Decimal::new(15050, 2));

        let low = Ctx::default();
        let finance = Ctx {
            allow_budget: true,
            ..Ctx::default()
        };

        // Denied -> "[REDACTED]"
        let base = Guard::new().with(OrderPolicy);
        assert_eq!(base.present(budget_col, &val, &low), "[REDACTED]");
        // Permitted, no veil -> exact normalized decimal display
        assert_eq!(base.present(budget_col, &val, &finance), "150.5");
        // Permitted + Mask (`veil = "zero"`) -> Decimal::ZERO ("0")
        let masked = Guard::new().with(OrderPolicy).with(Mask);
        assert_eq!(masked.present(budget_col, &val, &finance), "0");
        // Permitted + Redact -> "[REDACTED]"
        let redacted = Guard::new().with(OrderPolicy).with(Redact);
        assert_eq!(redacted.present(budget_col, &val, &finance), "[REDACTED]");
        // Permitted + custom veil -> custom formatted band
        let banded = Guard::new().with(OrderPolicy).with(BandVeil);
        assert_eq!(banded.present(budget_col, &val, &finance), "<200");
    }
}
