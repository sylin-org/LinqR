use super::compile::*;
use super::*;

type RowOp = AllOp<ScalarRow, Projected>;
type PageOp = SeekOp<ScalarRow>;
use linqr::exec::{Answer, AnswerOf};
use linqr::guard::Restricted;
use linqr::snapshot::{CompleteSnapshot, SelectionId, SnapshotIdentity};
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll, ready},
};

/// A family of questions available to a caller. A permit accepts predicates,
/// `permit.answers(limits)` accepts bounded requests and
/// `permit.answers(AllOrError { max_rows })` requires complete selections.
/// Text adapters use the same allowed fields.
pub trait Questions {
    type Entity: Queryable;
    type Question;
    const DELIVERY: WireDelivery;

    /// All uses allowed by the permit, before choosing an answer shape.
    fn schema(&self) -> Value
    where
        Self: std::borrow::Borrow<Permit<'static, Self::Entity>>,
    {
        let fields = schema::fields(Self::Entity::schema(), self.borrow().columns(), None);
        schema::entity_schema(Self::Entity::NAME, fields)
    }

    /// Only a permit chooses a budget. A prepared family cannot replace it.
    fn answers<L>(&self, limit: L) -> Requests<Self::Entity, L>
    where
        Self: std::borrow::Borrow<Permit<'static, Self::Entity>>,
        Requests<Self::Entity, L>: Questions<Entity = Self::Entity>,
    {
        Requests {
            permit: self.borrow().clone(),
            limit,
            max_per_group: None,
            ordering: false,
            key_columns: None,
        }
    }

    /// Fields usable in at least one supported position. Compilation checks
    /// the actual position, shape and current grant on every request.
    fn fields(&self) -> impl Iterator<Item = OfferedField>;

    /// Compile an already decoded request, including one from a host dialect.
    fn compile(&self, request: &WireQuery) -> Result<Self::Question, WireError>;

    /// Check JSON text or a decoded JSON value under the same permit.
    fn json(
        &self,
        input: impl TryInto<WireQuery, Error = WireError>,
    ) -> Result<Self::Question, WireError> {
        self.compile(&input.try_into()?)
    }

    /// Describe this question family using the host's tool name.
    fn describe_tool(&self, name: &str) -> Value {
        let verb = match Self::DELIVERY {
            WireDelivery::Rule => "Match",
            WireDelivery::Answer => "Query",
            WireDelivery::KeyedSnapshot => "Read a complete snapshot of",
        };
        self.describe_tool_with(name, &format!("{verb} {}", Self::Entity::NAME))
    }

    fn describe_tool_with(&self, name: &str, description: &str) -> Value;
}

/// The same authority and budget drive discovery and compilation.
/// Only the original permit can choose a different budget.
///
/// ```compile_fail
/// use linqr::prelude::*;
/// use linqr_wire::{AllOrError, Questions, Requests, WireLimits};
/// fn replace<T: Queryable>(bounded: &Requests<T, WireLimits>) {
///     bounded.answers(AllOrError { max_rows: 100 });
/// }
/// ```
pub struct Requests<T: Queryable, L> {
    permit: Permit<'static, T>,
    limit: L,
    max_per_group: Option<usize>,
    ordering: bool,
    key_columns: Option<Vec<String>>,
}

impl<T: Queryable> Requests<T, WireLimits> {
    /// Caps `per_group.take` independently of [`WireLimits::max_take`].
    /// Values above `max_take` are clamped to `max_take`.
    pub fn with_max_per_group(mut self, max: usize) -> Self {
        self.max_per_group = Some(max);
        self
    }

    fn effective_max_per_group(&self) -> usize {
        self.max_per_group
            .map_or(self.limit.max_take, |max| max.min(self.limit.max_take))
    }
}

/// An untrusted predicate cannot be separated from its mandatory scope.
pub struct AuthorizedRule<T: Queryable> {
    permit: Permit<'static, T>,
    filter: Rule<T>,
}

impl<T: Queryable> Questions for Permit<'static, T> {
    type Entity = T;
    type Question = AuthorizedRule<T>;
    const DELIVERY: WireDelivery = WireDelivery::Rule;

    fn fields(&self) -> impl Iterator<Item = OfferedField> {
        schema::fields(T::schema(), self.columns(), Some(Self::DELIVERY))
    }

    fn describe_tool_with(&self, name: &str, description: &str) -> Value {
        schema::describe_filter(T::NAME, T::schema(), name, description, self.fields(), None)
    }

    fn compile(&self, query: &WireQuery) -> Result<AuthorizedRule<T>, WireError> {
        validate(query, Self::DELIVERY)?;
        let filter = compile_user_filter(query, &mut DemandRecorder::new(self.columns()))?;
        Ok(AuthorizedRule {
            permit: self.clone(),
            filter,
        })
    }
}

impl<T: Queryable> AuthorizedRule<T> {
    /// Register interest only. A routing hit never authorizes a row.
    #[cfg(feature = "router")]
    pub fn subscribe(
        &self,
        router: &mut linqr::router::Router<T>,
    ) -> Result<linqr::router::SubId, WireError> {
        let permit = &self.permit;
        router
            .subscribe_permitted(permit, &self.filter)
            .map_err(|err| match err {
                GuardedError::Denied(denied) => WireError::AccessDenied(denied),
                GuardedError::Source(eval) => WireError::QueryComplexity(eval.to_string()),
                other => WireError::QueryComplexity(other.to_string()),
            })
    }

    /// Materialize a bounded local join input under both the row scope and predicate.
    /// Since a whole entity can be probed on any field, every column must be
    /// visible and filterable. Validate the declared keys even for empty inputs.
    pub fn matching_rows(
        &self,
        source: &[T],
        join_columns: &[&str],
        max_rows: usize,
    ) -> Result<Vec<T>, WireExecError<linqr::EvalError>>
    where
        T: Clone,
    {
        let schema = T::schema();
        for key in join_columns {
            lookup_column(schema, key)?;
        }
        for col in &schema.columns {
            check_wire_demand(typed_demand(col), self.permit.columns())?;
            self.permit
                .columns()
                .check_column(col, ColumnUsage::Project)
                .map_err(WireError::AccessDenied)?;
        }
        let mut rows = Vec::new();
        for row in source {
            if self.matches(row).map_err(failure)? {
                if rows.len() == max_rows {
                    return Err(WireError::SnapshotCapacityExceeded { max_rows }.into());
                }
                rows.push(row.clone());
            }
        }
        Ok(rows)
    }

    /// Extract join keys from rows satisfying both the permit scope and the predicate.
    /// Columns must be distinct, filterable, projectable and unveiled. At least
    /// one is required. Tuples follow the requested column order and retain
    /// source order and repeated values. Exceeding `max_rows` fails the whole read.
    pub fn matching_keys(
        &self,
        source: &[T],
        join_columns: &[&str],
        max_rows: usize,
    ) -> Result<Vec<Vec<Scalar>>, WireExecError<linqr::EvalError>> {
        if join_columns.is_empty() {
            return Err(WireError::EmptyProjection.into());
        }
        let schema = T::schema();
        let mut ids = Vec::new();
        for &name in join_columns {
            let (id, col) = lookup_column(schema, name)?;
            check_wire_demand(
                WireColumnDemand {
                    usages: &[ColumnUsage::Filter, ColumnUsage::Project],
                    ..typed_demand(col)
                },
                self.permit.columns(),
            )?;
            if ids.contains(&id) {
                return Err(WireError::DuplicateProjection(name.to_owned()).into());
            }
            ids.push(id);
        }

        let mut keys = Vec::new();
        for row in source {
            if !self.matches(row).map_err(failure)? {
                continue;
            }
            if keys.len() == max_rows {
                return Err(WireError::SnapshotCapacityExceeded { max_rows }.into());
            }
            let key = ids
                .iter()
                .map(|&id| row.field_scalar(id).checked())
                .collect::<Result<Vec<_>, _>>()
                .map_err(WireExecError::Source)?;
            keys.push(key);
        }
        Ok(keys)
    }

    pub fn matches(&self, row: &T) -> Result<bool, GuardedError<linqr::EvalError>> {
        self.permit.matches(&self.filter, row)
    }
}

impl WireQuery {
    /// Compile a trusted predicate. For untrusted input use [`Questions::compile`].
    pub fn compile<T: Queryable>(&self) -> Result<Rule<T>, WireError> {
        validate(self, WireDelivery::Rule)?;
        compile_user_filter(
            self,
            &mut DemandRecorder::new(Permit::<T>::unrestricted().columns()),
        )
    }
}

type Cols = Vec<&'static ColumnDef>;

/// Omitted projections can shrink when a source further restricts the grant.
/// An explicit selection is exact and is checked by replaying its demands.
#[doc(hidden)]
#[derive(Clone)]
pub struct Projection {
    ids: Vec<FieldId>,
    columns: Cols,
    keys: Vec<usize>,
    implicit: bool,
    nested: bool,
}

impl Projection {
    fn resolve<T: Queryable>(
        fields: Option<&[impl AsRef<str>]>,
        rec: &mut DemandRecorder<'_>,
    ) -> Result<Self, WireError> {
        let (ids, columns) = resolve_projection(T::schema(), fields, rec, false)?;
        let keys = Vec::new();
        Ok(Self {
            ids,
            columns,
            keys,
            implicit: fields.is_none(),
            nested: false,
        })
    }

    fn narrow<T: Queryable>(&self, columns: &Columns<'_, T>) -> Result<Option<Self>, WireError> {
        if !self.implicit
            || self
                .columns
                .iter()
                .all(|c| columns.allows(c, ColumnUsage::Project))
        {
            return Ok(None);
        }
        let mut fields = Self::resolve::<T>(None::<&[&str]>, &mut DemandRecorder::new(columns))?;
        // Implicit projections are recomputed against the bound source.
        // Demands already require every identity column to remain visible.
        for &key in &self.keys {
            let id = self.ids[key];
            fields.keys.push(
                fields
                    .ids
                    .iter()
                    .position(|&col| col == id)
                    .ok_or_else(|| WireError::MissingKeyColumn {
                        field: T::schema().col(id).path.join("."),
                        reason: "key no longer visible",
                    })?,
            );
        }
        fields.nested = self.nested;
        Ok(Some(fields))
    }

    fn project<T: Queryable>(
        &self,
        plan: Plan<T>,
    ) -> Result<Plan<T, ScalarRow, Projected>, WireError> {
        plan.select_fields(&self.ids)
            .map_err(|_| WireError::EmptyProjection)
    }

    fn snapshot<T: Queryable>(
        &self,
        filter: &Rule<T>,
        limit: AllOrError,
        order: &[(FieldId, SortDir)],
    ) -> Result<Question<T, RowOp>, WireError> {
        let plan = Plan::from(filter.clone());
        let plan = if order.is_empty() {
            plan
        } else {
            plan.order_by(|_| Q(order))
        };
        Ok(self
            .project(plan)?
            .take(limit.max_rows.saturating_add(1))
            .all())
    }

    fn keyed(&self, row: &ScalarRow, veil: &dyn ScalarPresenter) -> KeyedRow {
        let key = self.keys.iter().map(|&i| row[i].clone()).collect();
        (key, present_row(&self.columns, row, veil, self.nested))
    }
}

fn encode<T: Queryable>(
    columns: &[&ColumnDef],
    presenter: &Columns<'_, T>,
    nested: bool,
    rows: &[ScalarRow],
) -> Vec<Value> {
    let veil = presenter.projected();
    rows.iter()
        .map(|row| present_row(columns, row, &veil, nested))
        .collect()
}

/// One question with a runtime answer shape.
pub struct PreparedAnswer<T: Queryable> {
    merge_query: WireQuery,
    permit: Permit<'static, T>,
    demands: Vec<WireColumnDemand>,
    intent: Intent<T>,
}

struct RowInput<T: Queryable> {
    base: Plan<T>,
    skip: Option<usize>,
    take: usize,
}

impl<T: Queryable> RowInput<T> {
    fn project(&self, fields: &Projection) -> Result<Question<T, RowOp>, WireError> {
        Ok(fields
            .project(self.base.clone())?
            .skip(self.skip)
            .take(self.take)
            .all())
    }
}

enum Intent<T: Queryable> {
    Count(Question<T, RowCount>),
    Exists(Question<T, Exists>),
    Summary(Question<T, Measures<ScalarRow>>, Vec<String>),
    Groups(Question<T, RowOp>, Vec<String>),
    Rows(Question<T, RowOp>, Projection, Option<RowInput<T>>),
    Page(
        Question<T, PageOp>,
        Projection,
        Option<Plan<T>>,
        Option<Cursor>,
        usize,
    ),
}

impl<T: Queryable> Questions for Requests<T, WireLimits> {
    type Entity = T;
    type Question = PreparedAnswer<T>;
    const DELIVERY: WireDelivery = WireDelivery::Answer;

    fn fields(&self) -> impl Iterator<Item = OfferedField> {
        schema::fields(T::schema(), self.permit.columns(), Some(Self::DELIVERY))
    }

    fn describe_tool_with(&self, name: &str, description: &str) -> Value {
        schema::describe_answers(
            T::schema(),
            self.fields(),
            name,
            description,
            self.permit.columns(),
            self.limit.max_take,
            self.effective_max_per_group(),
        )
    }

    /// Preserve the complete request, including terminal and page metadata.
    fn compile(&self, request: &WireQuery) -> Result<PreparedAnswer<T>, WireError> {
        validate(request, Self::DELIVERY)?;
        let mut rec = DemandRecorder::new(self.permit.columns());
        let plan = Plan::from(compile_user_filter::<T>(request, &mut rec)?);
        let schema = T::schema();
        let intent = if let Some(terminal) = request.terminal {
            match terminal {
                WireTerminal::Count => Intent::Count(plan.count()),
                WireTerminal::Exists => Intent::Exists(plan.exists()),
            }
        } else if let Some(keys) = &request.group_by {
            let (ids, aggs, order, names, take) =
                resolve_group_specs(schema, request, keys, &mut rec, self.limit)?;
            Intent::Groups(
                plan.group_by_fields(&ids, &aggs, &order)
                    .map_err(|e| WireError::QueryComplexity(e.to_string()))?
                    .skip(request.skip)
                    .take(take)
                    .all(),
                names,
            )
        } else if let Some(summary) = &request.aggregate {
            let (names, aggs) = resolve_wire_aggs(schema, summary, &mut rec)?;
            Intent::Summary(
                plan.aggregate_fields(&aggs)
                    .map_err(|e| WireError::QueryComplexity(e.to_string()))?,
                names,
            )
        } else if request.distinct {
            let (ids, columns, order, take) =
                resolve_distinct_specs(schema, request, &mut rec, self.limit)?;
            let rows = plan
                .group_by_fields(&ids, &[], &order)
                .map_err(|e| WireError::QueryComplexity(e.to_string()))?
                .skip(request.skip)
                .take(take);
            // Changing a distinct tuple would change membership. Keep its full demands.
            Intent::Rows(
                rows.all(),
                Projection {
                    ids,
                    columns,
                    keys: Vec::new(),
                    implicit: false,
                    nested: false,
                },
                None,
            )
        } else {
            let plan = if let Some(pg) = &request.per_group {
                let (keys, pg_order, pg_skip, pg_take) =
                    resolve_group_window(schema, pg, &mut rec, self.effective_max_per_group())?;
                plan.group_window_fields(&keys, &pg_order, pg_skip, pg_take)
                    .map_err(|e| WireError::QueryComplexity(e.to_string()))?
            } else {
                plan
            };
            let order = resolve_sort_specs(schema, &request.order_by, &mut rec)?;
            let plan = if order.is_empty() {
                plan
            } else {
                plan.order_by(|_| Q(order.as_slice()))
            };
            let fields = Projection::resolve::<T>(request.select.as_deref(), &mut rec)?;
            let take = resolve_take(request.take, self.limit)?;
            if request.page || request.cursor.is_some() {
                if request.order_by.is_empty() {
                    return Err(map_seek_error::<std::convert::Infallible>(
                        SeekError::RequiresOrderBy,
                    ));
                }
                if take == 0 {
                    return Err(map_seek_error::<std::convert::Infallible>(
                        SeekError::ZeroLimit,
                    ));
                }
                let mut covers_key = false;
                let mut seen = Vec::with_capacity(order.len());
                for &(fid, _) in &order {
                    seen.push(fid);
                    rec.require(WireColumnDemand {
                        col: schema.col(fid),
                        usages: CURSOR_ONLY_USAGES,
                        veil_refusal: None,
                    })?;
                    if !schema.key.is_empty() && schema.key.iter().all(|pk| seen.contains(pk)) {
                        covers_key = true;
                        break;
                    }
                }
                if !covers_key {
                    for &fid in schema.key {
                        if !seen.contains(&fid) {
                            rec.require(WireColumnDemand {
                                col: schema.col(fid),
                                usages: CURSOR_ONLY_USAGES,
                                veil_refusal: None,
                            })?;
                        }
                    }
                }
                let projected = fields.project(plan.clone())?;
                let cursor = request
                    .cursor
                    .as_deref()
                    .map(|s| Cursor::from_str(s).expect("infallible"));
                let question = projected.page(take).after(cursor.as_ref());
                Intent::Page(
                    question,
                    fields,
                    request.select.is_none().then_some(plan),
                    cursor,
                    take,
                )
            } else {
                let input = RowInput {
                    base: plan,
                    skip: request.skip,
                    take,
                };
                let question = input.project(&fields)?;
                let base = fields.implicit.then_some(input);
                Intent::Rows(question, fields, base)
            }
        };
        // Retain only the shape needed for federation, never a second copy of the filter.
        let merge_query = WireQuery {
            order_by: request.order_by.clone(),
            group_by: request.group_by.clone(),
            aggregate: request.aggregate.clone(),
            terminal: request.terminal,
            skip: request.skip,
            take: Some(resolve_take(request.take, self.limit)?),
            page: request.page || request.cursor.is_some(),
            distinct: request.distinct,
            per_group: request.per_group.clone(),
            ..Default::default()
        };
        Ok(PreparedAnswer {
            merge_query,
            permit: self.permit.clone(),
            demands: rec.finish(),
            intent,
        })
    }
}

impl<T: Queryable> PreparedAnswer<T> {
    /// Merge complete, already authorized shard responses with the compiled global
    /// window and entity types. Supply all sort keys and each shard exactly once.
    /// This does not execute filters, apply veils or authenticate the inputs.
    pub fn merge(&self, responses: Vec<WireResponse>) -> Result<WireResponse, WireError> {
        crate::federated::merge_typed(&self.merge_query, T::schema(), responses)
    }

    pub fn nested(mut self) -> Self {
        if let Intent::Rows(_, fields, _) | Intent::Page(_, fields, ..) = &mut self.intent {
            fields.nested = true;
        }
        self
    }

    pub fn plan(&self) -> &linqr::ir::LogicalPlan<T> {
        match &self.intent {
            Intent::Count(q) => q.plan(),
            Intent::Exists(q) => q.plan(),
            Intent::Summary(q, _) => q.plan(),
            Intent::Groups(q, _) | Intent::Rows(q, ..) => q.plan(),
            Intent::Page(q, ..) => q.plan(),
        }
    }

    fn narrow(&self, access: &Columns<'_, T>) -> Result<Option<Intent<T>>, WireError> {
        check_wire_demands(&self.demands, access)?;
        Ok(match &self.intent {
            Intent::Rows(_, fields, Some(base)) => {
                let Some(fields) = fields.narrow(access)? else {
                    return Ok(None);
                };
                Some(Intent::Rows(base.project(&fields)?, fields, None))
            }
            Intent::Page(_, fields, Some(base), cursor, take) => {
                let Some(fields) = fields.narrow(access)? else {
                    return Ok(None);
                };
                let page = fields
                    .project(base.clone())?
                    .page(*take)
                    .after(cursor.as_ref());
                Some(Intent::Page(page, fields, None, cursor.clone(), *take))
            }
            _ => None,
        })
    }
}

/// A presented row and its visible, unmasked key in declaration order.
pub type KeyedRow = (Vec<Scalar>, Value);

/// Complete result of a successful capacity-probed selection. The rows can be
/// inspected but cannot be edited or truncated while retaining their provenance.
#[derive(Debug, Clone)]
pub struct KeyedAnswer {
    selection: SelectionId,
    rows: Vec<KeyedRow>,
}

impl KeyedAnswer {
    /// Attach the host's logical source, policy epoch and revision from this read.
    /// Rotate the epoch for any change of authority, including a source-side grant.
    pub fn snapshot(
        self,
        source: u64,
        policy_epoch: u64,
        revision: Option<u64>,
    ) -> CompleteSnapshot<Vec<Scalar>, Value> {
        self.selection
            .bind(source, policy_epoch)
            .assert_complete(self.rows, revision)
    }
}

impl std::ops::Deref for KeyedAnswer {
    type Target = [KeyedRow];
    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

impl IntoIterator for KeyedAnswer {
    type Item = KeyedRow;
    type IntoIter = std::vec::IntoIter<KeyedRow>;
    fn into_iter(self) -> Self::IntoIter {
        self.rows.into_iter()
    }
}

/// A complete view, bounded by a capacity probe and identified by visible keys.
pub struct KeyedSelection<T: Queryable> {
    selection: SelectionId,
    rule: AuthorizedRule<T>,
    demands: Vec<WireColumnDemand>,
    fields: Projection,
    question: Question<T, RowOp>,
    limit: AllOrError,
    order: Vec<(FieldId, SortDir)>,
}

impl<T: Queryable> Requests<T, AllOrError> {
    /// Permit authorized ordering of complete snapshots. Incremental edits stay keyed.
    pub fn allow_ordering(mut self) -> Self {
        self.ordering = true;
        self
    }
    /// Override identity with ordered, visible, non-veiled fields. Unselected
    /// keys appear only in the key tuple. An empty list produces a unit key
    /// for singleton views. Reconciliation must reject duplicate identities.
    pub fn with_key_columns(mut self, keys: &[&str]) -> Self {
        self.key_columns = Some(keys.iter().map(|s| s.to_string()).collect());
        self
    }
}

impl<T: Queryable> Questions for Requests<T, AllOrError> {
    type Entity = T;
    type Question = KeyedSelection<T>;
    const DELIVERY: WireDelivery = WireDelivery::KeyedSnapshot;

    fn fields(&self) -> impl Iterator<Item = OfferedField> {
        schema::fields_with_keys(
            T::schema(),
            self.permit.columns(),
            Some(Self::DELIVERY),
            self.key_columns.as_deref(),
            self.ordering,
        )
    }

    fn describe_tool_with(&self, name: &str, description: &str) -> Value {
        schema::describe_filter(
            T::NAME,
            T::schema(),
            name,
            description,
            self.fields(),
            Some((self.limit, self.key_columns.as_deref())),
        )
    }

    fn compile(&self, request: &WireQuery) -> Result<KeyedSelection<T>, WireError> {
        validate_options(request, Self::DELIVERY, self.ordering)?;
        let mut rec = DemandRecorder::new(self.permit.columns());
        let filter = compile_user_filter::<T>(request, &mut rec)?;
        let order = resolve_sort_specs(T::schema(), &request.order_by, &mut rec)?;
        for &(id, _) in &order {
            rec.require(WireColumnDemand {
                col: T::schema().col(id),
                usages: &[],
                veil_refusal: Some(VeilRefusal::AccessDenied(
                    ColumnUsage::Sort,
                    "cannot order by a veiled field",
                )),
            })?;
        }
        let (ids, columns, keys) = resolve_keyed_projection(
            T::schema(),
            request.select.as_deref(),
            &mut rec,
            self.key_columns.as_deref(),
        )?;
        let fields = Projection {
            ids,
            columns,
            keys,
            implicit: request.select.is_none(),
            nested: false,
        };
        let question = fields.snapshot(&filter, self.limit, &order)?;
        Ok(KeyedSelection {
            selection: SelectionId::default(),
            order,
            rule: AuthorizedRule {
                permit: self.permit.clone(),
                filter,
            },
            demands: rec.finish(),
            fields,
            question,
            limit: self.limit,
        })
    }
}

impl<T: Queryable> KeyedSelection<T> {
    /// Identify log edits from this selection under the same source and grant as the read.
    pub fn identity(&self, source: u64, policy_epoch: u64) -> SnapshotIdentity {
        self.selection.bind(source, policy_epoch)
    }

    pub fn plan(&self) -> &linqr::ir::LogicalPlan<T> {
        self.question.plan()
    }
    pub fn max_rows(&self) -> usize {
        self.limit.max_rows
    }

    pub fn nested(mut self) -> Self {
        self.selection = SelectionId::default();
        self.fields.nested = true;
        self
    }

    /// Seal the source grant before using the same selection for snapshots and edits.
    pub fn under(mut self, source: &Permit<'static, T>) -> Result<Self, WireError> {
        self.selection = SelectionId::default();
        self.rule.permit = source.and(&self.rule.permit);
        if let Some(fields) = self.narrow(self.rule.permit.columns())? {
            self.question = fields.snapshot(&self.rule.filter, self.limit, &self.order)?;
            self.fields = fields;
        }
        Ok(self)
    }

    fn narrow(&self, access: &Columns<'_, T>) -> Result<Option<Projection>, WireError> {
        check_wire_demands(&self.demands, access)?;
        self.fields.narrow(access)
    }

    /// Register interest only. A routing hit never authorizes a row.
    #[cfg(feature = "router")]
    pub fn subscribe(
        &self,
        router: &mut linqr::router::Router<T>,
    ) -> Result<linqr::router::SubId, WireError> {
        check_wire_demands(&self.demands, self.rule.permit.columns())?;
        self.rule.subscribe(router)
    }

    pub fn columns(&self) -> &[&'static ColumnDef] {
        &self.fields.columns
    }

    /// Check membership even when the caller supplies a different row from the routing hit.
    pub fn present(&self, row: &T) -> Result<Option<KeyedRow>, WireExecError<linqr::EvalError>> {
        let access = self.rule.permit.columns();
        let narrowed = self.narrow(access)?;
        let fields = narrowed.as_ref().unwrap_or(&self.fields);
        if !self.rule.matches(row).map_err(failure)? {
            return Ok(None);
        }
        let values = fields
            .ids
            .iter()
            .map(|&id| row.field_scalar(id).checked())
            .collect::<Result<Vec<_>, _>>()
            .map_err(WireExecError::Source)?;
        Ok(Some(fields.keyed(&ScalarRow(values), &access.projected())))
    }

    /// Compare only permitted keys and presented values. Accepts a source
    /// edit or the matching sides returned by `Router::route_pair`.
    /// Pass the result directly to `KeyedView::advance` to reconcile key moves.
    pub fn change(
        &self,
        before: Option<&T>,
        after: Option<&T>,
    ) -> Result<Option<linqr::ir::Delta<KeyedRow>>, WireExecError<linqr::EvalError>> {
        use linqr::ir::Delta;
        let visible = |row: Option<&T>| row.map_or(Ok(None), |row| self.present(row));
        Ok(Delta::between(visible(before)?, visible(after)?))
    }
}

type Raw<O, E> = Result<(O, RunReport), GuardedError<E>>;
type Delivered<O, E> = Result<(O, RunReport), WireExecError<E>>;

fn failure<E>(err: GuardedError<E>) -> WireExecError<E> {
    match err {
        GuardedError::Denied(d) => WireError::AccessDenied(d).into(),
        GuardedError::Source(e) => WireExecError::Source(e),
        _ => WireError::QueryComplexity("unknown guarded execution error".into()).into(),
    }
}

fn page_error<E: fmt::Display>(err: GuardedError<SeekError<E>>) -> WireExecError<E> {
    match err {
        GuardedError::Denied(d) => WireError::AccessDenied(d).into(),
        GuardedError::Source(SeekError::Source(e)) => WireExecError::Source(e),
        GuardedError::Source(e) => map_seek_error(e).into(),
        other => WireError::QueryComplexity(other.to_string()).into(),
    }
}

// Only the chosen terminal runs. The payload is its result for a ready
// source, or its concrete future for a deferred source.
#[doc(hidden)]
pub enum Reply<'g, T: Queryable, C, X, A, R, P> {
    Count(C),
    Exists(X),
    Summary(A, Vec<String>),
    Groups(R, Vec<String>),
    Rows(R, Cols, Columns<'g, T>, bool),
    Page(P, Cols, Columns<'g, T>, bool),
}

fn typed_demand(col: &'static ColumnDef) -> WireColumnDemand {
    WireColumnDemand {
        col,
        usages: FILTER_ONLY_USAGES,
        veil_refusal: Some(VeilRefusal::AccessDenied(
            ColumnUsage::Filter,
            "cannot probe a veiled field",
        )),
    }
}

#[doc(hidden)]
pub struct Lifecycle<M>(M);

impl<I: ?Sized, M: linqr::Observe<()>> linqr::Observe<I> for Lifecycle<M> {
    const ACTIVE: bool = M::ACTIVE;
    fn on_start(&mut self, facts: linqr::RunFacts) {
        self.0.on_start(facts);
    }
    fn on_progress(&mut self, p: linqr::Progress) {
        self.0.on_progress(p);
    }
    fn on_finish(&mut self, r: RunReport) {
        self.0.on_finish(r);
    }
    fn on_error(&mut self, e: &dyn fmt::Display, p: linqr::Progress) {
        self.0.on_error(e, p);
    }
    fn on_cancel(&mut self, p: linqr::Progress) {
        self.0.on_cancel(p);
    }
}

// Keep validation failures inside delivery so asynchronous rejection stays lazy.
#[doc(hidden)]
pub struct Bound<'g, T: Queryable, P> {
    answer: &'g PreparedAnswer<T>,
    permit: P,
    demands: Result<Vec<WireColumnDemand>, WireError>,
}

impl<'g, S: linqr::LinqSource<Entity = T>, T: Queryable, D>
    linqr::exec::AskTarget<S, T, linqr::ir::WholeRow, D> for &'g PreparedAnswer<T>
where
    D: Answer<S, Bound<'g, T, Permit<'g, T>>>,
{
    type Output = AnswerOf<S, Bound<'g, T, Permit<'g, T>>, D>;
    fn ask_on(self, source: S, plan: Plan<T>, delivery: D) -> Self::Output {
        let mut permit = self.permit.clone();
        let mut demands = Vec::new();
        plan.visit_columns(false, |id, _| {
            demands.push(typed_demand(&T::schema().columns[id.0 as usize]))
        });
        let demands = if plan.stages().is_empty() {
            Ok(demands)
        } else {
            Rule::try_from(plan)
                .map(|rule| {
                    permit = permit.and(&Permit::new(
                        rule,
                        linqr::guard::Guard::allow_unclassified(),
                        (),
                    ));
                    demands
                })
                .map_err(|_| WireError::UnsupportedOperation {
                    operation: "non-filter prefix",
                    delivery: WireDelivery::Answer,
                })
        };
        delivery.answer(
            source,
            Bound {
                answer: self,
                permit,
                demands,
            },
        )
    }
}

macro_rules! dispatch {
    ($bound:ident, $source:ident, $exec:ident, $mon:ident) => {{
        let source = $source.under($bound.permit).into_owned();
        let this = $bound.answer;
        let narrowed = $bound
            .demands
            .and_then(|demands| {
                check_wire_demands(&demands, source.columns())?;
                this.narrow(source.columns())
            })
            .inspect_err(|e| {
                $mon.on_error(
                    e,
                    linqr::monitor::unmonitored_report(linqr::RunFacts::unknown(), 0).progress,
                )
            })?;
        let observer = Lifecycle($mon);
        Ok(match narrowed.as_ref().unwrap_or(&this.intent) {
            Intent::Count(q) => Reply::Count(q.clone().$exec(source, observer)),
            Intent::Exists(q) => Reply::Exists(q.clone().$exec(source, observer)),
            Intent::Summary(q, names) => {
                Reply::Summary(q.clone().$exec(source, observer), names.clone())
            }
            Intent::Groups(q, names) => {
                Reply::Groups(q.clone().$exec(source, observer), names.clone())
            }
            Intent::Rows(q, fields, _) => {
                let cols = source.columns().clone();
                Reply::Rows(
                    q.clone().$exec(source, observer),
                    fields.columns.clone(),
                    cols,
                    fields.nested,
                )
            }
            Intent::Page(q, fields, ..) => {
                let cols = source.columns().clone();
                Reply::Page(
                    q.clone().$exec(source, observer),
                    fields.columns.clone(),
                    cols,
                    fields.nested,
                )
            }
        })
    }};
}

type Complete<'g, T, E> = Reply<
    'g,
    T,
    Raw<usize, E>,
    Raw<bool, E>,
    Raw<ScalarRow, E>,
    Raw<Vec<ScalarRow>, E>,
    Raw<SeekPage<ScalarRow>, SeekError<E>>,
>;

impl<T: Queryable, E: fmt::Display> Complete<'_, T, E> {
    fn finish(self) -> Delivered<WireResponse, E> {
        Ok(match self {
            Reply::Count(r) => {
                let (n, report) = r.map_err(failure)?;
                (WireResponse::Count(n as u64), report)
            }
            Reply::Exists(r) => {
                let (b, report) = r.map_err(failure)?;
                (WireResponse::Exists(b), report)
            }
            Reply::Summary(r, names) => {
                let (row, report) = r.map_err(failure)?;
                (encode_summary_row(names, &row), report)
            }
            Reply::Groups(r, names) => {
                let (rows, report) = r.map_err(failure)?;
                (encode_group_rows(&names, rows), report)
            }
            Reply::Rows(r, cols, presenter, nested) => {
                let (rows, report) = r.map_err(failure)?;
                (
                    WireResponse::Rows(encode(&cols, &presenter, nested, &rows)),
                    report,
                )
            }
            Reply::Page(r, cols, presenter, nested) => {
                let (page, report) = r.map_err(page_error)?;
                (
                    WireResponse::Page(WireSeekPage {
                        items: encode(&cols, &presenter, nested, &page.items),
                        next_cursor: page.next.map(Cursor::into_string),
                        has_more: page.has_more,
                    }),
                    report,
                )
            }
        })
    }
}

#[doc(hidden)]
pub struct Pending<F>(Result<F, WireError>);

impl<'g, T: Queryable, C, X, A, R, P, E: fmt::Display> Future
    for Pending<Reply<'g, T, C, X, A, R, P>>
where
    C: Future<Output = Raw<usize, E>> + Unpin,
    X: Future<Output = Raw<bool, E>> + Unpin,
    A: Future<Output = Raw<ScalarRow, E>> + Unpin,
    R: Future<Output = Raw<Vec<ScalarRow>, E>> + Unpin,
    P: Future<Output = Raw<SeekPage<ScalarRow>, SeekError<E>>> + Unpin,
{
    type Output = Delivered<WireResponse, E>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let reply = match self.get_mut().0.as_mut().map_err(|e| e.clone())? {
            Reply::Count(f) => Reply::Count(ready!(Pin::new(f).poll(cx))),
            Reply::Exists(f) => Reply::Exists(ready!(Pin::new(f).poll(cx))),
            Reply::Summary(f, n) => Reply::Summary(ready!(Pin::new(f).poll(cx)), std::mem::take(n)),
            Reply::Groups(f, n) => Reply::Groups(ready!(Pin::new(f).poll(cx)), std::mem::take(n)),
            Reply::Rows(f, cols, p, n) => Reply::Rows(
                ready!(Pin::new(f).poll(cx)),
                std::mem::take(cols),
                p.clone(),
                *n,
            ),
            Reply::Page(f, cols, p, n) => Reply::Page(
                ready!(Pin::new(f).poll(cx)),
                std::mem::take(cols),
                p.clone(),
                *n,
            ),
        };
        Poll::Ready(reply.finish())
    }
}

type Deferred<'g, T, B, M, K> =
    <Question<T, K> as ExecAsync<OwnedRestricted<'g, B>, Lifecycle<M>>>::Fut;

impl<'g, T: Queryable, S, B, E: fmt::Display, M: linqr::Observe<()>, P> ExecSync<S, M>
    for Bound<'g, T, P>
where
    S: Under<P, Output = Restricted<'g, B>> + 'g,
    B: NarrowScope<Entity = T> + 'g,
    Question<T, RowCount>:
        ExecSync<OwnedRestricted<'g, B>, Lifecycle<M>, Output = usize, Error = GuardedError<E>>,
    Question<T, Exists>:
        ExecSync<OwnedRestricted<'g, B>, Lifecycle<M>, Output = bool, Error = GuardedError<E>>,
    Question<T, Measures<ScalarRow>>:
        ExecSync<OwnedRestricted<'g, B>, Lifecycle<M>, Output = ScalarRow, Error = GuardedError<E>>,
    Question<T, RowOp>: ExecSync<
            OwnedRestricted<'g, B>,
            Lifecycle<M>,
            Output = Vec<ScalarRow>,
            Error = GuardedError<E>,
        >,
    Question<T, PageOp>: ExecSync<
            OwnedRestricted<'g, B>,
            Lifecycle<M>,
            Output = SeekPage<ScalarRow>,
            Error = GuardedError<SeekError<E>>,
        >,
{
    type Item = ();
    type Output = WireResponse;
    type Error = WireExecError<E>;

    fn exec_sync(self, source: S, mut monitor: M) -> Delivered<WireResponse, E> {
        let result: Result<Complete<'g, T, E>, WireError> =
            dispatch!(self, source, exec_sync, monitor);
        result?.finish()
    }
}

impl<'g, T: Queryable, S, B, E: fmt::Display, M: linqr::Observe<()>, P> ExecAsync<S, M>
    for Bound<'g, T, P>
where
    S: Under<P, Output = Restricted<'g, B>> + 'g,
    B: NarrowScope<Entity = T> + 'g,
    Question<T, RowCount>:
        ExecAsync<OwnedRestricted<'g, B>, Lifecycle<M>, Output = usize, Error = GuardedError<E>>,
    Question<T, Exists>:
        ExecAsync<OwnedRestricted<'g, B>, Lifecycle<M>, Output = bool, Error = GuardedError<E>>,
    Question<T, Measures<ScalarRow>>: ExecAsync<OwnedRestricted<'g, B>, Lifecycle<M>, Output = ScalarRow, Error = GuardedError<E>>,
    Question<T, RowOp>: ExecAsync<
            OwnedRestricted<'g, B>,
            Lifecycle<M>,
            Output = Vec<ScalarRow>,
            Error = GuardedError<E>,
        >,
    Question<T, PageOp>: ExecAsync<
            OwnedRestricted<'g, B>,
            Lifecycle<M>,
            Output = SeekPage<ScalarRow>,
            Error = GuardedError<SeekError<E>>,
        >,
{
    type Item = ();
    type Output = WireResponse;
    type Error = WireExecError<E>;

    type Fut = Pending<
        Reply<
            'g,
            T,
            Deferred<'g, T, B, M, RowCount>,
            Deferred<'g, T, B, M, Exists>,
            Deferred<'g, T, B, M, Measures<ScalarRow>>,
            Deferred<'g, T, B, M, RowOp>,
            Deferred<'g, T, B, M, PageOp>,
        >,
    >;

    fn exec_async(self, source: S, mut monitor: M) -> Self::Fut {
        Pending((|| dispatch!(self, source, exec_async, monitor))())
    }
}

impl<'g, T: Queryable, S, M: linqr::Observe<()>> ExecSync<S, M> for &'g PreparedAnswer<T>
where
    Bound<'g, T, &'g Permit<'g, T>>: ExecSync<S, M, Item = ()>,
{
    type Item = ();
    type Output = <Bound<'g, T, &'g Permit<'g, T>> as ExecSync<S, M>>::Output;
    type Error = <Bound<'g, T, &'g Permit<'g, T>> as ExecSync<S, M>>::Error;

    fn exec_sync(self, source: S, monitor: M) -> Result<(Self::Output, RunReport), Self::Error> {
        Bound {
            answer: self,
            permit: &self.permit,
            demands: Ok(Vec::new()),
        }
        .exec_sync(source, monitor)
    }
}

impl<'g, T: Queryable, S, M: linqr::Observe<()>> ExecAsync<S, M> for &'g PreparedAnswer<T>
where
    Bound<'g, T, &'g Permit<'g, T>>: ExecAsync<S, M, Item = ()>,
{
    type Item = ();
    type Output = <Bound<'g, T, &'g Permit<'g, T>> as ExecAsync<S, M>>::Output;
    type Error = <Bound<'g, T, &'g Permit<'g, T>> as ExecAsync<S, M>>::Error;
    type Fut = <Bound<'g, T, &'g Permit<'g, T>> as ExecAsync<S, M>>::Fut;
    fn exec_async(self, source: S, monitor: M) -> Self::Fut {
        Bound {
            answer: self,
            permit: &self.permit,
            demands: Ok(Vec::new()),
        }
        .exec_async(source, monitor)
    }
}
/// Choose the output paths of a restricted source before asking for its rows.
pub trait SelectFields<'g, S: NarrowScope> {
    fn select_fields(self, paths: &[impl AsRef<str>]) -> Result<Fields<'g, S>, WireError>;
}

pub struct Fields<'g, S: NarrowScope> {
    source: OwnedRestricted<'g, S>,
    fields: Projection,
}

impl<'g, S: linqr::scoped::OneShotSource + 'g> SelectFields<'g, S> for Restricted<'g, S> {
    fn select_fields(self, paths: &[impl AsRef<str>]) -> Result<Fields<'g, S>, WireError> {
        let fields = Projection::resolve::<<S as NarrowScope>::Entity>(
            Some(paths),
            &mut DemandRecorder::new(self.columns()),
        )?;
        Ok(Fields {
            source: self.into_owned(),
            fields,
        })
    }
}

impl<'g, S: linqr::scoped::ReusableScope + 'g> SelectFields<'g, S> for &Restricted<'g, S> {
    fn select_fields(self, paths: &[impl AsRef<str>]) -> Result<Fields<'g, S>, WireError> {
        let fields = Projection::resolve::<S::Entity>(
            Some(paths),
            &mut DemandRecorder::new(self.columns()),
        )?;
        Ok(Fields {
            source: self.clone().into_owned(),
            fields,
        })
    }
}

impl<'g, S: NarrowScope + 'g> Fields<'g, S> {
    /// Present dotted fields as nested objects.
    pub fn nested(mut self) -> Self {
        self.fields.nested = true;
        self
    }

    pub fn all(self) -> AnswerOf<OwnedRestricted<'g, S>, Projection>
    where
        (): Answer<OwnedRestricted<'g, S>, Projection>,
    {
        ().answer(self.source, self.fields)
    }
}

#[doc(hidden)]
pub struct ProjectedRows<'g, T: Queryable, F, K> {
    rows: F,
    fields: Projection,
    presenter: Columns<'g, T>,
    kind: K,
}

impl<T: Queryable, E> ProjectedRows<'_, T, Raw<Vec<ScalarRow>, E>, (AllOrError, SelectionId)> {
    fn finish(self) -> Delivered<KeyedAnswer, E> {
        let (rows, report) = self.rows.map_err(failure)?;
        let (AllOrError { max_rows }, selection) = self.kind;
        if rows.len() > max_rows {
            return Err(WireError::SnapshotCapacityExceeded { max_rows }.into());
        }
        let veil = self.presenter.projected();
        Ok((
            KeyedAnswer {
                selection,
                rows: rows
                    .iter()
                    .map(|row| self.fields.keyed(row, &veil))
                    .collect(),
            },
            report,
        ))
    }
}

impl<T: Queryable, E> ProjectedRows<'_, T, Raw<Vec<ScalarRow>, E>, ()> {
    fn finish(self) -> Delivered<Vec<Value>, E> {
        let (rows, report) = self.rows.map_err(failure)?;
        Ok((
            encode(
                &self.fields.columns,
                &self.presenter,
                self.fields.nested,
                &rows,
            ),
            report,
        ))
    }
}

impl<T: Queryable> KeyedSelection<T> {
    fn read(
        &self,
        access: &Columns<'_, T>,
    ) -> Result<(Question<T, RowOp>, Projection, AllOrError), WireError> {
        let Some(fields) = self.narrow(access)? else {
            return Ok((self.question.clone(), self.fields.clone(), self.limit));
        };
        let q = fields.snapshot(&self.rule.filter, self.limit, &self.order)?;
        Ok((q, fields, self.limit))
    }
}

macro_rules! row_read {
    ($input:ty, [$($source_bound:tt)*], $request:ty, $kind:ty, $item:ty, |$this:ident, $source:ident| $prepare:block) => {
        impl<'g, T: Queryable, F, E> Future for Pending<ProjectedRows<'g, T, F, $kind>>
        where
            F: Future<Output = Raw<Vec<ScalarRow>, E>> + Unpin,
        {
            type Output = Delivered<$item, E>;
            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                let p = self.get_mut().0.as_mut().map_err(|e| e.clone())?;
                let rows = ready!(Pin::new(&mut p.rows).poll(cx));
                Poll::Ready(
                    ProjectedRows {
                        rows,
                        presenter: p.presenter.clone(),
                        fields: p.fields.clone(),
                        kind: p.kind.clone(),
                    }
                    .finish(),
                )
            }
        }

        impl<'g, T: Queryable, B: NarrowScope<Entity = T> + 'g, E: fmt::Display, $($source_bound)*> ExecSync<$input> for $request
        where
            Question<T, RowOp>: ExecSync<OwnedRestricted<'g, B>, Output = Vec<ScalarRow>, Error = GuardedError<E>>,
        {
            type Item = ();
            type Output = $item;
            type Error = WireExecError<E>;
            fn exec_sync(self, source: $input, _: ()) -> Delivered<$item, E> {
                let ($this, $source) = (self, source);
                let (source, (question, fields, kind)): (OwnedRestricted<'g, B>, _) = $prepare;
                let presenter = source.columns().clone();
                ProjectedRows { rows: question.exec_sync(source, ()), presenter, fields, kind }.finish()
            }
        }

        impl<'g, T: Queryable, B: NarrowScope<Entity = T> + 'g, E: fmt::Display, $($source_bound)*> ExecAsync<$input> for $request
        where
            Question<T, RowOp>: ExecAsync<OwnedRestricted<'g, B>, Output = Vec<ScalarRow>, Error = GuardedError<E>>,
        {
            type Item = ();
            type Output = $item;
            type Error = WireExecError<E>;
            type Fut = Pending<ProjectedRows<'g, T, <Question<T, RowOp> as ExecAsync<OwnedRestricted<'g, B>>>::Fut, $kind>>;
            fn exec_async(self, source: $input, _: ()) -> Self::Fut {
                Pending((|| {
                    let ($this, $source) = (self, source);
                    let (source, (question, fields, kind)): (OwnedRestricted<'g, B>, _) = $prepare;
                    let presenter = source.columns().clone();
                    Ok(ProjectedRows { rows: question.exec_async(source, ()), presenter, fields, kind })
                })())
            }
        }
    };
}

row_read!(
    S,
    [S: Under<&'g Permit<'g, T>, Output = Restricted<'g, B>> + 'g],
    &'g KeyedSelection<T>,
    (AllOrError, SelectionId),
    KeyedAnswer,
    |selection, source| {
        let source = source.under(&selection.rule.permit).into_owned();
        let (q, fields, limit) = selection.read(source.columns())?;
        (source, (q, fields, (limit, selection.selection.clone())))
    }
);

row_read!(
    OwnedRestricted<'g, B>,
    [],
    Projection,
    (),
    Vec<Value>,
    |fields, source| {
        (
            source,
            (fields.project(Plan::<T>::new())?.all(), fields, ()),
        )
    }
);

#[test]
fn implicit_projection_keeps_an_unwindowed_input_for_narrowing() {
    let request = WireQuery {
        skip: Some(1),
        take: Some(2),
        ..WireQuery::default()
    };
    let prepared = Permit::<u64>::unrestricted()
        .answers(WireLimits::default())
        .compile(&request)
        .unwrap();
    let Intent::Rows(_, _, Some(input)) = prepared.intent else {
        panic!("missing row input")
    };
    assert!(input.base.stages().is_empty());
}
