//! Shared columnar planner for LinqR analytical and batch adapters.
//!
//! [`ColumnarCompiler`] analyzes a value-free [`PhysicalTemplate`] into a cacheable
//! [`ColumnarPlan`] containing:
//!
//! 1. **Per-relation column demand:** the exact leaf columns each relation slot must read and
//!    decode (for Parquet `ProjectionMask`, Arrow IPC projections, etc.).
//! 2. **Sound row-group / block statistics pruning:** a value-free [`RowGroupFilter`] extracted
//!    from the leading infallible prefix of each relation's stage-0 (and mandatory scope)
//!    predicate, evaluable against any engine's [`RowGroupStats`] without suppressing observable
//!    arithmetic or domain errors.

pub use crate::cache::{ArtifactCache, ArtifactCacheStats, PlanCompiler};
pub use crate::plan::{PhysicalTemplate, RelationSlot};

use crate::plan::{
    expression_is_fallible, CmpOp, ColType, ExprId, ExprNode, FieldId, GroupSegment,
    GroupSlot, ParamId, PhysicalOrdering, PhysicalSemiJoin, PhysicalSubquery, ProjectionShape,
    QueryBlock, Scalar, Schema, TerminalDemand, TypedNode,
};
use std::collections::BTreeSet;
use std::convert::Infallible;
use std::sync::Arc;

/// The owner of the notes the columnar planner reads from a schema.
pub const OWNER: &str = "columnar";

/// Default dataset name for an entity: the `dataset` note under `"columnar"` or `"parquet"`,
/// falling back to the `table` note under `"relational"`, or the type name in snake case with
/// a plain English plural (`user_accounts` for `UserAccount`).
pub fn dataset_name(schema: &Schema) -> String {
    if let Some(name) = schema
        .note(OWNER, "dataset")
        .or_else(|| schema.note("parquet", "dataset"))
        .or_else(|| schema.note("relational", "table"))
    {
        return name.to_owned();
    }
    crate::default_plural_name(schema.entity)
}

/// Value-free columnar execution plan for all relations in a [`PhysicalTemplate`].
///
/// Holds no runtime parameter values or dataset names and can be cached in an [`ArtifactCache`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnarPlan {
    /// One plan entry per relation slot (`0..relations.len()`), ordered by [`RelationSlot`].
    pub relations: Vec<RelationColumnPlan>,
}

/// Column demand and sound row-group filter for one [`RelationSlot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelationColumnPlan {
    pub slot: RelationSlot,
    pub schema: &'static Schema,
    /// Sorted, deduplicated indices into `schema.columns` referenced by the query.
    pub demanded_columns: Vec<usize>,
    /// Authoritative enum variant tables recorded on `Field` nodes in the template (used to rank
    /// `ColType::Sym` values consistently with the template's `ValueKind::Enum`).
    pub enum_variants: Vec<(usize, &'static [&'static str])>,
    /// Sound row-group pruning filter extracted from the leading infallible stage-0 predicate.
    pub row_group_filter: Option<RowGroupFilter>,
}

impl RelationColumnPlan {
    /// Returns the authoritative variant table for `col_idx`, preferring the template node's
    /// `ValueKind::Enum` table and falling back to `schema.columns[col_idx].variants`.
    pub fn variants_for(&self, col_idx: usize) -> &'static [&'static str] {
        if let Ok(pos) = self.enum_variants.binary_search_by_key(&col_idx, |&(c, _)| c) {
            return self.enum_variants[pos].1;
        }
        self.schema
            .columns
            .get(col_idx)
            .and_then(|c| c.variants)
            .unwrap_or(&[])
    }
}

/// Value-free, sound predicate tree for skipping columnar blocks or row groups using column
/// min/max and null-count statistics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowGroupFilter {
    /// Always false for every row (`ConstBool(false)`).
    AlwaysFalse,
    /// Conjunction: a block may be skipped if any child cannot match.
    And(Vec<RowGroupFilter>),
    /// Disjunction: a block may be skipped only if every child cannot match.
    Or(Vec<RowGroupFilter>),
    /// `col IS NULL`.
    IsNull(FieldId),
    /// `col IS NOT NULL`.
    IsNotNull(FieldId),
    /// `col == param` (`nullable_eq = true` for `EqNullable`, `false` for non-null `Cmp(Eq)`).
    Eq {
        field: FieldId,
        param: ParamId,
        nullable_eq: bool,
    },
    /// `col != param` (`nullable_ne = true` for `NeNullable`, `false` for non-null `Cmp(Ne)`).
    Ne {
        field: FieldId,
        param: ParamId,
        nullable_ne: bool,
    },
    /// Ordered comparison `col <op> param` (`Lt`, `Le`, `Gt`, `Ge`) on a column whose stored
    /// statistics order agrees with LinqR's `Scalar` order (never emitted for [`ColType::Sym`]).
    Cmp {
        field: FieldId,
        op: CmpOp,
        param: ParamId,
    },
    /// `col IN param` where `param` holds a `Scalar::List`.
    InSet { field: FieldId, param: ParamId },
}

/// Column-level statistics for a single columnar block or Parquet row group.
///
/// For [`ColType::Sym`] columns stored as variant names, adapters supply UTF-8 string bounds as
/// `Scalar::Str` so `Eq`/`Ne`/`InSet` can prune without assuming string order matches enum
/// declaration order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnStats {
    /// Total rows in this block/row group (null + non-null).
    pub row_count: u64,
    /// Number of null values in this column, when known.
    pub null_count: Option<u64>,
    /// Minimum non-null value in this block/row group, when known.
    pub min: Option<Scalar>,
    /// Maximum non-null value in this block/row group, when known.
    pub max: Option<Scalar>,
    /// True when `min` and `max` are exact bounds (not truncated strings/bytes) and the column
    /// contains no uncounted NaN values.
    pub exact_bounds: bool,
}

/// Engine-supplied statistics view for one columnar block or row group.
pub trait RowGroupStats {
    /// Total number of rows in the block/row group.
    fn row_count(&self) -> u64;
    /// Statistics for leaf column `col_idx` (index into `schema.columns`), if available.
    fn column_stats(&self, col_idx: usize) -> Option<ColumnStats>;
}

impl RowGroupFilter {
    /// Returns `true` if the block/row group **may** contain at least one matching row, or
    /// `false` when statistics mathematically prove that **zero** rows in the block can match.
    pub fn may_match(
        &self,
        schema: &Schema,
        params: &[Scalar],
        stats: &dyn RowGroupStats,
    ) -> bool {
        if stats.row_count() == 0 {
            return false;
        }
        self.eval(schema, params, stats)
    }

    fn eval(&self, schema: &Schema, params: &[Scalar], stats: &dyn RowGroupStats) -> bool {
        match self {
            RowGroupFilter::AlwaysFalse => false,
            RowGroupFilter::And(children) => children.iter().all(|c| c.eval(schema, params, stats)),
            RowGroupFilter::Or(children) => children.iter().any(|c| c.eval(schema, params, stats)),
            RowGroupFilter::IsNull(fid) => {
                let Some(cs) = stats.column_stats(fid.0 as usize) else {
                    return true;
                };
                cs.null_count != Some(0)
            }
            RowGroupFilter::IsNotNull(fid) => {
                let Some(cs) = stats.column_stats(fid.0 as usize) else {
                    return true;
                };
                cs.null_count != Some(cs.row_count)
            }
            RowGroupFilter::Eq {
                field,
                param,
                nullable_eq,
            } => eval_eq(schema, *field, &params[param.0 as usize], *nullable_eq, stats),
            RowGroupFilter::Ne {
                field,
                param,
                nullable_ne,
            } => eval_ne(schema, *field, &params[param.0 as usize], *nullable_ne, stats),
            RowGroupFilter::Cmp { field, op, param } => {
                eval_cmp(schema, *field, *op, &params[param.0 as usize], stats)
            }
            RowGroupFilter::InSet { field, param } => match &params[param.0 as usize] {
                Scalar::List(items) => {
                    if items.is_empty() {
                        return false;
                    }
                    items
                        .iter()
                        .any(|item| eval_eq(schema, *field, item, true, stats))
                }
                _ => true,
            },
        }
    }
}

fn normalized_bound<'a>(ty: ColType, value: &'a Scalar) -> Option<std::borrow::Cow<'a, Scalar>> {
    match (ty, value) {
        (_, Scalar::Null) => None,
        (ColType::F64, Scalar::F64(r)) => {
            if !r.is_finite() {
                return None;
            }
            let v = if r.0 == 0.0 { 0.0 } else { r.0 };
            Some(std::borrow::Cow::Owned(Scalar::F64(crate::plan::Real(v))))
        }
        (ColType::Sym, Scalar::Sym(s)) => {
            Some(std::borrow::Cow::Owned(Scalar::Str(s.name().to_owned())))
        }
        (ColType::Sym, Scalar::Str(_)) => Some(std::borrow::Cow::Borrowed(value)),
        _ => Some(std::borrow::Cow::Borrowed(value)),
    }
}

fn finite_bounds(ty: ColType, cs: &ColumnStats) -> Option<(Scalar, Scalar)> {
    let min = cs.min.as_ref()?;
    let max = cs.max.as_ref()?;
    if matches!(ty, ColType::F64) && !cs.exact_bounds {
        return None;
    }
    let min = normalized_bound(ty, min)?.into_owned();
    let max = normalized_bound(ty, max)?.into_owned();
    if std::mem::discriminant(&min) != std::mem::discriminant(&max) {
        return None;
    }
    Some((min, max))
}

fn eval_eq(
    schema: &Schema,
    field: FieldId,
    param: &Scalar,
    nullable_eq: bool,
    stats: &dyn RowGroupStats,
) -> bool {
    let col_idx = field.0 as usize;
    let Some(col) = schema.columns.get(col_idx) else {
        return true;
    };
    if *param == Scalar::Null {
        if !nullable_eq {
            return false;
        }
        let Some(cs) = stats.column_stats(col_idx) else {
            return true;
        };
        return cs.null_count != Some(0);
    }
    let Some(cs) = stats.column_stats(col_idx) else {
        return true;
    };
    if cs.null_count == Some(cs.row_count) {
        return false;
    }
    let Some(target) = normalized_bound(col.ty, param) else {
        return true;
    };
    let Some((min, max)) = finite_bounds(col.ty, &cs) else {
        return true;
    };
    if std::mem::discriminant(target.as_ref()) != std::mem::discriminant(&min) {
        return true;
    }
    target.as_ref() >= &min && target.as_ref() <= &max
}

fn eval_ne(
    schema: &Schema,
    field: FieldId,
    param: &Scalar,
    nullable_ne: bool,
    stats: &dyn RowGroupStats,
) -> bool {
    let col_idx = field.0 as usize;
    let Some(col) = schema.columns.get(col_idx) else {
        return true;
    };
    let Some(cs) = stats.column_stats(col_idx) else {
        return true;
    };
    if *param == Scalar::Null {
        if !nullable_ne {
            return true;
        }
        return cs.null_count != Some(cs.row_count);
    }
    if !cs.exact_bounds || cs.null_count != Some(0) {
        return true;
    }
    let Some(target) = normalized_bound(col.ty, param) else {
        return true;
    };
    let Some((min, max)) = finite_bounds(col.ty, &cs) else {
        return true;
    };
    if std::mem::discriminant(target.as_ref()) != std::mem::discriminant(&min) {
        return true;
    }
    // Every row in the block is non-null and equal to `target` -> `col != target` is false everywhere.
    !(min == max && target.as_ref() == &min)
}

fn eval_cmp(
    schema: &Schema,
    field: FieldId,
    op: CmpOp,
    param: &Scalar,
    stats: &dyn RowGroupStats,
) -> bool {
    let col_idx = field.0 as usize;
    let Some(col) = schema.columns.get(col_idx) else {
        return true;
    };
    if col.ty == ColType::Sym {
        // Enums compare by declaration ordinal, never by stored variant string order.
        return true;
    }
    if *param == Scalar::Null {
        // Ordered comparisons with NULL are always false in LinqR's two-valued logic.
        return false;
    }
    let Some(cs) = stats.column_stats(col_idx) else {
        return true;
    };
    if cs.null_count == Some(cs.row_count) {
        return false;
    }
    let Some(target) = normalized_bound(col.ty, param) else {
        return true;
    };
    let Some((min, max)) = finite_bounds(col.ty, &cs) else {
        return true;
    };
    if std::mem::discriminant(target.as_ref()) != std::mem::discriminant(&min) {
        return true;
    }
    match op {
        CmpOp::Lt => min < *target,
        CmpOp::Le => min <= *target,
        CmpOp::Gt => max > *target,
        CmpOp::Ge => max >= *target,
        CmpOp::Eq => target.as_ref() >= &min && target.as_ref() <= &max,
        CmpOp::Ne => !cs.exact_bounds || cs.null_count != Some(0) || !(min == max && *target == min),
    }
}

// ============================================================================
// Compiler & artifact cache
// ============================================================================

/// Value-free planner turning a [`PhysicalTemplate`] into a [`ColumnarPlan`].
pub struct ColumnarCompiler;

impl PlanCompiler for ColumnarCompiler {
    type Artifact = ColumnarPlan;
    type Refusal = Infallible;

    fn compile(tpl: &PhysicalTemplate) -> Result<ColumnarPlan, Infallible> {
        Ok(plan_columnar(tpl))
    }
}

static COLUMNAR_CACHE: ArtifactCache<ColumnarPlan> = ArtifactCache::new();

/// Compiles or fetches a cached [`ColumnarPlan`] for `tpl`, returning `(plan, cache_hit)`.
pub fn compile_cached_columnar(tpl: &PhysicalTemplate) -> (Arc<ColumnarPlan>, bool) {
    COLUMNAR_CACHE
        .get_or_compile::<ColumnarCompiler>(tpl)
        .expect("ColumnarCompiler is infallible")
}

/// Statistics for the shared [`ColumnarCompiler`] artifact cache.
pub fn columnar_cache_stats() -> ArtifactCacheStats {
    COLUMNAR_CACHE.stats()
}

/// Compiles a [`PhysicalTemplate`] into a [`ColumnarPlan`] without caching.
pub fn plan_columnar(tpl: &PhysicalTemplate) -> ColumnarPlan {
    let mut builder = PlanBuilder::default();

    if let Some(join) = &tpl.join {
        // Register base (slot 0) and each join step relation slot in exact layout order.
        let mut ranges: Vec<(u16, u16, RelationSlot)> = Vec::with_capacity(1 + join.steps.len());
        let base_width = join.base.schema.columns.len() as u16;
        builder.ensure_slot(RelationSlot(0), join.base.schema);
        ranges.push((0, base_width, RelationSlot(0)));
        builder.analyze_subquery(RelationSlot(0), &join.base);

        for step in &join.steps {
            builder.ensure_slot(step.relation_slot, step.right.schema);
            ranges.push((step.left_width, step.left_width + step.right_width, step.relation_slot));
            builder.analyze_subquery(step.relation_slot, &step.right);
            for &(lk, rk) in &step.key_pairs {
                builder.demand_joined_field(&ranges, lk);
                builder.demand_col(step.relation_slot, rk.0 as usize);
            }
            for &fid in &step.filters {
                builder.demand_expr_joined(&tpl.nodes, &ranges, fid);
            }
        }

        // Root template groups, blocks, projection checks, and demand reference joined field indices.
        builder.analyze_root_joined(tpl, &ranges);
    } else {
        builder.ensure_slot(RelationSlot(0), tpl.schema);
        let first_block = tpl
            .groups
            .first()
            .and_then(|g| g.blocks.first())
            .or_else(|| tpl.blocks.first());
        if let Some(block) = first_block
            && let Some(filter_id) = block.filter
        {
            let rg = extract_row_group_filter(tpl.schema, &tpl.nodes, filter_id);
            builder.set_filter(RelationSlot(0), rg);
        }
        builder.analyze_root_single(tpl);
    }

    builder.finish()
}

#[derive(Default)]
struct PlanBuilder {
    slots: Vec<Option<SlotAcc>>,
}

struct SlotAcc {
    schema: &'static Schema,
    demanded: BTreeSet<usize>,
    enum_variants: std::collections::BTreeMap<usize, &'static [&'static str]>,
    all_columns: bool,
    filter: Option<RowGroupFilter>,
}

impl PlanBuilder {
    fn ensure_slot(&mut self, slot: RelationSlot, schema: &'static Schema) {
        let idx = slot.0 as usize;
        if self.slots.len() <= idx {
            self.slots.resize_with(idx + 1, || None);
        }
        if self.slots[idx].is_none() {
            self.slots[idx] = Some(SlotAcc {
                schema,
                demanded: BTreeSet::new(),
                enum_variants: std::collections::BTreeMap::new(),
                all_columns: false,
                filter: None,
            });
        }
    }

    fn slot_mut(&mut self, slot: RelationSlot) -> &mut SlotAcc {
        self.slots[slot.0 as usize]
            .as_mut()
            .expect("relation slot registered before use")
    }

    fn demand_col(&mut self, slot: RelationSlot, col: usize) {
        let acc = self.slot_mut(slot);
        if col < acc.schema.columns.len() {
            acc.demanded.insert(col);
        }
    }

    fn demand_all(&mut self, slot: RelationSlot) {
        self.slot_mut(slot).all_columns = true;
    }

    fn set_filter(&mut self, slot: RelationSlot, filter: Option<RowGroupFilter>) {
        if let Some(f) = filter {
            let acc = self.slot_mut(slot);
            acc.filter = Some(match acc.filter.take() {
                None => f,
                Some(prev) => RowGroupFilter::And(vec![prev, f]),
            });
        }
    }

    fn demand_joined_field(&mut self, ranges: &[(u16, u16, RelationSlot)], field: FieldId) {
        for &(start, end, slot) in ranges {
            if field.0 >= start && field.0 < end {
                self.demand_col(slot, usize::from(field.0 - start));
                return;
            }
        }
    }

    fn demand_expr_single(&mut self, slot: RelationSlot, nodes: &[TypedNode], id: ExprId) {
        let mut fields = BTreeSet::new();
        if !collect_expr_fields(nodes, id, &mut fields) {
            self.demand_all(slot);
            return;
        }
        for f in fields {
            self.demand_col(slot, f.0 as usize);
        }
    }

    fn demand_expr_joined(
        &mut self,
        nodes: &[TypedNode],
        ranges: &[(u16, u16, RelationSlot)],
        id: ExprId,
    ) {
        let mut fields = BTreeSet::new();
        if !collect_expr_fields(nodes, id, &mut fields) {
            for &(_, _, slot) in ranges {
                self.demand_all(slot);
            }
            return;
        }
        for f in fields {
            self.demand_joined_field(ranges, f);
        }
    }

    fn record_enum_variants_single(&mut self, slot: RelationSlot, nodes: &[TypedNode]) {
        for node in nodes {
            if let ExprNode::Field(fid) = node.op
                && let crate::plan::ValueKind::Enum(meta) = node.ty.kind
            {
                self.slot_mut(slot)
                    .enum_variants
                    .insert(fid.0 as usize, meta.variants);
            }
        }
    }

    fn record_enum_variants_joined(
        &mut self,
        nodes: &[TypedNode],
        ranges: &[(u16, u16, RelationSlot)],
    ) {
        for node in nodes {
            if let ExprNode::Field(fid) = node.op
                && let crate::plan::ValueKind::Enum(meta) = node.ty.kind
            {
                for &(start, end, slot) in ranges {
                    if fid.0 >= start && fid.0 < end {
                        self.slot_mut(slot)
                            .enum_variants
                            .insert(usize::from(fid.0 - start), meta.variants);
                        break;
                    }
                }
            }
        }
    }

    fn analyze_subquery(&mut self, slot: RelationSlot, sub: &PhysicalSubquery) {
        self.record_enum_variants_single(slot, &sub.nodes);
        let first_block = sub
            .groups
            .first()
            .and_then(|g| g.blocks.first())
            .or_else(|| sub.blocks.first());
        if let Some(block) = first_block
            && let Some(filter_id) = block.filter
        {
            let rg = extract_row_group_filter(sub.schema, &sub.nodes, filter_id);
            self.set_filter(slot, rg);
        }
        for seg in &sub.groups {
            self.analyze_group_segment_single(slot, &sub.nodes, seg);
        }
        for block in &sub.blocks {
            self.analyze_block_single(slot, &sub.nodes, block);
        }
    }

    fn analyze_root_single(&mut self, tpl: &PhysicalTemplate) {
        let slot = RelationSlot(0);
        self.record_enum_variants_single(slot, &tpl.nodes);
        for seg in &tpl.groups {
            self.analyze_group_segment_single(slot, &tpl.nodes, seg);
        }
        for block in &tpl.blocks {
            self.analyze_block_single(slot, &tpl.nodes, block);
        }
        for &id in &tpl.projection_checks {
            self.demand_expr_single(slot, &tpl.nodes, id);
        }
        match &tpl.demand {
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns)
            | TerminalDemand::First(ProjectionShape::AllEntityColumns) => {
                if tpl.groups.is_empty() {
                    self.demand_all(slot);
                }
            }
            TerminalDemand::Rows(ProjectionShape::Exprs(exprs))
            | TerminalDemand::First(ProjectionShape::Exprs(exprs)) => {
                for &e in exprs {
                    self.demand_expr_single(slot, &tpl.nodes, e);
                }
            }
            TerminalDemand::Aggregate(ops) => {
                for op in ops {
                    if let Some(e) = op.expr() {
                        self.demand_expr_single(slot, &tpl.nodes, e);
                    }
                }
            }
            TerminalDemand::Count | TerminalDemand::Exists => {}
        }
    }

    fn analyze_root_joined(
        &mut self,
        tpl: &PhysicalTemplate,
        ranges: &[(u16, u16, RelationSlot)],
    ) {
        self.record_enum_variants_joined(&tpl.nodes, ranges);
        for seg in &tpl.groups {
            for block in &seg.blocks {
                self.analyze_block_joined(&tpl.nodes, ranges, block);
            }
            for &k in &seg.group.keys {
                self.demand_expr_joined(&tpl.nodes, ranges, k);
            }
            for slot in &seg.group.slots {
                if let GroupSlot::Aggregate(op) = slot
                    && let Some(e) = op.expr()
                {
                    self.demand_expr_joined(&tpl.nodes, ranges, e);
                }
            }
        }
        for block in &tpl.blocks {
            self.analyze_block_joined(&tpl.nodes, ranges, block);
        }
        for &id in &tpl.projection_checks {
            self.demand_expr_joined(&tpl.nodes, ranges, id);
        }
        match &tpl.demand {
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns)
            | TerminalDemand::First(ProjectionShape::AllEntityColumns) => {
                if tpl.groups.is_empty() {
                    for &(_, _, slot) in ranges {
                        self.demand_all(slot);
                    }
                }
            }
            TerminalDemand::Rows(ProjectionShape::Exprs(exprs))
            | TerminalDemand::First(ProjectionShape::Exprs(exprs)) => {
                for &e in exprs {
                    self.demand_expr_joined(&tpl.nodes, ranges, e);
                }
            }
            TerminalDemand::Aggregate(ops) => {
                for op in ops {
                    if let Some(e) = op.expr() {
                        self.demand_expr_joined(&tpl.nodes, ranges, e);
                    }
                }
            }
            TerminalDemand::Count | TerminalDemand::Exists => {}
        }
    }

    fn analyze_group_segment_single(
        &mut self,
        slot: RelationSlot,
        nodes: &[TypedNode],
        seg: &GroupSegment,
    ) {
        for block in &seg.blocks {
            self.analyze_block_single(slot, nodes, block);
        }
        for &k in &seg.group.keys {
            self.demand_expr_single(slot, nodes, k);
        }
        for gslot in &seg.group.slots {
            if let GroupSlot::Aggregate(op) = gslot
                && let Some(e) = op.expr()
            {
                self.demand_expr_single(slot, nodes, e);
            }
        }
    }

    fn analyze_block_single(
        &mut self,
        slot: RelationSlot,
        nodes: &[TypedNode],
        block: &QueryBlock,
    ) {
        if let Some(id) = block.filter {
            self.demand_expr_single(slot, nodes, id);
        }
        for &id in &block.order_checks {
            self.demand_expr_single(slot, nodes, id);
        }
        if let PhysicalOrdering::By(keys) = &block.ordering {
            for k in keys {
                self.demand_expr_single(slot, nodes, k.expr);
            }
        }
        for sj in &block.semi_joins {
            self.analyze_semi_join_single(slot, sj);
        }
    }

    fn analyze_block_joined(
        &mut self,
        nodes: &[TypedNode],
        ranges: &[(u16, u16, RelationSlot)],
        block: &QueryBlock,
    ) {
        if let Some(id) = block.filter {
            self.demand_expr_joined(nodes, ranges, id);
        }
        for &id in &block.order_checks {
            self.demand_expr_joined(nodes, ranges, id);
        }
        if let PhysicalOrdering::By(keys) = &block.ordering {
            for k in keys {
                self.demand_expr_joined(nodes, ranges, k.expr);
            }
        }
        for sj in &block.semi_joins {
            self.ensure_slot(sj.relation_slot, sj.right.schema);
            self.analyze_subquery(sj.relation_slot, &sj.right);
            for &(lk, rk) in &sj.key_pairs {
                self.demand_joined_field(ranges, lk);
                if sj.right.groups.is_empty() {
                    self.demand_col(sj.relation_slot, rk.0 as usize);
                }
            }
        }
    }

    fn analyze_semi_join_single(&mut self, left_slot: RelationSlot, sj: &PhysicalSemiJoin) {
        self.ensure_slot(sj.relation_slot, sj.right.schema);
        self.analyze_subquery(sj.relation_slot, &sj.right);
        for &(lk, rk) in &sj.key_pairs {
            self.demand_col(left_slot, lk.0 as usize);
            if sj.right.groups.is_empty() {
                self.demand_col(sj.relation_slot, rk.0 as usize);
            }
        }
    }

    fn finish(self) -> ColumnarPlan {
        let relations = self
            .slots
            .into_iter()
            .enumerate()
            .map(|(idx, acc)| {
                let acc = acc.expect("dense relation slots in PhysicalTemplate");
                let demanded_columns = if acc.all_columns {
                    (0..acc.schema.columns.len()).collect()
                } else {
                    acc.demanded.into_iter().collect()
                };
                RelationColumnPlan {
                    slot: RelationSlot(idx as u16),
                    schema: acc.schema,
                    demanded_columns,
                    enum_variants: acc.enum_variants.into_iter().collect(),
                    row_group_filter: acc.filter,
                }
            })
            .collect();
        ColumnarPlan { relations }
    }
}

fn collect_expr_fields(nodes: &[TypedNode], id: ExprId, out: &mut BTreeSet<FieldId>) -> bool {
    let mut stack = vec![id];
    while let Some(cur) = stack.pop() {
        match &nodes[cur.0 as usize].op {
            ExprNode::Field(f) => {
                out.insert(*f);
            }
            ExprNode::ConstBool(_) | ExprNode::Param(_) | ExprNode::GroupSlot { .. } => {}
            ExprNode::Not(a)
            | ExprNode::IsNull(a)
            | ExprNode::IsNotNull(a)
            | ExprNode::Trim(a)
            | ExprNode::Lower(a)
            | ExprNode::Upper(a)
            | ExprNode::ByteLen(a)
            | ExprNode::CharCount(a)
            | ExprNode::StartsWith(a, _)
            | ExprNode::EndsWith(a, _)
            | ExprNode::Contains(a, _)
            | ExprNode::Matches(a, _, _)
            | ExprNode::InSet(a, _) => stack.push(*a),
            ExprNode::And(xs) | ExprNode::Or(xs) => stack.extend(xs.iter().copied()),
            ExprNode::Cmp(_, a, b)
            | ExprNode::Arith(_, a, b)
            | ExprNode::EqNullable(a, b)
            | ExprNode::NeNullable(a, b)
            | ExprNode::Coalesce(a, b)
            | ExprNode::VectorDistance { lhs: a, rhs: b, .. } => {
                stack.push(*a);
                stack.push(*b);
            }
            ExprNode::CaseWhen { arms, else_expr } => {
                for &(c, t) in arms {
                    stack.push(c);
                    stack.push(t);
                }
                stack.push(*else_expr);
            }
            _ => return false,
        }
    }
    true
}

// ============================================================================
// Sound row-group filter extraction
// ============================================================================

/// Extracts a sound [`RowGroupFilter`] from the leading infallible prefix of `root`.
///
/// If `root` is a conjunction `And([c0, c1, ...])`, stops at the first fallible conjunct so a
/// skipped row group can never suppress an observable arithmetic or domain error.
fn extract_row_group_filter(
    schema: &Schema,
    nodes: &[TypedNode],
    root: ExprId,
) -> Option<RowGroupFilter> {
    if let ExprNode::And(xs) = &nodes[root.0 as usize].op {
        let mut parts = Vec::new();
        for &child in xs {
            if expression_is_fallible(nodes, child) {
                // Stop at the first fallible conjunct; later conjuncts cannot prune ahead of it.
                break;
            }
            if let Some(f) = extract_infallible(schema, nodes, child) {
                parts.push(f);
            }
        }
        return match parts.len() {
            0 => None,
            1 => parts.pop(),
            _ => Some(RowGroupFilter::And(parts)),
        };
    }
    if expression_is_fallible(nodes, root) {
        return None;
    }
    extract_infallible(schema, nodes, root)
}

fn extract_infallible(
    schema: &Schema,
    nodes: &[TypedNode],
    id: ExprId,
) -> Option<RowGroupFilter> {
    match &nodes[id.0 as usize].op {
        ExprNode::ConstBool(false) => Some(RowGroupFilter::AlwaysFalse),
        ExprNode::ConstBool(true) => None,
        ExprNode::And(xs) => {
            let mut parts = Vec::new();
            for &c in xs {
                if let Some(f) = extract_infallible(schema, nodes, c) {
                    parts.push(f);
                }
            }
            match parts.len() {
                0 => None,
                1 => parts.pop(),
                _ => Some(RowGroupFilter::And(parts)),
            }
        }
        ExprNode::Or(xs) => {
            let mut parts = Vec::with_capacity(xs.len());
            for &c in xs {
                // In a disjunction, every branch must be prunable to skip a block.
                parts.push(extract_infallible(schema, nodes, c)?);
            }
            match parts.len() {
                0 => Some(RowGroupFilter::AlwaysFalse),
                1 => parts.pop(),
                _ => Some(RowGroupFilter::Or(parts)),
            }
        }
        ExprNode::Not(inner) => extract_negated(schema, nodes, *inner),
        ExprNode::IsNull(a) => match nodes[a.0 as usize].op {
            ExprNode::Field(f) => Some(RowGroupFilter::IsNull(f)),
            _ => None,
        },
        ExprNode::IsNotNull(a) => match nodes[a.0 as usize].op {
            ExprNode::Field(f) => Some(RowGroupFilter::IsNotNull(f)),
            _ => None,
        },
        ExprNode::EqNullable(a, b) => field_param_pair(nodes, *a, *b).map(|(field, param, _)| {
            RowGroupFilter::Eq {
                field,
                param,
                nullable_eq: true,
            }
        }),
        ExprNode::NeNullable(a, b) => field_param_pair(nodes, *a, *b).map(|(field, param, _)| {
            RowGroupFilter::Ne {
                field,
                param,
                nullable_ne: true,
            }
        }),
        ExprNode::Cmp(op, a, b) => {
            let (field, param, flipped) = field_param_pair(nodes, *a, *b)?;
            let op = if flipped { flip_cmp(*op) } else { *op };
            let col = schema.columns.get(field.0 as usize)?;
            match op {
                CmpOp::Eq => Some(RowGroupFilter::Eq {
                    field,
                    param,
                    nullable_eq: false,
                }),
                CmpOp::Ne => Some(RowGroupFilter::Ne {
                    field,
                    param,
                    nullable_ne: false,
                }),
                CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge => {
                    if col.ty == ColType::Sym {
                        // Never prune ordered enum comparisons on stored string bounds.
                        None
                    } else {
                        Some(RowGroupFilter::Cmp { field, op, param })
                    }
                }
            }
        }
        ExprNode::InSet(a, p) => match nodes[a.0 as usize].op {
            ExprNode::Field(field) => Some(RowGroupFilter::InSet { field, param: *p }),
            _ => None,
        },
        _ => None,
    }
}

fn extract_negated(
    schema: &Schema,
    nodes: &[TypedNode],
    inner: ExprId,
) -> Option<RowGroupFilter> {
    match &nodes[inner.0 as usize].op {
        ExprNode::ConstBool(true) => Some(RowGroupFilter::AlwaysFalse),
        ExprNode::ConstBool(false) => None,
        ExprNode::Not(x) => extract_infallible(schema, nodes, *x),
        ExprNode::IsNull(a) => match nodes[a.0 as usize].op {
            ExprNode::Field(f) => Some(RowGroupFilter::IsNotNull(f)),
            _ => None,
        },
        ExprNode::IsNotNull(a) => match nodes[a.0 as usize].op {
            ExprNode::Field(f) => Some(RowGroupFilter::IsNull(f)),
            _ => None,
        },
        ExprNode::EqNullable(a, b) => field_param_pair(nodes, *a, *b).map(|(field, param, _)| {
            RowGroupFilter::Ne {
                field,
                param,
                nullable_ne: true,
            }
        }),
        ExprNode::NeNullable(a, b) => field_param_pair(nodes, *a, *b).map(|(field, param, _)| {
            RowGroupFilter::Eq {
                field,
                param,
                nullable_eq: true,
            }
        }),
        // De Morgan over infallible boolean connectives:
        ExprNode::Or(xs) => {
            let mut parts = Vec::new();
            for &c in xs {
                if let Some(f) = extract_negated(schema, nodes, c) {
                    parts.push(f);
                }
            }
            match parts.len() {
                0 => None,
                1 => parts.pop(),
                _ => Some(RowGroupFilter::And(parts)),
            }
        }
        ExprNode::And(xs) => {
            let mut parts = Vec::with_capacity(xs.len());
            for &c in xs {
                parts.push(extract_negated(schema, nodes, c)?);
            }
            match parts.len() {
                0 => None,
                1 => parts.pop(),
                _ => Some(RowGroupFilter::Or(parts)),
            }
        }
        // Only invert Cmp on non-nullable columns (on nullable columns `!(NULL < 5)` is `true`!).
        ExprNode::Cmp(op, a, b) => {
            let (field, param, flipped) = field_param_pair(nodes, *a, *b)?;
            let col = schema.columns.get(field.0 as usize)?;
            if col.nullable {
                return None;
            }
            let op = invert_cmp(if flipped { flip_cmp(*op) } else { *op });
            match op {
                CmpOp::Eq => Some(RowGroupFilter::Eq {
                    field,
                    param,
                    nullable_eq: false,
                }),
                CmpOp::Ne => Some(RowGroupFilter::Ne {
                    field,
                    param,
                    nullable_ne: false,
                }),
                CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge => {
                    if col.ty == ColType::Sym {
                        None
                    } else {
                        Some(RowGroupFilter::Cmp { field, op, param })
                    }
                }
            }
        }
        _ => None,
    }
}

fn field_param_pair(nodes: &[TypedNode], a: ExprId, b: ExprId) -> Option<(FieldId, ParamId, bool)> {
    match (&nodes[a.0 as usize].op, &nodes[b.0 as usize].op) {
        (ExprNode::Field(f), ExprNode::Param(p)) => Some((*f, *p, false)),
        (ExprNode::Param(p), ExprNode::Field(f)) => Some((*f, *p, true)),
        _ => None,
    }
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

fn invert_cmp(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq => CmpOp::Ne,
        CmpOp::Ne => CmpOp::Eq,
        CmpOp::Lt => CmpOp::Ge,
        CmpOp::Le => CmpOp::Gt,
        CmpOp::Gt => CmpOp::Le,
        CmpOp::Ge => CmpOp::Lt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{lower_to_physical, Fetch};
    use linqr::prelude::*;
    use linqr_fixture::{Product, Tier};
    use std::collections::HashMap;

    struct FakeStats {
        rows: u64,
        cols: HashMap<usize, ColumnStats>,
    }

    impl RowGroupStats for FakeStats {
        fn row_count(&self) -> u64 {
            self.rows
        }
        fn column_stats(&self, col_idx: usize) -> Option<ColumnStats> {
            self.cols.get(&col_idx).cloned()
        }
    }

    fn col_index(schema: &Schema, name: &str) -> usize {
        schema
            .columns
            .iter()
            .position(|c| c.path.join(".") == name)
            .expect("column exists")
    }

    #[test]
    fn column_demand_prunes_unreferenced_columns_for_projections_and_counts() {
        let plan = Product::plan()
            .query(|p| p.price > 500)
            .select(|p| p.id);
        let (tpl, _) = lower_to_physical(None, &plan, Fetch::All).unwrap();
        let cp = plan_columnar(&tpl);
        assert_eq!(cp.relations.len(), 1);
        let mut expected = vec![
            col_index(Product::schema(), "id"),
            col_index(Product::schema(), "price"),
        ];
        expected.sort();
        assert_eq!(cp.relations[0].demanded_columns, expected);

        let count_plan = Product::plan();
        let (mut count_tpl, _) = lower_to_physical(None, &count_plan, Fetch::All).unwrap();
        count_tpl.demand = TerminalDemand::Count;
        let count_cp = plan_columnar(&count_tpl);
        assert!(count_cp.relations[0].demanded_columns.is_empty());
    }

    #[test]
    fn row_group_pruning_preserves_fallible_predicates_and_enum_ordinal_semantics() {
        // Fallible conjunct first: MUST NOT prune.
        let fallible_first = Product::plan()
            .query(|p| (p.price / 2) > 10 && p.id == 5);
        let (tpl, _) = lower_to_physical(None, &fallible_first, Fetch::All).unwrap();
        let cp = plan_columnar(&tpl);
        assert!(cp.relations[0].row_group_filter.is_none());

        // Infallible conjunct first, fallible second: safe to prune on leading infallible conjunct!
        let guard_first = Product::plan()
            .query(|p| p.id == 5 && (p.price / 2) > 10);
        let (tpl, params) = lower_to_physical(None, &guard_first, Fetch::All).unwrap();
        let cp = plan_columnar(&tpl);
        let filter = cp.relations[0].row_group_filter.as_ref().expect("prunable prefix");
        let id_col = col_index(Product::schema(), "id");
        let stats_miss = FakeStats {
            rows: 10,
            cols: HashMap::from([(
                id_col,
                ColumnStats {
                    row_count: 10,
                    null_count: Some(0),
                    min: Some(Scalar::U64(100)),
                    max: Some(Scalar::U64(200)),
                    exact_bounds: true,
                },
            )]),
        };
        assert!(!filter.may_match(Product::schema(), &params, &stats_miss));

        // Enum ordered comparison (< / >) must NEVER prune using UTF-8 string bounds.
        let enum_ord = Product::plan().query(|p| p.tier < Tier::Vip);
        let (tpl, _) = lower_to_physical(None, &enum_ord, Fetch::All).unwrap();
        let cp = plan_columnar(&tpl);
        assert!(cp.relations[0].row_group_filter.is_none());

        // Enum equality CAN prune using string bounds.
        let enum_eq = Product::plan().query(|p| p.tier == Tier::Vip);
        let (tpl, params) = lower_to_physical(None, &enum_eq, Fetch::All).unwrap();
        let cp = plan_columnar(&tpl);
        let filter = cp.relations[0].row_group_filter.as_ref().expect("enum eq prunable");
        let tier_col = col_index(Product::schema(), "tier");
        let stats_only_clearance = FakeStats {
            rows: 4,
            cols: HashMap::from([(
                tier_col,
                ColumnStats {
                    row_count: 4,
                    null_count: Some(0),
                    min: Some(Scalar::Str("Clearance".into())),
                    max: Some(Scalar::Str("Clearance".into())),
                    exact_bounds: true,
                },
            )]),
        };
        assert!(!filter.may_match(Product::schema(), &params, &stats_only_clearance));
    }

    #[test]
    fn nullable_negated_comparison_and_two_valued_nulls_are_sound() {
        // `!(discount < 10)` on nullable column is true for NULL rows -> must not prune an all-null block.
        let plan = Product::plan().query(|p| !(p.discount < Some(10)));
        let (tpl, params) = lower_to_physical(None, &plan, Fetch::All).unwrap();
        let cp = plan_columnar(&tpl);
        let disc_col = col_index(Product::schema(), "discount");
        let all_null = FakeStats {
            rows: 5,
            cols: HashMap::from([(
                disc_col,
                ColumnStats {
                    row_count: 5,
                    null_count: Some(5),
                    min: None,
                    max: None,
                    exact_bounds: true,
                },
            )]),
        };
        if let Some(f) = &cp.relations[0].row_group_filter {
            assert!(f.may_match(Product::schema(), &params, &all_null));
        }

        // `discount == None` skips a block with 0 nulls and keeps a block with >=1 null.
        let eq_none = Product::plan().query(|p| p.discount == None);
        let (tpl, params) = lower_to_physical(None, &eq_none, Fetch::All).unwrap();
        let cp = plan_columnar(&tpl);
        let f = cp.relations[0].row_group_filter.as_ref().expect("eq None prunable");
        let no_nulls = FakeStats {
            rows: 5,
            cols: HashMap::from([(
                disc_col,
                ColumnStats {
                    row_count: 5,
                    null_count: Some(0),
                    min: Some(Scalar::I64(1)),
                    max: Some(Scalar::I64(50)),
                    exact_bounds: true,
                },
            )]),
        };
        assert!(!f.may_match(Product::schema(), &params, &no_nulls));
        assert!(f.may_match(Product::schema(), &params, &all_null));
    }
}
