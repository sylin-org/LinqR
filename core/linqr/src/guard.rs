//! Check column use and enforce sealed row capabilities in a LinqR plan before it runs.
//!
//! [`Guard`] combines application policies for the columns a terminal needs.
//! [`Guarded`] and [`Permitted`] share one [`Restricted`] execution wrapper so column-usage
//! checks, audit hooks, and mandatory row scopes apply uniformly across every terminal and join.

use crate::cardinality::Cardinality;
use crate::collections::MemSource;
use crate::entity::{ColumnDef, FromRow, Schema};
#[cfg(feature = "policy")]
use crate::exec::AuditOp;
use crate::exec::{
    AllOp, CollectOp, GuardedFamily, OneOp, QuestionAsync, QuestionSync, SeekOp,
};
use crate::ir::{
    AggregateOp, FieldId, Filter, LogicalPlan, Plan, Projected, ProjectionAccess, RecordedTouch,
    Scalar, WholeRow,
};
use crate::join::{
    BindInput, Bound, InputPlan, JoinBackend, JoinLeaves, JoinSource, JoinStart, Joined,
    LeafPermitChecker, Pair, QueryInput,
};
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

pub use crate::ir::ColumnUsage;
pub use crate::ScalarPresenter;
pub use linqr_macros::guard;

/// Terminal demand shape inspected by [`Guard::check_demand`] and [`Permit::check_demand`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardDemand {
    /// Output rows or projected column values leave the query (`all`, `one`, `collect`, `rows`).
    Rows,
    /// Only row cardinality or existence leaves the query (`count`, `exists`, `at_least`, `is_unique`).
    /// Only output expressions that can fail are treated as projected.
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

impl Denied {
    pub(crate) fn into_eval_error(self) -> crate::ir::EvalError {
        crate::ir::EvalError::AccessDenied {
            field: self.field,
            usage: self.usage,
            reason: self.reason,
        }
    }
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
    use crate::entity::{Field, NotAColumn, OptionalField, QProxy};
    use crate::join::{NullableRow, Pair};
    use crate::Queryable;

    pub trait GuardScope<E: Queryable> {}
    impl<E: Queryable> GuardScope<E> for super::AnyEntity {}
    impl<E: Queryable> GuardScope<E> for super::Entity<E> {}
    impl<E> GuardScope<NullableRow<E>> for super::Entity<E>
    where
        E: Queryable + OptionalField,
        E::OptProxy: QProxy,
    {
    }

    pub trait PairSlotScope<E: Queryable> {}
    impl<E: Queryable + Field<Leaf = NotAColumn>> PairSlotScope<E> for E {}
    impl<E> PairSlotScope<NullableRow<E>> for E
    where
        E: Queryable + OptionalField + Field<Leaf = NotAColumn>,
        E::OptProxy: QProxy,
    {
    }
    impl<L1, R1, L2, R2> PairSlotScope<Pair<L1, R1>> for Pair<L2, R2>
    where
        L1: Queryable,
        R1: Queryable,
        L2: PairSlotScope<L1>,
        R2: PairSlotScope<R1>,
    {
    }

    impl<L1, R1, L2, R2> GuardScope<Pair<L1, R1>> for Pair<L2, R2>
    where
        L1: Queryable,
        R1: Queryable,
        L2: PairSlotScope<L1>,
        R2: PairSlotScope<R1>,
    {
    }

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
        bound_schema: Option<&'static Schema>,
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
            Self::Leaf {
                bound_schema,
                contributors,
            } => Self::Leaf {
                bound_schema: *bound_schema,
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
    fn leaf(bound_schema: Option<&'static Schema>) -> Self {
        Self::Leaf {
            bound_schema,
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

    fn contributors_for_schema(
        &self,
        target: &'static Schema,
    ) -> Option<&[Arc<dyn GuardContributor<Ctx> + Send + Sync>]> {
        match self {
            Self::Leaf {
                bound_schema: None,
                contributors,
            } => Some(contributors.as_slice()),
            Self::Leaf {
                bound_schema: Some(s),
                contributors,
            } => (*s == target || (s.entity == target.entity && s.columns.len() == target.columns.len()))
                .then_some(contributors.as_slice()),
            Self::Joined {
                left_schema,
                right_schema,
                left,
                right,
                ..
            } => {
                if *left_schema == target {
                    return left.contributors_for_schema(target);
                }
                if *right_schema == target {
                    return right.contributors_for_schema(target);
                }
                left.contributors_for_schema(target)
                    .or_else(|| right.contributors_for_schema(target))
            }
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
            Self::Leaf { contributors, .. } => {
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
            Self::Leaf { contributors, .. } => {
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

    fn allowed_touch(
        &self,
        plan_schema: &'static Schema,
        touch: RecordedTouch,
        context: &Ctx,
    ) -> Result<(), Denied> {
        match touch {
            RecordedTouch::Local(id, usage) => self.allowed_field(id, plan_schema, usage, context),
            RecordedTouch::Schema(target, id, usage) => {
                let contributors = self.contributors_for_schema(target).unwrap_or(&[]);
                Self::allowed_column(contributors, target.col(FieldId(id)), usage, context)
            }
        }
    }

    fn access_touch(&self, plan_schema: &'static Schema, touch: RecordedTouch, context: &Ctx) {
        match touch {
            RecordedTouch::Local(id, usage) => self.access_field(id, plan_schema, usage, context),
            RecordedTouch::Schema(target, id, usage) => {
                if let Some(contributors) = self.contributors_for_schema(target) {
                    Self::access_column(contributors, target.col(FieldId(id)), usage, context);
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
            Self::Leaf { contributors, .. } => (contributors.as_slice(), None),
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
            policy: Arc::new(GuardPolicy::leaf(None)),
            _target: PhantomData,
        }
    }

    /// Creates a typed single-entity guard over `E` that can be composed with other entity guards
    /// via [`Guard::join`].
    pub fn for_entity<E: Queryable>() -> Guard<Ctx, Entity<E>> {
        Guard {
            policy: Arc::new(GuardPolicy::leaf(Some(E::schema()))),
            _target: PhantomData,
        }
    }

    /// Attaches a contributor to this guard.
    pub fn with(mut self, contributor: impl GuardContributor<Ctx> + Send + Sync + 'static) -> Self {
        if let GuardPolicy::Leaf { contributors, .. } = Arc::make_mut(&mut self.policy) {
            contributors.push(Arc::new(contributor));
        }
        self
    }

    /// Specializes a schema-agnostic guard to a specific entity `E` for multi-relation composition.
    pub fn into_entity<E: Queryable>(mut self) -> Guard<Ctx, Entity<E>> {
        if let GuardPolicy::Leaf { bound_schema, .. } = Arc::make_mut(&mut self.policy) {
            *bound_schema = Some(E::schema());
        }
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
        if let GuardPolicy::Leaf { contributors, .. } = Arc::make_mut(&mut self.policy) {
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
        extra_touches: &[RecordedTouch],
        context: &Ctx,
    ) -> Result<(), Denied>
    where
        T: GuardScope<E>,
    {
        let plan_schema = plan.schema();
        let mut raw = Vec::with_capacity(extra_touches.len() + 8);
        for &t in extra_touches {
            match t {
                RecordedTouch::Schema(s, fid, u) if s == plan_schema => {
                    raw.push(RecordedTouch::Local(fid, u));
                }
                other => raw.push(other),
            }
        }
        plan.collect_plan_touches(projection, &mut raw);
        let touches: BTreeSet<RecordedTouch> = raw.into_iter().collect();

        for &touch in &touches {
            self.policy.allowed_touch(plan_schema, touch, context)?;
        }
        for touch in touches {
            self.policy.access_touch(plan_schema, touch, context);
        }
        Ok(())
    }

    fn check_single_field(
        &self,
        schema: &'static Schema,
        fid: u16,
        usage: ColumnUsage,
        context: &Ctx,
    ) -> Result<(), Denied> {
        let touch = RecordedTouch::Local(fid, usage);
        self.policy.allowed_touch(schema, touch, context)?;
        self.policy.access_touch(schema, touch, context);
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
// Unified zero-trust capability `Permit<T>` & single `Restricted<S, Auth>` shell
// ============================================================================

trait ErasedEntityGuard<T: Queryable>: Send + Sync {
    fn check_access(
        &self,
        plan: &LogicalPlan<T>,
        projection: ProjectionAccess<'_>,
        extra_touches: &[RecordedTouch],
    ) -> Result<(), Denied>;
    fn check_single_field(
        &self,
        schema: &'static Schema,
        fid: u16,
        usage: ColumnUsage,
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
        extra_touches: &[RecordedTouch],
    ) -> Result<(), Denied> {
        self.guard
            .check_access(plan, projection, extra_touches, &self.context)
    }

    fn check_single_field(
        &self,
        schema: &'static Schema,
        fid: u16,
        usage: ColumnUsage,
    ) -> Result<(), Denied> {
        self.guard
            .check_single_field(schema, fid, usage, &self.context)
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
        extra_touches: &[RecordedTouch],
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

    /// Prepends this permit's sealed mandatory row scope ahead of stage 0 of `plan`.
    #[doc(hidden)]
    pub fn __scope_plan<Out, M>(&self, plan: &Plan<T, Out, M>) -> Plan<T, Out, M> {
        Plan::from_logical(crate::scoped::prepend_scope_logical(&self.row_scope, plan))
    }

    /// Returns an erased per-column checker for multi-relation join/semi-join execution.
    #[doc(hidden)]
    pub fn __leaf_column_checker(&self) -> Option<LeafPermitChecker> {
        let guard = Arc::clone(self.column_guard.as_ref()?);
        Some(Arc::new(move |schema, fid, usage| {
            guard
                .check_single_field(schema, fid, usage)
                .map_err(Denied::into_eval_error)
        }))
    }
}

/// Internal capability contract unifying [`Guarded`] (borrowed column guard) and [`Permitted`]
/// (owned [`Permit`] with sealed mandatory row scope) onto one [`Restricted`] execution engine.
#[doc(hidden)]
pub trait GuardAuth<E: Queryable> {
    fn authorize(
        &self,
        plan: &LogicalPlan<E>,
        projection: ProjectionAccess<'_>,
    ) -> Result<(), Denied>;

    fn scope_plan(&self, plan: &LogicalPlan<E>) -> LogicalPlan<E> {
        plan.clone()
    }

    fn scope_plan_ops(
        &self,
        plan: &LogicalPlan<E>,
        ops: &[AggregateOp],
    ) -> (LogicalPlan<E>, Vec<AggregateOp>) {
        (plan.clone(), ops.to_vec())
    }
}

#[doc(hidden)]
pub struct PermitAuth<E: Queryable> {
    permit: Permit<E>,
    extra_touches: Vec<RecordedTouch>,
}

impl<E: Queryable> Clone for PermitAuth<E> {
    fn clone(&self) -> Self {
        Self {
            permit: self.permit.clone(),
            extra_touches: self.extra_touches.clone(),
        }
    }
}

impl<E: Queryable> GuardAuth<E> for PermitAuth<E> {
    fn authorize(
        &self,
        plan: &LogicalPlan<E>,
        projection: ProjectionAccess<'_>,
    ) -> Result<(), Denied> {
        self.permit
            .check_access(plan, projection, &self.extra_touches)
    }

    fn scope_plan(&self, plan: &LogicalPlan<E>) -> LogicalPlan<E> {
        crate::scoped::prepend_scope_logical(self.permit.__sealed_row_scope(), plan)
    }

    fn scope_plan_ops(
        &self,
        plan: &LogicalPlan<E>,
        ops: &[AggregateOp],
    ) -> (LogicalPlan<E>, Vec<AggregateOp>) {
        crate::scoped::prepend_scope_logical_ops(self.permit.__sealed_row_scope(), plan, ops)
    }
}

#[doc(hidden)]
pub struct BorrowedGuard<'g, Ctx, T = AnyEntity> {
    guard: &'g Guard<Ctx, T>,
    context: &'g Ctx,
    extra_touches: Vec<RecordedTouch>,
}

impl<Ctx, T> Clone for BorrowedGuard<'_, Ctx, T> {
    fn clone(&self) -> Self {
        Self {
            guard: self.guard,
            context: self.context,
            extra_touches: self.extra_touches.clone(),
        }
    }
}

impl<E: Queryable, Ctx, T: GuardScope<E>> GuardAuth<E> for BorrowedGuard<'_, Ctx, T> {
    fn authorize(
        &self,
        plan: &LogicalPlan<E>,
        projection: ProjectionAccess<'_>,
    ) -> Result<(), Denied> {
        self.guard
            .check_access(plan, projection, &self.extra_touches, self.context)
    }
}

/// Single capability-restricted source wrapper powering both [`Guarded`] and [`Permitted`].
pub struct Restricted<S: LinqSource, Auth> {
    source: S,
    auth: Auth,
}

impl<S: LinqSource + Clone, Auth: Clone> Clone for Restricted<S, Auth> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            auth: self.auth.clone(),
        }
    }
}

/// Wraps any [`LinqSource`] with a unified [`Permit`], sealing both the row scope ahead of stage 0
/// and column-level authorization across query execution terminals and joins.
pub type Permitted<S> = Restricted<S, PermitAuth<<S as LinqSource>::Entity>>;

/// Wraps any [`LinqSource`] so every query checks [`Guard::check_demand`] and fires `on_access`
/// audit hooks before execution.
pub type Guarded<'g, S, Ctx, T = AnyEntity> = Restricted<S, BorrowedGuard<'g, Ctx, T>>;

impl<S: LinqSource> Permitted<S> {
    pub fn new(source: S, permit: Permit<S::Entity>) -> Self {
        let mut extra_touches = Vec::new();
        source.prior_touches(&mut extra_touches);
        Self {
            source,
            auth: PermitAuth {
                permit,
                extra_touches,
            },
        }
    }

    #[doc(hidden)]
    pub fn __into_permitted_parts(self) -> (S, Permit<S::Entity>, Vec<RecordedTouch>) {
        (self.source, self.auth.permit, self.auth.extra_touches)
    }

    #[doc(hidden)]
    pub fn __permitted_refs(&self) -> (&S, &Permit<S::Entity>, &[RecordedTouch]) {
        (&self.source, &self.auth.permit, &self.auth.extra_touches)
    }
}

/// Extension attaching a [`Permit`] to any in-memory [`MemSource`].
pub trait PermitSourceExt: MemSource {
    fn permit(self, permit: &Permit<Self::Entity>) -> Permitted<Self> {
        Permitted::new(self, permit.clone())
    }
}

impl<S: MemSource> PermitSourceExt for S {}

impl<S: JoinSource> JoinSource for Permitted<S> {
    type Backend = S::Backend;

    fn join_leaf(self, user_plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        let (inner, permit, touches) = self.__into_permitted_parts();
        inner.permitted_join_leaf(&permit, touches, user_plan)
    }
}

impl<S: JoinSource + Clone> JoinSource for &Permitted<S> {
    type Backend = S::Backend;

    fn join_leaf(self, user_plan: LogicalPlan<Self::Entity>) -> Self::Backend {
        self.clone().join_leaf(user_plan)
    }
}

impl<S: JoinSource + JoinStart> JoinStart for Permitted<S> {}
impl<S: JoinSource + JoinStart + Clone> JoinStart for &Permitted<S> {}

/// Extension attaching a [`Guard`] and caller context to any [`LinqSource`], [`Query`], or [`Joined`] query.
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

impl<S, Ctx, Scope> GuardSourceExt<Guard<Ctx, Scope>, Ctx> for S
where
    S: LinqSource,
    Scope: GuardScope<S::Entity>,
{
    type Output<'g>
        = Guarded<'g, Self, Ctx, Scope>
    where
        Self: 'g,
        Scope: 'g,
        Ctx: 'g;

    fn guarded<'g>(self, guard: &'g Guard<Ctx, Scope>, context: &'g Ctx) -> Self::Output<'g>
    where
        Self: 'g,
    {
        let mut extra_touches = Vec::new();
        self.prior_touches(&mut extra_touches);
        Restricted {
            source: self,
            auth: BorrowedGuard {
                guard,
                context,
                extra_touches,
            },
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

impl<S, Ctx, Scope> GuardSourceExt<Guard<Ctx, Scope>, Ctx> for Query<S, S::Entity, WholeRow, S>
where
    S: LinqSource,
    Scope: GuardScope<S::Entity>,
{
    type Output<'g>
        = Query<
        Guarded<'g, S, Ctx, Scope>,
        S::Entity,
        WholeRow,
        GuardedJoinedInput<Guarded<'g, S, Ctx, Scope>>,
    >
    where
        Self: 'g,
        Scope: 'g,
        Ctx: 'g;

    fn guarded<'g>(self, guard: &'g Guard<Ctx, Scope>, context: &'g Ctx) -> Self::Output<'g>
    where
        Self: 'g,
    {
        let (source, plan) = self.into_parts();
        let mut extra_touches = Vec::new();
        source.prior_touches(&mut extra_touches);
        let guarded = Restricted {
            source,
            auth: BorrowedGuard {
                guard,
                context,
                extra_touches,
            },
        };
        Query::from_input(GuardedJoinedInput(guarded), plan)
    }
}

impl<S, Out, M, P, H, Ctx, Scope> GuardSourceExt<Guard<Ctx, Scope>, Ctx>
    for Query<S, Out, M, Bound<P, H>>
where
    S: LinqSource,
    P: InputPlan + BindInput<H, Source = S>,
    Scope: GuardScope<S::Entity>,
{
    type Output<'g>
        = Query<
        Guarded<'g, S, Ctx, Scope>,
        Out,
        M,
        GuardedJoinedInput<Guarded<'g, S, Ctx, Scope>>,
    >
    where
        Self: 'g,
        Scope: 'g,
        Ctx: 'g;

    fn guarded<'g>(self, guard: &'g Guard<Ctx, Scope>, context: &'g Ctx) -> Self::Output<'g>
    where
        Self: 'g,
    {
        // Collect all logical branch and semi-join touches BEFORE `into_parts()` lowers `Bound<P, H>`!
        let mut extra_touches = Vec::new();
        self.collect_bound_input_touches(&mut extra_touches);
        let (source, plan) = self.into_parts();
        source.prior_touches(&mut extra_touches);
        let guarded = Restricted {
            source,
            auth: BorrowedGuard {
                guard,
                context,
                extra_touches,
            },
        };
        Query::from_input(GuardedJoinedInput(guarded), plan)
    }
}

impl<B, Shape, const N: usize, Ps, H, Ctx, Scope> GuardSourceExt<Guard<Ctx, Scope>, Ctx>
    for Joined<B, Shape, N, Ps, H>
where
    B: JoinBackend,
    Shape: Queryable,
    Ps: JoinLeaves<H, Backend = B>,
    Scope: GuardScope<Shape>,
{
    type Output<'g>
        = Guarded<'g, B::Source<Shape>, Ctx, Scope>
    where
        Self: 'g,
        Scope: 'g,
        Ctx: 'g;

    fn guarded<'g>(self, guard: &'g Guard<Ctx, Scope>, context: &'g Ctx) -> Self::Output<'g>
    where
        Self: 'g,
    {
        let mut extra_touches = Vec::new();
        self.plan().collect_touches(&mut extra_touches);
        let source = self.into_joined_source();
        source.prior_touches(&mut extra_touches);
        Restricted {
            source,
            auth: BorrowedGuard {
                guard,
                context,
                extra_touches,
            },
        }
    }
}

// ============================================================================
// Single execution implementation for `Restricted<S, Auth>` (`Guarded` & `Permitted`)
// ============================================================================

impl<S: LinqSource, Auth> LinqSource for Restricted<S, Auth> {
    type Entity = S::Entity;
    type Family = GuardedFamily<S::Family>;

    fn prior_touches(&self, out: &mut Vec<RecordedTouch>) {
        self.source.prior_touches(out);
    }
}

impl<S: LinqSource + Clone, Auth: Clone> LinqSource for &Restricted<S, Auth> {
    type Entity = S::Entity;
    type Family = GuardedFamily<S::Family>;

    fn prior_touches(&self, out: &mut Vec<RecordedTouch>) {
        self.source.prior_touches(out);
    }
}

impl<S: Executor, Auth: GuardAuth<S::Entity>> Executor for Restricted<S, Auth> {
    type Error = GuardedError<S::Error>;

    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<S::Entity>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error> {
        self.auth.authorize(plan, ProjectionAccess::Rows)?;
        let scoped = self.auth.scope_plan(plan);
        self.source
            .exec_fetch(&scoped, fetch)
            .map_err(GuardedError::Source)
    }

    fn exec_count(&self, plan: &LogicalPlan<S::Entity>) -> Result<usize, Self::Error> {
        self.auth.authorize(plan, ProjectionAccess::Cardinality)?;
        let scoped = self.auth.scope_plan(plan);
        self.source.exec_count(&scoped).map_err(GuardedError::Source)
    }

    fn exec_exists(&self, plan: &LogicalPlan<S::Entity>) -> Result<bool, Self::Error> {
        self.auth.authorize(plan, ProjectionAccess::Cardinality)?;
        let scoped = self.auth.scope_plan(plan);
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
        self.auth.authorize(plan, projection)?;
        let scoped = self.auth.scope_plan(plan);
        self.source
            .exec_cardinality(&scoped, question)
            .map_err(GuardedError::Source)
    }

    fn exec_aggregate<Out: FromRow>(
        &self,
        plan: &LogicalPlan<S::Entity>,
        ops: &[AggregateOp],
    ) -> Result<Out, Self::Error> {
        self.auth
            .authorize(plan, ProjectionAccess::Measures(ops))?;
        let (scoped, mapped_ops) = self.auth.scope_plan_ops(plan, ops);
        self.source
            .exec_aggregate(&scoped, &mapped_ops)
            .map_err(GuardedError::Source)
    }
}

impl<S: AsyncExecutor, Auth: GuardAuth<S::Entity>> AsyncExecutor for Restricted<S, Auth> {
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
        if let Err(denied) = self.auth.authorize(&plan, ProjectionAccess::Rows) {
            return GuardedAsyncFuture::Denied(Some(denied));
        }
        let scoped = self.auth.scope_plan(&plan);
        GuardedAsyncFuture::Running(self.source.fetch_async::<Out>(scoped, fetch))
    }

    fn count_async(self, plan: LogicalPlan<S::Entity>) -> Self::CountFuture {
        if let Err(denied) = self.auth.authorize(&plan, ProjectionAccess::Cardinality) {
            return GuardedAsyncFuture::Denied(Some(denied));
        }
        let scoped = self.auth.scope_plan(&plan);
        GuardedAsyncFuture::Running(self.source.count_async(scoped))
    }

    fn exists_async(self, plan: LogicalPlan<S::Entity>) -> Self::BoolFuture {
        if let Err(denied) = self.auth.authorize(&plan, ProjectionAccess::Cardinality) {
            return GuardedAsyncFuture::Denied(Some(denied));
        }
        let scoped = self.auth.scope_plan(&plan);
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
        if let Err(denied) = self.auth.authorize(&plan, projection) {
            return GuardedAsyncFuture::Denied(Some(denied));
        }
        let scoped = self.auth.scope_plan(&plan);
        GuardedAsyncFuture::Running(self.source.cardinality_async(scoped, question))
    }

    fn aggregate_async<Out: FromRow>(
        self,
        plan: LogicalPlan<S::Entity>,
        ops: Vec<AggregateOp>,
    ) -> Self::AggregateFuture<Out> {
        if let Err(denied) = self.auth.authorize(&plan, ProjectionAccess::Measures(&ops)) {
            return GuardedAsyncFuture::Denied(Some(denied));
        }
        let (scoped, mapped_ops) = self.auth.scope_plan_ops(&plan, &ops);
        GuardedAsyncFuture::Running(self.source.aggregate_async::<Out>(scoped, mapped_ops))
    }
}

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

macro_rules! impl_restricted_simple_question {
    ($(impl[$($g:tt)*] $op:ty => |$this:ident| $proj:expr;)+) => {$(
        impl<S, Mon, F, Auth, $($g)*>
            QuestionSync<Restricted<S, Auth>, Mon, GuardedFamily<F>> for $op
        where
            S: LinqSource<Family = F>,
            Auth: GuardAuth<S::Entity>,
            Self: QuestionSync<S, Mon, F>,
        {
            type Item = <Self as QuestionSync<S, Mon, F>>::Item;
            type Output = <Self as QuestionSync<S, Mon, F>>::Output;
            type Error = GuardedError<<Self as QuestionSync<S, Mon, F>>::Error>;

            fn answer_sync(
                self,
                source: Restricted<S, Auth>,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Result<(Self::Output, RunReport), Self::Error>
            where
                Mon: Observe<Self::Item>,
            {
                let $this = &self;
                if let Err(denied) = source.auth.authorize(&plan, $proj) {
                    let err = GuardedError::Denied(denied);
                    fail_monitor::<Self::Item, _, _>(monitor, &err);
                    return Err(err);
                }
                let scoped = source.auth.scope_plan(&plan);
                self.answer_sync(source.source, scoped, monitor)
                    .map_err(GuardedError::Source)
            }
        }

        impl<S, Mon, F, Auth, $($g)*>
            QuestionAsync<Restricted<S, Auth>, Mon, GuardedFamily<F>> for $op
        where
            S: LinqSource<Family = F>,
            Auth: GuardAuth<S::Entity>,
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
                source: Restricted<S, Auth>,
                plan: LogicalPlan<S::Entity>,
                monitor: Mon,
            ) -> Self::Fut
            where
                Mon: Observe<Self::Item>,
            {
                let $this = &self;
                if let Err(denied) = source.auth.authorize(&plan, $proj) {
                    let err = GuardedError::Denied(denied);
                    fail_monitor::<Self::Item, _, _>(monitor, &err);
                    return GuardedExecFuture::Denied(Some(err));
                }
                let scoped = source.auth.scope_plan(&plan);
                GuardedExecFuture::Running(self.answer_async(source.source, scoped, monitor))
            }
        }
    )+};
}

impl_restricted_simple_question! {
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

impl<S, Out, Mon, F, Auth> QuestionSync<Restricted<S, Auth>, Mon, GuardedFamily<F>>
    for Measures<Out>
where
    S: LinqSource<Family = F>,
    Auth: GuardAuth<S::Entity>,
    Self: QuestionSync<S, Mon, F>,
{
    type Item = <Self as QuestionSync<S, Mon, F>>::Item;
    type Output = <Self as QuestionSync<S, Mon, F>>::Output;
    type Error = GuardedError<<Self as QuestionSync<S, Mon, F>>::Error>;

    fn answer_sync(
        self,
        source: Restricted<S, Auth>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>,
    {
        if let Err(denied) = source
            .auth
            .authorize(&plan, ProjectionAccess::Measures(self.ops()))
        {
            let err = GuardedError::Denied(denied);
            fail_monitor::<Self::Item, _, _>(monitor, &err);
            return Err(err);
        }
        let (scoped, mapped_ops) = source.auth.scope_plan_ops(&plan, self.ops());
        Measures::<Out>::new(mapped_ops)
            .answer_sync(source.source, scoped, monitor)
            .map_err(GuardedError::Source)
    }
}

impl<S, Out, Mon, F, Auth> QuestionAsync<Restricted<S, Auth>, Mon, GuardedFamily<F>>
    for Measures<Out>
where
    S: LinqSource<Family = F>,
    Auth: GuardAuth<S::Entity>,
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
        source: Restricted<S, Auth>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        if let Err(denied) = source
            .auth
            .authorize(&plan, ProjectionAccess::Measures(self.ops()))
        {
            let err = GuardedError::Denied(denied);
            fail_monitor::<Self::Item, _, _>(monitor, &err);
            return GuardedExecFuture::Denied(Some(err));
        }
        let (scoped, mapped_ops) = source.auth.scope_plan_ops(&plan, self.ops());
        GuardedExecFuture::Running(
            Measures::<Out>::new(mapped_ops).answer_async(source.source, scoped, monitor),
        )
    }
}

impl<S, Out, Mon, F, Auth> QuestionSync<Restricted<S, Auth>, Mon, GuardedFamily<F>> for SeekOp<Out>
where
    S: LinqSource<Family = F>,
    Auth: GuardAuth<S::Entity>,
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
        source: Restricted<S, Auth>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>,
    {
        let typed_plan = Plan::<S::Entity, Out, Projected>::from_logical(plan.clone());
        if let Ok(prepared) = typed_plan.prepare_seek(self.cursor(), self.limit()) {
            let exec_plan = prepared.into_logical_plan();
            if let Err(denied) = source.auth.authorize(&exec_plan, ProjectionAccess::Rows) {
                let err = SeekError::Source(GuardedError::Denied(denied));
                fail_monitor::<Self::Item, _, _>(monitor, &err);
                return Err(err);
            }
        }
        let scoped = source.auth.scope_plan(&plan);
        self.answer_sync(source.source, scoped, monitor)
            .map_err(SeekErrorExt::into_guarded)
    }
}

impl<S, Out, Mon, F, Auth> QuestionAsync<Restricted<S, Auth>, Mon, GuardedFamily<F>> for SeekOp<Out>
where
    S: LinqSource<Family = F>,
    Auth: GuardAuth<S::Entity>,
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
        source: Restricted<S, Auth>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        let typed_plan = Plan::<S::Entity, Out, Projected>::from_logical(plan.clone());
        if let Ok(prepared) = typed_plan.prepare_seek(self.cursor(), self.limit()) {
            let exec_plan = prepared.into_logical_plan();
            if let Err(denied) = source.auth.authorize(&exec_plan, ProjectionAccess::Rows) {
                let err = SeekError::Source(GuardedError::Denied(denied));
                fail_monitor::<Self::Item, _, _>(monitor, &err);
                return GuardedSeekFuture::Denied(Some(err));
            }
        }
        let scoped = source.auth.scope_plan(&plan);
        GuardedSeekFuture::Running(self.answer_async(source.source, scoped, monitor))
    }
}

#[cfg(feature = "policy")]
impl<S, Mon, F, Auth> QuestionSync<Restricted<S, Auth>, Mon, GuardedFamily<F>>
    for AuditOp<S::Entity>
where
    S: LinqSource<Family = F>,
    Auth: GuardAuth<S::Entity>,
    Self: QuestionSync<S, Mon, F>,
{
    type Item = <Self as QuestionSync<S, Mon, F>>::Item;
    type Output = <Self as QuestionSync<S, Mon, F>>::Output;
    type Error = GuardedError<<Self as QuestionSync<S, Mon, F>>::Error>;

    fn answer_sync(
        self,
        source: Restricted<S, Auth>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>,
    {
        let combined =
            Plan::<S::Entity>::from_logical(plan.clone()).then(&self.policy().violating_filter());
        if let Err(denied) = source
            .auth
            .authorize(&combined.logical, ProjectionAccess::Rows)
        {
            let err = GuardedError::Denied(denied);
            fail_monitor::<Self::Item, _, _>(monitor, &err);
            return Err(err);
        }
        let scoped = source.auth.scope_plan(&plan);
        self.answer_sync(source.source, scoped, monitor)
            .map_err(GuardedError::Source)
    }
}

#[cfg(feature = "policy")]
impl<S, Mon, F, Auth> QuestionAsync<Restricted<S, Auth>, Mon, GuardedFamily<F>>
    for AuditOp<S::Entity>
where
    S: LinqSource<Family = F>,
    Auth: GuardAuth<S::Entity>,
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
        source: Restricted<S, Auth>,
        plan: LogicalPlan<S::Entity>,
        monitor: Mon,
    ) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        let combined =
            Plan::<S::Entity>::from_logical(plan.clone()).then(&self.policy().violating_filter());
        if let Err(denied) = source
            .auth
            .authorize(&combined.logical, ProjectionAccess::Rows)
        {
            let err = GuardedError::Denied(denied);
            fail_monitor::<Self::Item, _, _>(monitor, &err);
            return GuardedExecFuture::Denied(Some(err));
        }
        let scoped = source.auth.scope_plan(&plan);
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

impl<S, Out, Mode, Auth> RowSource<Out, Mode> for Restricted<S, Auth>
where
    S: RowSource<Out, Mode>,
    Auth: GuardAuth<S::Entity>,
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
        self.source.initial_facts(&self.auth.scope_plan(plan))
    }

    fn open_rows<'a>(self, plan: Plan<Self::Entity, Out, Mode>) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.open_rows_with_options(plan, true)
    }

    fn open_rows_with_options<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
        exact_output_total: bool,
    ) -> Self::OpenFuture<'a>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        if let Err(denied) = self.auth.authorize(&plan, ProjectionAccess::Rows) {
            return GuardedOpenFuture::Denied(Some(denied));
        }
        let scoped = Plan::from_logical(self.auth.scope_plan(&plan));
        GuardedOpenFuture::Opening(
            self.source
                .open_rows_with_options(scoped, exact_output_total),
        )
    }
}

impl<S, Out, Mode, Auth> SyncRowSource<Out, Mode> for Restricted<S, Auth>
where
    S: SyncRowSource<Out, Mode>,
    Auth: GuardAuth<S::Entity>,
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
        self.open_rows_sync_with_options(plan, true)
    }

    fn open_rows_sync_with_options<'a>(
        self,
        plan: Plan<Self::Entity, Out, Mode>,
        exact_output_total: bool,
    ) -> Result<(RunFacts, Self::Cursor<'a>), Self::Error>
    where
        Self: 'a,
        Out: 'a,
        Mode: 'a,
    {
        self.auth.authorize(&plan, ProjectionAccess::Rows)?;
        let scoped = Plan::from_logical(self.auth.scope_plan(&plan));
        let (facts, cursor) = self
            .source
            .open_rows_sync_with_options(scoped, exact_output_total)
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
    use crate::ir::{EvalError, LogicalStage};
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

        let id_sum = orders
            .clone()
            .guarded(&guard, &low)
            .sum(|o| o.id)
            .run()
            .unwrap();
        assert_eq!(id_sum, 3);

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
    fn guard_survives_pre_join_branches_semi_joins_left_joins_post_select_and_permitted_leaves() {
        let orders = sample_orders();
        let lines = sample_lines();

        let order_guard = Guard::for_entity::<Order>().with(OrderPolicy);
        let line_guard = Guard::for_entity::<LineItem>().with(LinePolicy);
        let joined_guard = order_guard.join(&line_guard);
        let any_guard = Guard::new().with(OrderPolicy).with(LinePolicy);
        let low = Ctx::default();

        // 1. P0.1: Pre-join branch filter on left OR right input MUST be caught identically to post-join filter!
        let pre_left = (&orders)
            .query(|o| o.customer_note.contains("VIP"))
            .inner_join(&lines, |o, l| o.id == l.order_id)
            .select(|o, l| (o.id, l.sku))
            .guarded(&joined_guard, &low)
            .all()
            .run();
        assert!(matches!(
            pre_left,
            Err(GuardedError::Denied(ref d)) if d.field == "customer_note" && d.usage == ColumnUsage::Filter
        ));

        let pre_right = (&orders)
            .left_join(
                (&lines).query(|l| l.unit_cost > Decimal::ZERO),
                |o, l| o.id == l.order_id,
            )
            .select(|o, l| (o.id, l.sku))
            .guarded(&joined_guard, &low)
            .all()
            .run();
        assert!(matches!(
            pre_right,
            Err(GuardedError::Denied(ref d)) if d.field == "unit_cost" && d.usage == ColumnUsage::Filter
        ));

        // 2. H2: Semi-join (`.has` / `.with`) right-branch and `on` touches MUST be caught!
        let semi_ok = (&orders)
            .has(
                (&lines).query(|l| l.price > Decimal::ZERO),
                |o, l| o.id == l.order_id,
            )
            .select(|o| o.id)
            .guarded(&any_guard, &low)
            .all()
            .run()
            .unwrap();
        assert!(!semi_ok.is_empty());

        let semi_denied = (&orders)
            .has(
                (&lines).query(|l| l.unit_cost > Decimal::ZERO),
                |o, l| o.id == l.order_id,
            )
            .select(|o| o.id)
            .guarded(&any_guard, &low)
            .all()
            .run();
        assert!(matches!(
            semi_denied,
            Err(GuardedError::Denied(ref d)) if d.field == "unit_cost" && d.usage == ColumnUsage::Filter
        ));

        // Even a single-entity `order_guard` rejects unpermitted classified columns on a semi-joined right table!
        let semi_single_guard = (&orders)
            .has(
                (&lines).query(|l| l.unit_cost > Decimal::ZERO),
                |o, l| o.id == l.order_id,
            )
            .select(|o| o.id)
            .guarded(&order_guard, &low)
            .all()
            .run();
        assert!(matches!(
            semi_single_guard,
            Err(GuardedError::Denied(ref d)) if d.field == "unit_cost"
        ));

        // 3. Post-select `.guarded(..)` on single-table in-memory query catches upstream filter!
        let post_select_denied = (&orders)
            .query(|o| o.customer_note.contains("VIP"))
            .select(|o| o.id)
            .guarded(&any_guard, &low)
            .all()
            .run();
        assert!(matches!(
            post_select_denied,
            Err(GuardedError::Denied(ref d)) if d.field == "customer_note" && d.usage == ColumnUsage::Filter
        ));

        // 4. `Permitted` leaves participate directly in `inner_join`, `left_join`, and `.has`!
        let na_order_permit = Permit::new(
            Order::filter(|o| o.region == "NA"),
            Guard::for_entity::<Order>().with(OrderPolicy),
            Ctx::default(),
        );
        let public_line_permit = Permit::new(
            LineItem::filter(|l| l.price >= Decimal::new(2000, 2)),
            Guard::for_entity::<LineItem>().with(LinePolicy),
            Ctx::default(),
        );

        let permitted_join = (&orders)
            .permit(&na_order_permit)
            .inner_join((&lines).permit(&public_line_permit), |o, l| o.id == l.order_id)
            .select(|o, l| (o.id, l.sku))
            .all()
            .run()
            .unwrap();
        assert_eq!(permitted_join, vec![(1, "WIDGET-PRO".to_string())]);

        // Projecting denied `l.unit_cost` across `Permitted` join leaves is rejected before row output!
        let permitted_join_denied = (&orders)
            .permit(&na_order_permit)
            .inner_join((&lines).permit(&public_line_permit), |o, l| o.id == l.order_id)
            .select(|o, l| (o.id, l.unit_cost))
            .all()
            .run();
        assert!(matches!(
            permitted_join_denied,
            Err(EvalError::AccessDenied { ref field, usage: ColumnUsage::Project, .. }) if field == "unit_cost"
        ));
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

        let base = Guard::new().with(OrderPolicy);
        assert_eq!(base.present(budget_col, &val, &low), "[REDACTED]");
        assert_eq!(base.present(budget_col, &val, &finance), "150.5");
        let masked = Guard::new().with(OrderPolicy).with(Mask);
        assert_eq!(masked.present(budget_col, &val, &finance), "0");
        let redacted = Guard::new().with(OrderPolicy).with(Redact);
        assert_eq!(redacted.present(budget_col, &val, &finance), "[REDACTED]");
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

        let deny_all_classified: Permit<Order> =
            Permit::from_guard(Guard::<Ctx>::new(), Ctx::default());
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
