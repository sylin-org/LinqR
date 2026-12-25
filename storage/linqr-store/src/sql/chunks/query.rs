use super::*;

struct CompiledRelation {
    from_clause: ChunkList,
    alias: String,
    cols: Vec<String>,
}

fn is_noop_subquery(sub: &PhysicalSubquery) -> bool {
    sub.groups.is_empty()
        && sub.blocks.len() == 1
        && sub.blocks[0].filter.is_none()
        && sub.blocks[0].semi_joins.is_empty()
        && matches!(sub.blocks[0].ordering, PhysicalOrdering::Unordered)
        && sub.blocks[0].window == PhysicalWindow::Unbounded
        && sub.blocks[0].group_window.is_none()
}

/// `fenced` keeps a predicate of the enclosing query out of this relation. A planner
/// that merges the two levels orders their predicates by cost, and a predicate that
/// can fail would then run on rows this relation's own filters reject.
fn compile_subquery_as(
    sub: &PhysicalSubquery,
    slot: RelationSlot,
    target_alias: String,
    fenced: bool,
    dialect: RelationalDialect,
    alias_seq: &mut usize,
    binds: &mut Vec<BindRecipe>,
) -> Result<CompiledRelation, RelationalShapeRefusal> {
    let entity_cols: Vec<String> = sub.schema.columns.iter().map(sql_col_ident).collect();
    if is_noop_subquery(sub) {
        let mut from_clause = ChunkList::new();
        from_clause.push_table(slot, table_name(sub.schema));
        from_clause.push_raw(&format!(" AS {target_alias}"));
        return Ok(CompiledRelation {
            from_clause,
            alias: target_alias,
            cols: entity_cols,
        });
    }

    let syn_prefix = crate::conflict_free_prefix_for_schema(sub.schema);
    let ctx = ExprCtx {
        schema: sub.schema,
        nodes: &sub.nodes,
        base_cols: &entity_cols,
        syn: &syn_prefix,
    };
    let inner_alias = format!("_q{}", *alias_seq);
    *alias_seq += 1;
    let mut current_from = ChunkList::new();
    current_from.push_table(slot, table_name(sub.schema));
    current_from.push_raw(&format!(" AS {inner_alias}"));
    let mut current_alias = inner_alias;
    let mut current_cols = entity_cols.clone();

    for (i, seg) in sub.groups.iter().enumerate() {
        compile_group_segment(
            &ctx,
            dialect,
            seg,
            fails_after_group(&sub.groups, &sub.blocks, i, &sub.nodes),
            &mut current_from,
            &mut current_alias,
            &mut current_cols,
            alias_seq,
            binds,
        )?;
    }

    let ctx = ExprCtx {
        base_cols: &current_cols,
        ..ctx
    };
    let cols_sql = current_cols.join(", ");
    let total_blocks = sub.blocks.len();
    for block in &sub.blocks[..total_blocks - 1] {
        let sub_sql = render_block_subquery(
            &ctx,
            dialect,
            block,
            current_from,
            &current_alias,
            ChunkList::from_raw(&cols_sql),
            BlockPlacement::BeforeStage,
            alias_seq,
            binds,
        )?;
        let next_alias = format!("_q{}", *alias_seq);
        *alias_seq += 1;
        let mut next_from = ChunkList::from_raw("(");
        next_from.append(sub_sql);
        next_from.push_raw(&format!(") AS {next_alias}"));
        current_from = next_from;
        current_alias = next_alias;
    }

    let last_block = &sub.blocks[total_blocks - 1];
    let last_sql = render_block_subquery(
        &ctx,
        dialect,
        last_block,
        current_from,
        &current_alias,
        ChunkList::from_raw(&cols_sql),
        if fenced {
            BlockPlacement::FencedInput
        } else {
            BlockPlacement::Terminal
        },
        alias_seq,
        binds,
    )?;
    let mut from_clause = ChunkList::from_raw("(");
    from_clause.append(last_sql);
    from_clause.push_raw(&format!(") AS {target_alias}"));
    Ok(CompiledRelation {
        from_clause,
        alias: target_alias,
        cols: current_cols,
    })
}

fn compile_join_source(
    tpl: &PhysicalTemplate,
    join: &PhysicalJoinSpec,
    dialect: RelationalDialect,
    alias_seq: &mut usize,
    binds: &mut Vec<BindRecipe>,
) -> Result<(ChunkList, String, Vec<String>), RelationalShapeRefusal> {
    // The filters written after the join sit one level above its inputs, and the first
    // block that reads the join sits one level above those.
    let reader = tpl.groups.first().map_or(&tpl.blocks, |seg| &seg.blocks);
    let fenced = reader[0].checked_filter(&tpl.nodes)
        || join
            .steps
            .iter()
            .flat_map(|step| &step.filters)
            .any(|&filter| expression_is_fallible(&tpl.nodes, filter))
        || join.steps.iter().any(|step| {
            step.residual
                .as_ref()
                .is_some_and(|r| expression_is_fallible(&r.nodes, r.root))
        });
    let base_rel = compile_subquery_as(
        &join.base,
        RelationSlot(0),
        "_j0".to_owned(),
        fenced,
        dialect,
        alias_seq,
        binds,
    )?;
    let mut join_from = base_rel.from_clause;
    let mut accum_refs: Vec<String> = base_rel
        .cols
        .iter()
        .map(|c| format!("{}.{c}", base_rel.alias))
        .collect();
    let mut accum_kinds: Vec<ValueKind> = join
        .base
        .schema
        .columns
        .iter()
        .map(|c| c.value_type().kind)
        .collect();
    let mut all_step_filters: Vec<ExprId> = Vec::new();

    for (step_idx, step) in join.steps.iter().enumerate() {
        let r_alias = format!("_j{}", step_idx + 1);
        let right_rel = compile_subquery_as(
            &step.right,
            step.relation_slot,
            r_alias,
            fenced,
            dialect,
            alias_seq,
            binds,
        )?;
        let mut on_parts =
            Vec::with_capacity(step.key_pairs.len() + usize::from(step.residual.is_some()));
        for &(left_key, right_key) in &step.key_pairs {
            let left_idx = usize::from(left_key.0);
            let right_idx = usize::from(right_key.0);
            let left_key_sql = collate_if_text(
                dialect,
                accum_kinds[left_idx],
                ChunkList::from_raw(accum_refs[left_idx].clone()),
            );
            let right_kind = step.right.schema.columns[right_idx].value_type().kind;
            let right_key_sql = collate_if_text(
                dialect,
                right_kind,
                ChunkList::from_raw(format!("{}.{}", right_rel.alias, right_rel.cols[right_idx])),
            );
            let mut eq = ChunkList::new();
            eq.append(left_key_sql);
            eq.push_raw(" = ");
            eq.append(right_key_sql);
            on_parts.push(eq);
        }
        if let Some(res) = &step.residual {
            let mut combined_cols = Vec::with_capacity(accum_refs.len() + right_rel.cols.len());
            combined_cols.extend(accum_refs.iter().cloned());
            for c in &right_rel.cols {
                combined_cols.push(format!("{}.{c}", right_rel.alias));
            }
            let syn = crate::conflict_free_prefix_for_schema(res.schema);
            let res_ctx = ExprCtx {
                schema: res.schema,
                nodes: &res.nodes,
                base_cols: &combined_cols,
                syn: &syn,
            };
            let pred = render_predicate(&res_ctx, dialect, res.root, "", binds)?;
            let mut wrapped = ChunkList::from_raw("(");
            wrapped.append(pred);
            wrapped.push_raw(")");
            on_parts.push(wrapped);
        }
        if on_parts.is_empty() {
            on_parts.push(ChunkList::from_raw("1 = 1"));
        }

        let join_kw = match step.kind {
            PhysicalJoinKind::Inner => " INNER JOIN ",
            PhysicalJoinKind::Left => " LEFT JOIN ",
        };
        join_from.push_raw(join_kw);
        join_from.append(right_rel.from_clause);
        join_from.push_raw(" ON (");
        join_from.append(ChunkList::join(on_parts, " AND "));
        join_from.push_raw(")");

        for c in &right_rel.cols {
            accum_refs.push(format!("{}.{c}", right_rel.alias));
        }
        for c in &step.right.schema.columns {
            accum_kinds.push(c.value_type().kind);
        }
        all_step_filters.extend_from_slice(&step.filters);
    }

    let out_cols: Vec<String> = (0..accum_refs.len()).map(|i| format!("_c{i}")).collect();
    let select_list: Vec<String> = accum_refs
        .iter()
        .zip(&out_cols)
        .map(|(src, dst)| format!("{src} AS {dst}"))
        .collect();

    let mut wrapper = ChunkList::from_raw(format!("(SELECT {} FROM ", select_list.join(", ")));
    wrapper.append(join_from);
    if !all_step_filters.is_empty() {
        let filter_ctx = ExprCtx {
            schema: tpl.schema,
            nodes: &tpl.nodes,
            base_cols: &accum_refs,
            syn: "__",
        };
        let mut preds = Vec::with_capacity(all_step_filters.len());
        for &fid in &all_step_filters {
            let mut p = ChunkList::from_raw("(");
            p.append(render_predicate(&filter_ctx, dialect, fid, "", binds)?);
            p.push_raw(")");
            preds.push(p);
        }
        wrapper.push_raw(" WHERE ");
        wrapper.append(ChunkList::join(preds, " AND "));
    }
    wrapper.push_raw(") AS _q0");
    Ok((wrapper, String::from("_q0"), out_cols))
}

/// Compiles a value-free [`PhysicalTemplate`] into a [`CompiledRelational`] chunk list.
pub fn compile_relational(
    tpl: &PhysicalTemplate,
    dialect: RelationalDialect,
    count_output: bool,
) -> Result<CompiledRelational, RelationalShapeRefusal> {
    if dialect == RelationalDialect::SqliteHeadless
        && (tpl
            .schema
            .columns
            .iter()
            .any(|c| matches!(c.ty, ColType::Array(_)))
            || tpl
                .nodes
                .iter()
                .any(|n| matches!(n.ty.kind, ValueKind::Array(_))))
    {
        return Err(RelationalShapeRefusal::UnsupportedOperator("array column"));
    }
    let mut binds = Vec::new();
    let mut alias_seq = 1usize;

    let (mut current_from, mut current_alias, base_cols) = match &tpl.join {
        Some(join) => compile_join_source(tpl, join, dialect, &mut alias_seq, &mut binds)?,
        None => {
            let entity_cols = tpl
                .schema
                .columns
                .iter()
                .map(sql_col_ident)
                .collect::<Vec<_>>();
            let mut from = ChunkList::new();
            from.push_table(RelationSlot(0), table_name(tpl.schema));
            from.push_raw(" AS _q0");
            (from, String::from("_q0"), entity_cols)
        }
    };
    let mut current_cols = base_cols.clone();
    let syn_prefix = crate::conflict_free_prefix(tpl);
    let ctx = ExprCtx {
        schema: tpl.schema,
        nodes: &tpl.nodes,
        base_cols: &base_cols,
        syn: &syn_prefix,
    };

    for (i, seg) in tpl.groups.iter().enumerate() {
        compile_group_segment(
            &ctx,
            dialect,
            seg,
            fails_after_group(&tpl.groups, &tpl.blocks, i, &tpl.nodes),
            &mut current_from,
            &mut current_alias,
            &mut current_cols,
            &mut alias_seq,
            &mut binds,
        )?;
    }

    let ctx = ExprCtx {
        base_cols: &current_cols,
        ..ctx
    };
    let current_cols_sql = current_cols.join(", ");
    let total_blocks = tpl.blocks.len();
    for block in &tpl.blocks[..total_blocks - 1] {
        let sub = render_block_subquery(
            &ctx,
            dialect,
            block,
            current_from,
            &current_alias,
            ChunkList::from_raw(&current_cols_sql),
            BlockPlacement::BeforeStage,
            &mut alias_seq,
            &mut binds,
        )?;
        let next_alias = format!("_q{alias_seq}");
        alias_seq += 1;
        let mut next_from = ChunkList::from_raw("(");
        next_from.append(sub);
        next_from.push_raw(&format!(") AS {next_alias}"));
        current_from = next_from;
        current_alias = next_alias;
    }

    let outputs = tpl.output_types();
    let last_block = &tpl.blocks[total_blocks - 1];
    // Exact totals belong to the selected rows. Counting the input to a LIMIT
    // would force the predicate to run on rows the query never demands.
    let has_fallible_projection = match &tpl.demand {
        TerminalDemand::Rows(ProjectionShape::Exprs(ids))
        | TerminalDemand::First(ProjectionShape::Exprs(ids)) => {
            ids.iter().any(|&id| ctx.is_fallible(id))
        }
        _ => false,
    };
    let checked_output = match &tpl.demand {
        TerminalDemand::Rows(ProjectionShape::Exprs(_))
        | TerminalDemand::First(ProjectionShape::Exprs(_)) => {
            has_fallible_projection
                && (last_block.window != PhysicalWindow::Unbounded
                    || last_block.group_window.is_some()
                    || matches!(last_block.ordering, PhysicalOrdering::By(_))
                    || last_block.checked_filter(ctx.nodes)
                    || count_output)
        }
        _ => !tpl.projection_checks.is_empty(),
    };
    let select_first = checked_output
        || (count_output
            && (last_block.window != PhysicalWindow::Unbounded
                || last_block.group_window.is_some()));
    let mut precounted_col: Option<String> = None;
    if select_first {
        let input = ChunkList::from_raw(&current_cols_sql);
        let selected = render_block_subquery(
            &ctx,
            dialect,
            last_block,
            current_from,
            &current_alias,
            input,
            BlockPlacement::BeforeProjection,
            &mut alias_seq,
            &mut binds,
        )?;
        current_alias = "_selected".to_owned();
        current_from = ChunkList::from_raw("(");
        current_from.append(selected);
        current_from.push_raw(") AS _selected");

        if has_fallible_projection && count_output {
            // Compute COUNT(*) OVER () and final delivery order over infallible base columns
            // before evaluating fallible projections so streaming cursors evaluate projections
            // strictly on demand rather than during window spooling.
            let total_col = window_column(&ctx, &mut alias_seq);
            let order = render_order(
                &ctx,
                dialect,
                &last_block.ordering,
                &current_alias,
                &mut binds,
            )?;
            let mut counted = ChunkList::from_raw(format!(
                "(SELECT _selected.*, COUNT(*) OVER () AS {total_col} FROM "
            ));
            counted.append(current_from);
            if !order.is_empty() {
                counted.push_raw(" ORDER BY ");
                counted.append(order);
            }
            counted.push_raw(") AS _counted");
            current_from = counted;
            current_alias = "_counted".to_owned();
            precounted_col = Some(total_col);
        }
    }
    let chunks = match &tpl.demand {
        TerminalDemand::Rows(proj) | TerminalDemand::First(proj) => {
            let mut select_cols = match proj {
                ProjectionShape::AllEntityColumns => {
                    if dialect.is_pg()
                        && outputs.iter().any(|vt| {
                            matches!(
                                vt.kind,
                                ValueKind::Decimal
                                    | ValueKind::Vector(_)
                                    | ValueKind::Array(linqr::ir::ArrayElemKind::Decimal)
                            )
                        })
                    {
                        let cols = current_cols
                            .iter()
                            .zip(&outputs)
                            .map(|(col, vt)| match vt.kind {
                                ValueKind::Decimal | ValueKind::Vector(_) => {
                                    ChunkList::from_raw(format!("({col})::text"))
                                }
                                ValueKind::Array(linqr::ir::ArrayElemKind::Decimal) => {
                                    ChunkList::from_raw(format!("({col})::text[]"))
                                }
                                _ => ChunkList::from_raw(col.clone()),
                            })
                            .collect();
                        ChunkList::join(cols, ", ")
                    } else {
                        ChunkList::from_raw(&current_cols_sql)
                    }
                }
                ProjectionShape::Exprs(exprs) => {
                    let mut cols = Vec::with_capacity(exprs.len());
                    for &e in exprs {
                        let rendered = render_expr(&ctx, dialect, e, &current_alias, &mut binds)?;
                        if dialect.is_pg() {
                            match ctx.ty(e).kind {
                                ValueKind::Decimal | ValueKind::U64 | ValueKind::Vector(_) => {
                                    cols.push(pg_cast_text(rendered));
                                }
                                ValueKind::Array(linqr::ir::ArrayElemKind::Decimal) => {
                                    let mut c = ChunkList::from_raw("(");
                                    c.append(rendered);
                                    c.push_raw(")::text[]");
                                    cols.push(c);
                                }
                                _ => cols.push(rendered),
                            }
                        } else {
                            cols.push(rendered);
                        }
                    }
                    ChunkList::join(cols, ", ")
                }
            };
            if let Some(ref total_col) = precounted_col {
                select_cols.push_raw(&format!(", {current_alias}.{total_col}"));
            } else if count_output {
                select_cols.push_raw(", COUNT(*) OVER ()");
            }
            if select_first {
                let mut sql = ChunkList::from_raw("SELECT ");
                sql.append(select_cols);
                sql.push_raw(" FROM ");
                sql.append(current_from);
                if !has_fallible_projection && precounted_col.is_none() {
                    // The window determines membership. The outer query also
                    // declares delivery order across the count/projection boundary.
                    let order = render_order(
                        &ctx,
                        dialect,
                        &last_block.ordering,
                        &current_alias,
                        &mut binds,
                    )?;
                    if !order.is_empty() {
                        sql.push_raw(" ORDER BY ");
                        sql.append(order);
                    }
                }
                sql
            } else {
                render_block_subquery(
                    &ctx,
                    dialect,
                    last_block,
                    current_from,
                    &current_alias,
                    select_cols,
                    BlockPlacement::Terminal,
                    &mut alias_seq,
                    &mut binds,
                )?
            }
        }
        TerminalDemand::Aggregate(ops) => {
            let (mut agg_from, mut agg_alias, mut inline_where) = if checked_output {
                // The selected input above already owns the last block's ordering
                // and window. Consume checks once, before stepping any accumulator.
                let mut predicate = ChunkList::from_raw("(");
                predicate.append(render_evaluation_marker(
                    &ctx,
                    dialect,
                    tpl.projection_checks.iter().copied(),
                    &current_alias,
                    &mut binds,
                )?);
                predicate.push_raw(") >= 0");
                (current_from, current_alias, Some(predicate))
            } else if last_block.window != PhysicalWindow::Unbounded
                || last_block.group_window.is_some()
                || last_block.requires_input
                || last_block.checked_order()
            {
                let sub = render_block_subquery(
                    &ctx,
                    dialect,
                    last_block,
                    current_from,
                    &current_alias,
                    ChunkList::from_raw(&current_cols_sql),
                    BlockPlacement::Terminal,
                    &mut alias_seq,
                    &mut binds,
                )?;
                let next_alias = format!("_q{alias_seq}");
                alias_seq += 1;
                let mut next_from = ChunkList::from_raw("(");
                next_from.append(sub);
                next_from.push_raw(&format!(") AS {next_alias}"));
                (next_from, next_alias, None)
            } else {
                let w = render_block_where(
                    &ctx,
                    dialect,
                    last_block,
                    &current_alias,
                    &mut alias_seq,
                    &mut binds,
                )?;
                (current_from, current_alias, w)
            };

            let pg_checked = prepare_pg_nonassoc_sums(
                &ctx,
                dialect,
                ops.iter().copied().enumerate(),
                &current_cols,
                None,
                &last_block.ordering,
                &mut agg_from,
                &mut agg_alias,
                &mut inline_where,
                &mut alias_seq,
                &mut binds,
            )?;

            let mut select_parts = Vec::with_capacity(ops.len());
            for (op_idx, &op) in ops.iter().enumerate() {
                let rendered = render_aggregate_op(
                    &ctx,
                    dialect,
                    op,
                    op_idx,
                    pg_checked,
                    &agg_alias,
                    &last_block.ordering,
                    &mut binds,
                )?;
                if dialect.is_pg()
                    && matches!(
                        op.output_type_nodes(&tpl.nodes).kind,
                        ValueKind::Decimal | ValueKind::U64
                    )
                {
                    select_parts.push(pg_cast_text(rendered));
                } else {
                    select_parts.push(rendered);
                }
            }
            let mut s = ChunkList::from_raw("SELECT ");
            s.append(ChunkList::join(select_parts, ", "));
            s.push_raw(" FROM ");
            s.append(agg_from);
            if let Some(where_clause) = inline_where {
                s.push_raw(" WHERE ");
                s.append(where_clause);
            }
            s
        }
        TerminalDemand::Count | TerminalDemand::Exists => {
            let exists = matches!(tpl.demand, TerminalDemand::Exists);
            let checked_order = last_block.checked_order();
            if checked_output {
                let marker = render_evaluation_marker(
                    &ctx,
                    dialect,
                    tpl.projection_checks.iter().copied(),
                    &current_alias,
                    &mut binds,
                )?;
                if exists {
                    // Existence consumes only the first selected row. OFFSET prevents
                    // SQLite from moving the output check into the limited scan.
                    let mut s = ChunkList::from_raw("SELECT EXISTS(SELECT 1 FROM (SELECT * FROM ");
                    s.append(current_from);
                    s.push_raw(" LIMIT 1 OFFSET 0) AS _selected WHERE (");
                    s.append(marker);
                    s.push_raw(") >= 0)");
                    s
                } else {
                    let mut s = ChunkList::from_raw("SELECT COUNT(");
                    s.append(marker);
                    s.push_raw(") FROM ");
                    s.append(current_from);
                    s
                }
            } else if !exists
                && !checked_order
                && !last_block.requires_input
                && last_block.window == PhysicalWindow::Unbounded
                && last_block.group_window.is_none()
                && total_blocks == 1
                && tpl.groups.is_empty()
            {
                let mut s = ChunkList::from_raw("SELECT COUNT(*) FROM ");
                s.append(current_from);
                if let Some(where_clause) = render_block_where(
                    &ctx,
                    dialect,
                    last_block,
                    &current_alias,
                    &mut alias_seq,
                    &mut binds,
                )? {
                    s.push_raw(" WHERE ");
                    s.append(where_clause);
                }
                s
            } else {
                let checked_input = checked_order || last_block.requires_input;
                let sub = render_block_subquery(
                    &ctx,
                    dialect,
                    last_block,
                    current_from,
                    &current_alias,
                    ChunkList::from_raw("1"),
                    BlockPlacement::Terminal,
                    &mut alias_seq,
                    &mut binds,
                )?;
                if exists {
                    let mut s = ChunkList::from_raw("SELECT EXISTS(");
                    if checked_input {
                        // SQLite drops ORDER BY in the direct argument of EXISTS.
                        s.push_raw("SELECT 1 FROM (");
                        s.append(sub);
                        s.push_raw(") AS _selected");
                    } else {
                        s.append(sub);
                    }
                    s.push_raw(")");
                    s
                } else {
                    let mut s = ChunkList::from_raw("SELECT COUNT(*) FROM (");
                    s.append(sub);
                    s.push_raw(") AS _cnt");
                    s
                }
            }
        }
    };

    Ok(CompiledRelational {
        chunks,
        binds,
        outputs,
    })
}

fn render_semi_join(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    sj: &PhysicalSemiJoin,
    outer_alias: &str,
    alias_seq: &mut usize,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let sj_alias = format!("_sj{}", *alias_seq);
    *alias_seq += 1;
    // Only key equalities join this relation to the enclosing one, and they cannot fail.
    let right_rel = compile_subquery_as(
        &sj.right,
        sj.relation_slot,
        sj_alias,
        false,
        dialect,
        alias_seq,
        binds,
    )?;

    let mut eq_parts = Vec::with_capacity(sj.key_pairs.len());
    for ((left_key, right_key), (slot_left_key, right_idx)) in
        sj.key_pairs.iter().zip(sj.key_slots())
    {
        debug_assert_eq!(*left_key, slot_left_key);
        let outer_col = ctx.col_name(*left_key);
        let outer_raw = if outer_alias.is_empty() {
            outer_col.to_owned()
        } else {
            format!("{outer_alias}.{outer_col}")
        };
        let left_kind = ctx.schema.col(*left_key).value_type().kind;
        let outer_expr = collate_if_text(dialect, left_kind, ChunkList::from_raw(outer_raw));

        let right_raw = format!("{}.{}", right_rel.alias, right_rel.cols[right_idx]);
        let right_kind = sj.right.schema.col(*right_key).value_type().kind;
        let right_expr = collate_if_text(dialect, right_kind, ChunkList::from_raw(right_raw));

        let mut eq = ChunkList::new();
        eq.append(right_expr);
        eq.push_raw(" = ");
        eq.append(outer_expr);
        eq_parts.push(eq);
    }

    if let Some(res) = &sj.residual {
        let mut combined_cols =
            Vec::with_capacity(usize::from(res.left_width) + right_rel.cols.len());
        for i in 0..usize::from(res.left_width) {
            let col = ctx.col_name(FieldId(i as u16));
            if outer_alias.is_empty() {
                combined_cols.push(col.to_owned());
            } else {
                combined_cols.push(format!("{outer_alias}.{col}"));
            }
        }
        for rcol in &right_rel.cols {
            combined_cols.push(format!("{}.{rcol}", right_rel.alias));
        }
        let res_ctx = ExprCtx {
            schema: res.schema,
            nodes: &res.nodes,
            base_cols: &combined_cols,
            syn: ctx.syn,
        };
        let pred = render_predicate(&res_ctx, dialect, res.root, "", binds)?;
        let mut wrapped = ChunkList::from_raw("(");
        wrapped.append(pred);
        wrapped.push_raw(")");
        eq_parts.push(wrapped);
    }

    let prefix = if sj.presence {
        "EXISTS (SELECT 1 FROM "
    } else {
        "NOT EXISTS (SELECT 1 FROM "
    };
    let mut c = ChunkList::from_raw(prefix);
    c.append(right_rel.from_clause);
    if !eq_parts.is_empty() {
        c.push_raw(" WHERE ");
        c.append(ChunkList::join(eq_parts, " AND "));
    }
    c.push_raw(")");
    Ok(c)
}

pub(super) fn render_block_where(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    block: &QueryBlock,
    alias: &str,
    alias_seq: &mut usize,
    binds: &mut Vec<BindRecipe>,
) -> Result<Option<ChunkList>, RelationalShapeRefusal> {
    if block.filter.is_none() && block.semi_joins.is_empty() {
        return Ok(None);
    }
    let mut parts =
        Vec::with_capacity(usize::from(block.filter.is_some()) + block.semi_joins.len());
    if let Some(fid) = block.filter {
        let mut expr = render_predicate(ctx, dialect, fid, alias, binds)?;
        if !block.semi_joins.is_empty() {
            let mut wrapped = ChunkList::from_raw("(");
            wrapped.append(expr);
            wrapped.push_raw(")");
            expr = wrapped;
        }
        parts.push(expr);
    }
    for sj in &block.semi_joins {
        parts.push(render_semi_join(ctx, dialect, sj, alias, alias_seq, binds)?);
    }
    Ok(Some(ChunkList::join(parts, " AND ")))
}

// Each term is non-null without requiring any particular value or type from the checked
// expression. Addition consumes all terms and COUNT can count each evaluated input row.
// The sum is never -1, so NULLIF returns it unchanged. A planner that can prove a COUNT
// argument non-null counts rows without evaluating it, and NULLIF withholds that proof.
fn render_evaluation_marker(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    expressions: impl Iterator<Item = ExprId>,
    alias: &str,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let terms = expressions
        .map(|expr| {
            let mut term = ChunkList::from_raw("CASE WHEN (");
            term.append(render_expr(ctx, dialect, expr, alias, binds)?);
            term.push_raw(") IS NULL THEN 0 ELSE 1 END");
            Ok(term)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut marker = ChunkList::from_raw("NULLIF(");
    marker.append(ChunkList::join(terms, " + "));
    marker.push_raw(", -1)");
    Ok(marker)
}

fn window_column(ctx: &ExprCtx<'_>, alias_seq: &mut usize) -> String {
    loop {
        let name = format!("__linqr_window_count{}", *alias_seq);
        *alias_seq += 1;
        if !ctx
            .base_cols
            .iter()
            .any(|c| c.trim_matches('"').eq_ignore_ascii_case(&name))
        {
            return name;
        }
    }
}

#[derive(PartialEq, Eq)]
pub(super) enum BlockPlacement {
    Terminal,
    BeforeProjection,
    BeforeStage,
    /// The last block of a join input that a later predicate must not enter.
    FencedInput,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_block_subquery(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    block: &QueryBlock,
    from_source: ChunkList,
    alias: &str,
    select_cols: ChunkList,
    placement: BlockPlacement,
    alias_seq: &mut usize,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    if let Some(gw) = &block.group_window {
        let rn = window_column(ctx, alias_seq);
        let mut part_exprs = Vec::with_capacity(gw.keys.len());
        for &k in &gw.keys {
            part_exprs.push(render_binary(ctx, dialect, k, alias, binds)?);
        }
        let order = if gw.order.is_empty() {
            ChunkList::new()
        } else {
            render_order(
                ctx,
                dialect,
                &PhysicalOrdering::By(gw.order.clone()),
                alias,
                binds,
            )?
        };
        let mut sql = ChunkList::from_raw("SELECT ");
        sql.append(select_cols);
        sql.push_raw(&format!(" FROM (SELECT {alias}.*, ROW_NUMBER() OVER ("));
        if !part_exprs.is_empty() {
            sql.push_raw("PARTITION BY ");
            sql.append(ChunkList::join(part_exprs, ", "));
            if !order.is_empty() {
                sql.push_raw(" ");
            }
        }
        if !order.is_empty() {
            sql.push_raw("ORDER BY ");
            sql.append(order);
        }
        sql.push_raw(&format!(") AS {rn} FROM "));
        sql.append(from_source);
        sql.push_raw(&format!(") AS {alias}"));
        let mut push_bind = |sql: &mut ChunkList, p: ParamId| {
            sql.push_bind(binds.len());
            binds.push(BindRecipe::Direct(p));
        };
        match gw.window {
            PhysicalWindow::Unbounded => {
                if placement != BlockPlacement::Terminal {
                    sql.push_raw(dialect.fence());
                }
            }
            PhysicalWindow::Empty => {
                sql.push_raw(&format!(" WHERE {alias}.{rn} = 0"));
            }
            PhysicalWindow::Take(take) => {
                sql.push_raw(&format!(" WHERE {alias}.{rn} <= "));
                push_bind(&mut sql, take);
            }
            PhysicalWindow::Offset { skip, take: None } => {
                sql.push_raw(&format!(" WHERE {alias}.{rn} > "));
                push_bind(&mut sql, skip);
            }
            PhysicalWindow::Offset {
                skip,
                take: Some(take),
            } => {
                sql.push_raw(&format!(" WHERE {alias}.{rn} > "));
                push_bind(&mut sql, skip);
                sql.push_raw(&format!(" AND ({alias}.{rn} - "));
                push_bind(&mut sql, skip);
                sql.push_raw(") <= ");
                push_bind(&mut sql, take);
            }
        }
        return Ok(sql);
    }

    let checked_order = block.checked_order();
    let checked_filter = block.checked_filter(ctx.nodes);
    let empty = block.window == PhysicalWindow::Empty;
    let drain_prefix = empty && block.requires_input;
    // A covering index can satisfy ORDER BY without evaluating a later key,
    // even when the caller reads every row.
    let require_input = checked_order
        || (block.requires_input && matches!(block.ordering, PhysicalOrdering::By(_)))
        || (placement == BlockPlacement::BeforeStage
            && checked_filter
            && block.window == PhysicalWindow::Unbounded)
        || drain_prefix;

    let mut where_clause = render_block_where(ctx, dialect, block, alias, alias_seq, binds)?;
    let mut input = ChunkList::from_raw(" FROM ");
    let needs_guard = block.requires_input && !checked_filter && where_clause.is_some() && !empty;
    if needs_guard && !checked_order && dialect.is_sqlite() && !ctx.base_cols.is_empty() {
        // SQLite's ROW_NUMBER implementation reads the next row. typeof has a
        // non-null result even for SQL NULL and depends only on the current row.
        input.append(from_source);
        let col = ctx.col_name(FieldId(0));
        let mut guarded = ChunkList::from_raw(format!("(typeof({alias}.{col}) IS NULL OR ("));
        guarded.append(where_clause.take().unwrap());
        guarded.push_raw("))");
        where_clause = Some(guarded);
    } else if (block.requires_input && checked_order) || needs_guard {
        // Finish the bounded input before a checked sort. A row-dependent
        // guard also prevents a constant WHERE from erasing a preceding sort.
        let row = window_column(ctx, alias_seq);
        let marker = if checked_order {
            "COUNT(*)"
        } else {
            "ROW_NUMBER()"
        };
        input.push_raw(&format!(
            "(SELECT {alias}.*, {marker} OVER () AS {row} FROM "
        ));
        input.append(from_source);
        input.push_raw(&format!(") AS {alias}"));
        if let Some(predicate) = where_clause.take() {
            let mut guarded = ChunkList::from_raw(format!("({alias}.{row} IS NULL OR ("));
            guarded.append(predicate);
            guarded.push_raw("))");
            where_clause = Some(guarded);
        }
    } else {
        input.append(from_source);
    }
    if !(require_input && empty)
        && let Some(predicate) = where_clause.take()
    {
        input.push_raw(" WHERE ");
        input.append(predicate);
    }
    let mut checked_count = ChunkList::new();
    if require_input {
        checked_count.push_raw("COUNT(");
        let has_predicate = where_clause.is_some();
        if let Some(predicate) = where_clause {
            // On an empty window, read every earlier row even if the current predicate
            // rejects them all. The predicate still guards any checked sort keys here.
            checked_count.push_raw("CASE WHEN ");
            checked_count.append(predicate);
            checked_count.push_raw(" THEN ");
        }
        if checked_order {
            checked_count.append(render_evaluation_marker(
                ctx,
                dialect,
                block.order_checks.iter().copied(),
                alias,
                binds,
            )?);
        } else {
            checked_count.push_raw(if has_predicate { "1" } else { "*" });
        }
        if has_predicate {
            checked_count.push_raw(" ELSE 0 END");
        }
        checked_count.push_raw(") OVER ()");
    }

    let mut sql = ChunkList::from_raw("SELECT ");
    sql.append(select_cols);
    if require_input && empty {
        // LIMIT 0 can skip the input entirely. This window count first consumes it and
        // is positive on every row it emits, so comparing to zero leaves an empty window.
        let check_col = window_column(ctx, alias_seq);
        sql.push_raw(&format!(" FROM (SELECT {alias}.*, "));
        sql.append(checked_count);
        sql.push_raw(&format!(" AS {check_col}"));
        sql.append(input);
        sql.push_raw(&format!(") AS {alias} WHERE {alias}.{check_col} = 0"));
        return Ok(sql);
    }

    sql.append(input);
    let order = render_order(ctx, dialect, &block.ordering, alias, binds)?;
    if require_input || !order.is_empty() {
        sql.push_raw(" ORDER BY ");
        if require_input {
            // The first key is constant across the result, but requires consuming the entire
            // input. A plain sort can stop early on a presorted prefix, and a LIMIT or EXISTS
            // can otherwise stop demanding rows from a checked filter.
            sql.append(checked_count);
            if !order.is_empty() {
                sql.push_raw(", ");
            }
        }
        sql.append(order);
    }
    let mut push_window_bind = |sql: &mut ChunkList, keyword, parameter| {
        sql.push_raw(keyword);
        sql.push_bind(binds.len());
        binds.push(BindRecipe::Direct(parameter));
    };
    match block.window {
        PhysicalWindow::Unbounded if require_input || placement != BlockPlacement::Terminal => {
            // An unwindowed block boundary separates checked work from another stage. Fence
            // both sides of that sequence even when the checked stage is the outer one.
            sql.push_raw(dialect.fence());
        }
        PhysicalWindow::Unbounded => {}
        PhysicalWindow::Empty => sql.push_raw(" LIMIT 0"),
        PhysicalWindow::Take(take) => {
            push_window_bind(&mut sql, " LIMIT ", take);
            if placement != BlockPlacement::Terminal && dialect.is_sqlite() {
                sql.push_raw(" OFFSET 0");
            }
        }
        PhysicalWindow::Offset { skip, take } => {
            if let Some(take) = take {
                push_window_bind(&mut sql, " LIMIT ", take);
            } else if dialect.is_sqlite() {
                sql.push_raw(" LIMIT -1");
            }
            push_window_bind(&mut sql, " OFFSET ", skip);
        }
    }
    Ok(sql)
}
