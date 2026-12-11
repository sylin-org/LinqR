//! Contributor-driven access checks, demand-aware column permissions, flow source guards,
//! and veiled presentation for LinqR plans.

use linqr::cardinality::{Cardinality, CardinalitySource};
use linqr::collections::MemSource;
use linqr::entity::{ColumnDef, FromRow};
use linqr::ir::{EvalError, FieldId, Filter, LogicalPlan, LogicalStage, Projected, Scalar};
use linqr::query::{AsyncExecutor, Executor, Fetch, LinqSource, Query, Terminals};
use linqr::scoped::prepend_scope_plan;
use linqr::Queryable;
use std::collections::BTreeSet;
use std::future::Future;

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

pub struct Guard<Ctx> {
    contributors: Vec<Box<dyn GuardContributor<Ctx> + Send + Sync>>,
}

impl<Ctx> Default for Guard<Ctx> {
    fn default() -> Self {
        Self::new()
    }
}
impl<Ctx> Guard<Ctx> {
    pub fn new() -> Self {
        Self {
            contributors: Vec::new(),
        }
    }
    pub fn with(mut self, contributor: impl GuardContributor<Ctx> + Send + Sync + 'static) -> Self {
        self.contributors.push(Box::new(contributor));
        self
    }
}

impl<Ctx> Guard<Ctx> {
    fn allowed(&self, column: &ColumnDef, usage: ColumnUsage, context: &Ctx) -> Result<(), Denied> {
        let deny = |reason| Denied {
            field: column.path.join("."),
            usage,
            reason,
        };
        let mut permit = false;
        for contributor in &self.contributors {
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

    /// Inspects all explicit filter, sort, and projection references before row execution.
    /// A whole-row result implicitly projects every leaf.
    pub fn check<T: Queryable>(&self, plan: &LogicalPlan<T>, context: &Ctx) -> Result<(), Denied> {
        self.check_demand(plan, GuardDemand::Rows, context)
    }

    /// Demand-aware column access check. Under [`GuardDemand::ScalarAggregate`] (`count`, `exists`,
    /// `at_least`, `is_unique`), no column values leave the query, so unreferenced classified
    /// columns are not charged [`ColumnUsage::Project`].
    pub fn check_demand<T: Queryable>(
        &self,
        plan: &LogicalPlan<T>,
        demand: GuardDemand,
        context: &Ctx,
    ) -> Result<(), Denied> {
        self.check_demand_with_ops(plan, demand, &[], context)
    }

    /// Checks a whole-query aggregate request (`sum`, `min`, `max`, `avg`, `summarize`), charging
    /// [`ColumnUsage::Project`] for each referenced measure column while keeping unreferenced
    /// columns unprojected.
    pub fn check_aggregate<T: Queryable>(
        &self,
        plan: &LogicalPlan<T>,
        ops: &[linqr::ir::AggregateOp],
        context: &Ctx,
    ) -> Result<(), Denied> {
        self.check_demand_with_ops(plan, GuardDemand::ScalarAggregate, ops, context)
    }

    fn check_demand_with_ops<T: Queryable>(
        &self,
        plan: &LogicalPlan<T>,
        demand: GuardDemand,
        ops: &[linqr::ir::AggregateOp],
        context: &Ctx,
    ) -> Result<(), Denied> {
        let mut touches = BTreeSet::new();
        let arena = plan.arena();
        let group_specs: Vec<&linqr::ir::GroupSpec> = plan
            .stages()
            .iter()
            .filter_map(|s| match s {
                LogicalStage::Group(spec) => Some(spec),
                _ => None,
            })
            .collect();
        fn visit_resolved(
            arena: &linqr::ir::PlanArena,
            groups: &[&linqr::ir::GroupSpec],
            id: linqr::ir::ExprId,
            usage: ColumnUsage,
            touches: &mut BTreeSet<(u16, ColumnUsage)>,
        ) {
            use linqr::ir::{ExprNode, GroupSlot};
            match arena.node(id) {
                ExprNode::Field(fid) | ExprNode::InSet(fid, _) => {
                    touches.insert((fid.0, usage));
                }
                ExprNode::GroupSlot { generation, slot, .. } => {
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
                | ExprNode::StartsWith(x, _) => visit_resolved(arena, groups, *x, usage, touches),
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
        for stage in plan.stages() {
            match stage {
                LogicalStage::Filter(expr) => {
                    visit_resolved(arena, &group_specs, *expr, ColumnUsage::Filter, &mut touches);
                }
                LogicalStage::Sort(keys) => {
                    for key in keys {
                        visit_resolved(arena, &group_specs, key.expr, ColumnUsage::Sort, &mut touches);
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
                for id in 0..T::LEAVES {
                    touches.insert((id as u16, ColumnUsage::Project));
                }
            } else {
                for &expr in plan.projections() {
                    visit_resolved(arena, &group_specs, expr, ColumnUsage::Project, &mut touches);
                }
            }
        }
        for op in ops {
            if let Some(expr) = op.expr() {
                visit_resolved(arena, &group_specs, expr, ColumnUsage::Project, &mut touches);
            }
        }
        for &(id, usage) in &touches {
            self.allowed(plan.schema().col(FieldId(id)), usage, context)?;
        }
        for (id, usage) in touches {
            self.access(plan.schema().col(FieldId(id)), usage, context);
        }
        Ok(())
    }

    fn access(&self, column: &ColumnDef, usage: ColumnUsage, context: &Ctx) {
        for contributor in &self.contributors {
            contributor.on_access(column, usage, context);
        }
    }

    pub fn presenter<'a>(&'a self, context: &'a Ctx) -> impl ScalarPresenter + 'a {
        Presentation(self, context)
    }

    /// Applies the display or egress view granted to the context.
    pub fn present(&self, column: &ColumnDef, value: &Scalar, context: &Ctx) -> String {
        if self.allowed(column, ColumnUsage::Explain, context).is_err() {
            return "[REDACTED]".into();
        }
        self.access(column, ColumnUsage::Explain, context);
        self.contributors
            .iter()
            .find_map(|contributor| contributor.veil_scalar(column, value, context))
            .unwrap_or_else(|| value.display_human())
    }
}

struct Presentation<'a, Ctx>(&'a Guard<Ctx>, &'a Ctx);

impl<Ctx> ScalarPresenter for Presentation<'_, Ctx> {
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

/// Applies the `last4` or `email` mask declared in the column's guard note.
pub struct Mask;
impl<Ctx> GuardContributor<Ctx> for Mask {
    fn veil_scalar(&self, column: &ColumnDef, value: &Scalar, _context: &Ctx) -> Option<String> {
        let mode = column.note("guard", "veil")?;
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
// Flow-integrated `Guarded<'g, S, Ctx>` source contributor
// ============================================================================

/// Wraps any [`LinqSource`] so every query checks [`Guard::check_demand`] and fires `on_access`
/// audit hooks before execution, optionally prepending a sealed row scope ahead of stage 0.
pub struct Guarded<'g, S: LinqSource, Ctx> {
    source: S,
    guard: &'g Guard<Ctx>,
    context: &'g Ctx,
    mandatory_scope: Option<Filter<S::Entity>>,
}

impl<'g, S: LinqSource + Clone, Ctx> Clone for Guarded<'g, S, Ctx> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            guard: self.guard,
            context: self.context,
            mandatory_scope: self.mandatory_scope.clone(),
        }
    }
}

impl<'g, S: LinqSource, Ctx> Guarded<'g, S, Ctx> {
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
            Some(scope) => linqr::scoped::prepend_scope_logical(scope, user_plan),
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

/// Extension attaching a [`Guard`] and caller context to any [`LinqSource`].
pub trait GuardSourceExt: LinqSource {
    fn guarded<'g, Ctx>(self, guard: &'g Guard<Ctx>, context: &'g Ctx) -> Guarded<'g, Self, Ctx> {
        Guarded {
            source: self,
            guard,
            context,
            mandatory_scope: None,
        }
    }
}

impl<S: LinqSource> GuardSourceExt for S {}

impl<S: LinqSource, Ctx> LinqSource for Guarded<'_, S, Ctx> {
    type Entity = S::Entity;
}

impl<S: Executor, Ctx> Executor for Guarded<'_, S, Ctx> {
    type Error = GuardedError<S::Error>;

    fn fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<S::Entity>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error> {
        self.guard.check_demand(plan, GuardDemand::Rows, self.context)?;
        let effective = self.effective_plan(plan);
        self.source.fetch(&effective, fetch).map_err(GuardedError::Source)
    }

    fn count(&self, plan: &LogicalPlan<S::Entity>) -> Result<usize, Self::Error> {
        self.guard
            .check_demand(plan, GuardDemand::ScalarAggregate, self.context)?;
        let effective = self.effective_plan(plan);
        self.source.count(&effective).map_err(GuardedError::Source)
    }

    fn exists(&self, plan: &LogicalPlan<S::Entity>) -> Result<bool, Self::Error> {
        self.guard
            .check_demand(plan, GuardDemand::ScalarAggregate, self.context)?;
        let effective = self.effective_plan(plan);
        self.source.exists(&effective).map_err(GuardedError::Source)
    }
}

/// Polls an inner source future or immediately resolves an upfront [`Denied`] guard check.
pub enum GuardedFuture<F, T> {
    Denied(Option<Denied>),
    Running(F, std::marker::PhantomData<fn() -> T>),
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

impl<'g, S: AsyncExecutor, Ctx: Sync> AsyncExecutor for Guarded<'g, S, Ctx> {
    type Error = GuardedError<S::Error>;
    type FetchFuture<Out: FromRow> = GuardedFuture<S::FetchFuture<Out>, Vec<Out>>;

    fn fetch_async<Out: FromRow>(
        self,
        plan: LogicalPlan<S::Entity>,
        fetch: Fetch,
    ) -> Self::FetchFuture<Out> {
        if let Err(denied) = self.guard.check_demand(&plan, GuardDemand::Rows, self.context) {
            return GuardedFuture::Denied(Some(denied));
        }
        let effective = self.effective_plan(&plan);
        GuardedFuture::Running(
            self.source.fetch_async::<Out>(effective, fetch),
            std::marker::PhantomData,
        )
    }
}

impl<'g, S, E, Ctx: Sync> Terminals for Guarded<'g, S, Ctx>
where
    S: Terminals,
    S::Count: Future<Output = Result<usize, E>>,
    S::Exists: Future<Output = Result<bool, E>>,
{
    type Count = GuardedFuture<S::Count, usize>;
    type Exists = GuardedFuture<S::Exists, bool>;

    fn run_count(self, plan: LogicalPlan<S::Entity>) -> Self::Count {
        if let Err(denied) =
            self.guard
                .check_demand(&plan, GuardDemand::ScalarAggregate, self.context)
        {
            return GuardedFuture::Denied(Some(denied));
        }
        let effective = self.effective_plan(&plan);
        GuardedFuture::Running(self.source.run_count(effective), std::marker::PhantomData)
    }

    fn run_exists(self, plan: LogicalPlan<S::Entity>) -> Self::Exists {
        if let Err(denied) =
            self.guard
                .check_demand(&plan, GuardDemand::ScalarAggregate, self.context)
        {
            return GuardedFuture::Denied(Some(denied));
        }
        let effective = self.effective_plan(&plan);
        GuardedFuture::Running(self.source.run_exists(effective), std::marker::PhantomData)
    }
}

impl<'g, S, E, Ctx: Sync> CardinalitySource for Guarded<'g, S, Ctx>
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
        if let Err(denied) =
            self.guard
                .check_demand(&plan, GuardDemand::ScalarAggregate, self.context)
        {
            return GuardedFuture::Denied(Some(denied));
        }
        let effective = self.effective_plan(&plan);
        GuardedFuture::Running(
            self.source.run_cardinality(effective, question),
            std::marker::PhantomData,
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
        impl<'g, S: MemSource, Ctx> GuardedCollectionQuery<S::Item, EvalError>
            for Query<Guarded<'g, S, Ctx>, S::Entity, (), $mode>
        where
            S::Item: Send,
        {
            fn try_collect_vec(self) -> Result<Vec<S::Item>, GuardedError<EvalError>> {
                let (guarded, plan) = self.into_parts();
                guarded
                    .guard
                    .check_demand(&plan, GuardDemand::Rows, guarded.context)?;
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
                guarded
                    .guard
                    .check_demand(&plan, GuardDemand::ScalarAggregate, guarded.context)?;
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
                guarded
                    .guard
                    .check_demand(&plan, GuardDemand::ScalarAggregate, guarded.context)?;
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

impl<'g, S: MemSource, Out: FromRow + Send, Ctx> GuardedCollectionQuery<Out, EvalError>
    for Query<Guarded<'g, S, Ctx>, Out, (), Projected>
{
    fn try_collect_vec(self) -> Result<Vec<Out>, GuardedError<EvalError>> {
        let (guarded, plan) = self.into_parts();
        guarded
            .guard
            .check_demand(&plan, GuardDemand::Rows, guarded.context)?;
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
        guarded
            .guard
            .check_demand(&plan, GuardDemand::ScalarAggregate, guarded.context)?;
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
        guarded
            .guard
            .check_demand(&plan, GuardDemand::ScalarAggregate, guarded.context)?;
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
