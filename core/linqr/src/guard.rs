//! Boundary column-usage governance, value veiling, and sealed capabilities (`Guard`, `Permit`).
//!
//! [`Guard`] evaluates application column policies (`Filter`, `Sort`, `Project`, `Cursor`, `Explain`) and
//! scalar transformations (`GuardContributor::veil`) against a finished [`LogicalPlan`].
//! [`Permit`] pairs a flat column policy set with a sealed mandatory row [`Filter`] at a source
//! or wire boundary, keeping the core query algebra and physical storage tier completely
//! governance-agnostic.

#[cfg(test)]
use crate::entity::FromRow;
use crate::entity::{ColumnDef, Schema};
use crate::exec::{Binding, PrecheckedFuture, QuestionAsync, QuestionSync};
use crate::ir::{FieldId, Filter, LogicalPlan, Plan, Scalar};
#[cfg(test)]
use crate::ir::LogicalStage;
use crate::monitor::{ActiveRun, Observe, RunFacts, RunReport};
#[cfg(test)]
use crate::query::{AsyncExecutor, Fetch};
use crate::query::LinqSource;
use crate::question::{Question, Terminal};
#[cfg(test)]
use crate::question::Measures;
use crate::rows::{AsyncCursor, RowSource, SyncRowSource};
use crate::scoped::{NarrowScope, ScopeExt};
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

pub use crate::ir::ColumnUsage;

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

pub type Veil<Ctx> = fn(&Scalar, &Ctx) -> String;

pub trait GuardContributor<Ctx> {
    fn check_column(
        &self,
        _column: &ColumnDef,
        _usage: ColumnUsage,
        _context: &Ctx,
    ) -> AccessDecision {
        AccessDecision::Abstain
    }
    /// Choose presentation at binding time, independently of a particular cell.
    fn veil(&self, _column: &ColumnDef, _context: &Ctx) -> Option<Veil<Ctx>> {
        None
    }
    fn on_access(&self, _column: &ColumnDef, _usage: ColumnUsage, _context: &Ctx) {}
}

// ============================================================================
// Pure logical-plan column demand extraction
// ============================================================================

fn collect_plan_touches<T: Queryable>(plan: &LogicalPlan<T>) -> BTreeSet<(u16, ColumnUsage)> {
    let mut touches = BTreeSet::new();
    plan.visit_columns(true, |field, usage| { touches.insert((field.0, usage)); });
    touches
}

// ============================================================================
// Flat boundary `Guard<Ctx>`
// ============================================================================

pub struct Guard<Ctx> {
    strict: bool,
    contributors: Arc<Vec<Arc<dyn GuardContributor<Ctx> + Send + Sync>>>,
}

impl<Ctx> Clone for Guard<Ctx> {
    fn clone(&self) -> Self {
        Self {
            strict: self.strict,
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
    /// Require explicit grants for every column, including unclassified ones.
    pub fn new() -> Self {
        Self {
            strict: true,
            contributors: Arc::new(Vec::new()),
        }
    }

    /// Allow unclassified columns when no contributor denies the requested use.
    pub fn allow_unclassified() -> Self {
        Self { strict: false, ..Self::new() }
    }

    fn veil(&self, column: &ColumnDef, context: &Ctx) -> Option<Veil<Ctx>> {
        self.contributors.iter().find_map(|c| c.veil(column, context))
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
        if self.veil(column, context).is_some() {
            if usage == ColumnUsage::Cursor {
                return Err(deny("a cursor requires an unmasked key".into()));
            }
            if !permit && matches!(usage, ColumnUsage::Filter | ColumnUsage::Sort) {
                return Err(deny("querying a masked field requires an explicit permit".into()));
            }
        }
        if permit || (!self.strict && column.note("guard", "class").is_none()) {
            Ok(())
        } else {
            Err(deny("column requires a permit".into()))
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
        self.check_touches(E::schema(), &collect_plan_touches(plan), context, true)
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
        self.veil(column, context).map(|render| render(value, context))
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
    fn veil(&self, column: &ColumnDef, _: &Ctx) -> Option<Veil<Ctx>> {
        column.note("guard", "class")?;
        Some(|_, _| "[REDACTED]".into())
    }
}

/// Applies the last4, email, or zero mask declared in the column's guard note.
pub struct Mask;
impl<Ctx> GuardContributor<Ctx> for Mask {
    fn veil(&self, column: &ColumnDef, _: &Ctx) -> Option<Veil<Ctx>> {
        Some(match column.note("guard", "veil")? {
            "zero" => |value, _| match value {
                Scalar::Decimal(_) => crate::Decimal::ZERO.to_string(),
                Scalar::I64(_) | Scalar::U64(_) => "0".into(),
                Scalar::F64(_) => "0.0".into(),
                _ => "[REDACTED]".into(),
            },
            "last4" => |value, _| match value {
                Scalar::Str(s) if s.chars().count() > 4 => {
                    let start = s.char_indices().rev().nth(3).map_or(0, |(i, _)| i);
                    format!("***-{}", &s[start..])
                }
                _ => "[REDACTED]".into(),
            },
            "email" => |value, _| match value {
                Scalar::Str(s) => s.split_once('@')
                    .filter(|(local, domain)| !local.is_empty() && !domain.is_empty())
                    .map_or_else(|| "[REDACTED]".into(), |(_, domain)| format!("***@{domain}")),
                _ => "[REDACTED]".into(),
            },
            _ => |_, _| "[REDACTED]".into(),
        })
    }
}

// ============================================================================
// Boundary capability `Permit<T>` & single-source `Restricted<'g, S>` gate
// ============================================================================

trait Rule: Send + Sync {
    fn check(&self, column: &ColumnDef, usage: ColumnUsage) -> Result<(), Denied>;
    fn publish(&self, column: &ColumnDef, usage: ColumnUsage);
    fn replacement(&self, column: &ColumnDef, value: &Scalar, diagnostic: bool) -> Option<String>;
    fn veils(&self, column: &ColumnDef) -> bool;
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


    fn replacement(&self, column: &ColumnDef, value: &Scalar, diagnostic: bool) -> Option<String> {
        self.guard
            .replacement(column, value, self.context.borrow(), diagnostic)
    }

    fn veils(&self, column: &ColumnDef) -> bool {
        self.guard.veil(column, self.context.borrow()).is_some()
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
    fn check_access(
        &self,
        plan: &LogicalPlan<T>,
        notify: bool,
    ) -> Result<(), Denied> {
        if self.0.is_empty() {
            return Ok(());
        }
        self.check_touches(&collect_plan_touches(plan), &BTreeSet::new(), notify)
    }

    /// The question's plan, and the columns its terminal writes into the answer as text.
    /// That text is written without this handle's presentation, so each such column needs
    /// `Explain` access and must not be veiled for the caller.
    fn check_question(&self, plan: &LogicalPlan<T>, terminal: &impl Terminal) -> Result<(), Denied> {
        if self.0.is_empty() {
            return Ok(());
        }
        let mut touches = collect_plan_touches(plan);
        let mut explained = BTreeSet::new();
        terminal.explained(&mut |field| {
            explained.insert(field.0);
        });
        touches.extend(explained.iter().map(|&fid| (fid, ColumnUsage::Explain)));
        self.check_touches(&touches, &explained, true)
    }

    fn check_touches(
        &self,
        touches: &BTreeSet<(u16, ColumnUsage)>,
        explained: &BTreeSet<u16>,
        notify: bool,
    ) -> Result<(), Denied> {
        let schema = T::schema();
        for rule in &self.0 {
            for &(fid, usage) in touches {
                rule.check(schema.col(FieldId(fid)), usage)?;
            }
        }
        for rule in &self.0 {
            for &fid in explained {
                let column = schema.col(FieldId(fid));
                if rule.veils(column) {
                    return Err(Denied {
                        field: column.path.join("."),
                        usage: ColumnUsage::Explain,
                        reason: "an explanation would show a masked field in clear".into(),
                    });
                }
            }
        }
        if notify {
            for rule in &self.0 {
                for &(fid, usage) in touches {
                    rule.publish(schema.col(FieldId(fid)), usage);
                }
            }
        }
        Ok(())
    }

    /// The first refusal among the bound rules for one use of a column.
    pub fn check_column(&self, column: &ColumnDef, usage: ColumnUsage) -> Result<(), Denied> {
        self.0.iter().try_for_each(|g| g.check(column, usage))
    }

    pub fn allows(&self, column: &ColumnDef, usage: ColumnUsage) -> bool {
        self.check_column(column, usage).is_ok()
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

/// An owned grant of row and column access. The combined predicate serves
/// detached checks and initial binding. Its parts retain identity across narrowing.
pub struct Permit<T: Queryable> {
    parts: Vec<Arc<Filter<T>>>,
    scope: Filter<T>,
    columns: Columns<'static, T>,
}

impl<T: Queryable> Clone for Permit<T> {
    fn clone(&self) -> Self {
        Self {
            parts: self.parts.clone(),
            scope: self.scope.clone(),
            columns: self.columns.clone(),
        }
    }
}

impl<T: Queryable> ScalarPresenter for Permit<T> {
    fn replacement(&self, column: Option<&ColumnDef>, value: &Scalar) -> Option<String> {
        self.columns.replacement(column, value)
    }
}

impl<T: Queryable> Permit<T> {
    pub fn unrestricted() -> Self {
        Self {
            parts: Vec::new(),
            scope: Filter::empty(),
            columns: Columns(Vec::new(), PhantomData),
        }
    }

    pub fn from_filter(filter: Filter<T>) -> Self {
        let mut permit = Self::unrestricted();
        if !filter.is_identity() {
            permit.parts.push(Arc::new(filter.clone()));
            permit.scope = filter;
        }
        permit
    }

    pub fn new<Ctx>(filter: Filter<T>, guard: Guard<Ctx>, context: Ctx) -> Self
    where
        Ctx: Send + Sync + 'static,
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
        Ctx: Send + Sync + 'static,
    {
        Self::new(Filter::empty(), guard, context)
    }

    /// Narrow a grant without changing the identity of its existing checks.
    pub fn and_filter(&self, extra: &Filter<T>) -> Self {
        let mut narrowed = self.clone();
        if !extra.is_identity() {
            narrowed.scope = narrowed.scope.then(extra);
            narrowed.parts.push(Arc::new(extra.clone()));
        }
        narrowed
    }

    /// Inspects all explicit filter, sort, and projection references before row execution.
    pub fn check(&self, plan: &LogicalPlan<T>) -> Result<(), Denied> {
        self.columns.check_access(plan, true)
    }

    /// Check a detached row question without recording an execution.
    pub fn validate_rows(&self, plan: &LogicalPlan<T>) -> Result<(), Denied> {
        self.columns.check_access(plan, false)
    }

    pub fn is_column_allowed(&self, column: &ColumnDef, usage: ColumnUsage) -> bool {
        self.columns.allows(column, usage)
    }

    /// Check one column use without a plan, keeping the guard's reason for a refusal.
    pub fn check_column(&self, column: &ColumnDef, usage: ColumnUsage) -> Result<(), Denied> {
        self.columns.check_column(column, usage)
    }

    pub fn present(&self, column: &ColumnDef, value: &Scalar) -> String {
        self.scalar(Some(column), value)
    }

    pub fn presenter(&self) -> &Columns<'static, T> {
        &self.columns
    }

    /// Evaluate a detached predicate with the same order and column checks as `exists()`.
    pub fn matches(
        &self,
        filter: &Filter<T>,
        row: &T,
    ) -> Result<bool, GuardedError<crate::EvalError>> {
        self.check(filter.clone().exists().plan())?;
        let scope = self.scope.matcher().map_err(GuardedError::Source)?;
        let matches = filter.matcher().map_err(GuardedError::Source)?;
        Ok(scope(row).map_err(GuardedError::Source)? && matches(row).map_err(GuardedError::Source)?)
    }
}

/// Execution family marker for boundary [`Restricted`] and [`Permitted`] handles.
#[doc(hidden)]
pub struct GuardedFamily<F>(PhantomData<fn() -> F>);

/// A single-entity base source bound to flat row and column restrictions at the boundary.
pub struct Restricted<'g, S: LinqSource> {
    source: S,
    parts: Vec<Arc<Filter<S::Entity>>>,
    columns: Columns<'g, S::Entity>,
}

pub type Permitted<S> = Restricted<'static, S>;

impl<S: LinqSource + Clone> Clone for Restricted<'_, S> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            parts: self.parts.clone(),
            columns: self.columns.clone(),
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
    type Base: NarrowScope<Entity = Self::Entity>;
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

impl<S: NarrowScope> IntoRestricted for Restricted<'_, S> {
    type Base = S;
    fn into_restricted<'g>(self) -> Restricted<'g, S>
    where
        Self: 'g,
    {
        self
    }
}

impl<S: NarrowScope + Clone> IntoRestricted for &Restricted<'_, S> {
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
    pub fn permit(mut self, permit: &Permit<S::Entity>) -> Self
    where
        S: NarrowScope,
    {
        for part in &permit.parts {
            if !self.parts.iter().any(|p| Arc::ptr_eq(p, part)) {
                self.source = self.source.narrow(part);
                self.parts.push(part.clone());
            }
        }
        for guard in &permit.columns.0 {
            if !self.columns.0.iter().any(|g| Arc::ptr_eq(g, guard)) {
                self.columns.0.push(guard.clone());
            }
        }
        self
    }

    /// Access to column decisions and presentation, never to mandatory predicates.
    pub fn columns(&self) -> &Columns<'g, S::Entity> {
        &self.columns
    }

    /// Validate a refused row question before reporting its preparation error.
    pub fn validate_rows(&self, plan: &LogicalPlan<S::Entity>) -> Result<(), Denied> {
        self.columns.check_access(plan, false)
    }

    fn with_guard<Ctx: Sync + 'g>(
        mut self,
        guard: &'g Guard<Ctx>,
        context: &'g Ctx,
    ) -> Self {
        self.columns.0.push(Arc::new(StoredGuard {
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
            parts: permit.parts.clone(),
            columns: permit.columns.clone(),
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

// The source already owns every mandatory predicate. Check only the caller's question.
impl<R, S, Mon, F, Op> QuestionSync<R, Mon, GuardedFamily<F>> for Op
where
    R: LinqSource<Entity = S::Entity, Family = GuardedFamily<F>>
        + IntoRestricted<Entity = S::Entity, Base = S>,
    S: LinqSource<Family = F>,
    Op: QuestionSync<S, Mon, F> + Terminal,
{
    type Item = Op::Item;
    type Output = Op::Output;
    type Error = GuardedError<Op::Error>;

    fn answer_sync(
        question: &Question<R::Entity, Self>,
        source: R,
        monitor: Mon,
    ) -> Result<(Self::Output, RunReport), Self::Error>
    where
        Mon: Observe<Self::Item>,
    {
        let source = source.into_restricted();
        match source.columns.check_question(question.plan(), question.terminal()) {
            Ok(()) => Op::answer_sync(question, source.source, monitor)
                .map_err(GuardedError::Source),
            Err(denied) => {
                let err = GuardedError::Denied(denied);
                fail_monitor::<Self::Item, _, _>(monitor, &err);
                Err(err)
            }
        }
    }
}

impl<R, S, Mon, F, Op, Q> QuestionAsync<R, Mon, GuardedFamily<F>, Q> for Op
where
    R: LinqSource<Entity = S::Entity, Family = GuardedFamily<F>>
        + IntoRestricted<Entity = S::Entity, Base = S>,
    S: LinqSource<Family = F>,
    Q: Binding<Entity = S::Entity, Op = Op>,
    Op: QuestionAsync<S, Mon, F, Q> + Terminal,
{
    type Item = Op::Item;
    type Output = Op::Output;
    type Error = GuardedError<Op::Error>;
    type Fut = PrecheckedFuture<Op::Fut, Self::Error, Op::Error>;

    fn answer_async(binding: Q, source: R, monitor: Mon) -> Self::Fut
    where
        Mon: Observe<Self::Item>,
    {
        let q = binding.question();
        let source = source.into_restricted();
        match source.columns.check_question(q.plan(), q.terminal()) {
            Ok(()) => PrecheckedFuture::Running(Op::answer_async(binding, source.source, monitor), GuardedError::Source),
            Err(denied) => {
                fail_monitor::<Self::Item, _, _>(monitor, &denied);
                PrecheckedFuture::Failed(Some(GuardedError::Denied(denied)))
            }
        }
    }
}

#[doc(hidden)]
pub struct GuardedNextFuture<Fut>(Fut);

impl<Fut, Item, Err> Future for GuardedNextFuture<Fut>
where
    Fut: Future<Output = Result<Option<Item>, Err>> + Unpin,
{
    type Output = Result<Option<Item>, GuardedError<Err>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().0)
            .poll(cx)
            .map_err(GuardedError::Source)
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
            S: RowSource<Out, Mode> + NarrowScope $(+ $extra)?,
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
                if let Err(denied) = source.columns.check_access(&plan, true) {
                    return GuardedOpenFuture::Denied(Some(denied));
                }
                GuardedOpenFuture::Opening(
                    source.source
                        .open_rows_with_options(plan, exact_output_total),
                )
            }
        }

        impl<'g, S, Out, Mode> SyncRowSource<Out, Mode> for $receiver
        where
            S: SyncRowSource<Out, Mode> + NarrowScope $(+ $extra)?,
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
                source.columns.check_access(&plan, true)?;
                let (facts, cursor) = source
                    .source
                    .open_rows_sync_with_options(plan, exact_output_total)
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
    use std::task::{Context, Poll, Waker};

    fn block_on_ready<F: Future>(fut: F) -> F::Output {
        let mut cx = Context::from_waker(Waker::noop());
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

        fn scoped_filter(self, filter: &Filter<T>) -> Self {
            self.narrow(filter)
        }
    }

    impl<T: Queryable> NarrowScope for AsyncMockSource<T> {
        fn narrow(mut self, filter: &Filter<T>) -> Self {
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

    struct MockAggregateFuture<T: Queryable, Out>(
        Option<(Vec<T>, Filter<T>, Question<T, Measures<Out>>)>,
    );

    impl<T: Queryable, Out> Unpin for MockAggregateFuture<T, Out> {}

    impl<T: Queryable, Out: FromRow> Future for MockAggregateFuture<T, Out> {
        type Output = Result<Out, EvalError>;

        fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            let (rows, scope, question) = self.0.take().expect("polled after completion");
            Poll::Ready(rows.scoped_filter(&scope).ask(&question).run())
        }
    }

    impl<T: Queryable + Send> AsyncExecutor for AsyncMockSource<T> {
        type Error = EvalError;
        type FetchFuture<Out: FromRow> = MockFetchFuture<T, Out>;
        type CountFuture = MockCountFuture<T>;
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

        fn aggregate_async<Out: FromRow>(
            self,
            question: Question<Self::Entity, Measures<Out>>,
        ) -> Self::AggregateFuture<Out> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            MockAggregateFuture(Some((self.rows, self.scope, question)))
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
        let guard = Guard::allow_unclassified().with(OrderPolicy);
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
        let guard = Guard::allow_unclassified().with(OrderPolicy);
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
        let guard = Guard::allow_unclassified().with(OrderPolicy);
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
        let guard = Guard::allow_unclassified().with(OrderPolicy);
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
        let guard = Guard::allow_unclassified().with(OrderPolicy);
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
                .check(checked.clone().count().plan(), &low)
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
            fn veil(&self, column: &ColumnDef, _: &Ctx) -> Option<Veil<Ctx>> {
                if column.note("guard", "class") != Some("finance.budget") { return None; }
                Some(|value, _| match value {
                    Scalar::Decimal(d) if *d >= Decimal::new(200, 0) => ">=200".into(),
                    Scalar::Decimal(_) => "<200".into(),
                    _ => "[REDACTED]".into(),
                })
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

        let base = Guard::allow_unclassified().with(OrderPolicy);
        assert_eq!(base.present(budget_col, &val, &low), "[REDACTED]");
        assert_eq!(base.present(budget_col, &val, &finance), "150.5");
        let masked = Guard::allow_unclassified().with(OrderPolicy).with(Mask);
        assert_eq!(masked.present(budget_col, &val, &finance), "0");
        let redacted = Guard::allow_unclassified().with(OrderPolicy).with(Redact);
        assert_eq!(redacted.present(budget_col, &val, &finance), "[REDACTED]");
        let banded = Guard::allow_unclassified().with(OrderPolicy).with(BandVeil);
        assert_eq!(banded.present(budget_col, &val, &finance), "<200");
    }

    #[test]
    fn permit_unifies_sealed_row_scope_and_erased_column_guard() {
        let orders = sample_orders();
        let guard = Guard::allow_unclassified().with(OrderPolicy).with(Mask);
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
            Permit::from_guard(Guard::<Ctx>::allow_unclassified(), Ctx::default());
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

    /// An audit writes the values its rules read into each explanation as text.
    #[cfg(feature = "policy")]
    #[test]
    fn a_guarded_audit_needs_explain_access_and_refuses_a_masked_column() {
        use crate::policy::Policy;

        let orders = sample_orders();
        let budget = Policy::<Order>::new()
            .must("BUDGET", "a budget stays under 200", |o| o.budget < Decimal::new(200, 0))
            .unwrap();
        let region = Policy::<Order>::new()
            .must("REGION", "an order ships within NA", |o| o.region == "NA")
            .unwrap();
        // An audit reads whole rows, so the caller holds every clearance.
        let cleared = || Ctx { allow_pii: true, allow_budget: true, ..Ctx::default() };

        // The guard is asked about `Explain`, and a permitted caller reads the value.
        let guard = Guard::allow_unclassified().with(OrderPolicy);
        let ctx = cleared();
        let audited = orders.as_slice().guarded(&guard, &ctx).audit(&budget).run().unwrap();
        assert_eq!(audited.len(), 1);
        assert_eq!(audited[0].1[0].clauses[0].actual, [("budget".to_owned(), "249.5".to_owned())]);
        // Two classified columns are read into the row, and `budget` is filtered and explained.
        assert_eq!(ctx.order_audits.load(Ordering::SeqCst), 4);

        // A caller without the clearance is refused before any row is read.
        let low = Ctx::default();
        let denied = orders.as_slice().guarded(&guard, &low).audit(&budget).run().unwrap_err();
        assert!(matches!(denied, GuardedError::Denied(_)));

        // A masked column cannot be explained in clear, on the synchronous and awaited paths.
        let masked = Guard::allow_unclassified().with(OrderPolicy).with(Mask);
        let ctx = cleared();
        let refusal = |denied: GuardedError<EvalError>| match denied {
            GuardedError::Denied(d) => (d.field, d.usage),
            other => panic!("{other}"),
        };
        let sync = orders.as_slice().guarded(&masked, &ctx).audit(&budget).run().unwrap_err();
        assert_eq!(refusal(sync), ("budget".to_owned(), ColumnUsage::Explain));
        let awaited = block_on_ready(orders.as_slice().guarded(&masked, &ctx).audit(&budget).into_future());
        assert_eq!(refusal(awaited.unwrap_err()), ("budget".to_owned(), ColumnUsage::Explain));
        assert_eq!(ctx.order_audits.load(Ordering::SeqCst), 0);

        // Rules over other columns are still audited, and the masked value stays out of the text.
        let audited = orders.as_slice().guarded(&masked, &ctx).audit(&region).run().unwrap();
        assert_eq!(audited.len(), 1);
        assert!(!format!("{:?}", audited[0].1).contains("249.5"));
        // The explanation of a masked column is written through the handle's presentation.
        let handle = orders.as_slice().guarded(&masked, &ctx);
        let shown = budget.explain_with(&orders[1], handle.columns());
        assert_eq!(shown[0].clauses[0].actual, [("budget".to_owned(), "0".to_owned())]);
    }
}
