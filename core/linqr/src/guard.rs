//! Check column use in a LinqR plan before it runs.
//!
//! [`Guard`] combines application policies for the columns a terminal needs.
//! [`Guarded`] applies those checks to a source. [`Permit`] unifies sealed row
//! scoping and column-level authorization under a single zero-trust capability.

use crate::cardinality::Cardinality;
use crate::collections::MemSource;
use crate::entity::{ColumnDef, FromRow, Schema};
#[cfg(feature = "policy")]
use crate::exec::AuditOp;
use crate::exec::{
    AllOp, CollectOp, GuardedFamily, OneOp, PermittedFamily, QuestionAsync, QuestionSync, SeekOp,
};
use crate::ir::{
    AggregateOp, ExprId, ExprNode, FieldId, Filter, GroupSlot, GroupSpec, LogicalPlan,
    LogicalStage, Plan, PlanArena, Projected, Scalar,
};
use crate::join::{JoinExpression, JoinTree, JoinedSource, JoinedTreeSource, Pair, QueryInput};
use crate::monitor::{ActiveRun, Observe, RunFacts, RunReport};
use crate::query::{AsyncExecutor, Executor, Fetch, LinqSource, Query};
use crate::question::{Exists, Measures, NotExists, RowCount};
use crate::rows::{AsyncCursor, RowSource, SyncRowSource};
use crate::seek::{SeekError, SeekPage};
use crate::Queryable;
use std::collections::BTreeSet;
use std::fmt::Display;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

pub use crate::ScalarPresenter;
pub use linqr_macros::guard;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ColumnUsage {
    Filter,
    Sort,
    Project,
    Explain,
}

/// Terminal demand shape inspected by [`Guard::check_demand`] and [`Permit::check_demand`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardDemand {
    /// Output rows or projected column values leave the query (`all`, `one`, `to_vec`, `paging`, `watch`).
    Rows,
    /// Only row cardinality or existence leaves the query (`count`, `exists`, `at_least`, `is_unique`).
    /// Only output expressions that can fail are treated as projected.
    ScalarAggregate,
}

enum ProjectionAccess<'a> {
    Rows,
    Cardinality,
    Measures(&'a [AggregateOp]),
    StagesOnly,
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

/// Error returned when running a query through a [`Guarded`] or [`Permitted`] source.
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
    use crate::join::Pair;
    use crate::Queryable;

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
    pub fn join<R>(&self, right: &Guard<Ctx, R>) -> Guard<Ctx, Pair<L::Target, R::Target>>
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
        ExprNode::Field(fid) => {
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
        node => node.visit_children(|child| visit_resolved(arena, groups, child, usage, touches)),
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
        JoinTree::Inner { left, on, .. } | JoinTree::Left { left, on, .. } => {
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
    /// `at_least`, `is_unique`), fallible output expressions still require [`ColumnUsage::Project`].
    pub fn check_demand<E: Queryable>(
        &self,
        plan: &LogicalPlan<E>,
        demand: GuardDemand,
        context: &Ctx,
    ) -> Result<(), Denied>
    where
        T: GuardScope<E>,
    {
        let projection = match demand {
            GuardDemand::Rows => ProjectionAccess::Rows,
            GuardDemand::ScalarAggregate => ProjectionAccess::Cardinality,
        };
        self.check_access(plan, projection, &[], context)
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
        self.check_access(plan, ProjectionAccess::Measures(ops), &[], context)
    }

    fn check_access<E: Queryable>(
        &self,
        plan: &LogicalPlan<E>,
        projection: ProjectionAccess<'_>,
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
                    visit_resolved(arena, &group_specs, *expr, ColumnUsage::Filter, &mut touches);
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
                    if !matches!(projection, ProjectionAccess::StagesOnly) {
                        for expr in spec.aggregates().filter_map(AggregateOp::expr) {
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
                LogicalStage::Skip(_) | LogicalStage::Take(_) => {}
            }
        }
        let project = |expr| {
            visit_resolved(arena, &group_specs, expr, ColumnUsage::Project, &mut touches);
        };
        match projection {
            ProjectionAccess::Rows if plan.projections().is_empty() => {
                for id in 0..E::LEAVES {
                    touches.insert((id as u16, ColumnUsage::Project));
                }
            }
            ProjectionAccess::Rows => plan.projections().iter().copied().for_each(project),
            ProjectionAccess::Cardinality => plan.projection_checks().for_each(project),
            ProjectionAccess::Measures(ops) => {
                ops.iter().filter_map(|op| op.expr()).for_each(project)
            }
            ProjectionAccess::StagesOnly => {}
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
                Scalar::Decimal(_) => Some(crate::Decimal::ZERO.to_string()),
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
// Unified zero-trust capability `Permit<T>` & `Permitted<S>`
// ============================================================================

trait ErasedEntityGuard<T: Queryable>: Send + Sync {
    fn check_access(
        &self,
        plan: &LogicalPlan<T>,
        projection: ProjectionAccess<'_>,
        extra_touches: &[(u16, ColumnUsage)],
    ) -> Result<(), Denied>;
    fn is_column_allowed(&self, column: &ColumnDef, usage: ColumnUsage) -> bool;
    fn present(&self, column: &ColumnDef, value: &Scalar) -> String;
}

struct StoredGuard<Ctx, Scope> {
    guard: Guard<Ctx, Scope>,
    context: Ctx,
}

impl<T, Ctx, Scope> ErasedEntityGuard<T> for StoredGuard<Ctx, Scope>
where
    T: Queryable,
    Ctx: Send + Sync + 'static,
    Scope: GuardScope<T> + Send + Sync + 'static,
{
    fn check_access(
        &self,
        plan: &LogicalPlan<T>,
        projection: ProjectionAccess<'_>,
        extra_touches: &[(u16, ColumnUsage)],
    ) -> Result<(), Denied> {
        self.guard
            .check_access(plan, projection, extra_touches, &self.context)
    }

    fn is_column_allowed(&self, column: &ColumnDef, usage: ColumnUsage) -> bool {
        let (contributors, resolved) = self.guard.policy.resolve_by_path(&column.path);
        let col = resolved.unwrap_or(column);
        GuardPolicy::allowed_column(contributors, col, usage, &self.context).is_ok()
    }

    fn present(&self, column: &ColumnDef, value: &Scalar) -> String {
        self.guard.present(column, value, &self.context)
    }
}

/// Unified zero-trust capability combining a sealed mandatory row scope and an optional erased
/// column [`Guard`] + context over entity `T`.
pub struct Permit<T: Queryable> {
    row_scope: Filter<T>,
    column_guard: Option<Arc<dyn ErasedEntityGuard<T>>>,
}

impl<T: Queryable> Clone for Permit<T> {
    fn clone(&self) -> Self {
        Self {
            row_scope: self.row_scope.clone(),
            column_guard: self.column_guard.clone(),
        }
    }
}

struct PermitPresentation<'a, T: Queryable>(&'a Permit<T>);

impl<T: Queryable> ScalarPresenter for PermitPresentation<'_, T> {
    fn scalar(&self, column: Option<&ColumnDef>, value: &Scalar) -> String {
        column.map_or_else(
            || "[REDACTED]".into(),
            |column| self.0.present(column, value),
        )
    }
}

impl<T: Queryable> Permit<T> {
    /// Creates an unrestricted capability with no row filter and no column restrictions.
    pub fn unrestricted() -> Self {
        Self {
            row_scope: Filter::empty(),
            column_guard: None,
        }
    }

    /// Creates a capability enforcing `filter` on rows with no column restrictions.
    pub fn from_filter(filter: Filter<T>) -> Self {
        Self {
            row_scope: filter,
            column_guard: None,
        }
    }

    /// Creates a capability enforcing both `filter` on rows and `guard` with `context` on columns.
    pub fn new<Ctx, Scope>(filter: Filter<T>, guard: Guard<Ctx, Scope>, context: Ctx) -> Self
    where
        Ctx: Send + Sync + 'static,
        Scope: GuardScope<T> + Send + Sync + 'static,
    {
        Self {
            row_scope: filter,
            column_guard: Some(Arc::new(StoredGuard { guard, context })),
        }
    }

    /// Creates a capability enforcing `guard` with `context` on columns and an empty row scope.
    pub fn from_guard<Ctx, Scope>(guard: Guard<Ctx, Scope>, context: Ctx) -> Self
    where
        Ctx: Send + Sync + 'static,
        Scope: GuardScope<T> + Send + Sync + 'static,
    {
        Self::new(Filter::empty(), guard, context)
    }

    /// Returns a narrowed capability conjoining `extra` onto the sealed row scope while preserving
    /// any column guard. Can only narrow, never widen.
    pub fn and_filter(&self, extra: &Filter<T>) -> Self {
        Self {
            row_scope: self.row_scope.clone().then(extra),
            column_guard: self.column_guard.clone(),
        }
    }

    /// Inspects all explicit filter, sort, and projection references before row execution.
    pub fn check(&self, plan: &LogicalPlan<T>) -> Result<(), Denied> {
        self.check_demand(plan, GuardDemand::Rows)
    }

    /// Demand-aware column access check under this capability's guard.
    pub fn check_demand(&self, plan: &LogicalPlan<T>, demand: GuardDemand) -> Result<(), Denied> {
        let projection = match demand {
            GuardDemand::Rows => ProjectionAccess::Rows,
            GuardDemand::ScalarAggregate => ProjectionAccess::Cardinality,
        };
        self.check_access(plan, projection, &[])
    }

    /// Checks a whole-query aggregate request under this capability's guard.
    pub fn check_aggregate(
        &self,
        plan: &LogicalPlan<T>,
        ops: &[AggregateOp],
    ) -> Result<(), Denied> {
        self.check_access(plan, ProjectionAccess::Measures(ops), &[])
    }

    fn check_access(
        &self,
        plan: &LogicalPlan<T>,
        projection: ProjectionAccess<'_>,
        extra_touches: &[(u16, ColumnUsage)],
    ) -> Result<(), Denied> {
        match &self.column_guard {
            Some(guard) => guard.check_access(plan, projection, extra_touches),
            None => Ok(()),
        }
    }

    /// Returns whether `column` is permitted for `usage` under this capability's guard,
    /// returning `true` when no column guard is attached.
    pub fn is_column_allowed(&self, column: &ColumnDef, usage: ColumnUsage) -> bool {
        match &self.column_guard {
            Some(guard) => guard.is_column_allowed(column, usage),
            None => true,
        }
    }

    /// Applies the display or egress view granted by this capability.
    pub fn present(&self, column: &ColumnDef, value: &Scalar) -> String {
        match &self.column_guard {
            Some(guard) => guard.present(column, value),
            None => value.display_human(),
        }
    }

    pub fn presenter(&self) -> impl ScalarPresenter + '_ {
        PermitPresentation(self)
    }

    /// Sealed row scope for adapters and storage lowering ahead of stage 0.
    #[doc(hidden)]
    pub fn __sealed_row_scope(&self) -> &Filter<T> {
        &self.row_scope
    }
}

/// Wraps any [`LinqSource`] with a unified [`Permit`], sealing both the row scope ahead of stage 0
/// and column-level authorization across query execution terminals.
pub struct Permitted<S: LinqSource> {
    source: S,
    permit: Permit<S::Entity>,
}

impl<S: LinqSource + Clone> Clone for Permitted<S> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            permit: self.permit.clone(),
        }
    }
}

impl<S: LinqSource> Permitted<S> {
    pub fn new(source: S, permit: Permit<S::Entity>) -> Self {
        Self { source, permit }
    }

    fn scoped_plan(&self, plan: &LogicalPlan<S::Entity>) -> LogicalPlan<S::Entity> {
        crate::scoped::prepend_scope_logical(self.permit.__sealed_row_scope(), plan)
    }
}

/// Extension attaching a [`Permit`] to any in-memory [`MemSource`].
pub trait PermitSourceExt: MemSource {
    fn permit(self, permit: &Permit<Self::Entity>) -> Permitted<Self> {
        Permitted::new(self, permit.clone())
    }
}

impl<S: MemSource> PermitSourceExt for S {}

impl<S: LinqSource> LinqSource for Permitted<S> {
    type Entity = S::Entity;
    type Family = PermittedFamily<S::Family>;
}

impl<S: Executor> Executor for Permitted<S> {
    type Error = GuardedError<S::Error>;

    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<S::Entity>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error> {
        self.permit.check_demand(plan, GuardDemand::Rows)?;
        let scoped = self.scoped_plan(plan);
        self.source
            .exec_fetch(&scoped, fetch)
            .map_err(GuardedError::Source)
    }

    fn exec_count(&self, plan: &LogicalPlan<S::Entity>) -> Result<usize, Self::Error> {
        self.permit
            .check_demand(plan, GuardDemand::ScalarAggregate)?;
        let scoped = self.scoped_plan(plan);
        self.source.exec_count(&scoped).map_err(GuardedError::Source)
    }

    fn exec_exists(&self, plan: &LogicalPlan<S::Entity>) -> Result<bool, Self::Error> {
        self.permit
            .check_demand(plan, GuardDemand::ScalarAggregate)?;
        let scoped = self.scoped_plan(plan);
        self.source.exec_exists(&scoped).map_err(GuardedError::Source)
    }

    fn exec_cardinality(
        &self,
        plan: &LogicalPlan<S::Entity>,
        question: Cardinality,
    ) -> Result<bool, Self::Error> {
        let projection = if question.bound() == 0 {
            ProjectionAccess::StagesOnly
        } else {
            ProjectionAccess::Cardinality
        };
        self.permit.check_access(plan, projection, &[])?;
        let scoped = self.scoped_plan(plan);
        self.source
            .exec_cardinality(&scoped, question)
            .map_err(GuardedError::Source)
    }

    fn exec_aggregate<Out: FromRow>(
        &self,
        plan: &LogicalPlan<S::Entity>,
        ops: &[AggregateOp],
    ) -> Result<Out, Self::Error> {
        self.permit.check_aggregate(plan, ops)?;
        let (scoped, mapped_ops) = crate::scoped::prepend_scope_logical_ops(
            self.permit.__sealed_row_scope(),
            plan,
            ops,
        );
        self.source
            .exec_aggregate(&scoped, &mapped_ops)
            .map_err(GuardedError::Source)
    }
}

impl<S: AsyncExecutor> AsyncExecutor for Permitted<S> {
    type Error = GuardedError<S::Error>;
    type FetchFuture<Out: FromRow> = GuardedAsyncFuture<S::FetchFuture<Out>>;
    type CountFuture = GuardedAsyncFuture<S::CountFuture>;
    type BoolFuture = GuardedAsyncFuture<S::BoolFuture>;
    type AggregateFuture<Out: FromRow> = GuardedAsyncFuture<S::AggregateFuture<Out>>;

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<S::Entity>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        if let Err(denied) = self.permit.check_demand(&plan, GuardDemand::Rows) {
            return GuardedAsyncFuture::Denied(Some(denied));
        }
        let scoped = self.scoped_plan(&plan);
        GuardedAsyncFuture::Running(self.source.fetch_async::<Out>(scoped, fetch))
    }

    fn count_async(self, plan: LogicalPlan<S::Entity>) -> Self::CountFuture {
        if let Err(denied) = self.permit.check_demand(&plan, GuardDemand::ScalarAggregate) {
            return GuardedAsyncFuture::Denied(Some(denied));
        }
        let scoped = self.scoped_plan(&plan);
        GuardedAsyncFuture::Running(self.source.count_async(scoped))
    }

    fn exists_async(self, plan: LogicalPlan<S::Entity>) -> Self::BoolFuture {
        if let Err(denied) = self.permit.check_demand(&plan, GuardDemand::ScalarAggregate) {
            return GuardedAsyncFuture::Denied(Some(denied));
        }
        let scoped = self.scoped_plan(&plan);
        GuardedAsyncFuture::Running(self.source.exists_async(scoped))
    }

    fn cardinality_async(
        self,
        plan: LogicalPlan<S::Entity>,
        question: Cardinality,
    ) -> Self::BoolFuture {
        let projection = if question.bound() == 0 {
            ProjectionAccess::StagesOnly
        } else {
            ProjectionAccess::Cardinality
        };
        if let Err(denied) = self.permit.check_access(&plan, projection, &[]) {
            return GuardedAsyncFuture::Denied(Some(denied));
        }
        let scoped = self.scoped_plan(&plan);
        GuardedAsyncFuture::Running(self.source.cardinality_async(scoped, question))
    }

    fn aggregate_async<Out: FromRow>(
        self,
        plan: LogicalPlan<S::Entity>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateFuture<Out> {
        if let Err(denied) = self.permit.check_aggregate(&plan, &ops) {
            return GuardedAsyncFuture::Denied(Some(denied));
        }
        let (scoped, mapped_ops) = crate::scoped::prepend_scope_logical_ops(
            self.permit.__sealed_row_scope(),
            &plan,
            &ops,
        );
        GuardedAsyncFuture::Running(self.source.aggregate_async::<Out>(scoped, mapped_ops))
    }
}

// ============================================================================
// Flow-integrated `Guarded<'g, S, Ctx, T>` source contributor
// ============================================================================

/// Wraps any [`LinqSource`] so every query checks [`Guard::check_demand`] and fires `on_access`
/// audit hooks before execution. Apply a trusted scope to the source before wrapping it.
pub struct Guarded<'g, S: LinqSource, Ctx, T = AnyEntity> {
    source: S,
    guard: &'g Guard<Ctx, T>,
    context: &'g Ctx,
    extra_touches: Vec<(u16, ColumnUsage)>,
}

impl<'g, S: LinqSource + Clone, Ctx, T> Clone for Guarded<'g, S, Ctx, T> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            guard: self.guard,
            context: self.context,
            extra_touches: self.extra_touches.clone(),
        }
    }
}

impl<'g, S: LinqSource, Ctx, T> Guarded<'g, S, Ctx, T> {
    fn authorize(
        &self,
        plan: &LogicalPlan<S::Entity>,
        projection: ProjectionAccess<'_>,
    ) -> Result<(), Denied>
    where
        T: GuardScope<S::Entity>,
    {
        self.guard
            .check_access(plan, projection, &self.extra_touches, self.context)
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
            extra_touches: Vec::new(),
        }
    }
}

impl<B: crate::join::JoinBackend, L: Queryable, R: Queryable, Ctx>
    GuardSourceExt<Guard<Ctx, Pair<L, R>>, Ctx> for JoinedSource<B, Pair<L, R>>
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
            extra_touches: touches.into_iter().collect(),
        }
    }
}

#[doc(hidden)]
pub struct GuardedJoinedInput<S>(S);

impl<S: LinqSource> QueryInput<S> for GuardedJoinedInput<S> {
    type Spec = ();
    type Handles = S;

    fn split(self) -> (Self::Spec, Self::Handles) {
        ((), self.0)
    }
}

impl<S, L, R, Out, M, Ctx, I> GuardSourceExt<Guard<Ctx, Pair<L, R>>, Ctx>
    for Query<S, Out, M, I>
where
    S: JoinedTreeSource<Entity = Pair<L, R>>,
    L: Queryable,
    R: Queryable,
    I: QueryInput<S>,
{
    type Output<'g>
        = Query<
        Guarded<'g, S, Ctx, Pair<L, R>>,
        Out,
        M,
        GuardedJoinedInput<Guarded<'g, S, Ctx, Pair<L, R>>>,
    >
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
            extra_touches: touches.into_iter().collect(),
        };
        Query::from_input(GuardedJoinedInput(guarded), plan)
    }
}

impl<S: LinqSource, Ctx, T> LinqSource for Guarded<'_, S, Ctx, T> {
    type Entity = S::Entity;
    type Family = GuardedFamily<S::Family>;
}

impl<S: Executor, Ctx, T: GuardScope<S::Entity>> Executor for Guarded<'_, S, Ctx, T> {
    type Error = GuardedError<S::Error>;

    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<S::Entity>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error> {
        self.authorize(plan, ProjectionAccess::Rows)?;
        self.source
            .exec_fetch(plan, fetch)
            .map_err(GuardedError::Source)
    }

    fn exec_count(&self, plan: &LogicalPlan<S::Entity>) -> Result<usize, Self::Error> {
        self.authorize(plan, ProjectionAccess::Cardinality)?;
        self.source.exec_count(plan).map_err(GuardedError::Source)
    }

    fn exec_exists(&self, plan: &LogicalPlan<S::Entity>) -> Result<bool, Self::Error> {
        self.authorize(plan, ProjectionAccess::Cardinality)?;
        self.source.exec_exists(plan).map_err(GuardedError::Source)
    }

    fn exec_cardinality(
        &self,
        plan: &LogicalPlan<S::Entity>,
        question: Cardinality,
    ) -> Result<bool, Self::Error> {
        let projection = if question.bound() == 0 {
            ProjectionAccess::StagesOnly
        } else {
            ProjectionAccess::Cardinality
        };
        self.authorize(plan, projection)?;
        self.source
            .exec_cardinality(plan, question)
            .map_err(GuardedError::Source)
    }

    fn exec_aggregate<Out: FromRow>(
        &self,
        plan: &LogicalPlan<S::Entity>,
        ops: &[AggregateOp],
    ) -> Result<Out, Self::Error> {
        self.authorize(plan, ProjectionAccess::Measures(ops))?;
        self.source
            .exec_aggregate(plan, ops)
            .map_err(GuardedError::Source)
    }
}

impl<'g, S: AsyncExecutor, Ctx, T: GuardScope<S::Entity>> AsyncExecutor for Guarded<'g, S, Ctx, T> {
    type Error = GuardedError<S::Error>;
    type FetchFuture<Out: FromRow> = GuardedAsyncFuture<S::FetchFuture<Out>>;
    type CountFuture = GuardedAsyncFuture<S::CountFuture>;
    type BoolFuture = GuardedAsyncFuture<S::BoolFuture>;
    type AggregateFuture<Out: FromRow> = GuardedAsyncFuture<S::AggregateFuture<Out>>;

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<S::Entity>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        if let Err(denied) = self.authorize(&plan, ProjectionAccess::Rows) {
            return GuardedAsyncFuture::Denied(Some(denied));
        }
        GuardedAsyncFuture::Running(self.source.fetch_async::<Out>(plan, fetch))
    }

    fn count_async(self, plan: LogicalPlan<S::Entity>) -> Self::CountFuture {
        if let Err(denied) = self.authorize(&plan, ProjectionAccess::Cardinality) {
            return GuardedAsyncFuture::Denied(Some(denied));
        }
        GuardedAsyncFuture::Running(self.source.count_async(plan))
    }

    fn exists_async(self, plan: LogicalPlan<S::Entity>) -> Self::BoolFuture {
        if let Err(denied) = self.authorize(&plan, ProjectionAccess::Cardinality) {
            return GuardedAsyncFuture::Denied(Some(denied));
        }
        GuardedAsyncFuture::Running(self.source.exists_async(plan))
    }

    fn cardinality_async(
        self,
        plan: LogicalPlan<S::Entity>,
        question: Cardinality,
    ) -> Self::BoolFuture {
        let projection = if question.bound() == 0 {
            ProjectionAccess::StagesOnly
        } else {
            ProjectionAccess::Cardinality
        };
        if let Err(denied) = self.authorize(&plan, projection) {
            return GuardedAsyncFuture::Denied(Some(denied));
        }
        GuardedAsyncFuture::Running(self.source.cardinality_async(plan, question))
    }

    fn aggregate_async<Out: FromRow>(
        self,
        plan: LogicalPlan<S::Entity>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateFuture<Out> {
        if let Err(denied) = self.authorize(&plan, ProjectionAccess::Measures(&ops)) {
            return GuardedAsyncFuture::Denied(Some(denied));
        }
        GuardedAsyncFuture::Running(self.source.aggregate_async::<Out>(plan, ops))
    }
}

// ============================================================================
// Lazy `Exec` (`QuestionSync` / `QuestionAsync`) and `Rows` (`RowSource` / `SyncRowSource`)
// ============================================================================

#[inline]
fn fail_monitor<Item: ?Sized, Mon: Observe<Item>, Err: Display>(monitor: Mon, err: &Err) {
    if Mon::ACTIVE {
        ActiveRun::begin(monitor, Instant::now(), RunFacts::unknown()).fail(err);
    }
}

fn map_seek_source<A, B>(err: SeekError<A>, f: impl FnOnce(A) -> B) -> SeekError<B> {
    match err {
        SeekError::ZeroLimit => SeekError::ZeroLimit,
        SeekError::RequiresOrderBy => SeekError::RequiresOrderBy,
        SeekError::RequiresUniqueSortKey => SeekError::RequiresUniqueSortKey,
        SeekError::WindowBeforeSeek => SeekError::WindowBeforeSeek,
        SeekError::InvalidCursor(reason) => SeekError::InvalidCursor(reason),
        SeekError::Source(inner) => SeekError::Source(f(inner)),
    }
}

#[doc(hidden)]
pub trait SeekErrorExt: Display {
    type Inner: Display;
    fn into_guarded(self) -> SeekError<GuardedError<Self::Inner>>;
}

impl<E: Display> SeekErrorExt for SeekError<E> {
    type Inner = E;

    fn into_guarded(self) -> SeekError<GuardedError<E>> {
        map_seek_source(self, GuardedError::Source)
    }
}

#[doc(hidden)]
pub enum GuardedAsyncFuture<Fut> {
    Denied(Option<Denied>),
    Running(Fut),
}

impl<Fut, T, E> Future for GuardedAsyncFuture<Fut>
where
    Fut: Future<Output = Result<T, E>>,
{
    type Output = Result<T, GuardedError<E>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        match this {
            Self::Denied(slot) => Poll::Ready(Err(GuardedError::Denied(
                slot.take().expect("GuardedAsyncFuture polled after completion"),
            ))),
            Self::Running(fut) => unsafe { Pin::new_unchecked(fut) }
                .poll(cx)
                .map(|res| res.map_err(GuardedError::Source)),
        }
    }
}

#[doc(hidden)]
pub enum GuardedExecFuture<Fut, InnerErr> {
    Denied(Option<GuardedError<InnerErr>>),
    Running(Fut),
}

impl<Fut, Out, InnerErr> Future for GuardedExecFuture<Fut, InnerErr>
where
    Fut: Future<Output = Result<(Out, RunReport), InnerErr>>,
{
    type Output = Result<(Out, RunReport), GuardedError<InnerErr>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        match this {
            Self::Denied(slot) => Poll::Ready(Err(
                slot.take().expect("GuardedExecFuture polled after completion"),
            )),
            Self::Running(fut) => unsafe { Pin::new_unchecked(fut) }
                .poll(cx)
                .map(|res| res.map_err(GuardedError::Source)),
        }
    }
}

#[doc(hidden)]
pub enum GuardedSeekFuture<Fut, InnerSeekErr: SeekErrorExt> {
    Denied(Option<SeekError<GuardedError<InnerSeekErr::Inner>>>),
    Running(Fut),
}

impl<Fut, Out, InnerSeekErr> Future for GuardedSeekFuture<Fut, InnerSeekErr>
where
    InnerSeekErr: SeekErrorExt,
    Fut: Future<Output = Result<(Out, RunReport), InnerSeekErr>>,
{
    type Output = Result<(Out, RunReport), SeekError<GuardedError<InnerSeekErr::Inner>>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        match this {
            Self::Denied(slot) => Poll::Ready(Err(
                slot.take().expect("GuardedSeekFuture polled after completion"),
            )),
            Self::Running(fut) => unsafe { Pin::new_unchecked(fut) }
                .poll(cx)
                .map(|res| res.map_err(SeekErrorExt::into_guarded)),
        }
    }
}

macro_rules! impl_guarded_simple_question {
    ($(impl[$($g:tt)*] $op:ty => |$this:ident| $proj:expr;)+) => {$(
        impl<S, Mon, F, Ctx, T, $($g)*>
            QuestionSync<Guarded<'_, S, Ctx, T>, Mon, GuardedFamily<F>> for $op
        where
            S: LinqSource<Family = F>,
            T: GuardScope<S::Entity>,
            Self: QuestionSync<S, Mon, F>,
        {
            type Item = <Self as QuestionSync<S, Mon, F>>::Item;
            type Output = <Self as QuestionSync<S, Mon, F>>::Output;
            type Error = GuardedError<<Self as QuestionSync<S, Mon, F>>::Error>;

            fn answer_sync(
                self,
                source: Guarded<'_, S, Ctx, T>,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(Self::Output, RunReport), Self::Error>
            where
                Mon: Observe<Self::Item>,
            {
                let $this = &self;
                if let Err(denied) = source.authorize(&plan, $proj) {
                    let err = GuardedError::Denied(denied);
                    fail_monitor::<Self::Item, _, _>(monitor, &err);
                    return Err(err);
                }
                self.answer_sync(source.source, plan, monitor)
                    .map_err(GuardedError::Source)
            }
        }

        impl<S, Mon, F, Ctx, T, $($g)*>
            QuestionAsync<Guarded<'_, S, Ctx, T>, Mon, GuardedFamily<F>> for $op
        where
            S: LinqSource<Family = F>,
            T: GuardScope<S::Entity>,
            Self: QuestionAsync<S, Mon, F>,
        {
            type Item = <Self as QuestionAsync<S, Mon, F>>::Item;
            type Output = <Self as QuestionAsync<S, Mon, F>>::Output;
            type Error = GuardedError<<Self as QuestionAsync<S, Mon, F>>::Error>;
            type Fut = GuardedExecFuture<
                <Self as QuestionAsync<S, Mon, F>>::Fut,
                <Self as QuestionAsync<S, Mon, F>>::Error,
            >;

            fn answer_async(
                self,
                source: Guarded<'_, S, Ctx, T>,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Self::Fut
            where
                Mon: Observe<Self::Item>,
            {
                let $this = &self;
                if let Err(denied) = source.authorize(&plan, $proj) {
                    let err = GuardedError::Denied(denied);
                    fail_monitor::<Self::Item, _, _>(monitor, &err);
                    return GuardedExecFuture::Denied(Some(err));
                }
                GuardedExecFuture::Running(self.answer_async(source.source, plan, monitor))
            }
        }
    )+};
}

impl_guarded_simple_question! {
    impl[Out, Mode] AllOp<Out, Mode> => |_this| ProjectionAccess::Rows;
    impl[Out, Mode] OneOp<Out, Mode> => |_this| ProjectionAccess::Rows;
    impl[Out, Dest, Mode] CollectOp<Out, Dest, Mode> => |_this| ProjectionAccess::Rows;
    impl[] RowCount => |_this| ProjectionAccess::Cardinality;
    impl[] Exists => |_this| ProjectionAccess::Cardinality;
    impl[] NotExists => |_this| ProjectionAccess::Cardinality;
    impl[] Cardinality => |this| if this.bound() == 0 {
        ProjectionAccess::StagesOnly
    } else {
        ProjectionAccess::Cardinality
    };
}

impl<S, Out, Mon, F, Ctx, T> QuestionSync<Guarded<'_, S, Ctx, T>, Mon, GuardedFamily<F>>
    for Measures<Out>
where
    S: LinqSource<Family = F>,
    T: GuardScope<S::Entity>,
    Self: QuestionSync<S, Mon, F>,
{
    type Item = <Self as QuestionSync<S, Mon, F>>::Item;
    type Output = <Self as QuestionSync<S, Mon, F>>::Output;
    type Error = GuardedError<<Self as QuestionSync<S, Mon, F>>::Error>;

    fn answer_sync(
        self,
        source: Guarded<'_, S, Ctx, T>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>,
    {
        if let Err(denied) = source.authorize(&plan, ProjectionAccess::Measures(self.ops())) {
            let err = GuardedError::Denied(denied);
            fail_monitor::<Self::Item, _, _>(monitor, &err);
            return Err(err);
        }
        self.answer_sync(source.source, plan, monitor)
            .map_err(GuardedError::Source)
    }
}

impl<S, Out, Mon, F, Ctx, T> QuestionAsync<Guarded<'_, S, Ctx, T>, Mon, GuardedFamily<F>>
    for Measures<Out>
where
    S: LinqSource<Family = F>,
    T: GuardScope<S::Entity>,
    Self: QuestionAsync<S, Mon, F>,
{
    type Item = <Self as QuestionAsync<S, Mon, F>>::Item;
    type Output = <Self as QuestionAsync<S, Mon, F>>::Output;
    type Error = GuardedError<<Self as QuestionAsync<S, Mon, F>>::Error>;
    type Fut = GuardedExecFuture<
        <Self as QuestionAsync<S, Mon, F>>::Fut,
        <Self as QuestionAsync<S, Mon, F>>::Error,
    >;

    fn answer_async(
        self,
        source: Guarded<'_, S, Ctx, T>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        if let Err(denied) = source.authorize(&plan, ProjectionAccess::Measures(self.ops())) {
            let err = GuardedError::Denied(denied);
            fail_monitor::<Self::Item, _, _>(monitor, &err);
            return GuardedExecFuture::Denied(Some(err));
        }
        GuardedExecFuture::Running(self.answer_async(source.source, plan, monitor))
    }
}

impl<S, Out, Mon, F, Ctx, T> QuestionSync<Guarded<'_, S, Ctx, T>, Mon, GuardedFamily<F>>
    for SeekOp<Out>
where
    S: LinqSource<Family = F>,
    T: GuardScope<S::Entity>,
    Out: FromRow,
    Self: QuestionSync<S, Mon, F, Item = SeekPage<Out>, Output = SeekPage<Out>>,
    <Self as QuestionSync<S, Mon, F>>::Error: SeekErrorExt,
{
    type Item = SeekPage<Out>;
    type Output = SeekPage<Out>;
    type Error =
        SeekError<GuardedError<<<Self as QuestionSync<S, Mon, F>>::Error as SeekErrorExt>::Inner>>;

    fn answer_sync(
        self,
        source: Guarded<'_, S, Ctx, T>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>,
    {
        let typed_plan = Plan::<S::Entity, Out, Projected>::from_logical(plan.clone());
        if let Ok(prepared) = typed_plan.prepare_seek(self.cursor(), self.limit()) {
            let exec_plan = prepared.into_logical_plan();
            if let Err(denied) = source.authorize(&exec_plan, ProjectionAccess::Rows) {
                let err = SeekError::Source(GuardedError::Denied(denied));
                fail_monitor::<Self::Item, _, _>(monitor, &err);
                return Err(err);
            }
        }
        self.answer_sync(source.source, plan, monitor)
            .map_err(SeekErrorExt::into_guarded)
    }
}

impl<S, Out, Mon, F, Ctx, T> QuestionAsync<Guarded<'_, S, Ctx, T>, Mon, GuardedFamily<F>>
    for SeekOp<Out>
where
    S: LinqSource<Family = F>,
    T: GuardScope<S::Entity>,
    Out: FromRow,
    Self: QuestionAsync<S, Mon, F, Item = SeekPage<Out>, Output = SeekPage<Out>>,
    <Self as QuestionAsync<S, Mon, F>>::Error: SeekErrorExt,
{
    type Item = SeekPage<Out>;
    type Output = SeekPage<Out>;
    type Error = SeekError<
        GuardedError<<<Self as QuestionAsync<S, Mon, F>>::Error as SeekErrorExt>::Inner>,
    >;
    type Fut = GuardedSeekFuture<
        <Self as QuestionAsync<S, Mon, F>>::Fut,
        <Self as QuestionAsync<S, Mon, F>>::Error,
    >;

    fn answer_async(
        self,
        source: Guarded<'_, S, Ctx, T>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        let typed_plan = Plan::<S::Entity, Out, Projected>::from_logical(plan.clone());
        if let Ok(prepared) = typed_plan.prepare_seek(self.cursor(), self.limit()) {
            let exec_plan = prepared.into_logical_plan();
            if let Err(denied) = source.authorize(&exec_plan, ProjectionAccess::Rows) {
                let err = SeekError::Source(GuardedError::Denied(denied));
                fail_monitor::<Self::Item, _, _>(monitor, &err);
                return GuardedSeekFuture::Denied(Some(err));
            }
        }
        GuardedSeekFuture::Running(self.answer_async(source.source, plan, monitor))
    }
}

#[cfg(feature = "policy")]
impl<S, Mon, F, Ctx, T> QuestionSync<Guarded<'_, S, Ctx, T>, Mon, GuardedFamily<F>>
    for AuditOp<S::Entity>
where
    S: LinqSource<Family = F>,
    T: GuardScope<S::Entity>,
    Self: QuestionSync<S, Mon, F>,
{
    type Item = <Self as QuestionSync<S, Mon, F>>::Item;
    type Output = <Self as QuestionSync<S, Mon, F>>::Output;
    type Error = GuardedError<<Self as QuestionSync<S, Mon, F>>::Error>;

    fn answer_sync(
        self,
        source: Guarded<'_, S, Ctx, T>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>,
    {
        let combined =
            Plan::<S::Entity>::from_logical(plan.clone()).then(&self.policy().violating_filter());
        if let Err(denied) = source.authorize(&combined.logical, ProjectionAccess::Rows) {
            let err = GuardedError::Denied(denied);
            fail_monitor::<Self::Item, _, _>(monitor, &err);
            return Err(err);
        }
        self.answer_sync(source.source, plan, monitor)
            .map_err(GuardedError::Source)
    }
}

#[cfg(feature = "policy")]
impl<S, Mon, F, Ctx, T> QuestionAsync<Guarded<'_, S, Ctx, T>, Mon, GuardedFamily<F>>
    for AuditOp<S::Entity>
where
    S: LinqSource<Family = F>,
    T: GuardScope<S::Entity>,
    Self: QuestionAsync<S, Mon, F>,
{
    type Item = <Self as QuestionAsync<S, Mon, F>>::Item;
    type Output = <Self as QuestionAsync<S, Mon, F>>::Output;
    type Error = GuardedError<<Self as QuestionAsync<S, Mon, F>>::Error>;
    type Fut = GuardedExecFuture<
        <Self as QuestionAsync<S, Mon, F>>::Fut,
        <Self as QuestionAsync<S, Mon, F>>::Error,
    >;

    fn answer_async(
        self,
        source: Guarded<'_, S, Ctx, T>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        let combined =
            Plan::<S::Entity>::from_logical(plan.clone()).then(&self.policy().violating_filter());
        if let Err(denied) = source.authorize(&combined.logical, ProjectionAccess::Rows) {
            let err = GuardedError::Denied(denied);
            fail_monitor::<Self::Item, _, _>(monitor, &err);
            return GuardedExecFuture::Denied(Some(err));
        }
        GuardedExecFuture::Running(self.answer_async(source.source, plan, monitor))
    }
}

macro_rules! impl_permitted_simple_question {
    ($(impl[$($g:tt)*] $op:ty => |$this:ident| $proj:expr;)+) => {$(
        impl<S, Mon, F, $($g)*> QuestionSync<Permitted<S>, Mon, PermittedFamily<F>> for $op
        where
            S: LinqSource<Family = F>,
            Self: QuestionSync<S, Mon, F>,
        {
            type Item = <Self as QuestionSync<S, Mon, F>>::Item;
            type Output = <Self as QuestionSync<S, Mon, F>>::Output;
            type Error = GuardedError<<Self as QuestionSync<S, Mon, F>>::Error>;

            fn answer_sync(
                self,
                source: Permitted<S>,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(Self::Output, RunReport), Self::Error>
            where
                Mon: Observe<Self::Item>,
            {
                let $this = &self;
                if let Err(denied) = source.permit.check_access(&plan, $proj, &[]) {
                    let err = GuardedError::Denied(denied);
                    fail_monitor::<Self::Item, _, _>(monitor, &err);
                    return Err(err);
                }
                let scoped = source.scoped_plan(&plan);
                self.answer_sync(source.source, scoped, monitor)
                    .map_err(GuardedError::Source)
            }
        }

        impl<S, Mon, F, $($g)*> QuestionAsync<Permitted<S>, Mon, PermittedFamily<F>> for $op
        where
            S: LinqSource<Family = F>,
            Self: QuestionAsync<S, Mon, F>,
        {
            type Item = <Self as QuestionAsync<S, Mon, F>>::Item;
            type Output = <Self as QuestionAsync<S, Mon, F>>::Output;
            type Error = GuardedError<<Self as QuestionAsync<S, Mon, F>>::Error>;
            type Fut = GuardedExecFuture<
                <Self as QuestionAsync<S, Mon, F>>::Fut,
                <Self as QuestionAsync<S, Mon, F>>::Error,
            >;

            fn answer_async(
                self,
                source: Permitted<S>,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Self::Fut
            where
                Mon: Observe<Self::Item>,
            {
                let $this = &self;
                if let Err(denied) = source.permit.check_access(&plan, $proj, &[]) {
                    let err = GuardedError::Denied(denied);
                    fail_monitor::<Self::Item, _, _>(monitor, &err);
                    return GuardedExecFuture::Denied(Some(err));
                }
                let scoped = source.scoped_plan(&plan);
                GuardedExecFuture::Running(self.answer_async(source.source, scoped, monitor))
            }
        }
    )+};
}

impl_permitted_simple_question! {
    impl[Out, Mode] AllOp<Out, Mode> => |_this| ProjectionAccess::Rows;
    impl[Out, Mode] OneOp<Out, Mode> => |_this| ProjectionAccess::Rows;
    impl[Out, Dest, Mode] CollectOp<Out, Dest, Mode> => |_this| ProjectionAccess::Rows;
    impl[] RowCount => |_this| ProjectionAccess::Cardinality;
    impl[] Exists => |_this| ProjectionAccess::Cardinality;
    impl[] NotExists => |_this| ProjectionAccess::Cardinality;
    impl[] Cardinality => |this| if this.bound() == 0 {
        ProjectionAccess::StagesOnly
    } else {
        ProjectionAccess::Cardinality
    };
}

impl<S, Out, Mon, F> QuestionSync<Permitted<S>, Mon, PermittedFamily<F>> for Measures<Out>
where
    S: LinqSource<Family = F>,
    Self: QuestionSync<S, Mon, F>,
{
    type Item = <Self as QuestionSync<S, Mon, F>>::Item;
    type Output = <Self as QuestionSync<S, Mon, F>>::Output;
    type Error = GuardedError<<Self as QuestionSync<S, Mon, F>>::Error>;

    fn answer_sync(
        self,
        source: Permitted<S>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>,
    {
        if let Err(denied) = source.permit.check_aggregate(&plan, self.ops()) {
            let err = GuardedError::Denied(denied);
            fail_monitor::<Self::Item, _, _>(monitor, &err);
            return Err(err);
        }
        let (scoped, mapped_ops) = crate::scoped::prepend_scope_logical_ops(
            source.permit.__sealed_row_scope(),
            &plan,
            self.ops(),
        );
        Measures::<Out>::new(mapped_ops)
            .answer_sync(source.source, scoped, monitor)
            .map_err(GuardedError::Source)
    }
}

impl<S, Out, Mon, F> QuestionAsync<Permitted<S>, Mon, PermittedFamily<F>> for Measures<Out>
where
    S: LinqSource<Family = F>,
    Self: QuestionAsync<S, Mon, F>,
{
    type Item = <Self as QuestionAsync<S, Mon, F>>::Item;
    type Output = <Self as QuestionAsync<S, Mon, F>>::Output;
    type Error = GuardedError<<Self as QuestionAsync<S, Mon, F>>::Error>;
    type Fut = GuardedExecFuture<
        <Self as QuestionAsync<S, Mon, F>>::Fut,
        <Self as QuestionAsync<S, Mon, F>>::Error,
    >;

    fn answer_async(
        self,
        source: Permitted<S>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        if let Err(denied) = source.permit.check_aggregate(&plan, self.ops()) {
            let err = GuardedError::Denied(denied);
            fail_monitor::<Self::Item, _, _>(monitor, &err);
            return GuardedExecFuture::Denied(Some(err));
        }
        let (scoped, mapped_ops) = crate::scoped::prepend_scope_logical_ops(
            source.permit.__sealed_row_scope(),
            &plan,
            self.ops(),
        );
        GuardedExecFuture::Running(
            Measures::<Out>::new(mapped_ops).answer_async(source.source, scoped, monitor),
        )
    }
}

impl<S, Out, Mon, F> QuestionSync<Permitted<S>, Mon, PermittedFamily<F>> for SeekOp<Out>
where
    S: LinqSource<Family = F>,
    Out: FromRow,
    Self: QuestionSync<S, Mon, F, Item = SeekPage<Out>, Output = SeekPage<Out>>,
    <Self as QuestionSync<S, Mon, F>>::Error: SeekErrorExt,
{
    type Item = SeekPage<Out>;
    type Output = SeekPage<Out>;
    type Error =
        SeekError<GuardedError<<<Self as QuestionSync<S, Mon, F>>::Error as SeekErrorExt>::Inner>>;

    fn answer_sync(
        self,
        source: Permitted<S>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>,
    {
        let typed_plan = Plan::<S::Entity, Out, Projected>::from_logical(plan.clone());
        if let Ok(prepared) = typed_plan.prepare_seek(self.cursor(), self.limit()) {
            let exec_plan = prepared.into_logical_plan();
            if let Err(denied) = source.permit.check_access(&exec_plan, ProjectionAccess::Rows, &[])
            {
                let err = SeekError::Source(GuardedError::Denied(denied));
                fail_monitor::<Self::Item, _, _>(monitor, &err);
                return Err(err);
            }
        }
        let scoped = source.scoped_plan(&plan);
        self.answer_sync(source.source, scoped, monitor)
            .map_err(SeekErrorExt::into_guarded)
    }
}

impl<S, Out, Mon, F> QuestionAsync<Permitted<S>, Mon, PermittedFamily<F>> for SeekOp<Out>
where
    S: LinqSource<Family = F>,
    Out: FromRow,
    Self: QuestionAsync<S, Mon, F, Item = SeekPage<Out>, Output = SeekPage<Out>>,
    <Self as QuestionAsync<S, Mon, F>>::Error: SeekErrorExt,
{
    type Item = SeekPage<Out>;
    type Output = SeekPage<Out>;
    type Error = SeekError<
        GuardedError<<<Self as QuestionAsync<S, Mon, F>>::Error as SeekErrorExt>::Inner>,
    >;
    type Fut = GuardedSeekFuture<
        <Self as QuestionAsync<S, Mon, F>>::Fut,
        <Self as QuestionAsync<S, Mon, F>>::Error,
    >;

    fn answer_async(
        self,
        source: Permitted<S>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        let typed_plan = Plan::<S::Entity, Out, Projected>::from_logical(plan.clone());
        if let Ok(prepared) = typed_plan.prepare_seek(self.cursor(), self.limit()) {
            let exec_plan = prepared.into_logical_plan();
            if let Err(denied) = source.permit.check_access(&exec_plan, ProjectionAccess::Rows, &[])
            {
                let err = SeekError::Source(GuardedError::Denied(denied));
                fail_monitor::<Self::Item, _, _>(monitor, &err);
                return GuardedSeekFuture::Denied(Some(err));
            }
        }
        let scoped = source.scoped_plan(&plan);
        GuardedSeekFuture::Running(self.answer_async(source.source, scoped, monitor))
    }
}

#[cfg(feature = "policy")]
impl<S, Mon, F> QuestionSync<Permitted<S>, Mon, PermittedFamily<F>> for AuditOp<S::Entity>
where
    S: LinqSource<Family = F>,
    Self: QuestionSync<S, Mon, F>,
{
    type Item = <Self as QuestionSync<S, Mon, F>>::Item;
    type Output = <Self as QuestionSync<S, Mon, F>>::Output;
    type Error = GuardedError<<Self as QuestionSync<S, Mon, F>>::Error>;

    fn answer_sync(
        self,
        source: Permitted<S>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>,
    {
        let combined =
            Plan::<S::Entity>::from_logical(plan.clone()).then(&self.policy().violating_filter());
        if let Err(denied) = source
            .permit
            .check_access(&combined.logical, ProjectionAccess::Rows, &[])
        {
            let err = GuardedError::Denied(denied);
            fail_monitor::<Self::Item, _, _>(monitor, &err);
            return Err(err);
        }
        let scoped = source.scoped_plan(&plan);
        self.answer_sync(source.source, scoped, monitor)
            .map_err(GuardedError::Source)
    }
}

#[cfg(feature = "policy")]
impl<S, Mon, F> QuestionAsync<Permitted<S>, Mon, PermittedFamily<F>> for AuditOp<S::Entity>
where
    S: LinqSource<Family = F>,
    Self: QuestionAsync<S, Mon, F>,
{
    type Item = <Self as QuestionAsync<S, Mon, F>>::Item;
    type Output = <Self as QuestionAsync<S, Mon, F>>::Output;
    type Error = GuardedError<<Self as QuestionAsync<S, Mon, F>>::Error>;
    type Fut = GuardedExecFuture<
        <Self as QuestionAsync<S, Mon, F>>::Fut,
        <Self as QuestionAsync<S, Mon, F>>::Error,
    >;

    fn answer_async(
        self,
        source: Permitted<S>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        let combined =
            Plan::<S::Entity>::from_logical(plan.clone()).then(&self.policy().violating_filter());
        if let Err(denied) = source
            .permit
            .check_access(&combined.logical, ProjectionAccess::Rows, &[])
        {
            let err = GuardedError::Denied(denied);
            fail_monitor::<Self::Item, _, _>(monitor, &err);
            return GuardedExecFuture::Denied(Some(err));
        }
        let scoped = source.scoped_plan(&plan);
        GuardedExecFuture::Running(self.answer_async(source.source, scoped, monitor))
    }
}

#[doc(hidden)]
pub struct GuardedNextFuture<Fut>(Fut);

impl<Fut, Item, Err> Future for GuardedNextFuture<Fut>
where
    Fut: Future<Output = Result<Option<Item>, Err>>,
{
    type Output = Result<Option<Item>, GuardedError<Err>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = unsafe { self.map_unchecked_mut(|s| &mut s.0) };
        inner.poll(cx).map(|res| res.map_err(GuardedError::Source))
    }
}

#[doc(hidden)]
pub struct GuardedCursor<C>(C);

impl<C: AsyncCursor> AsyncCursor for GuardedCursor<C> {
    type Item = C::Item;
    type Error = GuardedError<C::Error>;
    type NextFuture<'c>
        = GuardedNextFuture<C::NextFuture<'c>>
    where
        Self: 'c;

    fn output_total(&self) -> Option<u64> {
        self.0.output_total()
    }

    fn take_seen_input(&mut self) -> u64 {
        self.0.take_seen_input()
    }

    fn next_item(&mut self) -> Self::NextFuture<'_> {
        GuardedNextFuture(self.0.next_item())
    }
}

#[doc(hidden)]
pub enum GuardedOpenFuture<Fut> {
    Denied(Option<Denied>),
    Opening(Fut),
}

impl<Fut, C, Err> Future for GuardedOpenFuture<Fut>
where
    Fut: Future<Output = Result<(RunFacts, C), Err>>,
{
    type Output = Result<(RunFacts, GuardedCursor<C>), GuardedError<Err>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        match this {
            Self::Denied(slot) => Poll::Ready(Err(GuardedError::Denied(
                slot.take().expect("GuardedOpenFuture polled after completion"),
            ))),
            Self::Opening(fut) => unsafe { Pin::new_unchecked(fut) }.poll(cx).map(|res| {
                res.map(|(facts, cursor)| (facts, GuardedCursor(cursor)))
                    .map_err(GuardedError::Source)
            }),
        }
    }
}

impl<'g, S, Out, Mode, Ctx, T> RowSource<Out, Mode> for Guarded<'g, S, Ctx, T>
where
    S: RowSource<Out, Mode>,
    T: GuardScope<S::Entity>,
{
    type Item = S::Item;
    type Error = GuardedError<S::Error>;
    type Cursor<'a>
        = GuardedCursor<S::Cursor<'a>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;
    type OpenFuture<'a>
        = GuardedOpenFuture<S::OpenFuture<'a>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;

    fn initial_facts(&self, plan: &LogicalPlan<Self::Entity>) -> RunFacts {
        self.source.initial_facts(plan)
    }

    fn open_rows<'a>(self, plan: Plan<Self::Entity, Out, Mode>) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        if let Err(denied) = self.authorize(&plan, ProjectionAccess::Rows) {
            return GuardedOpenFuture::Denied(Some(denied));
        }
        GuardedOpenFuture::Opening(self.source.open_rows(plan))
    }
}

impl<'g, S, Out, Mode, Ctx, T> SyncRowSource<Out, Mode> for Guarded<'g, S, Ctx, T>
where
    S: SyncRowSource<Out, Mode>,
    T: GuardScope<S::Entity>,
{
    fn open_rows_sync<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.authorize(&plan, ProjectionAccess::Rows)?;
        let (facts, cursor) = self
            .source
            .open_rows_sync(plan)
            .map_err(GuardedError::Source)?;
        Ok((facts, GuardedCursor(cursor)))
    }

    fn next_row_sync<'a>(
        cursor: &mut Self::Cursor<'a>,
    ) -> Result<Option<Self::Item>, Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        S::next_row_sync(&mut cursor.0).map_err(GuardedError::Source)
    }
}

impl<S, Out, Mode> RowSource<Out, Mode> for Permitted<S>
where
    S: RowSource<Out, Mode>,
{
    type Item = S::Item;
    type Error = GuardedError<S::Error>;
    type Cursor<'a>
        = GuardedCursor<S::Cursor<'a>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;
    type OpenFuture<'a>
        = GuardedOpenFuture<S::OpenFuture<'a>>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a;

    fn initial_facts(&self, plan: &LogicalPlan<Self::Entity>) -> RunFacts {
        self.source.initial_facts(&self.scoped_plan(plan))
    }

    fn open_rows<'a>(self, plan: Plan<Self::Entity, Out, Mode>) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        if let Err(denied) = self.permit.check_demand(&plan, GuardDemand::Rows) {
            return GuardedOpenFuture::Denied(Some(denied));
        }
        let scoped = Plan::from_logical(self.scoped_plan(&plan));
        GuardedOpenFuture::Opening(self.source.open_rows(scoped))
    }
}

impl<S, Out, Mode> SyncRowSource<Out, Mode> for Permitted<S>
where
    S: SyncRowSource<Out, Mode>,
{
    fn open_rows_sync<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
    ) -> Result<(RunFacts, Self::Cursor<'a>), Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.permit.check_demand(&plan, GuardDemand::Rows)?;
        let scoped = Plan::from_logical(self.scoped_plan(&plan));
        let (facts, cursor) = self
            .source
            .open_rows_sync(scoped)
            .map_err(GuardedError::Source)?;
        Ok((facts, GuardedCursor(cursor)))
    }

    fn next_row_sync<'a>(
        cursor: &mut Self::Cursor<'a>,
    ) -> Result<Option<Self::Item>, Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        S::next_row_sync(&mut cursor.0).map_err(GuardedError::Source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude::*;
    use std::future::IntoFuture;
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
        type Family = crate::exec::AsyncAdapter;
    }

    struct MockFetchFuture<T: Queryable, Out>(
        Option<(Vec<T>, LogicalPlan<T>, Fetch)>,
        PhantomData<fn() -> Out>,
    );

    impl<T: Queryable, Out> Unpin for MockFetchFuture<T, Out> {}

    impl<T: Queryable, Out: FromRow> Future for MockFetchFuture<T, Out> {
        type Output = Result<Vec<Out>, EvalError>;

        fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            let (rows, mut plan, fetch) = self.0.take().expect("polled after completion");
            if fetch == Fetch::First {
                let data = plan.data_mut();
                data.stages.push(LogicalStage::Take(1));
                data.refresh_mask();
            }
            Poll::Ready(
                crate::collections::exec_mem_projected_all::<_, Out, ()>(
                    rows.into_source(),
                    &plan,
                    (),
                )
                .map(|(v, _)| v),
            )
        }
    }

    struct MockCountFuture<T: Queryable>(Option<(Vec<T>, LogicalPlan<T>)>);

    impl<T: Queryable> Unpin for MockCountFuture<T> {}

    impl<T: Queryable> Future for MockCountFuture<T> {
        type Output = Result<usize, EvalError>;

        fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            let (rows, plan) = self.0.take().expect("polled after completion");
            Poll::Ready(crate::collections::mem_count(rows.into_source(), &plan))
        }
    }

    enum MockBoolTask<T: Queryable> {
        Exists(Vec<T>, LogicalPlan<T>),
        Cardinality(Vec<T>, LogicalPlan<T>, Cardinality),
    }

    struct MockBoolFuture<T: Queryable>(Option<MockBoolTask<T>>);

    impl<T: Queryable> Unpin for MockBoolFuture<T> {}

    impl<T: Queryable> Future for MockBoolFuture<T> {
        type Output = Result<bool, EvalError>;

        fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            let res = match self.0.take().expect("polled after completion") {
                MockBoolTask::Exists(rows, plan) => {
                    crate::collections::mem_exists(rows.into_source(), &plan)
                }
                MockBoolTask::Cardinality(rows, plan, question) => {
                    crate::collections::mem_cardinality(rows.into_source(), &plan, question)
                }
            };
            Poll::Ready(res)
        }
    }

    struct MockAggregateFuture<T: Queryable, Out>(
        Option<(Vec<T>, LogicalPlan<T>, Vec<AggregateOp>)>,
        PhantomData<fn() -> Out>,
    );

    impl<T: Queryable, Out> Unpin for MockAggregateFuture<T, Out> {}

    impl<T: Queryable, Out: FromRow> Future for MockAggregateFuture<T, Out> {
        type Output = Result<Out, EvalError>;

        fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            let (rows, plan, ops) = self.0.take().expect("polled after completion");
            Poll::Ready(crate::group::eval_mem_aggregate(
                rows.into_source(),
                plan,
                ops,
            ))
        }
    }

    impl<T: Queryable + Send> AsyncExecutor for AsyncMockSource<T> {
        type Error = EvalError;
        type FetchFuture<Out: FromRow> = MockFetchFuture<T, Out>;
        type CountFuture = MockCountFuture<T>;
        type BoolFuture = MockBoolFuture<T>;
        type AggregateFuture<Out: FromRow> = MockAggregateFuture<T, Out>;

        fn fetch_async<Out: FromRow>(
            self,
            plan: LogicalPlan<Self::Entity>,
            fetch: Fetch,
        ) -> Self::FetchFuture<Out> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            MockFetchFuture(Some((self.rows, plan, fetch)), PhantomData)
        }

        fn count_async(self, plan: LogicalPlan<Self::Entity>) -> Self::CountFuture {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            MockCountFuture(Some((self.rows, plan)))
        }

        fn exists_async(self, plan: LogicalPlan<Self::Entity>) -> Self::BoolFuture {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            MockBoolFuture(Some(MockBoolTask::Exists(self.rows, plan)))
        }

        fn cardinality_async(
            self,
            plan: LogicalPlan<Self::Entity>,
            question: Cardinality,
        ) -> Self::BoolFuture {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            MockBoolFuture(Some(MockBoolTask::Cardinality(self.rows, plan, question)))
        }

        fn aggregate_async<Out: FromRow>(
            self,
            plan: LogicalPlan<Self::Entity>,
            ops: Vec<AggregateOp>,
        ) -> Self::AggregateFuture<Out> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            MockAggregateFuture(Some((self.rows, plan, ops)), PhantomData)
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
            .run()
            .unwrap();
        assert_eq!(id_sum, 3);

        // Sync MemSource: classified `budget` aggregate is denied upfront:
        let denied = orders
            .clone()
            .guarded(&guard, &low)
            .sum(|o| o.budget)
            .run()
            .unwrap_err();
        assert!(matches!(
            denied,
            GuardedError::Denied(ref d) if d.field == "budget" && d.usage == ColumnUsage::Project
        ));

        // Sync MemSource: permitted with finance clearance + sealed row scope:
        let summary = orders
            .clone()
            .scoped(|o| o.region == "NA")
            .guarded(&guard, &finance)
            .summarize(|g| (
                g.count(),
                g.sum(|o| o.budget),
                g.min(|o| o.budget),
                g.max(|o| o.budget),
                g.avg(|o| o.budget),
            ))
            .run()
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
                .summarize(|g| (g.count(), g.sum(|o| o.budget)))
                .into_future(),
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
                .sum(|o| o.id)
                .into_future(),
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
        let total = block_on_ready(mock_ok.guarded(&guard, &finance).sum(|o| o.budget).into_future())
            .unwrap();
        assert_eq!(total, Decimal::new(400, 0));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn guarded_collection_terminals_use_their_own_demand() {
        let orders = sample_orders();
        let guard = Guard::new().with(OrderPolicy);
        let low = Ctx::default();

        let classified = || (&orders).guarded(&guard, &low).select(|o| o.budget);
        assert_eq!(classified().count().run().unwrap(), 2);
        assert!(classified().exists().run().unwrap());
        assert!(matches!(
            classified().all().run(),
            Err(GuardedError::Denied(ref denial)) if denial.field == "budget"
        ));

        let signed = vec![1_i64];
        assert!(matches!(
            (&signed)
                .guarded(&guard, &low)
                .select(|value| *value / 0)
                .all()
                .run(),
            Err(GuardedError::Source(EvalError::DivisionByZero))
        ));
    }

    #[test]
    fn group_members_are_authorized_even_when_only_keys_or_counts_survive() {
        let orders = sample_orders();
        let guard = Guard::new().with(OrderPolicy);
        let low = Ctx::default();
        let finance = Ctx {
            allow_budget: true,
            ..Ctx::default()
        };
        let grouped = Order::plan()
            .group_by(|o| o.region)
            .select(|g| (g.key, g.sum(|o| o.budget / Decimal::ZERO)));
        let keys = grouped.clone().select(|r| r.0);
        let denied = || (&orders).guarded(&guard, &low);
        assert!(matches!(
            denied().apply(&grouped).count().run(),
            Err(GuardedError::Denied(d)) if d.field == "budget" && d.usage == ColumnUsage::Project
        ));
        assert!(matches!(
            denied().apply(&keys).all().run(),
            Err(GuardedError::Denied(d)) if d.field == "budget"
        ));
        assert_eq!(low.order_audits.load(Ordering::SeqCst), 0);
        assert!(matches!(
            (&orders).guarded(&guard, &finance).apply(&keys).count().run(),
            Err(GuardedError::Source(EvalError::DivisionByZero))
        ));
        assert_eq!(finance.order_audits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn scalar_cardinality_authorizes_checked_projections() {
        let orders = sample_orders();
        let guard = Guard::new().with(OrderPolicy);
        let low = Ctx::default();
        let finance = Ctx {
            allow_budget: true,
            ..Ctx::default()
        };
        let checked = Order::plan().select(|o| (o.budget / Decimal::new(0, 0), o.customer_note));
        let guarded = || (&orders).guarded(&guard, &low).apply(&checked);
        let projected_budget = |denial: Denied| {
            assert_eq!(
                (denial.field.as_str(), denial.usage),
                ("budget", ColumnUsage::Project)
            );
        };
        projected_budget(
            guard
                .check_demand(&checked, GuardDemand::ScalarAggregate, &low)
                .unwrap_err(),
        );
        assert!(matches!(
            guarded().count().run(),
            Err(GuardedError::Denied(d)) if d.field == "budget"
        ));
        assert!(matches!(
            guarded().exists().run(),
            Err(GuardedError::Denied(d)) if d.field == "budget"
        ));
        assert!(matches!(
            (&orders).guarded(&guard, &finance).apply(&checked).count().run(),
            Err(GuardedError::Source(EvalError::DivisionByZero))
        ));
        assert_eq!(finance.order_audits.load(Ordering::SeqCst), 1);

        let invocations = Arc::new(AtomicUsize::new(0));
        let bounded = || {
            AsyncMockSource {
                rows: orders.clone(),
                invocations: Arc::clone(&invocations),
            }
            .guarded(&guard, &low)
            .apply(&checked)
        };
        assert!(matches!(
            block_on_ready(bounded().is_unique().into_future()),
            Err(GuardedError::Denied(d)) if d.field == "budget"
        ));
        assert!(matches!(
            block_on_ready(bounded().at_least(1).into_future()),
            Err(GuardedError::Denied(d)) if d.field == "budget"
        ));
        assert_eq!(invocations.load(Ordering::SeqCst), 0);
        assert!(block_on_ready(bounded().at_least(0).into_future()).unwrap());
        assert_eq!(invocations.load(Ordering::SeqCst), 1);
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
            .all()
            .run()
            .unwrap();
        assert_eq!(public_rows.len(), 3);
        assert_eq!(low.order_audits.load(Ordering::SeqCst), 0);
        assert_eq!(low.line_audits.load(Ordering::SeqCst), 0);

        // 2. Projecting classified right-side `unit_cost` is denied by `line_guard`:
        let err_right = (&orders)
            .join((&lines).on(|o, l| o.id == l.order_id))
            .select(|o, l| (o.id, l.unit_cost))
            .guarded(&joined_guard, &low)
            .all()
            .run()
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
            .all()
            .run()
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
            .run()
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
            .run()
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
            .all()
            .run()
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

    #[test]
    fn permit_unifies_sealed_row_scope_and_erased_column_guard() {
        let orders = sample_orders();
        let guard = Guard::new().with(OrderPolicy).with(Mask);
        let budget_col = Order::schema()
            .columns
            .iter()
            .find(|c| c.path == ["budget"])
            .unwrap();
        let id_col = Order::schema()
            .columns
            .iter()
            .find(|c| c.path == ["id"])
            .unwrap();

        let unrestricted: Permit<Order> = Permit::unrestricted();
        assert!(unrestricted.is_column_allowed(budget_col, ColumnUsage::Project));
        assert_eq!(
            unrestricted.present(budget_col, &Scalar::Decimal(Decimal::new(15050, 2))),
            "150.5"
        );

        let deny_all_classified: Permit<Order> = Permit::from_guard(Guard::<Ctx>::new(), Ctx::default());
        assert!(!deny_all_classified.is_column_allowed(budget_col, ColumnUsage::Project));
        assert!(deny_all_classified.is_column_allowed(id_col, ColumnUsage::Project));

        let finance_permit = Permit::new(
            Order::filter(|o| o.region == "NA"),
            guard,
            Ctx {
                allow_budget: true,
                ..Ctx::default()
            },
        );
        assert!(finance_permit.is_column_allowed(budget_col, ColumnUsage::Project));
        assert!(!finance_permit.is_column_allowed(
            Order::schema()
                .columns
                .iter()
                .find(|c| c.path == ["customer_note"])
                .unwrap(),
            ColumnUsage::Project,
        ));
        assert_eq!(
            finance_permit.present(budget_col, &Scalar::Decimal(Decimal::new(15050, 2))),
            "0"
        );

        // Narrowed permit cannot escape NA row scope even with `.or(...)`:
        let narrowed = finance_permit.and_filter(&Order::filter(|o| o.id == 1));
        let rows = (&orders)
            .permit(&narrowed)
            .query(|o| o.id == 2)
            .or(|o| o.region == "EU")
            .select(|o| o.id)
            .all()
            .run()
            .unwrap();
        assert!(rows.is_empty());

        let sum = (&orders)
            .permit(&finance_permit)
            .sum(|o| o.budget)
            .run()
            .unwrap();
        assert_eq!(sum, Decimal::new(15050, 2));

        let denied = (&orders)
            .permit(&finance_permit)
            .select(|o| o.customer_note)
            .all()
            .run()
            .unwrap_err();
        assert!(matches!(
            denied,
            GuardedError::Denied(ref d) if d.field == "customer_note" && d.usage == ColumnUsage::Project
        ));

        let is_one = (&orders)
            .permit(&finance_permit)
            .is_unique()
            .run()
            .unwrap();
        assert!(is_one);

        // Async Permitted short-circuits with ZERO invocations on denied column and enforces row scope:
        let calls = Arc::new(AtomicUsize::new(0));
        let denied_async = Permitted::new(
            AsyncMockSource {
                rows: orders.clone(),
                invocations: Arc::clone(&calls),
            },
            finance_permit.clone(),
        );
        let err = block_on_ready(denied_async.select(|o| o.customer_note).all().into_future())
            .unwrap_err();
        assert!(matches!(
            err,
            GuardedError::Denied(ref d) if d.field == "customer_note" && d.usage == ColumnUsage::Project
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let allowed_async = Permitted::new(
            AsyncMockSource {
                rows: orders,
                invocations: Arc::clone(&calls),
            },
            finance_permit,
        );
        let async_sum = block_on_ready(allowed_async.sum(|o| o.budget).into_future()).unwrap();
        assert_eq!(async_sum, Decimal::new(15050, 2));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
