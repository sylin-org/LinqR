use super::*;

/// Lower a rule to an unqualified predicate and its current parameters.
/// A window, projection or aggregate cannot enter this boundary.
pub fn compile_relational_where<T: linqr::Queryable>(
    rule: &linqr::Rule<T>,
    dialect: RelationalDialect,
    refusal: impl FnOnce(RelationalShapeRefusal) -> crate::StorageError,
) -> Result<(ChunkList, Vec<BindRecipe>, Vec<linqr::ir::Scalar>), crate::StorageError> {
    let (tpl, params) = crate::lower_to_physical(None, rule, linqr::Fetch::All)?;
    let mut binds = Vec::new();
    let entity_cols = tpl
        .schema
        .columns
        .iter()
        .map(sql_col_ident)
        .collect::<Vec<_>>();
    let ctx = ExprCtx {
        schema: tpl.schema,
        nodes: &tpl.nodes,
        base_cols: &entity_cols,
        syn: "__",
    };
    let chunks = match tpl.blocks[0].filter {
        Some(expr) => render_predicate(&ctx, dialect, expr, "", &mut binds).map_err(refusal)?,
        None => ChunkList::from_raw(if dialect.bool_as_integer() {
            "1 = 1"
        } else {
            "TRUE"
        }),
    };
    Ok((chunks, binds, params))
}

// SQLite matches partial index predicates syntactically. The same non-null Boolean
// can be a bare flag in a partial index or a leading equality key in a composite
// index. Preserve both forms in predicate positions on the 0/1 storage domain.
pub(super) fn emit_predicate(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
    out: &mut ChunkList,
) -> Result<(), RelationalShapeRefusal> {
    if dialect.bool_as_integer()
        && matches!(ctx.node(id), ExprNode::Field(_))
        && ctx.ty(id).kind == ValueKind::Bool
        && !ctx.ty(id).nullable
    {
        out.push_raw("(");
        emit_expr(ctx, dialect, id, col_prefix, binds, out)?;
        out.push_raw(" AND ");
        emit_expr(ctx, dialect, id, col_prefix, binds, out)?;
        out.push_raw(" = 1)");
        return Ok(());
    }
    emit_expr(ctx, dialect, id, col_prefix, binds, out)
}

pub(super) fn render_predicate(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let mut out = ChunkList::new();
    emit_predicate(ctx, dialect, id, col_prefix, binds, &mut out)?;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_in_set(
    dialect: RelationalDialect,
    ty: ValueType,
    operand: ChunkList,
    simple_col: bool,
    checked: bool,
    pid: ParamId,
    binds: &mut Vec<BindRecipe>,
    out: &mut ChunkList,
) {
    let slot = binds.len();
    let pg = dialect.is_pg();
    if pg {
        let array = match ty.kind {
            ValueKind::Uuid => Some(ColType::Uuid),
            ValueKind::Date => Some(ColType::Date),
            ValueKind::Timestamp => Some(ColType::Timestamp),
            _ => None,
        };
        if let Some(column) = array {
            binds.push(BindRecipe::Array(pid, column));
            out.push_raw("(array_position(");
            out.push_bind(slot);
            out.push_raw(", ");
            out.append(operand);
            out.push_raw(") IS NOT NULL)");
            return;
        }
    }
    binds.push(BindRecipe::JsonArray(pid));
    // For nullable complex/parameter-bearing expressions, bind the operand once via a
    // single-row scalar subquery so parameters and fallible subexpressions are never
    // emitted or evaluated twice.
    let bind_once = ty.nullable && !simple_col;
    let val_expr = if bind_once {
        out.push_raw("(SELECT ");
        ChunkList::from_raw("_e._v")
    } else {
        operand.clone()
    };
    if ty.nullable {
        out.push_raw("(CASE WHEN ");
        out.append(val_expr.clone());
        out.push_raw(if pg {
            " IS NULL THEN EXISTS (SELECT 1 FROM jsonb_array_elements("
        } else {
            " IS NULL THEN EXISTS (SELECT 1 FROM json_each("
        });
        out.push_bind(slot);
        out.push_raw(if pg {
            "::jsonb) AS _e WHERE jsonb_typeof(_e) = 'null') ELSE "
        } else {
            ") WHERE type = 'null') ELSE "
        });
    }
    out.push_raw("COALESCE(");
    if pg {
        let (prefix, suffix, item, kind) = match ty.kind {
            ValueKind::Bytes => ("UPPER(ENCODE(", ", 'hex'))", "_e #>> '{}'", "string"),
            ValueKind::Str | ValueKind::Enum(_) => {
                ("(", " COLLATE \"C\")", "_e #>> '{}'", "string")
            }
            ValueKind::Bool => ("", "", "(_e)::boolean", "boolean"),
            ValueKind::F64 => ("", "", "(_e)::double precision", "number"),
            ValueKind::I64 | ValueKind::U64 | ValueKind::Duration => {
                ("", "", "(_e)::bigint", "number")
            }
            ValueKind::Decimal | ValueKind::Vector(_) => ("", "", "", ""),
            _ => unreachable!("membership requires a scalar operand"),
        };
        out.push_raw(prefix);
        out.append(val_expr);
        out.push_raw(suffix);
        // An empty IN subquery can suppress evaluation of its left expression.
        // A scalar array comparison evaluates both operands, even for an empty array.
        out.push_raw(if checked { " = ANY(ARRAY(" } else { " IN (" });
        if ty.kind == ValueKind::Decimal {
            out.push_raw("SELECT (_e)::numeric FROM jsonb_array_elements_text(");
            out.push_bind(slot);
            out.push_raw("::jsonb) AS _e WHERE _e IS NOT NULL");
        } else if matches!(ty.kind, ValueKind::Vector(_)) {
            out.push_raw("SELECT (_e)::vector FROM jsonb_array_elements_text(");
            out.push_bind(slot);
            out.push_raw("::jsonb) AS _e WHERE _e IS NOT NULL");
        } else {
            out.push_raw(&format!("SELECT {item} FROM jsonb_array_elements("));
            out.push_bind(slot);
            out.push_raw(&format!("::jsonb) AS _e WHERE jsonb_typeof(_e) = '{kind}'"));
        }
        if checked {
            out.push_raw(")");
        }
        out.push_raw("), FALSE)");
    } else {
        let hex = matches!(
            ty.kind,
            ValueKind::Bytes | ValueKind::Uuid | ValueKind::Decimal | ValueKind::Vector(_)
        );
        if hex {
            out.push_raw("HEX(");
        }
        out.append(val_expr);
        if hex {
            out.push_raw(")");
        }
        if matches!(ty.kind, ValueKind::Str | ValueKind::Enum(_)) {
            out.push_raw(" COLLATE BINARY");
        }
        out.push_raw(" IN (SELECT ");
        if ty.kind == ValueKind::F64 {
            out.push_raw(sqlite_udf::F64);
            out.push_raw("(value)");
        } else {
            out.push_raw("value");
        }
        out.push_raw(" FROM json_each(");
        out.push_bind(slot);
        out.push_raw(")), 0)");
    }
    if ty.nullable {
        out.push_raw(" END)");
    }
    if bind_once {
        out.push_raw(if pg {
            " FROM LATERAL (SELECT "
        } else {
            " FROM (SELECT "
        });
        out.append(operand);
        out.push_raw(" AS _v) AS _e)");
    }
}
