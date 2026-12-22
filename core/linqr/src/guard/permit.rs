use super::*;

// ============================================================================
// Boundary capability `Permit<T>` & single-source `Restricted<'g, S>` gate
// ============================================================================

pub(super) trait Rule: Send + Sync {
    fn check(&self, column: &ColumnDef, usage: ColumnUsage) -> Result<(), Denied>;
    fn publish(&self, column: &ColumnDef, usage: ColumnUsage);
    fn replacement(&self, column: &ColumnDef, value: &Scalar, diagnostic: bool) -> Option<String>;
    fn veils(&self, column: &ColumnDef) -> bool;
    fn identity(&self) -> Option<(usize, usize)> {
        None
    }
}

pub(super) struct StoredGuard<Ctx, C> {
    pub(super) guard: Guard<Ctx>,
    pub(super) context: C,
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

    fn identity(&self) -> Option<(usize, usize)> {
        Some((
            Arc::as_ptr(&self.guard.contributors) as usize,
            self.context.borrow() as *const Ctx as usize,
        ))
    }
}

/// The column policies of a binding, without its row predicates.
pub struct Columns<'g, T: Queryable>(pub(super) Vec<Arc<dyn Rule + 'g>>, pub(super) PhantomData<fn() -> T>);

impl<T: Queryable> Clone for Columns<'_, T> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), PhantomData)
    }
}

impl<T: Queryable> Columns<'_, T> {
    pub(super) fn check_access(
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
    pub(super) fn check_question(&self, plan: &LogicalPlan<T>, terminal: &impl Terminal) -> Result<(), Denied> {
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

    /// Whether any bound guard contributor masks or redacts `column`.
    pub fn veils(&self, column: &ColumnDef) -> bool {
        self.0.iter().any(|g| g.veils(column))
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
    pub(super) parts: Vec<Arc<Filter<T>>>,
    pub(super) scope: Filter<T>,
    pub(super) columns: Columns<'static, T>,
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

    /// Combines this grant with `extra`, intersecting both sealed row scopes and keeping all
    /// column guards and veils from both grants.
    pub fn and_permit(&self, extra: &Self) -> Self {
        let mut narrowed = self.clone();
        if !extra.scope.is_identity() {
            narrowed.scope = if narrowed.scope.is_identity() {
                extra.scope.clone()
            } else {
                narrowed.scope.then(&extra.scope)
            };
            narrowed.parts.extend(extra.parts.iter().cloned());
        }
        narrowed.columns.0.extend(extra.columns.0.iter().cloned());
        narrowed
    }

    /// Prepends the sealed mandatory row scope ahead of `filter` for core-internal routing.
    #[cfg(feature = "router")]
    pub(crate) fn scoped_filter(&self, filter: &Filter<T>) -> Filter<T> {
        if self.scope.is_identity() {
            filter.clone()
        } else {
            self.scope.clone().then(filter)
        }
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

    /// Whether any bound guard contributor masks or redacts `column`.
    pub fn veils_column(&self, column: &ColumnDef) -> bool {
        self.columns.veils(column)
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

