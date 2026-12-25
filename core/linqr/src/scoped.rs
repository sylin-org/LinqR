//! Sealed mandatory row scoping for in-memory and streaming sources.
//!
//! [`Scoped`] keeps its [`Rule`] private so user query stages — including alternatives and
//! leading `.take(..)` / `.skip(..)` windows — can never inspect, widen, or bypass it.
//! Storage enforces mandatory row filters on each relation before lowering its user stages.

use crate::collections::{MemSource, Owned, try_run};
use crate::entity::{FromRow, Queryable};
use crate::ir::{EvalError, LogicalPlan, OrderState, Plan, Rule};
use crate::query::{Executor, Fetch, IntoFilter, LinqSource};
use crate::question::{Measures, Question};
use std::borrow::Borrow;

/// A source carrying a private mandatory row filter ahead of stage 0.
///
/// Over reusable sources (`&[T]`, `&Vec<T>`, etc.), `&Scoped<S>` implements [`LinqSource`], so
/// querying, counting, streaming, joining, or calling `locally` on a `Scoped` handle borrows it
/// automatically without consuming it. Over one-shot [`Owned`] collections, `Scoped<Owned<C>>`
/// implements [`LinqSource`] by value and moves surviving elements out on execution.
pub struct Scoped<S: LinqSource> {
    source: S,
    filter: Rule<S::Entity>,
}

/// Internal by-value runnable wrapper around [`Scoped`] used for owned query execution and inline
/// join arguments while keeping reusable [`Scoped`] handles auto-borrowed on `.` method calls.
#[doc(hidden)]
pub struct OwnedScoped<S: LinqSource>(pub(crate) Scoped<S>);

impl<S: LinqSource + Clone> Clone for Scoped<S> {
    fn clone(&self) -> Self {
        Self::new(self.source.clone(), self.filter.clone())
    }
}

impl<S: LinqSource + Clone> Clone for OwnedScoped<S> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<S: LinqSource> LinqSource for OwnedScoped<S> {
    type Entity = S::Entity;
    type Family = S::Family;
}

impl<S: LinqSource> crate::FirstRow for OwnedScoped<S> {}

impl<C> LinqSource for Scoped<Owned<C>>
where
    Owned<C>: MemSource,
{
    type Entity = <Owned<C> as LinqSource>::Entity;
    type Family = <Owned<C> as LinqSource>::Family;
}

impl<S: LinqSource> crate::FirstRow for Scoped<S> where Self: LinqSource {}

impl<S: LinqSource + Clone> LinqSource for &Scoped<S> {
    type Entity = S::Entity;
    type Family = S::Family;
}

impl<S: LinqSource + Clone> crate::FirstRow for &Scoped<S> {}

impl<S: LinqSource> Scoped<S> {
    pub(crate) fn new(source: S, mandatory_scope: Rule<S::Entity>) -> Self {
        Self {
            source,
            filter: mandatory_scope,
        }
    }

    pub(crate) fn into_scoped_parts(self) -> (S, Rule<S::Entity>) {
        (self.source, self.filter)
    }
}

/// Marker for base in-memory collections that accept mandatory row scopes and boundary permits.
/// Intermediate pipeline nodes (`MemoryRelated`, `JoinedSource`, `Aggregated`, projected `Query`)
/// intentionally do not implement this trait so scopes cannot attach mid-pipeline after a window.
#[doc(hidden)]
pub trait BaseMemSource: MemSource {}

/// An already scoped handle can only narrow its input.
pub trait NarrowScope {
    /// Entity type produced by this scoped handle.
    type Entity: Queryable;
    #[doc(hidden)]
    type OwnedSource: LinqSource<Entity = Self::Entity>;

    /// Intersects the sealed mandatory row filter with `filter`.
    fn narrow(self, filter: &Rule<Self::Entity>) -> Self;

    #[doc(hidden)]
    fn into_owned_source(self) -> Self::OwnedSource;
}

/// Marker for one-shot handles whose input is consumed on execution (`Scoped<Owned<C>>`, `ScopedFeed<S>`).
#[doc(hidden)]
pub trait OneShotSource: NarrowScope + LinqSource<Entity = <Self as NarrowScope>::Entity> {}

/// Marker for reusable scoped handles whose queries execute through `&Self` without consuming the handle.
#[doc(hidden)]
pub trait ReusableScope: NarrowScope + Clone {
    type Family;
    type Borrowed<'r>: LinqSource<Entity = Self::Entity, Family = Self::Family>
    where
        Self: 'r;

    fn borrow_source(&self) -> Self::Borrowed<'_>;
}

impl<S: LinqSource> NarrowScope for Scoped<S> {
    type Entity = S::Entity;
    type OwnedSource = OwnedScoped<S>;

    fn narrow(self, filter: &Rule<Self::Entity>) -> Self {
        Self::new(self.source, self.filter & filter)
    }

    fn into_owned_source(self) -> Self::OwnedSource {
        OwnedScoped(self)
    }
}

impl<S: LinqSource> NarrowScope for OwnedScoped<S> {
    type Entity = S::Entity;
    type OwnedSource = Self;

    fn narrow(self, filter: &Rule<Self::Entity>) -> Self {
        Self(self.0.narrow(filter))
    }

    fn into_owned_source(self) -> Self::OwnedSource {
        self
    }
}

impl<C> OneShotSource for Scoped<Owned<C>> where Owned<C>: MemSource {}

impl<S: LinqSource + Clone> ReusableScope for Scoped<S> {
    type Family = S::Family;
    type Borrowed<'r>
        = &'r Self
    where
        Self: 'r;

    fn borrow_source(&self) -> &Self {
        self
    }
}

/// Shared capture and validation for a sealed source. Each provider
/// determines where its private filter belongs (for example, on a join input).
pub trait ScopeExt: LinqSource {
    /// Scoped handle type returned after sealing a mandatory row filter.
    type Scoped: NarrowScope<Entity = Self::Entity>;

    /// Seals `self` with a mandatory row filter captured from `f`.
    fn scoped<R, F>(self, f: F) -> Self::Scoped
    where
        R: IntoFilter<Self::Entity>,
        F: Fn(&<Self::Entity as Queryable>::Proxy) -> R,
    {
        self.seal(&Self::Entity::rule(f))
    }

    /// Source hook for sealing a rule before the first caller stage.
    #[doc(hidden)]
    fn seal(self, filter: &Rule<Self::Entity>) -> Self::Scoped;
}

/// Apply a rule or a permit before any caller stage. Repeated grants only narrow access.
///
/// A window cannot serve as an access rule.
///
/// ```compile_fail
/// use linqr::prelude::*;
/// #[derive(Queryable)]
/// struct Task { id: i64 }
/// let rows = vec![Task { id: 1 }];
/// let _ = rows.under(&Task::rule(|t| t.id > 0).take(1));
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be restricted with `{G}` via `.under(...)`",
    note = "pass a `&Rule<T>`, `&Permit<T>`, or `guard.on(&ctx)` to a base source or `Question`; staged windows and derived joins cannot acquire a new scope mid-pipeline"
)]
pub trait Under<G>: Sized {
    /// Restricted handle or checked question produced by applying `G`.
    type Output;
    /// Applies the row rule or permit `grant` to `self`.
    fn under(self, grant: G) -> Self::Output;
}

impl<S: ScopeExt> Under<&Rule<S::Entity>> for S {
    type Output = S::Scoped;

    fn under(self, rule: &Rule<S::Entity>) -> Self::Output {
        self.seal(rule)
    }
}

impl<S: ScopeExt> Under<Rule<S::Entity>> for S {
    type Output = S::Scoped;

    fn under(self, rule: Rule<S::Entity>) -> Self::Output {
        self.seal(&rule)
    }
}

impl<S: BaseMemSource> ScopeExt for S {
    type Scoped = Scoped<S>;

    fn seal(self, filter: &Rule<S::Entity>) -> Self::Scoped {
        Scoped::new(self, filter.clone())
    }
}

impl<S: LinqSource + Clone> ScopeExt for &Scoped<S> {
    type Scoped = Scoped<S>;

    fn seal(self, filter: &Rule<S::Entity>) -> Self::Scoped {
        self.clone().narrow(filter)
    }
}

// Owned collections move their rows. Narrowing them never requires a clone.
impl<C> ScopeExt for Scoped<Owned<C>>
where
    Owned<C>: MemSource,
{
    type Scoped = Self;

    fn seal(self, filter: &Rule<Self::Entity>) -> Self {
        self.narrow(filter)
    }
}

impl<S: MemSource> Scoped<S> {
    fn check_input(&self) -> Result<(), EvalError> {
        self.source.validate_input()?;
        self.filter.validate()
    }

    fn known_exact_len(&self) -> Option<usize> {
        if self.filter.is_identity() {
            self.source.exact_len()
        } else {
            None
        }
    }

    fn direct_rows(&self) -> Option<crate::collections::prepared::Rows<'_, S::Entity>> {
        if self.filter.is_identity() {
            self.source.as_rows()
        } else {
            None
        }
    }

    fn counts_own_input(&self) -> bool {
        self.filter.is_identity() && self.source.cursor_counts_own_input()
    }
}

impl<S: MemSource> MemSource for OwnedScoped<S> {
    type Item = S::Item;
    const ORDER: OrderState = S::ORDER;

    fn validate_input(&self) -> Result<(), EvalError> {
        self.0.check_input()
    }

    fn exact_len(&self) -> Option<usize> {
        self.0.known_exact_len()
    }

    fn as_rows(&self) -> Option<crate::collections::prepared::Rows<'_, Self::Entity>> {
        self.0.direct_rows()
    }

    fn cursor_counts_own_input(&self) -> bool {
        self.0.counts_own_input()
    }

    fn open_mem_cursor<'a, Out: 'a>(
        self,
        plan: LogicalPlan<Self::Entity>,
        facts: crate::monitor::RunFacts,
        map: impl FnMut(Self::Item, &LogicalPlan<Self::Entity>) -> Result<Out, EvalError> + 'a,
    ) -> Result<
        (
            crate::monitor::RunFacts,
            crate::collections::MemRowCursor<'a, Out>,
        ),
        EvalError,
    >
    where
        Self: 'a,
        Self::Item: 'a,
    {
        self.0.check_input()?;
        let merged = if self.0.filter.is_identity() {
            plan
        } else {
            prepend_scope_logical(&self.0.filter, &plan)
        };
        self.0.source.open_mem_cursor(merged, facts, map)
    }

    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        try_run(self.0.source, &self.0.filter)
    }

    fn try_visit_until(
        self,
        mut visit: impl FnMut(Self::Item) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        if self.0.filter.is_identity() {
            return self.0.source.try_visit_until(visit);
        }
        let mut keep = crate::collections::keeper(self.0.filter.prepare()?);
        self.0.source.try_visit_until(|item| {
            if keep(item.borrow())? {
                visit(item)
            } else {
                Ok(true)
            }
        })
    }

    fn try_for_each_item(
        self,
        mut visit: impl FnMut(Self::Item) -> Result<(), EvalError>,
    ) -> Result<(), EvalError> {
        self.try_visit_until(|item| visit(item).map(|()| true))
    }
}

impl<C> MemSource for Scoped<Owned<C>>
where
    Owned<C>: MemSource,
{
    type Item = <Owned<C> as MemSource>::Item;
    const ORDER: OrderState = <Owned<C> as MemSource>::ORDER;

    fn validate_input(&self) -> Result<(), EvalError> {
        self.check_input()
    }

    fn exact_len(&self) -> Option<usize> {
        self.known_exact_len()
    }

    fn as_rows(&self) -> Option<crate::collections::prepared::Rows<'_, Self::Entity>> {
        self.direct_rows()
    }

    fn cursor_counts_own_input(&self) -> bool {
        self.counts_own_input()
    }

    fn open_mem_cursor<'a, Out: 'a>(
        self,
        plan: LogicalPlan<Self::Entity>,
        facts: crate::monitor::RunFacts,
        map: impl FnMut(Self::Item, &LogicalPlan<Self::Entity>) -> Result<Out, EvalError> + 'a,
    ) -> Result<
        (
            crate::monitor::RunFacts,
            crate::collections::MemRowCursor<'a, Out>,
        ),
        EvalError,
    >
    where
        Self: 'a,
        Self::Item: 'a,
    {
        OwnedScoped(self).open_mem_cursor(plan, facts, map)
    }

    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        OwnedScoped(self).try_into_items()
    }

    fn try_visit_until(
        self,
        visit: impl FnMut(Self::Item) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        OwnedScoped(self).try_visit_until(visit)
    }

    fn try_for_each_item(
        self,
        visit: impl FnMut(Self::Item) -> Result<(), EvalError>,
    ) -> Result<(), EvalError> {
        OwnedScoped(self).try_for_each_item(visit)
    }
}

impl<S: MemSource + Clone> MemSource for &Scoped<S> {
    type Item = S::Item;
    const ORDER: OrderState = S::ORDER;

    fn validate_input(&self) -> Result<(), EvalError> {
        self.check_input()
    }

    fn exact_len(&self) -> Option<usize> {
        self.known_exact_len()
    }

    fn as_rows(&self) -> Option<crate::collections::prepared::Rows<'_, Self::Entity>> {
        self.direct_rows()
    }

    fn cursor_counts_own_input(&self) -> bool {
        self.counts_own_input()
    }

    fn try_into_items(self) -> Result<Vec<Self::Item>, EvalError> {
        OwnedScoped(Scoped::clone(self)).try_into_items()
    }

    fn open_mem_cursor<'a, Out: 'a>(
        self,
        plan: LogicalPlan<Self::Entity>,
        facts: crate::monitor::RunFacts,
        map: impl FnMut(Self::Item, &LogicalPlan<Self::Entity>) -> Result<Out, EvalError> + 'a,
    ) -> Result<
        (
            crate::monitor::RunFacts,
            crate::collections::MemRowCursor<'a, Out>,
        ),
        EvalError,
    >
    where
        Self: 'a,
        Self::Item: 'a,
    {
        OwnedScoped(Scoped::clone(self)).open_mem_cursor(plan, facts, map)
    }

    fn try_visit_until(
        self,
        visit: impl FnMut(Self::Item) -> Result<bool, EvalError>,
    ) -> Result<(), EvalError> {
        OwnedScoped(Scoped::clone(self)).try_visit_until(visit)
    }

    fn try_for_each_item(
        self,
        visit: impl FnMut(Self::Item) -> Result<(), EvalError>,
    ) -> Result<(), EvalError> {
        OwnedScoped(Scoped::clone(self)).try_for_each_item(visit)
    }
}

impl<S: Executor + Clone> Executor for &Scoped<S> {
    type Error = S::Error;

    fn exec_fetch<Out: FromRow>(
        &self,
        plan: &LogicalPlan<Self::Entity>,
        fetch: Fetch,
    ) -> Result<Vec<Out>, Self::Error> {
        let merged = if self.filter.is_identity() {
            plan.clone()
        } else {
            prepend_scope_logical(&self.filter, plan)
        };
        self.source.exec_fetch(&merged, fetch)
    }

    fn exec_count(&self, plan: &LogicalPlan<Self::Entity>) -> Result<usize, Self::Error> {
        let merged = if self.filter.is_identity() {
            plan.clone()
        } else {
            prepend_scope_logical(&self.filter, plan)
        };
        self.source.exec_count(&merged)
    }

    fn exec_aggregate<Out: FromRow>(
        &self,
        question: &Question<Self::Entity, Measures<Out>>,
    ) -> Result<Out, Self::Error> {
        if self.filter.is_identity() {
            return self.source.exec_aggregate(question);
        }
        let scoped_q = Question::new(
            prepend_scope_logical(&self.filter, question.plan()),
            question.terminal().clone(),
        );
        self.source.exec_aggregate(&scoped_q)
    }
}

/// Prepends the mandatory rule ahead of every caller stage.
#[doc(hidden)]
pub fn prepend_scope_logical<T: Queryable>(
    scope: &Rule<T>,
    user_plan: &LogicalPlan<T>,
) -> LogicalPlan<T> {
    scope.clone().append_logical(user_plan)
}

/// Typed [`Plan`] form of [`prepend_scope_logical`].
#[doc(hidden)]
pub fn prepend_scope_plan<T: Queryable, Out, M>(
    scope: &Rule<T>,
    user_plan: &Plan<T, Out, M>,
) -> Plan<T, Out, M> {
    Plan::from_logical(prepend_scope_logical(scope, user_plan))
}
