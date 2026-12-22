use super::*;
use super::compile::*;

type Checked<'g, S> = OwnedRestricted<'g, <S as IntoRestricted>::Base>;
type RowOp = AllOp<ScalarRow, Projected>;
type PageOp = SeekOp<ScalarRow>;

/// Bound execution keeps the result and the exact presentation rules together.
#[must_use = "a BoundSelection does nothing unless `.await`ed or `.run()` is called"]
pub struct BoundSelection<'g, S: NarrowScope, K> {
    exec: linqr::Exec<OwnedRestricted<'g, S>, Question<S::Entity, K>>,
    columns: Vec<&'static ColumnDef>,
    presenter: Columns<'g, S::Entity>,
    nested: bool,
}

impl<'g, S: NarrowScope, K> BoundSelection<'g, S, K> {
    pub fn columns(&self) -> &[&'static ColumnDef] {
        &self.columns
    }

    /// Return nested objects for fields with a multi-part path.
    pub fn nested(mut self) -> Self {
        self.nested = true;
        self
    }
}

fn encode_rows(
    columns: &[&ColumnDef],
    veil: &dyn ScalarPresenter,
    nested: bool,
    rows: &[ScalarRow],
) -> Vec<Value> {
    let encode_row = if nested {
        scalar_row_to_nested_json
    } else {
        scalar_row_to_json
    };
    rows.iter()
        .map(|row| encode_row(columns, row, Some(veil)))
        .collect()
}

fn encode<T: Queryable>(
    columns: &[&ColumnDef],
    presenter: &Columns<'_, T>,
    nested: bool,
    rows: &[ScalarRow],
) -> Vec<Value> {
    let veil = presenter.projected();
    encode_rows(columns, &veil, nested, rows)
}

#[doc(hidden)]
pub struct BoundSelectionFuture<'g, T: Queryable, Fut, Raw, Out> {
    fut: Fut,
    columns: Vec<&'static ColumnDef>,
    presenter: Columns<'g, T>,
    nested: bool,
    finish: fn(&[&ColumnDef], &Columns<'_, T>, bool, Raw) -> Out,
}

impl<'g, T: Queryable, Fut, Raw, Out, E> std::future::Future
    for BoundSelectionFuture<'g, T, Fut, Raw, Out>
where
    Fut: std::future::Future<Output = Result<Raw, E>> + Unpin,
{
    type Output = Result<Out, E>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.get_mut();
        std::pin::Pin::new(&mut this.fut)
            .poll(cx)
            .map_ok(|raw| (this.finish)(&this.columns, &this.presenter, this.nested, raw))
    }
}

macro_rules! bound_output {
    ($op:ty, $rows:ty, $output:ty, |$value:ident, $format:ident| $body:expr) => {
        impl<'g, S: NarrowScope> BoundSelection<'g, S, $op> {
            fn finish_output(
                columns: &[&ColumnDef],
                presenter: &Columns<'_, S::Entity>,
                nested: bool,
                $value: $rows,
            ) -> $output {
                let $format = |rows: &[ScalarRow]| encode(columns, presenter, nested, rows);
                $body
            }

            pub fn run<E>(self) -> Result<$output, E>
            where
                Question<S::Entity, $op>: ExecSync<OwnedRestricted<'g, S>, Output = $rows, Error = E>,
            {
                let rows = self.exec.run()?;
                Ok(Self::finish_output(
                    &self.columns,
                    &self.presenter,
                    self.nested,
                    rows,
                ))
            }
        }

        impl<'g, S: NarrowScope> std::future::IntoFuture for BoundSelection<'g, S, $op>
        where
            Question<S::Entity, $op>: ExecAsync<OwnedRestricted<'g, S>, Output = $rows>,
        {
            type Output = Result<
                $output,
                <Question<S::Entity, $op> as ExecAsync<OwnedRestricted<'g, S>>>::Error,
            >;
            type IntoFuture = BoundSelectionFuture<
                'g,
                S::Entity,
                <linqr::Exec<OwnedRestricted<'g, S>, Question<S::Entity, $op>> as std::future::IntoFuture>::IntoFuture,
                $rows,
                $output,
            >;

            fn into_future(self) -> Self::IntoFuture {
                BoundSelectionFuture {
                    fut: std::future::IntoFuture::into_future(self.exec),
                    columns: self.columns,
                    presenter: self.presenter,
                    nested: self.nested,
                    finish: Self::finish_output,
                }
            }
        }
    };
}

bound_output!(RowOp, Vec<ScalarRow>, Vec<Value>, |rows, format| format(&rows));
bound_output!(PageOp, SeekPage<ScalarRow>, WireSeekPage, |page, format| WireSeekPage {
    items: format(&page.items),
    next_cursor: page.next_cursor.map(Cursor::into_string),
    has_more: page.has_more,
});

/// A compiled caller operation together with its sealed source restriction and recorded
/// original column demands. Binding combines the caller permit with the base source restrictions
/// and replays every recorded demand before touching the source.
pub struct Compiled<T: Queryable, Op> {
    operation: Op,
    demands: Vec<WireColumnDemand>,
    permit: Option<Permit<T>>,
}

impl<T: Queryable, Op> Compiled<T, Op> {
    fn new(operation: Op, demands: Vec<WireColumnDemand>, permit: Option<&Permit<T>>) -> Self {
        Self {
            operation,
            demands,
            permit: permit.cloned(),
        }
    }
}

fn restrict<'g, S: IntoRestricted + 'g>(
    source: S,
    permit: Option<&Permit<S::Entity>>,
) -> Checked<'g, S> {
    let checked = source.into_restricted();
    match permit {
        Some(p) => checked.permit(p),
        None => checked,
    }
}

/// An ordinary window or a complete keyset question, including deferred errors.
pub enum Window<T: Queryable, Out = T, M = linqr::ir::WholeRow> {
    Rows(Plan<T, Out, M>),
    Page(Question<T, SeekOp<Out>>),
}

impl<T: Queryable, Out, M> Window<T, Out, M> {
    fn plan(&self) -> &linqr::ir::LogicalPlan<T> {
        match self {
            Self::Rows(plan) => plan,
            Self::Page(page) => page.plan(),
        }
    }

    fn bind<S: NarrowScope<Entity = T>>(
        &self, source: &OwnedRestricted<'_, S>,
        window: impl FnOnce(linqr::seek::PreparedSeek<T, Out>) -> Plan<T, Out, M>,
    ) -> Result<Plan<T, Out, M>, WireError> {
        match self {
            Self::Rows(plan) => Ok(plan.clone()),
            Self::Page(page) => match page.clone().into_prepared_seek() {
                Ok(prepared) => Ok(window(prepared)),
                Err(error) => {
                    source.validate_rows(page.plan()).map_err(WireError::AccessDenied)?;
                    Err(map_seek_error(error))
                }
            },
        }
    }
}

impl<T: Queryable> Compiled<T, Window<T>> {
    pub fn bind<'g, S: IntoRestricted<Entity = T> + 'g>(
        &self, source: S,
    ) -> Result<linqr::Query<Checked<'g, S>, T, linqr::ir::WholeRow>, WireError> {
        let source = restrict(source, self.permit.as_ref());
        check_wire_demands(&self.demands, source.columns())?;
        let plan = self.operation.bind(&source, |p| p.into_windowed_plan())?;
        Ok(source.apply(&plan))
    }

    pub fn plan(&self) -> &linqr::ir::LogicalPlan<T> {
        self.operation.plan()
    }
}

impl<T: Queryable> Compiled<T, Filter<T>> {
    pub fn bind<'g, S: IntoRestricted<Entity = T> + 'g>(
        &self, source: S,
    ) -> Result<linqr::Query<Checked<'g, S>, T, linqr::ir::Predicate>, WireError> {
        let source = restrict(source, self.permit.as_ref());
        check_wire_demands(&self.demands, source.columns())?;
        Ok(source.apply(&self.operation))
    }

    pub fn plan(&self) -> &linqr::ir::LogicalPlan<T> {
        &self.operation
    }

    pub fn matches(&self, row: &T) -> Result<bool, GuardedError<linqr::EvalError>> {
        match &self.permit {
            Some(p) => p.matches(&self.operation, row),
            None => self
                .operation
                .matches(row)
                .map_err(GuardedError::Source),
        }
    }
}

struct PageRequest {
    after: Option<Cursor>,
    limit: usize,
}

impl PageRequest {
    fn question<T: Queryable, Out: FromRow, M>(&self, plan: Plan<T, Out, M>) -> Question<T, SeekOp<Out>> {
        plan.seek_after(self.after.as_ref(), self.limit)
    }
}

/// Rebuild only implicit selections narrowed by a source.
pub struct Selection<T: Queryable, K> {
    intent: K,
    columns: Vec<&'static ColumnDef>,
    demands: Vec<WireColumnDemand>,
    implicit: Option<(Plan<T>, Option<PageRequest>)>,
    permit: Option<Permit<T>>,
}

type ScalarWindow<T> = Window<T, ScalarRow, Projected>;

fn project<T: Queryable>(
    plan: Plan<T>,
    ids: &[FieldId],
) -> Result<Plan<T, ScalarRow, Projected>, WireError> {
    plan.select_fields(ids).map_err(|_| WireError::EmptyProjection)
}

fn window<T: Queryable, O: FromRow, M>(plan: Plan<T, O, M>, page: Option<&PageRequest>) -> Window<T, O, M> {
    match page {
        Some(page) => Window::Page(page.question(plan)),
        None => Window::Rows(plan),
    }
}

impl<T: Queryable, K> Selection<T, K> {
    fn request<'g, S: IntoRestricted<Entity = T> + 'g, Op>(
        &self,
        source: S,
        validate_plan: bool,
        rebuild: impl FnOnce(Plan<T, ScalarRow, Projected>, Option<&PageRequest>) -> K,
        finish: impl FnOnce(&K, &Checked<'g, S>) -> Result<Question<T, Op>, WireError>,
    ) -> Result<BoundSelection<'g, S::Base, Op>, WireError> {
        let source = restrict(source, self.permit.as_ref());
        let presenter = source.columns().clone();
        check_wire_demands(&self.demands, &presenter)?;
        let rebuilt;
        let (columns, intent) = match &self.implicit {
            Some((plan, page)) => {
                let mut implicit_rec = DemandRecorder::new(None);
                let (ids, columns) = resolve_projection(
                    T::schema(),
                    None,
                    &mut implicit_rec,
                    Some(&presenter as &dyn ColumnAccess),
                )?;
                if columns.len() == self.columns.len() {
                    (columns, &self.intent)
                } else {
                    rebuilt = rebuild(project(plan.clone(), &ids)?, page.as_ref());
                    (columns, &rebuilt)
                }
            }
            None => (self.columns.clone(), &self.intent),
        };
        let question = finish(intent, &source)?;
        if validate_plan {
            source
                .validate_rows(question.plan())
                .map_err(WireError::AccessDenied)?;
        }
        Ok(BoundSelection {
            columns, presenter, nested: false, exec: linqr::Exec::new(source, question),
        })
    }
}

impl<T: Queryable> Selection<T, ScalarWindow<T>> {
    pub fn plan(&self) -> &linqr::ir::LogicalPlan<T> { self.intent.plan() }

    pub fn bind<'g, S: IntoRestricted<Entity = T> + 'g>(
        &self, source: S,
    ) -> Result<BoundSelection<'g, S::Base, RowOp>, WireError> {
        self.request(source, false, window, |intent, source| {
            Ok(intent.bind(source, |p| p.into_projected_window())?.all())
        })
    }

    fn bind_checked<'g, S: IntoRestricted<Entity = T> + 'g>(
        &self, source: S,
    ) -> Result<BoundSelection<'g, S::Base, RowOp>, WireError> {
        self.request(source, true, window, |intent, source| {
            Ok(intent.bind(source, |p| p.into_projected_window())?.all())
        })
    }
}

impl<T: Queryable> Selection<T, Question<T, PageOp>> {
    pub fn plan(&self) -> &linqr::ir::LogicalPlan<T> { self.intent.plan() }

    pub fn bind<'g, S: IntoRestricted<Entity = T> + 'g>(
        &self, source: S,
    ) -> Result<BoundSelection<'g, S::Base, PageOp>, WireError> {
        self.request(source, false, |plan, page| page.expect("page selection").question(plan),
            |question, _| Ok(question.clone()))
    }
}

impl WireQuery {
    fn ordered<T: Queryable>(
        &self,
        rec: &mut DemandRecorder<'_>,
    ) -> Result<Plan<T>, WireError> {
        let filter = compile_user_filter(self, rec)?;
        let order = resolve_sort_specs(T::schema(), &self.order_by, rec)?;
        let plan = filter.into_plan();
        Ok(if order.is_empty() { plan } else { plan.order_by(|_| Q(order.as_slice())) })
    }

    fn page(&self, limits: WireLimits) -> Result<PageRequest, WireError> {
        if self.skip.is_some() {
            return Err(WireError::InvalidCursor(
                "skip cannot be combined with cursor pagination".into(),
            ));
        }
        let limit = resolve_take(self.take, limits)?;
        let cursor = self
            .cursor
            .as_deref()
            .map(|raw| Cursor::from_str(raw).expect("Cursor::from_str is infallible"));
        Ok(PageRequest {
            after: cursor,
            limit,
        })
    }

    fn window<T: Queryable>(
        &self,
        plan: Plan<T>,
        limits: WireLimits,
    ) -> Result<Plan<T>, WireError> {
        Ok(plan
            .skip_opt(self.skip)
            .take(resolve_take(self.take, limits)?))
    }

    /// Compile a predicate with its mandatory restriction sealed outside the predicate.
    pub fn compile_filter<T: Queryable>(
        &self,
        permit: Option<&Permit<T>>,
    ) -> Result<Compiled<T, Filter<T>>, WireError> {
        let grants = permit.map(|p| p.presenter() as &dyn ColumnAccess);
        let mut rec = DemandRecorder::new(grants);
        let filter = compile_user_filter(self, &mut rec)?;
        Ok(Compiled::new(filter, rec.finish(), permit))
    }

    fn base<T: Queryable>(
        &self,
        rec: &mut DemandRecorder<'_>,
        limits: WireLimits,
    ) -> Result<(Plan<T>, Option<PageRequest>), WireError> {
        let plan = self.ordered(rec)?;
        if self.cursor.is_some() {
            Ok((plan, Some(self.page(limits)?)))
        } else {
            Ok((self.window(plan, limits)?, None))
        }
    }

    /// Compile a restricted, reusable whole-row query.
    ///
    /// Refuses explicit `select` projections and `distinct`; use [`Self::compile_scalar_plan`]
    /// or [`Self::compile_answer`] when projecting or deduplicating columns.
    pub fn compile_whole_plan<T: Queryable>(
        &self, permit: Option<&Permit<T>>, limits: WireLimits,
    ) -> Result<Compiled<T, Window<T>>, WireError> {
        validate_rows_delivery(self, false, false)?;
        let grants = permit.map(|p| p.presenter() as &dyn ColumnAccess);
        let mut rec = DemandRecorder::new(grants);
        let (base, page) = self.base(&mut rec, limits)?;
        Ok(Compiled::new(window(base, page.as_ref()), rec.finish(), permit))
    }

    /// Compile the caller's selection. Binding determines the final visible columns.
    ///
    /// Only `permit` is asked here. A grant that a source carries is asked at binding, after
    /// the operands have been read. The `execute_*` methods ask both before any operand.
    pub fn compile_scalar_plan<T: Queryable>(
        &self, permit: Option<&Permit<T>>, limits: WireLimits,
    ) -> Result<Selection<T, ScalarWindow<T>>, WireError> {
        let grants = permit.map(|p| p.presenter() as &dyn ColumnAccess);
        self.scalar_plan(grants, permit, limits)
    }

    /// `grants` are asked about every field the request names before its operand is read.
    fn scalar_plan<T: Queryable>(
        &self,
        grants: Option<&dyn ColumnAccess>,
        permit: Option<&Permit<T>>,
        limits: WireLimits,
    ) -> Result<Selection<T, ScalarWindow<T>>, WireError> {
        validate_rows_delivery(self, true, true)?;
        let schema = T::schema();
        let mut rec = DemandRecorder::new(grants);
        if self.distinct {
            let (ids, columns, order, take) =
                resolve_distinct_specs(schema, self, &mut rec, limits)?;
            let filter = compile_user_filter(self, &mut rec)?;
            let projected = filter
                .into_plan()
                .group_by_fields(&ids, &[], &order)
                .map_err(|e| WireError::QueryComplexity(e.to_string()))?;
            let windowed = projected.skip_opt(self.skip).take(take);
            return Ok(Selection {
                intent: Window::Rows(windowed),
                columns,
                demands: rec.finish(),
                implicit: None,
                permit: permit.cloned(),
            });
        }
        let (base, page) = self.base(&mut rec, limits)?;
        let (ids, columns) = resolve_projection(schema, self.select.as_deref(), &mut rec, None)?;
        let intent = window(project(base.clone(), &ids)?, page.as_ref());
        Ok(Selection {
            intent,
            columns,
            demands: rec.finish(),
            implicit: self.select.is_none().then_some((base, page)),
            permit: permit.cloned(),
        })
    }

    /// Prepare a keyset page, keeping the implicit key demand through binding.
    pub fn compile_seek_plan<T: Queryable>(
        &self, permit: Option<&Permit<T>>, limits: WireLimits,
    ) -> Result<Selection<T, Question<T, PageOp>>, WireError> {
        let grants = permit.map(|p| p.presenter() as &dyn ColumnAccess);
        self.seek_plan(grants, permit, limits)
    }

    fn seek_plan<T: Queryable>(
        &self,
        grants: Option<&dyn ColumnAccess>,
        permit: Option<&Permit<T>>,
        limits: WireLimits,
    ) -> Result<Selection<T, Question<T, PageOp>>, WireError> {
        validate_seek_delivery(self)?;
        let mut rec = DemandRecorder::new(grants);
        let base = self.ordered(&mut rec)?;
        let (ids, columns) = resolve_projection(T::schema(), self.select.as_deref(), &mut rec, None)?;
        let page = self.page(limits)?;
        let intent = page.question(project(base.clone(), &ids)?);
        Ok(Selection {
            intent,
            columns,
            demands: rec.finish(),
            implicit: self.select.is_none().then_some((base, Some(page))),
            permit: permit.cloned(),
        })
    }

    /// Atomically compiles, authorizes (both [`Permit`] column usages and mandatory row scope),
    /// executes synchronously against `source`, and serializes veiled flat JSON row objects.
    ///
    /// Every `execute_*` method asks `permit` and the grants `source` carries about each field
    /// the request names before it reads that field's operand.
    pub fn execute_sync<'g, S>(
        &self,
        source: S,
        permit: Option<&Permit<S::Entity>>,
        limits: WireLimits,
    ) -> Result<
        Vec<Value>,
        WireExecError<
            <Question<S::Entity, AllOp<ScalarRow, Projected>> as ExecSync<Checked<'g, S>>>::Error,
        >,
    >
    where
        S: IntoRestricted + 'g,
        Question<S::Entity, AllOp<ScalarRow, Projected>>:
            ExecSync<Checked<'g, S>, Output = Vec<ScalarRow>>,
    {
        let source = restrict(source, permit);
        let selection = self.scalar_plan(Some(source.columns()), None, limits)?;
        selection.bind(source)?.run().map_err(WireExecError::Source)
    }

    /// Atomically compiles, authorizes (both [`Permit`] column usages and mandatory row scope),
    /// executes asynchronously against `source`, and serializes veiled flat JSON row objects.
    pub async fn execute_async<'g, S>(
        &self,
        source: S,
        permit: Option<&Permit<S::Entity>>,
        limits: WireLimits,
    ) -> Result<
        Vec<Value>,
        WireExecError<
            <Question<S::Entity, AllOp<ScalarRow, Projected>> as ExecAsync<Checked<'g, S>>>::Error,
        >,
    >
    where
        S: IntoRestricted + 'g,
        Question<S::Entity, AllOp<ScalarRow, Projected>>:
            ExecAsync<Checked<'g, S>, Output = Vec<ScalarRow>>,
    {
        let source = restrict(source, permit);
        let selection = self.scalar_plan(Some(source.columns()), None, limits)?;
        selection.bind(source)?.await.map_err(WireExecError::Source)
    }

    /// Atomically compiles, authorizes, executes synchronously against `source`, and serializes
    /// veiled nested JSON row objects following each column's structural `path`.
    pub fn execute_nested_sync<'g, S>(
        &self,
        source: S,
        permit: Option<&Permit<S::Entity>>,
        limits: WireLimits,
    ) -> Result<
        Vec<Value>,
        WireExecError<
            <Question<S::Entity, AllOp<ScalarRow, Projected>> as ExecSync<Checked<'g, S>>>::Error,
        >,
    >
    where
        S: IntoRestricted + 'g,
        Question<S::Entity, AllOp<ScalarRow, Projected>>:
            ExecSync<Checked<'g, S>, Output = Vec<ScalarRow>>,
    {
        let source = restrict(source, permit);
        let selection = self.scalar_plan(Some(source.columns()), None, limits)?;
        selection.bind(source)?.nested().run().map_err(WireExecError::Source)
    }

    /// Atomically compiles, authorizes, executes asynchronously against `source`, and serializes
    /// veiled nested JSON row objects following each column's structural `path`.
    pub async fn execute_nested_async<'g, S>(
        &self,
        source: S,
        permit: Option<&Permit<S::Entity>>,
        limits: WireLimits,
    ) -> Result<
        Vec<Value>,
        WireExecError<
            <Question<S::Entity, AllOp<ScalarRow, Projected>> as ExecAsync<Checked<'g, S>>>::Error,
        >,
    >
    where
        S: IntoRestricted + 'g,
        Question<S::Entity, AllOp<ScalarRow, Projected>>:
            ExecAsync<Checked<'g, S>, Output = Vec<ScalarRow>>,
    {
        let source = restrict(source, permit);
        let selection = self.scalar_plan(Some(source.columns()), None, limits)?;
        selection.bind(source)?.nested().await.map_err(WireExecError::Source)
    }

    /// Atomically compiles, authorizes, executes stateless keyset pagination synchronously against
    /// `source`, and returns a veiled [`WireSeekPage`].
    pub fn execute_seek_sync<'g, S>(
        &self,
        source: S,
        permit: Option<&Permit<S::Entity>>,
        limits: WireLimits,
    ) -> Result<
        WireSeekPage,
        WireExecError<<Question<S::Entity, SeekOp<ScalarRow>> as ExecSync<Checked<'g, S>>>::Error>,
    >
    where
        S: IntoRestricted + 'g,
        Question<S::Entity, SeekOp<ScalarRow>>:
            ExecSync<Checked<'g, S>, Output = SeekPage<ScalarRow>>,
    {
        let source = restrict(source, permit);
        let selection = self.seek_plan(Some(source.columns()), None, limits)?;
        selection.bind(source)?.run().map_err(WireExecError::Source)
    }

    /// Atomically compiles, authorizes, executes stateless keyset pagination asynchronously against
    /// `source`, and returns a veiled [`WireSeekPage`].
    pub async fn execute_seek_async<'g, S>(
        &self,
        source: S,
        permit: Option<&Permit<S::Entity>>,
        limits: WireLimits,
    ) -> Result<
        WireSeekPage,
        WireExecError<<Question<S::Entity, SeekOp<ScalarRow>> as ExecAsync<Checked<'g, S>>>::Error>,
    >
    where
        S: IntoRestricted + 'g,
        Question<S::Entity, SeekOp<ScalarRow>>:
            ExecAsync<Checked<'g, S>, Output = SeekPage<ScalarRow>>,
    {
        let source = restrict(source, permit);
        let selection = self.seek_plan(Some(source.columns()), None, limits)?;
        selection.bind(source)?.await.map_err(WireExecError::Source)
    }

    fn build_group_plan<T: Queryable>(
        &self,
        key_names: &[String],
        rec: &mut DemandRecorder<'_>,
        limits: WireLimits,
    ) -> Result<(Plan<T, ScalarRow, Projected>, Vec<String>), WireError> {
        let (key_ids, aggs, order, out_names, take) =
            resolve_group_specs(T::schema(), self, key_names, rec, limits)?;
        let filter = compile_user_filter(self, rec)?;
        let grouped = filter
            .into_plan()
            .group_by_fields(&key_ids, &aggs, &order)
            .map_err(|e| WireError::QueryComplexity(e.to_string()))?;
        Ok((grouped.skip_opt(self.skip).take(take), out_names))
    }

    fn prepare_answer<T: Queryable>(
        &self,
        grants: Option<&dyn ColumnAccess>,
        permit: Option<&Permit<T>>,
        limits: WireLimits,
    ) -> Result<PreparedAnswer<T>, WireError> {
        validate_answer_delivery(self)?;
        let mut rec = DemandRecorder::new(grants);
        let kind = if let Some(terminal) = self.terminal {
            let plan = compile_user_filter(self, &mut rec)?.into_plan();
            match terminal {
                WireTerminal::Count => PreparedAnswerKind::Count(plan.count()),
                WireTerminal::Exists => PreparedAnswerKind::Exists(plan.exists()),
            }
        } else if let Some(summarize) = &self.summarize {
            let (names, aggs) = resolve_wire_aggs(T::schema(), summarize, &mut rec)?;
            let question = compile_user_filter::<T>(self, &mut rec)?
                .into_plan()
                .summarize_fields(&aggs)
                .map_err(|e| WireError::QueryComplexity(e.to_string()))?;
            PreparedAnswerKind::Summary { question, names }
        } else if let Some(group_by) = &self.group_by {
            let (plan, out_names) = self.build_group_plan(group_by, &mut rec, limits)?;
            PreparedAnswerKind::Groups {
                question: plan.all(),
                out_names,
            }
        } else {
            let selection = self.scalar_plan(grants, None, limits)?;
            PreparedAnswerKind::Rows(Box::new(selection))
        };
        Ok(PreparedAnswer {
            kind,
            demands: rec.finish(),
            permit: permit.cloned(),
        })
    }

    /// Compiles any [`WireQuery`] once into a reusable [`PreparedAnswer`] that preserves the
    /// complete requested operation and can be bound repeatedly against sources with current
    /// authority.
    pub fn compile_answer<T: Queryable>(
        &self,
        permit: Option<&Permit<T>>,
        limits: WireLimits,
    ) -> Result<PreparedAnswer<T>, WireError> {
        let grants = permit.map(|p| p.presenter() as &dyn ColumnAccess);
        self.prepare_answer(grants, permit, limits)
    }

    /// Compiles a complete, completeness-checked [`KeyedSelection`] suitable for keyed snapshot
    /// reconciliation (`linqr-stream`).
    ///
    /// Accepts only `filter` and `select`. Refuses ordering, windows (`skip`, `take`), cursors,
    /// `distinct`, `terminal`, `summarize`, `group_by`, and `aggregates`. Requires every declared
    /// `HasKey` column to be selected, permitted, and unmasked, and probes `max_rows + 1` rows on
    /// execution so a truncated result never masquerades as a complete inventory.
    pub fn compile_keyed_selection<T: Queryable>(
        &self,
        permit: Option<&Permit<T>>,
        max_rows: usize,
    ) -> Result<KeyedSelection<T>, WireError> {
        let grants = permit.map(|p| p.presenter() as &dyn ColumnAccess);
        self.keyed_selection(grants, permit, max_rows)
    }

    fn keyed_selection<T: Queryable>(
        &self,
        grants: Option<&dyn ColumnAccess>,
        permit: Option<&Permit<T>>,
        max_rows: usize,
    ) -> Result<KeyedSelection<T>, WireError> {
        validate_keyed_snapshot_delivery(self)?;
        let schema = T::schema();
        let mut rec = DemandRecorder::new(grants);
        let filter = compile_user_filter::<T>(self, &mut rec)?;
        let (ids, columns, key_positions) =
            resolve_keyed_projection(schema, self.select.as_deref(), &mut rec, None)?;
        let probe_limit = max_rows.saturating_add(1);
        let base = filter.clone().into_plan();
        let projected = project(base, &ids)?.take(probe_limit);
        Ok(KeyedSelection {
            question: projected.all(),
            filter,
            field_ids: ids,
            columns,
            key_positions,
            demands: rec.finish(),
            max_rows,
            implicit_select: self.select.is_none(),
            permit: permit.cloned(),
        })
    }

    /// Executes any [`WireQuery`] synchronously — row queries (`Rows`), `distinct`, scalar
    /// terminals (`Count`, `Exists`), `summarize` (`Summary`), or `group_by` (`Groups`) —
    /// enforcing `permit` row scopes, column grants, veils, and `WireLimits`.
    pub fn answer_sync<'g, S, E>(
        &self,
        source: S,
        permit: Option<&Permit<S::Entity>>,
        limits: WireLimits,
    ) -> Result<WireResponse, WireExecError<E>>
    where
        S: IntoRestricted + 'g,
        Question<S::Entity, AllOp<ScalarRow, Projected>>:
            ExecSync<Checked<'g, S>, Output = Vec<ScalarRow>, Error = E>,
        Question<S::Entity, RowCount>: ExecSync<Checked<'g, S>, Output = usize, Error = E>,
        Question<S::Entity, Exists>: ExecSync<Checked<'g, S>, Output = bool, Error = E>,
        Question<S::Entity, Measures<ScalarRow>>:
            ExecSync<Checked<'g, S>, Output = ScalarRow, Error = E>,
    {
        let source = restrict(source, permit);
        let prepared = self.prepare_answer(Some(source.columns()), None, limits)?;
        prepared.run_checked_sync(source)
    }

    /// Executes any [`WireQuery`] asynchronously — row queries (`Rows`), `distinct`, scalar
    /// terminals (`Count`, `Exists`), `summarize` (`Summary`), or `group_by` (`Groups`) —
    /// enforcing `permit` row scopes, column grants, veils, and `WireLimits`.
    pub async fn answer_async<'g, S, E>(
        &self,
        source: S,
        permit: Option<&Permit<S::Entity>>,
        limits: WireLimits,
    ) -> Result<WireResponse, WireExecError<E>>
    where
        S: IntoRestricted + 'g,
        Question<S::Entity, AllOp<ScalarRow, Projected>>:
            ExecAsync<Checked<'g, S>, Output = Vec<ScalarRow>, Error = E>,
        Question<S::Entity, RowCount>: ExecAsync<Checked<'g, S>, Output = usize, Error = E>,
        Question<S::Entity, Exists>: ExecAsync<Checked<'g, S>, Output = bool, Error = E>,
        Question<S::Entity, Measures<ScalarRow>>:
            ExecAsync<Checked<'g, S>, Output = ScalarRow, Error = E>,
    {
        let source = restrict(source, permit);
        let prepared = self.prepare_answer(Some(source.columns()), None, limits)?;
        prepared.run_checked_async(source).await
    }
}

/// A compiled, reusable single-answer wire operation that retains its complete requested mode
/// (`Rows`, `Count`, `Exists`, `Summary`, or `Groups`) and recorded column demands, applying
/// current source grants on every execution before reading rows.
pub struct PreparedAnswer<T: Queryable> {
    kind: PreparedAnswerKind<T>,
    demands: Vec<WireColumnDemand>,
    permit: Option<Permit<T>>,
}

enum PreparedAnswerKind<T: Queryable> {
    Count(Question<T, RowCount>),
    Exists(Question<T, Exists>),
    Summary {
        question: Question<T, Measures<ScalarRow>>,
        names: Vec<String>,
    },
    Groups {
        question: Question<T, RowOp>,
        out_names: Vec<String>,
    },
    Rows(Box<Selection<T, ScalarWindow<T>>>),
}

impl<T: Queryable> PreparedAnswer<T> {
    /// Returns the logical plan backing this prepared answer.
    pub fn plan(&self) -> &linqr::ir::LogicalPlan<T> {
        match &self.kind {
            PreparedAnswerKind::Count(q) => q.plan(),
            PreparedAnswerKind::Exists(q) => q.plan(),
            PreparedAnswerKind::Summary { question, .. } => question.plan(),
            PreparedAnswerKind::Groups { question, .. } => question.plan(),
            PreparedAnswerKind::Rows(selection) => selection.plan(),
        }
    }
    /// Executes this prepared operation synchronously against `source`, combining any compiled
    /// [`Permit`] with `source`'s current restrictions.
    pub fn run_sync<'g, S, E>(&self, source: S) -> Result<WireResponse, WireExecError<E>>
    where
        S: IntoRestricted<Entity = T> + 'g,
        Question<T, AllOp<ScalarRow, Projected>>:
            ExecSync<Checked<'g, S>, Output = Vec<ScalarRow>, Error = E>,
        Question<T, RowCount>: ExecSync<Checked<'g, S>, Output = usize, Error = E>,
        Question<T, Exists>: ExecSync<Checked<'g, S>, Output = bool, Error = E>,
        Question<T, Measures<ScalarRow>>:
            ExecSync<Checked<'g, S>, Output = ScalarRow, Error = E>,
    {
        let source = restrict(source, self.permit.as_ref());
        self.run_checked_sync(source)
    }

    /// Executes this prepared operation asynchronously against `source`, combining any compiled
    /// [`Permit`] with `source`'s current restrictions.
    pub async fn run_async<'g, S, E>(&self, source: S) -> Result<WireResponse, WireExecError<E>>
    where
        S: IntoRestricted<Entity = T> + 'g,
        Question<T, AllOp<ScalarRow, Projected>>:
            ExecAsync<Checked<'g, S>, Output = Vec<ScalarRow>, Error = E>,
        Question<T, RowCount>: ExecAsync<Checked<'g, S>, Output = usize, Error = E>,
        Question<T, Exists>: ExecAsync<Checked<'g, S>, Output = bool, Error = E>,
        Question<T, Measures<ScalarRow>>:
            ExecAsync<Checked<'g, S>, Output = ScalarRow, Error = E>,
    {
        let source = restrict(source, self.permit.as_ref());
        self.run_checked_async(source).await
    }

    fn run_checked_sync<'g, S, E>(
        &self,
        source: OwnedRestricted<'g, S>,
    ) -> Result<WireResponse, WireExecError<E>>
    where
        S: NarrowScope<Entity = T> + 'g,
        Question<T, AllOp<ScalarRow, Projected>>:
            ExecSync<OwnedRestricted<'g, S>, Output = Vec<ScalarRow>, Error = E>,
        Question<T, RowCount>: ExecSync<OwnedRestricted<'g, S>, Output = usize, Error = E>,
        Question<T, Exists>: ExecSync<OwnedRestricted<'g, S>, Output = bool, Error = E>,
        Question<T, Measures<ScalarRow>>:
            ExecSync<OwnedRestricted<'g, S>, Output = ScalarRow, Error = E>,
    {
        check_wire_demands(&self.demands, source.columns())?;
        match &self.kind {
            PreparedAnswerKind::Count(q) => {
                source.validate_rows(q.plan()).map_err(WireError::AccessDenied)?;
                let n = linqr::Exec::new(source, q.clone())
                    .run()
                    .map_err(WireExecError::Source)?;
                Ok(WireResponse::Count(n as u64))
            }
            PreparedAnswerKind::Exists(q) => {
                source.validate_rows(q.plan()).map_err(WireError::AccessDenied)?;
                let b = linqr::Exec::new(source, q.clone())
                    .run()
                    .map_err(WireExecError::Source)?;
                Ok(WireResponse::Exists(b))
            }
            PreparedAnswerKind::Summary { question, names } => {
                source
                    .validate_rows(question.plan())
                    .map_err(WireError::AccessDenied)?;
                let row = linqr::Exec::new(source, question.clone())
                    .run()
                    .map_err(WireExecError::Source)?;
                Ok(encode_summary_row(names.clone(), &row))
            }
            PreparedAnswerKind::Groups {
                question,
                out_names,
            } => {
                source
                    .validate_rows(question.plan())
                    .map_err(WireError::AccessDenied)?;
                let rows = linqr::Exec::new(source, question.clone())
                    .run()
                    .map_err(WireExecError::Source)?;
                Ok(encode_group_rows(out_names, rows))
            }
            PreparedAnswerKind::Rows(selection) => {
                let rows = selection
                    .bind_checked(source)?
                    .run()
                    .map_err(WireExecError::Source)?;
                Ok(WireResponse::Rows(rows))
            }
        }
    }

    async fn run_checked_async<'g, S, E>(
        &self,
        source: OwnedRestricted<'g, S>,
    ) -> Result<WireResponse, WireExecError<E>>
    where
        S: NarrowScope<Entity = T> + 'g,
        Question<T, AllOp<ScalarRow, Projected>>:
            ExecAsync<OwnedRestricted<'g, S>, Output = Vec<ScalarRow>, Error = E>,
        Question<T, RowCount>: ExecAsync<OwnedRestricted<'g, S>, Output = usize, Error = E>,
        Question<T, Exists>: ExecAsync<OwnedRestricted<'g, S>, Output = bool, Error = E>,
        Question<T, Measures<ScalarRow>>:
            ExecAsync<OwnedRestricted<'g, S>, Output = ScalarRow, Error = E>,
    {
        check_wire_demands(&self.demands, source.columns())?;
        match &self.kind {
            PreparedAnswerKind::Count(q) => {
                source.validate_rows(q.plan()).map_err(WireError::AccessDenied)?;
                let n = linqr::Exec::new(source, q.clone())
                    .await
                    .map_err(WireExecError::Source)?;
                Ok(WireResponse::Count(n as u64))
            }
            PreparedAnswerKind::Exists(q) => {
                source.validate_rows(q.plan()).map_err(WireError::AccessDenied)?;
                let b = linqr::Exec::new(source, q.clone())
                    .await
                    .map_err(WireExecError::Source)?;
                Ok(WireResponse::Exists(b))
            }
            PreparedAnswerKind::Summary { question, names } => {
                source
                    .validate_rows(question.plan())
                    .map_err(WireError::AccessDenied)?;
                let row = linqr::Exec::new(source, question.clone())
                    .await
                    .map_err(WireExecError::Source)?;
                Ok(encode_summary_row(names.clone(), &row))
            }
            PreparedAnswerKind::Groups {
                question,
                out_names,
            } => {
                source
                    .validate_rows(question.plan())
                    .map_err(WireError::AccessDenied)?;
                let rows = linqr::Exec::new(source, question.clone())
                    .await
                    .map_err(WireExecError::Source)?;
                Ok(encode_group_rows(out_names, rows))
            }
            PreparedAnswerKind::Rows(selection) => {
                let rows = selection
                    .bind_checked(source)?
                    .await
                    .map_err(WireExecError::Source)?;
                Ok(WireResponse::Rows(rows))
            }
        }
    }
}

/// One authorized, presented row together with its exact unmasked key tuple in declared
/// `HasKey::KEY_FIELDS` order.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyedRow {
    pub key: Vec<Scalar>,
    pub value: Value,
}

/// A compiled, reusable keyed snapshot selection guaranteed to preserve complete filtered and
/// projected rows with visible unmasked identity keys and completeness overflow detection.
pub struct KeyedSelection<T: Queryable> {
    question: Question<T, RowOp>,
    filter: Filter<T>,
    field_ids: Vec<FieldId>,
    columns: Vec<&'static ColumnDef>,
    key_positions: Vec<usize>,
    demands: Vec<WireColumnDemand>,
    max_rows: usize,
    implicit_select: bool,
    permit: Option<Permit<T>>,
}

impl<T: Queryable> KeyedSelection<T> {
    /// Returns the logical plan backing this keyed selection.
    pub fn plan(&self) -> &linqr::ir::LogicalPlan<T> {
        self.question.plan()
    }

    /// Returns the configured complete-snapshot capacity budget.
    pub fn max_rows(&self) -> usize {
        self.max_rows
    }

    /// Binds this prepared keyed selection to `source` under current authority, replaying all
    /// recorded filter, projection, and unmasked-key demands before execution.
    pub fn bind<'g, S: IntoRestricted<Entity = T> + 'g>(
        &self,
        source: S,
    ) -> Result<BoundKeyedSelection<'g, S::Base>, WireError> {
        let source = restrict(source, self.permit.as_ref());
        let presenter = source.columns().clone();
        let access = &presenter as &dyn ColumnAccess;
        check_wire_demands(&self.demands, access)?;
        let (columns, key_positions, question) = if self.implicit_select {
            let mut implicit_rec = DemandRecorder::new(None);
            let (ids, columns, key_positions) =
                resolve_keyed_projection(T::schema(), None, &mut implicit_rec, Some(access))?;
            let question = if columns.len() == self.columns.len() {
                self.question.clone()
            } else {
                project(self.filter.clone().into_plan(), &ids)?
                    .take(self.max_rows.saturating_add(1))
                    .all()
            };
            (columns, key_positions, question)
        } else {
            (
                self.columns.clone(),
                self.key_positions.clone(),
                self.question.clone(),
            )
        };
        source
            .validate_rows(question.plan())
            .map_err(WireError::AccessDenied)?;
        Ok(BoundKeyedSelection {
            exec: linqr::Exec::new(source, question),
            columns,
            key_positions,
            presenter,
            max_rows: self.max_rows,
            nested: false,
        })
    }

    /// Registers this selection's authorized filter (with any compiled and `extra_permit` sealed
    /// row scopes prepended) in `router` and returns its [`linqr::router::SubId`] together with a
    /// reusable [`KeyedRowPresenter`] for incremental CDC projection and masking.
    ///
    /// Replays all recorded filter, projection, and unmasked-key demands against the combined
    /// authority before registering anything in `router`. When supplied, `extra_permit`
    /// represents the source restrictions and runs before the selection's compiled permit,
    /// matching the scope order of `bind(source.permit(extra_permit))`.
    pub fn subscribe_router(
        &self,
        router: &mut linqr::router::Router<T>,
        extra_permit: Option<&Permit<T>>,
    ) -> Result<(linqr::router::SubId, KeyedRowPresenter<T>), WireError> {
        let combined = match (&self.permit, extra_permit) {
            (Some(base), Some(extra)) => extra.and_permit(base),
            (Some(base), None) => base.clone(),
            (None, Some(extra)) => extra.clone(),
            (None, None) => Permit::unrestricted(),
        };
        let access = combined.presenter() as &dyn ColumnAccess;
        check_wire_demands(&self.demands, access)?;
        let (field_ids, columns, key_positions) = if self.implicit_select {
            let mut implicit_rec = DemandRecorder::new(None);
            resolve_keyed_projection(T::schema(), None, &mut implicit_rec, Some(access))?
        } else {
            (
                self.field_ids.clone(),
                self.columns.clone(),
                self.key_positions.clone(),
            )
        };
        let sub_id = router
            .subscribe_permitted(&combined, self.filter.clone())
            .map_err(|err| match err {
                GuardedError::Denied(denied) => WireError::AccessDenied(denied),
                GuardedError::Source(eval) => WireError::QueryComplexity(eval.to_string()),
            })?;
        Ok((
            sub_id,
            KeyedRowPresenter {
                field_ids,
                columns,
                key_positions,
                permit: combined,
                nested: false,
            },
        ))
    }
}

/// Authorized single-row presenter returned by [`KeyedSelection::subscribe_router`].
///
/// Projects and masks only the permitted output columns of a matched entity without touching
/// denied or unselected fields, producing the exact same [`KeyedRow`] representation as
/// [`BoundKeyedSelection::run`].
pub struct KeyedRowPresenter<T: Queryable> {
    field_ids: Vec<FieldId>,
    columns: Vec<&'static ColumnDef>,
    key_positions: Vec<usize>,
    permit: Permit<T>,
    nested: bool,
}

impl<T: Queryable> KeyedRowPresenter<T> {
    /// Returns the projected columns in output order.
    pub fn columns(&self) -> &[&'static ColumnDef] {
        &self.columns
    }

    /// Emit nested JSON objects for multi-segment column paths.
    pub fn nested(mut self) -> Self {
        self.nested = true;
        self
    }

    /// Projects and veils a single matched `row` into a [`KeyedRow`].
    pub fn present_row(&self, row: &T) -> Result<KeyedRow, linqr::EvalError> {
        let mut scalars = Vec::with_capacity(self.field_ids.len());
        for &fid in &self.field_ids {
            scalars.push(row.field_scalar(fid).checked()?);
        }
        let key = self
            .key_positions
            .iter()
            .map(|&pos| scalars[pos].clone())
            .collect();
        let scalar_row = ScalarRow(scalars);
        let veil = self.permit.presenter().projected();
        let value = if self.nested {
            scalar_row_to_nested_json(&self.columns, &scalar_row, Some(&veil))
        } else {
            scalar_row_to_json(&self.columns, &scalar_row, Some(&veil))
        };
        Ok(KeyedRow { key, value })
    }
}

/// Bound completeness-checked keyed selection ready for `.run()` or `.await`.
#[must_use = "a BoundKeyedSelection does nothing unless `.await`ed or `.run()` is called"]
pub struct BoundKeyedSelection<'g, S: NarrowScope> {
    exec: linqr::Exec<OwnedRestricted<'g, S>, Question<S::Entity, RowOp>>,
    columns: Vec<&'static ColumnDef>,
    key_positions: Vec<usize>,
    presenter: Columns<'g, S::Entity>,
    max_rows: usize,
    nested: bool,
}

fn finish_keyed<T: Queryable, E>(
    columns: &[&ColumnDef],
    key_positions: &[usize],
    presenter: &Columns<'_, T>,
    max_rows: usize,
    nested: bool,
    rows: Vec<ScalarRow>,
) -> Result<Vec<KeyedRow>, WireExecError<E>> {
    if rows.len() > max_rows {
        return Err(WireExecError::Wire(WireError::SnapshotCapacityExceeded {
            max_rows,
        }));
    }
    let veil = presenter.projected();
    let encode_row = if nested {
        scalar_row_to_nested_json
    } else {
        scalar_row_to_json
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let key = key_positions
            .iter()
            .map(|&pos| row.as_slice()[pos].clone())
            .collect();
        let value = encode_row(columns, &row, Some(&veil));
        out.push(KeyedRow { key, value });
    }
    Ok(out)
}

impl<'g, S: NarrowScope> BoundKeyedSelection<'g, S> {
    /// Returns the projected columns in output order.
    pub fn columns(&self) -> &[&'static ColumnDef] {
        &self.columns
    }

    /// Emit nested JSON objects for multi-segment column paths.
    pub fn nested(mut self) -> Self {
        self.nested = true;
        self
    }

    /// Executes the completeness-checked keyed snapshot synchronously.
    pub fn run<E>(self) -> Result<Vec<KeyedRow>, WireExecError<E>>
    where
        Question<S::Entity, RowOp>: ExecSync<OwnedRestricted<'g, S>, Output = Vec<ScalarRow>, Error = E>,
    {
        let rows = self.exec.run().map_err(WireExecError::Source)?;
        finish_keyed(
            &self.columns,
            &self.key_positions,
            &self.presenter,
            self.max_rows,
            self.nested,
            rows,
        )
    }
}

#[doc(hidden)]
pub struct BoundKeyedSelectionFuture<'g, T: Queryable, Fut> {
    fut: Fut,
    columns: Vec<&'static ColumnDef>,
    key_positions: Vec<usize>,
    presenter: Columns<'g, T>,
    max_rows: usize,
    nested: bool,
}

impl<'g, T: Queryable, Fut, E> std::future::Future for BoundKeyedSelectionFuture<'g, T, Fut>
where
    Fut: std::future::Future<Output = Result<Vec<ScalarRow>, E>> + Unpin,
{
    type Output = Result<Vec<KeyedRow>, WireExecError<E>>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.get_mut();
        match std::pin::Pin::new(&mut this.fut).poll(cx) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(Err(err)) => {
                std::task::Poll::Ready(Err(WireExecError::Source(err)))
            }
            std::task::Poll::Ready(Ok(rows)) => std::task::Poll::Ready(finish_keyed(
                &this.columns,
                &this.key_positions,
                &this.presenter,
                this.max_rows,
                this.nested,
                rows,
            )),
        }
    }
}

impl<'g, S: NarrowScope> std::future::IntoFuture for BoundKeyedSelection<'g, S>
where
    Question<S::Entity, RowOp>: ExecAsync<OwnedRestricted<'g, S>, Output = Vec<ScalarRow>>,
{
    type Output = Result<
        Vec<KeyedRow>,
        WireExecError<<Question<S::Entity, RowOp> as ExecAsync<OwnedRestricted<'g, S>>>::Error>,
    >;
    type IntoFuture = BoundKeyedSelectionFuture<
        'g,
        S::Entity,
        <linqr::Exec<OwnedRestricted<'g, S>, Question<S::Entity, RowOp>> as std::future::IntoFuture>::IntoFuture,
    >;

    fn into_future(self) -> Self::IntoFuture {
        BoundKeyedSelectionFuture {
            fut: std::future::IntoFuture::into_future(self.exec),
            columns: self.columns,
            key_positions: self.key_positions,
            presenter: self.presenter,
            max_rows: self.max_rows,
            nested: self.nested,
        }
    }
}

