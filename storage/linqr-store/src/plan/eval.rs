use super::*;

// ============================================================================
// Reference evaluators (single-relation & multi-relation)
// ============================================================================

/// Converts a slice of entities into leaf-scalar rows suitable for [`eval_fused_multi_projected`].
pub fn relation_rows<T: Queryable>(dataset: &[T]) -> Vec<Vec<Scalar>> {
    dataset.iter().map(Queryable::leaf_scalars).collect()
}

/// Re-maps bound `Scalar::Sym` parameters (and `Scalar::List` members) to match the `EnumMeta`
/// variant tables recorded on `template.nodes`, returning `(params, has_override)`.
///
/// On normal plans where every node uses the entity's declared variant table, this performs only
/// pointer comparisons and returns `Cow::Borrowed(params)` with zero allocations.
pub fn align_enum_params<'a>(
    template: &PhysicalTemplate,
    params: &'a [Scalar],
) -> (std::borrow::Cow<'a, [Scalar]>, bool) {
    let mut overrides: Vec<(usize, EnumMeta)> = Vec::new();
    for node in &template.nodes {
        match (&node.op, node.ty.kind) {
            (ExprNode::Param(pid), ValueKind::Enum(meta)) => {
                let idx = pid.0 as usize;
                if let Some(Scalar::Sym(s)) = params.get(idx)
                    && !std::ptr::eq(s.variants, meta.variants)
                    && s.variants != meta.variants
                {
                    overrides.push((idx, meta));
                }
            }
            (ExprNode::InSet(lhs, pid), _) => {
                if let ValueKind::Enum(meta) = template.nodes[lhs.0 as usize].ty.kind {
                    let idx = pid.0 as usize;
                    if let Some(Scalar::List(items)) = params.get(idx)
                        && items.iter().any(|item| {
                            matches!(item, Scalar::Sym(s) if !std::ptr::eq(s.variants, meta.variants) && s.variants != meta.variants)
                        })
                    {
                        overrides.push((idx, meta));
                    }
                }
            }
            _ => {}
        }
    }
    if overrides.is_empty() {
        return (std::borrow::Cow::Borrowed(params), false);
    }
    let mut owned = params.to_vec();
    for (idx, meta) in overrides {
        match &mut owned[idx] {
            Scalar::Sym(s) => {
                if let Some(mapped) = crate::plan::enum_value(meta, s.name()) {
                    owned[idx] = mapped;
                }
            }
            Scalar::List(items) => {
                for item in items {
                    if let Scalar::Sym(s) = item
                        && let Some(mapped) = crate::plan::enum_value(meta, s.name())
                    {
                        *item = mapped;
                    }
                }
            }
            _ => {}
        }
    }
    (std::borrow::Cow::Owned(owned), true)
}

/// Restores output `Scalar::Sym` values on whole-entity (`AllEntityColumns`) queries back to
/// `template.schema`'s canonical variant tables when a template ranked enum nodes with an
/// alternate variant ordering. Projected/grouped outputs keep `template.output_types()`'s
/// variant table, matching SQL and document decoders.
pub fn restore_output_enums(template: &PhysicalTemplate, rows: &mut [Vec<Scalar>]) {
    let is_whole_entity = template.groups.is_empty()
        && matches!(
            template.demand,
            TerminalDemand::Rows(ProjectionShape::AllEntityColumns)
                | TerminalDemand::First(ProjectionShape::AllEntityColumns)
        );
    if !is_whole_entity {
        return;
    }
    let expected: Vec<Option<EnumMeta>> = template
        .schema
        .columns
        .iter()
        .map(|c| c.variants.map(|variants| EnumMeta { variants }))
        .collect();
    if expected.iter().all(Option::is_none) {
        return;
    }
    for row in rows {
        for (cell, meta) in row.iter_mut().zip(&expected) {
            if let (Scalar::Sym(s), Some(meta)) = (&*cell, *meta)
                && !std::ptr::eq(s.variants, meta.variants)
                && s.variants != meta.variants
                && let Some(restored) = crate::plan::enum_value(meta, s.name())
            {
                *cell = restored;
            }
        }
    }
}

/// Select in row order until a block needs its whole input. Only an outer
/// existence request bounds the final segment. A subquery keeps its own demand.
fn eval_blocks<R>(
    blocks: &[QueryBlock],
    params: &[Scalar],
    mut rows: Vec<R>,
    exists: bool,
    mut predicate: impl FnMut(ExprId, &R) -> Result<Scalar, EvalError>,
    mut materialize: impl FnMut(&QueryBlock, Vec<R>) -> Result<Vec<R>, EvalError>,
) -> Result<Vec<R>, EvalError> {
    let mut selection = linqr::collections::prepared::RowSelection::default();
    let mut test = |id: &ExprId, row: &R| predicate(*id, row).map(|v| v == Scalar::Bool(true));
    for block in blocks {
        if let Some(id) = block.filter {
            selection.filter(id);
        }
        if !block.semi_joins.is_empty() || matches!(block.ordering, PhysicalOrdering::By(_)) {
            rows = materialize(block, std::mem::take(&mut selection).apply(rows, &mut test)?)?;
        }
        let WindowBounds { skip, take } = block.window.resolve(params);
        if skip > 0 {
            selection.skip(skip as usize);
        }
        if let Some(n) = take {
            selection.take(n as usize);
        }
    }
    if exists {
        selection.take(1);
    }
    selection.apply(rows, test)
}

fn eval_field_blocks_multi(
    nodes: &[TypedNode],
    params: &[Scalar],
    blocks: &[QueryBlock],
    relations: &[Vec<Vec<Scalar>>],
    rows: Vec<Vec<Scalar>>,
    exists: bool,
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    eval_blocks(
        blocks,
        params,
        rows,
        exists,
        |id, row| eval_fields(nodes, params, id, &|f| row[f.0 as usize].clone()),
        |block, mut rows| {
            for sj in &block.semi_joins {
                let right_rows =
                    eval_subquery_rows(&sj.right, sj.relation_slot, params, relations)?;
                let key_slots: Vec<(FieldId, usize)> = sj.key_slots().collect();
                let mut right_keys: HashSet<Vec<Scalar>> =
                    HashSet::with_capacity(right_rows.len());
                for rr in &right_rows {
                    let mut key = Vec::with_capacity(key_slots.len());
                    let mut has_null = false;
                    for &(_, rslot) in &key_slots {
                        let k = rr[rslot].clone().checked()?;
                        has_null |= k == Scalar::Null;
                        key.push(k);
                    }
                    if !has_null {
                        right_keys.insert(key);
                    }
                }
                let mut next = Vec::with_capacity(rows.len());
                for r in rows {
                    let mut key = Vec::with_capacity(key_slots.len());
                    let mut has_null = false;
                    for &(lk, _) in &key_slots {
                        let k = r[lk.0 as usize].clone().checked()?;
                        has_null |= k == Scalar::Null;
                        key.push(k);
                    }
                    let matched = !has_null && right_keys.contains(&key);
                    if matched == sj.presence {
                        next.push(r);
                    }
                }
                rows = next;
            }
            if let PhysicalOrdering::By(keys) = &block.ordering {
                sort_field_rows_by_keys(&mut rows, nodes, params, keys)?;
            }
            Ok(rows)
        },
    )
}

fn eval_group_blocks(
    nodes: &[TypedNode],
    params: &[Scalar],
    generation: u16,
    blocks: &[QueryBlock],
    rows: Vec<Vec<Scalar>>,
    exists: bool,
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    eval_blocks(
        blocks,
        params,
        rows,
        exists,
        |id, row| eval_group_row(nodes, params, id, generation, row),
        |block, mut rows| {
            assert!(block.semi_joins.is_empty(), "semi-join after grouping");
            if let PhysicalOrdering::By(keys) = &block.ordering {
                sort_scalar_rows_by_keys(&mut rows, nodes, params, generation, keys)?;
            }
            Ok(rows)
        },
    )
}

fn eval_subquery_rows(
    sub: &PhysicalSubquery,
    slot: RelationSlot,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    let base_rows = relations[slot.0 as usize].clone();
    if sub.groups.is_empty() {
        eval_field_blocks_multi(&sub.nodes, params, &sub.blocks, relations, base_rows, false)
    } else {
        let first_seg = sub.groups.first().expect("at least one group");
        let entities = eval_field_blocks_multi(
            &sub.nodes,
            params,
            &first_seg.blocks,
            relations,
            base_rows,
            false,
        )?;
        let mut fold = GroupFold::new(&sub.nodes, params, &first_seg.group);
        for row in &entities {
            fold.observe_field_row(row)?;
        }
        let mut cur_rows = fold.finish()?;
        let mut cur_gen = first_seg.group.generation;
        for seg in &sub.groups[1..] {
            cur_rows =
                eval_group_blocks(&sub.nodes, params, cur_gen, &seg.blocks, cur_rows, false)?;
            let mut next_fold = GroupFold::new(&sub.nodes, params, &seg.group);
            for row in &cur_rows {
                next_fold.observe_group_row(cur_gen, row)?;
            }
            cur_rows = next_fold.finish()?;
            cur_gen = seg.group.generation;
        }
        eval_group_blocks(&sub.nodes, params, cur_gen, &sub.blocks, cur_rows, false)
    }
}

fn eval_base_population_multi(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    match &template.join {
        None => Ok(relations[0].clone()),
        Some(join) => {
            let mut acc = eval_subquery_rows(&join.base, RelationSlot(0), params, relations)?;
            for step in &join.steps {
                let right_rows =
                    eval_subquery_rows(&step.right, step.relation_slot, params, relations)?;
                let mut joined = Vec::new();
                // Validate right keys upfront (mirrors MemoryJoin non-finite float validation).
                for r in &right_rows {
                    for &(_, rk) in &step.key_pairs {
                        let _ = r[rk.0 as usize].clone().checked()?;
                    }
                }
                for l in &acc {
                    let mut lkey = Vec::with_capacity(step.key_pairs.len());
                    let mut left_has_null = false;
                    for &(lk, _) in &step.key_pairs {
                        let v = l[lk.0 as usize].clone().checked()?;
                        left_has_null |= v == Scalar::Null;
                        lkey.push(v);
                    }
                    let mut matched_any = false;
                    if !left_has_null {
                        for r in &right_rows {
                            let mut rkey = Vec::with_capacity(step.key_pairs.len());
                            let mut right_has_null = false;
                            for &(_, rk) in &step.key_pairs {
                                let v = r[rk.0 as usize].clone();
                                right_has_null |= v == Scalar::Null;
                                rkey.push(v);
                            }
                            if !right_has_null && lkey == rkey {
                                matched_any = true;
                                let mut combined = Vec::with_capacity(l.len() + r.len());
                                combined.extend_from_slice(l);
                                combined.extend_from_slice(r);
                                let mut keep = true;
                                for &fid in &step.filters {
                                    if eval_fields(&template.nodes, params, fid, &|f| {
                                        combined[f.0 as usize].clone()
                                    })? != Scalar::Bool(true)
                                    {
                                        keep = false;
                                        break;
                                    }
                                }
                                if keep {
                                    joined.push(combined);
                                }
                            }
                        }
                    }
                    if !matched_any && step.kind == PhysicalJoinKind::Left {
                        let mut combined =
                            Vec::with_capacity(l.len() + usize::from(step.right_width));
                        combined.extend_from_slice(l);
                        combined.resize(l.len() + usize::from(step.right_width), Scalar::Null);
                        let mut keep = true;
                        for &fid in &step.filters {
                            if eval_fields(&template.nodes, params, fid, &|f| {
                                combined[f.0 as usize].clone()
                            })? != Scalar::Bool(true)
                            {
                                keep = false;
                                break;
                            }
                        }
                        if keep {
                            joined.push(combined);
                        }
                    }
                }
                acc = joined;
            }
            Ok(acc)
        }
    }
}

fn eval_grouped_population_multi(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<(u16, Vec<Vec<Scalar>>), EvalError> {
    let base_rows = eval_base_population_multi(template, params, relations)?;
    let first_seg = template
        .groups
        .first()
        .expect("template has at least one group");
    let entities = eval_field_blocks_multi(
        &template.nodes,
        params,
        &first_seg.blocks,
        relations,
        base_rows,
        false,
    )?;
    let mut fold = GroupFold::new(&template.nodes, params, &first_seg.group);
    for row in &entities {
        fold.observe_field_row(row)?;
    }
    let mut cur_rows = fold.finish()?;
    let mut cur_gen = first_seg.group.generation;
    for seg in &template.groups[1..] {
        cur_rows =
            eval_group_blocks(&template.nodes, params, cur_gen, &seg.blocks, cur_rows, false)?;
        let mut next_fold = GroupFold::new(&template.nodes, params, &seg.group);
        for row in &cur_rows {
            next_fold.observe_group_row(cur_gen, row)?;
        }
        cur_rows = next_fold.finish()?;
        cur_gen = seg.group.generation;
    }
    cur_rows = eval_group_blocks(
        &template.nodes,
        params,
        cur_gen,
        &template.blocks,
        cur_rows,
        template.demand == TerminalDemand::Exists,
    )?;
    Ok((cur_gen, cur_rows))
}

/// Multi-relation Oracle B (projected/grouped/entity scalar rows): evaluates `template` over
/// `relations` (indexed by [`RelationSlot`]) and returns one `Vec<Scalar>` per output row.
pub fn eval_fused_multi_projected(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    let shape = match &template.demand {
        TerminalDemand::Rows(shape) | TerminalDemand::First(shape) => shape,
        _ => &ProjectionShape::AllEntityColumns,
    };
    if template.groups.is_empty() {
        let base_rows = eval_base_population_multi(template, params, relations)?;
        let rows = eval_field_blocks_multi(
            &template.nodes,
            params,
            &template.blocks,
            relations,
            base_rows,
            template.demand == TerminalDemand::Exists,
        )?;
        rows.into_iter()
            .map(|row| match shape {
                ProjectionShape::AllEntityColumns => row.into_iter().map(Scalar::checked).collect(),
                ProjectionShape::Exprs(exprs) => exprs
                    .iter()
                    .map(|&e| {
                        eval_fields(&template.nodes, params, e, &|fid| {
                            row[fid.0 as usize].clone()
                        })
                    })
                    .collect(),
            })
            .collect()
    } else {
        let (generation, rows) = eval_grouped_population_multi(template, params, relations)?;
        match shape {
            ProjectionShape::AllEntityColumns => Ok(rows),
            ProjectionShape::Exprs(exprs) => {
                project_group_rows(&template.nodes, params, generation, rows, exprs)
            }
        }
    }
}

/// Multi-relation Oracle B (count).
pub fn eval_fused_multi_count(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<usize, EvalError> {
    let (generation, rows) = if template.groups.is_empty() {
        let base_rows = eval_base_population_multi(template, params, relations)?;
        (
            None,
            eval_field_blocks_multi(
                &template.nodes,
                params,
                &template.blocks,
                relations,
                base_rows,
                template.demand == TerminalDemand::Exists,
            )?,
        )
    } else {
        let (generation, rows) = eval_grouped_population_multi(template, params, relations)?;
        (Some(generation), rows)
    };
    if !template.projection_checks.is_empty() {
        let limit = if matches!(template.demand, TerminalDemand::Exists) {
            1
        } else {
            rows.len()
        };
        for row in rows.iter().take(limit) {
            for &id in &template.projection_checks {
                match generation {
                    Some(g) => eval_group_row(&template.nodes, params, id, g, row)?,
                    None => eval_fields(&template.nodes, params, id, &|f| {
                        row[f.0 as usize].clone()
                    })?,
                };
            }
        }
    }
    Ok(rows.len())
}

/// Multi-relation Oracle B (exists).
pub fn eval_fused_multi_exists(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<bool, EvalError> {
    Ok(eval_fused_multi_count(template, params, relations)? > 0)
}

/// Multi-relation Oracle B (whole-query aggregates).
pub fn eval_fused_multi_aggregate(
    template: &PhysicalTemplate,
    params: &[Scalar],
    relations: &[Vec<Vec<Scalar>>],
) -> Result<Vec<Scalar>, StorageError> {
    let TerminalDemand::Aggregate(ops) = &template.demand else {
        return Err(StorageError::unsupported("expected an aggregate demand"));
    };
    let mut accs: Vec<AggregateAcc> = ops.iter().copied().map(AggregateAcc::from_op).collect();
    if template.groups.is_empty() {
        let base_rows = eval_base_population_multi(template, params, relations)?;
        let rows = eval_field_blocks_multi(
            &template.nodes,
            params,
            &template.blocks,
            relations,
            base_rows,
            false,
        )?;
        for row in &rows {
            AggregateAcc::step_row(&mut accs, ops, template.projection_checks.iter().copied(), |id| {
                eval_fields(&template.nodes, params, id, &|fid| row[fid.0 as usize].clone())
            })?;
        }
    } else {
        let (generation, rows) = eval_grouped_population_multi(template, params, relations)?;
        for row in &rows {
            AggregateAcc::step_row(&mut accs, ops, template.projection_checks.iter().copied(), |id| {
                eval_group_row(&template.nodes, params, id, generation, row)
            })?;
        }
    }
    Ok(accs
        .into_iter()
        .map(AggregateAcc::finish)
        .collect::<Result<Vec<_>, _>>()?)
}

/// Oracle B (whole-entity): evaluates an ungrouped single-relation `PhysicalTemplate` + `&[Scalar]` block by block.
pub fn eval_fused_rows<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<Vec<T>, EvalError> {
    assert!(
        template.groups.is_empty() && template.join.is_none(),
        "grouped or joined templates yield projected scalar rows; call eval_fused_projected or eval_fused_multi_projected"
    );
    eval_blocks(
        &template.blocks,
        params,
        dataset.iter().map(T::duplicate).collect(),
        template.demand == TerminalDemand::Exists,
        |id, row| eval_expr(&template.nodes, params, id, row),
        |block, mut rows| {
            assert!(
                block.semi_joins.is_empty(),
                "semi-joins require eval_fused_multi_projected"
            );
            if let PhysicalOrdering::By(keys) = &block.ordering {
                sort_rows_by_keys(&mut rows, &template.nodes, params, keys)?;
            }
            Ok(rows)
        },
    )
}

/// Oracle B (count): counts surviving rows of a single-relation `template` across ungrouped and grouped pipelines.
pub fn eval_fused_count<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<usize, EvalError> {
    eval_fused_multi_count(template, params, &[relation_rows(dataset)])
}

/// Oracle B (projected/grouped rows): evaluates a single-relation `template` over `dataset` and returns one
/// `Vec<Scalar>` per output row according to the template's [`ProjectionShape`].
pub fn eval_fused_projected<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<Vec<Vec<Scalar>>, EvalError> {
    eval_fused_multi_projected(template, params, &[relation_rows(dataset)])
}

/// Oracle B (aggregates): evaluates `TerminalDemand::Aggregate(ops)` over the population left by
/// the fused blocks (ungrouped or grouped), in its resulting order.
pub fn eval_fused_aggregate<T: Queryable>(
    template: &PhysicalTemplate,
    params: &[Scalar],
    dataset: &[T],
) -> Result<Vec<Scalar>, StorageError> {
    eval_fused_multi_aggregate(template, params, &[relation_rows(dataset)])
}

