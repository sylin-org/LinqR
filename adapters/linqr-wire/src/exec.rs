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

/// A compiled caller operation together with its sealed source restriction.
/// Binding combines the caller permit with the base source restrictions.
pub struct Compiled<T: Queryable, Op> {
    operation: Op,
    permit: Option<Permit<T>>,
}

impl<T: Queryable, Op> Compiled<T, Op> {
    fn new(operation: Op, permit: Option<&Permit<T>>) -> Self {
        Self {
            operation,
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
    ) -> linqr::Query<Checked<'g, S>, T, linqr::ir::Predicate> {
        restrict(source, self.permit.as_ref()).apply(&self.operation)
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
        rebuild: impl FnOnce(Plan<T, ScalarRow, Projected>, Option<&PageRequest>) -> K,
        finish: impl FnOnce(&K, &Checked<'g, S>) -> Result<Question<T, Op>, WireError>,
    ) -> Result<BoundSelection<'g, S::Base, Op>, WireError> {
        let source = restrict(source, self.permit.as_ref());
        let presenter = source.columns().clone();
        let rebuilt;
        let (columns, intent) = match &self.implicit {
            Some((plan, page)) => {
                let (ids, columns) =
                    resolve_projection(T::schema(), None, None, Some(&presenter as &dyn ColumnAccess))?;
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
        self.request(source, window, |intent, source| {
            Ok(intent.bind(source, |p| p.into_projected_window())?.all())
        })
    }
}

impl<T: Queryable> Selection<T, Question<T, PageOp>> {
    pub fn plan(&self) -> &linqr::ir::LogicalPlan<T> { self.intent.plan() }

    pub fn bind<'g, S: IntoRestricted<Entity = T> + 'g>(
        &self, source: S,
    ) -> Result<BoundSelection<'g, S::Base, PageOp>, WireError> {
        self.request(source, |plan, page| page.expect("page selection").question(plan),
            |question, _| Ok(question.clone()))
    }
}

impl WireQuery {
    fn ordered<T: Queryable>(
        &self,
        grants: Option<&dyn ColumnAccess>,
    ) -> Result<Plan<T>, WireError> {
        let filter = compile_user_filter(self, grants)?;
        let order = resolve_sort_specs(T::schema(), &self.order_by, grants)?;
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
        Ok(Compiled::new(compile_user_filter(self, grants)?, permit))
    }

    fn base<T: Queryable>(
        &self,
        grants: Option<&dyn ColumnAccess>,
        limits: WireLimits,
    ) -> Result<(Plan<T>, Option<PageRequest>), WireError> {
        let plan = self.ordered(grants)?;
        if self.cursor.is_some() {
            Ok((plan, Some(self.page(limits)?)))
        } else {
            Ok((self.window(plan, limits)?, None))
        }
    }

    /// Compile a restricted, reusable whole-row query.
    pub fn compile_whole_plan<T: Queryable>(
        &self, permit: Option<&Permit<T>>, limits: WireLimits,
    ) -> Result<Compiled<T, Window<T>>, WireError> {
        let grants = permit.map(|p| p.presenter() as &dyn ColumnAccess);
        let (base, page) = self.base(grants, limits)?;
        Ok(Compiled::new(window(base, page.as_ref()), permit))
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
        let schema = T::schema();
        if self.distinct {
            let (ids, columns, order, take) = resolve_distinct_specs(schema, self, grants, limits)?;
            let filter = compile_user_filter(self, grants)?;
            let projected = filter
                .into_plan()
                .group_by_fields(&ids, &[], &order)
                .map_err(|e| WireError::QueryComplexity(e.to_string()))?;
            let windowed = projected.skip_opt(self.skip).take(take);
            return Ok(Selection {
                intent: Window::Rows(windowed),
                columns,
                implicit: None,
                permit: permit.cloned(),
            });
        }
        let (base, page) = self.base(grants, limits)?;
        let (ids, columns) = resolve_projection(schema, self.select.as_deref(), grants, None)?;
        let intent = window(project(base.clone(), &ids)?, page.as_ref());
        Ok(Selection {
            intent,
            columns,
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
        let base = self.ordered(grants)?;
        let (ids, columns) = resolve_projection(T::schema(), self.select.as_deref(), grants, None)?;
        let page = self.page(limits)?;
        let intent = page.question(project(base.clone(), &ids)?);
        Ok(Selection {
            intent,
            columns,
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
        grants: &dyn ColumnAccess,
        limits: WireLimits,
    ) -> Result<(Plan<T, ScalarRow, Projected>, Vec<String>), WireError> {
        let (key_ids, aggs, order, out_names, take) =
            resolve_group_specs(T::schema(), self, key_names, grants, limits)?;
        let filter = compile_user_filter(self, Some(grants))?;
        let grouped = filter
            .into_plan()
            .group_by_fields(&key_ids, &aggs, &order)
            .map_err(|e| WireError::QueryComplexity(e.to_string()))?;
        Ok((grouped.skip_opt(self.skip).take(take), out_names))
    }

    fn prepare_answer<T: Queryable>(
        &self,
        grants: &dyn ColumnAccess,
        limits: WireLimits,
    ) -> Result<PreparedAnswer<T>, WireError> {
        validate_analytical_mode(self)?;
        if let Some(terminal) = self.terminal {
            let plan = compile_user_filter(self, Some(grants))?.into_plan();
            return Ok(match terminal {
                WireTerminal::Count => PreparedAnswer::Count(plan.count()),
                WireTerminal::Exists => PreparedAnswer::Exists(plan.exists()),
            });
        }
        if let Some(summarize) = &self.summarize {
            let (names, aggs) = resolve_wire_aggs(T::schema(), summarize, grants)?;
            let question = compile_user_filter::<T>(self, Some(grants))?
                .into_plan()
                .summarize_fields(&aggs)
                .map_err(|e| WireError::QueryComplexity(e.to_string()))?;
            return Ok(PreparedAnswer::Summary(question, names));
        }
        if let Some(group_by) = &self.group_by {
            let (plan, out_names) = self.build_group_plan(group_by, grants, limits)?;
            return Ok(PreparedAnswer::Groups(plan.all(), out_names));
        }
        let selection = self.scalar_plan(Some(grants), None, limits)?;
        Ok(PreparedAnswer::Rows(Box::new(selection)))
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
        match self.prepare_answer(source.columns(), limits)? {
            PreparedAnswer::Count(q) => {
                let n = linqr::Exec::new(source, q).run().map_err(WireExecError::Source)?;
                Ok(WireResponse::Count(n as u64))
            }
            PreparedAnswer::Exists(q) => {
                let b = linqr::Exec::new(source, q).run().map_err(WireExecError::Source)?;
                Ok(WireResponse::Exists(b))
            }
            PreparedAnswer::Summary(q, names) => {
                let row = linqr::Exec::new(source, q).run().map_err(WireExecError::Source)?;
                Ok(encode_summary_row(names, &row))
            }
            PreparedAnswer::Groups(q, out_names) => {
                let rows = linqr::Exec::new(source, q).run().map_err(WireExecError::Source)?;
                Ok(encode_group_rows(&out_names, rows))
            }
            PreparedAnswer::Rows(selection) => {
                let rows = selection.bind(source)?.run().map_err(WireExecError::Source)?;
                Ok(WireResponse::Rows(rows))
            }
        }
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
        match self.prepare_answer(source.columns(), limits)? {
            PreparedAnswer::Count(q) => {
                let n = linqr::Exec::new(source, q).await.map_err(WireExecError::Source)?;
                Ok(WireResponse::Count(n as u64))
            }
            PreparedAnswer::Exists(q) => {
                let b = linqr::Exec::new(source, q).await.map_err(WireExecError::Source)?;
                Ok(WireResponse::Exists(b))
            }
            PreparedAnswer::Summary(q, names) => {
                let row = linqr::Exec::new(source, q).await.map_err(WireExecError::Source)?;
                Ok(encode_summary_row(names, &row))
            }
            PreparedAnswer::Groups(q, out_names) => {
                let rows = linqr::Exec::new(source, q).await.map_err(WireExecError::Source)?;
                Ok(encode_group_rows(&out_names, rows))
            }
            PreparedAnswer::Rows(selection) => {
                let rows = selection.bind(source)?.await.map_err(WireExecError::Source)?;
                Ok(WireResponse::Rows(rows))
            }
        }
    }
}

enum PreparedAnswer<T: Queryable> {
    Count(Question<T, RowCount>),
    Exists(Question<T, Exists>),
    Summary(Question<T, Measures<ScalarRow>>, Vec<String>),
    Groups(Question<T, RowOp>, Vec<String>),
    Rows(Box<Selection<T, ScalarWindow<T>>>),
}

