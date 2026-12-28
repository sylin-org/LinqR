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
    CmpOp, ColType, ExprId, ExprNode, FieldComparison, FieldId, ParamId, Scalar, Schema, TypedNode,
    visit_infallible_prefix,
};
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

/// Per-input columns and optional row-group pruning predicate.
pub type RelationColumnPlan = crate::RelationPlan<Option<RowGroupFilter>>;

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
        /// Leaf column being compared.
        field: FieldId,
        /// Parameter slot holding the target value.
        param: ParamId,
        /// `true` for two-valued nullable equality (`None == None`), `false` for non-null equality.
        nullable_eq: bool,
    },
    /// `col != param` (`nullable_ne = true` for `NeNullable`, `false` for non-null `Cmp(Ne)`).
    Ne {
        /// Leaf column being compared.
        field: FieldId,
        /// Parameter slot holding the target value.
        param: ParamId,
        /// `true` for two-valued nullable inequality, `false` for non-null inequality.
        nullable_ne: bool,
    },
    /// Ordered comparison `col <op> param` (`Lt`, `Le`, `Gt`, `Ge`) on a column whose stored
    /// statistics order agrees with LinqR's `Scalar` order (never emitted for [`ColType::Sym`]).
    Cmp {
        /// Leaf column being compared.
        field: FieldId,
        /// Ordered comparison operator (`Lt`, `Le`, `Gt`, or `Ge`).
        op: CmpOp,
        /// Parameter slot holding the comparison bound.
        param: ParamId,
    },
    /// `col IN param` where `param` holds a `Scalar::List`.
    InSet {
        /// Leaf column tested for membership.
        field: FieldId,
        /// Parameter slot holding the `Scalar::List` of candidate values.
        param: ParamId,
    },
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
    pub fn may_match(&self, schema: &Schema, params: &[Scalar], stats: &dyn RowGroupStats) -> bool {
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
            } => eval_eq(
                schema,
                *field,
                &params[param.0 as usize],
                *nullable_eq,
                stats,
            ),
            RowGroupFilter::Ne {
                field,
                param,
                nullable_ne,
            } => eval_ne(
                schema,
                *field,
                &params[param.0 as usize],
                *nullable_ne,
                stats,
            ),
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
    // Truncated strings and byte arrays are prefixes, not safe upper bounds.
    if !cs.exact_bounds
        && matches!(
            ty,
            ColType::F64 | ColType::Text | ColType::Bytes | ColType::Sym
        )
    {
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
        CmpOp::Ne => {
            !cs.exact_bounds || cs.null_count != Some(0) || !(min == max && *target == min)
        }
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
    let relations = tpl.map_inputs(|schema, nodes, filter| {
        filter.and_then(|id| extract_row_group_filter(schema, nodes, id))
    });
    ColumnarPlan { relations }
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
    let mut parts = Vec::new();
    visit_infallible_prefix(nodes, root, &mut |id| {
        parts.extend(extract_infallible(schema, nodes, id, false));
    });
    conjunction(parts)
}

fn conjunction(mut parts: Vec<RowGroupFilter>) -> Option<RowGroupFilter> {
    match parts.len() {
        0 => None,
        1 => parts.pop(),
        _ => Some(RowGroupFilter::And(parts)),
    }
}

fn extract_infallible(
    schema: &Schema,
    nodes: &[TypedNode],
    id: ExprId,
    negated: bool,
) -> Option<RowGroupFilter> {
    use RowGroupFilter as Filter;
    let node = &nodes[id.0 as usize].op;
    match node {
        ExprNode::ConstBool(value) => (*value == negated).then_some(Filter::AlwaysFalse),
        ExprNode::Not(inner) => extract_infallible(schema, nodes, *inner, !negated),
        ExprNode::And(xs) | ExprNode::Or(xs) => {
            let child = |&c| extract_infallible(schema, nodes, c, negated);
            // After De Morgan, any usable conjunct helps. Every disjunct must be covered.
            if matches!(node, ExprNode::And(_)) != negated {
                conjunction(xs.iter().filter_map(child).collect())
            } else {
                let mut parts = xs.iter().map(child).collect::<Option<Vec<_>>>()?;
                match parts.len() {
                    0 => Some(Filter::AlwaysFalse),
                    1 => parts.pop(),
                    _ => Some(Filter::Or(parts)),
                }
            }
        }
        ExprNode::IsNull(a) | ExprNode::IsNotNull(a) => {
            let ExprNode::Field(f) = nodes[a.0 as usize].op else {
                return None;
            };
            Some(if matches!(node, ExprNode::IsNull(_)) != negated {
                Filter::IsNull(f)
            } else {
                Filter::IsNotNull(f)
            })
        }
        ExprNode::InSet(a, p) if !negated => match nodes[a.0 as usize].op {
            ExprNode::Field(field) => Some(Filter::InSet { field, param: *p }),
            _ => None,
        },
        _ => {
            let FieldComparison {
                field,
                op,
                param,
                null_safe,
            } = crate::plan::filter_comparison(node, nodes, negated)?;
            match op {
                CmpOp::Eq => Some(Filter::Eq {
                    field,
                    param,
                    nullable_eq: null_safe,
                }),
                CmpOp::Ne => Some(Filter::Ne {
                    field,
                    param,
                    nullable_ne: null_safe,
                }),
                // Variant names in statistics need not sort in declaration order.
                _ if schema.columns.get(field.0 as usize)?.ty == ColType::Sym => None,
                _ => Some(Filter::Cmp { field, op, param }),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{Fetch, lower_to_physical};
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

    #[test]
    fn truncated_prefixes_cannot_exclude_longer_values() {
        #[derive(Queryable)]
        struct Entry {
            name: String,
            raw: Vec<u8>,
        }
        for (field, prefix, value) in [
            (
                Entry::F_NAME,
                Scalar::Str("a".into()),
                Scalar::Str("abc".into()),
            ),
            (
                Entry::F_RAW,
                Scalar::Bytes(vec![1]),
                Scalar::Bytes(vec![1, 2]),
            ),
        ] {
            let stats = FakeStats {
                rows: 1,
                cols: HashMap::from([(
                    field.0 as usize,
                    ColumnStats {
                        row_count: 1,
                        null_count: Some(0),
                        min: Some(prefix.clone()),
                        max: Some(prefix),
                        exact_bounds: false,
                    },
                )]),
            };
            assert!(eval_eq(Entry::schema(), field, &value, false, &stats));
            assert!(eval_cmp(Entry::schema(), field, CmpOp::Ge, &value, &stats));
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
        let plan = Product::plan().query(|p| p.price > 500).select(|p| p.id);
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
        count_tpl.demand = crate::TerminalDemand::Count;
        let count_cp = plan_columnar(&count_tpl);
        assert!(count_cp.relations[0].demanded_columns.is_empty());
    }

    #[test]
    fn row_group_pruning_preserves_fallible_predicates_and_enum_ordinal_semantics() {
        // Fallible conjunct first: MUST NOT prune.
        let fallible_first = Product::plan().query(|p| (p.price / 2) > 10 && p.id == 5);
        let (tpl, _) = lower_to_physical(None, &fallible_first, Fetch::All).unwrap();
        let cp = plan_columnar(&tpl);
        assert!(cp.relations[0].access.is_none());

        // Infallible conjunct first, fallible second: safe to prune on leading infallible conjunct!
        let guard_first = Product::plan().query(|p| p.id == 5 && (p.price / 2) > 10);
        let (tpl, params) = lower_to_physical(None, &guard_first, Fetch::All).unwrap();
        let cp = plan_columnar(&tpl);
        let filter = cp.relations[0].access.as_ref().expect("prunable prefix");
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
        assert!(cp.relations[0].access.is_none());

        // Enum equality CAN prune using string bounds.
        let enum_eq = Product::plan().query(|p| p.tier == Tier::Vip);
        let (tpl, params) = lower_to_physical(None, &enum_eq, Fetch::All).unwrap();
        let cp = plan_columnar(&tpl);
        let filter = cp.relations[0].access.as_ref().expect("enum eq prunable");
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
    fn negating_an_ordered_comparison_with_a_null_parameter_keeps_every_row() {
        // Raw Not is legal even when the frontend usually simplifies it.
        let schema = Product::schema();
        let mut arena = crate::plan::PlanArena::for_schema(schema);
        let price = arena.intern(ExprNode::Field(FieldId(col_index(schema, "price") as u16)));
        let null = arena.bind_param(Scalar::Null);
        let cmp = arena.intern(ExprNode::Cmp(CmpOp::Lt, null, price));
        let root = arena.intern(ExprNode::Not(cmp));
        let stats = FakeStats {
            rows: 1,
            cols: HashMap::new(),
        };
        let filter = extract_row_group_filter(schema, arena.nodes(), root);
        assert!(filter.is_none_or(|f| f.may_match(schema, arena.params(), &stats)));
    }

    #[test]
    fn pruning_needs_every_disjunct_including_after_negation() {
        let schema = Product::schema();
        let mut arena = crate::plan::PlanArena::for_schema(schema);
        let id = arena.intern(ExprNode::Field(FieldId(col_index(schema, "id") as u16)));
        let tenant = arena.intern(ExprNode::Field(FieldId(
            col_index(schema, "tenant_id") as u16
        )));
        let zero = arena.bind_param(Scalar::U64(0));
        let usable = arena.intern(ExprNode::Cmp(CmpOp::Lt, zero, id));
        let pair = arena.intern(ExprNode::Cmp(CmpOp::Eq, id, tenant));
        let either = arena.intern(ExprNode::Or(vec![usable, pair]));
        let both = arena.intern(ExprNode::And(vec![usable, pair]));
        let neither = arena.intern(ExprNode::Not(either));
        let not_both = arena.intern(ExprNode::Not(both));
        let extract = |root| extract_row_group_filter(schema, arena.nodes(), root);
        assert_eq!(extract(either), None);
        assert_eq!(extract(not_both), None);
        assert!(matches!(
            extract(both),
            Some(RowGroupFilter::Cmp { op: CmpOp::Gt, .. })
        ));
        assert!(matches!(
            extract(neither),
            Some(RowGroupFilter::Cmp { op: CmpOp::Le, .. })
        ));
    }

    #[test]
    fn nullable_negated_comparison_and_two_valued_nulls_are_sound() {
        // `!(discount < 10)` on nullable column is true for NULL rows -> must not prune an all-null block.
        #[allow(clippy::neg_cmp_op_on_partial_ord)]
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
        if let Some(f) = &cp.relations[0].access {
            assert!(f.may_match(Product::schema(), &params, &all_null));
        }

        // `discount == None` skips a block with 0 nulls and keeps a block with >=1 null.
        let eq_none = Product::plan().query(|p| p.discount == None);
        let (tpl, params) = lower_to_physical(None, &eq_none, Fetch::All).unwrap();
        let cp = plan_columnar(&tpl);
        let f = cp.relations[0].access.as_ref().expect("eq None prunable");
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

        // A raw nullable comparison retains its two-valued meaning in either direction.
        let schema = Product::schema();
        let mut arena = crate::plan::PlanArena::for_schema(schema);
        let field = arena.intern(ExprNode::Field(FieldId(disc_col as u16)));
        let null = arena.bind_param(Scalar::Null);
        for (l, r) in [(field, null), (null, field)] {
            for (node, matches_null) in [
                (ExprNode::EqNullable(l, r), true),
                (ExprNode::NeNullable(l, r), false),
            ] {
                let root = arena.intern(node);
                let neg = arena.intern(ExprNode::Not(root));
                for (id, hit) in [(root, matches_null), (neg, !matches_null)] {
                    let f = extract_row_group_filter(schema, arena.nodes(), id).unwrap();
                    assert_eq!(f.may_match(schema, arena.params(), &all_null), hit);
                    assert_eq!(f.may_match(schema, arena.params(), &no_nulls), !hit);
                }
            }
        }
    }
    #[test]
    fn dataset_notes_have_fixed_precedence_independent_of_declaration_order() {
        use linqr::entity::Note;
        const GENERIC: Note = Note {
            owner: "columnar",
            key: "dataset",
            value: "general",
        };
        const PARQUET: Note = Note {
            owner: "parquet",
            key: "dataset",
            value: "specific",
        };
        const TABLE: Note = Note {
            owner: "relational",
            key: "table",
            value: "legacy",
        };
        let name = |notes| {
            dataset_name(&Schema {
                entity: "UserAccount",
                columns: vec![],
                key: &[],
                notes,
            })
        };
        assert_eq!(name(&[GENERIC, PARQUET, TABLE]), "general");
        assert_eq!(name(&[TABLE, PARQUET, GENERIC]), "general");
        assert_eq!(name(&[TABLE, PARQUET]), "specific");
        assert_eq!(name(&[TABLE]), "legacy");
        assert_eq!(name(&[]), "user_accounts");
    }
}
