use super::*;
use super::permit::StoredGuard;

/// Execution family marker for boundary [`Restricted`] and [`Permitted`] handles.
#[doc(hidden)]
pub struct GuardedFamily<F>(PhantomData<fn() -> F>);

/// A single-entity base source bound to flat row and column restrictions at the boundary.
///
/// Over reusable handles (`Scoped<&[T]>`, `ScopedTable`, `ScopedCollection`, `ScopedEntries`),
/// `&Restricted<'g, S>` implements [`LinqSource`], so querying, counting, or streaming a
/// `Restricted` / [`Permitted`] handle borrows it automatically without consuming it.
/// Over one-shot handles (`Scoped<Owned<C>>`, `ScopedFeed<S>`), `Restricted<'g, S>` executes
/// once by value.
pub struct Restricted<'g, S: NarrowScope> {
    pub(super) source: S,
    pub(super) parts: Vec<Arc<Rule<S::Entity>>>,
    pub(super) columns: Columns<'g, S::Entity>,
}

/// Internal owned runnable wrapper around [`Restricted`] used by wire compilation handles.
#[doc(hidden)]
pub struct OwnedRestricted<'g, S: NarrowScope>(pub(crate) Restricted<'g, S>);

pub type Permitted<S> = Restricted<'static, S>;

impl<S: NarrowScope + Clone> Clone for Restricted<'_, S> {
    fn clone(&self) -> Self {
        Self {
            source: self.source.clone(),
            parts: self.parts.clone(),
            columns: self.columns.clone(),
        }
    }
}

impl<S: NarrowScope + Clone> Clone for OwnedRestricted<'_, S> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<'g, S: NarrowScope> OwnedRestricted<'g, S> {
    pub fn permit(self, permit: &Permit<S::Entity>) -> Self {
        Self(self.0.add_permit(permit))
    }

    pub fn columns(&self) -> &Columns<'g, S::Entity> {
        self.0.columns()
    }

    pub fn validate_rows(&self, plan: &LogicalPlan<S::Entity>) -> Result<(), Denied> {
        self.0.validate_rows(plan)
    }
}

impl<S: OneShotSource> LinqSource for Restricted<'_, S> {
    type Entity = <S as NarrowScope>::Entity;
    type Family = GuardedFamily<S::Family>;
}

impl<S: ReusableScope> LinqSource for &Restricted<'_, S> {
    type Entity = S::Entity;
    type Family = GuardedFamily<S::Family>;
}

impl<S: NarrowScope> LinqSource for OwnedRestricted<'_, S> {
    type Entity = S::Entity;
    type Family = GuardedFamily<<S::OwnedSource as LinqSource>::Family>;
}

/// Convert a base or already-restricted single-entity source into an owned boundary binding.
#[doc(hidden)]
pub trait IntoRestricted: Sized {
    type Entity: Queryable;
    type Base: NarrowScope<Entity = Self::Entity>;
    fn into_restricted<'g>(self) -> OwnedRestricted<'g, Self::Base>
    where
        Self: 'g;
}

impl<R: ScopeExt> IntoRestricted for R {
    type Entity = R::Entity;
    type Base = R::Scoped;

    fn into_restricted<'g>(self) -> OwnedRestricted<'g, Self::Base>
    where
        Self: 'g,
    {
        OwnedRestricted(Restricted::from_scope(self, &Permit::unrestricted()))
    }
}

impl<S: NarrowScope> IntoRestricted for Restricted<'_, S> {
    type Entity = S::Entity;
    type Base = S;
    fn into_restricted<'g>(self) -> OwnedRestricted<'g, S>
    where
        Self: 'g,
    {
        OwnedRestricted(self)
    }
}

impl<S: ReusableScope> IntoRestricted for &Restricted<'_, S> {
    type Entity = S::Entity;
    type Base = S;
    fn into_restricted<'g>(self) -> OwnedRestricted<'g, S>
    where
        Self: 'g,
    {
        OwnedRestricted(self.clone())
    }
}

impl<S: NarrowScope> IntoRestricted for OwnedRestricted<'_, S> {
    type Entity = S::Entity;
    type Base = S;
    fn into_restricted<'g>(self) -> OwnedRestricted<'g, S>
    where
        Self: 'g,
    {
        self
    }
}

/// Internal split contract turning any runnable restricted source (`Restricted<OneShot>`,
/// `&Restricted<Reusable>`, or `OwnedRestricted<S>`) into its underlying `LinqSource` after
/// verifying column policies.
#[doc(hidden)]
pub trait AsRestricted: LinqSource {
    type Inner: LinqSource<Entity = Self::Entity>;
    fn inner_ref(&self) -> Option<&Self::Inner> {
        None
    }
    fn split_restricted(
        self,
        check: impl FnOnce(&Columns<'_, Self::Entity>) -> Result<(), Denied>,
    ) -> Result<Self::Inner, Denied>;
}

impl<S: OneShotSource> AsRestricted for Restricted<'_, S> {
    type Inner = S;
    fn inner_ref(&self) -> Option<&S> {
        Some(&self.source)
    }
    fn split_restricted(
        self,
        check: impl FnOnce(&Columns<'_, Self::Entity>) -> Result<(), Denied>,
    ) -> Result<S, Denied> {
        check(&self.columns)?;
        Ok(self.source)
    }
}

impl<'r, S: ReusableScope> AsRestricted for &'r Restricted<'_, S> {
    type Inner = S::Borrowed<'r>;
    fn split_restricted(
        self,
        check: impl FnOnce(&Columns<'_, Self::Entity>) -> Result<(), Denied>,
    ) -> Result<Self::Inner, Denied> {
        check(&self.columns)?;
        Ok(self.source.borrow_source())
    }
}

impl<S: NarrowScope> AsRestricted for OwnedRestricted<'_, S> {
    type Inner = S::OwnedSource;
    fn split_restricted(
        self,
        check: impl FnOnce(&Columns<'_, Self::Entity>) -> Result<(), Denied>,
    ) -> Result<Self::Inner, Denied> {
        check(&self.0.columns)?;
        Ok(self.0.source.into_owned_source())
    }
}

impl<'g, S: NarrowScope> Restricted<'g, S> {
    fn from_scope<R: ScopeExt<Entity = S::Entity, Scoped = S>>(
        source: R,
        permit: &Permit<S::Entity>,
    ) -> Self {
        Self {
            source: source.scoped_filter(&permit.scope),
            parts: permit.parts.clone(),
            columns: permit.columns.clone(),
        }
    }

    pub(crate) fn add_permit(mut self, permit: &Permit<S::Entity>) -> Self {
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
        let identity = (
            Arc::as_ptr(&guard.contributors) as usize,
            context as *const Ctx as usize,
        );
        if !self.columns.0.iter().any(|existing| existing.identity() == Some(identity)) {
            self.columns.0.push(Arc::new(StoredGuard {
                guard: guard.clone(),
                context,
            }));
        }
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
/// let (related, _) = tasks.take(1).with(tasks.on(|a, b| a.id == b.id)).into_parts();
/// let _ = related.permit(&Permit::<Task>::unrestricted());
/// ```
pub trait PermitSourceExt: Sized {
    type Entity: Queryable;
    type ScopedOut;
    type PermittedOut;

    /// Apply only the mandatory row predicate for a trusted query or join input.
    fn scoped_permit(self, permit: &Permit<Self::Entity>) -> Self::ScopedOut;

    /// Seal the row scope once and retain grant identities for later narrowing.
    fn permit(self, permit: &Permit<Self::Entity>) -> Self::PermittedOut;
}

impl<R: ScopeExt> PermitSourceExt for R {
    type Entity = R::Entity;
    type ScopedOut = R::Scoped;
    type PermittedOut = Permitted<R::Scoped>;

    fn scoped_permit(self, permit: &Permit<Self::Entity>) -> Self::ScopedOut {
        self.scoped_filter(&permit.scope)
    }

    fn permit(self, permit: &Permit<Self::Entity>) -> Self::PermittedOut {
        Restricted::from_scope(self, permit)
    }
}

impl<'g, S: OneShotSource> PermitSourceExt for Restricted<'g, S> {
    type Entity = <S as NarrowScope>::Entity;
    type ScopedOut = S;
    type PermittedOut = Restricted<'g, S>;

    fn scoped_permit(self, permit: &Permit<Self::Entity>) -> S {
        self.source.narrow(&permit.scope)
    }

    fn permit(self, permit: &Permit<Self::Entity>) -> Restricted<'g, S> {
        self.add_permit(permit)
    }
}

impl<'g, S: ReusableScope> PermitSourceExt for &Restricted<'g, S> {
    type Entity = S::Entity;
    type ScopedOut = S;
    type PermittedOut = Restricted<'g, S>;

    fn scoped_permit(self, permit: &Permit<Self::Entity>) -> S {
        self.source.clone().narrow(&permit.scope)
    }

    fn permit(self, permit: &Permit<Self::Entity>) -> Restricted<'g, S> {
        self.clone().add_permit(permit)
    }
}

/// Attach a borrowed [`Guard`] and a shareable (`Sync`) context at a base single-entity source boundary.
pub trait GuardSourceExt<'g, G: 'g, Ctx: 'g>: Sized {
    type Output;

    fn guarded(self, guard: &'g G, context: &'g Ctx) -> Self::Output;
}

impl<'g, R: ScopeExt, Ctx: Sync + 'g> GuardSourceExt<'g, Guard<Ctx>, Ctx> for R {
    type Output = Restricted<'g, R::Scoped>;

    fn guarded(self, guard: &'g Guard<Ctx>, context: &'g Ctx) -> Self::Output {
        Restricted::from_scope(self, &Permit::unrestricted()).with_guard(guard, context)
    }
}

impl<'orig: 'g, 'g, S: OneShotSource, Ctx: Sync + 'g> GuardSourceExt<'g, Guard<Ctx>, Ctx>
    for Restricted<'orig, S>
{
    type Output = Restricted<'g, S>;

    fn guarded(self, guard: &'g Guard<Ctx>, context: &'g Ctx) -> Self::Output {
        let narrowed: Restricted<'g, S> = self;
        narrowed.with_guard(guard, context)
    }
}

impl<'orig: 'g, 'g, S: ReusableScope, Ctx: Sync + 'g> GuardSourceExt<'g, Guard<Ctx>, Ctx>
    for &Restricted<'orig, S>
{
    type Output = Restricted<'g, S>;

    fn guarded(self, guard: &'g Guard<Ctx>, context: &'g Ctx) -> Self::Output {
        let narrowed: Restricted<'g, S> = self.clone();
        narrowed.with_guard(guard, context)
    }
}

