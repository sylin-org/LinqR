use super::*;
use crate::{
    ExprId, ExprNode, PhysicalOrdering, PhysicalWindow, PlanArena, ProjectionShape, QueryBlock,
    SortSpec, TypedNode,
};
use linqr::seam::{Budget, SEAM_IN_BATCH};

pub(super) struct Split {
    pub residual: PhysicalTemplate,
    pub fields: Vec<usize>,
    pub budget: Budget,
    reason: String,
}

impl Split {
    pub fn steps(&self, prefix: &PhysicalTemplate, limit: usize) -> Vec<PlanStep> {
        let block = &prefix.blocks[0];
        let stages = format!(
            "STORE_PREFIX filter={} order={} fields={}",
            block.filter.is_some(),
            block.local_order_len,
            self.fields.len()
        );
        let mut steps = vec![
            PlanStep::new(stages, StepKind::StorePrefix),
            PlanStep::new(
                format!("LOCAL_RESIDUAL max_candidates={limit} {}", self.reason),
                StepKind::LocalResidual,
            ),
        ];
        for block in crate::plan::blocks(&self.residual.groups, &self.residual.blocks) {
            if block.local_order_len > 0 {
                steps.push(PlanStep::new("LOCAL_SORT", StepKind::Sort));
            }
        }
        steps
    }
}

fn first(t: &mut PhysicalTemplate) -> &mut QueryBlock {
    &mut t
        .groups
        .first_mut()
        .map_or(&mut t.blocks, |g| &mut g.blocks)[0]
}

fn conjuncts(nodes: &[TypedNode], id: ExprId, out: &mut Vec<ExprId>) {
    if let ExprNode::And(items) = &nodes[usize::from(id.0)].op {
        for &item in items {
            conjuncts(nodes, item, out);
        }
    } else {
        out.push(id);
    }
}

fn conjunction(nodes: &mut Vec<TypedNode>, ids: Vec<ExprId>) -> Option<ExprId> {
    match ids.as_slice() {
        [] => None,
        [id] => Some(*id),
        _ => {
            let id = ExprId(nodes.len() as u16);
            nodes.push(TypedNode::conjunction(nodes, ids));
            Some(id)
        }
    }
}

// Copy only reachable nodes. Some compilers validate every node in their
// input, even if omitted from the result. Parameter slots remain global.
struct Prefix<'a> {
    source: &'a PhysicalTemplate,
    nodes: Vec<TypedNode>,
    mapped: Vec<Option<ExprId>>,
}

impl Prefix<'_> {
    fn import(&mut self, id: ExprId) -> ExprId {
        let i = usize::from(id.0);
        if let Some(mapped) = self.mapped[i] {
            return mapped;
        }
        let mut node = self.source.nodes[i].clone();
        node.op = node.op.map_ids(self, Self::import, |_, p| p);
        let result = ExprId(self.nodes.len() as u16);
        self.nodes.push(node);
        self.mapped[i] = Some(result);
        result
    }

    fn build(
        source: &PhysicalTemplate,
        pushed: &[ExprId],
        order: &[SortSpec],
        fields: &[usize],
    ) -> Result<PhysicalTemplate, StorageError> {
        let mut dest = Prefix {
            source,
            nodes: Vec::new(),
            mapped: vec![None; source.nodes.len()],
        };
        let mandatory_scope: Vec<_> = source
            .mandatory_scope
            .iter()
            .map(|&id| dest.import(id))
            .collect();
        let mut filters = mandatory_scope.clone();
        filters.extend(pushed.iter().map(|&id| dest.import(id)));
        let filter = conjunction(&mut dest.nodes, filters);
        let ordering = if order.is_empty() {
            PhysicalOrdering::Unordered
        } else {
            PhysicalOrdering::By(
                order
                    .iter()
                    .map(|key| SortSpec {
                        expr: dest.import(key.expr),
                        dir: key.dir,
                    })
                    .collect(),
            )
        };
        // A constant witnesses a zero-column candidate (e.g. a literal
        // reduction). It also keeps structural probes independent of demand.
        let mut projection = PlanArena::for_schema(source.schema);
        if fields.is_empty() {
            projection.intern(ExprNode::ConstBool(true));
        } else {
            for &index in fields {
                projection.intern(ExprNode::Field(FieldId(index as u16)));
            }
        }
        if let Some(error) = projection.capture_error() {
            return Err(EvalError::Capture(error).into());
        }
        let start = dest.nodes.len();
        dest.nodes.extend(projection.into_parts().0);
        let ids = (start..dest.nodes.len())
            .map(|i| ExprId(i as u16))
            .collect();
        Ok(PhysicalTemplate {
            mandatory_scope,
            schema: source.schema,
            nodes: dest.nodes,
            param_kinds: source.param_kinds.clone(),
            join: None,
            groups: Vec::new(),
            projection_checks: Vec::new(),
            demand: TerminalDemand::Rows(ProjectionShape::Exprs(ids)),
            blocks: vec![QueryBlock {
                requires_input: false,
                filter,
                semi_joins: Vec::new(),
                order_checks: Vec::new(),
                local_order_len: order.len(),
                ordering,
                window: PhysicalWindow::Unbounded,
                group_window: None,
            }],
        })
    }
}

impl<D: SplitDriver> Local<D> {
    fn touches(&self, t: &PhysicalTemplate, id: ExprId) -> bool {
        if self.opaque.is_empty() {
            return false;
        }
        if let ExprNode::Field(f) = t.node(id) {
            return self.opaque.contains(f);
        }
        let mut found = false;
        t.node(id)
            .visit_children(|child| found = found || self.touches(t, child));
        found
    }

    fn supports(&self, tpl: &PhysicalTemplate) -> Result<bool, StorageError> {
        match self.inner.check_native(tpl) {
            Ok(()) => Ok(true),
            Err(StorageError::Unsupported(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub(super) fn plan(
        &self,
        req: &mut PhysicalRequest<'_>,
    ) -> Result<Option<Split>, StorageError> {
        let t = &mut req.template;
        if t.is_multi_relation() {
            return Err(StorageError::unsupported(
                "local completion requires a single relation",
            ));
        }
        self.inner.check_values(&req.params)?;
        if self
            .opaque
            .iter()
            .any(|f| usize::from(f.0) >= t.schema.columns.len())
        {
            return Err(StorageError::unsupported("unknown opaque field"));
        }
        // Check the original sealed roots independently of fusion, even if
        // a zero window or constant predicate eliminated the entire filter.
        let mut mandatory = Vec::new();
        for &id in &t.mandatory_scope {
            if self.touches(t, id) {
                return Err(StorageError::unsupported(
                    "mandatory scope uses an opaque field",
                ));
            }
            conjuncts(&t.nodes, id, &mut mandatory);
        }
        if !t.mandatory_scope.is_empty() {
            self.inner.check_native(&Prefix::build(t, &[], &[], &[])?)?;
        }
        let opaque = if self.opaque.is_empty() {
            None
        } else {
            let input = &t.map_inputs(|_, _, _| ())[0];
            self.opaque
                .iter()
                .find(|f| input.demanded_columns.contains(&usize::from(f.0)))
        };
        let reason = if let Some(&field) = opaque {
            format!("opaque field {}", t.schema.col(field).path.join("."))
        } else {
            match self.inner.check_native(t) {
                Ok(()) => return Ok(None),
                Err(StorageError::Unsupported(reason)) => reason.to_string(),
                Err(err) => return Err(err),
            }
        };

        let mut filters = Vec::new();
        if let Some(id) = first(t).filter {
            conjuncts(&t.nodes, id, &mut filters);
        }
        let mut pushed = Vec::new();
        let mut local = Vec::new();
        // No predicate can cross a checked expression. An OR remains one
        // predicate. A guard before an error can still narrow the scan.
        let mut checked = mandatory
            .iter()
            .any(|id| t.nodes[usize::from(id.0)].can_error());
        for id in filters {
            if mandatory.contains(&id) {
                continue;
            }
            checked |= t.nodes[usize::from(id.0)].can_error();
            if !checked && !self.touches(t, id) {
                pushed.push(id);
                if self.supports(&Prefix::build(t, &pushed, &[], &[])?)? {
                    continue;
                }
                pushed.pop();
            }
            local.push(id);
        }
        let filter = conjunction(&mut t.nodes, local);
        first(t).filter = filter;

        let mut order = Vec::new();
        if !checked
            && !first(t).checked_order()
            && let PhysicalOrdering::By(keys) = first(t).ordering.clone()
            && keys
                .iter()
                .all(|k| !t.nodes[usize::from(k.expr.0)].can_error() && !self.touches(t, k.expr))
            && self.supports(&Prefix::build(t, &pushed, &keys, &[])?)?
        {
            order = keys;
            first(t).ordering = PhysicalOrdering::Unordered;
            first(t).local_order_len = 0;
            // Later blocks inherit the store order through iteration. Only
            // keys introduced locally are read by the stable sort in Scan.
            let blocks = t
                .groups
                .first_mut()
                .map_or(&mut t.blocks, |g| &mut g.blocks);
            for block in blocks {
                if let PhysicalOrdering::By(keys) = &mut block.ordering {
                    keys.truncate(block.local_order_len);
                }
            }
        }
        let fields = t.map_inputs(|_, _, _| ()).remove(0).demanded_columns;
        let mut prefix = Prefix::build(t, &pushed, &order, &fields)?;
        // This is a transfer probe, independent of every result window.
        // It also bounds native cursors that buffer transaction results.
        let budget = Budget::new(self.limit, SEAM_IN_BATCH);
        let probe = budget.probe();
        if i64::try_from(probe).is_ok() {
            prefix.blocks[0].window =
                PhysicalWindow::Take(crate::plan::next_slot(req.params.len(), 1)?);
            prefix.param_kinds.push(crate::ScalarKind::U64);
            req.params.push(Scalar::U64(probe as u64));
        }
        self.inner.check_native(&prefix)?;
        let mut residual = std::mem::replace(t, prefix);
        residual.mandatory_scope.clear();
        req.exact_output_total = false;
        Ok(Some(Split {
            residual,
            fields,
            budget,
            reason,
        }))
    }
}
