//! The storage layer of LinqR: what turns a pure plan into something an engine can run.
//!
//! `linqr` describes intent and runs it over Rust collections. This crate holds everything that
//! exists because a plan is to be executed somewhere else:
//!
//! * [`lower_to_physical`] fuses a plan's stages into a value-free [`PhysicalTemplate`] of
//!   blocks, with every inherited sort order made explicit;
//! * [`PlanCompiler`] and [`ArtifactCache`] turn a template into an adapter's own artifact;
//! * [`StorageError`] is the one error type of every adapter. It says what *kind* of failure
//!   happened and carries the adapter's own reason inside, as its source;
//! * [`eval_fused_rows`] is the reference meaning of a template, to test lowering and adapters.
//!
//! The intermediate representation is re-exported, so an adapter needs this crate and `linqr`.

pub use linqr::ir::*;
pub use linqr::query::{
    AsyncExecutor, BoxFuture, Collect, CollectFuture, Executor, Fetch, SyncFetchFuture, Terminals,
    TryMapFuture,
};

use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroUsize;

/// An adapter's own account of what went wrong: any error type it defines.
pub type Reason = Box<dyn std::error::Error + Send + Sync + 'static>;

/// The outcome of an adapter operation that did not succeed. It is one type for every adapter.
///
/// The variants are all that the storage layer, and code written against several adapters, need
/// to know: what *kind* of failure this is. Why it happened is the adapter's to say, and travels
/// inside as the error's [`source`](std::error::Error::source). Code that knows its engine asks
/// for it with [`reason`](StorageError::reason):
///
/// ```ignore
/// if let Some(SqliteRefusal::EmbeddedNul { .. }) = error.reason::<SqliteRefusal>() { .. }
/// ```
///
/// A layer between an adapter and the caller may wrap the adapter's reason in its own error,
/// keeping the original as that error's source.
#[derive(Debug)]
pub enum StorageError {
    /// The adapter cannot express this query, and says so instead of approximating it.
    Unsupported(Reason),
    /// The adapter cannot hold, bind or return this value exactly.
    Value(Reason),
    /// The query itself fails, as it would over a Rust collection (overflow, division by zero).
    Eval(EvalError),
    /// The engine reported a failure.
    Engine(Reason),
}

impl StorageError {
    pub fn unsupported(reason: impl Into<Reason>) -> Self {
        StorageError::Unsupported(reason.into())
    }
    pub fn value(reason: impl Into<Reason>) -> Self {
        StorageError::Value(reason.into())
    }
    pub fn engine(reason: impl Into<Reason>) -> Self {
        StorageError::Engine(reason.into())
    }

    /// True when the adapter declined rather than failed.
    pub fn is_refusal(&self) -> bool {
        matches!(self, StorageError::Unsupported(_) | StorageError::Value(_))
    }

    /// The reason, if it is a `T`. Looks through wrapping errors, so a reason an intermediate
    /// layer wrapped is still found.
    pub fn reason<T: std::error::Error + 'static>(&self) -> Option<&T> {
        let mut next = std::error::Error::source(self);
        while let Some(error) = next {
            if let Some(found) = error.downcast_ref::<T>() {
                return Some(found);
            }
            next = error.source();
        }
        None
    }
}
impl From<EvalError> for StorageError {
    fn from(e: EvalError) -> Self { StorageError::Eval(e) }
}
impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageError::Unsupported(reason) => write!(f, "the adapter cannot express this query: {reason}"),
            StorageError::Value(reason) => write!(f, "the adapter cannot hold this value: {reason}"),
            StorageError::Eval(error) => write!(f, "the query failed: {error}"),
            StorageError::Engine(reason) => write!(f, "the engine failed: {reason}"),
        }
    }
}
impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StorageError::Unsupported(reason) | StorageError::Value(reason) | StorageError::Engine(reason) => Some(reason.as_ref()),
            StorageError::Eval(error) => Some(error),
        }
    }
}

/// True if a string value, or a string inside a list, contains a NUL character. Several engines
/// cannot hold one.
pub fn contains_nul(value: &Scalar) -> bool {
    match value {
        Scalar::Str(s) => s.contains('\0'),
        Scalar::List(items) => items.iter().any(contains_nul),
        _ => false,
    }
}

/// The value of an enum whose variant is called `name`, or `None` if it has no such variant.
pub fn enum_value(meta: EnumMeta, name: &str) -> Option<Scalar> {
    meta.rank(name).map(|ord| Scalar::Sym(SymVal { ord: ord as u16, variants: meta.variants }))
}

/// What a query is asked to return, in the terms of a template.
impl From<Fetch> for TerminalDemand {
    fn from(fetch: Fetch) -> Self {
        match fetch {
            Fetch::All => TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
            Fetch::First => TerminalDemand::First(ProjectionShape::AllEntityColumns),
        }
    }
}

// ============================================================================
// Physical template (holds no parameter values) and stage fuser
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalOrdering {
    Unordered,
    By(Vec<SortSpec>), // Guaranteed non-empty when `By`
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalWindow {
    Unbounded,
    Empty, // `take(0)` or `take(a).skip(b)` where `b >= a`
    Take(NonZeroUsize),
    Offset {
        skip: NonZeroUsize,
        take: Option<NonZeroUsize>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct QueryBlock {
    pub filter: Option<ExprId>,
    pub ordering: PhysicalOrdering,
    pub window: PhysicalWindow,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProjectionShape {
    AllEntityColumns,
    Exprs(Vec<ExprId>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TerminalDemand {
    Rows(ProjectionShape),
    First(ProjectionShape),
    Sum { expr: ExprId, total: ValueKind },
    Summary { expr: ExprId, total: ValueKind },
    Count,
    Exists,
}

/// Pure structural compilation input: AST nodes and `ParamKind`s, never runtime `Scalar` values.
/// An artifact compiled from a `PhysicalTemplate` therefore cannot retain stale parameter values.
#[derive(Clone, PartialEq, Eq, Hash)] // comparable, so it can key the artifact cache
pub struct PhysicalTemplate {
    pub schema: &'static Schema,
    pub nodes: Vec<TypedNode>,
    pub param_kinds: Vec<ScalarKind>,
    pub blocks: Vec<QueryBlock>, // Ordered inner-to-outer pipeline blocks (len >= 1)
    pub demand: TerminalDemand,
}

impl PhysicalTemplate {
    pub fn node(&self, id: ExprId) -> &ExprNode {
        &self.nodes[id.0 as usize].op
    }

    /// The type of an expression, as recorded when it was built.
    pub fn ty(&self, id: ExprId) -> ValueType {
        self.nodes[id.0 as usize].ty
    }

    /// The type of each value in a row of the result, in order: the projection's expressions, or
    /// the entity's columns. Empty for a count or an existence check. An adapter decodes what
    /// its engine returns against these.
    pub fn output_types(&self) -> Vec<ValueType> {
        match &self.demand {
            TerminalDemand::Rows(shape) | TerminalDemand::First(shape) => match shape {
                ProjectionShape::AllEntityColumns => self.schema.columns.iter().map(ColumnDef::value_type).collect(),
                ProjectionShape::Exprs(exprs) => exprs.iter().map(|e| self.ty(*e)).collect(),
            },
            TerminalDemand::Sum { total, .. } => vec![ValueType::of(*total, false)],
            TerminalDemand::Summary { total, .. } => vec![ValueType::of(ValueKind::U64, false), ValueType::of(*total, false)],
            TerminalDemand::Count | TerminalDemand::Exists => Vec::new(),
        }
    }
}

#[derive(Default)]
struct BlockBuilder {
    filter: Option<ExprId>,
    sorts: Vec<SortSpec>,
    skip: usize,
    take: Option<usize>,
}

impl BlockBuilder {
    fn has_window(&self) -> bool {
        self.skip > 0 || self.take.is_some()
    }

    fn is_noop(&self) -> bool {
        self.filter.is_none() && self.sorts.is_empty() && !self.has_window()
    }

    fn build(self) -> QueryBlock {
        let ordering = if self.sorts.is_empty() {
            PhysicalOrdering::Unordered
        } else {
            PhysicalOrdering::By(self.sorts)
        };

        let window = match (self.skip, self.take) {
            (_, Some(0)) => PhysicalWindow::Empty,
            (0, None) => PhysicalWindow::Unbounded,
            (0, Some(t)) => PhysicalWindow::Take(NonZeroUsize::new(t).unwrap()),
            (s, None) => PhysicalWindow::Offset {
                skip: NonZeroUsize::new(s).unwrap(),
                take: None,
            },
            (s, Some(t)) => PhysicalWindow::Offset {
                skip: NonZeroUsize::new(s).unwrap(),
                take: NonZeroUsize::new(t),
            },
        };

        QueryBlock {
            filter: self.filter,
            ordering,
            window,
        }
    }
}

/// Drops sort keys that cannot change the order: a repeated expression (rows tied on its first
/// occurrence are tied on every later one), and everything after the entity's unique key (no ties
/// are left to break). Fallible keys are kept, so an evaluation error is never optimized away.
fn normalize_sort_keys(arena: &PlanArena, keys: Vec<SortSpec>, unique_key: Option<FieldId>) -> Vec<SortSpec> {
    let mut out: Vec<SortSpec> = Vec::with_capacity(keys.len());
    let mut total = false;
    for k in keys {
        let fallible = arena.is_fallible(k.expr);
        if (total || out.iter().any(|o| o.expr == k.expr)) && !fallible {
            continue;
        }
        if matches!(arena.node(k.expr), ExprNode::Field(f) if Some(*f) == unique_key) {
            total = true;
        }
        out.push(k);
    }
    out
}

/// Lowers `(optional mandatory row scope + ordered user Plan + Demand)` into `(PhysicalTemplate, Vec<Scalar>)`.
pub fn lower_to_physical<T: Queryable>(
    mandatory_scope: Option<&Plan<T>>,
    user_plan: &LogicalPlan<T>,
    demand: TerminalDemand,
) -> (PhysicalTemplate, Vec<Scalar>) {
    let mut arena = PlanArena::for_schema(T::schema());
    let mut ordered_stages: Vec<LogicalStage> = Vec::new();
    let unique_key = T::KEY;

    // 1. The mandatory row-authorization scope always runs before stage 0, so `take`/`skip` cannot leak tenant counts.
    if let Some(scope_plan) = mandatory_scope {
        for st in scope_plan.stages() {
            if let LogicalStage::Filter(fid) = st {
                let imported = arena.import_expr(scope_plan.arena(), *fid);
                ordered_stages.push(LogicalStage::Filter(imported));
            }
        }
    }

    // 2. Append user stages in exact call order
    for st in user_plan.stages() {
        match st {
            LogicalStage::Filter(e) => {
                ordered_stages.push(LogicalStage::Filter(arena.import_expr(user_plan.arena(), *e)));
            }
            LogicalStage::Sort(keys) => {
                let mapped = keys
                    .iter()
                    .map(|k| SortSpec {
                        expr: arena.import_expr(user_plan.arena(), k.expr),
                        dir: k.dir,
                    })
                    .collect();
                ordered_stages.push(LogicalStage::Sort(mapped));
            }
            LogicalStage::Skip(n) => ordered_stages.push(LogicalStage::Skip(*n)),
            LogicalStage::Take(n) => ordered_stages.push(LogicalStage::Take(*n)),
        }
    }

    let mapped_demand = match demand {
        TerminalDemand::Sum { expr, total } => TerminalDemand::Sum { expr: arena.import_expr(user_plan.arena(), expr), total },
        TerminalDemand::Summary { expr, total } => TerminalDemand::Summary { expr: arena.import_expr(user_plan.arena(), expr), total },
        TerminalDemand::Rows(ProjectionShape::AllEntityColumns) => {
            if user_plan.projections().is_empty() {
                TerminalDemand::Rows(ProjectionShape::AllEntityColumns)
            } else {
                let p = user_plan.projections().iter().map(|&e| arena.import_expr(user_plan.arena(), e)).collect();
                TerminalDemand::Rows(ProjectionShape::Exprs(p))
            }
        }
        TerminalDemand::First(ProjectionShape::AllEntityColumns) => {
            if user_plan.projections().is_empty() {
                TerminalDemand::First(ProjectionShape::AllEntityColumns)
            } else {
                let p = user_plan.projections().iter().map(|&e| arena.import_expr(user_plan.arena(), e)).collect();
                TerminalDemand::First(ProjectionShape::Exprs(p))
            }
        }
        other => other,
    };

    // If `First`, append a monotonic `Take(1)` stage at the very end of the pipeline
    if matches!(mapped_demand, TerminalDemand::First(_)) {
        ordered_stages.push(LogicalStage::Take(1));
    }

    // 3. Stage fusion into `Vec<QueryBlock>`
    let mut blocks: Vec<QueryBlock> = Vec::new();
    let mut cur = BlockBuilder::default();

    for stage in ordered_stages {
        match stage {
            LogicalStage::Filter(f) => {
                // Barrier 1: a filter cannot be pushed ahead of an active `Skip` or `Take`.
                // Barrier 2: if `cur.sorts` has a fallible sort key, sorting before filtering could error
                //            on rows the filter would have eliminated, so it does not commute past a fallible sort.
                let sort_is_fallible = cur.sorts.iter().any(|s| arena.is_fallible(s.expr));
                if cur.has_window() || sort_is_fallible {
                    blocks.push(cur.build());
                    cur = BlockBuilder::default();
                }
                cur.filter = Some(match cur.filter {
                    Some(prev) => arena.mk_and(prev, f),
                    None => f,
                });
            }
            LogicalStage::Sort(new_keys) => {
                if new_keys.is_empty() {
                    continue;
                }
                // Barrier: sorting after `Take` or `Skip` sorts the truncated window, not the whole table.
                if cur.has_window() {
                    blocks.push(cur.build());
                    cur = BlockBuilder::default();
                }
                // Order law (stable stream precedence): `.order_by(A).order_by(B)` is a stable sort by B of
                // a sequence already ordered by A, so B is the primary key and A breaks its ties.
                // Inside one block that is `ORDER BY B.., A..`.
                let mut merged = new_keys;
                merged.extend(cur.sorts.drain(..));
                cur.sorts = normalize_sort_keys(&arena, merged, unique_key);
            }
            LogicalStage::Skip(n) => {
                if n == 0 {
                    continue;
                }
                match cur.take {
                    None => {
                        cur.skip = cur.skip.saturating_add(n);
                    }
                    Some(rem) => {
                        // `Take(rem)` followed by `Skip(n)`:
                        // From `[skip .. skip + rem)`, skipping `n` leaves `[skip + n .. skip + rem)`
                        // of length `rem.saturating_sub(n)`.
                        let new_rem = rem.saturating_sub(n);
                        if new_rem == 0 {
                            cur.take = Some(0);
                        } else {
                            cur.skip = cur.skip.saturating_add(n);
                            cur.take = Some(new_rem);
                        }
                    }
                }
            }
            LogicalStage::Take(n) => {
                cur.take = Some(cur.take.map_or(n, |rem| rem.min(n)));
            }
        }
    }

    if !cur.is_noop() || blocks.is_empty() {
        blocks.push(cur.build());
    }

    // Make inherited order explicit. Under the stable-precedence
    // law every block's row order is "own keys, then the order the rows arrived in". SQL guarantees
    // neither a stable sort nor the row order of a derived table, so each block that windows (or is
    // last) carries its full effective ordering: own keys first, then the keys inherited from the
    // inner blocks. `Sort(A) -> Take(k) -> Sort(B)` becomes inner `ORDER BY A LIMIT k`, outer
    // `ORDER BY B, A`.
    let order_sensitive = !matches!(mapped_demand, TerminalDemand::Count | TerminalDemand::Exists);
    let mut inherited: Vec<SortSpec> = Vec::new();
    let last = blocks.len() - 1;
    for (i, b) in blocks.iter_mut().enumerate() {
        let own_can_error = match &b.ordering {
            PhysicalOrdering::By(keys) => keys.iter().any(|k| arena.can_error(k.expr)),
            PhysicalOrdering::Unordered => false,
        };
        let mut effective: Vec<SortSpec> = match &b.ordering {
            PhysicalOrdering::By(keys) => keys.clone(),
            PhysicalOrdering::Unordered => Vec::new(),
        };
        effective.extend(inherited.iter().copied());
        let effective = normalize_sort_keys(&arena, effective, unique_key);
        let needs_order = b.window != PhysicalWindow::Unbounded
            || own_can_error
            || (i == last && order_sensitive);
        if !effective.is_empty() && needs_order {
            b.ordering = PhysicalOrdering::By(effective.clone());
        } else {
            b.ordering = PhysicalOrdering::Unordered;
        }
        inherited = effective;
    }

    let param_kinds = arena.params.iter().map(|s| s.kind()).collect();
    let params = arena.params;
    let template = PhysicalTemplate {
        schema: T::schema(),
        nodes: arena.nodes,
        param_kinds,
        blocks,
        demand: mapped_demand,
    };
    (template, params)
}

/// Counts up to `bound` rows after the scope and every user stage.
pub fn lower_bounded_count<T: Queryable>(
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    bound: usize,
) -> (PhysicalTemplate, Vec<Scalar>) {
    let (mut template, params) = lower_to_physical(scope, plan, TerminalDemand::Count);
    let last = template.blocks.last_mut().expect("lowering produces at least one block");
    last.window = match (last.window, NonZeroUsize::new(bound)) {
        (_, None) | (PhysicalWindow::Empty, _) => PhysicalWindow::Empty,
        (PhysicalWindow::Unbounded, Some(bound)) => PhysicalWindow::Take(bound),
        (PhysicalWindow::Take(take), Some(bound)) => PhysicalWindow::Take(take.min(bound)),
        (PhysicalWindow::Offset { skip, take }, Some(bound)) => PhysicalWindow::Offset {
            skip,
            take: Some(take.map_or(bound, |take| take.min(bound))),
        },
    };
    (template, params)
}

/// Oracle B: evaluates the fused `PhysicalTemplate` + `&[Scalar]` block by block.
pub fn eval_fused_rows<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<Vec<T>, EvalError> {
    let mut rows: Vec<T> = dataset.iter().map(T::duplicate).collect();

    for block in &template.blocks {
        if let Some(fid) = block.filter {
            let mut next = Vec::new();
            for r in rows {
                if eval_expr(&template.nodes, params, fid, &r)? == Scalar::Bool(true) {
                    next.push(r);
                }
            }
            rows = next;
        }

        if let PhysicalOrdering::By(keys) = &block.ordering {
            sort_rows_by_keys(&mut rows, &template.nodes, params, keys)?;
        }

        rows = match block.window {
            PhysicalWindow::Unbounded => rows,
            PhysicalWindow::Empty => Vec::new(),
            PhysicalWindow::Take(n) => rows.into_iter().take(n.get()).collect(),
            PhysicalWindow::Offset { skip, take: None } => rows.into_iter().skip(skip.get()).collect(),
            PhysicalWindow::Offset { skip, take: Some(t) } => {
                rows.into_iter().skip(skip.get()).take(t.get()).collect()
            }
        };
    }

    Ok(rows)
}

/// Evaluates a summary over the population left by the fused blocks, in its resulting order.
pub fn eval_fused_summary<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<(u64, Scalar), StorageError> {
    use linqr::group::SumTotal;

    let TerminalDemand::Summary { expr, total } = template.demand else {
        return Err(StorageError::unsupported("expected a summary demand"));
    };
    let input = template.ty(expr).kind;
    if input != total && input != ValueKind::Null {
        return Err(StorageError::unsupported("summary output type does not match its expression"));
    }
    fn checked<V: SumTotal>(values: impl Iterator<Item = Result<Scalar, EvalError>>) -> Result<Scalar, EvalError> {
        let mut sum = V::ZERO;
        for value in values {
            sum = sum.add(&value?).ok_or(EvalError::ArithmeticOverflow)?;
        }
        Ok(sum.to_scalar())
    }
    let rows = eval_fused_rows(template, params, dataset)?;
    let values = rows.iter().map(|row| eval_expr(&template.nodes, params, expr, row));
    let sum = match total {
        ValueKind::I64 => checked::<i64>(values),
        ValueKind::U64 => checked::<u64>(values),
        ValueKind::F64 => checked::<f64>(values),
        _ => return Err(StorageError::unsupported("summary of a non-numeric expression")),
    }?;
    Ok((rows.len() as u64, sum))
}

// ============================================================================
// Driver contract: template -> artifact, and the artifact cache
// ============================================================================

/// Compiles a value-free template into an artifact in the adapter's own form.
pub trait PlanCompiler {
    type Artifact: Send + Sync + 'static;
    /// Why this adapter declines a template.
    type Refusal: std::error::Error + Send + Sync + 'static;
    /// Pure structural compilation: the template holds no parameter value.
    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal>;
}

/// Compiled artifacts keyed on the template itself. The template is `Eq + Hash` and holds the
/// schema, expression nodes, parameter kinds, blocks and demand, and no parameter value, so a hit
/// is correct by construction and a cached artifact cannot retain a binding.
pub struct ArtifactCache<A>(std::sync::OnceLock<std::sync::Mutex<HashMap<PhysicalTemplate, std::sync::Arc<A>>>>);

impl<A> ArtifactCache<A> {
    pub const fn new() -> Self {
        Self(std::sync::OnceLock::new())
    }

    /// Returns the artifact and whether it was a cache hit.
    pub fn get_or_compile<C: PlanCompiler<Artifact = A>>(
        &self,
        tpl: &PhysicalTemplate,
    ) -> Result<(std::sync::Arc<A>, bool), C::Refusal> {
        let cache = self.0.get_or_init(Default::default);
        if let Some(hit) = cache.lock().unwrap().get(tpl) {
            return Ok((hit.clone(), true));
        }
        let compiled = std::sync::Arc::new(C::compile(tpl)?);
        cache.lock().unwrap().insert(tpl.clone(), compiled.clone());
        Ok((compiled, false))
    }
}

impl<A> Default for ArtifactCache<A> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use linqr::prelude::*;
    use linqr_fixture::Product;

    #[test]
    fn lower_to_physical_prunes_dead_unwindowed_sort_for_count_and_exists() {
        let sorted = Product::plan()
            .query(|p| p.available)
            .order_by(|p| (p.price, p.name));

        for demand in [TerminalDemand::Count, TerminalDemand::Exists] {
            let (tpl, _) = lower_to_physical::<Product>(None, &sorted, demand);
            assert_eq!(tpl.blocks.len(), 1);
            assert_eq!(tpl.blocks[0].ordering, PhysicalOrdering::Unordered);
        }

        // Rows demand preserves the sort:
        let (rows_tpl, _) = lower_to_physical::<Product>(
            None,
            &sorted,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns),
        );
        assert!(matches!(rows_tpl.blocks[0].ordering, PhysicalOrdering::By(_)));

        // Windowed sort before count is preserved because `Take(2)` depends on the sort order
        // when followed by another filter:
        let windowed = Product::plan()
            .order_by(|p| p.price)
            .take(2)
            .query(|p| p.available);
        let (win_tpl, _) =
            lower_to_physical::<Product>(None, &windowed, TerminalDemand::Count);
        assert_eq!(win_tpl.blocks.len(), 2);
        assert!(matches!(win_tpl.blocks[0].ordering, PhysicalOrdering::By(_)));
        assert_eq!(win_tpl.blocks[1].ordering, PhysicalOrdering::Unordered);

        // Potentially erroring sort (`10 / price`) is never optimized away:
        let fallible_sort = Product::plan()
            .order_by(q!(|p| 10 / p.price))
            .query(q!(|p| p.price != 0));
        let (err_tpl, _) =
            lower_to_physical::<Product>(None, &fallible_sort, TerminalDemand::Count);
        assert!(
            err_tpl
                .blocks
                .iter()
                .any(|b| matches!(b.ordering, PhysicalOrdering::By(_)))
        );
    }
}
