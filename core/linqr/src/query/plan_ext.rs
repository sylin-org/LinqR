use super::*;

/// Adding a sort or window transitions a pure `Predicate` into a `WholeRow` pipeline while
/// preserving `WholeRow` and `Projected` as themselves.
#[doc(hidden)]
pub trait StagedMode {
    type Staged: StagedMode<Staged = Self::Staged>;
}
impl StagedMode for Predicate {
    type Staged = WholeRow;
}
impl StagedMode for WholeRow {
    type Staged = WholeRow;
}
impl StagedMode for Projected {
    type Staged = Projected;
}

impl<T: Queryable, Out, M: StagedMode> Plan<T, Out, M> {
    pub(super) fn slice_window(mut self, stage: Option<LogicalStage>) -> Plan<T, Out, M::Staged> {
        if let Some(stage) = stage {
            self.logical.data_mut().stages.push(stage);
        }
        Plan::from_logical(self.logical)
    }

    /// Skip this many rows. An absent count leaves the plan unchanged.
    pub fn skip(&self, n: impl Into<Option<usize>>) -> Plan<T, Out, M::Staged> {
        self.clone().slice_window(n.into().map(LogicalStage::Skip))
    }

    /// Limit the result. `None` leaves the plan unchanged. Zero selects no rows.
    pub fn take(&self, n: impl Into<Option<usize>>) -> Plan<T, Out, M::Staged> {
        self.clone().slice_window(n.into().map(LogicalStage::Take))
    }
}

impl<T: Queryable, Out: Queryable, M> Plan<T, Out, M> {
    /// Deduplicates surviving rows across all current output columns using two-valued `Scalar`
    /// equality (`None == None`, `-0.0 == 0.0`, normalized `Decimal`).
    pub fn distinct(&self) -> Plan<T, Out, Projected> {
        self.clone().deduplicate()
    }

    pub(super) fn deduplicate(mut self) -> Plan<T, Out, Projected> {
        if self.capture_error().is_some() {
            return Plan::from_logical(self.logical);
        }
        let data = self.logical.data_mut();
        let keys: Vec<ExprId> = if data.projections.is_empty() {
            (0..T::LEAVES)
                .map(|i| data.arena.intern(ExprNode::Field(FieldId(i as u16))))
                .collect()
        } else {
            data.projections.clone()
        };
        let slots: Vec<crate::ir::GroupSlot> =
            (0..keys.len()).map(crate::ir::GroupSlot::Key).collect();
        crate::group::append_slots(&mut self.logical, keys, slots, true);
        Plan::from_logical(self.logical)
    }

    // The arena retains the first refusal for the terminal. A later operation
    // cannot probe its closure or install a stage built from a refused value.
    pub(crate) fn capture<V>(
        &mut self,
        build: impl FnOnce(&mut PlanArena) -> V,
        map: impl FnOnce(V, &mut dyn FnMut(ExprId) -> ExprId) -> V,
    ) -> Result<V, CaptureError> {
        self.logical.prepare()?;
        let plan = self.logical.data_mut();
        let result = if plan.projections.is_empty() {
            build(&mut plan.arena)
        } else {
            let mut output = PlanArena::for_schema(Out::schema());
            let value = build(&mut output);
            if let Some(error) = output.capture_error() {
                plan.arena.refuse(error);
                return Err(error);
            }
            map(value, &mut |id| {
                plan.arena
                    .import_mapped(&output, id, FieldMap::Projection(&plan.projections))
            })
        };
        self.logical.prepare()?;
        Ok(result)
    }

    fn predicate<R: IntoFilter<Out>, F: Fn(&Out::Proxy) -> R>(
        &mut self,
        f: F,
    ) -> Result<ExprId, CaptureError> {
        self.capture_expr(|a| R::lower(a, f))
    }
    fn capture_expr(
        &mut self,
        build: impl FnOnce(&mut PlanArena) -> ExprId,
    ) -> Result<ExprId, CaptureError> {
        self.capture(build, |id, map| map(id))
    }
    fn selection<P: IntoSelect<Out>, F: Fn(&Out::Proxy) -> P>(
        &mut self,
        f: F,
    ) -> Result<Vec<ExprId>, CaptureError> {
        self.capture(
            |a| P::lower(a, f),
            |ids, map| ids.into_iter().map(map).collect(),
        )
    }

    /// A saved filter often already names the measured column. Capture the selector separately
    /// so a read-only aggregate can keep sharing the filter's arena and bound operations.
    pub(crate) fn measure<P: IntoSelect<Out>, F: Fn(&Out::Proxy) -> P>(
        &mut self,
        f: F,
    ) -> MeasureExpr {
        if let Some(error) = self.capture_error() {
            return MeasureExpr::Expression(self.logical.data_mut().arena.refuse(error));
        }
        let map_field = |plan: &Self, field: FieldId| {
            if plan.projections().is_empty() {
                MeasureExpr::SourceField(field)
            } else {
                MeasureExpr::Expression(plan.projections()[field.0 as usize])
            }
        };
        let (selector, id) = match P::capture_selector(f) {
            Initial::Known(KnownExpr::Field(field)) => return map_field(self, field),
            Initial::Known(expr) => {
                let mut arena = PlanArena::for_schema(Out::schema());
                let id = expr.lower(&mut arena);
                (arena, id)
            }
            Initial::Original(f)
                if !self.logical.is_shared() && self.logical.known_filter().is_none() =>
            {
                return MeasureExpr::Expression(match self.selection(f) {
                    Ok(ids) => ids[0],
                    Err(error) => self.logical.data_mut().arena.refuse(error),
                });
            }
            Initial::Original(f) => {
                let mut selector = PlanArena::for_schema(Out::schema());
                let id = P::lower(&mut selector, f)[0];
                (selector, id)
            }
            Initial::Built(selector, id) => (selector, id),
        };
        if let Some(error) = selector.capture_error() {
            return MeasureExpr::Expression(self.logical.data_mut().arena.refuse(error));
        }
        if let ExprNode::Field(field) = selector.node(id) {
            return map_field(self, *field);
        }
        let data = self.logical.data_mut();
        MeasureExpr::Expression(data.arena.import_mapped(
            &selector,
            id,
            FieldMap::Projection(&data.projections),
        ))
    }
    /// Appends a projection stage selecting the fields or tuple returned by `f`.
    pub fn select<P: IntoSelect<Out>>(
        &self,
        f: impl Fn(&Out::Proxy) -> P,
    ) -> Plan<T, P::Out, Projected> {
        self.clone().project(f)
    }

    pub(super) fn project<P: IntoSelect<Out>>(
        mut self,
        f: impl Fn(&Out::Proxy) -> P,
    ) -> Plan<T, P::Out, Projected> {
        let Ok(projections) = self.selection(f) else {
            return Plan::from_logical(self.logical);
        };
        let plan = self.logical.data_mut();
        plan.projections = projections;
        Plan::from_logical(self.logical)
    }
    /// Appends an ordered filter stage built from `f`.
    pub fn query<R: IntoFilter<Out>>(&self, f: impl Fn(&Out::Proxy) -> R) -> Self {
        self.clone().filter_by(f)
    }

    pub(super) fn filter_by<R: IntoFilter<Out>>(mut self, f: impl Fn(&Out::Proxy) -> R) -> Self {
        let e = if self.logical.is_empty_plan()
            && std::any::TypeId::of::<T>() == std::any::TypeId::of::<Out>()
        {
            if R::SHAREABLE {
                let mut shared = Some(R::start(f));
                if let Some(rule) =
                    (&mut shared as &mut dyn std::any::Any).downcast_mut::<Option<Rule<T>>>()
                {
                    return Plan::from_logical(rule.take().unwrap().logical);
                }
                unreachable!("matching TypeId guarantees Rule<T>")
            }
            match R::initial(f) {
                Initial::Known(filter) => {
                    return Plan::from_logical(LogicalPlan::from_known_filter(filter));
                }
                Initial::Original(f) => self.predicate(f),
                Initial::Built(arena, e) => {
                    self.logical.data_mut().arena = arena;
                    self.logical.prepare().map(|_| e)
                }
            }
        } else {
            self.predicate(f)
        };
        self.with_filter(e)
    }

    // Key equality is an ordinary conjunctive predicate over the current output schema.
    pub(crate) fn filter_key(mut self, values: Vec<Scalar>) -> Self
    where
        Out: HasKey,
    {
        if self.logical.is_empty_plan()
            && Out::KEY_FIELDS.len() == 1
            && values.len() == 1
            && let Some(known) =
                crate::ir::KnownExpr::integer(Out::KEY_FIELDS[0], CmpOp::Eq, &values[0])
        {
            return Plan::from_logical(LogicalPlan::from_known_filter(known));
        }
        let key = self.capture_expr(|arena| {
            let mut acc = None;
            for (&fid, value) in Out::KEY_FIELDS.iter().zip(values) {
                let field = arena.intern(ExprNode::Field(fid));
                let eq = arena.compare_literal(CmpOp::Eq, field, value);
                acc = Some(match acc {
                    None => eq,
                    Some(prev) => arena.mk_and(prev, eq),
                });
            }
            acc.unwrap_or_else(|| arena.intern(ExprNode::ConstBool(true)))
        });
        self.with_filter(key)
    }

    fn with_filter(mut self, predicate: Result<ExprId, CaptureError>) -> Self {
        let Ok(expr) = predicate else { return self };
        let plan = self.logical.data_mut();
        plan.stages.push(LogicalStage::Filter(expr));
        self
    }
    /// Adds a predicate, returning capture refusal before the plan can be bound.
    pub fn try_query<R: IntoFilter<Out>>(
        &self,
        f: impl Fn(&Out::Proxy) -> R,
    ) -> Result<Self, CaptureError> {
        self.query(f).checked()
    }

    pub(crate) fn checked(self) -> Result<Self, CaptureError> {
        match self.capture_error() {
            Some(error) => Err(error),
            None => Ok(self),
        }
    }
    /// Appends the two-valued negation of `f` as an ordered `Filter` stage.
    pub fn unless<R: IntoFilter<Out>>(&self, f: impl Fn(&Out::Proxy) -> R) -> Self {
        self.clone().exclude(f)
    }

    pub(super) fn exclude<R: IntoFilter<Out>>(mut self, f: impl Fn(&Out::Proxy) -> R) -> Self {
        let Ok(e) = self.predicate(f) else {
            return self;
        };
        let neg = self.logical.data_mut().arena.mk_negated(e);
        self.with_filter(Ok(neg))
    }
    /// Appends a stable sort stage ordered by the keys returned by `f`.
    pub fn order_by<K: IntoOrder<Out>>(
        &self,
        f: impl Fn(&Out::Proxy) -> K,
    ) -> Plan<T, Out, M::Staged>
    where
        M: StagedMode,
    {
        self.clone().sort(f)
    }

    pub(crate) fn sort<K: IntoOrder<Out>>(
        mut self,
        f: impl Fn(&Out::Proxy) -> K,
    ) -> Plan<T, Out, M::Staged>
    where
        M: StagedMode,
    {
        let keys = self.capture(
            |a| K::lower(a, f),
            |mut keys, map| {
                for key in &mut keys {
                    key.expr = map(key.expr);
                }
                keys
            },
        );
        let Ok(keys) = keys else {
            return Plan::from_logical(self.logical);
        };
        let plan = self.logical.data_mut();
        plan.stages.push(LogicalStage::Sort(keys));
        Plan::from_logical(self.logical)
    }
}
impl<T: Queryable, O, M: StagedMode> Plan<T, O, M> {
    /// Bind a saved rule or pipeline to a source.
    pub fn on<S: LinqSource<Entity = T>>(&self, source: S) -> Query<S, O, M::Staged> {
        Query::start(source, Plan::from_logical(self.logical.clone()))
    }
}

/// A filter-only suffix keeps the incoming row ownership. A new projection yields values.
#[doc(hidden)]
pub trait ComposeMode<Previous> {
    type Output;
}
impl<M> ComposeMode<M> for Predicate {
    type Output = M;
}
impl ComposeMode<Predicate> for WholeRow {
    type Output = WholeRow;
}
impl ComposeMode<WholeRow> for WholeRow {
    type Output = WholeRow;
}
impl ComposeMode<Projected> for WholeRow {
    type Output = Projected;
}
impl<M> ComposeMode<M> for Projected {
    type Output = Projected;
}

impl<T: Queryable, O: Queryable, M> Plan<T, O, M> {
    /// Appends a specification written against the current output type.
    pub fn then<N, Next: ComposeMode<M>>(
        &self,
        other: &Plan<O, N, Next>,
    ) -> Plan<T, N, Next::Output> {
        Plan::from_logical(self.clone().append_logical(other))
    }
}

/// A condition could not be formed from the supplied expression or stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlanAlgebraError {
    /// Capturing a constituent predicate failed.
    Capture(CaptureError),
    /// A set-algebra operation received a plan containing non-filter stages.
    ExpectedFilterOnly,
    /// A filter was constructed from an expression that does not yield a Boolean value.
    ExpectedBooleanExpression,
}

impl std::fmt::Display for PlanAlgebraError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capture(error) => std::fmt::Display::fmt(error, f),
            Self::ExpectedFilterOnly => f.write_str("set composition requires a filter-only plan"),
            Self::ExpectedBooleanExpression => {
                f.write_str("a filter requires a Boolean expression in its own arena")
            }
        }
    }
}
impl std::error::Error for PlanAlgebraError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Capture(error) => Some(error),
            Self::ExpectedFilterOnly | Self::ExpectedBooleanExpression => None,
        }
    }
}

impl<T: Queryable> TryFrom<Plan<T>> for Rule<T> {
    type Error = PlanAlgebraError;
    fn try_from(plan: Plan<T>) -> Result<Self, Self::Error> {
        Self::try_from(plan.logical)
    }
}

impl<T: Queryable> TryFrom<LogicalPlan<T>> for Rule<T> {
    type Error = PlanAlgebraError;
    fn try_from(logical: LogicalPlan<T>) -> Result<Self, Self::Error> {
        if !logical.is_filter_only() {
            return Err(PlanAlgebraError::ExpectedFilterOnly);
        }
        Ok(Plan::from_logical(logical))
    }
}

impl<T: Queryable> Rule<T> {
    /// Build a predicate over this schema. Handles cannot be transferred between builds.
    ///
    /// ```compile_fail,E0521
    /// use linqr::ir::{ExprNode, Rule};
    /// let _ = Rule::<i64>::try_from_expr(|outer| {
    ///     let foreign = outer.intern(ExprNode::ConstBool(true));
    ///     let _ = Rule::<i64>::try_from_expr(|inner| {
    ///         let _local = inner.intern(ExprNode::ConstBool(false));
    ///         foreign
    ///     });
    ///     foreign
    /// });
    /// ```
    pub fn try_from_expr(
        build: impl for<'id> FnOnce(&mut PredicateBuilder<'id>) -> PredicateExpr<'id>,
    ) -> Result<Self, PlanAlgebraError> {
        Self::try_build(|arena| Ok(build(arena)))
    }

    /// A fallible adapter can return its own translation errors directly.
    /// If the arena refused an operation, that refusal takes precedence over
    /// any later error the adapter reports while handling a placeholder.
    pub fn try_build<E: From<PlanAlgebraError>>(
        build: impl for<'id> FnOnce(&mut PredicateBuilder<'id>) -> Result<PredicateExpr<'id>, E>,
    ) -> Result<Self, E> {
        Self::from_arena(|arena| arena.predicate(build))
    }

    pub(crate) fn from_arena<E: From<PlanAlgebraError>>(
        build: impl FnOnce(&mut PlanArena) -> Result<ExprId, E>,
    ) -> Result<Self, E> {
        let mut result = Self::empty();
        let data = result.logical.data_mut();
        let built = build(&mut data.arena);
        if let Some(error) = data.arena.capture_error() {
            return Err(PlanAlgebraError::Capture(error).into());
        }
        let expr = built?;
        if data.arena.ty(expr) != ValueType::BOOL {
            return Err(PlanAlgebraError::ExpectedBooleanExpression.into());
        }
        data.stages.push(LogicalStage::Filter(expr));
        Ok(result)
    }

    /// Narrow this rule without changing the original.
    pub fn and<R: IntoFilter<T>>(&self, f: impl Fn(&T::Proxy) -> R) -> Self {
        self.query(f)
    }

    /// Accept either this entire rule or the alternative.
    pub fn or<R: IntoFilter<T>>(&self, f: impl Fn(&T::Proxy) -> R) -> Self {
        if self.capture_error().is_some() {
            return self.clone();
        }
        self | T::rule(f)
    }

    /// Match the rows that fail this rule, preserving evaluation errors.
    pub fn failing(&self) -> Self {
        !self
    }

    /// Rows accepted by this rule and rejected by `other`.
    /// Ask `proposed.except(&current).count()` for actual additions. With
    /// `verify`, `is_satisfiable()` on the same difference checks for possible additions.
    pub fn except(&self, other: &Self) -> Self {
        self & !other
    }

    /// Lend this rule to a predicate position, e.g. `tickets.every(open.test())`.
    /// `tickets.query(open.test())` shares the captured rule. Inside another
    /// expression its fields and bindings refer to the row at that point.
    pub fn test<'a>(&'a self) -> impl Fn(&T::Proxy) -> crate::explicit::Test<'a, T> {
        move |row| crate::explicit::Test::new(self, row)
    }

    /// Evaluates this rule against a single in-memory row.
    pub fn matches(&self, row: &T) -> Result<bool, EvalError> {
        self.matcher()?(row)
    }

    /// Capture is validated before any row-dependent short circuit.
    pub(crate) fn matcher(&self) -> Result<impl Fn(&T) -> Result<bool, EvalError> + '_, EvalError> {
        self.validate()?;
        Ok(move |row: &T| self.matches_validated(row))
    }

    fn matches_validated(&self, row: &T) -> Result<bool, EvalError> {
        if let Some(known) = self.known_filter() {
            return eval_known(known, row);
        }
        if self.is_empty_plan() {
            return Ok(true);
        }
        let arena = self.arena();
        for stage in self.stages() {
            if let LogicalStage::Filter(id) = stage
                && eval_expr(&arena.nodes, &arena.params, *id, row)? != Scalar::Bool(true)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) fn members<R: std::borrow::Borrow<T>>(
        &self,
        before: Option<R>,
        after: Option<R>,
    ) -> Result<(Option<R>, Option<R>), EvalError> {
        let matches = self.matcher()?;
        let member = |row: Option<R>| -> Result<_, EvalError> {
            match row {
                Some(row) if matches(row.borrow())? => Ok(Some(row)),
                _ => Ok(None),
            }
        };
        Ok((member(before)?, member(after)?))
    }
}

fn eval_known<T: Queryable>(known: KnownExpr, row: &T) -> Result<bool, EvalError> {
    match known {
        KnownExpr::Field(fid) => Ok(row.field_scalar(fid).checked()? == Scalar::Bool(true)),
        KnownExpr::Signed(fid, op, n) => {
            let Scalar::I64(a) = row.field_scalar(fid).checked()? else {
                unreachable!("signed known filter requires i64 scalar");
            };
            Ok(op.test(a, n))
        }
        KnownExpr::Unsigned(fid, op, n) => {
            let Scalar::U64(a) = row.field_scalar(fid).checked()? else {
                unreachable!("unsigned known filter requires u64 scalar");
            };
            Ok(op.test(a, n))
        }
    }
}

impl<T: Queryable, R: std::borrow::Borrow<Rule<T>>> std::ops::BitAnd<R> for Rule<T> {
    type Output = Self;
    fn bitand(self, rhs: R) -> Self {
        Self::from_logical(self.append_logical(rhs.borrow()))
    }
}

impl<T: Queryable, R: std::borrow::Borrow<Rule<T>>> std::ops::BitAnd<R> for &Rule<T> {
    type Output = Rule<T>;
    fn bitand(self, rhs: R) -> Rule<T> {
        self.then(rhs.borrow())
    }
}

impl<T: Queryable, R: std::borrow::Borrow<Rule<T>>> std::ops::BitOr<R> for Rule<T> {
    type Output = Self;
    fn bitor(self, rhs: R) -> Self {
        &self | rhs
    }
}

impl<T: Queryable, R: std::borrow::Borrow<Rule<T>>> std::ops::BitOr<R> for &Rule<T> {
    type Output = Rule<T>;
    fn bitor(self, rhs: R) -> Rule<T> {
        self.combine_filters(Some(rhs.borrow()))
    }
}

impl<T: Queryable> std::ops::Not for Rule<T> {
    type Output = Rule<T>;
    fn not(self) -> Rule<T> {
        self.combine_filters(None)
    }
}

impl<T: Queryable> std::ops::Not for &Rule<T> {
    type Output = Rule<T>;
    fn not(self) -> Rule<T> {
        self.combine_filters(None)
    }
}

impl<T: Queryable> Rule<T> {
    fn combine_filters(&self, alternative: Option<&Self>) -> Self {
        let mut result = Plan::<T>::new();
        let data = result.logical.data_mut();
        let mut build = || -> Result<ExprId, CaptureError> {
            let lhs = self.prepare()?.import_predicate(&mut data.arena, 0);
            Ok(match alternative {
                Some(other) => {
                    let rhs = other.prepare()?.import_predicate(&mut data.arena, 0);
                    data.arena.mk_or(lhs, rhs)
                }
                None => data.arena.mk_negated(lhs),
            })
        };
        match build() {
            Ok(id) => data.stages.push(LogicalStage::Filter(id)),
            Err(error) => {
                data.arena.refuse(error);
            }
        }
        Self::from_logical(result.logical)
    }
}

// `PreparedPlan` guarantees that even a refusal with no stages cannot be
// mistaken for a successful, empty predicate.
impl<T: Queryable> PreparedPlan<'_, T> {
    pub(crate) fn import_predicate(&self, arena: &mut PlanArena, base: u16) -> ExprId {
        let plan = self.plan();
        let mut result = None;
        for stage in plan.stages() {
            if let LogicalStage::Filter(expr) = stage {
                let expr = arena.import_mapped(plan.arena(), *expr, FieldMap::Offset(base));
                result = Some(match result {
                    Some(before) => arena.mk_and(before, expr),
                    None => expr,
                });
            }
        }
        result.unwrap_or_else(|| arena.intern(ExprNode::ConstBool(true)))
    }
}

// ============================================================================
