use super::*;
use crate::SegmentOp;
use linqr::ir::{AnalyticSlot, AnalyticSpec, FrameBound, WindowFrame, WindowOp};

/// True when the block reading group `index` filters it with a predicate that can fail.
pub(super) fn fails_after_group(
    groups: &[GroupSegment],
    blocks: &[QueryBlock],
    index: usize,
    nodes: &[TypedNode],
) -> bool {
    let reader = groups.get(index + 1).map_or(blocks, |seg| &seg.blocks);
    reader[0].checked_filter(nodes)
}

/// `fenced` keeps the next block's predicate above the grouping. A predicate over a
/// group key can otherwise move below it, beside the filters that chose the grouped rows.
#[allow(clippy::too_many_arguments)]
pub(super) fn compile_group_segment(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    seg: &GroupSegment,
    fenced: bool,
    current_from: &mut ChunkList,
    current_alias: &mut String,
    current_cols: &mut Vec<String>,
    alias_seq: &mut usize,
    binds: &mut Vec<BindRecipe>,
) -> Result<(), RelationalShapeRefusal> {
    let saved_cols = current_cols.clone();
    let ctx = &ExprCtx {
        base_cols: &saved_cols,
        ..*ctx
    };
    let cols_sql = current_cols.join(", ");
    let seg_len = seg.blocks.len();
    for block in &seg.blocks[..seg_len - 1] {
        let sub = render_block_subquery(
            ctx,
            dialect,
            block,
            std::mem::take(current_from),
            current_alias,
            ChunkList::from_raw(&cols_sql),
            BlockPlacement::BeforeStage,
            alias_seq,
            binds,
        )?;
        let next_alias = format!("_q{}", *alias_seq);
        *alias_seq += 1;
        let mut next_from = ChunkList::from_raw("(");
        next_from.append(sub);
        next_from.push_raw(&format!(") AS {next_alias}"));
        *current_from = next_from;
        *current_alias = next_alias;
    }

    let last_block = &seg.blocks[seg_len - 1];
    let mut inline_where = if last_block.window != PhysicalWindow::Unbounded
        || last_block.group_window.is_some()
        || last_block.requires_input
        || last_block.checked_order()
    {
        let sub = render_block_subquery(
            ctx,
            dialect,
            last_block,
            std::mem::take(current_from),
            current_alias,
            ChunkList::from_raw(&cols_sql),
            BlockPlacement::Terminal,
            alias_seq,
            binds,
        )?;
        let next_alias = format!("_q{}", *alias_seq);
        *alias_seq += 1;
        let mut next_from = ChunkList::from_raw("(");
        next_from.append(sub);
        next_from.push_raw(&format!(") AS {next_alias}"));
        *current_from = next_from;
        *current_alias = next_alias;
        None
    } else {
        render_block_where(ctx, dialect, last_block, current_alias, alias_seq, binds)?
    };

    let generation = seg.generation();

    // A window over the whole result prevents a later predicate, LIMIT or scalar
    // terminal from skipping a checked group. A non-null marker consumes each
    // output (including nullable folds) without changing the returned columns.
    // NULLIF keeps a planner from proving that and counting rows unevaluated.
    let group_source = |mut sql: ChunkList, cols: &[String], alias: &str| {
        if fenced {
            sql.push_raw(dialect.fence());
        }
        let mut source = ChunkList::from_raw("(");
        let pfx = ctx.syn;
        if seg.must_evaluate {
            let columns = cols.join(", ");
            let marker = cols
                .iter()
                .map(|c| format!("CASE WHEN {c} IS NULL THEN 0 ELSE 1 END"))
                .collect::<Vec<_>>()
                .join(" + ");
            source.push_raw(&format!(
                "SELECT {columns} FROM (SELECT {columns}, COUNT(NULLIF({marker}, -1)) OVER () AS {pfx}checked FROM ("
            ));
        }
        source.append(sql);
        if seg.must_evaluate {
            source.push_raw(&format!(") AS _fold) AS _groups WHERE {pfx}checked > 0"));
        }
        source.push_raw(&format!(") AS {alias}"));
        source
    };

    let group = match &seg.op {
        SegmentOp::Group(g) => g,
        SegmentOp::Analytic(spec) => {
            return compile_analytic_segment(
                ctx,
                dialect,
                spec,
                fenced,
                seg.must_evaluate,
                current_from,
                current_alias,
                current_cols,
                inline_where,
                alias_seq,
                binds,
            );
        }
    };

    // Fast path for `.distinct()`: emit `SELECT DISTINCT` across all key expressions.
    if group.distinct && !group.keys.is_empty() {
        let mut select_slots = Vec::with_capacity(group.slots.len());
        let mut out_cols = Vec::with_capacity(group.slots.len());
        for (slot_idx, &slot) in group.slots.iter().enumerate() {
            let GroupSlot::Key(k_idx) = slot else {
                unreachable!("distinct GroupSpec contains only key slots");
            };
            let col_alias = format!("{}g{generation}_{slot_idx}", ctx.syn);
            let mut expr_chunks =
                render_binary(ctx, dialect, group.keys[k_idx], current_alias, binds)?;
            expr_chunks.push_raw(&format!(" AS {col_alias}"));
            select_slots.push(expr_chunks);
            out_cols.push(col_alias);
        }
        let mut distinct_sql = ChunkList::from_raw("SELECT DISTINCT ");
        distinct_sql.append(ChunkList::join(select_slots, ", "));
        distinct_sql.push_raw(" FROM ");
        distinct_sql.append(std::mem::take(current_from));
        if let Some(where_clause) = inline_where {
            distinct_sql.push_raw(" WHERE ");
            distinct_sql.append(where_clause);
        }
        let next_alias = format!("_q{}", *alias_seq);
        *alias_seq += 1;
        *current_from = group_source(distinct_sql, &out_cols, &next_alias);
        *current_alias = next_alias;
        *current_cols = out_cols;
        return Ok(());
    }

    // Pre-project any non-column group key expressions once so bound parameter placeholders are
    // never duplicated between SELECT and GROUP BY (required by PostgreSQL's GROUP BY validator).
    let has_computed_key = group
        .keys
        .iter()
        .any(|&k| !matches!(ctx.node(k), ExprNode::Field(_) | ExprNode::GroupSlot { .. }));
    if has_computed_key {
        let mut pre_select = Vec::with_capacity(current_cols.len() + group.keys.len());
        for c in current_cols.iter() {
            pre_select.push(ChunkList::from_raw(format!("{current_alias}.{c}")));
        }
        for (i, &k) in group.keys.iter().enumerate() {
            let mut kc = render_binary(ctx, dialect, k, current_alias, binds)?;
            kc.push_raw(&format!(" AS {}gk{i}", ctx.syn));
            pre_select.push(kc);
        }
        let mut pre_sql = ChunkList::from_raw("SELECT ");
        pre_sql.append(ChunkList::join(pre_select, ", "));
        pre_sql.push_raw(" FROM ");
        pre_sql.append(std::mem::take(current_from));
        if let Some(where_clause) = inline_where.take() {
            pre_sql.push_raw(" WHERE ");
            pre_sql.append(where_clause);
        }
        let next_alias = format!("_q{}", *alias_seq);
        *alias_seq += 1;
        let mut next_from = ChunkList::from_raw("(");
        next_from.append(pre_sql);
        next_from.push_raw(&format!(") AS {next_alias}"));
        *current_from = next_from;
        *current_alias = next_alias;
    }

    let pg_checked = prepare_pg_nonassoc_sums(
        ctx,
        dialect,
        group
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| match *s {
                GroupSlot::Aggregate(op) => Some((i, op)),
                GroupSlot::Key(_) => None,
            }),
        current_cols,
        Some((&group.keys, has_computed_key)),
        &last_block.ordering,
        current_from,
        current_alias,
        &mut inline_where,
        alias_seq,
        binds,
    )?;

    let mut select_slots = Vec::with_capacity(group.slots.len());
    let mut out_cols = Vec::with_capacity(group.slots.len());
    for (slot_idx, &slot) in group.slots.iter().enumerate() {
        let col_alias = format!("{}g{generation}_{slot_idx}", ctx.syn);
        let mut expr_chunks = match slot {
            GroupSlot::Key(k_idx) => {
                if has_computed_key {
                    ChunkList::from_raw(format!("{current_alias}.{}gk{k_idx}", ctx.syn))
                } else {
                    render_binary(ctx, dialect, group.keys[k_idx], current_alias, binds)?
                }
            }
            GroupSlot::Aggregate(op) => render_aggregate_op(
                ctx,
                dialect,
                op,
                slot_idx,
                pg_checked,
                current_alias,
                &last_block.ordering,
                binds,
            )?,
        };
        expr_chunks.push_raw(&format!(" AS {col_alias}"));
        select_slots.push(expr_chunks);
        out_cols.push(col_alias);
    }

    let mut group_keys = Vec::with_capacity(group.keys.len());
    for (k_idx, &k_expr) in group.keys.iter().enumerate() {
        if has_computed_key {
            group_keys.push(ChunkList::from_raw(format!(
                "{current_alias}.{}gk{k_idx}",
                ctx.syn
            )));
        } else {
            group_keys.push(render_binary(ctx, dialect, k_expr, current_alias, binds)?);
        }
    }

    let mut group_sql = ChunkList::from_raw("SELECT ");
    group_sql.append(ChunkList::join(select_slots, ", "));
    group_sql.push_raw(" FROM ");
    group_sql.append(std::mem::take(current_from));
    if let Some(where_clause) = inline_where {
        group_sql.push_raw(" WHERE ");
        group_sql.append(where_clause);
    }
    group_sql.push_raw(" GROUP BY ");
    if group_keys.is_empty() {
        group_sql.push_raw("1");
    } else {
        group_sql.append(ChunkList::join(group_keys, ", "));
    }

    let next_alias = format!("_q{}", *alias_seq);
    *alias_seq += 1;
    *current_from = group_source(group_sql, &out_cols, &next_alias);
    *current_alias = next_alias;
    *current_cols = out_cols;
    Ok(())
}

fn render_frame_bound(bound: FrameBound) -> String {
    match bound {
        FrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".to_owned(),
        FrameBound::Preceding(0) | FrameBound::Following(0) | FrameBound::CurrentRow => {
            "CURRENT ROW".to_owned()
        }
        FrameBound::Preceding(n) => format!("{n} PRECEDING"),
        FrameBound::Following(n) => format!("{n} FOLLOWING"),
        FrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".to_owned(),
    }
}

#[allow(clippy::too_many_arguments)]
fn compile_analytic_segment(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    spec: &AnalyticSpec,
    fenced: bool,
    must_evaluate: bool,
    current_from: &mut ChunkList,
    current_alias: &mut String,
    current_cols: &mut Vec<String>,
    inline_where: Option<ChunkList>,
    alias_seq: &mut usize,
    binds: &mut Vec<BindRecipe>,
) -> Result<(), RelationalShapeRefusal> {
    let generation = spec.generation;
    let render_over = |frame: Option<WindowFrame>,
                       binds: &mut Vec<BindRecipe>|
     -> Result<ChunkList, RelationalShapeRefusal> {
        let mut over = ChunkList::from_raw(" OVER (");
        let mut has_part = false;
        if !spec.partition_by.is_empty() {
            let mut pkeys = Vec::with_capacity(spec.partition_by.len());
            for &k in &spec.partition_by {
                pkeys.push(render_binary(ctx, dialect, k, current_alias, binds)?);
            }
            over.push_raw("PARTITION BY ");
            over.append(ChunkList::join(pkeys, ", "));
            has_part = true;
        }
        if !spec.order_by.is_empty() {
            if has_part {
                over.push_raw(" ");
            }
            let ord = PhysicalOrdering::By(spec.order_by.clone());
            let mut order_chunks = ChunkList::new();
            emit_order(ctx, dialect, &ord, current_alias, binds, &mut order_chunks)?;
            over.push_raw("ORDER BY ");
            over.append(order_chunks);
            has_part = true;
        }
        if let Some(frame) = frame {
            if has_part {
                over.push_raw(" ");
            }
            over.push_raw(&format!(
                "ROWS BETWEEN {} AND {}",
                render_frame_bound(frame.start),
                render_frame_bound(frame.end)
            ));
        }
        over.push_raw(")");
        Ok(over)
    };

    let mut select_slots = Vec::with_capacity(spec.slots.len());
    let mut out_cols = Vec::with_capacity(spec.slots.len());
    for (slot_idx, &slot) in spec.slots.iter().enumerate() {
        let col_alias = format!("{}g{generation}_{slot_idx}", ctx.syn);
        let mut expr_chunks = match slot {
            AnalyticSlot::Row(e) => render_expr(ctx, dialect, e, current_alias, binds)?,
            AnalyticSlot::Window(WindowOp::RowNumber) => {
                let mut c = ChunkList::from_raw("ROW_NUMBER()");
                c.append(render_over(None, binds)?);
                c
            }
            AnalyticSlot::Window(WindowOp::Rank) => {
                let mut c = ChunkList::from_raw("RANK()");
                c.append(render_over(None, binds)?);
                c
            }
            AnalyticSlot::Window(WindowOp::DenseRank) => {
                let mut c = ChunkList::from_raw("DENSE_RANK()");
                c.append(render_over(None, binds)?);
                c
            }
            AnalyticSlot::Window(WindowOp::Lag { expr, offset }) => {
                let mut c = ChunkList::from_raw("LAG(");
                emit_expr(ctx, dialect, expr, current_alias, binds, &mut c)?;
                c.push_raw(&format!(", {offset})"));
                c.append(render_over(None, binds)?);
                c
            }
            AnalyticSlot::Window(WindowOp::Lead { expr, offset }) => {
                let mut c = ChunkList::from_raw("LEAD(");
                emit_expr(ctx, dialect, expr, current_alias, binds, &mut c)?;
                c.push_raw(&format!(", {offset})"));
                c.append(render_over(None, binds)?);
                c
            }
            AnalyticSlot::Window(WindowOp::Count(frame)) => {
                let mut c = ChunkList::from_raw("COUNT(*)");
                c.append(render_over(Some(frame), binds)?);
                c
            }
            AnalyticSlot::Window(WindowOp::Sum { expr, total, frame }) => {
                let input_kind = ctx.ty(expr).kind;
                if !matches!(
                    total,
                    ValueKind::I64
                        | ValueKind::U64
                        | ValueKind::F64
                        | ValueKind::Decimal
                        | ValueKind::Duration
                ) || (input_kind != total && input_kind != ValueKind::Null)
                {
                    return Err(RelationalShapeRefusal::SummaryShape);
                }
                match dialect {
                    RelationalDialect::SqliteHeadless => {
                        return Err(RelationalShapeRefusal::UncheckedStandaloneSum);
                    }
                    RelationalDialect::SqliteChecked => {
                        let agg_fn = match total {
                            ValueKind::I64 | ValueKind::Duration => sqlite_udf::SUM_I64,
                            ValueKind::U64 => sqlite_udf::SUM_U64,
                            ValueKind::F64 => sqlite_udf::SUM_F64,
                            ValueKind::Decimal => sqlite_udf::SUM_DEC,
                            _ => unreachable!(),
                        };
                        let mut c = ChunkList::from_raw(format!("{agg_fn}("));
                        emit_expr(ctx, dialect, expr, current_alias, binds, &mut c)?;
                        c.push_raw(")");
                        c.append(render_over(Some(frame), binds)?);
                        c
                    }
                    RelationalDialect::Postgres | RelationalDialect::PostgresPgVector => {
                        let val =
                            render_sum_input(ctx, dialect, expr, total, current_alias, binds)?;
                        let over = render_over(Some(frame), binds)?;
                        match total {
                            ValueKind::I64 | ValueKind::Duration => {
                                let mut c = ChunkList::from_raw("CAST(COALESCE(SUM(");
                                c.append(val);
                                c.push_raw(")");
                                c.append(over);
                                c.push_raw(", 0) AS BIGINT)");
                                c
                            }
                            ValueKind::U64 => {
                                let mut sum_expr = ChunkList::from_raw("COALESCE(SUM(");
                                sum_expr.append(val);
                                sum_expr.push_raw(")");
                                sum_expr.append(over);
                                sum_expr.push_raw(", 0::numeric)");
                                pg_check_u64(sum_expr)
                            }
                            ValueKind::F64 => {
                                let mut sum_expr = ChunkList::from_raw("COALESCE(SUM(CAST(");
                                sum_expr.append(val);
                                sum_expr.push_raw(" AS DOUBLE PRECISION))");
                                sum_expr.append(over);
                                sum_expr.push_raw(", 0::double precision)");
                                pg_check_f64(sum_expr)
                            }
                            ValueKind::Decimal => {
                                let mut sum_expr = ChunkList::from_raw("COALESCE(SUM(");
                                sum_expr.append(val);
                                sum_expr.push_raw(")");
                                sum_expr.append(over);
                                sum_expr.push_raw(", 0::numeric)");
                                pg_check_decimal(sum_expr)
                            }
                            _ => unreachable!(),
                        }
                    }
                }
            }
            AnalyticSlot::Window(WindowOp::Avg { expr, frame }) => {
                let is_dec = ctx.ty(expr).kind == ValueKind::Decimal;
                let val = render_expr(ctx, dialect, expr, current_alias, binds)?;
                let over = render_over(Some(frame), binds)?;
                match dialect {
                    RelationalDialect::SqliteChecked => {
                        let fn_name = if is_dec {
                            sqlite_udf::AVG_DEC
                        } else {
                            sqlite_udf::AVG
                        };
                        let mut c = ChunkList::from_raw(format!("{fn_name}("));
                        c.append(val);
                        c.push_raw(")");
                        c.append(over);
                        c
                    }
                    RelationalDialect::Postgres | RelationalDialect::PostgresPgVector => {
                        let ty = ctx.ty(expr);
                        if matches!(ty.kind, ValueKind::I64 | ValueKind::U64) {
                            let over2 = render_over(Some(frame), binds)?;
                            let mut c = ChunkList::from_raw("(SUM(CAST(");
                            c.append(val.clone());
                            c.push_raw(" AS NUMERIC))");
                            c.append(over);
                            c.push_raw("::double precision / NULLIF(COUNT(");
                            if ty.nullable {
                                c.append(val);
                            } else {
                                c.push_raw("*");
                            }
                            c.push_raw(")");
                            c.append(over2);
                            c.push_raw(", 0))");
                            c
                        } else {
                            let mut c = ChunkList::from_raw("AVG(CAST(");
                            c.append(val);
                            c.push_raw(if ty.kind == ValueKind::F64 {
                                " AS TEXT)::numeric)"
                            } else {
                                " AS NUMERIC))"
                            });
                            c.append(over);
                            c.push_raw("::double precision");
                            c
                        }
                    }
                    RelationalDialect::SqliteHeadless => {
                        if is_dec {
                            return Err(RelationalShapeRefusal::UncheckedDecimalArithmetic);
                        }
                        if matches!(ctx.ty(expr).kind, ValueKind::I64 | ValueKind::U64) {
                            return Err(RelationalShapeRefusal::UncheckedIntegerArithmetic);
                        }
                        let mut c = ChunkList::from_raw("AVG(CAST(");
                        c.append(val);
                        c.push_raw(" AS REAL))");
                        c.append(over);
                        c
                    }
                }
            }
            AnalyticSlot::Window(
                op @ (WindowOp::Min { expr, frame } | WindowOp::Max { expr, frame }),
            ) => {
                let fn_name = if matches!(op, WindowOp::Max { .. }) {
                    "MAX"
                } else {
                    "MIN"
                };
                let over = render_over(Some(frame), binds)?;
                match ctx.ty(expr).kind {
                    ValueKind::Bool if dialect.is_pg() => {
                        let mut c = ChunkList::from_raw(format!("({fn_name}(CASE WHEN "));
                        emit_expr(ctx, dialect, expr, current_alias, binds, &mut c)?;
                        c.push_raw(" THEN 1 ELSE 0 END)");
                        c.append(over);
                        c.push_raw(" = 1)");
                        c
                    }
                    ValueKind::Enum(meta) => {
                        let mut c = ChunkList::from_raw(format!("CASE {fn_name}("));
                        emit_ranked(ctx, dialect, expr, current_alias, binds, &mut c)?;
                        c.push_raw(")");
                        c.append(over);
                        for (i, v) in meta.variants.iter().enumerate() {
                            let value = v.replace('\'', "''");
                            c.push_raw(&format!(" WHEN {i} THEN '{value}'"));
                        }
                        c.push_raw(" END");
                        c
                    }
                    ValueKind::Uuid if dialect.is_pg() => {
                        let mut c = ChunkList::from_raw(format!("CAST({fn_name}(CAST("));
                        emit_expr(ctx, dialect, expr, current_alias, binds, &mut c)?;
                        c.push_raw(" AS TEXT))");
                        c.append(over);
                        c.push_raw(" AS UUID)");
                        c
                    }
                    _ => {
                        let mut c = ChunkList::from_raw(format!("{fn_name}("));
                        emit_binary(ctx, dialect, expr, current_alias, binds, &mut c)?;
                        c.push_raw(")");
                        c.append(over);
                        c
                    }
                }
            }
            AnalyticSlot::Window(_) => {
                return Err(RelationalShapeRefusal::UnsupportedOperator(
                    "analytic window op",
                ));
            }
        };
        expr_chunks.push_raw(&format!(" AS {col_alias}"));
        select_slots.push(expr_chunks);
        out_cols.push(col_alias);
    }

    let mut win_sql = ChunkList::from_raw("SELECT ");
    win_sql.append(ChunkList::join(select_slots, ", "));
    win_sql.push_raw(" FROM ");
    win_sql.append(std::mem::take(current_from));
    if let Some(where_clause) = inline_where {
        win_sql.push_raw(" WHERE ");
        win_sql.append(where_clause);
    }
    if fenced {
        win_sql.push_raw(dialect.fence());
    }
    let next_alias = format!("_q{}", *alias_seq);
    *alias_seq += 1;
    let mut source = ChunkList::from_raw("(");
    let pfx = ctx.syn;
    if must_evaluate {
        let columns = out_cols.join(", ");
        let marker = out_cols
            .iter()
            .map(|c| format!("CASE WHEN {c} IS NULL THEN 0 ELSE 1 END"))
            .collect::<Vec<_>>()
            .join(" + ");
        source.push_raw(&format!(
            "SELECT {columns} FROM (SELECT {columns}, COUNT(NULLIF({marker}, -1)) OVER () AS {pfx}checked FROM ("
        ));
    }
    source.append(win_sql);
    if must_evaluate {
        source.push_raw(&format!(") AS _awin) AS _awins WHERE {pfx}checked > 0"));
    }
    source.push_raw(&format!(") AS {next_alias}"));
    *current_from = source;
    *current_alias = next_alias;
    *current_cols = out_cols;
    Ok(())
}

fn render_sum_input(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    expr: ExprId,
    total: ValueKind,
    alias: &str,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    if ctx.ty(expr).kind == ValueKind::Null {
        let cast_ty = match (dialect, total) {
            (_, ValueKind::I64 | ValueKind::U64 | ValueKind::Duration) => "BIGINT",
            (_, ValueKind::F64) => "DOUBLE PRECISION",
            (_, ValueKind::Decimal) => "NUMERIC",
            _ => unreachable!("validated sum total kind"),
        };
        Ok(ChunkList::from_raw(format!("CAST(NULL AS {cast_ty})")))
    } else {
        render_expr(ctx, dialect, expr, alias, binds)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_pg_nonassoc_sums(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    ops: impl Iterator<Item = (usize, AggregateOp)>,
    passthrough_cols: &[String],
    group_key_spec: Option<(&[ExprId], bool)>,
    ordering: &PhysicalOrdering,
    current_from: &mut ChunkList,
    current_alias: &mut String,
    inline_where: &mut Option<ChunkList>,
    alias_seq: &mut usize,
    binds: &mut Vec<BindRecipe>,
) -> Result<bool, RelationalShapeRefusal> {
    if !dialect.is_pg() || !matches!(ordering, PhysicalOrdering::By(_)) {
        return Ok(false);
    }
    let mut sums: Vec<(usize, ExprId, ValueKind)> = Vec::new();
    for (idx, op) in ops {
        if let AggregateOp::Sum { expr, total } = op
            && matches!(total, ValueKind::F64 | ValueKind::Decimal)
        {
            let input_kind = ctx.ty(expr).kind;
            if input_kind != total && input_kind != ValueKind::Null {
                return Err(RelationalShapeRefusal::SummaryShape);
            }
            sums.push((idx, expr, total));
        }
    }
    if sums.is_empty() {
        return Ok(false);
    }

    let extra_gks: Vec<String> = match group_key_spec {
        Some((keys, true)) => (0..keys.len())
            .map(|i| format!("{}gk{i}", ctx.syn))
            .collect(),
        _ => Vec::new(),
    };
    let mut step1_select =
        Vec::with_capacity(passthrough_cols.len() + extra_gks.len() + sums.len());
    for c in passthrough_cols {
        step1_select.push(ChunkList::from_raw(format!("{current_alias}.{c}")));
    }
    for gk in &extra_gks {
        step1_select.push(ChunkList::from_raw(format!("{current_alias}.{gk}")));
    }
    for &(idx, expr, total) in &sums {
        let mut val_sql = render_sum_input(ctx, dialect, expr, total, current_alias, binds)?;
        val_sql.push_raw(&format!(" AS {}sval_{idx}", ctx.syn));
        step1_select.push(val_sql);
    }
    let mut step1_sql = ChunkList::from_raw("SELECT ");
    step1_sql.append(ChunkList::join(step1_select, ", "));
    step1_sql.push_raw(" FROM ");
    step1_sql.append(std::mem::take(current_from));
    if let Some(where_clause) = inline_where.take() {
        step1_sql.push_raw(" WHERE ");
        step1_sql.append(where_clause);
    }
    let step1_alias = format!("_q{}", *alias_seq);
    *alias_seq += 1;
    let mut step1_from = ChunkList::from_raw("(");
    step1_from.append(step1_sql);
    step1_from.push_raw(&format!(") AS {step1_alias}"));
    *current_from = step1_from;
    *current_alias = step1_alias;

    let order_sql = render_order(ctx, dialect, ordering, current_alias, binds)?;
    let partition_sql = match group_key_spec {
        Some((keys, has_computed_key)) if !keys.is_empty() => {
            let mut part_parts = Vec::with_capacity(keys.len());
            for (k_idx, &k_expr) in keys.iter().enumerate() {
                if has_computed_key {
                    part_parts.push(ChunkList::from_raw(format!(
                        "{current_alias}.{}gk{k_idx}",
                        ctx.syn
                    )));
                } else {
                    part_parts.push(render_binary(ctx, dialect, k_expr, current_alias, binds)?);
                }
            }
            Some(ChunkList::join(part_parts, ", "))
        }
        _ => None,
    };

    let mut step2_select =
        Vec::with_capacity(passthrough_cols.len() + extra_gks.len() + sums.len() * 2);
    for c in passthrough_cols {
        step2_select.push(ChunkList::from_raw(format!("{current_alias}.{c}")));
    }
    for gk in &extra_gks {
        step2_select.push(ChunkList::from_raw(format!("{current_alias}.{gk}")));
    }
    for &(idx, _, total) in &sums {
        let sval_ref = format!("{current_alias}.{}sval_{idx}", ctx.syn);
        step2_select.push(ChunkList::from_raw(format!(
            "{sval_ref} AS {}sval_{idx}",
            ctx.syn
        )));
        let mut over = ChunkList::from_raw(" OVER (");
        if let Some(part) = partition_sql.as_ref()
            && !part.is_empty()
        {
            over.push_raw("PARTITION BY ");
            over.append(part.clone());
            over.push_raw(" ");
        }
        over.push_raw("ORDER BY ");
        over.append(order_sql.clone());
        over.push_raw(" ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)");
        let mut rsum = match total {
            ValueKind::F64 => {
                ChunkList::from_raw(format!("SUM(CAST({sval_ref} AS DOUBLE PRECISION))"))
            }
            ValueKind::Decimal => ChunkList::from_raw(format!("SUM({sval_ref})")),
            _ => unreachable!(),
        };
        rsum.append(over);
        rsum.push_raw(&format!(" AS {}rsum_{idx}", ctx.syn));
        step2_select.push(rsum);
    }
    let mut step2_sql = ChunkList::from_raw("SELECT ");
    step2_sql.append(ChunkList::join(step2_select, ", "));
    step2_sql.push_raw(" FROM ");
    step2_sql.append(std::mem::take(current_from));
    let step2_alias = format!("_q{}", *alias_seq);
    *alias_seq += 1;
    let mut step2_from = ChunkList::from_raw("(");
    step2_from.append(step2_sql);
    step2_from.push_raw(&format!(") AS {step2_alias}"));
    *current_from = step2_from;
    *current_alias = step2_alias;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_aggregate_op(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    op: AggregateOp,
    op_idx: usize,
    pg_checked: bool,
    alias: &str,
    ordering: &PhysicalOrdering,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    match op {
        AggregateOp::Count => Ok(ChunkList::from_raw("COUNT(*)")),
        AggregateOp::Sum { expr, total } => {
            let input_kind = ctx.ty(expr).kind;
            if !matches!(
                total,
                ValueKind::I64
                    | ValueKind::U64
                    | ValueKind::F64
                    | ValueKind::Decimal
                    | ValueKind::Duration
            ) || (input_kind != total && input_kind != ValueKind::Null)
            {
                return Err(RelationalShapeRefusal::SummaryShape);
            }
            match dialect {
                RelationalDialect::SqliteHeadless => {
                    Err(RelationalShapeRefusal::UncheckedStandaloneSum)
                }
                RelationalDialect::SqliteChecked => {
                    let agg_fn = match total {
                        ValueKind::I64 | ValueKind::Duration => sqlite_udf::SUM_I64,
                        ValueKind::U64 => sqlite_udf::SUM_U64,
                        ValueKind::F64 => sqlite_udf::SUM_F64,
                        ValueKind::Decimal => sqlite_udf::SUM_DEC,
                        _ => unreachable!(),
                    };
                    let mut c = ChunkList::from_raw(format!("{agg_fn}("));
                    emit_expr(ctx, dialect, expr, alias, binds, &mut c)?;
                    let mut order = ChunkList::new();
                    emit_order(ctx, dialect, ordering, alias, binds, &mut order)?;
                    if !order.is_empty() {
                        c.push_raw(" ORDER BY ");
                        c.append(order);
                    }
                    c.push_raw(")");
                    Ok(c)
                }
                RelationalDialect::Postgres | RelationalDialect::PostgresPgVector => {
                    if pg_checked && matches!(total, ValueKind::F64 | ValueKind::Decimal) {
                        let sval = format!("{alias}.{}sval_{op_idx}", ctx.syn);
                        let check = if total == ValueKind::Decimal {
                            pg_check_decimal
                        } else {
                            pg_check_f64
                        };
                        let prefix = check(ChunkList::from_raw(format!(
                            "{alias}.{}rsum_{op_idx}",
                            ctx.syn
                        )));
                        let base = check(ChunkList::from_raw(format!("COALESCE(SUM({sval}), 0)")));
                        let mut c = ChunkList::from_raw("(CASE WHEN COUNT(");
                        c.append(prefix);
                        c.push_raw(") >= 0 THEN ");
                        c.append(base);
                        c.push_raw(" END)");
                        return Ok(c);
                    }
                    let val = render_sum_input(ctx, dialect, expr, total, alias, binds)?;
                    match total {
                        ValueKind::I64 | ValueKind::Duration => {
                            let mut c = ChunkList::from_raw("CAST(COALESCE(SUM(");
                            c.append(val);
                            c.push_raw("), 0) AS BIGINT)");
                            Ok(c)
                        }
                        ValueKind::U64 => {
                            let mut sum_expr = ChunkList::from_raw("COALESCE(SUM(");
                            sum_expr.append(val);
                            sum_expr.push_raw("), 0::numeric)");
                            Ok(pg_check_u64(sum_expr))
                        }
                        ValueKind::F64 => {
                            let order = render_order(ctx, dialect, ordering, alias, binds)?;
                            let mut sum_expr = ChunkList::from_raw("SUM(CAST(");
                            sum_expr.append(val);
                            sum_expr.push_raw(" AS DOUBLE PRECISION)");
                            if !order.is_empty() {
                                sum_expr.push_raw(" ORDER BY ");
                                sum_expr.append(order);
                            }
                            sum_expr.push_raw(")");
                            let mut c = ChunkList::from_raw("COALESCE(");
                            c.append(sum_expr);
                            c.push_raw(", 0::double precision)");
                            Ok(pg_check_f64(c))
                        }
                        ValueKind::Decimal => {
                            let mut sum_expr = ChunkList::from_raw("COALESCE(SUM(");
                            sum_expr.append(val);
                            sum_expr.push_raw("), 0::numeric)");
                            Ok(pg_check_decimal(sum_expr))
                        }
                        _ => unreachable!("validated sum total kind"),
                    }
                }
            }
        }
        AggregateOp::Avg { expr } => {
            let is_dec = ctx.ty(expr).kind == ValueKind::Decimal;
            let val = render_expr(ctx, dialect, expr, alias, binds)?;
            match dialect {
                RelationalDialect::SqliteChecked => {
                    let fn_name = if is_dec {
                        sqlite_udf::AVG_DEC
                    } else {
                        sqlite_udf::AVG
                    };
                    let mut c = ChunkList::from_raw(format!("{fn_name}("));
                    c.append(val);
                    let mut order = ChunkList::new();
                    emit_order(ctx, dialect, ordering, alias, binds, &mut order)?;
                    if !order.is_empty() {
                        c.push_raw(" ORDER BY ");
                        c.append(order);
                    }
                    c.push_raw(")");
                    Ok(c)
                }
                RelationalDialect::Postgres | RelationalDialect::PostgresPgVector => {
                    let ty = ctx.ty(expr);
                    if matches!(ty.kind, ValueKind::I64 | ValueKind::U64) {
                        // Keep cancellation exact, including on INT2/INT4 columns.
                        let mut c = ChunkList::from_raw("(SUM(CAST(");
                        c.append(val.clone());
                        c.push_raw(" AS NUMERIC))::double precision / NULLIF(COUNT(");
                        if ty.nullable {
                            c.append(val);
                        } else {
                            c.push_raw("*");
                        }
                        c.push_raw("), 0))");
                        return Ok(c);
                    }
                    // A finite mean need not have a finite double-precision sum.
                    let mut c = ChunkList::from_raw("AVG(CAST(");
                    c.append(val);
                    c.push_raw(if ty.kind == ValueKind::F64 {
                        " AS TEXT)::numeric)::double precision"
                    } else {
                        " AS NUMERIC))::double precision"
                    });
                    Ok(c)
                }
                RelationalDialect::SqliteHeadless => {
                    if is_dec {
                        return Err(RelationalShapeRefusal::UncheckedDecimalArithmetic);
                    }
                    if matches!(ctx.ty(expr).kind, ValueKind::I64 | ValueKind::U64) {
                        return Err(RelationalShapeRefusal::UncheckedIntegerArithmetic);
                    }
                    let mut c = ChunkList::from_raw("AVG(CAST(");
                    c.append(val);
                    c.push_raw(" AS REAL))");
                    Ok(c)
                }
            }
        }
        AggregateOp::Min { expr } | AggregateOp::Max { expr } => {
            let is_max = matches!(op, AggregateOp::Max { .. });
            let fn_name = if is_max { "MAX" } else { "MIN" };
            match ctx.ty(expr).kind {
                ValueKind::Enum(meta) => {
                    let ranked = render_ranked(ctx, dialect, expr, alias, binds)?;
                    let mut c = ChunkList::from_raw(format!("CASE {fn_name}("));
                    c.append(ranked);
                    c.push_raw(")");
                    for (i, v) in meta.variants.iter().enumerate() {
                        let escaped = v.replace('\'', "''");
                        c.push_raw(&format!(" WHEN {i} THEN '{escaped}'"));
                    }
                    c.push_raw(" END");
                    Ok(c)
                }
                ValueKind::Bool if !dialect.bool_as_integer() => {
                    let pg_fn = if is_max { "BOOL_OR(" } else { "BOOL_AND(" };
                    let mut c = ChunkList::from_raw(pg_fn);
                    c.append(render_expr(ctx, dialect, expr, alias, binds)?);
                    c.push_raw(")");
                    Ok(c)
                }
                _ => {
                    let mut c = ChunkList::from_raw(format!("{fn_name}("));
                    c.append(render_binary(ctx, dialect, expr, alias, binds)?);
                    c.push_raw(")");
                    Ok(c)
                }
            }
        }
    }
}
