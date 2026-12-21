//! Static SQL index advisor (`S6`) synthesizing B-tree, covering, and partial indexes from
//! LinqR [`Plan`], [`Filter`](linqr::Filter), and [`Question`](linqr::Question)
//! specifications using classic **ESR** (**Equality, Sort, Range**) ordering.

use crate::sql::chunks::quote_ident;
use crate::sql::{column_name, table_name};
use linqr::entity::Schema;
use linqr::ir::{
    CmpOp, ExprId, ExprNode, FieldId, LogicalPlan, LogicalStage, Plan, PlanArena, Scalar, SortDir,
    ValueKind,
};
use linqr::Queryable;
use std::collections::{BTreeMap, BTreeSet};

/// Target SQL dialect for DDL generation and dialect-specific features (such as `INCLUDE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexDialect {
    Postgres,
    Sqlite,
}

/// Recommended B-tree index synthesized from one or more observed LinqR query plans.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexAdvice {
    pub table: String,
    pub index_name: String,
    pub columns: Vec<(String, SortDir)>,
    pub include: Vec<String>,
    pub partial_where: Option<String>,
    pub ddl: String,
    pub reason: String,
}

/// Classification of non-indexable or suboptimal query patterns detected during analysis.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WarningKind {
    LeadingWildcardScan,
    ExpressionFilter,
    ExpressionSort,
    UnindexedJoinKey,
}

/// Actionable warning emitted when a predicate, sort, or join cannot be served by a plain B-tree
/// index or lacks a declared key index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexWarning {
    pub table: String,
    pub kind: WarningKind,
    pub message: String,
}

/// Combined index recommendations and scan warnings produced by [`IndexAdvisor::finish`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdviceReport {
    pub indexes: Vec<IndexAdvice>,
    pub warnings: Vec<IndexWarning>,
}

#[derive(Clone, Debug)]
struct CandidateIndex {
    table: String,
    columns: Vec<(String, SortDir)>,
    include: Vec<String>,
    partial_where: Option<String>,
    reason: String,
    from_join_key: bool,
}

/// Accumulates LinqR queries, filters, permits, and join keys to synthesize a deduplicated set of
/// SQL `CREATE INDEX` recommendations.
pub struct IndexAdvisor {
    dialect: IndexDialect,
    candidates: Vec<CandidateIndex>,
    vector_indexes: Vec<(String, String, linqr::VectorMetric)>,
    join_keys: Vec<(String, String)>,
    warnings: Vec<IndexWarning>,
}

impl IndexAdvisor {
    /// Creates a new advisor targeting `dialect`.
    pub fn new(dialect: IndexDialect) -> Self {
        Self {
            dialect,
            candidates: Vec::new(),
            vector_indexes: Vec::new(),
            join_keys: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// Inspects a raw [`LogicalPlan`] and records its index candidates and warnings.
    pub fn observe_logical<T: Queryable>(&mut self, plan: &LogicalPlan<T>) -> &mut Self {
        if plan.capture_error().is_some() {
            return self;
        }
        let schema = T::schema();
        let table = table_name(schema);
        let arena = plan.arena();

        let mut collector = PlanCollector {
            dialect: self.dialect,
            schema,
            table: &table,
            arena,
            equality: Vec::new(),
            bool_flags: Vec::new(),
            sort: Vec::new(),
            range: Vec::new(),
            projected: Vec::new(),
            vector_sorts: Vec::new(),
            warnings: &mut self.warnings,
        };

        let mut seen_group = false;
        for stage in plan.stages() {
            if seen_group {
                continue;
            }
            match stage {
                LogicalStage::Filter(expr) => collector.visit_filter(*expr),
                LogicalStage::Sort(_) => {}
                LogicalStage::Group(spec) => {
                    for &key_expr in &spec.keys {
                        collector.visit_sort_expr(key_expr, SortDir::Asc);
                    }
                    for op in spec.aggregates() {
                        if let Some(expr) = op.expr() {
                            collector.collect_fields(expr);
                        }
                    }
                    seen_group = true;
                }
                LogicalStage::Skip(_) | LogicalStage::Take(_) => {}
            }
        }

        if !seen_group {
            for key in plan.effective_order(linqr::ir::OrderState::UnorderedBag).keys {
                collector.visit_sort_expr(key.expr, key.dir);
            }
            for &expr in plan.projections() {
                collector.collect_fields(expr);
            }
        }

        for (fid, metric) in &collector.vector_sorts {
            let entry = (table.clone(), column_name(schema.col(*fid)), *metric);
            if !self.vector_indexes.contains(&entry) {
                self.vector_indexes.push(entry);
            }
        }
        if let Some(candidate) = collector.into_candidate() {
            self.candidates.push(candidate);
        }
        self
    }

    /// Inspects any [`Plan<T, Out, M>`].
    pub fn observe_plan<T: Queryable, Out, M>(&mut self, plan: &Plan<T, Out, M>) -> &mut Self {
        self.observe_logical(plan)
    }

    /// Inspects a detached [`Question`](linqr::Question).
    pub fn observe_question<T: Queryable, K>(&mut self, question: &linqr::Question<T, K>) -> &mut Self {
        self.observe_logical(question.plan())
    }

    /// Inspects a reusable [`Filter`](linqr::Filter).
    pub fn observe_filter<T: Queryable>(&mut self, filter: &linqr::Filter<T>) -> &mut Self {
        self.observe_logical(filter)
    }

    /// Records a join/foreign-key column on `T`. Non-primary join keys receive an index
    /// recommendation (and an [`WarningKind::UnindexedJoinKey`] warning if no observed query
    /// already places that column first).
    pub fn observe_join_key<T: Queryable>(&mut self, field: FieldId) -> &mut Self {
        if T::KEY.first() == Some(&field) {
            return self;
        }
        let schema = T::schema();
        let Some(col_def) = schema.columns.get(usize::from(field.0)) else {
            return self;
        };
        let table = table_name(schema);
        let col = column_name(col_def);
        self.join_keys.push((table.clone(), col.clone()));
        self.candidates.push(CandidateIndex {
            table,
            columns: vec![(col.clone(), SortDir::Asc)],
            include: Vec::new(),
            partial_where: None,
            reason: format!("join key on {col}"),
            from_join_key: true,
        });
        self
    }

    /// Deduplicates prefix-redundant indexes across tables and builds final SQL DDL statements.
    pub fn finish(mut self) -> AdviceReport {
        // Check join keys that are not already covered as the leading column of a query index.
        for (table, col) in &self.join_keys {
            let covered_by_query = self.candidates.iter().any(|c| {
                !c.from_join_key
                    && c.table == *table
                    && c.partial_where.is_none()
                    && c.columns.first().is_some_and(|(lead, _)| lead == col)
            });
            if !covered_by_query {
                self.warnings.push(IndexWarning {
                    table: table.clone(),
                    kind: WarningKind::UnindexedJoinKey,
                    message: format!(
                        "join key `{col}` on `{table}` is not the primary key; ensure an index covers it"
                    ),
                });
            }
        }

        // Group candidates by (table, partial_where) and remove prefix-redundant entries.
        let mut by_partition: BTreeMap<(String, Option<String>), Vec<CandidateIndex>> =
            BTreeMap::new();
        for cand in self.candidates {
            by_partition
                .entry((cand.table.clone(), cand.partial_where.clone()))
                .or_default()
                .push(cand);
        }

        let mut final_candidates: Vec<CandidateIndex> = Vec::new();
        for ((_table, _partial), mut group) in by_partition {
            // Sort longest key lists first so prefixes naturally fold into the more specific index.
            group.sort_by(|a, b| {
                b.columns
                    .len()
                    .cmp(&a.columns.len())
                    .then_with(|| a.columns.cmp(&b.columns))
            });

            let mut kept: Vec<CandidateIndex> = Vec::new();
            for cand in group {
                if let Some(superset) = kept.iter_mut().find(|k| is_prefix(&cand.columns, &k.columns))
                {
                    merge_includes(self.dialect, superset, &cand.include);
                    if superset.from_join_key && !cand.from_join_key {
                        superset.from_join_key = false;
                        superset.reason = cand.reason;
                    }
                } else {
                    kept.push(cand);
                }
            }
            final_candidates.extend(kept);
        }

        let mut used_names: BTreeSet<(String, String)> = BTreeSet::new();
        let mut indexes = Vec::with_capacity(final_candidates.len());
        for cand in final_candidates {
            let mut index_name = build_index_name(&cand.table, &cand.columns);
            if !used_names.insert((cand.table.clone(), index_name.clone())) {
                let mut suffix = 1usize;
                loop {
                    let candidate_name = if cand.partial_where.is_some() && suffix == 1 {
                        format!("{index_name}_partial")
                    } else {
                        format!("{index_name}_p{suffix}")
                    };
                    if used_names.insert((cand.table.clone(), candidate_name.clone())) {
                        index_name = candidate_name;
                        break;
                    }
                    suffix += 1;
                }
            }
            let ddl = build_ddl(
                self.dialect,
                &cand.table,
                &index_name,
                &cand.columns,
                &cand.include,
                cand.partial_where.as_deref(),
            );
            indexes.push(IndexAdvice {
                table: cand.table,
                index_name,
                columns: cand.columns,
                include: cand.include,
                partial_where: cand.partial_where,
                ddl,
                reason: cand.reason,
            });
        }

        for (table, col, metric) in self.vector_indexes {
            let (suffix, opclass, label) = match metric {
                linqr::VectorMetric::L2 => ("l2", "vector_l2_ops", "L2 distance"),
                linqr::VectorMetric::Cosine => ("cosine", "vector_cosine_ops", "cosine distance"),
                linqr::VectorMetric::InnerProduct => {
                    ("ip", "vector_ip_ops", "inner product")
                }
            };
            let index_name = format!("idx_{table}_{col}_hnsw_{suffix}");
            if used_names.insert((table.clone(), index_name.clone())) {
                let ddl = format!(
                    "CREATE INDEX IF NOT EXISTS {} ON {} USING hnsw ({} {opclass})",
                    quote_ident(&index_name),
                    quote_ident(&table),
                    quote_ident(&col),
                );
                indexes.push(IndexAdvice {
                    table,
                    index_name,
                    columns: vec![(col.clone(), SortDir::Asc)],
                    include: Vec::new(),
                    partial_where: None,
                    ddl,
                    reason: format!("pgvector HNSW index for {label} on {col}"),
                });
            }
        }

        indexes.sort_by(|a, b| a.table.cmp(&b.table).then_with(|| a.index_name.cmp(&b.index_name)));

        let mut warnings = Vec::with_capacity(self.warnings.len());
        for w in self.warnings {
            if !warnings.contains(&w) {
                warnings.push(w);
            }
        }

        AdviceReport { indexes, warnings }
    }
}

/// Convenience helper advising indexes for a collection of [`LogicalPlan`]s over `T`.
pub fn advise_indexes<'a, T: Queryable>(
    dialect: IndexDialect,
    plans: impl IntoIterator<Item = &'a LogicalPlan<T>>,
) -> AdviceReport {
    let mut advisor = IndexAdvisor::new(dialect);
    for plan in plans {
        advisor.observe_logical(plan);
    }
    advisor.finish()
}

struct PlanCollector<'a> {
    dialect: IndexDialect,
    schema: &'static Schema,
    table: &'a str,
    arena: &'a PlanArena,
    equality: Vec<FieldId>,
    bool_flags: Vec<(FieldId, bool)>,
    sort: Vec<(FieldId, SortDir)>,
    range: Vec<FieldId>,
    projected: Vec<FieldId>,
    vector_sorts: Vec<(FieldId, linqr::VectorMetric)>,
    warnings: &'a mut Vec<IndexWarning>,
}

impl<'a> PlanCollector<'a> {
    fn col_name(&self, fid: FieldId) -> String {
        column_name(self.schema.col(fid))
    }

    fn field_list(&self, expr: ExprId) -> Vec<FieldId> {
        let mut fields = Vec::new();
        self.arena.visit_fields(expr, &mut |fid| {
            if !fields.contains(&fid) {
                fields.push(fid);
            }
        });
        fields
    }

    fn field_names_csv(&self, fields: &[FieldId]) -> String {
        fields
            .iter()
            .map(|&f| self.col_name(f))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn collect_fields(&mut self, expr: ExprId) {
        self.arena.visit_fields(expr, &mut |fid| {
            if !self.projected.contains(&fid) {
                self.projected.push(fid);
            }
        });
    }

    fn bool_constant(&self, expr: ExprId) -> Option<bool> {
        match self.arena.node(expr) {
            ExprNode::Param(pid) => match self.arena.param(*pid) {
                Scalar::Bool(b) => Some(*b),
                _ => None,
            },
            ExprNode::ConstBool(b) => Some(*b),
            _ => None,
        }
    }

    fn is_non_null_bool_field(&self, fid: FieldId) -> bool {
        let vt = self.schema.col(fid).value_type();
        vt.kind == ValueKind::Bool && !vt.nullable
    }

    fn warn(&mut self, kind: WarningKind, message: String) {
        self.warnings.push(IndexWarning {
            table: self.table.to_owned(),
            kind,
            message,
        });
    }

    fn warn_expr_filter(&mut self, expr: ExprId) {
        let fields = self.field_list(expr);
        if !fields.is_empty() {
            let cols = self.field_names_csv(&fields);
            self.warn(
                WarningKind::ExpressionFilter,
                format!(
                    "expression filter on `{cols}` in `{}` cannot use a plain column B-tree index",
                    self.table
                ),
            );
        }
    }

    fn visit_filter(&mut self, expr: ExprId) {
        match self.arena.node(expr) {
            ExprNode::ConstBool(_) | ExprNode::Param(_) | ExprNode::GroupSlot { .. } => {}
            ExprNode::And(items) => {
                for &child in items {
                    self.visit_filter(child);
                }
            }
            ExprNode::Or(items) => {
                for &child in items {
                    self.scan_warnings_only(child);
                }
            }
            ExprNode::Field(fid) => {
                if self.is_non_null_bool_field(*fid) {
                    self.bool_flags.push((*fid, true));
                } else {
                    self.equality.push(*fid);
                }
            }
            ExprNode::Not(inner) => match self.arena.node(*inner) {
                ExprNode::Field(fid) if self.is_non_null_bool_field(*fid) => {
                    self.bool_flags.push((*fid, false));
                }
                _ => self.scan_warnings_only(*inner),
            },
            ExprNode::Cmp(op, l, r) => {
                let pair = match (self.arena.node(*l), self.arena.node(*r)) {
                    (ExprNode::Field(f), _) if self.bool_constant(*r).is_some() => {
                        Some((*f, *op, *r, false))
                    }
                    (_, ExprNode::Field(f)) if self.bool_constant(*l).is_some() => {
                        Some((*f, *op, *l, true))
                    }
                    (ExprNode::Field(f), ExprNode::Param(_)) => Some((*f, *op, *r, false)),
                    (ExprNode::Param(_), ExprNode::Field(f)) => Some((*f, *op, *l, true)),
                    _ => None,
                };
                if let Some((fid, op, other, flipped)) = pair {
                    let effective_op = if flipped { flip_cmp(op) } else { op };
                    match effective_op {
                        CmpOp::Eq => {
                            if self.is_non_null_bool_field(fid) {
                                if let Some(b) = self.bool_constant(other) {
                                    self.bool_flags.push((fid, b));
                                    return;
                                }
                            }
                            self.equality.push(fid);
                        }
                        CmpOp::Ne => {
                            if self.is_non_null_bool_field(fid) {
                                if let Some(b) = self.bool_constant(other) {
                                    self.bool_flags.push((fid, !b));
                                }
                            }
                        }
                        CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge => {
                            self.range.push(fid);
                        }
                    }
                } else if !matches!(
                    (self.arena.node(*l), self.arena.node(*r)),
                    (ExprNode::Field(_), ExprNode::Field(_))
                ) {
                    self.warn_expr_filter(expr);
                }
            }
            ExprNode::EqNullable(l, r) => {
                if let (ExprNode::Field(f), ExprNode::Param(_))
                | (ExprNode::Param(_), ExprNode::Field(f)) =
                    (self.arena.node(*l), self.arena.node(*r))
                {
                    self.equality.push(*f);
                } else if !matches!(
                    (self.arena.node(*l), self.arena.node(*r)),
                    (ExprNode::Field(_), ExprNode::Field(_))
                ) {
                    self.warn_expr_filter(expr);
                }
            }
            ExprNode::NeNullable(..) => {}
            ExprNode::InSet(inner, _) | ExprNode::IsNull(inner) => {
                if let ExprNode::Field(fid) = self.arena.node(*inner) {
                    self.equality.push(*fid);
                } else {
                    self.warn_expr_filter(*inner);
                }
            }
            ExprNode::IsNotNull(_) => {}
            ExprNode::StartsWith(inner, _) => {
                if let ExprNode::Field(fid) = self.arena.node(*inner) {
                    self.range.push(*fid);
                } else {
                    self.warn_expr_filter(*inner);
                }
            }
            ExprNode::Contains(inner, _)
            | ExprNode::EndsWith(inner, _)
            | ExprNode::Matches(inner, _, _) => {
                let fields = self.field_list(*inner);
                if !fields.is_empty() {
                    let cols = self.field_names_csv(&fields);
                    self.warn(
                        WarningKind::LeadingWildcardScan,
                        format!(
                            "leading-wildcard or pattern predicate on `{cols}` in `{}` requires a scan (not served by a standard B-tree index)",
                            self.table
                        ),
                    );
                }
            }
            _ => self.warn_expr_filter(expr),
        }
    }

    fn scan_warnings_only(&mut self, expr: ExprId) {
        match self.arena.node(expr) {
            ExprNode::And(items) | ExprNode::Or(items) => {
                for &child in items {
                    self.scan_warnings_only(child);
                }
            }
            ExprNode::Not(inner) => self.scan_warnings_only(*inner),
            ExprNode::Contains(inner, _)
            | ExprNode::EndsWith(inner, _)
            | ExprNode::Matches(inner, _, _) => {
                let fields = self.field_list(*inner);
                if !fields.is_empty() {
                    let cols = self.field_names_csv(&fields);
                    self.warn(
                        WarningKind::LeadingWildcardScan,
                        format!(
                            "leading-wildcard or pattern predicate on `{cols}` in `{}` requires a scan (not served by a standard B-tree index)",
                            self.table
                        ),
                    );
                }
            }
            ExprNode::Cmp(_, l, r) | ExprNode::EqNullable(l, r) | ExprNode::NeNullable(l, r) => {
                if !matches!(self.arena.node(*l), ExprNode::Field(_) | ExprNode::Param(_))
                    || !matches!(self.arena.node(*r), ExprNode::Field(_) | ExprNode::Param(_))
                {
                    self.warn_expr_filter(expr);
                }
            }
            ExprNode::InSet(inner, _)
            | ExprNode::IsNull(inner)
            | ExprNode::IsNotNull(inner)
            | ExprNode::StartsWith(inner, _) => {
                if !matches!(self.arena.node(*inner), ExprNode::Field(_)) {
                    self.warn_expr_filter(*inner);
                }
            }
            ExprNode::ConstBool(_) | ExprNode::Field(_) | ExprNode::Param(_) | ExprNode::GroupSlot { .. } => {}
            _ => self.warn_expr_filter(expr),
        }
    }

    fn visit_sort_expr(&mut self, expr: ExprId, dir: SortDir) {
        match self.arena.node(expr) {
            ExprNode::Field(fid) => self.sort.push((*fid, dir)),
            ExprNode::GroupSlot { .. } => {}
            ExprNode::VectorDistance { metric, lhs, rhs }
                if self.dialect == IndexDialect::Postgres =>
            {
                let vec_field = match (self.arena.node(*lhs), self.arena.node(*rhs)) {
                    (ExprNode::Field(fid), ExprNode::Param(_))
                    | (ExprNode::Param(_), ExprNode::Field(fid)) => Some(*fid),
                    _ => None,
                };
                if let Some(fid) = vec_field {
                    self.vector_sorts.push((fid, *metric));
                } else {
                    let fields = self.field_list(expr);
                    if !fields.is_empty() {
                        let cols = self.field_names_csv(&fields);
                        self.warn(
                            WarningKind::ExpressionSort,
                            format!(
                                "expression sort/group key on `{cols}` in `{}` cannot use a plain column B-tree index",
                                self.table
                            ),
                        );
                    }
                }
            }
            _ => {
                let fields = self.field_list(expr);
                if !fields.is_empty() {
                    let cols = self.field_names_csv(&fields);
                    self.warn(
                        WarningKind::ExpressionSort,
                        format!(
                            "expression sort/group key on `{cols}` in `{}` cannot use a plain column B-tree index",
                            self.table
                        ),
                    );
                }
            }
        }
    }

    fn into_candidate(mut self) -> Option<CandidateIndex> {
        let has_non_flag_keys =
            !self.equality.is_empty() || !self.sort.is_empty() || !self.range.is_empty();
        let bool_conflicts_with_sort_or_range = self.bool_flags.iter().any(|(fid, _)| {
            self.sort.iter().any(|(sf, _)| sf == fid) || self.range.contains(fid)
        });

        let partial_where = if has_non_flag_keys
            && !self.bool_flags.is_empty()
            && !bool_conflicts_with_sort_or_range
        {
            let mut preds = Vec::new();
            let mut seen_flags = BTreeSet::new();
            for &(fid, expected) in &self.bool_flags {
                if seen_flags.insert((fid, expected)) {
                    let col = quote_ident(&self.col_name(fid));
                    let lit = match (self.dialect, expected) {
                        (IndexDialect::Postgres, true) => "TRUE",
                        (IndexDialect::Postgres, false) => "FALSE",
                        (IndexDialect::Sqlite, true) => "1",
                        (IndexDialect::Sqlite, false) => "0",
                    };
                    preds.push(format!("{col} = {lit}"));
                }
            }
            Some(preds.join(" AND "))
        } else {
            for (fid, _) in self.bool_flags.drain(..) {
                self.equality.push(fid);
            }
            None
        };

        // Assemble ESR order: Equality (Asc), Sort (dir), Range (Asc), deduplicated by FieldId.
        let mut seen_fields: Vec<FieldId> = Vec::new();
        let mut key_columns: Vec<(String, SortDir)> = Vec::new();
        let mut reason_parts: Vec<String> = Vec::new();

        let mut eq_names = Vec::new();
        for &fid in &self.equality {
            if !seen_fields.contains(&fid) {
                seen_fields.push(fid);
                let col = self.col_name(fid);
                eq_names.push(col.clone());
                key_columns.push((col, SortDir::Asc));
            }
        }
        if !eq_names.is_empty() {
            reason_parts.push(format!("equality on {}", eq_names.join(", ")));
        }

        let mut sort_names = Vec::new();
        for &(fid, dir) in &self.sort {
            if !seen_fields.contains(&fid) {
                seen_fields.push(fid);
                let col = self.col_name(fid);
                sort_names.push(match dir {
                    SortDir::Asc => col.clone(),
                    SortDir::Desc => format!("{col} DESC"),
                });
                key_columns.push((col, dir));
            }
        }
        if !sort_names.is_empty() {
            reason_parts.push(format!("sort on {}", sort_names.join(", ")));
        }

        let mut range_names = Vec::new();
        for &fid in &self.range {
            if !seen_fields.contains(&fid) {
                seen_fields.push(fid);
                let col = self.col_name(fid);
                range_names.push(col.clone());
                key_columns.push((col, SortDir::Asc));
            }
        }
        if !range_names.is_empty() {
            reason_parts.push(format!("range on {}", range_names.join(", ")));
        }

        if key_columns.is_empty() {
            return None;
        }

        // Drop indices that cover only the entity's primary key.
        if partial_where.is_none()
            && seen_fields.len() == 1
            && self.schema.key.first() == Some(&seen_fields[0])
        {
            return None;
        }

        let include = if self.dialect == IndexDialect::Postgres {
            let mut extra = Vec::new();
            for &fid in &self.projected {
                if !seen_fields.contains(&fid) {
                    let col = self.col_name(fid);
                    if !extra.contains(&col) {
                        extra.push(col);
                    }
                }
            }
            if (1..=4).contains(&extra.len()) {
                reason_parts.push(format!("covering {}", extra.join(", ")));
                extra
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        if let Some(where_sql) = &partial_where {
            reason_parts.push(format!("partial ({where_sql})"));
        }

        Some(CandidateIndex {
            table: self.table.to_owned(),
            columns: key_columns,
            include,
            partial_where,
            reason: reason_parts.join("; "),
            from_join_key: false,
        })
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

fn is_prefix(prefix: &[(String, SortDir)], full: &[(String, SortDir)]) -> bool {
    prefix.len() <= full.len() && full[..prefix.len()] == prefix[..]
}

fn merge_includes(dialect: IndexDialect, dst: &mut CandidateIndex, extra: &[String]) {
    if dialect != IndexDialect::Postgres {
        return;
    }
    for col in extra {
        if dst.include.len() >= 4 {
            break;
        }
        if !dst.columns.iter().any(|(k, _)| k == col) && !dst.include.contains(col) {
            dst.include.push(col.clone());
        }
    }
}

fn build_index_name(table: &str, columns: &[(String, SortDir)]) -> String {
    let mut name = format!("idx_{table}");
    for (col, dir) in columns {
        name.push('_');
        name.push_str(col);
        if *dir == SortDir::Desc {
            name.push_str("_desc");
        }
    }
    name
}

fn build_ddl(
    dialect: IndexDialect,
    table: &str,
    index_name: &str,
    columns: &[(String, SortDir)],
    include: &[String],
    partial_where: Option<&str>,
) -> String {
    let mut ddl = format!(
        "CREATE INDEX IF NOT EXISTS {} ON {} (",
        quote_ident(index_name),
        quote_ident(table),
    );
    for (i, (col, dir)) in columns.iter().enumerate() {
        if i > 0 {
            ddl.push_str(", ");
        }
        ddl.push_str(&quote_ident(col));
        if *dir == SortDir::Desc {
            ddl.push_str(" DESC");
        }
    }
    ddl.push(')');
    if dialect == IndexDialect::Postgres && !include.is_empty() {
        ddl.push_str(" INCLUDE (");
        for (i, col) in include.iter().enumerate() {
            if i > 0 {
                ddl.push_str(", ");
            }
            ddl.push_str(&quote_ident(col));
        }
        ddl.push(')');
    }
    if let Some(where_sql) = partial_where {
        ddl.push_str(" WHERE ");
        ddl.push_str(where_sql);
    }
    ddl
}

#[cfg(test)]
mod tests {
    use super::*;
    use linqr::prelude::*;

    #[derive(Queryable)]
    struct Order {
        id: u64,
        tenant_id: u64,
        status: String,
        created_at: i64,
        total_cents: i64,
        archived: bool,
        note: String,
    }

    #[test]
    fn esr_ordering_places_equality_then_sort_then_range() {
        let plan = Order::plan()
            .query(|o| o.created_at >= 100 && o.tenant_id == 42 && o.status == "open")
            .order_by(|o| o.total_cents.desc());

        let report = advise_indexes(IndexDialect::Postgres, [&*plan]);
        assert!(report.warnings.is_empty());
        assert_eq!(report.indexes.len(), 1);
        let idx = &report.indexes[0];
        assert_eq!(idx.table, "orders");
        assert_eq!(
            idx.columns,
            vec![
                ("tenant_id".to_owned(), SortDir::Asc),
                ("status".to_owned(), SortDir::Asc),
                ("total_cents".to_owned(), SortDir::Desc),
                ("created_at".to_owned(), SortDir::Asc),
            ]
        );
        assert_eq!(
            idx.ddl,
            r#"CREATE INDEX IF NOT EXISTS "idx_orders_tenant_id_status_total_cents_desc_created_at" ON "orders" ("tenant_id", "status", "total_cents" DESC, "created_at")"#
        );
    }

    #[test]
    fn postgres_emits_covering_include_while_sqlite_omits_it() {
        let plan = Order::plan()
            .query(|o| o.tenant_id == 7)
            .select(|o| (o.status, o.total_cents));

        let pg = advise_indexes(IndexDialect::Postgres, [&*plan]);
        assert_eq!(pg.indexes.len(), 1);
        assert_eq!(pg.indexes[0].include, vec!["status", "total_cents"]);
        assert_eq!(
            pg.indexes[0].ddl,
            r#"CREATE INDEX IF NOT EXISTS "idx_orders_tenant_id" ON "orders" ("tenant_id") INCLUDE ("status", "total_cents")"#
        );

        let sqlite = advise_indexes(IndexDialect::Sqlite, [&*plan]);
        assert_eq!(sqlite.indexes.len(), 1);
        assert!(sqlite.indexes[0].include.is_empty());
        assert_eq!(
            sqlite.indexes[0].ddl,
            r#"CREATE INDEX IF NOT EXISTS "idx_orders_tenant_id" ON "orders" ("tenant_id")"#
        );
    }

    #[test]
    fn later_sorts_are_primary_in_the_advised_index() {
        let plan = Order::plan().order_by(|o| o.created_at).order_by(|o| o.total_cents.desc());
        let report = advise_indexes(IndexDialect::Postgres, [&*plan]);
        assert_eq!(report.indexes[0].columns, [
            ("total_cents".to_owned(), SortDir::Desc),
            ("created_at".to_owned(), SortDir::Asc),
        ]);
    }

    #[test]
    fn skips_primary_key_only_index() {
        let pk_only = Order::plan().query(|o| o.id == 1);
        let report = advise_indexes(IndexDialect::Postgres, [&*pk_only]);
        assert!(report.indexes.is_empty());
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn deduplicates_prefix_redundant_indexes_and_merges_includes() {
        let narrow = Order::plan()
            .query(|o| o.tenant_id == 1)
            .select(|o| o.status);
        let wider = Order::plan()
            .query(|o| o.tenant_id == 1)
            .order_by(|o| o.created_at.desc())
            .select(|o| o.total_cents);

        let report = advise_indexes(IndexDialect::Postgres, [&*narrow, &*wider]);
        assert_eq!(report.indexes.len(), 1);
        let idx = &report.indexes[0];
        assert_eq!(
            idx.columns,
            vec![
                ("tenant_id".to_owned(), SortDir::Asc),
                ("created_at".to_owned(), SortDir::Desc),
            ]
        );
        assert_eq!(idx.include, vec!["total_cents", "status"]);
    }

    #[test]
    fn warns_on_leading_wildcard_and_expression_filter_and_sort() {
        let contains_plan = Order::plan().query(|o| o.note.contains("urgent"));
        let expr_filter = Order::plan().query(q!(|o| o.status.to_lowercase() == "open"));
        let expr_sort = Order::plan().order_by(q!(|o| o.note.len().asc()));

        let mut advisor = IndexAdvisor::new(IndexDialect::Postgres);
        advisor
            .observe_plan(&contains_plan)
            .observe_plan(&expr_filter)
            .observe_plan(&expr_sort);
        let report = advisor.finish();

        assert!(report.indexes.is_empty());
        assert_eq!(report.warnings.len(), 3);
        assert_eq!(report.warnings[0].kind, WarningKind::LeadingWildcardScan);
        assert!(report.warnings[0].message.contains("note"));
        assert_eq!(report.warnings[1].kind, WarningKind::ExpressionFilter);
        assert!(report.warnings[1].message.contains("status"));
        assert_eq!(report.warnings[2].kind, WarningKind::ExpressionSort);
        assert!(report.warnings[2].message.contains("note"));
    }

    #[test]
    fn observes_scope_question_filter_and_join_key() {
        let scope = Order::filter(|o| !o.archived);
        let question = Order::plan().query(|o| o.tenant_id == 9).count();
        let filter = Order::filter(|o| o.tenant_id == 9 && o.status == "paid");

        let mut advisor = IndexAdvisor::new(IndexDialect::Postgres);
        advisor
            .observe_filter(&scope)
            .observe_question(&question)
            .observe_filter(&filter)
            .observe_join_key::<Order>(FieldId(4)); // total_cents (not PK, not covered)

        let report = advisor.finish();
        assert_eq!(report.indexes.len(), 3);
        assert!(report
            .warnings
            .iter()
            .any(|w| w.kind == WarningKind::UnindexedJoinKey && w.message.contains("total_cents")));
    }

    #[test]
    fn advises_pgvector_hnsw_indexes_for_vector_distance_sorts() {
        #[derive(Queryable)]
        struct EmbeddingItem {
            id: u64,
            tenant_id: u64,
            embedding: linqr::Vector<3>,
        }
        let q = linqr::Vector::new([1.0, 0.0, 0.0]);
        let l2 = EmbeddingItem::plan()
            .query(|e| e.tenant_id == 7)
            .order_by(|e| (e.embedding.l2_distance(&q), e.id))
            .take(5);
        let cos = EmbeddingItem::plan()
            .order_by(|e| e.embedding.cosine_distance(&q))
            .take(5);
        let ip = EmbeddingItem::plan()
            .order_by(|e| e.embedding.inner_product(&q).desc())
            .take(5);

        let report = advise_indexes(IndexDialect::Postgres, [&*l2, &*cos, &*ip]);
        assert!(
            report.warnings.is_empty(),
            "expected no ExpressionSort warnings for pgvector HNSW sorts: {:?}",
            report.warnings
        );
        let ddls: Vec<&str> = report.indexes.iter().map(|i| i.ddl.as_str()).collect();
        assert!(ddls
            .iter()
            .any(|d| d.contains("USING hnsw (\"embedding\" vector_l2_ops)")));
        assert!(ddls
            .iter()
            .any(|d| d.contains("USING hnsw (\"embedding\" vector_cosine_ops)")));
        assert!(ddls
            .iter()
            .any(|d| d.contains("USING hnsw (\"embedding\" vector_ip_ops)")));
    }
}
