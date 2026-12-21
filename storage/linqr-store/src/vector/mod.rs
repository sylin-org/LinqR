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
//!    distance thresholds and `skip`/`take` windows.
//! 3. **Exactness metadata (`SearchMode`, `SearchExactness`):** Distinguishes exact search from
//!    opt-in ANN (`hnsw_ef`) without weakening default LinqR conformance semantics.

use crate::cache::{ArtifactCache, PlanCompiler};
use crate::plan::{
    PhysicalOrdering, PhysicalSubquery, PhysicalTemplate, PhysicalWindow, QueryBlock,
    TerminalDemand,
};
use linqr::entity::{ColType, Schema};
use linqr::ir::{
    expression_is_fallible, CmpOp, ExprId, ExprNode, FieldId, ParamId, Scalar, SortDir, TypedNode,
    ValueKind, VectorMetric,
};
use std::convert::Infallible;
use std::sync::Arc;

/// Default vector collection name for `schema` (snake_case plural of the entity name).
pub fn collection_name(schema: &Schema) -> String {
    crate::default_plural_name(schema.entity)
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
    Approximate { hnsw_ef: Option<u32> },
}

/// Whether an executed query used exact scoring or approximate nearest-neighbor retrieval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchExactness {
    Exact,
    Approximate,
}

/// Value-free metadata pre-filter extracted from leading infallible conjuncts.
///
/// Stores only [`FieldId`] and [`ParamId`] references (never runtime [`Scalar`] values) so
/// compiled [`VectorPlan`]s can be cached safely in [`ArtifactCache`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VectorFilter {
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
    /// Optional distance threshold pushed down from an infallible stage-0 filter
    /// (e.g. `l2_distance(q) <= r` or `inner_product(q) >= s`).
    pub threshold: Option<(CmpOp, ParamId)>,
    /// Window limit.
    pub limit: VectorLimit,
    /// Optional `skip` offset parameter slot.
    pub skip: Option<ParamId>,
    /// True when secondary `ORDER BY` keys follow the primary vector distance key.
    pub has_tie_breakers: bool,
    /// True when additional unpushed predicates remain in block 0 (requiring post-filtering or
    /// fused evaluation).
    pub has_residual_filter: bool,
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
pub struct RelationVectorPlan {
    pub schema: &'static Schema,
    /// Pushable infallible pre-filter extracted from block 0 (if any).
    pub pre_filter: Option<VectorFilter>,
    /// True when `pre_filter` captures the *entire* block-0 filter without remainder.
    pub fully_pushed_filter: bool,
    /// Authoritative enum variant tables per column from the lowered template nodes.
    pub enum_variants: Vec<Option<&'static [&'static str]>>,
}

/// Value-free compiled artifact for dedicated vector database adapters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VectorPlan {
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

/// Compiles or fetches a cached [`VectorPlan`] for `template`.
pub fn compile_cached_vector(template: &PhysicalTemplate) -> (Arc<VectorPlan>, bool) {
    VECTOR_PLAN_CACHE
        .get_or_compile::<VectorCompiler>(template)
        .expect("VectorCompiler is infallible")
}

/// Compiles `template` into a value-free [`VectorPlan`].
pub fn compile_vector_plan(template: &PhysicalTemplate) -> VectorPlan {
    let mut slots: Vec<Option<RelationVectorPlan>> = Vec::new();
    let mut set_slot = |slot: crate::plan::RelationSlot, plan: RelationVectorPlan| {
        let idx = slot.0 as usize;
        if slots.len() <= idx {
            slots.resize(idx + 1, None);
        }
        slots[idx] = Some(plan);
    };

    fn register_subquery(
        slot: crate::plan::RelationSlot,
        sub: &PhysicalSubquery,
        slots: &mut Vec<Option<RelationVectorPlan>>,
    ) {
        let idx = slot.0 as usize;
        if slots.len() <= idx {
            slots.resize(idx + 1, None);
        }
        slots[idx] = Some(compile_subquery_relation(sub));
        for seg in &sub.groups {
            for block in &seg.blocks {
                for sj in &block.semi_joins {
                    register_subquery(sj.relation_slot, &sj.right, slots);
                }
            }
        }
        for block in &sub.blocks {
            for sj in &block.semi_joins {
                register_subquery(sj.relation_slot, &sj.right, slots);
            }
        }
    }

    if let Some(join) = &template.join {
        register_subquery(crate::plan::RelationSlot(0), &join.base, &mut slots);
        for step in &join.steps {
            register_subquery(step.relation_slot, &step.right, &mut slots);
        }
        for seg in &template.groups {
            for block in &seg.blocks {
                for sj in &block.semi_joins {
                    register_subquery(sj.relation_slot, &sj.right, &mut slots);
                }
            }
        }
        for block in &template.blocks {
            for sj in &block.semi_joins {
                register_subquery(sj.relation_slot, &sj.right, &mut slots);
            }
        }
        let relations = slots
            .into_iter()
            .map(|opt| opt.expect("contiguous relation slots"))
            .collect();
        return VectorPlan {
            relations,
            search: None,
        };
    }

    let (pre_filter, fully_pushed_filter, dist_thresholds) =
        extract_block0_filter(template.schema, &template.nodes, &template.blocks, &template.groups);

    let enum_variants = collect_enum_variants(template.schema, &template.nodes);
    let search = extract_search_op(template, &dist_thresholds, !fully_pushed_filter);

    set_slot(
        crate::plan::RelationSlot(0),
        RelationVectorPlan {
            schema: template.schema,
            pre_filter,
            fully_pushed_filter,
            enum_variants,
        },
    );
    for seg in &template.groups {
        for block in &seg.blocks {
            for sj in &block.semi_joins {
                register_subquery(sj.relation_slot, &sj.right, &mut slots);
            }
        }
    }
    for block in &template.blocks {
        for sj in &block.semi_joins {
            register_subquery(sj.relation_slot, &sj.right, &mut slots);
        }
    }
    let relations = slots
        .into_iter()
        .map(|opt| opt.expect("contiguous relation slots"))
        .collect();

    VectorPlan { relations, search }
}

fn compile_subquery_relation(sub: &PhysicalSubquery) -> RelationVectorPlan {
    let (pre_filter, fully_pushed_filter, _) =
        extract_block0_filter(sub.schema, &sub.nodes, &sub.blocks, &sub.groups);
    RelationVectorPlan {
        schema: sub.schema,
        pre_filter,
        fully_pushed_filter,
        enum_variants: collect_enum_variants(sub.schema, &sub.nodes),
    }
}

fn collect_enum_variants(
    schema: &'static Schema,
    nodes: &[TypedNode],
) -> Vec<Option<&'static [&'static str]>> {
    let mut variants: Vec<Option<&'static [&'static str]>> =
        schema.columns.iter().map(|c| c.variants).collect();
    for node in nodes {
        if let (ExprNode::Field(fid), ValueKind::Enum(meta)) = (&node.op, node.ty.kind) {
            if let Some(slot) = variants.get_mut(usize::from(fid.0)) {
                *slot = Some(meta.variants);
            }
        }
    }
    variants
}

struct DistanceThreshold {
    field: FieldId,
    metric: VectorMetric,
    query_param: ParamId,
    op: CmpOp,
    threshold_param: ParamId,
}

fn extract_block0_filter(
    schema: &'static Schema,
    nodes: &[TypedNode],
    blocks: &[QueryBlock],
    groups: &[crate::plan::GroupSegment],
) -> (Option<VectorFilter>, bool, Vec<DistanceThreshold>) {
    let first_block = if let Some(seg) = groups.first() {
        seg.blocks.first()
    } else {
        blocks.first()
    };
    let Some(block) = first_block else {
        return (None, true, Vec::new());
    };
    let Some(filter_id) = block.filter else {
        return (None, true, Vec::new());
    };

    // Split top-level `And` conjuncts in evaluation order and stop at the first fallible conjunct
    // so a pushed pre-filter never hides an observable error from an earlier or sibling check.
    let mut conjuncts = Vec::new();
    collect_and_conjuncts(nodes, filter_id, &mut conjuncts);

    let mut pushed = Vec::new();
    let mut thresholds = Vec::new();
    let mut all_pushed = true;

    for cid in conjuncts {
        if expression_is_fallible(nodes, cid) {
            // Check if this fallible conjunct is a simple `l2_distance`/`inner_product` threshold
            // (never `Cosine`, because `Cosine` can fail on zero-norm vectors!).
            if let Some(th) = try_extract_safe_distance_threshold(schema, nodes, cid) {
                thresholds.push(th);
            }
            all_pushed = false;
            break;
        }
        if let Some(vf) = lower_infallible_filter(schema, nodes, cid) {
            pushed.push(vf);
        } else {
            all_pushed = false;
        }
    }

    let pre_filter = match pushed.len() {
        0 => None,
        1 => pushed.into_iter().next(),
        _ => Some(VectorFilter::And(pushed)),
    };
    (pre_filter, all_pushed, thresholds)
}

fn collect_and_conjuncts(nodes: &[TypedNode], expr: ExprId, out: &mut Vec<ExprId>) {
    match &nodes[expr.0 as usize].op {
        ExprNode::And(items) => {
            for &child in items {
                collect_and_conjuncts(nodes, child, out);
            }
        }
        _ => out.push(expr),
    }
}

fn try_extract_safe_distance_threshold(
    schema: &'static Schema,
    nodes: &[TypedNode],
    expr: ExprId,
) -> Option<DistanceThreshold> {
    let ExprNode::Cmp(op, lhs, rhs) = nodes[expr.0 as usize].op else {
        return None;
    };
    let (dist_id, eff_op, param_id) = match (&nodes[lhs.0 as usize].op, &nodes[rhs.0 as usize].op) {
        (ExprNode::VectorDistance { .. }, ExprNode::Param(pid)) => (lhs, op, *pid),
        (ExprNode::Param(pid), ExprNode::VectorDistance { .. }) => (rhs, flip_cmp(op), *pid),
        _ => return None,
    };
    let ExprNode::VectorDistance {
        metric,
        lhs: vl,
        rhs: vr,
    } = nodes[dist_id.0 as usize].op
    else {
        return None;
    };
    // Cosine distance can error on zero-norm vectors, so only L2 / InnerProduct thresholds are
    // infallible once parameters are validated.
    if metric == VectorMetric::Cosine {
        return None;
    }
    let (field, query_param) = extract_field_param_vector(schema, nodes, vl, vr)?;
    let valid_dir = match metric {
        VectorMetric::L2 => matches!(eff_op, CmpOp::Lt | CmpOp::Le),
        VectorMetric::InnerProduct => matches!(eff_op, CmpOp::Gt | CmpOp::Ge),
        VectorMetric::Cosine => false,
    };
    if !valid_dir {
        return None;
    }
    Some(DistanceThreshold {
        field,
        metric,
        query_param,
        op: eff_op,
        threshold_param: param_id,
    })
}

fn lower_infallible_filter(
    schema: &'static Schema,
    nodes: &[TypedNode],
    expr: ExprId,
) -> Option<VectorFilter> {
    if expression_is_fallible(nodes, expr) {
        return None;
    }
    match &nodes[expr.0 as usize].op {
        ExprNode::And(items) => {
            let mut out = Vec::with_capacity(items.len());
            for &c in items {
                out.push(lower_infallible_filter(schema, nodes, c)?);
            }
            Some(VectorFilter::And(out))
        }
        ExprNode::Or(items) => {
            let mut out = Vec::with_capacity(items.len());
            for &c in items {
                out.push(lower_infallible_filter(schema, nodes, c)?);
            }
            Some(VectorFilter::Or(out))
        }
        ExprNode::Field(fid) if schema.col(*fid).ty == ColType::Bool && !schema.col(*fid).nullable => {
            Some(VectorFilter::BoolEq(*fid, true))
        }
        ExprNode::Not(inner) => match nodes[inner.0 as usize].op {
            ExprNode::Field(fid)
                if schema.col(fid).ty == ColType::Bool && !schema.col(fid).nullable =>
            {
                Some(VectorFilter::BoolEq(fid, false))
            }
            _ => None,
        },
        ExprNode::IsNull(inner) => match nodes[inner.0 as usize].op {
            ExprNode::Field(fid) => Some(VectorFilter::IsNull(fid)),
            _ => None,
        },
        ExprNode::IsNotNull(inner) => match nodes[inner.0 as usize].op {
            ExprNode::Field(fid) => Some(VectorFilter::IsNotNull(fid)),
            _ => None,
        },
        ExprNode::EqNullable(l, r) => match (&nodes[l.0 as usize].op, &nodes[r.0 as usize].op) {
            (ExprNode::Field(fid), ExprNode::Param(pid))
            | (ExprNode::Param(pid), ExprNode::Field(fid))
                if is_filterable_payload_col(schema.col(*fid).ty) =>
            {
                Some(VectorFilter::EqNullable(*fid, *pid))
            }
            _ => None,
        },
        ExprNode::NeNullable(l, r) => match (&nodes[l.0 as usize].op, &nodes[r.0 as usize].op) {
            (ExprNode::Field(fid), ExprNode::Param(pid))
            | (ExprNode::Param(pid), ExprNode::Field(fid))
                if is_filterable_payload_col(schema.col(*fid).ty) =>
            {
                Some(VectorFilter::NeNullable(*fid, *pid))
            }
            _ => None,
        },
        ExprNode::InSet(inner, pid) => match nodes[inner.0 as usize].op {
            ExprNode::Field(fid) if is_filterable_payload_col(schema.col(fid).ty) => {
                Some(VectorFilter::InSet(fid, *pid))
            }
            _ => None,
        },
        ExprNode::Cmp(op, l, r) => {
            let (fid, eff_op, pid) = match (&nodes[l.0 as usize].op, &nodes[r.0 as usize].op) {
                (ExprNode::Field(fid), ExprNode::Param(pid)) => (*fid, *op, *pid),
                (ExprNode::Param(pid), ExprNode::Field(fid)) => (*fid, flip_cmp(*op), *pid),
                _ => return None,
            };
            let ty = schema.col(fid).ty;
            if !is_filterable_payload_col(ty) {
                return None;
            }
            // Ordered range comparisons are only pushed for numeric/temporal payload fields.
            if !matches!(eff_op, CmpOp::Eq | CmpOp::Ne) && !is_range_payload_col(ty) {
                return None;
            }
            Some(match eff_op {
                CmpOp::Eq => VectorFilter::Eq(fid, pid),
                CmpOp::Ne => VectorFilter::Ne(fid, pid),
                CmpOp::Lt => VectorFilter::Lt(fid, pid),
                CmpOp::Le => VectorFilter::Le(fid, pid),
                CmpOp::Gt => VectorFilter::Gt(fid, pid),
                CmpOp::Ge => VectorFilter::Ge(fid, pid),
            })
        }
        _ => None,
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
            | ColType::Uuid
    )
}

fn is_range_payload_col(ty: ColType) -> bool {
    matches!(
        ty,
        ColType::I64 | ColType::U64 | ColType::F64 | ColType::Date | ColType::Timestamp
    )
}

fn flip_cmp(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq => CmpOp::Eq,
        CmpOp::Ne => CmpOp::Ne,
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
    }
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

fn extract_search_op(
    template: &PhysicalTemplate,
    thresholds: &[DistanceThreshold],
    has_residual_filter: bool,
) -> Option<VectorSearchOp> {
    if template.join.is_some()
        || !template.groups.is_empty()
        || template.blocks.len() != 1
        || !template.blocks[0].semi_joins.is_empty()
        || !matches!(
            template.demand,
            TerminalDemand::Rows(_) | TerminalDemand::First(_)
        )
    {
        return None;
    }

    let block = &template.blocks[0];
    if block.requires_input || block.checked_filter(&template.nodes) {
        return None;
    }

    let PhysicalOrdering::By(keys) = &block.ordering else {
        return None;
    };
    let primary = keys.first()?;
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

    let threshold = thresholds.iter().find_map(|t| {
        (t.field == field && t.metric == metric && t.query_param == query_param)
            .then_some((t.op, t.threshold_param))
    });

    Some(VectorSearchOp {
        field,
        metric,
        dim,
        query_param,
        threshold,
        limit,
        skip,
        has_tie_breakers: keys.len() > 1,
        has_residual_filter,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::lower_to_physical;
    use linqr::prelude::*;
    use linqr::{Fetch, Vector};

    #[derive(Queryable)]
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
        assert!(vp.relations[0].fully_pushed_filter);
        assert!(vp.relations[0].pre_filter.is_some());
        let op = vp.search.as_ref().expect("expected VectorSearchOp");
        assert_eq!(op.metric, VectorMetric::L2);
        assert_eq!(op.dim, 3);
        assert!(!op.has_tie_breakers);
        assert!(!op.has_residual_filter);
        assert_eq!(op.resolve_window(&params), Some((0, Some(5))));

        let ip = Chunk::plan()
            .query(|c| c.tenant_id == 7)
            .order_by(|c| (c.embedding.inner_product(&q).desc(), c.id))
            .skip(2)
            .take(4);
        let (ip_tpl, ip_params) = lower_to_physical(None, &ip, Fetch::All).unwrap();
        let ip_vp = compile_vector_plan(&ip_tpl);
        let ip_op = ip_vp.search.as_ref().expect("expected inner_product VectorSearchOp");
        assert_eq!(ip_op.metric, VectorMetric::InnerProduct);
        assert!(ip_op.has_tie_breakers);
        assert_eq!(ip_op.resolve_window(&ip_params), Some((2, Some(4))));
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
        assert!(vp.relations[0].pre_filter.is_none());
        assert!(!vp.relations[0].fully_pushed_filter);
        assert!(vp.search.is_none());
    }
}
