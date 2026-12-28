//! Value-free vector search compilation, pre-filter extraction, and exactness contracts
//! shared by dedicated vector database adapters (such as `linqr-qdrant`).
//!
//! `linqr_store::vector` introduces zero external runtime dependencies. Given a lowered
//! [`PhysicalTemplate`], [`compile_vector_plan`] extracts:
//!
//! 1. **Infallible metadata pre-filters (`VectorFilter`):** Leading stage-0 and mandatory-scope
//!    predicates that can be pushed down to the vector engine *before* similarity scoring,
//!    preserving LinqR's strict stage ordering and observable error semantics.
//! 2. **Top-K vector ranking kernels (`VectorSearchOp`):** Leading `ORDER BY l2_distance(..) ASC`,
//!    `ORDER BY cosine_distance(..) ASC`, or `ORDER BY inner_product(..) DESC` stages with optional
//!    `skip`/`take` windows.
//! 3. **Exactness metadata (`SearchMode`, `SearchExactness`):** Distinguishes exact search from
//!    opt-in ANN (`hnsw_ef`) without weakening default LinqR conformance semantics.

use crate::cache::{ArtifactCache, PlanCompiler};
use crate::plan::{
    PhysicalOrdering, PhysicalTemplate, PhysicalWindow, TerminalDemand, visit_infallible_prefix,
};
use linqr::entity::{ColType, Schema};
use linqr::ir::{
    CmpOp, ExprId, ExprNode, FieldId, ParamId, Scalar, SortDir, TypedNode, VectorMetric,
};
use std::convert::Infallible;
use std::sync::Arc;

/// Schema note owner for vector collections.
pub const OWNER: &str = "vector";

/// Read the vector collection mapping, falling back to the relational table
/// and then the pluralized entity name.
pub fn collection_name(schema: &Schema) -> String {
    schema
        .note(OWNER, "collection")
        .or_else(|| schema.note("relational", "table"))
        .map_or_else(|| crate::default_plural_name(schema.entity), str::to_owned)
}

/// Caller-selected execution accuracy mode for vector database adapters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SearchMode {
    /// Exact search (brute-force or exact scoring after pre-filtering), guaranteeing full
    /// conformance with LinqR's reference evaluator.
    #[default]
    Exact,
    /// Approximate nearest-neighbor (ANN) search using the engine's vector index (for example,
    /// HNSW with optional `hnsw_ef` search effort).
    Approximate {
        /// Optional HNSW `ef` search effort override.
        hnsw_ef: Option<u32>,
    },
}

/// Whether an executed query used exact scoring or approximate nearest-neighbor retrieval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchExactness {
    /// Exhaustive exact distance evaluation.
    Exact,
    /// Approximate nearest-neighbor index retrieval.
    Approximate,
}

/// Value-free metadata pre-filter extracted from leading infallible conjuncts.
///
/// Stores only [`FieldId`] and [`ParamId`] references (never runtime [`Scalar`] values) so
/// compiled [`VectorPlan`]s can be cached safely in [`ArtifactCache`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VectorFilter {
    /// No row qualifies.
    AlwaysFalse,
    /// `field == param` (non-null equality on a column).
    Eq(FieldId, ParamId),
    /// `field != param`.
    Ne(FieldId, ParamId),
    /// `field < param` (ordered comparison, false on null).
    Lt(FieldId, ParamId),
    /// `field <= param`.
    Le(FieldId, ParamId),
    /// `field > param`.
    Gt(FieldId, ParamId),
    /// `field >= param`.
    Ge(FieldId, ParamId),
    /// Bare boolean column test (`field` or `!field`).
    BoolEq(FieldId, bool),
    /// Two-valued `field == param` (`IS NOT DISTINCT FROM`), where `param` may be `Null`.
    EqNullable(FieldId, ParamId),
    /// Two-valued `field != param` (`IS DISTINCT FROM`), where `param` may be `Null`.
    NeNullable(FieldId, ParamId),
    /// `field IN param_list`.
    InSet(FieldId, ParamId),
    /// `field IS NULL`.
    IsNull(FieldId),
    /// `field IS NOT NULL`.
    IsNotNull(FieldId),
    /// Conjunction of pre-filters.
    And(Vec<VectorFilter>),
    /// Disjunction of pre-filters.
    Or(Vec<VectorFilter>),
}

/// Resolved window limit for a [`VectorSearchOp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorLimit {
    /// Fixed constant limit (e.g. `TerminalDemand::First(_)` → `1`).
    Const(usize),
    /// Parameter-bound limit (`PhysicalWindow::Take(pid)` or `Offset { take: Some(pid), .. }`).
    Param(ParamId),
    /// No `take` window was specified (return all pre-filtered points ranked by distance).
    Unbounded,
}

/// Value-free specification of a pushable vector similarity ranking operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VectorSearchOp {
    /// Vector column on relation 0 (`ColType::Vector(dim)`).
    pub field: FieldId,
    /// Vector dimension from `schema.col(field).ty`.
    pub dim: u16,
    /// Distance or similarity metric.
    pub metric: VectorMetric,
    /// Parameter slot holding the query `Scalar::Vector`.
    pub query_param: ParamId,
    /// Window limit.
    pub limit: VectorLimit,
    /// Optional `skip` offset parameter slot.
    pub skip: Option<ParamId>,
    /// True when secondary `ORDER BY` keys follow the primary vector distance key.
    pub has_tie_breakers: bool,
}

impl VectorSearchOp {
    /// Resolves `limit` and `skip` against runtime `params`.
    pub fn resolve_window(&self, params: &[Scalar]) -> Option<(usize, Option<usize>)> {
        let skip = match self.skip {
            None => 0usize,
            Some(pid) => match params.get(pid.0 as usize)? {
                Scalar::U64(n) => usize::try_from(*n).ok()?,
                Scalar::I64(n) if *n >= 0 => usize::try_from(*n).ok()?,
                _ => return None,
            },
        };
        let limit = match self.limit {
            VectorLimit::Const(n) => Some(n),
            VectorLimit::Param(pid) => match params.get(pid.0 as usize)? {
                Scalar::U64(n) => Some(usize::try_from(*n).ok()?),
                Scalar::I64(n) if *n >= 0 => Some(usize::try_from(*n).ok()?),
                _ => return None,
            },
            VectorLimit::Unbounded => None,
        };
        Some((skip, limit))
    }
}

/// Per-relation compiled metadata inside a [`VectorPlan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VectorAccess {
    /// Pushable infallible pre-filter extracted from block 0 (if any).
    pub pre_filter: Option<VectorFilter>,
    /// True when `pre_filter` captures the *entire* block-0 filter without remainder.
    pub fully_pushed_filter: bool,
    /// All sealed conjuncts are represented in the pre-filter.
    pub mandatory_scope_pushed: bool,
    /// The required subset of the pre-filter for adapter-specific exactness checks.
    pub mandatory_filters: Vec<VectorFilter>,
}

/// Per-input columns and vector filter coverage.
pub type RelationVectorPlan = crate::RelationPlan<VectorAccess>;

/// Value-free compiled artifact for dedicated vector database adapters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VectorPlan {
    /// Per-relation column demand and pre-filter coverage in relation slot order.
    pub relations: Vec<RelationVectorPlan>,
    /// Pushable top-level vector similarity search when relation 0 is a single-block, ungrouped,
    /// non-joined query ordered primarily by a supported vector distance expression.
    pub search: Option<VectorSearchOp>,
}

/// [`PlanCompiler`] producing cached [`VectorPlan`] artifacts.
pub struct VectorCompiler;

impl PlanCompiler for VectorCompiler {
    type Artifact = VectorPlan;
    type Refusal = Infallible;

    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Self::Refusal> {
        Ok(compile_vector_plan(template))
    }
}

static VECTOR_PLAN_CACHE: ArtifactCache<VectorPlan> = ArtifactCache::new();

/// Statistics for the shared vector plan cache.
pub fn vector_cache_stats() -> crate::cache::ArtifactCacheStats {
    VECTOR_PLAN_CACHE.stats()
}

/// Compiles or fetches a cached [`VectorPlan`] for `template`.
pub fn compile_cached_vector(template: &PhysicalTemplate) -> (Arc<VectorPlan>, bool) {
    VECTOR_PLAN_CACHE
        .get_or_compile::<VectorCompiler>(template)
        .expect("VectorCompiler is infallible")
}

/// Compiles `template` into a value-free [`VectorPlan`].
pub fn compile_vector_plan(template: &PhysicalTemplate) -> VectorPlan {
    let relations = template.map_inputs_with_scope(|schema, nodes, filter, scope| {
        let (pre_filter, fully_pushed_filter) = extract_block0_filter(schema, nodes, filter);
        let mut mandatory_filters = Vec::new();
        let mandatory_scope_pushed = scope.iter().all(|&root| {
            let mut covered = true;
            let complete = visit_infallible_prefix(nodes, root, &mut |id| {
                if matches!(nodes[usize::from(id.0)].op, ExprNode::ConstBool(true)) {
                    return;
                }
                if let Some(required) = lower_infallible_filter(schema, nodes, id, false) {
                    covered &= match &pre_filter {
                        Some(VectorFilter::And(parts)) => parts.contains(&required),
                        Some(other) => other == &required,
                        None => false,
                    };
                    mandatory_filters.push(required);
                } else {
                    covered = false;
                }
            });
            complete && covered
        });
        VectorAccess {
            mandatory_filters,
            mandatory_scope_pushed,
            pre_filter,
            fully_pushed_filter,
        }
    });
    VectorPlan {
        relations,
        search: extract_search_op(template),
    }
}

fn extract_block0_filter(
    schema: &'static Schema,
    nodes: &[TypedNode],
    filter: Option<ExprId>,
) -> (Option<VectorFilter>, bool) {
    let Some(filter_id) = filter else {
        return (None, true);
    };
    let mut pushed = Vec::new();
    let mut all_pushed = true;
    let complete = visit_infallible_prefix(nodes, filter_id, &mut |cid| {
        if let Some(vf) = lower_infallible_filter(schema, nodes, cid, false) {
            pushed.push(vf);
        } else {
            all_pushed = false;
        }
    });
    let pre_filter = match pushed.len() {
        0 => None,
        1 => pushed.into_iter().next(),
        _ => Some(VectorFilter::And(pushed)),
    };
    (pre_filter, complete && all_pushed)
}

fn lower_infallible_filter(
    schema: &'static Schema,
    nodes: &[TypedNode],
    expr: ExprId,
    negated: bool,
) -> Option<VectorFilter> {
    let node = &nodes[expr.0 as usize].op;
    match node {
        ExprNode::ConstBool(value) => (*value == negated).then_some(VectorFilter::AlwaysFalse),
        ExprNode::Not(inner) => lower_infallible_filter(schema, nodes, *inner, !negated),
        ExprNode::And(items) | ExprNode::Or(items) => {
            let children = items
                .iter()
                .map(|&c| lower_infallible_filter(schema, nodes, c, negated))
                .collect::<Option<Vec<_>>>()?;
            Some(if matches!(node, ExprNode::And(_)) != negated {
                VectorFilter::And(children)
            } else {
                VectorFilter::Or(children)
            })
        }
        ExprNode::Field(fid)
            if schema.col(*fid).ty == ColType::Bool && !schema.col(*fid).nullable =>
        {
            Some(VectorFilter::BoolEq(*fid, !negated))
        }
        ExprNode::IsNull(inner) | ExprNode::IsNotNull(inner) => {
            let ExprNode::Field(fid) = nodes[inner.0 as usize].op else {
                return None;
            };
            Some(if matches!(node, ExprNode::IsNull(_)) != negated {
                VectorFilter::IsNull(fid)
            } else {
                VectorFilter::IsNotNull(fid)
            })
        }
        ExprNode::InSet(inner, pid) if !negated => match nodes[inner.0 as usize].op {
            ExprNode::Field(fid) if is_filterable_payload_col(schema.col(fid).ty) => {
                Some(VectorFilter::InSet(fid, *pid))
            }
            _ => None,
        },
        _ => {
            let cmp = crate::plan::filter_comparison(node, nodes, negated)?;
            let (fid, eff_op, pid) = (cmp.field, cmp.op, cmp.param);
            let ty = schema.col(fid).ty;
            if !is_filterable_payload_col(ty) {
                return None;
            }
            // Ordered range comparisons are only pushed for numeric/temporal payload fields.
            if eff_op.is_ordered() && !is_range_payload_col(ty) {
                return None;
            }
            Some(match eff_op {
                CmpOp::Eq if cmp.null_safe => VectorFilter::EqNullable(fid, pid),
                CmpOp::Ne if cmp.null_safe => VectorFilter::NeNullable(fid, pid),
                CmpOp::Eq => VectorFilter::Eq(fid, pid),
                CmpOp::Ne => VectorFilter::Ne(fid, pid),
                CmpOp::Lt => VectorFilter::Lt(fid, pid),
                CmpOp::Le => VectorFilter::Le(fid, pid),
                CmpOp::Gt => VectorFilter::Gt(fid, pid),
                CmpOp::Ge => VectorFilter::Ge(fid, pid),
            })
        }
    }
}

fn is_filterable_payload_col(ty: ColType) -> bool {
    matches!(
        ty,
        ColType::Bool
            | ColType::I64
            | ColType::U64
            | ColType::F64
            | ColType::Text
            | ColType::Sym
            | ColType::Date
            | ColType::Timestamp
            | ColType::Duration
            | ColType::Uuid
    )
}

fn is_range_payload_col(ty: ColType) -> bool {
    matches!(
        ty,
        ColType::I64
            | ColType::U64
            | ColType::F64
            | ColType::Date
            | ColType::Timestamp
            | ColType::Duration
    )
}

fn extract_field_param_vector(
    schema: &'static Schema,
    nodes: &[TypedNode],
    lhs: ExprId,
    rhs: ExprId,
) -> Option<(FieldId, ParamId)> {
    let (fid, pid) = match (&nodes[lhs.0 as usize].op, &nodes[rhs.0 as usize].op) {
        (ExprNode::Field(fid), ExprNode::Param(pid))
        | (ExprNode::Param(pid), ExprNode::Field(fid)) => (*fid, *pid),
        _ => return None,
    };
    if matches!(schema.col(fid).ty, ColType::Vector(_)) {
        Some((fid, pid))
    } else {
        None
    }
}

fn extract_search_op(template: &PhysicalTemplate) -> Option<VectorSearchOp> {
    if template.join.is_some()
        || !template.groups.is_empty()
        || template.blocks.len() != 1
        || !template.blocks[0].semi_joins.is_empty()
        || template.blocks[0].group_window.is_some()
        || !matches!(
            template.demand,
            TerminalDemand::Rows(_) | TerminalDemand::First(_)
        )
    {
        return None;
    }

    let block = &template.blocks[0];
    // Distance predicates are checked too. A native limit could hide an error.
    if block.requires_input || block.checked_filter(&template.nodes) {
        return None;
    }

    let PhysicalOrdering::By(keys) = &block.ordering else {
        return None;
    };
    let primary = keys.first()?;
    // Native ranking checks the primary distance only. Taking a prefix
    // must not hide errors in another key, even a normalized-away key.
    if block.order_checks.iter().any(|&id| id != primary.expr) {
        return None;
    }
    let ExprNode::VectorDistance { metric, lhs, rhs } = template.nodes[primary.expr.0 as usize].op
    else {
        return None;
    };

    // Natural ANN / similarity ranking directions:
    // - L2 / Cosine: smallest distance first (`Asc`)
    // - InnerProduct: largest dot product first (`Desc`)
    let natural_dir = match metric {
        VectorMetric::L2 | VectorMetric::Cosine => primary.dir == SortDir::Asc,
        VectorMetric::InnerProduct => primary.dir == SortDir::Desc,
    };
    if !natural_dir {
        return None;
    }

    let (field, query_param) =
        extract_field_param_vector(template.schema, &template.nodes, lhs, rhs)?;
    let ColType::Vector(dim) = template.schema.col(field).ty else {
        return None;
    };

    let (limit, skip) = match (&template.demand, block.window) {
        (_, PhysicalWindow::Empty) => (VectorLimit::Const(0), None),
        (TerminalDemand::First(_), PhysicalWindow::Unbounded) => (VectorLimit::Const(1), None),
        (TerminalDemand::First(_), PhysicalWindow::Take(pid)) => (VectorLimit::Param(pid), None),
        (TerminalDemand::First(_), PhysicalWindow::Offset { skip, take }) => (
            take.map_or(VectorLimit::Const(1), VectorLimit::Param),
            Some(skip),
        ),
        (_, PhysicalWindow::Take(pid)) => (VectorLimit::Param(pid), None),
        (_, PhysicalWindow::Offset { skip, take }) => (
            take.map_or(VectorLimit::Unbounded, VectorLimit::Param),
            Some(skip),
        ),
        (_, PhysicalWindow::Unbounded) => (VectorLimit::Unbounded, None),
    };

    Some(VectorSearchOp {
        field,
        metric,
        dim,
        query_param,
        limit,
        skip,
        has_tie_breakers: keys.len() > 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::lower_to_physical;
    use linqr::prelude::*;
    use linqr::{Fetch, Vector};

    #[derive(Queryable)]
    #[linqr(note("vector", "collection", "articles"))]
    struct Chunk {
        #[linqr(key)]
        id: u64,
        tenant_id: i64,
        active: bool,
        tag: String,
        embedding: Vector<3>,
    }

    #[test]
    fn recognizes_prefiltered_top_k_vector_search_across_metrics() {
        let q = Vector::new([1.0, 0.0, 0.0]);
        let l2 = Chunk::plan()
            .query(|c| c.tenant_id == 7 && c.active && c.tag == "docs")
            .order_by(|c| c.embedding.l2_distance(&q))
            .take(5);
        let (tpl, params) = lower_to_physical(None, &l2, Fetch::All).unwrap();
        let vp = compile_vector_plan(&tpl);
        assert!(vp.relations[0].access.fully_pushed_filter);
        assert!(vp.relations[0].access.pre_filter.is_some());
        let op = vp.search.as_ref().expect("expected VectorSearchOp");
        assert_eq!(op.metric, VectorMetric::L2);
        assert_eq!(op.dim, 3);
        assert!(!op.has_tie_breakers);
        assert_eq!(op.resolve_window(&params), Some((0, Some(5))));

        let ip = Chunk::plan()
            .query(|c| c.tenant_id == 7)
            .order_by(|c| (c.embedding.inner_product(&q).desc(), c.id))
            .skip(2)
            .take(4);
        let (ip_tpl, ip_params) = lower_to_physical(None, &ip, Fetch::All).unwrap();
        let ip_vp = compile_vector_plan(&ip_tpl);
        let ip_op = ip_vp
            .search
            .as_ref()
            .expect("expected inner_product VectorSearchOp");
        assert_eq!(ip_op.metric, VectorMetric::InnerProduct);
        assert!(ip_op.has_tie_breakers);
        assert_eq!(ip_op.resolve_window(&ip_params), Some((2, Some(4))));
    }

    #[test]
    fn residual_metadata_is_recorded_on_the_relation_even_with_a_ranking() {
        let q = Vector::new([1.0, 0.0, 0.0]);
        let plan = Chunk::plan()
            .query(|c| c.active && c.tag.starts_with("docs"))
            .order_by(|c| c.embedding.l2_distance(q))
            .take(3);
        let (tpl, _) = lower_to_physical(None, &plan, Fetch::All).unwrap();
        let vp = compile_vector_plan(&tpl);
        assert!(vp.search.is_some());
        assert_eq!(
            vp.relations[0].access.pre_filter,
            Some(VectorFilter::BoolEq(FieldId(2), true))
        );
        assert!(!vp.relations[0].access.fully_pushed_filter);
    }

    #[test]
    fn distance_filters_keep_the_metadata_prefix_but_rule_out_native_ranking() {
        let q = Vector::new([1.0, 0.0, 0.0]);
        let plan = Chunk::plan()
            .query(|c| c.active && c.embedding.l2_distance(q) <= 2.0 && c.id == 7)
            .order_by(|c| c.embedding.l2_distance(q))
            .take(3);
        let (tpl, _) = lower_to_physical(None, &plan, Fetch::All).unwrap();
        let vp = compile_vector_plan(&tpl);
        assert_eq!(
            vp.relations[0].access.pre_filter,
            Some(VectorFilter::BoolEq(FieldId(2), true))
        );
        assert!(!vp.relations[0].access.fully_pushed_filter);
        assert!(vp.search.is_none());
    }

    #[test]
    fn fallible_filter_prevents_unsafe_search_pushdown() {
        let q = Vector::new([1.0, 0.0, 0.0]);
        let fallible = Chunk::plan()
            .query(|c| 10 / c.tenant_id > 1)
            .order_by(|c| c.embedding.l2_distance(&q))
            .take(3);
        let (tpl, _) = lower_to_physical(None, &fallible, Fetch::All).unwrap();
        let vp = compile_vector_plan(&tpl);
        assert!(vp.relations[0].access.pre_filter.is_none());
        assert!(!vp.relations[0].access.fully_pushed_filter);
        assert!(vp.search.is_none());
    }

    #[test]
    fn mapped_collection_name() {
        assert_eq!(collection_name(Chunk::schema()), "articles");
    }

    #[test]
    fn checked_secondary_order_prevents_early_top_k() {
        let q = Vector::new([1., 0., 0.]);
        let plan = Chunk::plan()
            .order_by(|c| (c.embedding.l2_distance(q), 10 / c.tenant_id))
            .take(1);
        let (tpl, _) = lower_to_physical(None, &plan, Fetch::All).unwrap();
        assert!(compile_vector_plan(&tpl).search.is_none());
    }

    #[test]
    fn raw_negation_preserves_null_semantics() {
        let schema = Chunk::schema();
        let mut arena = crate::plan::PlanArena::for_schema(schema);
        let id = arena.intern(ExprNode::Field(Chunk::F_ID));
        let active = arena.intern(ExprNode::Field(Chunk::F_ACTIVE));
        let zero = arena.bind_param(Scalar::U64(0));
        let null = arena.bind_param(Scalar::Null);
        let missing = arena.intern(ExprNode::Cmp(CmpOp::Lt, id, null));
        let accepts_null = arena.intern(ExprNode::Not(missing));
        let cmp = arena.intern(ExprNode::Cmp(CmpOp::Gt, id, zero));
        let and = arena.intern(ExprNode::And(vec![cmp, active]));
        let or = arena.intern(ExprNode::Or(vec![cmp, active]));
        let neither = arena.intern(ExprNode::Not(or));
        let not_both = arena.intern(ExprNode::Not(and));
        let never = arena.intern(ExprNode::ConstBool(false));
        let extract = |root| lower_infallible_filter(schema, arena.nodes(), root, false);
        assert!(extract(accepts_null).is_none());
        assert!(matches!(extract(neither), Some(VectorFilter::And(items))
            if matches!(items[0], VectorFilter::Le(..))));
        assert!(matches!(extract(not_both), Some(VectorFilter::Or(_))));
        assert!(extract(never).is_some());
    }
}
