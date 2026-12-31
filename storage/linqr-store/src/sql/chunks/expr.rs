use super::*;

// Keep a computed child in its own scalar subquery. OFFSET 0 prevents the
// planner from flattening the binding into every use in the check. The
// subquery stays inside any surrounding CASE arm.
fn pg_checked(expr: ChunkList, check: &str) -> ChunkList {
    let mut sql = ChunkList::from_raw(format!("(SELECT {check} FROM (SELECT "));
    sql.append(expr);
    sql.push_raw(" AS v OFFSET 0) AS _checked)");
    sql
}

pub(super) fn pg_check_decimal(expr: ChunkList) -> ChunkList {
    pg_checked(
        expr,
        "CASE WHEN SCALE(TRIM_SCALE(v)) > 28 OR \
        ABS(v * (10::numeric ^ SCALE(TRIM_SCALE(v)))) > 79228162514264337593543950335::numeric \
        THEN (ABS(v) + 100)::numeric(2, 0) ELSE TRIM_SCALE(v) END",
    )
}

pub(super) fn pg_cast_text(expr: ChunkList) -> ChunkList {
    let mut c = ChunkList::from_raw("(");
    c.append(expr);
    c.push_raw(")::text");
    c
}

pub(super) fn pg_check_u64(expr: ChunkList) -> ChunkList {
    pg_checked(
        expr,
        "CASE WHEN v < 0 OR v > 18446744073709551615::numeric \
        THEN (ABS(v) + 100)::numeric(2, 0) ELSE v END",
    )
}

pub(super) fn pg_check_f64(expr: ChunkList) -> ChunkList {
    pg_checked(
        expr,
        "CASE WHEN v IN ('Infinity'::double precision, '-Infinity'::double precision, \
        'NaN'::double precision) THEN v::bigint::double precision ELSE v END",
    )
}

// Raises PostgreSQL SQLSTATE 2201E (`invalid_argument_for_logarithm`) so adapters map
// non-finite vector distances (such as zero-norm cosine distance) to `EvalError::NonFiniteFloat`.
// Referencing `v` inside `LN(...)` prevents PostgreSQL from constant-folding the error at plan time.
fn pg_check_finite_f64(expr: ChunkList) -> ChunkList {
    pg_checked(
        expr,
        "CASE WHEN v IN ('Infinity'::double precision, '-Infinity'::double precision, \
        'NaN'::double precision) THEN LN(CASE WHEN v IS NOT NULL THEN -1.0::double precision ELSE 1.0::double precision END) ELSE v END",
    )
}

pub(super) fn collate_if_text(
    dialect: RelationalDialect,
    kind: ValueKind,
    mut chunks: ChunkList,
) -> ChunkList {
    if matches!(kind, ValueKind::Str | ValueKind::Enum(_)) {
        match dialect {
            RelationalDialect::Postgres | RelationalDialect::PostgresPgVector => {
                let mut wrapped = ChunkList::from_raw("(");
                wrapped.append(chunks);
                wrapped.push_raw(" COLLATE \"C\")");
                return wrapped;
            }
            RelationalDialect::SqliteHeadless | RelationalDialect::SqliteChecked => {
                chunks.push_raw(" COLLATE BINARY");
                return chunks;
            }
        }
    }
    chunks
}

#[allow(clippy::too_many_arguments)]
fn emit_arith_expr(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    op: ArithOp,
    l: ExprId,
    r: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
    out: &mut ChunkList,
) -> Result<(), RelationalShapeRefusal> {
    let kind = ctx.ty(id).kind;
    let sym = match op {
        ArithOp::Add => "+",
        ArithOp::Sub => "-",
        ArithOp::Mul => "*",
        ArithOp::Div => "/",
    };

    if kind == ValueKind::Decimal {
        return match dialect {
            RelationalDialect::SqliteHeadless => {
                Err(RelationalShapeRefusal::UncheckedDecimalArithmetic)
            }
            RelationalDialect::SqliteChecked => {
                let udf = match op {
                    ArithOp::Add => sqlite_udf::DEC_ADD,
                    ArithOp::Sub => sqlite_udf::DEC_SUB,
                    ArithOp::Mul => sqlite_udf::DEC_MUL,
                    ArithOp::Div => sqlite_udf::DEC_DIV,
                };
                out.push_raw(udf);
                out.push_raw("(");
                emit_expr(ctx, dialect, l, col_prefix, binds, out)?;
                out.push_raw(", ");
                emit_expr(ctx, dialect, r, col_prefix, binds, out)?;
                out.push_raw(")");
                Ok(())
            }
            RelationalDialect::Postgres | RelationalDialect::PostgresPgVector => {
                if op == ArithOp::Div {
                    // PostgreSQL's numeric / rounds. At scale 28 a nonzero remainder
                    // proves that the quotient is inexact, even if its coefficient
                    // would also overflow. MOD reports a zero divisor first (22012).
                    // Like pg_check_finite_f64, use a distinct SQLSTATE (2201F)
                    // and a row-dependent expression so CASE stays lazy. Bind the
                    // operands once, then reuse the normal decimal range check.
                    let mut raw = ChunkList::from_raw(
                        "(SELECT CASE WHEN MOD(n, d) <> 0 THEN POWER(-ABS(d), 0.5) \
                         ELSE DIV(n, d) * 1e-28::numeric END FROM (SELECT CAST(",
                    );
                    emit_expr(ctx, dialect, l, col_prefix, binds, &mut raw)?;
                    raw.push_raw(" AS numeric) * 1e28::numeric AS n, CAST(");
                    emit_expr(ctx, dialect, r, col_prefix, binds, &mut raw)?;
                    raw.push_raw(" AS numeric) AS d OFFSET 0) AS _quotient)");
                    out.append(pg_check_decimal(raw));
                    return Ok(());
                }
                let mut raw = ChunkList::from_raw("(");
                emit_expr(ctx, dialect, l, col_prefix, binds, &mut raw)?;
                raw.push_raw(&format!(" {sym} "));
                emit_expr(ctx, dialect, r, col_prefix, binds, &mut raw)?;
                raw.push_raw(")");
                out.append(pg_check_decimal(raw));
                Ok(())
            }
        };
    }

    if kind == ValueKind::Duration || kind == ValueKind::Timestamp {
        if dialect == RelationalDialect::SqliteHeadless {
            return Err(RelationalShapeRefusal::UncheckedIntegerArithmetic);
        }
        if dialect == RelationalDialect::SqliteChecked {
            let udf = match op {
                ArithOp::Add => sqlite_udf::ADD,
                ArithOp::Sub => sqlite_udf::SUB,
                ArithOp::Mul => sqlite_udf::MUL,
                ArithOp::Div => sqlite_udf::DIV,
            };
            out.push_raw(udf);
            out.push_raw("(");
            emit_expr(ctx, dialect, l, col_prefix, binds, out)?;
            out.push_raw(", ");
            emit_expr(ctx, dialect, r, col_prefix, binds, out)?;
            out.push_raw(")");
            return Ok(());
        }
        // PostgreSQL: `Duration` is `BIGINT` microseconds; `Timestamp` is `TIMESTAMPTZ`.
        let (lk, rk) = (ctx.ty(l).kind, ctx.ty(r).kind);
        match (kind, lk, rk) {
            (ValueKind::Duration, ValueKind::Timestamp, ValueKind::Timestamp) => {
                // `Timestamp - Timestamp -> Duration` (exact NUMERIC epoch micros cast to checked BIGINT).
                out.push_raw("((CAST(EXTRACT(EPOCH FROM (");
                emit_expr(ctx, dialect, l, col_prefix, binds, out)?;
                out.push_raw(")) * 1000000 AS BIGINT)) - (CAST(EXTRACT(EPOCH FROM (");
                emit_expr(ctx, dialect, r, col_prefix, binds, out)?;
                out.push_raw(")) * 1000000 AS BIGINT)))");
                return Ok(());
            }
            (ValueKind::Duration, _, _) => {
                out.push_raw("(CAST(");
                emit_expr(ctx, dialect, l, col_prefix, binds, out)?;
                out.push_raw(&format!(" AS BIGINT) {sym} CAST("));
                emit_expr(ctx, dialect, r, col_prefix, binds, out)?;
                out.push_raw(" AS BIGINT))");
                return Ok(());
            }
            (ValueKind::Timestamp, _, _) => {
                // `Timestamp +/- Duration -> Timestamp` (or `Duration + Timestamp -> Timestamp`).
                // Evaluate both operands once into checked BIGINT microseconds `_us`, then reconstruct
                // `TIMESTAMPTZ` via exact integer hours/seconds/microseconds (zero float loss).
                let (ts_expr, dur_expr) = if lk == ValueKind::Duration && rk == ValueKind::Timestamp
                {
                    (r, l)
                } else {
                    (l, r)
                };
                out.push_raw(
                    "(SELECT ('1970-01-01 00:00:00+00'::timestamptz + ((_us / 3600000000) * INTERVAL '1 hour') + (((_us % 3600000000) / 1000000) * INTERVAL '1 second') + ((_us % 1000000) * INTERVAL '1 microsecond')) FROM (SELECT ((CAST(EXTRACT(EPOCH FROM (",
                );
                emit_expr(ctx, dialect, ts_expr, col_prefix, binds, out)?;
                out.push_raw(&format!(")) * 1000000 AS BIGINT)) {sym} CAST("));
                emit_expr(ctx, dialect, dur_expr, col_prefix, binds, out)?;
                out.push_raw(" AS BIGINT)) AS _us) AS _t)");
                return Ok(());
            }
            _ => unreachable!(),
        }
    }

    if kind == ValueKind::I64 {
        if dialect == RelationalDialect::SqliteHeadless {
            return Err(RelationalShapeRefusal::UncheckedIntegerArithmetic);
        }
        if dialect == RelationalDialect::SqliteChecked {
            let udf = match op {
                ArithOp::Add => sqlite_udf::ADD,
                ArithOp::Sub => sqlite_udf::SUB,
                ArithOp::Mul => sqlite_udf::MUL,
                ArithOp::Div => sqlite_udf::DIV,
            };
            out.push_raw(udf);
            out.push_raw("(");
            emit_expr(ctx, dialect, l, col_prefix, binds, out)?;
            out.push_raw(", ");
            emit_expr(ctx, dialect, r, col_prefix, binds, out)?;
            out.push_raw(")");
            return Ok(());
        }
        // PostgreSQL chooses the operator from physical operand types. One
        // bigint operand widens the pair before arithmetic, even for two int2s.
        let widen = dialect.is_pg()
            && !matches!(ctx.node(l), ExprNode::Param(_))
            && !matches!(ctx.node(r), ExprNode::Param(_));
        out.push_raw(if widen { "(CAST(" } else { "(" });
        emit_expr(ctx, dialect, l, col_prefix, binds, out)?;
        if widen {
            out.push_raw(" AS BIGINT)");
        }
        out.push_raw(&format!(" {sym} "));
        emit_expr(ctx, dialect, r, col_prefix, binds, out)?;
        out.push_raw(")");
        return Ok(());
    }

    if kind == ValueKind::U64 {
        return match dialect {
            RelationalDialect::SqliteChecked => {
                let udf = match op {
                    ArithOp::Add => sqlite_udf::UADD,
                    ArithOp::Sub => sqlite_udf::USUB,
                    ArithOp::Mul => sqlite_udf::UMUL,
                    ArithOp::Div => sqlite_udf::UDIV,
                };
                out.push_raw(udf);
                out.push_raw("(");
                emit_expr(ctx, dialect, l, col_prefix, binds, out)?;
                out.push_raw(", ");
                emit_expr(ctx, dialect, r, col_prefix, binds, out)?;
                out.push_raw(")");
                Ok(())
            }
            RelationalDialect::Postgres | RelationalDialect::PostgresPgVector => {
                // Numeric division can round a large quotient before truncation.
                let mut res = ChunkList::from_raw(if op == ArithOp::Div {
                    "DIV(CAST("
                } else {
                    "(CAST("
                });
                emit_expr(ctx, dialect, l, col_prefix, binds, &mut res)?;
                if op == ArithOp::Div {
                    res.push_raw(" AS NUMERIC), CAST(");
                } else {
                    res.push_raw(&format!(" AS NUMERIC) {sym} CAST("));
                }
                emit_expr(ctx, dialect, r, col_prefix, binds, &mut res)?;
                res.push_raw(" AS NUMERIC))");
                out.append(pg_check_u64(res));
                Ok(())
            }
            RelationalDialect::SqliteHeadless => {
                Err(RelationalShapeRefusal::UncheckedIntegerArithmetic)
            }
        };
    }

    if kind == ValueKind::F64 {
        return match dialect {
            RelationalDialect::SqliteChecked => {
                let udf = match op {
                    ArithOp::Add => sqlite_udf::FADD,
                    ArithOp::Sub => sqlite_udf::FSUB,
                    ArithOp::Mul => sqlite_udf::FMUL,
                    ArithOp::Div => sqlite_udf::FDIV,
                };
                out.push_raw(udf);
                out.push_raw("(");
                emit_expr(ctx, dialect, l, col_prefix, binds, out)?;
                out.push_raw(", ");
                emit_expr(ctx, dialect, r, col_prefix, binds, out)?;
                out.push_raw(")");
                Ok(())
            }
            RelationalDialect::Postgres | RelationalDialect::PostgresPgVector => {
                let mut raw = ChunkList::from_raw("(CAST(");
                emit_expr(ctx, dialect, l, col_prefix, binds, &mut raw)?;
                raw.push_raw(&format!(" AS DOUBLE PRECISION) {sym} CAST("));
                emit_expr(ctx, dialect, r, col_prefix, binds, &mut raw)?;
                raw.push_raw(" AS DOUBLE PRECISION))");
                out.append(pg_check_f64(raw));
                Ok(())
            }
            RelationalDialect::SqliteHeadless => Err(RelationalShapeRefusal::UnsupportedOperator(
                "headless SQLite cannot check floating-point arithmetic",
            )),
        };
    }

    out.push_raw("(");
    emit_expr(ctx, dialect, l, col_prefix, binds, out)?;
    out.push_raw(&format!(" {sym} "));
    emit_expr(ctx, dialect, r, col_prefix, binds, out)?;
    out.push_raw(")");
    Ok(())
}

pub(super) fn render_expr(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let mut out = ChunkList::new();
    emit_expr(ctx, dialect, id, col_prefix, binds, &mut out)?;
    Ok(out)
}

pub(super) fn emit_expr(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
    out: &mut ChunkList,
) -> Result<(), RelationalShapeRefusal> {
    emit_expr_at(ctx, dialect, id, col_prefix, 0, None, binds, out)
}

fn pg_array_elem_col_type(
    kind: ValueKind,
    hint: Option<linqr::ir::ArrayElemKind>,
) -> Option<ColType> {
    let ek = match kind {
        ValueKind::Array(linqr::ir::ArrayElemKind::Empty) => {
            hint.unwrap_or(linqr::ir::ArrayElemKind::Str)
        }
        ValueKind::Array(ek) => ek,
        _ => return None,
    };
    Some(match ek.elem_type() {
        Some(et) => et.col_type(),
        None => ColType::Text,
    })
}

#[allow(clippy::too_many_arguments)]
fn emit_expr_at(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    array_depth: u16,
    array_hint: Option<linqr::ir::ArrayElemKind>,
    binds: &mut Vec<BindRecipe>,
    out: &mut ChunkList,
) -> Result<(), RelationalShapeRefusal> {
    let is_pg = dialect.is_pg();
    let bool_int = dialect.bool_as_integer();
    let false_lit = if bool_int { "0" } else { "FALSE" };
    if dialect == RelationalDialect::SqliteHeadless
        && matches!(ctx.ty(id).kind, ValueKind::Array(_))
    {
        return Err(RelationalShapeRefusal::UnsupportedOperator("array column"));
    }
    match ctx.node(id) {
        ExprNode::ConstBool(true) => out.push_raw(if bool_int { "1 = 1" } else { "TRUE" }),
        ExprNode::ConstBool(false) => out.push_raw(if bool_int { "1 = 0" } else { "FALSE" }),
        ExprNode::Field(fid) => {
            let col = ctx.col_name(*fid);
            if !col_prefix.is_empty() {
                out.push_raw(col_prefix);
                out.push_raw(".");
            }
            out.push_raw(col);
        }
        ExprNode::Param(pid) => {
            if !bool_int && ctx.ty(id).kind == ValueKind::Null {
                out.push_raw("NULL");
                return Ok(());
            }
            if is_pg && let Some(elem_ty) = pg_array_elem_col_type(ctx.ty(id).kind, array_hint) {
                let slot = binds.len();
                binds.push(BindRecipe::Array(*pid, elem_ty));
                if elem_ty == ColType::Decimal {
                    out.push_raw("(");
                    out.push_bind(slot);
                    out.push_raw(")::numeric[]");
                } else {
                    out.push_bind(slot);
                }
                return Ok(());
            }
            let slot = binds.len();
            binds.push(BindRecipe::Direct(*pid));
            if is_pg && ctx.ty(id).kind == ValueKind::Decimal {
                out.push_raw("(");
                out.push_bind(slot);
                out.push_raw(")::numeric");
            } else if dialect.capabilities().vector_as_text
                && matches!(ctx.ty(id).kind, ValueKind::Vector(_))
            {
                out.push_raw("(");
                out.push_bind(slot);
                out.push_raw(")::vector");
            } else {
                out.push_bind(slot);
            }
        }
        ExprNode::Not(x) => {
            out.push_raw("(NOT (");
            emit_expr_at(ctx, dialect, *x, col_prefix, array_depth, None, binds, out)?;
            out.push_raw("))");
        }
        ExprNode::And(items) | ExprNode::Or(items) => {
            let is_and = matches!(ctx.node(id), ExprNode::And(_));
            if ctx.is_fallible(id) {
                // SQL optimizers can reorder or extract AND/OR operands. CASE preserves
                // the evaluation order and the early decision of the LinqR expression.
                let (when, otherwise) = match (!bool_int, is_and) {
                    (true, true) => (") IS FALSE THEN FALSE", " ELSE TRUE END"),
                    (true, false) => (") IS TRUE THEN TRUE", " ELSE FALSE END"),
                    (false, true) => (") = 0 THEN 0", " ELSE 1 END"),
                    (false, false) => (") = 1 THEN 1", " ELSE 0 END"),
                };
                out.push_raw("CASE");
                for &child in items {
                    out.push_raw(" WHEN (");
                    emit_expr_at(
                        ctx,
                        dialect,
                        child,
                        col_prefix,
                        array_depth,
                        None,
                        binds,
                        out,
                    )?;
                    out.push_raw(when);
                }
                out.push_raw(otherwise);
            } else {
                let sep = if is_and { " AND " } else { " OR " };
                out.push_raw("(");
                for (idx, &child) in items.iter().enumerate() {
                    if idx > 0 {
                        out.push_raw(sep);
                    }
                    out.push_raw("(");
                    if array_depth == 0 {
                        emit_predicate(ctx, dialect, child, col_prefix, binds, out)?;
                    } else {
                        emit_expr_at(
                            ctx,
                            dialect,
                            child,
                            col_prefix,
                            array_depth,
                            None,
                            binds,
                            out,
                        )?;
                    }
                    out.push_raw(")");
                }
                out.push_raw(")");
            }
        }
        ExprNode::Cmp(op, l, r) => {
            let sym = match op {
                CmpOp::Eq => " = ",
                CmpOp::Ne => " != ",
                CmpOp::Lt => " < ",
                CmpOp::Le => " <= ",
                CmpOp::Gt => " > ",
                CmpOp::Ge => " >= ",
            };
            let ordered = op.is_ordered();
            let nullable = ctx.ty(*l).nullable || ctx.ty(*r).nullable;
            let hint = match (ctx.ty(*l).kind, ctx.ty(*r).kind) {
                (ValueKind::Array(ek), _) if ek != linqr::ir::ArrayElemKind::Empty => Some(ek),
                (_, ValueKind::Array(ek)) if ek != linqr::ir::ArrayElemKind::Empty => Some(ek),
                _ => None,
            };
            if nullable {
                out.push_raw("COALESCE((");
            } else {
                out.push_raw("(");
            }
            if ordered {
                emit_ranked_at(ctx, dialect, *l, col_prefix, array_depth, binds, out)?;
                out.push_raw(sym);
                emit_ranked_at(ctx, dialect, *r, col_prefix, array_depth, binds, out)?;
            } else {
                emit_binary_at(ctx, dialect, *l, col_prefix, array_depth, hint, binds, out)?;
                out.push_raw(sym);
                emit_expr_at(ctx, dialect, *r, col_prefix, array_depth, hint, binds, out)?;
            }
            if nullable {
                out.push_raw("), ");
                out.push_raw(false_lit);
                out.push_raw(")");
            } else {
                out.push_raw(")");
            }
        }
        ExprNode::Arith(op, l, r) => {
            emit_arith_expr(ctx, dialect, id, *op, *l, *r, col_prefix, binds, out)?;
        }
        ExprNode::VectorDistance { metric, lhs, rhs } => match dialect {
            RelationalDialect::SqliteChecked => {
                let udf = match metric {
                    linqr::VectorMetric::L2 => sqlite_udf::VEC_L2,
                    linqr::VectorMetric::Cosine => sqlite_udf::VEC_COSINE,
                    linqr::VectorMetric::InnerProduct => sqlite_udf::VEC_INNER,
                };
                out.push_raw(udf);
                out.push_raw("(");
                emit_expr(ctx, dialect, *lhs, col_prefix, binds, out)?;
                out.push_raw(", ");
                emit_expr(ctx, dialect, *rhs, col_prefix, binds, out)?;
                out.push_raw(")");
            }
            RelationalDialect::PostgresPgVector => match metric {
                linqr::VectorMetric::L2 => {
                    out.push_raw("(");
                    emit_expr(ctx, dialect, *lhs, col_prefix, binds, out)?;
                    out.push_raw(" <-> ");
                    emit_expr(ctx, dialect, *rhs, col_prefix, binds, out)?;
                    out.push_raw(")");
                }
                linqr::VectorMetric::Cosine => {
                    let mut raw = ChunkList::from_raw("(");
                    emit_expr(ctx, dialect, *lhs, col_prefix, binds, &mut raw)?;
                    raw.push_raw(" <=> ");
                    emit_expr(ctx, dialect, *rhs, col_prefix, binds, &mut raw)?;
                    raw.push_raw(")");
                    out.append(pg_check_finite_f64(raw));
                }
                linqr::VectorMetric::InnerProduct => {
                    out.push_raw("(-(");
                    emit_expr(ctx, dialect, *lhs, col_prefix, binds, out)?;
                    out.push_raw(" <#> ");
                    emit_expr(ctx, dialect, *rhs, col_prefix, binds, out)?;
                    out.push_raw("))");
                }
            },
            RelationalDialect::SqliteHeadless | RelationalDialect::Postgres => {
                return Err(RelationalShapeRefusal::UnsupportedOperator(
                    "vector distance",
                ));
            }
        },
        ExprNode::IsNull(x) => {
            out.push_raw("(");
            emit_expr(ctx, dialect, *x, col_prefix, binds, out)?;
            out.push_raw(" IS NULL)");
        }
        ExprNode::IsNotNull(x) => {
            out.push_raw("(");
            emit_expr(ctx, dialect, *x, col_prefix, binds, out)?;
            out.push_raw(" IS NOT NULL)");
        }
        ExprNode::EqNullable(l, r) => {
            let op_sql = if bool_int {
                " IS "
            } else {
                " IS NOT DISTINCT FROM "
            };
            let hint = match (ctx.ty(*l).kind, ctx.ty(*r).kind) {
                (ValueKind::Array(ek), _) if ek != linqr::ir::ArrayElemKind::Empty => Some(ek),
                (_, ValueKind::Array(ek)) if ek != linqr::ir::ArrayElemKind::Empty => Some(ek),
                _ => None,
            };
            out.push_raw("(");
            emit_binary_at(ctx, dialect, *l, col_prefix, array_depth, hint, binds, out)?;
            out.push_raw(op_sql);
            emit_expr_at(ctx, dialect, *r, col_prefix, array_depth, hint, binds, out)?;
            out.push_raw(")");
        }
        ExprNode::NeNullable(l, r) => {
            let op_sql = if bool_int {
                " IS NOT "
            } else {
                " IS DISTINCT FROM "
            };
            let hint = match (ctx.ty(*l).kind, ctx.ty(*r).kind) {
                (ValueKind::Array(ek), _) if ek != linqr::ir::ArrayElemKind::Empty => Some(ek),
                (_, ValueKind::Array(ek)) if ek != linqr::ir::ArrayElemKind::Empty => Some(ek),
                _ => None,
            };
            out.push_raw("(");
            emit_binary_at(ctx, dialect, *l, col_prefix, array_depth, hint, binds, out)?;
            out.push_raw(op_sql);
            emit_expr_at(ctx, dialect, *r, col_prefix, array_depth, hint, binds, out)?;
            out.push_raw(")");
        }
        ExprNode::Coalesce(l, r) => {
            out.push_raw("COALESCE(");
            emit_expr(ctx, dialect, *l, col_prefix, binds, out)?;
            out.push_raw(", ");
            emit_expr(ctx, dialect, *r, col_prefix, binds, out)?;
            out.push_raw(")");
        }
        ExprNode::Trim(x) => {
            out.push_raw(if is_pg { "BTRIM(" } else { "TRIM(" });
            emit_expr(ctx, dialect, *x, col_prefix, binds, out)?;
            out.push_raw(", '");
            out.push_raw(TRIM_WHITESPACE);
            out.push_raw("')");
        }
        ExprNode::Lower(x) => match dialect {
            RelationalDialect::SqliteChecked => {
                out.push_raw(sqlite_udf::LOWER);
                out.push_raw("(");
                emit_expr(ctx, dialect, *x, col_prefix, binds, out)?;
                out.push_raw(")");
            }
            RelationalDialect::Postgres | RelationalDialect::PostgresPgVector => {
                out.push_raw("(LOWER((");
                emit_expr(ctx, dialect, *x, col_prefix, binds, out)?;
                out.push_raw(") COLLATE \"und-x-icu\") COLLATE \"C\")");
            }
            RelationalDialect::SqliteHeadless => {
                return Err(RelationalShapeRefusal::UnsupportedOperator(
                    "Unicode case conversion requires managed SQLite",
                ));
            }
        },
        ExprNode::Upper(x) => match dialect {
            RelationalDialect::SqliteChecked => {
                out.push_raw(sqlite_udf::UPPER);
                out.push_raw("(");
                emit_expr(ctx, dialect, *x, col_prefix, binds, out)?;
                out.push_raw(")");
            }
            RelationalDialect::Postgres | RelationalDialect::PostgresPgVector => {
                out.push_raw("(UPPER((");
                emit_expr(ctx, dialect, *x, col_prefix, binds, out)?;
                out.push_raw(") COLLATE \"und-x-icu\") COLLATE \"C\")");
            }
            RelationalDialect::SqliteHeadless => {
                return Err(RelationalShapeRefusal::UnsupportedOperator(
                    "Unicode case conversion requires managed SQLite",
                ));
            }
        },
        ExprNode::ByteLen(x) => {
            if !bool_int {
                out.push_raw("OCTET_LENGTH(");
                emit_expr(ctx, dialect, *x, col_prefix, binds, out)?;
                out.push_raw(")");
            } else {
                out.push_raw("LENGTH(CAST(");
                emit_expr(ctx, dialect, *x, col_prefix, binds, out)?;
                out.push_raw(" AS BLOB))");
            }
        }
        ExprNode::CharCount(x) => {
            out.push_raw(if is_pg { "CHAR_LENGTH(" } else { "LENGTH(" });
            emit_expr(ctx, dialect, *x, col_prefix, binds, out)?;
            out.push_raw(")");
        }
        ExprNode::StartsWith(t, pid) => {
            let nullable = ctx.ty(*t).nullable;
            if nullable {
                out.push_raw("COALESCE(");
            }
            if !bool_int {
                out.push_raw("STARTS_WITH(");
                emit_expr(ctx, dialect, *t, col_prefix, binds, out)?;
                let slot = binds.len();
                binds.push(BindRecipe::Direct(*pid));
                out.push_raw(", ");
                out.push_bind(slot);
                out.push_raw(")");
            } else {
                out.push_raw("(INSTR(");
                emit_expr(ctx, dialect, *t, col_prefix, binds, out)?;
                let slot = binds.len();
                binds.push(BindRecipe::Direct(*pid));
                out.push_raw(", ");
                out.push_bind(slot);
                out.push_raw(") = 1)");
            }
            if nullable {
                out.push_raw(", ");
                out.push_raw(false_lit);
                out.push_raw(")");
            }
        }
        ExprNode::EndsWith(t, pid) => {
            // Single-evaluation suffix check:
            // - Postgres: RIGHT(lhs, CHAR_LENGTH($s)) returns the last N chars (or all of lhs
            //   if shorter, which can never equal $s; and "" when N = 0).
            // - SQLite: SUBSTR(lhs, -LENGTH(?s), LENGTH(?s)) returns the last N chars (or all
            //   of lhs if shorter, and "" when N = 0).
            let nullable = ctx.ty(*t).nullable;
            if nullable {
                out.push_raw("COALESCE(");
            }
            out.push_raw("(");
            match dialect {
                RelationalDialect::Postgres | RelationalDialect::PostgresPgVector => {
                    out.push_raw("(RIGHT(");
                    emit_expr(ctx, dialect, *t, col_prefix, binds, out)?;
                    let slot = binds.len();
                    binds.push(BindRecipe::Direct(*pid));
                    out.push_raw(", CHAR_LENGTH(");
                    out.push_bind(slot);
                    out.push_raw(")) COLLATE \"C\") = (");
                    out.push_bind(slot);
                    out.push_raw(" COLLATE \"C\")");
                }
                RelationalDialect::SqliteHeadless | RelationalDialect::SqliteChecked => {
                    out.push_raw("(SUBSTR(");
                    emit_expr(ctx, dialect, *t, col_prefix, binds, out)?;
                    let slot = binds.len();
                    binds.push(BindRecipe::Direct(*pid));
                    out.push_raw(", -LENGTH(");
                    out.push_bind(slot);
                    out.push_raw("), LENGTH(");
                    out.push_bind(slot);
                    out.push_raw(")) COLLATE BINARY) = (");
                    out.push_bind(slot);
                    out.push_raw(" COLLATE BINARY)");
                }
            }
            out.push_raw(")");
            if nullable {
                out.push_raw(", ");
                out.push_raw(false_lit);
                out.push_raw(")");
            }
        }
        ExprNode::Matches(..) => return Err(RelationalShapeRefusal::TextPattern),
        ExprNode::Contains(t, pid) => {
            let nullable = ctx.ty(*t).nullable;
            if nullable {
                out.push_raw("COALESCE(");
            }
            out.push_raw(if !bool_int { "(STRPOS(" } else { "(INSTR(" });
            emit_expr(ctx, dialect, *t, col_prefix, binds, out)?;
            let slot = binds.len();
            binds.push(BindRecipe::Direct(*pid));
            out.push_raw(", ");
            out.push_bind(slot);
            out.push_raw(") > 0)");
            if nullable {
                out.push_raw(", ");
                out.push_raw(false_lit);
                out.push_raw(")");
            }
        }
        ExprNode::InSet(value, pid) => {
            let ty = ctx.ty(*value);
            if matches!(ty.kind, ValueKind::Array(_)) {
                return Err(RelationalShapeRefusal::UnsupportedOperator(
                    "array membership list",
                ));
            }
            if dialect == RelationalDialect::SqliteHeadless && ty.kind == ValueKind::F64 {
                return Err(RelationalShapeRefusal::FloatMembership);
            }
            let simple_col = matches!(
                ctx.node(*value),
                ExprNode::Field(_) | ExprNode::GroupSlot { .. }
            );
            let operand = render_expr(ctx, dialect, *value, col_prefix, binds)?;
            emit_in_set(
                dialect,
                ty,
                operand,
                simple_col,
                ctx.is_fallible(*value),
                *pid,
                binds,
                out,
            );
        }
        ExprNode::CaseWhen { arms, else_expr } => {
            out.push_raw("CASE");
            for &(cond, val) in arms {
                out.push_raw(" WHEN ");
                emit_expr(ctx, dialect, cond, col_prefix, binds, out)?;
                out.push_raw(" THEN ");
                emit_expr(ctx, dialect, val, col_prefix, binds, out)?;
            }
            out.push_raw(" ELSE ");
            emit_expr(ctx, dialect, *else_expr, col_prefix, binds, out)?;
            out.push_raw(" END");
        }
        ExprNode::GroupSlot {
            generation, slot, ..
        } => {
            if !col_prefix.is_empty() {
                out.push_raw(col_prefix);
                out.push_raw(".");
            }
            out.push_raw(&format!("{}g{generation}_{slot}", ctx.syn));
        }
        ExprNode::ArrayElem { depth, ty } => {
            let alias = format!("{}el{depth}", ctx.syn);
            if is_pg {
                out.push_raw(&format!("{alias}.__v"));
            } else if dialect == RelationalDialect::SqliteChecked {
                match ty.kind {
                    ValueKind::F64 => {
                        out.push_raw(sqlite_udf::F64);
                        out.push_raw(&format!("({alias}.value)"));
                    }
                    ValueKind::Uuid | ValueKind::Decimal => {
                        out.push_raw(&format!("UNHEX({alias}.value)"));
                    }
                    _ => out.push_raw(&format!("{alias}.value")),
                }
            } else {
                return Err(RelationalShapeRefusal::UnsupportedOperator("array column"));
            }
        }
        ExprNode::ArrayLen(arr) => {
            if is_pg {
                out.push_raw("(cardinality(");
                emit_expr_at(
                    ctx,
                    dialect,
                    *arr,
                    col_prefix,
                    array_depth,
                    None,
                    binds,
                    out,
                )?;
                out.push_raw("))::bigint");
            } else if dialect == RelationalDialect::SqliteChecked {
                out.push_raw("json_array_length(");
                emit_expr_at(
                    ctx,
                    dialect,
                    *arr,
                    col_prefix,
                    array_depth,
                    None,
                    binds,
                    out,
                )?;
                out.push_raw(")");
            } else {
                return Err(RelationalShapeRefusal::UnsupportedOperator("array length"));
            }
        }
        ExprNode::ArrayContains(arr, elem) => {
            if is_pg {
                out.push_raw("COALESCE((");
                emit_expr_at(
                    ctx,
                    dialect,
                    *elem,
                    col_prefix,
                    array_depth,
                    None,
                    binds,
                    out,
                )?;
                out.push_raw(") = ANY(");
                emit_expr_at(
                    ctx,
                    dialect,
                    *arr,
                    col_prefix,
                    array_depth,
                    None,
                    binds,
                    out,
                )?;
                out.push_raw("), FALSE)");
            } else if dialect == RelationalDialect::SqliteChecked {
                let alias = format!("{}ac{array_depth}", ctx.syn);
                let elem_kind = ctx.ty(*elem).kind;
                out.push_raw("EXISTS (SELECT 1 FROM json_each(");
                emit_expr_at(
                    ctx,
                    dialect,
                    *arr,
                    col_prefix,
                    array_depth,
                    None,
                    binds,
                    out,
                )?;
                out.push_raw(&format!(") AS {alias} WHERE "));
                match elem_kind {
                    ValueKind::Uuid | ValueKind::Decimal => {
                        out.push_raw(&format!("{alias}.value = HEX("));
                        emit_expr_at(
                            ctx,
                            dialect,
                            *elem,
                            col_prefix,
                            array_depth,
                            None,
                            binds,
                            out,
                        )?;
                        out.push_raw(")");
                    }
                    ValueKind::F64 => {
                        out.push_raw(sqlite_udf::F64);
                        out.push_raw(&format!("({alias}.value) = ("));
                        emit_expr_at(
                            ctx,
                            dialect,
                            *elem,
                            col_prefix,
                            array_depth,
                            None,
                            binds,
                            out,
                        )?;
                        out.push_raw(")");
                    }
                    ValueKind::Str | ValueKind::Enum(_) => {
                        out.push_raw(&format!("({alias}.value COLLATE BINARY) = ("));
                        emit_expr_at(
                            ctx,
                            dialect,
                            *elem,
                            col_prefix,
                            array_depth,
                            None,
                            binds,
                            out,
                        )?;
                        out.push_raw(")");
                    }
                    _ => {
                        out.push_raw(&format!("{alias}.value = ("));
                        emit_expr_at(
                            ctx,
                            dialect,
                            *elem,
                            col_prefix,
                            array_depth,
                            None,
                            binds,
                            out,
                        )?;
                        out.push_raw(")");
                    }
                }
                out.push_raw(")");
            } else {
                return Err(RelationalShapeRefusal::UnsupportedOperator(
                    "array contains",
                ));
            }
        }
        ExprNode::ArrayAny { array, pred, .. } => {
            let alias = format!("{}el{array_depth}", ctx.syn);
            if is_pg {
                out.push_raw("EXISTS (SELECT 1 FROM unnest(");
                emit_expr_at(
                    ctx,
                    dialect,
                    *array,
                    col_prefix,
                    array_depth,
                    None,
                    binds,
                    out,
                )?;
                out.push_raw(&format!(") AS {alias}(__v) WHERE ("));
                emit_expr_at(
                    ctx,
                    dialect,
                    *pred,
                    col_prefix,
                    array_depth + 1,
                    None,
                    binds,
                    out,
                )?;
                out.push_raw("))");
            } else if dialect == RelationalDialect::SqliteChecked {
                out.push_raw("EXISTS (SELECT 1 FROM json_each(");
                emit_expr_at(
                    ctx,
                    dialect,
                    *array,
                    col_prefix,
                    array_depth,
                    None,
                    binds,
                    out,
                )?;
                out.push_raw(&format!(") AS {alias} WHERE ("));
                emit_expr_at(
                    ctx,
                    dialect,
                    *pred,
                    col_prefix,
                    array_depth + 1,
                    None,
                    binds,
                    out,
                )?;
                out.push_raw("))");
            } else {
                return Err(RelationalShapeRefusal::UnsupportedOperator(
                    "array quantifier",
                ));
            }
        }
        ExprNode::ArrayAll { array, pred, .. } => {
            let alias = format!("{}el{array_depth}", ctx.syn);
            let arr_alias = format!("{}arr{array_depth}", ctx.syn);
            let nullable = ctx.ty(*array).nullable;
            if is_pg {
                if nullable {
                    out.push_raw("EXISTS (SELECT 1 FROM (SELECT (");
                    emit_expr_at(
                        ctx,
                        dialect,
                        *array,
                        col_prefix,
                        array_depth,
                        None,
                        binds,
                        out,
                    )?;
                    out.push_raw(&format!(
                        ") AS __a) AS {arr_alias} WHERE {arr_alias}.__a IS NOT NULL AND NOT EXISTS (SELECT 1 FROM unnest({arr_alias}.__a) AS {alias}(__v) WHERE NOT COALESCE(("
                    ));
                    emit_expr_at(
                        ctx,
                        dialect,
                        *pred,
                        col_prefix,
                        array_depth + 1,
                        None,
                        binds,
                        out,
                    )?;
                    out.push_raw("), FALSE)))");
                } else {
                    out.push_raw("NOT EXISTS (SELECT 1 FROM unnest(");
                    emit_expr_at(
                        ctx,
                        dialect,
                        *array,
                        col_prefix,
                        array_depth,
                        None,
                        binds,
                        out,
                    )?;
                    out.push_raw(&format!(") AS {alias}(__v) WHERE NOT COALESCE(("));
                    emit_expr_at(
                        ctx,
                        dialect,
                        *pred,
                        col_prefix,
                        array_depth + 1,
                        None,
                        binds,
                        out,
                    )?;
                    out.push_raw("), FALSE))");
                }
            } else if dialect == RelationalDialect::SqliteChecked {
                if nullable {
                    out.push_raw("EXISTS (SELECT 1 FROM (SELECT (");
                    emit_expr_at(
                        ctx,
                        dialect,
                        *array,
                        col_prefix,
                        array_depth,
                        None,
                        binds,
                        out,
                    )?;
                    out.push_raw(&format!(
                        ") AS __a) AS {arr_alias} WHERE {arr_alias}.__a IS NOT NULL AND NOT EXISTS (SELECT 1 FROM json_each({arr_alias}.__a) AS {alias} WHERE NOT COALESCE(("
                    ));
                    emit_expr_at(
                        ctx,
                        dialect,
                        *pred,
                        col_prefix,
                        array_depth + 1,
                        None,
                        binds,
                        out,
                    )?;
                    out.push_raw("), 0)))");
                } else {
                    out.push_raw("NOT EXISTS (SELECT 1 FROM json_each(");
                    emit_expr_at(
                        ctx,
                        dialect,
                        *array,
                        col_prefix,
                        array_depth,
                        None,
                        binds,
                        out,
                    )?;
                    out.push_raw(&format!(") AS {alias} WHERE NOT COALESCE(("));
                    emit_expr_at(
                        ctx,
                        dialect,
                        *pred,
                        col_prefix,
                        array_depth + 1,
                        None,
                        binds,
                        out,
                    )?;
                    out.push_raw("), 0))");
                }
            } else {
                return Err(RelationalShapeRefusal::UnsupportedOperator(
                    "array quantifier",
                ));
            }
        }
        _ => {
            return Err(RelationalShapeRefusal::UnsupportedOperator(
                "unhandled expression node",
            ));
        }
    }
    Ok(())
}

pub(super) fn emit_binary(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
    out: &mut ChunkList,
) -> Result<(), RelationalShapeRefusal> {
    emit_binary_at(ctx, dialect, id, col_prefix, 0, None, binds, out)
}

#[allow(clippy::too_many_arguments)]
fn emit_binary_at(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    array_depth: u16,
    array_hint: Option<linqr::ir::ArrayElemKind>,
    binds: &mut Vec<BindRecipe>,
    out: &mut ChunkList,
) -> Result<(), RelationalShapeRefusal> {
    if matches!(ctx.ty(id).kind, ValueKind::Str | ValueKind::Enum(_)) {
        match dialect {
            RelationalDialect::Postgres | RelationalDialect::PostgresPgVector => {
                out.push_raw("(");
                emit_expr_at(
                    ctx,
                    dialect,
                    id,
                    col_prefix,
                    array_depth,
                    array_hint,
                    binds,
                    out,
                )?;
                out.push_raw(" COLLATE \"C\")");
            }
            RelationalDialect::SqliteHeadless | RelationalDialect::SqliteChecked => {
                emit_expr_at(
                    ctx,
                    dialect,
                    id,
                    col_prefix,
                    array_depth,
                    array_hint,
                    binds,
                    out,
                )?;
                out.push_raw(" COLLATE BINARY");
            }
        }
        return Ok(());
    }
    emit_expr_at(
        ctx,
        dialect,
        id,
        col_prefix,
        array_depth,
        array_hint,
        binds,
        out,
    )
}

pub(super) fn render_binary(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let mut out = ChunkList::new();
    emit_binary(ctx, dialect, id, col_prefix, binds, &mut out)?;
    Ok(out)
}

pub(super) fn emit_ranked(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
    out: &mut ChunkList,
) -> Result<(), RelationalShapeRefusal> {
    emit_ranked_at(ctx, dialect, id, col_prefix, 0, binds, out)
}

fn emit_ranked_at(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    array_depth: u16,
    binds: &mut Vec<BindRecipe>,
    out: &mut ChunkList,
) -> Result<(), RelationalShapeRefusal> {
    match ctx.ty(id).enum_meta().map(|m| m.variants) {
        None => emit_binary_at(ctx, dialect, id, col_prefix, array_depth, None, binds, out),
        Some(variants) => {
            out.push_raw("CASE ");
            emit_binary_at(ctx, dialect, id, col_prefix, array_depth, None, binds, out)?;
            for (i, v) in variants.iter().enumerate() {
                let value = v.replace('\'', "''");
                out.push_raw(&format!(" WHEN '{value}' THEN {i}"));
            }
            out.push_raw(" END");
            Ok(())
        }
    }
}

pub(super) fn render_ranked(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let mut out = ChunkList::new();
    emit_ranked(ctx, dialect, id, col_prefix, binds, &mut out)?;
    Ok(out)
}

pub(super) fn emit_order(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    ordering: &PhysicalOrdering,
    alias: &str,
    binds: &mut Vec<BindRecipe>,
    out: &mut ChunkList,
) -> Result<(), RelationalShapeRefusal> {
    if let PhysicalOrdering::By(keys) = ordering {
        for (idx, key) in keys.iter().enumerate() {
            if idx > 0 {
                out.push_raw(", ");
            }
            if dialect.capabilities().pgvector
                && key.dir == SortDir::Desc
                && let ExprNode::VectorDistance {
                    metric: linqr::VectorMetric::InnerProduct,
                    lhs,
                    rhs,
                } = ctx.node(key.expr)
            {
                // `pgvector` HNSW/IVFFlat `vector_ip_ops` indexes accelerate `ORDER BY col <#> $1 ASC`,
                // which orders descending inner product with NULLs last identically to `-(col <#> $1) DESC NULLS LAST`.
                out.push_raw("(");
                emit_expr(ctx, dialect, *lhs, alias, binds, out)?;
                out.push_raw(" <#> ");
                emit_expr(ctx, dialect, *rhs, alias, binds, out)?;
                out.push_raw(") ASC NULLS LAST");
                continue;
            }
            emit_ranked(ctx, dialect, key.expr, alias, binds, out)?;
            out.push_raw(match key.dir {
                SortDir::Asc => " ASC NULLS FIRST",
                SortDir::Desc => " DESC NULLS LAST",
            });
        }
    }
    Ok(())
}

pub(super) fn render_order(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    ordering: &PhysicalOrdering,
    alias: &str,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let mut out = ChunkList::new();
    emit_order(ctx, dialect, ordering, alias, binds, &mut out)?;
    Ok(out)
}
