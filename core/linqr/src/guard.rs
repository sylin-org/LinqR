//! Boundary column-usage governance, value veiling, and sealed capabilities (`Guard`, `Permit`).
//!
//! [`Guard`] evaluates application column policies (`Filter`, `Sort`, `Project`, `Explain`) and
//! scalar transformations (`veil_scalar`) against a finished [`LogicalPlan`] or [`Question`].
//! [`Permit`] pairs a flat column policy set with a sealed mandatory row [`Filter`] at a source
//! or wire boundary, keeping the core query algebra and physical storage tier completely
//! governance-agnostic.

use crate::cardinality::Cardinality;
#[cfg(test)]
use crate::entity::FromRow;
use crate::entity::{ColumnDef, Schema};
#[cfg(feature = "policy")]
use crate::exec::AuditOp;
use crate::exec::{
    AllOp, Binding, CollectOp, OneOp, QuestionAsync, QuestionSync, SeekOp,
};
use crate::ir::{
    AggregateOp, ExprId, ExprNode, FieldId, Filter, GroupSlot, GroupSpec, LogicalPlan,
    LogicalStage, Plan, PlanArena, Scalar,
};
use crate::monitor::{ActiveRun, Observe, RunFacts, RunReport};
#[cfg(test)]
use crate::query::{AsyncExecutor, Fetch};
use crate::query::LinqSource;
use crate::question::{Exists, Measures, NotExists, Question, RowCount};
use crate::rows::{AsyncCursor, RowSource, SyncRowSource};
use crate::scoped::ScopeExt;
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

/// Column operation kind inspected by a [`GuardContributor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ColumnUsage {
    Filter,
    Sort,
    Project,
    Explain,
}

/// Output projection demand inspected during column-usage analysis.
#[derive(Clone, Copy, Debug)]
enum ProjectionAccess<'a> {
    Rows,
    Cardinality,
    Measures(&'a [AggregateOp]),
    StagesOnly,
}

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

impl std::fmt::Display for Denied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "access to {} as {:?} was denied", self.field, self.usage)
    }
}
impl std::error::Error for Denied {}

/// Error returned when running a query through a [`Restricted`] or [`Permitted`] boundary.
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

// ============================================================================
// Pure logical-plan column demand extraction
// ============================================================================

fn visit_resolved_touches(
    arena: &PlanArena,
    groups: &[&GroupSpec],
    id: ExprId,
    usage: ColumnUsage,
    out: &mut Vec<(u16, ColumnUsage)>,
) {
    match arena.node(id) {
        ExprNode::Field(fid) => out.push((fid.0, usage)),
        ExprNode::GroupSlot {
            generation, slot, ..
        } => {
            if let Some(spec) = groups.iter().find(|g| g.generation == *generation) {
                if let Some(gs) = spec.slots.get(*slot as usize) {
                    match gs {
                        GroupSlot::Key(k) => {
                            visit_resolved_touches(arena, groups, spec.keys[*k], usage, out);
                        }
                        GroupSlot::Aggregate(op) => {
                            if let Some(expr) = op.expr() {
                                visit_resolved_touches(arena, groups, expr, usage, out);
                            }
                        }
                    }
                }
            }
        }
        node => node.visit_children(|child| visit_resolved_touches(arena, groups, child, usage, out)),
    }
}

fn collect_stage_expr_touches(
    arena: &PlanArena,
    groups: &[&GroupSpec],
    stage: &LogicalStage,
    include_group_aggs: bool,
    out: &mut Vec<(u16, ColumnUsage)>,
) {
    match stage {
        LogicalStage::Filter(expr) => {
            visit_resolved_touches(arena, groups, *expr, ColumnUsage::Filter, out);
        }
        LogicalStage::Sort(keys) => {
            for key in keys {
                visit_resolved_touches(arena, groups, key.expr, ColumnUsage::Sort, out);
            }
        }
        LogicalStage::Group(spec) => {
            for &key in &spec.keys {
                visit_resolved_touches(arena, groups, key, ColumnUsage::Sort, out);
            }
            if include_group_aggs {
                for expr in spec.aggregates().filter_map(AggregateOp::expr) {
                    visit_resolved_touches(arena, groups, expr, ColumnUsage::Project, out);
                }
            }
        }
        LogicalStage::Skip(_) | LogicalStage::Take(_) => {}
    }
}

fn collect_plan_touches<T: Queryable>(
    plan: &LogicalPlan<T>,
    projection: ProjectionAccess<'_>,
) -> BTreeSet<(u16, ColumnUsage)> {
    let include_group_aggs = !matches!(projection, ProjectionAccess::StagesOnly);
    let arena = plan.arena();
    let group_specs: Vec<&GroupSpec> = plan
        .stages()
        .iter()
        .filter_map(|s| match s {
            LogicalStage::Group(spec) => Some(spec),
            _ => None,
        })
        .collect();

    let mut local = Vec::with_capacity(8);
    for stage in plan.stages() {
        collect_stage_expr_touches(arena, &group_specs, stage, include_group_aggs, &mut local);
    }

    let mut project = |expr| {
        visit_resolved_touches(arena, &group_specs, expr, ColumnUsage::Project, &mut local);
    };
    plan.cursor_keys().iter().copied().for_each(&mut project);
    match projection {
        ProjectionAccess::Rows if plan.projections().is_empty() => {
            if let Some(last_group) = group_specs.last() {
                for gs in &last_group.slots {
                    match gs {
                        GroupSlot::Key(k) => {
                            visit_resolved_touches(
                                arena,
                                &group_specs,
                                last_group.keys[*k],
                                ColumnUsage::Project,
                                &mut local,
                            );
                        }
                        GroupSlot::Aggregate(op) => {
                            if let Some(expr) = op.expr() {
                                visit_resolved_touches(
                                    arena,
                                    &group_specs,
                                    expr,
                                    ColumnUsage::Project,
                                    &mut local,
                                );
                            }
                        }
                    }
                }
            } else {
                for id in 0..T::LEAVES {
                    local.push((id as u16, ColumnUsage::Project));
                }
            }
        }
        ProjectionAccess::Rows => plan.projections().iter().copied().for_each(&mut project),
        ProjectionAccess::Cardinality => plan.projection_checks().for_each(&mut project),
        ProjectionAccess::Measures(ops) => {
            ops.iter().filter_map(|op| op.expr()).for_each(&mut project)
        }
        ProjectionAccess::StagesOnly => {}
    }
    local.into_iter().collect()
}

// ============================================================================
// Flat boundary `Guard<Ctx>`
// ============================================================================

pub struct Guard<Ctx> {
    contributors: Arc<Vec<Arc<dyn GuardContributor<Ctx> + Send + Sync>>>,
}

impl<Ctx> Clone for Guard<Ctx> {
    fn clone(&self) -> Self {
        Self {
            contributors: Arc::clone(&self.contributors),
        }
    }
}

impl<Ctx> Default for Guard<Ctx> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Ctx> Guard<Ctx> {
    pub fn new() -> Self {
        Self {
            contributors: Arc::new(Vec::new()),
        }
    }

    /// Attaches a contributor to this guard.
    pub fn with(mut self, contributor: impl GuardContributor<Ctx> + Send + Sync + 'static) -> Self {
        Arc::make_mut(&mut self.contributors).push(Arc::new(contributor));
        self
    }

    fn allowed_column(&self, column: &ColumnDef, usage: ColumnUsage, context: &Ctx) -> Result<(), Denied> {
        let deny = |reason| Denied {
            field: column.path.join("."),
            usage,
            reason,
        };
        let mut permit = false;
        for contributor in self.contributors.iter() {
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

    fn publish_column(&self, column: &ColumnDef, usage: ColumnUsage, context: &Ctx) {
        for contributor in self.contributors.iter() {
            contributor.on_access(column, usage, context);
        }
    }

    /// Inspects all explicit filter, sort, and projection references before row execution.
    /// A whole-row result implicitly projects every leaf.
    pub fn check<E: Queryable>(&self, plan: &LogicalPlan<E>, context: &Ctx) -> Result<(), Denied> {
        self.check_demand(plan, GuardDemand::Rows, context)
    }

    /// Demand-aware column access check. Under [`GuardDemand::ScalarAggregate`] (`count`, `exists`,
    /// `at_least`, `is_unique`), fallible output expressions still require [`ColumnUsage::Project`].
    pub fn check_demand<E: Queryable>(
        &self,
        plan: &LogicalPlan<E>,
        demand: GuardDemand,
        context: &Ctx,
    ) -> Result<(), Denied> {
        let projection = match demand {
            GuardDemand::Rows => ProjectionAccess::Rows,
            GuardDemand::ScalarAggregate => ProjectionAccess::Cardinality,
        };
        self.check_touches(E::schema(), &collect_plan_touches(plan, projection), context, true)
    }

    /// Checks a whole-query aggregate request (`sum`, `min`, `max`, `avg`, `summarize`), charging
    /// [`ColumnUsage::Project`] for each referenced measure column while keeping unreferenced
    /// columns unprojected.
    pub fn check_aggregate<E: Queryable>(
        &self,
        plan: &LogicalPlan<E>,
        ops: &[AggregateOp],
        context: &Ctx,
    ) -> Result<(), Denied> {
        self.check_touches(
            E::schema(),
            &collect_plan_touches(plan, ProjectionAccess::Measures(ops)),
            context,
            true,
        )
    }

    fn check_touches(
        &self,
        schema: &'static Schema,
        touches: &BTreeSet<(u16, ColumnUsage)>,
        context: &Ctx,
        notify: bool,
    ) -> Result<(), Denied> {
        for &(fid, usage) in touches {
            self.allowed_column(schema.col(FieldId(fid)), usage, context)?;
        }
        if notify {
            for &(fid, usage) in touches {
                self.publish_column(schema.col(FieldId(fid)), usage, context);
            }
        }
        Ok(())
    }

    pub fn presenter<'a>(&'a self, context: &'a Ctx) -> impl ScalarPresenter + 'a {
        Presentation(self, context)
    }

    /// Applies the diagnostic display view granted to the context (requesting [`ColumnUsage::Explain`]).
    pub fn present(&self, column: &ColumnDef, value: &Scalar, context: &Ctx) -> String {
        self.replacement(column, value, context, true)
            .unwrap_or_else(|| value.display_human())
    }

    fn replacement(
        &self,
        column: &ColumnDef,
        value: &Scalar,
        context: &Ctx,
        diagnostic: bool,
    ) -> Option<String> {
        if diagnostic {
            if self.allowed_column(column, ColumnUsage::Explain, context).is_err() {
                return Some("[REDACTED]".into());
            }
            self.publish_column(column, ColumnUsage::Explain, context);
        }
        self.contributors
            .iter()
            .find_map(|contributor| contributor.veil_scalar(column, value, context))
    }
}

struct Presentation<'a, Ctx>(&'a Guard<Ctx>, &'a Ctx);

impl<Ctx> ScalarPresenter for Presentation<'_, Ctx> {
    fn replacement(&self, column: Option<&ColumnDef>, value: &Scalar) -> Option<String> {
        column.map_or_else(
            || Some("[REDACTED]".into()),
            |column| self.0.replacement(column, value, self.1, true),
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
// Boundary capability `Permit<T>` & single-source `Restricted<'g, S>` gate
// ============================================================================

trait Rule: Send + Sync {
    fn check(&self, column: &ColumnDef, usage: ColumnUsage) -> Result<(), Denied>;
    fn publish(&self, column: &ColumnDef, usage: ColumnUsage);
    fn allows(&self, column: &ColumnDef, usage: ColumnUsage) -> bool;
    fn replacement(&self, column: &ColumnDef, value: &Scalar, diagnostic: bool) -> Option<String>;
}

struct StoredGuard<Ctx, C> {
    guard: Guard<Ctx>,
    context: C,
}

impl<Ctx, C> Rule for StoredGuard<Ctx, C>
where
    C: std::borrow::Borrow<Ctx> + Send + Sync,
{
    fn check(&self, column: &ColumnDef, usage: ColumnUsage) -> Result<(), Denied> {
        self.guard.allowed_column(column, usage, self.context.borrow())
    }

    fn publish(&self, column: &ColumnDef, usage: ColumnUsage) {
        self.guard.publish_column(column, usage, self.context.borrow());
    }

    fn allows(&self, column: &ColumnDef, usage: ColumnUsage) -> bool {
        self.guard
            .allowed_column(column, usage, self.context.borrow())
            .is_ok()
    }

    fn replacement(&self, column: &ColumnDef, value: &Scalar, diagnostic: bool) -> Option<String> {
        self.guard
            .replacement(column, value, self.context.borrow(), diagnostic)
    }
}

/// The column policies of a binding, without its row predicates.
pub struct Columns<'g, T: Queryable>(Vec<Arc<dyn Rule + 'g>>, PhantomData<fn() -> T>);

impl<T: Queryable> Clone for Columns<'_, T> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), PhantomData)
    }
}

impl<T: Queryable> Columns<'_, T> {
    pub fn allows(&self, column: &ColumnDef, usage: ColumnUsage) -> bool {
        self.0.iter().all(|g| g.allows(column, usage))
    }

    /// Format cells of an authorized projection. Diagnostic presentation separately
    /// requests `Explain` access because its input has no projection grant.
    pub fn projected(&self) -> impl ScalarPresenter + '_ {
        ProjectedColumns(self)
    }

    fn format(&self, column: Option<&ColumnDef>, value: &Scalar, diagnostic: bool) -> Option<String> {
        let Some(column) = column else {
            return Some("[REDACTED]".into());
        };
        let mut masked = None;
        for guard in &self.0 {
            if let Some(text) = guard.replacement(column, value, diagnostic) {
                if masked.as_ref().is_some_and(|prior| *prior != text) {
                    return Some("[REDACTED]".into());
                }
                masked = Some(text);
            }
        }
        masked
    }
}

impl<T: Queryable> ScalarPresenter for Columns<'_, T> {
    fn replacement(&self, column: Option<&ColumnDef>, value: &Scalar) -> Option<String> {
        self.format(column, value, true)
    }
}

struct ProjectedColumns<'a, 'g, T: Queryable>(&'a Columns<'g, T>);

impl<T: Queryable> ScalarPresenter for ProjectedColumns<'_, '_, T> {
    fn replacement(&self, column: Option<&ColumnDef>, value: &Scalar) -> Option<String> {
        self.0.format(column, value, false)
    }
}

/// An owned grant of row and column access.
pub type Permit<T> = Access<'static, T>;

/// Ordered predicate contributions retain their identity across narrowing.
/// The combined filter is prepared once per binding, independent of its questions.
pub struct Access<'g, T: Queryable> {
    parts: Vec<Arc<Filter<T>>>,
    scope: Filter<T>,
    columns: Columns<'g, T>,
}

impl<T: Queryable> Clone for Access<'_, T> {
    fn clone(&self) -> Self {
        Self {
            parts: self.parts.clone(),
            scope: self.scope.clone(),
            columns: self.columns.clone(),
        }
    }
}

impl<T: Queryable> ScalarPresenter for Access<'_, T> {
    fn replacement(&self, column: Option<&ColumnDef>, value: &Scalar) -> Option<String> {
        self.columns.replacement(column, value)
    }
}

impl<'g, T: Queryable> Access<'g, T> {
    pub fn unrestricted() -> Self {
        Self {
            parts: Vec::new(),
            scope: Filter::empty(),
            columns: Columns(Vec::new(), PhantomData),
        }
    }

    pub fn from_filter(filter: Filter<T>) -> Self {
        let mut access = Self::unrestricted();
        access.include(Arc::new(filter));
        access
    }

    pub fn new<Ctx>(filter: Filter<T>, guard: Guard<Ctx>, context: Ctx) -> Self
    where
        Ctx: Send + Sync + 'g,
    {
        let mut access = Self::from_filter(filter);
        access
            .columns
            .0
            .push(Arc::new(StoredGuard { guard, context }));
        access
    }

    pub fn from_guard<Ctx>(guard: Guard<Ctx>, context: Ctx) -> Self
    where
        Ctx: Send + Sync + 'g,
    {
        Self::new(Filter::empty(), guard, context)
    }

    fn pending_scope(&self) -> Option<&Filter<T>> {
        (!self.scope.is_identity()).then_some(&self.scope)
    }

    fn include(&mut self, filter: Arc<Filter<T>>) {
        if filter.is_identity()
            || self.parts.iter().any(|f| Arc::ptr_eq(f, &filter))
        {
            return;
        }
        self.scope = if self.pending_scope().is_none() {
            (*filter).clone()
        } else {
            self.scope.clone().then(&filter)
        };
        self.parts.push(filter);
    }

    fn merge(&mut self, permit: &Permit<T>) {
        for part in &permit.parts {
            self.include(part.clone());
        }
        for guard in &permit.columns.0 {
            if !self.columns.0.iter().any(|g| Arc::ptr_eq(g, guard)) {
                self.columns.0.push(guard.clone());
            }
        }
    }

    /// Narrow a grant without changing the identity of its existing checks.
    pub fn and_filter(&self, extra: &Filter<T>) -> Self {
        let mut narrowed = self.clone();
        narrowed.include(Arc::new(extra.clone()));
        narrowed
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
        self.check_access(plan, projection, true)
    }

    /// Check a detached row question without recording an execution.
    pub fn validate_rows(&self, plan: &LogicalPlan<T>) -> Result<(), Denied> {
        self.check_access(plan, ProjectionAccess::Rows, false)
    }

    /// Checks a whole-query aggregate request under this capability's guard.
    pub fn check_aggregate(
        &self,
        plan: &LogicalPlan<T>,
        ops: &[AggregateOp],
    ) -> Result<(), Denied> {
        self.check_access(plan, ProjectionAccess::Measures(ops), true)
    }

    fn check_access(
        &self,
        plan: &LogicalPlan<T>,
        projection: ProjectionAccess<'_>,
        notify: bool,
    ) -> Result<(), Denied> {
        if self.columns.0.is_empty() {
            return Ok(());
        }
        let touches = collect_plan_touches(plan, projection);
        let schema = T::schema();
        for rule in &self.columns.0 {
            for &(fid, usage) in &touches {
                rule.check(schema.col(FieldId(fid)), usage)?;
            }
        }
        if notify {
            for rule in &self.columns.0 {
                for &(fid, usage) in &touches {
                    rule.publish(schema.col(FieldId(fid)), usage);
                }
            }
        }
        Ok(())
    }

    pub fn is_column_allowed(&self, column: &ColumnDef, usage: ColumnUsage) -> bool {
        self.columns.allows(column, usage)
    }

    pub fn present(&self, column: &ColumnDef, value: &Scalar) -> String {
        self.scalar(Some(column), value)
    }

    pub fn presenter(&self) -> &Columns<'g, T> {
        &self.columns
    }

    /// Evaluate a detached predicate with the same order and column checks as `exists()`.
    pub fn matches(
        &self,
        filter: &Filter<T>,
        row: &T,
    ) -> Result<bool, GuardedError<crate::EvalError>> {
        self.check_demand(filter, GuardDemand::ScalarAggregate)?;
        let check = |predicate: &Filter<T>| predicate.matches(row).map_err(GuardedError::Source);
        Ok(check(&self.scope)? && check(filter)?)
    }
}

/// Execution family marker for boundary [`Restricted`] and [`Permitted`] handles.
#[doc(hidden)]
pub struct GuardedFamily<F>(PhantomData<fn() -> F>);

/// A single-entity base source bound to flat row and column restrictions at the boundary.
pub struct Restricted<'g, S: LinqSource> {
    source: S,
    access: Access<'g, S::Entity>,
}

pub type Permitted<S> = Restricted<'static, S>;

impl<S: LinqSource + Clone> Clone for Restricted<'_, S> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            access: self.access.clone(),
        }
    }
}

impl<S: LinqSource> LinqSource for Restricted<'_, S> {
    type Entity = S::Entity;
    type Family = GuardedFamily<S::Family>;
}

impl<S: LinqSource + Clone> LinqSource for &Restricted<'_, S> {
    type Entity = S::Entity;
    type Family = GuardedFamily<S::Family>;
}

/// Convert a base or already-restricted single-entity source into one flat boundary binding.
#[doc(hidden)]
pub trait IntoRestricted: LinqSource {
    type Base: LinqSource<Entity = Self::Entity>;
    fn into_restricted<'g>(self) -> Restricted<'g, Self::Base>
    where
        Self: 'g;
}

impl<R: ScopeExt> IntoRestricted for R {
    type Base = R::Scoped;

    fn into_restricted<'g>(self) -> Restricted<'g, Self::Base>
    where
        Self: 'g,
    {
        self.permit(&Permit::unrestricted())
    }
}

impl<S: LinqSource> IntoRestricted for Restricted<'_, S> {
    type Base = S;
    fn into_restricted<'g>(self) -> Restricted<'g, S>
    where
        Self: 'g,
    {
        self
    }
}

impl<S: LinqSource + Clone> IntoRestricted for &Restricted<'_, S> {
    type Base = S;
    fn into_restricted<'g>(self) -> Restricted<'g, S>
    where
        Self: 'g,
    {
        self.clone()
    }
}

impl<'g, S: LinqSource> Restricted<'g, S> {
    /// Add independent restrictions without nesting sources or error types.
    pub fn permit(mut self, permit: &Permit<S::Entity>) -> Self {
        self.access.merge(permit);
        self
    }

    /// Access to column decisions and presentation, never to mandatory predicates.
    pub fn columns(&self) -> &Columns<'g, S::Entity> {
        &self.access.columns
    }

    /// Validate a refused row question before reporting its preparation error.
    pub fn validate_rows(&self, plan: &LogicalPlan<S::Entity>) -> Result<(), Denied> {
        self.access.validate_rows(plan)
    }

    fn with_guard<Ctx: Sync + 'g>(
        mut self,
        guard: &'g Guard<Ctx>,
        context: &'g Ctx,
    ) -> Self {
        self.access.columns.0.push(Arc::new(StoredGuard {
            guard: guard.clone(),
            context,
        }));
        self
    }
}

/// Bind restrictions before the first caller stage. Relationship inputs accept
/// only row scopes. A derived relation cannot acquire a permit after a window.
///
/// ```compile_fail,E0599
/// use linqr::prelude::*;
/// #[derive(Queryable)]
/// struct Task { id: i64 }
/// let tasks = vec![Task { id: 1 }];
/// let (related, _) = tasks.take(1).has(&tasks, |a, b| a.id == b.id).into_parts();
/// let _ = related.permit(&Permit::<Task>::unrestricted());
/// ```
pub trait PermitSourceExt: ScopeExt {
    /// Apply only the mandatory row predicate for a trusted query or join input.
    fn scoped_permit(self, permit: &Permit<Self::Entity>) -> Self::Scoped {
        self.scoped_filter(&permit.scope)
    }

    /// Seal the row scope once and retain grant identities for later narrowing.
    fn permit(self, permit: &Permit<Self::Entity>) -> Permitted<Self::Scoped> {
        Restricted {
            source: self.scoped_permit(permit),
            access: Access {
                scope: Filter::empty(),
                parts: permit.parts.clone(),
                columns: permit.columns.clone(),
            },
        }
    }
}

impl<R: ScopeExt> PermitSourceExt for R {}

/// Attach a borrowed [`Guard`] and a shareable (`Sync`) context at a base single-entity source boundary.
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

impl<R: IntoRestricted, Ctx: Sync> GuardSourceExt<Guard<Ctx>, Ctx> for R {
    type Output<'g>
        = Restricted<'g, R::Base>
    where
        Self: 'g,
        Ctx: 'g;

    fn guarded<'g>(self, guard: &'g Guard<Ctx>, context: &'g Ctx) -> Self::Output<'g>
    where
        Self: 'g,
    {
        self.into_restricted().with_guard(guard, context)
    }
}

fn fail_monitor<Item: ?Sized, Mon: Observe<Item>, Err: Display>(monitor: Mon, err: &Err) {
    if Mon::ACTIVE {
        ActiveRun::begin(monitor, Instant::now(), RunFacts::unknown()).fail(err);
    }
}

// Authorize only the caller's question. Merge pending filters once, remapping
// aggregate expression IDs into the same arena as the rest of the plan.
trait Authorize<T: Queryable>: Clone {
    fn projection(&self) -> ProjectionAccess<'_>;

    fn scoped(&self, scope: &Filter<T>, plan: &LogicalPlan<T>) -> (LogicalPlan<T>, Self) {
        (
            crate::scoped::prepend_scope_logical(scope, plan),
            self.clone(),
        )
    }
}

macro_rules! access {
    ($(impl[$($g:tt)*] $op:ty => |$this:ident| $projection:expr;)+) => {$(
        impl<T: Queryable, $($g)*> Authorize<T> for $op {
            fn projection(&self) -> ProjectionAccess<'_> {
                let $this = self;
                $projection
            }
        }
    )+};
}

access! {
    impl[Out, Mode] AllOp<Out, Mode> => |_op| ProjectionAccess::Rows;
    impl[Out, Mode] OneOp<Out, Mode> => |_op| ProjectionAccess::Rows;
    impl[Out, Dest, Mode] CollectOp<Out, Dest, Mode> => |_op| ProjectionAccess::Rows;
    impl[Out] SeekOp<Out> => |_op| ProjectionAccess::Rows;
    impl[] RowCount => |_op| ProjectionAccess::Cardinality;
    impl[] Exists => |_op| ProjectionAccess::Cardinality;
    impl[] NotExists => |_op| ProjectionAccess::Cardinality;
    impl[] Cardinality => |op| if op.bound() == 0 {
        ProjectionAccess::StagesOnly
    } else {
        ProjectionAccess::Cardinality
    };
}

#[cfg(feature = "policy")]
access! { impl[] AuditOp<T> => |_op| ProjectionAccess::Rows; }

impl<T: Queryable, Out> Authorize<T> for Measures<Out> {
    fn projection(&self) -> ProjectionAccess<'_> {
        ProjectionAccess::Measures(self.ops())
    }

    fn scoped(&self, scope: &Filter<T>, plan: &LogicalPlan<T>) -> (LogicalPlan<T>, Self) {
        crate::scoped::scoped_measures(scope, plan, self.ops())
    }
}

impl<S: LinqSource> Restricted<'_, S> {
    fn prepare<Op: Authorize<S::Entity>>(
        &self,
        plan: &LogicalPlan<S::Entity>,
        op: &Op,
    ) -> Result<(LogicalPlan<S::Entity>, Op), Denied> {
        self.access.check_access(plan, op.projection(), true)?;
        Ok(match self.access.pending_scope() {
            Some(scope) => op.scoped(scope, plan),
            None => (plan.clone(), op.clone()),
        })
    }

    fn prepare_rows<Out, Mode>(
        &self,
        plan: Plan<S::Entity, Out, Mode>,
    ) -> Result<Plan<S::Entity, Out, Mode>, Denied> {
        let (plan, _) = self.prepare(&plan, &AllOp::<Out, Mode>::new())?;
        Ok(Plan::from_logical(plan))
    }
}

impl<R, S, Mon, F, Op> QuestionSync<R, Mon, GuardedFamily<F>> for Op
where
    R: LinqSource<Entity = S::Entity, Family = GuardedFamily<F>>
        + IntoRestricted<Entity = S::Entity, Base = S>,
    S: LinqSource<Family = F>,
    Op: Authorize<S::Entity> + QuestionSync<S, Mon, F>,
{
    type Item = Op::Item;
    type Output = Op::Output;
    type Error = GuardedError<Op::Error>;

    fn answer_sync(
        &self,
        source: R,
        plan: &LogicalPlan<R::Entity>,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>,
    {
        let source = source.into_restricted();
        match source.prepare(plan, self) {
            Ok((plan, op)) => op
                .answer_sync(source.source, &plan, monitor)
                .map_err(GuardedError::Source),
            Err(denied) => {
                let err = GuardedError::Denied(denied);
                fail_monitor::<Self::Item, _, _>(monitor, &err);
                Err(err)
            }
        }
    }
}

#[doc(hidden)]
pub enum GuardedExecFuture<Fut> {
    Denied(Option<Denied>),
    Running(Fut),
}

impl<Fut, Out, E> Future for GuardedExecFuture<Fut>
where
    Fut: Future<Output = Result<Out, E>>,
{
    type Output = Result<Out, GuardedError<E>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: the running future is never moved or replaced.
        match unsafe { self.get_unchecked_mut() } {
            Self::Denied(slot) => Poll::Ready(Err(GuardedError::Denied(
                slot.take().expect("polled after completion"),
            ))),
            Self::Running(fut) => unsafe { Pin::new_unchecked(fut) }
                .poll(cx)
                .map(|res| res.map_err(GuardedError::Source)),
        }
    }
}

impl<R, S, Mon, F, Op, Q> QuestionAsync<R, Mon, GuardedFamily<F>, Q> for Op
where
    R: LinqSource<Entity = S::Entity, Family = GuardedFamily<F>>
        + IntoRestricted<Entity = S::Entity, Base = S>,
    S: LinqSource<Family = F>,
    Q: Binding<Entity = S::Entity, Op = Op>,
    Op: Authorize<S::Entity> + QuestionAsync<S, Mon, F, Question<S::Entity, Op>>,
{
    type Item = Op::Item;
    type Output = Op::Output;
    type Error = GuardedError<Op::Error>;
    type Fut = GuardedExecFuture<Op::Fut>;

    fn answer_async(binding: Q, source: R, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        let q = binding.question();
        let source = source.into_restricted();
        match source.prepare(q.plan(), q.terminal()) {
            Ok((plan, op)) => GuardedExecFuture::Running(<Op as QuestionAsync<
                S,
                Mon,
                F,
                Question<S::Entity, Op>,
            >>::answer_async(
                Question::new(plan, op),
                source.source,
                monitor,
            )),
            Err(denied) => {
                fail_monitor::<Self::Item, _, _>(monitor, &denied);
                GuardedExecFuture::Denied(Some(denied))
            }
        }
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
    Fut: Future<Output = Result<(RunFacts, C), Err>> + Unpin,
{
    type Output = Result<(RunFacts, GuardedCursor<C>), GuardedError<Err>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match this {
            Self::Denied(slot) => Poll::Ready(Err(GuardedError::Denied(
                slot.take().expect("GuardedOpenFuture polled after completion"),
            ))),
            Self::Opening(fut) => Pin::new(fut).poll(cx).map(|res| {
                res.map(|(facts, cursor)| (facts, GuardedCursor(cursor)))
                    .map_err(GuardedError::Source)
            }),
        }
    }
}

macro_rules! checked_rows {
    ($receiver:ty $(, $extra:ident)?) => {
        impl<'g, S, Out, Mode> RowSource<Out, Mode> for $receiver
        where
            S: RowSource<Out, Mode> $(+ $extra)?,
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
                // Estimating facts must not trigger access callbacks before the first pull.
                match self.access.pending_scope() {
                    None => self.source.initial_facts(plan),
                    Some(scope) => self.source.initial_facts(&crate::scoped::prepend_scope_logical(scope, plan)),
                }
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
                let source = self.into_restricted();
                let scoped = match source.prepare_rows(plan) {
                    Ok(plan) => plan,
                    Err(denied) => return GuardedOpenFuture::Denied(Some(denied)),
                };
                GuardedOpenFuture::Opening(
                    source.source
                        .open_rows_with_options(scoped, exact_output_total),
                )
            }
        }

        impl<'g, S, Out, Mode> SyncRowSource<Out, Mode> for $receiver
        where
            S: SyncRowSource<Out, Mode> $(+ $extra)?,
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
                let source = self.into_restricted();
                let scoped = source.prepare_rows(plan)?;
                let (facts, cursor) = source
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
    };
}
checked_rows!(Restricted<'g, S>);
checked_rows!(&Restricted<'g, S>, Clone);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::EvalError;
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

    #[derive(Default)]
    struct Ctx {
        allow_pii: bool,
        allow_budget: bool,
        order_audits: AtomicUsize,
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

    struct AsyncMockSource<T: Queryable> {
        rows: Vec<T>,
        invocations: Arc<AtomicUsize>,
        scope: Filter<T>,
    }

    impl<T: Queryable> AsyncMockSource<T> {
        fn new(rows: Vec<T>, invocations: Arc<AtomicUsize>) -> Self {
            Self {
                rows,
                invocations,
                scope: Filter::empty(),
            }
        }
    }

    impl<T: Queryable> LinqSource for AsyncMockSource<T> {
        type Entity = T;
        type Family = crate::exec::AsyncAdapter;
    }

    impl<T: Queryable> ScopeExt for AsyncMockSource<T> {
        type Scoped = Self;

        fn scoped_filter(mut self, filter: &Filter<T>) -> Self {
            self.scope = self.scope.then(filter);
            self
        }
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
                &plan,
                &ops,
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
            let plan = crate::scoped::prepend_scope_logical(&self.scope, &plan);
            MockFetchFuture(Some((self.rows, plan, fetch)), PhantomData)
        }

        fn count_async(self, plan: LogicalPlan<Self::Entity>) -> Self::CountFuture {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            let plan = crate::scoped::prepend_scope_logical(&self.scope, &plan);
            MockCountFuture(Some((self.rows, plan)))
        }

        fn exists_async(self, plan: LogicalPlan<Self::Entity>) -> Self::BoolFuture {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            let plan = crate::scoped::prepend_scope_logical(&self.scope, &plan);
            MockBoolFuture(Some(MockBoolTask::Exists(self.rows, plan)))
        }

        fn cardinality_async(
            self,
            plan: LogicalPlan<Self::Entity>,
            question: Cardinality,
        ) -> Self::BoolFuture {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            let plan = crate::scoped::prepend_scope_logical(&self.scope, &plan);
            MockBoolFuture(Some(MockBoolTask::Cardinality(self.rows, plan, question)))
        }

        fn aggregate_async<Out: FromRow>(
            self,
            plan: LogicalPlan<Self::Entity>,
            ops: Vec<AggregateOp>,
        ) -> Self::AggregateFuture<Out> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            let (plan, measures) =
                crate::scoped::scoped_measures::<_, Out>(&self.scope, &plan, &ops);
            MockAggregateFuture(
                Some((self.rows, plan, measures.ops().to_vec())),
                PhantomData,
            )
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
    fn boundary_guarded_aggregates_work_for_sync_and_async_and_short_circuit_on_denial() {
        let orders = sample_orders();
        let guard = Guard::new().with(OrderPolicy);
        let low = Ctx::default();
        let finance = Ctx {
            allow_budget: true,
            ..Ctx::default()
        };

        let id_sum = (&orders).guarded(&guard, &low).sum(|o| o.id).run().unwrap();
        assert_eq!(id_sum, 3);

        let denied = (&orders)
            .guarded(&guard, &low)
            .sum(|o| o.budget)
            .run()
            .unwrap_err();
        assert!(matches!(
            denied,
            GuardedError::Denied(ref d) if d.field == "budget" && d.usage == ColumnUsage::Project
        ));

        let summary = (&orders)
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
        let mock_denied_op = AsyncMockSource::new(orders.clone(), Arc::clone(&calls));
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

        let mock_denied_filter = AsyncMockSource::new(orders.clone(), Arc::clone(&calls));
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

        let mock_ok = AsyncMockSource::new(orders, Arc::clone(&calls));
        let total =
            block_on_ready(mock_ok.guarded(&guard, &finance).sum(|o| o.budget).into_future())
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
            AsyncMockSource::new(orders.clone(), Arc::clone(&invocations))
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
        let denied_async = AsyncMockSource::new(orders.clone(), Arc::clone(&calls)).permit(&finance_permit);
        let err = block_on_ready(denied_async.select(|o| o.customer_note).all().into_future())
            .unwrap_err();
        assert!(matches!(
            err,
            GuardedError::Denied(ref d) if d.field == "customer_note" && d.usage == ColumnUsage::Project
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let allowed_async = AsyncMockSource::new(orders, Arc::clone(&calls)).permit(&finance_permit);
        let async_sum = block_on_ready(allowed_async.sum(|o| o.budget).into_future()).unwrap();
        assert_eq!(async_sum, Decimal::new(15050, 2));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
