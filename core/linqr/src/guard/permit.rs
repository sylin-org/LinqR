use super::*;

// ============================================================================
// Boundary capability `Permit<'g, T>` & single-source `Restricted<'g, S>` gate
// ============================================================================

pub(super) trait ColumnRule: Send + Sync {
    fn check(&self, column: &ColumnDef, usage: ColumnUsage) -> Result<(), Denied>;
    fn publish(&self, column: &ColumnDef, usage: ColumnUsage);
    fn replacement(&self, column: &ColumnDef, value: &Scalar) -> Option<String>;
    fn veils(&self, column: &ColumnDef) -> bool;
    fn identity(&self) -> (usize, usize);
}

pub(super) struct StoredGuard<Ctx, C> {
    pub(super) guard: Guard<Ctx>,
    pub(super) context: C,
}

impl<Ctx, C> ColumnRule for StoredGuard<Ctx, C>
where
    C: std::borrow::Borrow<Ctx> + Send + Sync,
{
    fn check(&self, column: &ColumnDef, usage: ColumnUsage) -> Result<(), Denied> {
        self.guard
            .allowed_column(column, usage, self.context.borrow())
    }

    fn publish(&self, column: &ColumnDef, usage: ColumnUsage) {
        self.guard
            .publish_column(column, usage, self.context.borrow());
    }

    fn replacement(&self, column: &ColumnDef, value: &Scalar) -> Option<String> {
        let context = self.context.borrow();
        self.guard
            .veil(column, context)
            .map(|render| render(value, context))
    }

    fn veils(&self, column: &ColumnDef) -> bool {
        self.guard.veil(column, self.context.borrow()).is_some()
    }

    fn identity(&self) -> (usize, usize) {
        (
            Arc::as_ptr(&self.guard.contributors) as usize,
            self.context.borrow() as *const Ctx as usize,
        )
    }
}

/// The column policies of a binding, without its row predicates.
pub struct Columns<'g, T: Queryable>(
    pub(super) Vec<Arc<dyn ColumnRule + 'g>>,
    pub(super) PhantomData<fn() -> T>,
);

impl<T: Queryable> Clone for Columns<'_, T> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), PhantomData)
    }
}

impl<'g, T: Queryable> Columns<'g, T> {
    pub(super) fn extend(&mut self, extra: &Self) {
        for guard in &extra.0 {
            if !self
                .0
                .iter()
                .any(|g| Arc::ptr_eq(g, guard) || g.identity() == guard.identity())
            {
                self.0.push(guard.clone());
            }
        }
    }

    pub(super) fn check_access(&self, plan: &LogicalPlan<T>) -> Result<(), Denied> {
        if self.0.is_empty() {
            return Ok(());
        }
        self.check_touches(&collect_plan_touches(plan), true)
    }

    pub(super) fn check_question<K: Terminal>(
        &self,
        question: &Question<T, K>,
        notify: bool,
    ) -> Result<(), Denied> {
        if self.0.is_empty() {
            return Ok(());
        }
        let mut touches = collect_plan_touches(question.plan());
        question.terminal().visit_columns(&mut |field, usage| {
            touches.insert((field.0, usage));
        });
        self.check_touches(&touches, notify)
    }

    fn check_touches(
        &self,
        touches: &BTreeSet<(u16, ColumnUsage)>,
        notify: bool,
    ) -> Result<(), Denied> {
        let schema = T::schema();
        for rule in &self.0 {
            for &(fid, usage) in touches {
                rule.check(schema.col(FieldId(fid)), usage)?;
            }
        }
        // Explanations embed cleartext, outside projected presentation.
        for &(fid, usage) in touches {
            if usage == ColumnUsage::Explain {
                let column = schema.col(FieldId(fid));
                if self.veils(column) {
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

    /// Returns `true` if `usage` on `column` is allowed by all bound guards.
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

    fn format(
        &self,
        column: Option<&ColumnDef>,
        value: &Scalar,
        diagnostic: bool,
    ) -> Option<String> {
        let Some(column) = column else {
            return Some("[REDACTED]".into());
        };
        if diagnostic {
            if !self.allows(column, ColumnUsage::Explain) {
                return Some("[REDACTED]".into());
            }
            for guard in &self.0 {
                guard.publish(column, ColumnUsage::Explain);
            }
        }
        let mut masked = None;
        for guard in &self.0 {
            if let Some(text) = guard.replacement(column, value) {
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

/// Row and column access. A context may be borrowed for a request or owned
/// for a stored permit. Narrowing preserves the identity of each restriction.
pub struct Permit<'g, T: Queryable> {
    pub(super) parts: Vec<Arc<Rule<T>>>,
    pub(super) scope: Rule<T>,
    pub(super) columns: Columns<'g, T>,
}

impl<T: Queryable> Clone for Permit<'_, T> {
    fn clone(&self) -> Self {
        Self {
            parts: self.parts.clone(),
            scope: self.scope.clone(),
            columns: self.columns.clone(),
        }
    }
}

impl<T: Queryable> ScalarPresenter for Permit<'_, T> {
    fn replacement(&self, column: Option<&ColumnDef>, value: &Scalar) -> Option<String> {
        self.columns.replacement(column, value)
    }
}

impl<Ctx: Sync> Guard<Ctx> {
    /// Bind the guard to a borrowed request context.
    pub fn on<'g, T: Queryable>(&self, context: &'g Ctx) -> Permit<'g, T> {
        let mut grant = Permit::unrestricted();
        grant.columns.0.push(Arc::new(StoredGuard {
            guard: self.clone(),
            context,
        }));
        grant
    }
}

impl<T: Queryable> From<Rule<T>> for Permit<'_, T> {
    fn from(rule: Rule<T>) -> Self {
        let mut grant = Self::unrestricted();
        if !rule.is_identity() {
            grant.parts.push(Arc::new(rule.clone()));
            grant.scope = rule;
        }
        grant
    }
}

impl<'g, T: Queryable> Permit<'g, T> {
    /// Creates a permit with no row restriction and no column guards.
    pub fn unrestricted() -> Self {
        Self {
            parts: Vec::new(),
            scope: Rule::empty(),
            columns: Columns(Vec::new(), PhantomData),
        }
    }

    /// Creates a permit combining a mandatory row `filter` with an owned column `guard` and `context`.
    pub fn new<Ctx>(filter: Rule<T>, guard: Guard<Ctx>, context: Ctx) -> Self
    where
        Ctx: Send + Sync + 'static,
    {
        let mut access = Self::from(filter);
        access
            .columns
            .0
            .push(Arc::new(StoredGuard { guard, context }));
        access
    }

    /// Creates a permit enforcing only the owned column `guard` and `context`, without a row filter.
    pub fn from_guard<Ctx>(guard: Guard<Ctx>, context: Ctx) -> Self
    where
        Ctx: Send + Sync + 'static,
    {
        Self::new(Rule::empty(), guard, context)
    }

    /// Intersect both grants, keeping each shared restriction once.
    pub fn and(&self, extra: &Self) -> Self {
        let mut narrowed = self.clone();
        narrowed.scope = extra.narrow(
            narrowed.scope,
            &mut narrowed.parts,
            &mut narrowed.columns,
            |rule, part| rule & part,
        );
        narrowed
    }

    /// Intersection has the same order and identity before and after binding.
    /// Only the owner of the sealed scope knows how to add a row rule.
    pub(super) fn narrow<S>(
        &self,
        mut scope: S,
        parts: &mut Vec<Arc<Rule<T>>>,
        columns: &mut Columns<'g, T>,
        apply: impl Fn(S, &Rule<T>) -> S,
    ) -> S {
        for part in &self.parts {
            if !parts.iter().any(|p| Arc::ptr_eq(p, part)) {
                scope = apply(scope, part);
                parts.push(part.clone());
            }
        }
        columns.extend(&self.columns);
        scope
    }

    /// Prepends the sealed mandatory row scope ahead of `filter` for core-internal routing.
    #[cfg(feature = "router")]
    pub(crate) fn scoped_filter(&self, filter: &Rule<T>) -> Rule<T> {
        if self.scope.is_identity() {
            filter.clone()
        } else {
            self.scope.then(filter)
        }
    }

    /// Inspects all explicit filter, sort, and projection references before row execution.
    pub fn check(&self, plan: &LogicalPlan<T>) -> Result<(), Denied> {
        self.columns.check_access(plan)
    }

    /// Formats `value` for `column` according to this permit's presentation rules.
    pub fn present(&self, column: &ColumnDef, value: &Scalar) -> String {
        self.scalar(Some(column), value)
    }

    /// Column access and presentation under this grant.
    pub fn columns(&self) -> &Columns<'g, T> {
        &self.columns
    }

    /// Evaluate a detached predicate with the same order and column checks as `exists()`.
    pub fn matches(
        &self,
        filter: &Rule<T>,
        row: &T,
    ) -> Result<bool, GuardedError<crate::EvalError>> {
        self.check(filter.exists().plan())?;
        let scope = self.scope.matcher().map_err(GuardedError::Source)?;
        let matches = filter.matcher().map_err(GuardedError::Source)?;
        Ok(scope(row).map_err(GuardedError::Source)?
            && matches(row).map_err(GuardedError::Source)?)
    }
}
