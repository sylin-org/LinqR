use super::*;
use crate::exec::{ExecAsync, ExecSync};

/// Execution family marker for boundary [`Restricted`] handles.
#[doc(hidden)]
pub struct GuardedFamily<F>(PhantomData<fn() -> F>);

/// A single-entity base source bound to flat row and column restrictions at the boundary.
///
/// Over reusable handles such as `Scoped<&[T]>`,
/// `&Restricted<'g, S>` implements [`LinqSource`], so querying, counting, or streaming a
/// `Restricted` handle borrows it automatically without consuming it.
/// Over one-shot handles such as `Scoped<Owned<C>>`, `Restricted<'g, S>` executes
/// once by value.
/// Join roles accept row rules only. A full permit cannot lose its column checks.
///
/// ```compile_fail
/// use linqr::prelude::*;
/// #[derive(Queryable)]
/// struct Task { id: i64 }
/// let tasks = vec![Task { id: 1 }];
/// let permit = Permit::from_guard(Guard::new(), ());
/// let guarded = tasks.under(&permit);
/// let _ = tasks.join(guarded.on(|a, b| a.id == b.id));
/// ```
///
/// A derived relation cannot acquire a permit after a window.
///
/// ```compile_fail
/// use linqr::prelude::*;
/// #[derive(Queryable)]
/// struct Task { id: i64 }
/// let tasks = vec![Task { id: 1 }];
/// let (related, _) = tasks.take(1).with(tasks.on(|a, b| a.id == b.id)).into_parts();
/// let _ = related.under(&Permit::<Task>::unrestricted());
/// ```
pub struct Restricted<'g, S: NarrowScope> {
    pub(super) source: S,
    pub(super) parts: Vec<Arc<Rule<S::Entity>>>,
    pub(super) columns: Columns<'g, S::Entity>,
}

/// Owned execution handle for a checked question.
#[doc(hidden)]
pub struct OwnedRestricted<'g, S: NarrowScope>(pub(crate) Restricted<'g, S>);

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
    pub fn columns(&self) -> &Columns<'g, S::Entity> {
        self.0.columns()
    }
}

impl<S: OneShotSource> LinqSource for Restricted<'_, S> {
    type Entity = <S as NarrowScope>::Entity;
    type Family = GuardedFamily<S::Family>;
}

impl<S: OneShotSource> crate::FirstRow for Restricted<'_, S> {}

impl<S: ReusableScope> LinqSource for &Restricted<'_, S> {
    type Entity = S::Entity;
    type Family = GuardedFamily<S::Family>;
}

impl<S: ReusableScope> crate::FirstRow for &Restricted<'_, S> {}

impl<S: NarrowScope> LinqSource for OwnedRestricted<'_, S> {
    type Entity = S::Entity;
    type Family = GuardedFamily<<S::OwnedSource as LinqSource>::Family>;
}

impl<S: NarrowScope> crate::FirstRow for OwnedRestricted<'_, S> {}

/// Convert a base or already-restricted single-entity source into an owned boundary binding.
#[doc(hidden)]
pub trait IntoRestricted: Sized {
    type Entity: Queryable;
    type Base: NarrowScope<Entity = Self::Entity>;
    fn into_restricted<'g>(self, permit: &Grant<'g, Self::Entity>) -> OwnedRestricted<'g, Self::Base>
    where
        Self: 'g;
}

impl<R: ScopeExt> IntoRestricted for R {
    type Entity = R::Entity;
    type Base = R::Scoped;

    fn into_restricted<'g>(self, permit: &Grant<'g, Self::Entity>) -> OwnedRestricted<'g, Self::Base>
    where
        Self: 'g,
    {
        OwnedRestricted(Restricted::from_scope(self, permit))
    }
}

impl<S: NarrowScope> IntoRestricted for Restricted<'_, S> {
    type Entity = S::Entity;
    type Base = S;
    fn into_restricted<'g>(self, permit: &Grant<'g, Self::Entity>) -> OwnedRestricted<'g, S>
    where
        Self: 'g,
    {
        OwnedRestricted(self.add_permit(permit))
    }
}

impl<S: ReusableScope> IntoRestricted for &Restricted<'_, S> {
    type Entity = S::Entity;
    type Base = S;
    fn into_restricted<'g>(self, permit: &Grant<'g, Self::Entity>) -> OwnedRestricted<'g, S>
    where
        Self: 'g,
    {
        self.clone().into_restricted(permit)
    }
}

/// Internal split contract turning any runnable restricted source (`Restricted<OneShot>`,
/// `&Restricted<Reusable>`, or `OwnedRestricted<S>`) into its underlying `LinqSource` after
/// verifying column policies.
#[doc(hidden)]
pub(super) trait AsRestricted: LinqSource {
    type Inner: LinqSource<Entity = Self::Entity>;
    fn split_restricted(
        self,
        check: impl FnOnce(&Columns<'_, Self::Entity>) -> Result<(), Denied>,
    ) -> Result<Self::Inner, Denied>;
}

impl<S: OneShotSource> AsRestricted for Restricted<'_, S> {
    type Inner = S;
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
        permit: &Grant<'g, S::Entity>,
    ) -> Self {
        Self {
            source: source.seal(&permit.scope),
            parts: permit.parts.clone(),
            columns: permit.columns.clone(),
        }
    }

    pub(crate) fn add_permit(mut self, permit: &Grant<'g, S::Entity>) -> Self {
        for part in &permit.parts {
            if !self.parts.iter().any(|p| Arc::ptr_eq(p, part)) {
                self.source = self.source.narrow(part);
                self.parts.push(part.clone());
            }
        }
        self.columns.extend(&permit.columns);
        self
    }

    fn add_rule(mut self, rule: &Rule<S::Entity>) -> Self {
        self.source = self.source.narrow(rule);
        self
    }

    /// Access to column decisions and presentation, never to mandatory predicates.
    pub fn columns(&self) -> &Columns<'g, S::Entity> {
        &self.columns
    }

    #[doc(hidden)]
    pub fn into_owned(self) -> OwnedRestricted<'g, S> {
        OwnedRestricted(self)
    }
}

// Full grants cannot be turned into join leaves. Only a bare row rule
// can use the source's ordinary scoped join implementation.
impl<'g, S: ScopeExt> Under<&Grant<'g, S::Entity>> for S {
    type Output = Restricted<'g, S::Scoped>;

    fn under(self, permit: &Grant<'g, S::Entity>) -> Self::Output {
        Restricted::from_scope(self, permit)
    }
}

impl<'a: 'g, 'g, S: OneShotSource> Under<&Grant<'g, <S as NarrowScope>::Entity>> for Restricted<'a, S> {
    type Output = Restricted<'g, S>;

    fn under(self, permit: &Grant<'g, <S as NarrowScope>::Entity>) -> Self::Output {
        self.add_permit(permit)
    }
}

impl<'a: 'g, 'g, S: ReusableScope> Under<&Grant<'g, S::Entity>> for &Restricted<'a, S> {
    type Output = Restricted<'g, S>;

    fn under(self, permit: &Grant<'g, S::Entity>) -> Self::Output {
        self.clone().add_permit(permit)
    }
}

impl<'g, S: OneShotSource> Under<&Rule<<S as NarrowScope>::Entity>> for Restricted<'g, S> {
    type Output = Self;

    fn under(self, rule: &Rule<<S as NarrowScope>::Entity>) -> Self {
        self.add_rule(rule)
    }
}

impl<'g, S: ReusableScope> Under<&Rule<S::Entity>> for &Restricted<'g, S> {
    type Output = Restricted<'g, S>;

    fn under(self, rule: &Rule<S::Entity>) -> Self::Output {
        self.clone().add_rule(rule)
    }
}

/// A reviewed question retains its permit, including the private row scope.
/// Execution checks the current grant together with any restrictions on the source.
pub struct Checked<'q, T: Queryable, K> {
    question: &'q Question<T, K>,
    permit: &'q Grant<'q, T>,
}

impl<T: Queryable, K: Terminal> Question<T, K> {
    /// Check the complete question without opening a source or reporting a read.
    pub fn under<'q>(&'q self, permit: &'q Grant<'q, T>) -> Result<Checked<'q, T, K>, Denied> {
        permit.columns.check_question(self, false)?;
        Ok(Checked { question: self, permit })
    }
}

impl<T: Queryable, K: Terminal> Checked<'_, T, K> {
    pub fn describe(&self) -> String {
        self.question.describe()
    }
}

// Bind the reviewed grant before the ordinary question reaches the executor.
// Keep the checked handle opaque. A bare Binding would expose the unguarded question.
impl<'a, T: Queryable, K, S, O, E: Display> ExecSync<S> for &'a Checked<'_, T, K>
where
    S: IntoRestricted<Entity = T> + 'a,
    &'a Question<T, K>: ExecSync<OwnedRestricted<'a, S::Base>, Output = O, Error = E>,
{
    type Item = ();
    type Output = O;
    type Error = E;

    fn exec_sync(self, source: S, _: ()) -> Result<(O, RunReport), E> {
        self.question.exec_sync(source.into_restricted(self.permit), ())
    }
}

impl<'a, T: Queryable, K, S, O, E: Display> ExecAsync<S> for &'a Checked<'_, T, K>
where
    S: IntoRestricted<Entity = T> + 'a,
    &'a Question<T, K>: ExecAsync<OwnedRestricted<'a, S::Base>, Output = O, Error = E>,
{
    type Item = ();
    type Output = O;
    type Error = E;
    type Fut = <&'a Question<T, K> as ExecAsync<OwnedRestricted<'a, S::Base>>>::Fut;

    fn exec_async(self, source: S, _: ()) -> Self::Fut {
        self.question.exec_async(source.into_restricted(self.permit), ())
    }
}
