//! Field demand for adapters that feed the fused evaluator.
use super::*;

/// One physical input. The access strategy can restrict candidate rows, while
/// the evaluator still needs every field used to check those candidates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelationPlan<A> {
    /// Relation slot index corresponding to the runtime relation name binding.
    pub slot: RelationSlot,
    /// Schema of the physical input relation.
    pub schema: &'static Schema,
    /// Adapter-compiled access strategy for candidate filtering.
    pub access: A,
    /// Sorted, unique leaf indices in the input schema.
    pub demanded_columns: Vec<usize>,
    enum_variants: Vec<(usize, &'static [&'static str])>,
}

impl<A> RelationPlan<A> {
    fn demand(&mut self, column: usize) {
        if let Err(i) = self.demanded_columns.binary_search(&column) {
            self.demanded_columns.insert(i, column);
        }
    }

    /// Returns the authoritative variant table for `col_idx`, preferring the template node's
    /// `ValueKind::Enum` table and falling back to `schema.columns[col_idx].variants`.
    pub fn variants_for(&self, col_idx: usize) -> &'static [&'static str] {
        if let Ok(pos) = self
            .enum_variants
            .binary_search_by_key(&col_idx, |&(c, _)| c)
        {
            return self.enum_variants[pos].1;
        }
        self.schema
            .columns
            .get(col_idx)
            .and_then(|c| c.variants)
            .unwrap_or(&[])
    }
}

impl PhysicalTemplate {
    /// Compile each input's access strategy and collect its required fields in
    /// relation slot order. Use `|_, _, _| ()` for projection alone. The callback
    /// receives the local schema, expression arena and first input filter. It
    /// must preserve possible errors when restricting candidates. A post-join
    /// or post-group predicate cannot become the base relation's scan filter.
    pub fn map_inputs<T>(
        &self,
        mut compile: impl FnMut(&'static Schema, &[TypedNode], Option<ExprId>) -> T,
    ) -> Vec<RelationPlan<T>> {
        self.map_inputs_with_scope(|schema, nodes, filter, _| compile(schema, nodes, filter))
    }

    pub(crate) fn map_inputs_with_scope<T>(
        &self,
        mut compile: impl FnMut(&'static Schema, &[TypedNode], Option<ExprId>, &[ExprId]) -> T,
    ) -> Vec<RelationPlan<T>> {
        let mut input =
            |slot, schema, nodes: &[TypedNode], filter, scope: &[ExprId]| RelationPlan {
                slot,
                schema,
                access: compile(schema, nodes, filter, scope),
                demanded_columns: Vec::new(),
                enum_variants: Vec::new(),
            };
        let mut slots = Vec::new();
        if self.join.is_none() {
            let filter = input_filter(&self.groups, &self.blocks);
            slots.push(Some(input(
                RelationSlot(0),
                self.schema,
                &self.nodes,
                filter,
                &self.mandatory_scope,
            )));
        }
        self.visit_subqueries(|slot, sub| {
            let i = usize::from(slot.0);
            if i >= slots.len() {
                slots.resize_with(i + 1, || None);
            }
            let filter = input_filter(&sub.groups, &sub.blocks);
            slots[i] = Some(input(
                slot,
                sub.schema,
                &sub.nodes,
                filter,
                &sub.mandatory_scope,
            ));
        });
        let mut relations: Vec<_> = slots
            .into_iter()
            .map(|s| s.expect("dense relation slots"))
            .collect();
        // Process branch fields before the joined row so its enum ranks take precedence.
        self.visit_subqueries(|slot, sub| {
            self.demand_fields(
                &mut relations,
                Some(slot),
                &sub.nodes,
                &sub.groups,
                &sub.blocks,
            );
        });
        self.demand_fields(
            &mut relations,
            None,
            &self.nodes,
            &self.groups,
            &self.blocks,
        );
        relations
    }

    fn demand_fields<A>(
        &self,
        inputs: &mut [RelationPlan<A>],
        local: Option<RelationSlot>,
        nodes: &[TypedNode],
        groups: &[GroupSegment],
        tail: &[QueryBlock],
    ) {
        let resolve = |f: FieldId| match local {
            Some(slot) => (slot, usize::from(f.0)),
            None => {
                let (_, slot, field) = self
                    .join
                    .as_ref()
                    .map_or((0, RelationSlot(0), f), |j| j.source_column(f));
                (slot, usize::from(field.0))
            }
        };
        let mut live = vec![false; nodes.len()];
        let mut mark = |id: ExprId| live[usize::from(id.0)] = true;
        for block in blocks(groups, tail) {
            for &id in block.filter.iter().chain(&block.order_checks) {
                mark(id);
            }
            if let PhysicalOrdering::By(keys) = &block.ordering {
                for key in keys {
                    mark(key.expr);
                }
            }
            if let Some(gw) = &block.group_window {
                for &k in &gw.keys {
                    mark(k);
                }
                for s in &gw.order {
                    mark(s.expr);
                }
            }
            for sj in &block.semi_joins {
                for &(left, right) in &sj.key_pairs {
                    let (slot, col) = resolve(left);
                    inputs[usize::from(slot.0)].demand(col);
                    // A grouped right key refers to a result slot. Its fold supplies the inputs.
                    if sj.right.groups.is_empty() {
                        inputs[usize::from(sj.relation_slot.0)].demand(usize::from(right.0));
                    }
                }
                if let Some(res) = &sj.residual {
                    let mut rlive = vec![false; res.nodes.len()];
                    rlive[usize::from(res.root.0)] = true;
                    for (f, _, used) in input_fields(&res.nodes, rlive) {
                        if !used {
                            continue;
                        }
                        if f.0 < res.left_width {
                            let (slot, col) = resolve(f);
                            inputs[usize::from(slot.0)].demand(col);
                        } else if sj.right.groups.is_empty() {
                            inputs[usize::from(sj.relation_slot.0)]
                                .demand(usize::from(f.0 - res.left_width));
                        }
                    }
                }
            }
        }
        for seg in groups {
            seg.inputs().into_iter().for_each(&mut mark);
        }
        if local.is_none() {
            if let Some(join) = &self.join {
                for step in &join.steps {
                    for &(left, right) in &step.key_pairs {
                        let (slot, col) = resolve(left);
                        inputs[usize::from(slot.0)].demand(col);
                        inputs[usize::from(step.relation_slot.0)].demand(usize::from(right.0));
                    }
                    if let Some(res) = &step.residual {
                        let mut rlive = vec![false; res.nodes.len()];
                        rlive[usize::from(res.root.0)] = true;
                        for (f, ty, used) in input_fields(&res.nodes, rlive) {
                            let (slot, col) = if f.0 < res.left_width {
                                resolve(f)
                            } else {
                                (step.relation_slot, usize::from(f.0 - res.left_width))
                            };
                            let input = &mut inputs[usize::from(slot.0)];
                            if used {
                                input.demand(col);
                            }
                            if let ValueKind::Enum(meta) = ty.kind {
                                let entries = &mut input.enum_variants;
                                match entries.binary_search_by_key(&col, |&(i, _)| i) {
                                    Ok(i) => entries[i].1 = meta.variants,
                                    Err(i) => entries.insert(i, (col, meta.variants)),
                                }
                            }
                        }
                    }
                    step.filters.iter().copied().for_each(&mut mark);
                }
            }
            self.reduction_inputs().for_each(&mut mark);
            if let TerminalDemand::Rows(shape) | TerminalDemand::First(shape) = &self.demand {
                match shape {
                    ProjectionShape::AllEntityColumns if groups.is_empty() => {
                        // Membership inputs contribute keys but no output columns.
                        let mut all = |slot: RelationSlot| {
                            let input = &mut inputs[usize::from(slot.0)];
                            input.demanded_columns = (0..input.schema.columns.len()).collect();
                        };
                        all(RelationSlot(0));
                        if let Some(join) = &self.join {
                            for step in &join.steps {
                                all(step.relation_slot);
                            }
                        }
                    }
                    ProjectionShape::Exprs(ids) => ids.iter().copied().for_each(&mut mark),
                    _ => {}
                }
            }
        }

        for (f, ty, needed) in input_fields(nodes, live) {
            let (slot, col) = resolve(f);
            let input = &mut inputs[usize::from(slot.0)];
            if needed {
                input.demand(col);
            }
            if let ValueKind::Enum(meta) = ty.kind {
                let entries = &mut input.enum_variants;
                match entries.binary_search_by_key(&col, |&(i, _)| i) {
                    Ok(i) => entries[i].1 = meta.variants,
                    Err(i) => entries.insert(i, (col, meta.variants)),
                }
            }
        }
    }
}
