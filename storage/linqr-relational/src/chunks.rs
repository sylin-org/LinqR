//! Value-free SQL chunk compilation and parameter binding shared across relational adapters.

use crate::{column_name, table_name};
use linqr::entity::ColType;
use linqr::ir::{
    AggregateOp, ArithOp, CmpOp, EncodeError, ExprId, ExprNode, GroupSlot, ParamId, Scalar,
    SortDir, ValueKind,
};
use linqr_storage::{
    GroupSegment, PhysicalOrdering, PhysicalTemplate, PhysicalWindow, ProjectionShape, QueryBlock,
    TerminalDemand, ValueType,
};

/// Parameter placeholder rendering convention for textual SQL inspection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceholderStyle {
    /// SQLite numbered placeholders (`?1`, `?2`, ...).
    QuestionNumbered,
    /// PostgreSQL numbered placeholders (`$1`, `$2`, ...).
    DollarNumbered,
}

/// Declarative parameter binding recipe. Stores no runtime [`Scalar`] values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindRecipe {
    Direct(ParamId),
    JsonArray(ParamId),
}

/// One structural segment of a compiled SQL template: literal SQL syntax or a 0-based slot into `binds`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqlChunk {
    Raw(String),
    Bind(usize),
}

/// Coalesced list of [`SqlChunk`]s.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChunkList(Vec<SqlChunk>);

impl ChunkList {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    pub fn from_raw(s: impl Into<String>) -> Self {
        let s = s.into();
        if s.is_empty() {
            Self(Vec::new())
        } else {
            Self(vec![SqlChunk::Raw(s)])
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn as_slice(&self) -> &[SqlChunk] {
        &self.0
    }

    pub fn into_vec(self) -> Vec<SqlChunk> {
        self.0
    }

    pub fn push_raw(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(SqlChunk::Raw(last)) = self.0.last_mut() {
            last.push_str(text);
        } else {
            self.0.push(SqlChunk::Raw(text.to_owned()));
        }
    }

    pub fn push_bind(&mut self, slot: usize) {
        self.0.push(SqlChunk::Bind(slot));
    }

    pub fn append(&mut self, other: ChunkList) {
        for chunk in other.0 {
            match chunk {
                SqlChunk::Raw(s) => self.push_raw(&s),
                SqlChunk::Bind(slot) => self.push_bind(slot),
            }
        }
    }

    pub fn join(lists: Vec<ChunkList>, sep: &str) -> Self {
        let mut out = Self::new();
        for (idx, item) in lists.into_iter().enumerate() {
            if idx > 0 {
                out.push_raw(sep);
            }
            out.append(item);
        }
        out
    }

    pub fn render(&self, style: PlaceholderStyle) -> String {
        use std::fmt::Write;
        let mut sql = String::new();
        for chunk in &self.0 {
            match chunk {
                SqlChunk::Raw(raw) => sql.push_str(raw),
                SqlChunk::Bind(slot) => match style {
                    PlaceholderStyle::QuestionNumbered => {
                        write!(sql, "?{}", slot + 1).unwrap();
                    }
                    PlaceholderStyle::DollarNumbered => {
                        write!(sql, "${}", slot + 1).unwrap();
                    }
                },
            }
        }
        sql
    }
}

/// Dialect syntax profile for relational compilation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelationalDialect {
    /// Standard SQLite syntax without connection-registered arithmetic UDFs.
    SqliteHeadless,
    /// Managed SQLite syntax calling `_linqr_add` / `_linqr_sub` / `_linqr_mul` / `_linqr_div`
    /// for checked 64-bit integer arithmetic and `_linqr_sum` for checked single-pass sums.
    SqliteChecked,
    /// PostgreSQL syntax (`$1`, `COLLATE "C"`, `IS NOT DISTINCT FROM`, `OCTET_LENGTH`,
    /// `CHAR_LENGTH`, `STARTS_WITH`, `jsonb_array_elements`, `OFFSET n`).
    Postgres,
}

impl RelationalDialect {
    pub fn placeholder_style(self) -> PlaceholderStyle {
        match self {
            Self::SqliteHeadless | Self::SqliteChecked => PlaceholderStyle::QuestionNumbered,
            Self::Postgres => PlaceholderStyle::DollarNumbered,
        }
    }

    pub fn bool_as_integer(self) -> bool {
        matches!(self, Self::SqliteHeadless | Self::SqliteChecked)
    }
}

/// Value-free compiled relational template ready for caching and binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledRelational {
    pub chunks: ChunkList,
    pub binds: Vec<BindRecipe>,
    pub outputs: Vec<ValueType>,
}

impl CompiledRelational {
    pub fn render_sql(&self, style: PlaceholderStyle) -> String {
        self.chunks.render(style)
    }
}

/// Structural reason why a relational compiler declined a template shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelationalShapeRefusal {
    UncheckedStandaloneSum,
    SummaryShape,
}

/// Compiles a value-free [`PhysicalTemplate`] into a [`CompiledRelational`] chunk list.
pub fn compile_relational(
    tpl: &PhysicalTemplate,
    dialect: RelationalDialect,
    count_output: bool,
) -> Result<CompiledRelational, RelationalShapeRefusal> {
    let mut binds = Vec::new();
    let entity_cols = tpl
        .schema
        .columns
        .iter()
        .map(column_name)
        .collect::<Vec<_>>();

    let mut current_from = ChunkList::from_raw(format!("{} AS _q0", table_name(tpl.schema)));
    let mut current_alias = String::from("_q0");
    let mut current_cols = entity_cols;
    let mut alias_seq = 1usize;

    for seg in &tpl.groups {
        compile_group_segment(
            tpl,
            dialect,
            seg,
            &mut current_from,
            &mut current_alias,
            &mut current_cols,
            &mut alias_seq,
            &mut binds,
        )?;
    }

    let current_cols_sql = current_cols.join(", ");
    let total_blocks = tpl.blocks.len();
    for block in &tpl.blocks[..total_blocks - 1] {
        let sub = render_block_subquery(
            tpl,
            dialect,
            block,
            current_from,
            &current_alias,
            ChunkList::from_raw(&current_cols_sql),
            None,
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

    let last_block = &tpl.blocks[total_blocks - 1];
    let chunks = match &tpl.demand {
        TerminalDemand::Rows(proj) | TerminalDemand::First(proj) => {
            let mut select_cols = match proj {
                ProjectionShape::AllEntityColumns => ChunkList::from_raw(&current_cols_sql),
                ProjectionShape::Exprs(exprs) => {
                    let mut cols = Vec::with_capacity(exprs.len());
                    for &e in exprs {
                        cols.push(render_expr(tpl, dialect, e, &current_alias, &mut binds)?);
                    }
                    ChunkList::join(cols, ", ")
                }
            };
            if count_output {
                select_cols.push_raw(", COUNT(*) OVER ()");
            }
            render_block_subquery(
                tpl,
                dialect,
                last_block,
                current_from,
                &current_alias,
                select_cols,
                None,
                &mut binds,
            )?
        }
        TerminalDemand::Aggregate(ops) => {
            let (agg_from, agg_alias, inline_filter) = if last_block.window != PhysicalWindow::Unbounded {
                let sub = render_block_subquery(
                    tpl,
                    dialect,
                    last_block,
                    current_from,
                    &current_alias,
                    ChunkList::from_raw(&current_cols_sql),
                    None,
                    &mut binds,
                )?;
                let next_alias = format!("_q{alias_seq}");
                let mut next_from = ChunkList::from_raw("(");
                next_from.append(sub);
                next_from.push_raw(&format!(") AS {next_alias}"));
                (next_from, next_alias, None)
            } else {
                (current_from, current_alias, last_block.filter)
            };
            let mut select_parts = Vec::with_capacity(ops.len());
            for &op in ops {
                select_parts.push(render_aggregate_op(
                    tpl,
                    dialect,
                    op,
                    &agg_alias,
                    &last_block.ordering,
                    &mut binds,
                )?);
            }
            let mut s = ChunkList::from_raw("SELECT ");
            s.append(ChunkList::join(select_parts, ", "));
            s.push_raw(" FROM ");
            s.append(agg_from);
            if let Some(fid) = inline_filter {
                s.push_raw(" WHERE ");
                s.append(render_expr(tpl, dialect, fid, &agg_alias, &mut binds)?);
            }
            s
        }
        TerminalDemand::Count => {
            if last_block.window == PhysicalWindow::Unbounded && total_blocks == 1 && tpl.groups.is_empty() {
                let mut s = ChunkList::from_raw("SELECT COUNT(*) FROM ");
                s.append(current_from);
                if let Some(fid) = last_block.filter {
                    s.push_raw(" WHERE ");
                    s.append(render_expr(tpl, dialect, fid, &current_alias, &mut binds)?);
                }
                s
            } else {
                let sub = render_block_subquery(
                    tpl,
                    dialect,
                    last_block,
                    current_from,
                    &current_alias,
                    ChunkList::from_raw("1"),
                    None,
                    &mut binds,
                )?;
                let mut s = ChunkList::from_raw("SELECT COUNT(*) FROM (");
                s.append(sub);
                s.push_raw(") AS _cnt");
                s
            }
        }
        TerminalDemand::Exists => {
            let sub = render_block_subquery(
                tpl,
                dialect,
                last_block,
                current_from,
                &current_alias,
                ChunkList::from_raw("1"),
                None,
                &mut binds,
            )?;
            let mut s = ChunkList::from_raw("SELECT EXISTS(");
            s.append(sub);
            s.push_raw(")");
            s
        }
    };

    Ok(CompiledRelational {
        chunks,
        binds,
        outputs: tpl.output_types(),
    })
}

/// Compiles a standalone `WHERE` predicate fragment for a single-block filter-only template.
pub fn compile_relational_where(
    tpl: &PhysicalTemplate,
    dialect: RelationalDialect,
) -> Result<(ChunkList, Vec<BindRecipe>), RelationalShapeRefusal> {
    let mut binds = Vec::new();
    let chunks = match tpl.blocks[0].filter {
        Some(expr) => render_expr(tpl, dialect, expr, "", &mut binds)?,
        None => ChunkList::from_raw(match dialect {
            RelationalDialect::Postgres => "TRUE",
            RelationalDialect::SqliteHeadless | RelationalDialect::SqliteChecked => "1 = 1",
        }),
    };
    Ok((chunks, binds))
}

#[allow(clippy::too_many_arguments)]
fn compile_group_segment(
    tpl: &PhysicalTemplate,
    dialect: RelationalDialect,
    seg: &GroupSegment,
    current_from: &mut ChunkList,
    current_alias: &mut String,
    current_cols: &mut Vec<String>,
    alias_seq: &mut usize,
    binds: &mut Vec<BindRecipe>,
) -> Result<(), RelationalShapeRefusal> {
    let cols_sql = current_cols.join(", ");
    let seg_len = seg.blocks.len();
    for block in &seg.blocks[..seg_len - 1] {
        let sub = render_block_subquery(
            tpl,
            dialect,
            block,
            std::mem::take(current_from),
            current_alias,
            ChunkList::from_raw(&cols_sql),
            None,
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
    let mut inline_filter = if last_block.window != PhysicalWindow::Unbounded {
        let sub = render_block_subquery(
            tpl,
            dialect,
            last_block,
            std::mem::take(current_from),
            current_alias,
            ChunkList::from_raw(&cols_sql),
            None,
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
        last_block.filter
    };

    // Pre-project any non-column group key expressions once so bound parameter placeholders are
    // never duplicated between SELECT and GROUP BY (required by PostgreSQL's GROUP BY validator).
    let has_computed_key = seg
        .group
        .keys
        .iter()
        .any(|&k| !matches!(tpl.node(k), ExprNode::Field(_) | ExprNode::GroupSlot { .. }));
    if has_computed_key {
        let mut pre_select = Vec::with_capacity(current_cols.len() + seg.group.keys.len());
        for c in current_cols.iter() {
            pre_select.push(ChunkList::from_raw(format!("{current_alias}.{c}")));
        }
        for (i, &k) in seg.group.keys.iter().enumerate() {
            let mut kc = render_expr(tpl, dialect, k, current_alias, binds)?;
            kc.push_raw(&format!(" AS __gk{i}"));
            pre_select.push(kc);
        }
        let mut pre_sql = ChunkList::from_raw("SELECT ");
        pre_sql.append(ChunkList::join(pre_select, ", "));
        pre_sql.push_raw(" FROM ");
        pre_sql.append(std::mem::take(current_from));
        if let Some(fid) = inline_filter.take() {
            pre_sql.push_raw(" WHERE ");
            pre_sql.append(render_expr(tpl, dialect, fid, current_alias, binds)?);
        }
        let next_alias = format!("_q{}", *alias_seq);
        *alias_seq += 1;
        let mut next_from = ChunkList::from_raw("(");
        next_from.append(pre_sql);
        next_from.push_raw(&format!(") AS {next_alias}"));
        *current_from = next_from;
        *current_alias = next_alias;
    }

    let gen = seg.group.generation;
    let mut select_slots = Vec::with_capacity(seg.group.slots.len());
    let mut out_cols = Vec::with_capacity(seg.group.slots.len());
    for (slot_idx, &slot) in seg.group.slots.iter().enumerate() {
        let col_alias = format!("__g{gen}_{slot_idx}");
        let mut expr_chunks = match slot {
            GroupSlot::Key(k_idx) => {
                if has_computed_key {
                    ChunkList::from_raw(format!("{current_alias}.__gk{k_idx}"))
                } else {
                    render_expr(tpl, dialect, seg.group.keys[k_idx], current_alias, binds)?
                }
            }
            GroupSlot::Aggregate(op) => render_aggregate_op(
                tpl,
                dialect,
                op,
                current_alias,
                &last_block.ordering,
                binds,
            )?,
        };
        expr_chunks.push_raw(&format!(" AS {col_alias}"));
        select_slots.push(expr_chunks);
        out_cols.push(col_alias);
    }

    let mut group_keys = Vec::with_capacity(seg.group.keys.len());
    for (k_idx, &k_expr) in seg.group.keys.iter().enumerate() {
        if has_computed_key {
            let raw_col = format!("{current_alias}.__gk{k_idx}");
            group_keys.push(collate_if_text(dialect, tpl.ty(k_expr).kind, ChunkList::from_raw(raw_col)));
        } else {
            group_keys.push(render_binary(tpl, dialect, k_expr, current_alias, binds)?);
        }
    }

    let mut group_sql = ChunkList::from_raw("SELECT ");
    group_sql.append(ChunkList::join(select_slots, ", "));
    group_sql.push_raw(" FROM ");
    group_sql.append(std::mem::take(current_from));
    if let Some(fid) = inline_filter {
        group_sql.push_raw(" WHERE ");
        group_sql.append(render_expr(tpl, dialect, fid, current_alias, binds)?);
    }
    group_sql.push_raw(" GROUP BY ");
    if group_keys.is_empty() {
        group_sql.push_raw("1");
    } else {
        group_sql.append(ChunkList::join(group_keys, ", "));
    }

    let next_alias = format!("_q{}", *alias_seq);
    *alias_seq += 1;
    let mut next_from = ChunkList::from_raw("(");
    next_from.append(group_sql);
    next_from.push_raw(&format!(") AS {next_alias}"));
    *current_from = next_from;
    *current_alias = next_alias;
    *current_cols = out_cols;
    Ok(())
}

fn collate_if_text(dialect: RelationalDialect, kind: ValueKind, mut chunks: ChunkList) -> ChunkList {
    if matches!(kind, ValueKind::Str | ValueKind::Enum(_)) {
        match dialect {
            RelationalDialect::Postgres => {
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

fn render_aggregate_op(
    tpl: &PhysicalTemplate,
    dialect: RelationalDialect,
    op: AggregateOp,
    alias: &str,
    ordering: &PhysicalOrdering,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    match op {
        AggregateOp::Count => Ok(ChunkList::from_raw("COUNT(*)")),
        AggregateOp::Sum { expr, total } => {
            if dialect != RelationalDialect::SqliteChecked {
                return Err(RelationalShapeRefusal::UncheckedStandaloneSum);
            }
            let input_kind = tpl.ty(expr).kind;
            if !matches!(total, ValueKind::I64 | ValueKind::U64 | ValueKind::F64)
                || (input_kind != total && input_kind != ValueKind::Null)
            {
                return Err(RelationalShapeRefusal::SummaryShape);
            }
            let agg_fn = match total {
                ValueKind::I64 => "_linqr_sum_i64",
                ValueKind::U64 => "_linqr_sum_u64",
                ValueKind::F64 => "_linqr_sum_f64",
                _ => unreachable!(),
            };
            let val = render_expr(tpl, dialect, expr, alias, binds)?;
            let order = render_order(tpl, dialect, ordering, alias, None, binds)?;
            let mut c = ChunkList::from_raw(format!("{agg_fn}("));
            c.append(val);
            if !order.is_empty() {
                c.push_raw(" ORDER BY ");
                c.append(order);
            }
            c.push_raw(")");
            Ok(c)
        }
        AggregateOp::Avg { expr } => {
            let val = render_expr(tpl, dialect, expr, alias, binds)?;
            match dialect {
                RelationalDialect::SqliteChecked => {
                    let order = render_order(tpl, dialect, ordering, alias, None, binds)?;
                    let mut c = ChunkList::from_raw("_linqr_avg(");
                    c.append(val);
                    if !order.is_empty() {
                        c.push_raw(" ORDER BY ");
                        c.append(order);
                    }
                    c.push_raw(")");
                    Ok(c)
                }
                RelationalDialect::Postgres => {
                    let mut c = ChunkList::from_raw("AVG(CAST(");
                    c.append(val);
                    c.push_raw(" AS DOUBLE PRECISION))");
                    Ok(c)
                }
                RelationalDialect::SqliteHeadless => {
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
            match tpl.ty(expr).kind {
                ValueKind::Enum(meta) => {
                    let ranked = render_ranked(tpl, dialect, expr, alias, binds)?;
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
                ValueKind::Bool if dialect == RelationalDialect::Postgres => {
                    let pg_fn = if is_max { "BOOL_OR(" } else { "BOOL_AND(" };
                    let mut c = ChunkList::from_raw(pg_fn);
                    c.append(render_expr(tpl, dialect, expr, alias, binds)?);
                    c.push_raw(")");
                    Ok(c)
                }
                _ => {
                    let mut c = ChunkList::from_raw(format!("{fn_name}("));
                    c.append(render_binary(tpl, dialect, expr, alias, binds)?);
                    c.push_raw(")");
                    Ok(c)
                }
            }
        }
    }
}

fn render_expr(
    tpl: &PhysicalTemplate,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let is_pg = dialect == RelationalDialect::Postgres;
    let false_lit = if is_pg { "FALSE" } else { "0" };
    Ok(match tpl.node(id) {
        ExprNode::ConstBool(true) => ChunkList::from_raw(if is_pg { "TRUE" } else { "1 = 1" }),
        ExprNode::ConstBool(false) => ChunkList::from_raw(if is_pg { "FALSE" } else { "1 = 0" }),
        ExprNode::Field(fid) => {
            let col = column_name(tpl.schema.col(*fid));
            if col_prefix.is_empty() {
                ChunkList::from_raw(col)
            } else {
                ChunkList::from_raw(format!("{col_prefix}.{col}"))
            }
        }
        ExprNode::Param(pid) => {
            let slot = binds.len();
            binds.push(BindRecipe::Direct(*pid));
            let mut c = ChunkList::new();
            c.push_bind(slot);
            c
        }
        ExprNode::Not(x) => {
            let mut c = ChunkList::from_raw("NOT (");
            c.append(render_expr(tpl, dialect, *x, col_prefix, binds)?);
            c.push_raw(")");
            c
        }
        ExprNode::And(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for &child in items {
                let mut p = ChunkList::from_raw("(");
                p.append(render_expr(tpl, dialect, child, col_prefix, binds)?);
                p.push_raw(")");
                parts.push(p);
            }
            ChunkList::join(parts, " AND ")
        }
        ExprNode::Or(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for &child in items {
                let mut p = ChunkList::from_raw("(");
                p.append(render_expr(tpl, dialect, child, col_prefix, binds)?);
                p.push_raw(")");
                parts.push(p);
            }
            ChunkList::join(parts, " OR ")
        }
        ExprNode::Cmp(op, l, r) => {
            let sym = match op {
                CmpOp::Eq => "=",
                CmpOp::Ne => "!=",
                CmpOp::Lt => "<",
                CmpOp::Le => "<=",
                CmpOp::Gt => ">",
                CmpOp::Ge => ">=",
            };
            let ordered = !matches!(op, CmpOp::Eq | CmpOp::Ne);
            let (ls, rs) = if ordered {
                (
                    render_ranked(tpl, dialect, *l, col_prefix, binds)?,
                    render_ranked(tpl, dialect, *r, col_prefix, binds)?,
                )
            } else {
                (
                    render_binary(tpl, dialect, *l, col_prefix, binds)?,
                    render_expr(tpl, dialect, *r, col_prefix, binds)?,
                )
            };
            let nullable = tpl.ty(*l).nullable || tpl.ty(*r).nullable;
            let mut c = ChunkList::new();
            if nullable {
                c.push_raw("COALESCE((");
                c.append(ls);
                c.push_raw(&format!(" {sym} "));
                c.append(rs);
                c.push_raw(&format!("), {false_lit})"));
            } else {
                c.push_raw("(");
                c.append(ls);
                c.push_raw(&format!(" {sym} "));
                c.append(rs);
                c.push_raw(")");
            }
            c
        }
        ExprNode::Arith(op, l, r) => {
            let lhs = render_expr(tpl, dialect, *l, col_prefix, binds)?;
            let rhs = render_expr(tpl, dialect, *r, col_prefix, binds)?;
            if dialect == RelationalDialect::SqliteChecked && tpl.ty(id).kind == ValueKind::I64 {
                let udf = match op {
                    ArithOp::Add => "_linqr_add",
                    ArithOp::Sub => "_linqr_sub",
                    ArithOp::Mul => "_linqr_mul",
                    ArithOp::Div => "_linqr_div",
                };
                let mut c = ChunkList::from_raw(format!("{udf}("));
                c.append(lhs);
                c.push_raw(", ");
                c.append(rhs);
                c.push_raw(")");
                c
            } else {
                let sym = match op {
                    ArithOp::Add => "+",
                    ArithOp::Sub => "-",
                    ArithOp::Mul => "*",
                    ArithOp::Div => "/",
                };
                let mut c = ChunkList::from_raw("(");
                c.append(lhs);
                c.push_raw(&format!(" {sym} "));
                c.append(rhs);
                c.push_raw(")");
                c
            }
        }
        ExprNode::IsNull(x) => {
            let mut c = ChunkList::from_raw("(");
            c.append(render_expr(tpl, dialect, *x, col_prefix, binds)?);
            c.push_raw(" IS NULL)");
            c
        }
        ExprNode::IsNotNull(x) => {
            let mut c = ChunkList::from_raw("(");
            c.append(render_expr(tpl, dialect, *x, col_prefix, binds)?);
            c.push_raw(" IS NOT NULL)");
            c
        }
        ExprNode::EqNullable(l, r) => {
            let op_sql = if is_pg { " IS NOT DISTINCT FROM " } else { " IS " };
            let mut c = ChunkList::from_raw("(");
            c.append(render_binary(tpl, dialect, *l, col_prefix, binds)?);
            c.push_raw(op_sql);
            c.append(render_expr(tpl, dialect, *r, col_prefix, binds)?);
            c.push_raw(")");
            c
        }
        ExprNode::NeNullable(l, r) => {
            let op_sql = if is_pg { " IS DISTINCT FROM " } else { " IS NOT " };
            let mut c = ChunkList::from_raw("(");
            c.append(render_binary(tpl, dialect, *l, col_prefix, binds)?);
            c.push_raw(op_sql);
            c.append(render_expr(tpl, dialect, *r, col_prefix, binds)?);
            c.push_raw(")");
            c
        }
        ExprNode::Coalesce(l, r) => {
            let mut c = ChunkList::from_raw("COALESCE(");
            c.append(render_expr(tpl, dialect, *l, col_prefix, binds)?);
            c.push_raw(", ");
            c.append(render_expr(tpl, dialect, *r, col_prefix, binds)?);
            c.push_raw(")");
            c
        }
        ExprNode::Trim(x) => {
            let fn_name = if is_pg { "BTRIM(" } else { "TRIM(" };
            let mut c = ChunkList::from_raw(fn_name);
            c.append(render_expr(tpl, dialect, *x, col_prefix, binds)?);
            c.push_raw(", ' ')");
            c
        }
        ExprNode::ByteLen(x) => {
            if is_pg {
                let mut c = ChunkList::from_raw("OCTET_LENGTH(");
                c.append(render_expr(tpl, dialect, *x, col_prefix, binds)?);
                c.push_raw(")");
                c
            } else {
                let mut c = ChunkList::from_raw("LENGTH(CAST(");
                c.append(render_expr(tpl, dialect, *x, col_prefix, binds)?);
                c.push_raw(" AS BLOB))");
                c
            }
        }
        ExprNode::CharCount(x) => {
            let fn_name = if is_pg { "CHAR_LENGTH(" } else { "LENGTH(" };
            let mut c = ChunkList::from_raw(fn_name);
            c.append(render_expr(tpl, dialect, *x, col_prefix, binds)?);
            c.push_raw(")");
            c
        }
        ExprNode::StartsWith(t, pid) => {
            let lhs = render_expr(tpl, dialect, *t, col_prefix, binds)?;
            let slot = binds.len();
            binds.push(BindRecipe::Direct(*pid));
            let nullable = tpl.ty(*t).nullable;
            let mut core = ChunkList::new();
            if is_pg {
                core.push_raw("STARTS_WITH(");
                core.append(lhs);
                core.push_raw(", ");
                core.push_bind(slot);
                core.push_raw(")");
            } else {
                core.push_raw("(INSTR(");
                core.append(lhs);
                core.push_raw(", ");
                core.push_bind(slot);
                core.push_raw(") = 1)");
            }
            if nullable {
                let mut wrapped = ChunkList::from_raw("COALESCE(");
                wrapped.append(core);
                wrapped.push_raw(&format!(", {false_lit})"));
                wrapped
            } else {
                core
            }
        }
        ExprNode::InSet(fid, pid) => {
            let column = tpl.schema.col(*fid);
            let col = column_name(column);
            let qualified = if col_prefix.is_empty() {
                col
            } else {
                format!("{col_prefix}.{col}")
            };
            let slot = binds.len();
            binds.push(BindRecipe::JsonArray(*pid));
            render_in_set(dialect, column.ty, column.nullable, &qualified, slot)
        }
        ExprNode::CaseWhen { arms, else_expr } => {
            let mut c = ChunkList::from_raw("CASE");
            for &(cond, val) in arms {
                c.push_raw(" WHEN ");
                c.append(render_expr(tpl, dialect, cond, col_prefix, binds)?);
                c.push_raw(" THEN ");
                c.append(render_expr(tpl, dialect, val, col_prefix, binds)?);
            }
            c.push_raw(" ELSE ");
            c.append(render_expr(tpl, dialect, *else_expr, col_prefix, binds)?);
            c.push_raw(" END");
            c
        }
        ExprNode::GroupSlot { generation, slot, .. } => {
            let col = format!("__g{generation}_{slot}");
            if col_prefix.is_empty() {
                ChunkList::from_raw(col)
            } else {
                ChunkList::from_raw(format!("{col_prefix}.{col}"))
            }
        }
    })
}

fn render_in_set(
    dialect: RelationalDialect,
    ty: ColType,
    nullable: bool,
    qualified: &str,
    slot: usize,
) -> ChunkList {
    if dialect == RelationalDialect::Postgres {
        let (lhs, elem_expr, elem_type) = match ty {
            ColType::Bytes | ColType::Uuid => (
                format!("UPPER(ENCODE({qualified}, 'hex'))"),
                "_e #>> '{}'",
                "string",
            ),
            ColType::Text | ColType::Sym => (
                format!("({qualified} COLLATE \"C\")"),
                "_e #>> '{}'",
                "string",
            ),
            ColType::Bool => (qualified.to_owned(), "(_e)::boolean", "boolean"),
            ColType::F64 => (qualified.to_owned(), "(_e)::double precision", "number"),
            ColType::I64 | ColType::U64 | ColType::Timestamp | ColType::Date => {
                (qualified.to_owned(), "(_e)::bigint", "number")
            }
        };
        let mut value_check = ChunkList::from_raw(format!(
            "COALESCE({lhs} IN (SELECT {elem_expr} FROM jsonb_array_elements("
        ));
        value_check.push_bind(slot);
        value_check.push_raw(&format!(
            "::jsonb) AS _e WHERE jsonb_typeof(_e) = '{elem_type}'), FALSE)"
        ));
        if nullable {
            let mut c = ChunkList::from_raw(format!(
                "(CASE WHEN {qualified} IS NULL THEN EXISTS (SELECT 1 FROM jsonb_array_elements("
            ));
            c.push_bind(slot);
            c.push_raw("::jsonb) AS _e WHERE jsonb_typeof(_e) = 'null') ELSE ");
            c.append(value_check);
            c.push_raw(" END)");
            c
        } else {
            value_check
        }
    } else {
        let value = match ty {
            ColType::Bytes | ColType::Uuid => format!("HEX({qualified})"),
            ColType::Text | ColType::Sym => format!("{qualified} COLLATE BINARY"),
            _ => qualified.to_owned(),
        };
        if nullable {
            let mut c = ChunkList::from_raw(format!(
                "(CASE WHEN {qualified} IS NULL THEN EXISTS (SELECT 1 FROM json_each("
            ));
            c.push_bind(slot);
            c.push_raw(&format!(
                ") WHERE type = 'null') ELSE COALESCE({value} IN (SELECT value FROM json_each("
            ));
            c.push_bind(slot);
            c.push_raw(")), 0) END)");
            c
        } else {
            let mut c = ChunkList::from_raw(format!(
                "COALESCE({value} IN (SELECT value FROM json_each("
            ));
            c.push_bind(slot);
            c.push_raw(")), 0)");
            c
        }
    }
}

fn render_binary(
    tpl: &PhysicalTemplate,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let mut chunks = render_expr(tpl, dialect, id, col_prefix, binds)?;
    if matches!(tpl.ty(id).kind, ValueKind::Str | ValueKind::Enum(_)) {
        match dialect {
            RelationalDialect::Postgres => {
                let mut wrapped = ChunkList::from_raw("(");
                wrapped.append(chunks);
                wrapped.push_raw(" COLLATE \"C\")");
                return Ok(wrapped);
            }
            RelationalDialect::SqliteHeadless | RelationalDialect::SqliteChecked => {
                chunks.push_raw(" COLLATE BINARY");
                return Ok(chunks);
            }
        }
    }
    Ok(chunks)
}

fn render_ranked(
    tpl: &PhysicalTemplate,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let sql = render_binary(tpl, dialect, id, col_prefix, binds)?;
    Ok(match tpl.ty(id).enum_meta().map(|m| m.variants) {
        None => sql,
        Some(variants) => {
            let mut out = ChunkList::from_raw("CASE ");
            out.append(sql);
            for (i, v) in variants.iter().enumerate() {
                let value = v.replace('\'', "''");
                out.push_raw(&format!(" WHEN '{value}' THEN {i}"));
            }
            out.push_raw(" END");
            out
        }
    })
}

fn render_order(
    tpl: &PhysicalTemplate,
    dialect: RelationalDialect,
    ordering: &PhysicalOrdering,
    alias: &str,
    tie_breaker: Option<&str>,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let mut parts = Vec::new();
    if let PhysicalOrdering::By(keys) = ordering {
        for key in keys {
            let mut expr = render_ranked(tpl, dialect, key.expr, alias, binds)?;
            let direction = match key.dir {
                SortDir::Asc => " ASC NULLS FIRST",
                SortDir::Desc => " DESC NULLS LAST",
            };
            expr.push_raw(direction);
            parts.push(expr);
        }
    }
    if let Some(column) = tie_breaker {
        parts.push(ChunkList::from_raw(format!("{alias}.{column}")));
    }
    Ok(ChunkList::join(parts, ", "))
}

#[allow(clippy::too_many_arguments)]
fn render_block_subquery(
    tpl: &PhysicalTemplate,
    dialect: RelationalDialect,
    block: &QueryBlock,
    from_source: ChunkList,
    alias: &str,
    select_cols: ChunkList,
    tie_breaker: Option<&str>,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let mut sql = ChunkList::from_raw("SELECT ");
    sql.append(select_cols);
    sql.push_raw(" FROM ");
    sql.append(from_source);
    if let Some(fid) = block.filter {
        sql.push_raw(" WHERE ");
        sql.append(render_expr(tpl, dialect, fid, alias, binds)?);
    }
    let order = render_order(tpl, dialect, &block.ordering, alias, tie_breaker, binds)?;
    if !order.is_empty() {
        sql.push_raw(" ORDER BY ");
        sql.append(order);
    }
    match block.window {
        PhysicalWindow::Unbounded => {}
        PhysicalWindow::Empty => sql.push_raw(" LIMIT 0"),
        PhysicalWindow::Take(n) => sql.push_raw(&format!(" LIMIT {}", n.get())),
        PhysicalWindow::Offset { skip, take: None } => {
            if dialect == RelationalDialect::Postgres {
                sql.push_raw(&format!(" OFFSET {}", skip.get()));
            } else {
                sql.push_raw(&format!(" LIMIT -1 OFFSET {}", skip.get()));
            }
        }
        PhysicalWindow::Offset {
            skip,
            take: Some(t),
        } => {
            sql.push_raw(&format!(" LIMIT {} OFFSET {}", t.get(), skip.get()));
        }
    }
    Ok(sql)
}

// ============================================================================
// Engine-neutral relational driver values and parameter validation
// ============================================================================

/// Driver-neutral bound relational parameter value.
#[derive(Clone, Debug, PartialEq)]
pub enum RelationalValue {
    Null,
    Bool(bool),
    I64(i64),
    F64(f64),
    Text(String),
    Bytes(Vec<u8>),
}

/// Reason a runtime [`Scalar`] cannot be bound into a signed-64-bit relational parameter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelationalValueIssue {
    InvalidScalar(EncodeError),
    EmbeddedNul { param_index: usize },
    NonFiniteFloat,
    UnsignedOverflow { value: u64 },
}

fn has_embedded_nul(s: &Scalar) -> bool {
    match s {
        Scalar::Str(text) => text.contains('\0'),
        Scalar::Sym(sym) => sym.name().contains('\0'),
        Scalar::List(items) => items.iter().any(has_embedded_nul),
        _ => false,
    }
}

/// Validates a runtime [`Scalar`] against relational 64-bit signed integer, finite float, and NUL-free text domains.
pub fn check_relational_scalar(
    value: &Scalar,
    param_index: usize,
) -> Result<(), RelationalValueIssue> {
    if let Some(err) = value.invalid_reason() {
        return Err(RelationalValueIssue::InvalidScalar(err.clone()));
    }
    if has_embedded_nul(value) {
        return Err(RelationalValueIssue::EmbeddedNul { param_index });
    }
    if value.non_finite() {
        return Err(RelationalValueIssue::NonFiniteFloat);
    }
    let unsigned_overflow = |v: &Scalar| match v {
        Scalar::U64(n) if *n > i64::MAX as u64 => Some(*n),
        _ => None,
    };
    let overflow = match value {
        Scalar::List(items) => items.iter().find_map(unsigned_overflow),
        v => unsigned_overflow(v),
    };
    if let Some(value) = overflow {
        return Err(RelationalValueIssue::UnsignedOverflow { value });
    }
    Ok(())
}

/// Converts a single validated column [`Scalar`] into a [`RelationalValue`].
pub fn scalar_to_relational(value: &Scalar, bool_as_integer: bool) -> RelationalValue {
    match value {
        Scalar::Null => RelationalValue::Null,
        Scalar::Bool(b) => {
            if bool_as_integer {
                RelationalValue::I64(i64::from(*b))
            } else {
                RelationalValue::Bool(*b)
            }
        }
        Scalar::I64(n) => RelationalValue::I64(*n),
        Scalar::U64(u) => RelationalValue::I64(*u as i64),
        Scalar::Str(s) => RelationalValue::Text(s.clone()),
        Scalar::Sym(t) => RelationalValue::Text(t.name().to_owned()),
        Scalar::Bytes(b) => RelationalValue::Bytes(b.clone()),
        Scalar::F64(v) => RelationalValue::F64(v.0),
        Scalar::Timestamp(micros) => RelationalValue::I64(*micros),
        Scalar::Date(days) => RelationalValue::I64(i64::from(*days)),
        Scalar::Uuid(v) => RelationalValue::Bytes(v.to_be_bytes().to_vec()),
        Scalar::List(_) => unreachable!("List must bind via BindRecipe::JsonArray"),
        Scalar::Invalid(_) => unreachable!("invalid scalars are refused before conversion"),
    }
}

/// Validates `params` and materializes `binds` into [`RelationalValue`]s.
pub fn bind_relational_params(
    binds: &[BindRecipe],
    params: &[Scalar],
    dialect: RelationalDialect,
) -> Result<Vec<RelationalValue>, RelationalValueIssue> {
    for (idx, p) in params.iter().enumerate() {
        check_relational_scalar(p, idx)?;
    }
    let bool_as_int = dialect.bool_as_integer();
    let mut out = Vec::with_capacity(binds.len());
    for recipe in binds {
        let val = match recipe {
            BindRecipe::Direct(pid) => scalar_to_relational(&params[pid.0 as usize], bool_as_int),
            BindRecipe::JsonArray(pid) => {
                let Scalar::List(items) = &params[pid.0 as usize] else {
                    unreachable!("JsonArray binds a Scalar::List")
                };
                let values: Vec<_> = items
                    .iter()
                    .map(|item| json_array_item(item, bool_as_int))
                    .collect();
                RelationalValue::Text(serde_json::Value::Array(values).to_string())
            }
        };
        out.push(val);
    }
    Ok(out)
}

fn json_array_item(item: &Scalar, bool_as_int: bool) -> serde_json::Value {
    match item {
        Scalar::Bytes(bytes) => {
            use std::fmt::Write;
            let mut hex = String::with_capacity(bytes.len() * 2);
            for byte in bytes {
                write!(hex, "{byte:02X}").expect("String supports writing");
            }
            hex.into()
        }
        Scalar::Uuid(value) => format!("{value:032X}").into(),
        Scalar::Bool(value) => {
            if bool_as_int {
                i64::from(*value).into()
            } else {
                (*value).into()
            }
        }
        Scalar::Null => serde_json::Value::Null,
        Scalar::I64(value) | Scalar::Timestamp(value) => (*value).into(),
        Scalar::Date(value) => (*value).into(),
        Scalar::U64(value) => (*value).into(),
        Scalar::F64(value) => value.0.into(),
        Scalar::Str(value) => value.as_str().into(),
        Scalar::Sym(value) => value.name().into(),
        Scalar::List(_) => unreachable!("a membership list holds column values"),
        Scalar::Invalid(_) => unreachable!("invalid scalars are refused before JSON serialization"),
    }
}
