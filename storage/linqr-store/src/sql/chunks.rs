//! Value-free SQL chunk compilation and parameter binding shared across relational adapters.

use crate::plan::{
    GroupSegment, PhysicalJoinKind, PhysicalJoinSpec, PhysicalOrdering, PhysicalSemiJoin,
    PhysicalSubquery, PhysicalTemplate, PhysicalWindow, ProjectionShape, QueryBlock, RelationSlot,
    TerminalDemand, ValueType, TRIM_WHITESPACE,
};
use crate::sql::{column_name, table_name};
use linqr::entity::{ColType, Schema};
use linqr::ir::{
    expression_is_fallible, AggregateOp, ArithOp, CmpOp, EncodeError, ExprId, ExprNode, FieldId,
    GroupSlot, ParamId, Scalar, SortDir, TypedNode, ValueKind,
};
use std::fmt::Write as _;

/// Quotes a SQL identifier (`"name"`, doubling any embedded `"`).
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn is_reserved_sql_ident(name: &str) -> bool {
    matches!(
        name,
        "all"
            | "analyse"
            | "analyze"
            | "and"
            | "any"
            | "array"
            | "as"
            | "asc"
            | "asymmetric"
            | "authorization"
            | "binary"
            | "both"
            | "case"
            | "cast"
            | "check"
            | "collate"
            | "collation"
            | "column"
            | "concurrently"
            | "constraint"
            | "create"
            | "cross"
            | "current_catalog"
            | "current_date"
            | "current_role"
            | "current_schema"
            | "current_time"
            | "current_timestamp"
            | "current_user"
            | "default"
            | "deferrable"
            | "desc"
            | "distinct"
            | "do"
            | "else"
            | "end"
            | "except"
            | "false"
            | "fetch"
            | "for"
            | "foreign"
            | "freeze"
            | "from"
            | "full"
            | "grant"
            | "group"
            | "having"
            | "ilike"
            | "in"
            | "initially"
            | "inner"
            | "intersect"
            | "into"
            | "is"
            | "isnull"
            | "join"
            | "lateral"
            | "leading"
            | "left"
            | "like"
            | "limit"
            | "localtime"
            | "localtimestamp"
            | "natural"
            | "not"
            | "notnull"
            | "null"
            | "offset"
            | "on"
            | "only"
            | "or"
            | "order"
            | "outer"
            | "overlaps"
            | "placing"
            | "primary"
            | "references"
            | "returning"
            | "right"
            | "select"
            | "session_user"
            | "similar"
            | "some"
            | "symmetric"
            | "table"
            | "tablesample"
            | "then"
            | "to"
            | "trailing"
            | "true"
            | "union"
            | "unique"
            | "user"
            | "using"
            | "variadic"
            | "verbose"
            | "when"
            | "where"
            | "window"
            | "with"
    )
}

fn sql_col_ident(col: &linqr::entity::ColumnDef) -> String {
    let raw = column_name(col);
    let plain_lower = !raw.is_empty()
        && raw
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
        && raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if plain_lower && !is_reserved_sql_ident(&raw) {
        raw
    } else {
        quote_ident(&raw)
    }
}

/// Parameter placeholder rendering convention for textual SQL inspection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceholderStyle {
    /// SQLite numbered placeholders (`?1`, `?2`, ...).
    QuestionNumbered,
    /// PostgreSQL / DuckDB numbered placeholders (`$1`, `$2`, ...).
    DollarNumbered,
}

/// Declarative parameter binding recipe. Stores no runtime [`Scalar`] values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindRecipe {
    Direct(ParamId),
    JsonArray(ParamId),
    /// A native array with a known element type even if every member is null.
    Array(ParamId, ColType),
}

/// One structural segment of a compiled SQL template: literal SQL syntax, a 0-based slot into
/// `binds`, or a relation table placeholder keyed by [`RelationSlot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqlChunk {
    Raw(String),
    Bind(usize),
    Table {
        slot: RelationSlot,
        default_name: String,
    },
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

    pub fn push_table(&mut self, slot: RelationSlot, default_name: impl Into<String>) {
        self.0.push(SqlChunk::Table {
            slot,
            default_name: default_name.into(),
        });
    }

    pub fn append(&mut self, other: ChunkList) {
        for chunk in other.0 {
            match chunk {
                SqlChunk::Raw(s) => self.push_raw(&s),
                SqlChunk::Bind(slot) => self.push_bind(slot),
                SqlChunk::Table { slot, default_name } => self.push_table(slot, default_name),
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

    /// Renders SQL using unquoted default table names (`table_name(schema)`).
    pub fn render(&self, style: PlaceholderStyle) -> String {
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
                SqlChunk::Table { default_name, .. } => sql.push_str(default_name),
            }
        }
        sql
    }

    /// Renders SQL substituting runtime table names (quoted via [`quote_ident`]) for each
    /// [`RelationSlot`] present in `tables`.
    pub fn render_with_tables<S: AsRef<str>>(&self, style: PlaceholderStyle, tables: &[S]) -> String {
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
                SqlChunk::Table { slot, default_name } => {
                    if let Some(name) = tables.get(usize::from(slot.0)) {
                        sql.push_str(&quote_ident(name.as_ref()));
                    } else {
                        sql.push_str(default_name);
                    }
                }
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
    /// Managed SQLite syntax calling `_linqr_add` / `_linqr_sub` / `_linqr_mul` / `_linqr_div`,
    /// `_linqr_uadd` / `_linqr_usub` / `_linqr_umul` / `_linqr_udiv`,
    /// `_linqr_fadd` / `_linqr_fsub` / `_linqr_fmul` / `_linqr_fdiv`,
    /// `_linqr_dec_*`, `_linqr_lower` / `_linqr_upper`, and `_linqr_sum_*` / `_linqr_avg*`.
    SqliteChecked,
    /// PostgreSQL syntax (`$1`, `COLLATE "C"`, `IS NOT DISTINCT FROM`, `OCTET_LENGTH`,
    /// `CHAR_LENGTH`, `STARTS_WITH`, `STRPOS`, `jsonb_array_elements`, pure-SQL checked sums,
    /// `OFFSET n`).
    Postgres,
    /// DuckDB syntax (`$1`, `OCTET_LENGTH`, `LENGTH`, `STRPOS`, `STARTS_WITH`,
    /// `IS NOT DISTINCT FROM`, `OFFSET n`, standard SQL `SUM`).
    DuckDb,
}

impl RelationalDialect {
    pub fn placeholder_style(self) -> PlaceholderStyle {
        match self {
            Self::SqliteHeadless | Self::SqliteChecked => PlaceholderStyle::QuestionNumbered,
            Self::Postgres | Self::DuckDb => PlaceholderStyle::DollarNumbered,
        }
    }

    pub fn bool_as_integer(self) -> bool {
        matches!(self, Self::SqliteHeadless | Self::SqliteChecked)
    }

    fn is_sqlite(self) -> bool {
        matches!(self, Self::SqliteHeadless | Self::SqliteChecked)
    }

    fn is_pg(self) -> bool {
        self == Self::Postgres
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

    pub fn render_sql_with_tables<S: AsRef<str>>(
        &self,
        style: PlaceholderStyle,
        tables: &[S],
    ) -> String {
        self.chunks.render_with_tables(style, tables)
    }
}

/// Structural reason why a relational compiler declined a template shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelationalShapeRefusal {
    UncheckedStandaloneSum,
    SummaryShape,
    TextPattern,
    UncheckedIntegerArithmetic,
    UncheckedDecimalArithmetic,
    FloatMembership,
    UnsupportedOperator(&'static str),
}

struct ExprCtx<'a> {
    schema: &'static Schema,
    nodes: &'a [TypedNode],
    base_cols: &'a [String],
}

impl<'a> ExprCtx<'a> {
    fn node(&self, id: ExprId) -> &ExprNode {
        &self.nodes[id.0 as usize].op
    }

    fn ty(&self, id: ExprId) -> ValueType {
        self.nodes[id.0 as usize].ty
    }

    fn col_name(&self, fid: FieldId) -> &str {
        &self.base_cols[fid.0 as usize]
    }

    fn is_fallible(&self, id: ExprId) -> bool {
        expression_is_fallible(self.nodes, id)
    }
}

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
}

fn compile_subquery_as(
    sub: &PhysicalSubquery,
    slot: RelationSlot,
    target_alias: String,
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

    let ctx = ExprCtx {
        schema: sub.schema,
        nodes: &sub.nodes,
        base_cols: &entity_cols,
    };
    let inner_alias = format!("_q{}", *alias_seq);
    *alias_seq += 1;
    let mut current_from = ChunkList::new();
    current_from.push_table(slot, table_name(sub.schema));
    current_from.push_raw(&format!(" AS {inner_alias}"));
    let mut current_alias = inner_alias;
    let mut current_cols = entity_cols.clone();

    for seg in &sub.groups {
        compile_group_segment(
            &ctx,
            dialect,
            seg,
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
        BlockPlacement::Terminal,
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
    let base_rel = compile_subquery_as(
        &join.base,
        RelationSlot(0),
        "_j0".to_owned(),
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
            dialect,
            alias_seq,
            binds,
        )?;
        let mut on_parts = Vec::with_capacity(step.key_pairs.len());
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
    let ctx = ExprCtx {
        schema: tpl.schema,
        nodes: &tpl.nodes,
        base_cols: &base_cols,
    };

    for seg in &tpl.groups {
        compile_group_segment(
            &ctx,
            dialect,
            seg,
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
                    || matches!(last_block.ordering, PhysicalOrdering::By(_))
                    || last_block.checked_filter(ctx.nodes)
                    || count_output)
        }
        _ => !tpl.projection_checks.is_empty(),
    };
    let select_first =
        checked_output || (count_output && last_block.window != PhysicalWindow::Unbounded);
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
                None,
                &mut binds,
            )?;
            let mut counted = ChunkList::from_raw(&format!(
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
                    if dialect.is_pg() && outputs.iter().any(|vt| vt.kind == ValueKind::Decimal) {
                        let cols = current_cols
                            .iter()
                            .zip(&outputs)
                            .map(|(col, vt)| {
                                if vt.kind == ValueKind::Decimal {
                                    ChunkList::from_raw(format!("({col})::text"))
                                } else {
                                    ChunkList::from_raw(col.clone())
                                }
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
                        if dialect.is_pg() && ctx.ty(e).kind == ValueKind::Decimal {
                            cols.push(pg_cast_text(rendered));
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
                        None,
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
                    &ctx, dialect, tpl.projection_checks.iter().copied(), &current_alias, &mut binds,
                )?);
                predicate.push_raw(") >= 0");
                (current_from, current_alias, Some(predicate))
            } else if last_block.window
                != PhysicalWindow::Unbounded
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
                if dialect.is_pg() && op.output_type_nodes(&tpl.nodes).kind == ValueKind::Decimal {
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

/// Compiles a standalone `WHERE` predicate fragment for a single-block filter-only template.
pub fn compile_relational_where(
    tpl: &PhysicalTemplate,
    dialect: RelationalDialect,
) -> Result<(ChunkList, Vec<BindRecipe>), RelationalShapeRefusal> {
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
    };
    let chunks = match tpl.blocks[0].filter {
        Some(expr) => render_predicate(&ctx, dialect, expr, "", &mut binds)?,
        None => ChunkList::from_raw(if dialect.bool_as_integer() {
            "1 = 1"
        } else {
            "TRUE"
        }),
    };
    Ok((chunks, binds))
}

fn pg_check_decimal(expr: ChunkList) -> ChunkList {
    let mut c = ChunkList::from_raw("(CASE WHEN (");
    c.append(expr.clone());
    c.push_raw(") IS NULL THEN NULL WHEN SCALE(TRIM_SCALE(");
    c.append(expr.clone());
    c.push_raw(")) > 28 THEN (SCALE(TRIM_SCALE(");
    c.append(expr.clone());
    c.push_raw(")) * 10)::numeric(2, 0) WHEN ABS((");
    c.append(expr.clone());
    c.push_raw(") * (10::numeric ^ SCALE(TRIM_SCALE(");
    c.append(expr.clone());
    c.push_raw(")))) > 79228162514264337593543950335::numeric THEN (ABS(");
    c.append(expr.clone());
    c.push_raw(") + 100)::numeric(2, 0) ELSE TRIM_SCALE(");
    c.append(expr);
    c.push_raw(") END)");
    c
}

fn pg_cast_text(expr: ChunkList) -> ChunkList {
    let mut c = ChunkList::from_raw("(");
    c.append(expr);
    c.push_raw(")::text");
    c
}

fn pg_check_u64(expr: ChunkList) -> ChunkList {
    let mut c = ChunkList::from_raw("CAST((CASE WHEN (");
    c.append(expr.clone());
    c.push_raw(") < 0 THEN ((");
    c.append(expr.clone());
    c.push_raw(") - 100)::numeric(2, 0) ELSE (");
    c.append(expr);
    c.push_raw(") END) AS BIGINT)");
    c
}

fn pg_check_f64(expr: ChunkList) -> ChunkList {
    let mut c = ChunkList::from_raw("(CASE WHEN (");
    c.append(expr.clone());
    c.push_raw(
        ") IN ('Infinity'::double precision, '-Infinity'::double precision, 'NaN'::double precision) THEN CAST((",
    );
    c.append(expr.clone());
    c.push_raw(") AS BIGINT)::double precision ELSE (");
    c.append(expr);
    c.push_raw(") END)");
    c
}

#[allow(clippy::too_many_arguments)]
fn compile_group_segment(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    seg: &GroupSegment,
    current_from: &mut ChunkList,
    current_alias: &mut String,
    current_cols: &mut Vec<String>,
    alias_seq: &mut usize,
    binds: &mut Vec<BindRecipe>,
) -> Result<(), RelationalShapeRefusal> {
    let ctx = &ExprCtx {
        base_cols: current_cols,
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

    let gen = seg.group.generation;

    // A window over the whole result prevents a later predicate, LIMIT or scalar
    // terminal from skipping a checked group. A non-null marker consumes each
    // output (including nullable folds) without changing the returned columns.
    let group_source = |sql: ChunkList, cols: &[String], alias: &str| {
        let mut source = ChunkList::from_raw("(");
        if seg.must_evaluate {
            let columns = cols.join(", ");
            let marker = cols
                .iter()
                .map(|c| format!("CASE WHEN {c} IS NULL THEN 0 ELSE 1 END"))
                .collect::<Vec<_>>()
                .join(" + ");
            source.push_raw(&format!(
                "SELECT {columns} FROM (SELECT {columns}, COUNT({marker}) OVER () AS __checked FROM ("
            ));
        }
        source.append(sql);
        if seg.must_evaluate {
            source.push_raw(") AS _fold) AS _groups WHERE __checked > 0");
        }
        source.push_raw(&format!(") AS {alias}"));
        source
    };

    // Fast path for `.distinct()`: emit `SELECT DISTINCT` across all key expressions.
    if seg.group.distinct && !seg.group.keys.is_empty() {
        let mut select_slots = Vec::with_capacity(seg.group.slots.len());
        let mut out_cols = Vec::with_capacity(seg.group.slots.len());
        for (slot_idx, &slot) in seg.group.slots.iter().enumerate() {
            let GroupSlot::Key(k_idx) = slot else {
                unreachable!("distinct GroupSpec contains only key slots");
            };
            let col_alias = format!("__g{gen}_{slot_idx}");
            let mut expr_chunks =
                render_binary(ctx, dialect, seg.group.keys[k_idx], current_alias, binds)?;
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
    let has_computed_key = seg
        .group
        .keys
        .iter()
        .any(|&k| !matches!(ctx.node(k), ExprNode::Field(_) | ExprNode::GroupSlot { .. }));
    if has_computed_key {
        let mut pre_select = Vec::with_capacity(current_cols.len() + seg.group.keys.len());
        for c in current_cols.iter() {
            pre_select.push(ChunkList::from_raw(format!("{current_alias}.{c}")));
        }
        for (i, &k) in seg.group.keys.iter().enumerate() {
            let mut kc = render_binary(ctx, dialect, k, current_alias, binds)?;
            kc.push_raw(&format!(" AS __gk{i}"));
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
        seg.group
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| match s {
                GroupSlot::Aggregate(op) => Some((i, *op)),
                GroupSlot::Key(_) => None,
            }),
        current_cols,
        Some((&seg.group.keys, has_computed_key)),
        &last_block.ordering,
        current_from,
        current_alias,
        &mut inline_where,
        alias_seq,
        binds,
    )?;

    let mut select_slots = Vec::with_capacity(seg.group.slots.len());
    let mut out_cols = Vec::with_capacity(seg.group.slots.len());
    for (slot_idx, &slot) in seg.group.slots.iter().enumerate() {
        let col_alias = format!("__g{gen}_{slot_idx}");
        let mut expr_chunks = match slot {
            GroupSlot::Key(k_idx) => {
                if has_computed_key {
                    ChunkList::from_raw(format!("{current_alias}.__gk{k_idx}"))
                } else {
                    render_binary(ctx, dialect, seg.group.keys[k_idx], current_alias, binds)?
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

    let mut group_keys = Vec::with_capacity(seg.group.keys.len());
    for (k_idx, &k_expr) in seg.group.keys.iter().enumerate() {
        if has_computed_key {
            group_keys.push(ChunkList::from_raw(format!("{current_alias}.__gk{k_idx}")));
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
            RelationalDialect::DuckDb => {}
        }
    }
    chunks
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
            (_, ValueKind::I64 | ValueKind::U64) => "BIGINT",
            (RelationalDialect::DuckDb, ValueKind::F64) => "DOUBLE",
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
fn prepare_pg_nonassoc_sums(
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
    if dialect != RelationalDialect::Postgres || !matches!(ordering, PhysicalOrdering::By(_)) {
        return Ok(false);
    }
    let mut sums: Vec<(usize, ExprId, ValueKind)> = Vec::new();
    for (idx, op) in ops {
        if let AggregateOp::Sum { expr, total } = op {
            if matches!(total, ValueKind::F64 | ValueKind::Decimal) {
                let input_kind = ctx.ty(expr).kind;
                if input_kind != total && input_kind != ValueKind::Null {
                    return Err(RelationalShapeRefusal::SummaryShape);
                }
                sums.push((idx, expr, total));
            }
        }
    }
    if sums.is_empty() {
        return Ok(false);
    }

    let extra_gks: Vec<String> = match group_key_spec {
        Some((keys, true)) => (0..keys.len()).map(|i| format!("__gk{i}")).collect(),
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
        val_sql.push_raw(&format!(" AS __sval_{idx}"));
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

    let order_sql = render_order(ctx, dialect, ordering, current_alias, None, binds)?;
    let partition_sql = match group_key_spec {
        Some((keys, has_computed_key)) if !keys.is_empty() => {
            let mut part_parts = Vec::with_capacity(keys.len());
            for (k_idx, &k_expr) in keys.iter().enumerate() {
                if has_computed_key {
                    part_parts.push(ChunkList::from_raw(format!("{current_alias}.__gk{k_idx}")));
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
        let sval_ref = format!("{current_alias}.__sval_{idx}");
        step2_select.push(ChunkList::from_raw(format!("{sval_ref} AS __sval_{idx}")));
        let mut over = ChunkList::from_raw(" OVER (");
        if let Some(part) = partition_sql.as_ref() {
            if !part.is_empty() {
                over.push_raw("PARTITION BY ");
                over.append(part.clone());
                over.push_raw(" ");
            }
        }
        over.push_raw("ORDER BY ");
        over.append(order_sql.clone());
        over.push_raw(" ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)");
        let mut rsum = match total {
            ValueKind::F64 => {
                let mut s = ChunkList::from_raw(format!("SUM(CAST({sval_ref} AS DOUBLE PRECISION))"));
                s.append(over);
                let mut c = ChunkList::from_raw("(CASE WHEN ");
                c.append(s.clone());
                c.push_raw(
                    " IN ('Infinity'::double precision, '-Infinity'::double precision, 'NaN'::double precision) THEN CAST(",
                );
                c.append(s.clone());
                c.push_raw(" AS BIGINT)::double precision ELSE ");
                c.append(s);
                c.push_raw(" END)");
                c
            }
            ValueKind::Decimal => {
                let mut s = ChunkList::from_raw(format!("SUM({sval_ref})"));
                s.append(over);
                pg_check_decimal(s)
            }
            _ => unreachable!(),
        };
        rsum.push_raw(&format!(" AS __rsum_{idx}"));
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
fn render_aggregate_op(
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
                ValueKind::I64 | ValueKind::U64 | ValueKind::F64 | ValueKind::Decimal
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
                        ValueKind::I64 => "_linqr_sum_i64",
                        ValueKind::U64 => "_linqr_sum_u64",
                        ValueKind::F64 => "_linqr_sum_f64",
                        ValueKind::Decimal => "_linqr_sum_dec",
                        _ => unreachable!(),
                    };
                    let val = render_expr(ctx, dialect, expr, alias, binds)?;
                    let order = render_order(ctx, dialect, ordering, alias, None, binds)?;
                    let mut c = ChunkList::from_raw(format!("{agg_fn}("));
                    c.append(val);
                    if !order.is_empty() {
                        c.push_raw(" ORDER BY ");
                        c.append(order);
                    }
                    c.push_raw(")");
                    Ok(c)
                }
                RelationalDialect::Postgres => {
                    if pg_checked && matches!(total, ValueKind::F64 | ValueKind::Decimal) {
                        let sval = format!("{alias}.__sval_{op_idx}");
                        let base = match total {
                            ValueKind::F64 => ChunkList::from_raw(format!(
                                "(CASE WHEN SUM(CAST({sval} AS DOUBLE PRECISION)) IN ('Infinity'::double precision, '-Infinity'::double precision, 'NaN'::double precision) THEN CAST(SUM(CAST({sval} AS DOUBLE PRECISION)) AS BIGINT)::double precision ELSE COALESCE(SUM(CAST({sval} AS DOUBLE PRECISION)), 0::double precision) END)"
                            )),
                            ValueKind::Decimal => {
                                let mut c = ChunkList::from_raw("COALESCE(");
                                c.append(pg_check_decimal(ChunkList::from_raw(format!("SUM({sval})"))));
                                c.push_raw(", 0::numeric)");
                                c
                            }
                            _ => unreachable!(),
                        };
                        let mut c = ChunkList::from_raw(format!(
                            "(CASE WHEN COUNT({alias}.__rsum_{op_idx}) >= 0 THEN "
                        ));
                        c.append(base);
                        c.push_raw(" END)");
                        return Ok(c);
                    }
                    let val = render_sum_input(ctx, dialect, expr, total, alias, binds)?;
                    match total {
                        ValueKind::I64 => {
                            let mut c = ChunkList::from_raw("CAST(COALESCE(SUM(");
                            c.append(val);
                            c.push_raw("), 0) AS BIGINT)");
                            Ok(c)
                        }
                        ValueKind::U64 => {
                            let mut sum_expr = ChunkList::from_raw("SUM(");
                            sum_expr.append(val);
                            sum_expr.push_raw(")");
                            let mut c = ChunkList::from_raw("CAST(COALESCE((CASE WHEN ");
                            c.append(sum_expr.clone());
                            c.push_raw(" < 0 THEN (");
                            c.append(sum_expr.clone());
                            c.push_raw(" - 100)::numeric(2, 0) ELSE ");
                            c.append(sum_expr);
                            c.push_raw(" END), 0) AS BIGINT)");
                            Ok(c)
                        }
                        ValueKind::F64 => {
                            let order = render_order(ctx, dialect, ordering, alias, None, binds)?;
                            let mut sum_expr = ChunkList::from_raw("SUM(CAST(");
                            sum_expr.append(val);
                            sum_expr.push_raw(" AS DOUBLE PRECISION)");
                            if !order.is_empty() {
                                sum_expr.push_raw(" ORDER BY ");
                                sum_expr.append(order);
                            }
                            sum_expr.push_raw(")");
                            let mut c = ChunkList::from_raw("(CASE WHEN ");
                            c.append(sum_expr.clone());
                            c.push_raw(
                                " IN ('Infinity'::double precision, '-Infinity'::double precision, 'NaN'::double precision) THEN CAST(",
                            );
                            c.append(sum_expr.clone());
                            c.push_raw(" AS BIGINT)::double precision ELSE COALESCE(");
                            c.append(sum_expr);
                            c.push_raw(", 0::double precision) END)");
                            Ok(c)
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
                RelationalDialect::DuckDb => {
                    let val = render_sum_input(ctx, dialect, expr, total, alias, binds)?;
                    match total {
                        ValueKind::I64 | ValueKind::U64 => {
                            let mut c = ChunkList::from_raw("CAST(COALESCE(SUM(");
                            c.append(val);
                            c.push_raw("), 0) AS BIGINT)");
                            Ok(c)
                        }
                        ValueKind::F64 => {
                            let mut c = ChunkList::from_raw("COALESCE(SUM(CAST(");
                            c.append(val);
                            c.push_raw(" AS DOUBLE)), 0.0)");
                            Ok(c)
                        }
                        ValueKind::Decimal => {
                            let mut c = ChunkList::from_raw("COALESCE(SUM(");
                            c.append(val);
                            c.push_raw("), 0)");
                            Ok(c)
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
                    let order = render_order(ctx, dialect, ordering, alias, None, binds)?;
                    let fn_name = if is_dec { "_linqr_avg_dec(" } else { "_linqr_avg(" };
                    let mut c = ChunkList::from_raw(fn_name);
                    c.append(val);
                    if !order.is_empty() {
                        c.push_raw(" ORDER BY ");
                        c.append(order);
                    }
                    c.push_raw(")");
                    Ok(c)
                }
                RelationalDialect::Postgres => {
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
                RelationalDialect::DuckDb => {
                    let mut c = ChunkList::from_raw("CAST(AVG(");
                    c.append(val);
                    c.push_raw(") AS DOUBLE)");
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
    let right_rel = compile_subquery_as(
        &sj.right,
        sj.relation_slot,
        sj_alias,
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

    let prefix = if sj.presence {
        "EXISTS (SELECT 1 FROM "
    } else {
        "NOT EXISTS (SELECT 1 FROM "
    };
    let mut c = ChunkList::from_raw(prefix);
    c.append(right_rel.from_clause);
    c.push_raw(" WHERE ");
    c.append(ChunkList::join(eq_parts, " AND "));
    c.push_raw(")");
    Ok(c)
}

fn render_block_where(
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
    let mut parts = Vec::with_capacity(usize::from(block.filter.is_some()) + block.semi_joins.len());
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

// SQLite matches partial index predicates syntactically. The same non-null Boolean
// can be a bare flag in a partial index or a leading equality key in a composite
// index. Preserve both forms in predicate positions on the 0/1 storage domain.
fn render_predicate(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let expr = render_expr(ctx, dialect, id, col_prefix, binds)?;
    if dialect.bool_as_integer()
        && matches!(ctx.node(id), ExprNode::Field(_))
        && ctx.ty(id).kind == ValueKind::Bool
        && !ctx.ty(id).nullable
    {
        let mut predicate = ChunkList::from_raw("(");
        predicate.append(expr.clone());
        predicate.push_raw(" AND ");
        predicate.append(expr);
        predicate.push_raw(" = 1)");
        return Ok(predicate);
    }
    Ok(expr)
}

fn render_arith_expr(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    op: ArithOp,
    l: ExprId,
    r: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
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
                let lhs = render_expr(ctx, dialect, l, col_prefix, binds)?;
                let rhs = render_expr(ctx, dialect, r, col_prefix, binds)?;
                let udf = match op {
                    ArithOp::Add => "_linqr_dec_add",
                    ArithOp::Sub => "_linqr_dec_sub",
                    ArithOp::Mul => "_linqr_dec_mul",
                    ArithOp::Div => "_linqr_dec_div",
                };
                let mut c = ChunkList::from_raw(format!("{udf}("));
                c.append(lhs);
                c.push_raw(", ");
                c.append(rhs);
                c.push_raw(")");
                Ok(c)
            }
            RelationalDialect::Postgres => {
                if op == ArithOp::Div {
                    return Err(RelationalShapeRefusal::UncheckedDecimalArithmetic);
                }
                let lhs = render_expr(ctx, dialect, l, col_prefix, binds)?;
                let rhs = render_expr(ctx, dialect, r, col_prefix, binds)?;
                let mut raw = ChunkList::from_raw("(");
                raw.append(lhs);
                raw.push_raw(&format!(" {sym} "));
                raw.append(rhs);
                raw.push_raw(")");
                Ok(pg_check_decimal(raw))
            }
            RelationalDialect::DuckDb => {
                let lhs = render_expr(ctx, dialect, l, col_prefix, binds)?;
                let rhs = render_expr(ctx, dialect, r, col_prefix, binds)?;
                let mut c = ChunkList::from_raw("(");
                c.append(lhs);
                c.push_raw(&format!(" {sym} "));
                c.append(rhs);
                c.push_raw(")");
                Ok(c)
            }
        };
    }

    if kind == ValueKind::I64 {
        if dialect == RelationalDialect::SqliteHeadless {
            return Err(RelationalShapeRefusal::UncheckedIntegerArithmetic);
        }
        let lhs = render_expr(ctx, dialect, l, col_prefix, binds)?;
        let rhs = render_expr(ctx, dialect, r, col_prefix, binds)?;
        if dialect == RelationalDialect::SqliteChecked {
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
            return Ok(c);
        }
        // PostgreSQL chooses the operator from physical operand types. One
        // bigint operand widens the pair before arithmetic, even for two int2s.
        let widen = dialect.is_pg()
            && !matches!(ctx.node(l), ExprNode::Param(_))
            && !matches!(ctx.node(r), ExprNode::Param(_));
        let mut c = ChunkList::from_raw(if widen { "(CAST(" } else { "(" });
        c.append(lhs);
        if widen {
            c.push_raw(" AS BIGINT)");
        }
        c.push_raw(&format!(" {sym} "));
        c.append(rhs);
        c.push_raw(")");
        return Ok(c);
    }

    if kind == ValueKind::U64 {
        let lhs = render_expr(ctx, dialect, l, col_prefix, binds)?;
        let rhs = render_expr(ctx, dialect, r, col_prefix, binds)?;
        return match dialect {
            RelationalDialect::SqliteChecked => {
                let udf = match op {
                    ArithOp::Add => "_linqr_uadd",
                    ArithOp::Sub => "_linqr_usub",
                    ArithOp::Mul => "_linqr_umul",
                    ArithOp::Div => "_linqr_udiv",
                };
                let mut c = ChunkList::from_raw(format!("{udf}("));
                c.append(lhs);
                c.push_raw(", ");
                c.append(rhs);
                c.push_raw(")");
                Ok(c)
            }
            RelationalDialect::Postgres => {
                let mut res = if op == ArithOp::Div {
                    ChunkList::from_raw("TRUNC(CAST(")
                } else {
                    ChunkList::from_raw("(CAST(")
                };
                res.append(lhs);
                res.push_raw(&format!(" AS NUMERIC) {sym} CAST("));
                res.append(rhs);
                res.push_raw(" AS NUMERIC))");
                Ok(pg_check_u64(res))
            }
            RelationalDialect::SqliteHeadless | RelationalDialect::DuckDb => {
                let mut c = ChunkList::from_raw("(");
                c.append(lhs);
                c.push_raw(&format!(" {sym} "));
                c.append(rhs);
                c.push_raw(")");
                Ok(c)
            }
        };
    }

    if kind == ValueKind::F64 {
        let lhs = render_expr(ctx, dialect, l, col_prefix, binds)?;
        let rhs = render_expr(ctx, dialect, r, col_prefix, binds)?;
        return match dialect {
            RelationalDialect::SqliteChecked => {
                let udf = match op {
                    ArithOp::Add => "_linqr_fadd",
                    ArithOp::Sub => "_linqr_fsub",
                    ArithOp::Mul => "_linqr_fmul",
                    ArithOp::Div => "_linqr_fdiv",
                };
                let mut c = ChunkList::from_raw(format!("{udf}("));
                c.append(lhs);
                c.push_raw(", ");
                c.append(rhs);
                c.push_raw(")");
                Ok(c)
            }
            RelationalDialect::Postgres => {
                let mut lhs_dp = ChunkList::from_raw("CAST(");
                lhs_dp.append(lhs);
                lhs_dp.push_raw(" AS DOUBLE PRECISION)");

                let mut rhs_dp = ChunkList::from_raw("CAST(");
                rhs_dp.append(rhs);
                rhs_dp.push_raw(" AS DOUBLE PRECISION)");

                let mut raw = ChunkList::from_raw("(");
                raw.append(lhs_dp.clone());
                raw.push_raw(&format!(" {sym} "));
                raw.append(rhs_dp.clone());
                raw.push_raw(")");

                if op == ArithOp::Div {
                    let mut c = ChunkList::from_raw("(CASE WHEN (");
                    c.append(rhs_dp);
                    c.push_raw(") = 0.0::double precision AND (");
                    c.append(lhs_dp);
                    c.push_raw(
                        ") IS NOT NULL THEN (1.0::numeric / 0.0::numeric)::double precision WHEN (",
                    );
                    c.append(raw.clone());
                    c.push_raw(
                        ") IN ('Infinity'::double precision, '-Infinity'::double precision, 'NaN'::double precision) THEN CAST((",
                    );
                    c.append(raw.clone());
                    c.push_raw(") AS BIGINT)::double precision ELSE (");
                    c.append(raw);
                    c.push_raw(") END)");
                    Ok(c)
                } else {
                    Ok(pg_check_f64(raw))
                }
            }
            RelationalDialect::SqliteHeadless | RelationalDialect::DuckDb => {
                let mut c = ChunkList::from_raw("(");
                c.append(lhs);
                c.push_raw(&format!(" {sym} "));
                c.append(rhs);
                c.push_raw(")");
                Ok(c)
            }
        };
    }

    let lhs = render_expr(ctx, dialect, l, col_prefix, binds)?;
    let rhs = render_expr(ctx, dialect, r, col_prefix, binds)?;
    let mut c = ChunkList::from_raw("(");
    c.append(lhs);
    c.push_raw(&format!(" {sym} "));
    c.append(rhs);
    c.push_raw(")");
    Ok(c)
}

fn render_expr(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let is_pg = dialect.is_pg();
    let bool_int = dialect.bool_as_integer();
    let false_lit = if bool_int { "0" } else { "FALSE" };
    Ok(match ctx.node(id) {
        ExprNode::ConstBool(true) => ChunkList::from_raw(if bool_int { "1 = 1" } else { "TRUE" }),
        ExprNode::ConstBool(false) => ChunkList::from_raw(if bool_int { "1 = 0" } else { "FALSE" }),
        ExprNode::Field(fid) => {
            let col = ctx.col_name(*fid);
            if col_prefix.is_empty() {
                ChunkList::from_raw(col)
            } else {
                ChunkList::from_raw(format!("{col_prefix}.{col}"))
            }
        }
        ExprNode::Param(pid) => {
            if !bool_int && ctx.ty(id).kind == ValueKind::Null {
                return Ok(ChunkList::from_raw("NULL"));
            }
            let slot = binds.len();
            binds.push(BindRecipe::Direct(*pid));
            let mut c = ChunkList::new();
            if is_pg && ctx.ty(id).kind == ValueKind::Decimal {
                c.push_raw("(");
                c.push_bind(slot);
                c.push_raw(")::numeric");
            } else {
                c.push_bind(slot);
            }
            c
        }
        ExprNode::Not(x) => {
            let mut c = ChunkList::from_raw("(NOT (");
            c.append(render_expr(ctx, dialect, *x, col_prefix, binds)?);
            c.push_raw("))");
            c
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
                let mut c = ChunkList::from_raw("CASE");
                for &child in items {
                    c.push_raw(" WHEN (");
                    c.append(render_expr(ctx, dialect, child, col_prefix, binds)?);
                    c.push_raw(when);
                }
                c.push_raw(otherwise);
                c
            } else {
                let mut parts = Vec::with_capacity(items.len());
                for &child in items {
                    let mut p = ChunkList::from_raw("(");
                    p.append(render_predicate(ctx, dialect, child, col_prefix, binds)?);
                    p.push_raw(")");
                    parts.push(p);
                }
                let mut group = ChunkList::from_raw("(");
                group.append(ChunkList::join(parts, if is_and { " AND " } else { " OR " }));
                group.push_raw(")");
                group
            }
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
                    render_ranked(ctx, dialect, *l, col_prefix, binds)?,
                    render_ranked(ctx, dialect, *r, col_prefix, binds)?,
                )
            } else {
                (
                    render_binary(ctx, dialect, *l, col_prefix, binds)?,
                    render_expr(ctx, dialect, *r, col_prefix, binds)?,
                )
            };
            let nullable = ctx.ty(*l).nullable || ctx.ty(*r).nullable;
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
            render_arith_expr(ctx, dialect, id, *op, *l, *r, col_prefix, binds)?
        }
        ExprNode::IsNull(x) => {
            let mut c = ChunkList::from_raw("(");
            c.append(render_expr(ctx, dialect, *x, col_prefix, binds)?);
            c.push_raw(" IS NULL)");
            c
        }
        ExprNode::IsNotNull(x) => {
            let mut c = ChunkList::from_raw("(");
            c.append(render_expr(ctx, dialect, *x, col_prefix, binds)?);
            c.push_raw(" IS NOT NULL)");
            c
        }
        ExprNode::EqNullable(l, r) => {
            let op_sql = if bool_int {
                " IS "
            } else {
                " IS NOT DISTINCT FROM "
            };
            let mut c = ChunkList::from_raw("(");
            c.append(render_binary(ctx, dialect, *l, col_prefix, binds)?);
            c.push_raw(op_sql);
            c.append(render_expr(ctx, dialect, *r, col_prefix, binds)?);
            c.push_raw(")");
            c
        }
        ExprNode::NeNullable(l, r) => {
            let op_sql = if bool_int {
                " IS NOT "
            } else {
                " IS DISTINCT FROM "
            };
            let mut c = ChunkList::from_raw("(");
            c.append(render_binary(ctx, dialect, *l, col_prefix, binds)?);
            c.push_raw(op_sql);
            c.append(render_expr(ctx, dialect, *r, col_prefix, binds)?);
            c.push_raw(")");
            c
        }
        ExprNode::Coalesce(l, r) => {
            let mut c = ChunkList::from_raw("COALESCE(");
            c.append(render_expr(ctx, dialect, *l, col_prefix, binds)?);
            c.push_raw(", ");
            c.append(render_expr(ctx, dialect, *r, col_prefix, binds)?);
            c.push_raw(")");
            c
        }
        ExprNode::Trim(x) => {
            let fn_name = if is_pg { "BTRIM(" } else { "TRIM(" };
            let mut c = ChunkList::from_raw(fn_name);
            c.append(render_expr(ctx, dialect, *x, col_prefix, binds)?);
            c.push_raw(", '");
            c.push_raw(TRIM_WHITESPACE);
            c.push_raw("')");
            c
        }
        ExprNode::Lower(x) => {
            let inner = render_expr(ctx, dialect, *x, col_prefix, binds)?;
            match dialect {
                RelationalDialect::SqliteChecked => {
                    let mut c = ChunkList::from_raw("_linqr_lower(");
                    c.append(inner);
                    c.push_raw(")");
                    c
                }
                RelationalDialect::Postgres => {
                    let mut c = ChunkList::from_raw("(LOWER((");
                    c.append(inner);
                    c.push_raw(") COLLATE \"und-x-icu\") COLLATE \"C\")");
                    c
                }
                RelationalDialect::SqliteHeadless | RelationalDialect::DuckDb => {
                    let mut c = ChunkList::from_raw("LOWER(");
                    c.append(inner);
                    c.push_raw(")");
                    c
                }
            }
        }
        ExprNode::Upper(x) => {
            let inner = render_expr(ctx, dialect, *x, col_prefix, binds)?;
            match dialect {
                RelationalDialect::SqliteChecked => {
                    let mut c = ChunkList::from_raw("_linqr_upper(");
                    c.append(inner);
                    c.push_raw(")");
                    c
                }
                RelationalDialect::Postgres => {
                    let mut c = ChunkList::from_raw("(UPPER((");
                    c.append(inner);
                    c.push_raw(") COLLATE \"und-x-icu\") COLLATE \"C\")");
                    c
                }
                RelationalDialect::SqliteHeadless | RelationalDialect::DuckDb => {
                    let mut c = ChunkList::from_raw("UPPER(");
                    c.append(inner);
                    c.push_raw(")");
                    c
                }
            }
        }
        ExprNode::ByteLen(x) => {
            if !bool_int {
                let mut c = ChunkList::from_raw("OCTET_LENGTH(");
                c.append(render_expr(ctx, dialect, *x, col_prefix, binds)?);
                c.push_raw(")");
                c
            } else {
                let mut c = ChunkList::from_raw("LENGTH(CAST(");
                c.append(render_expr(ctx, dialect, *x, col_prefix, binds)?);
                c.push_raw(" AS BLOB))");
                c
            }
        }
        ExprNode::CharCount(x) => {
            let fn_name = if is_pg { "CHAR_LENGTH(" } else { "LENGTH(" };
            let mut c = ChunkList::from_raw(fn_name);
            c.append(render_expr(ctx, dialect, *x, col_prefix, binds)?);
            c.push_raw(")");
            c
        }
        ExprNode::StartsWith(t, pid) => {
            let lhs = render_expr(ctx, dialect, *t, col_prefix, binds)?;
            let slot = binds.len();
            binds.push(BindRecipe::Direct(*pid));
            let nullable = ctx.ty(*t).nullable;
            let mut core = ChunkList::new();
            if !bool_int {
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
        ExprNode::EndsWith(t, pid) => {
            let lhs = render_expr(ctx, dialect, *t, col_prefix, binds)?;
            let slot = binds.len();
            binds.push(BindRecipe::Direct(*pid));
            let nullable = ctx.ty(*t).nullable;
            let mut core = ChunkList::from_raw("(");
            match dialect {
                RelationalDialect::Postgres => {
                    core.push_raw("CHAR_LENGTH(");
                    core.append(lhs.clone());
                    core.push_raw(") >= CHAR_LENGTH(");
                    core.push_bind(slot);
                    core.push_raw(") AND (RIGHT(");
                    core.append(lhs);
                    core.push_raw(", CHAR_LENGTH(");
                    core.push_bind(slot);
                    core.push_raw(")) COLLATE \"C\") = (");
                    core.push_bind(slot);
                    core.push_raw(" COLLATE \"C\")");
                }
                RelationalDialect::DuckDb => {
                    core.push_raw("LENGTH(");
                    core.append(lhs.clone());
                    core.push_raw(") >= LENGTH(");
                    core.push_bind(slot);
                    core.push_raw(") AND RIGHT(");
                    core.append(lhs);
                    core.push_raw(", LENGTH(");
                    core.push_bind(slot);
                    core.push_raw(")) = ");
                    core.push_bind(slot);
                }
                RelationalDialect::SqliteHeadless | RelationalDialect::SqliteChecked => {
                    core.push_raw("LENGTH(");
                    core.append(lhs.clone());
                    core.push_raw(") >= LENGTH(");
                    core.push_bind(slot);
                    core.push_raw(") AND (SUBSTR(");
                    core.append(lhs.clone());
                    core.push_raw(", LENGTH(");
                    core.append(lhs);
                    core.push_raw(") - LENGTH(");
                    core.push_bind(slot);
                    core.push_raw(") + 1) COLLATE BINARY) = (");
                    core.push_bind(slot);
                    core.push_raw(" COLLATE BINARY)");
                }
            }
            core.push_raw(")");
            if nullable {
                let mut wrapped = ChunkList::from_raw("COALESCE(");
                wrapped.append(core);
                wrapped.push_raw(&format!(", {false_lit})"));
                wrapped
            } else {
                core
            }
        }
        ExprNode::Matches(..) => return Err(RelationalShapeRefusal::TextPattern),
        ExprNode::Contains(t, pid) => {
            let lhs = render_expr(ctx, dialect, *t, col_prefix, binds)?;
            let slot = binds.len();
            binds.push(BindRecipe::Direct(*pid));
            let nullable = ctx.ty(*t).nullable;
            let mut core = ChunkList::new();
            if !bool_int {
                core.push_raw("(STRPOS(");
                core.append(lhs);
                core.push_raw(", ");
                core.push_bind(slot);
                core.push_raw(") > 0)");
            } else {
                core.push_raw("(INSTR(");
                core.append(lhs);
                core.push_raw(", ");
                core.push_bind(slot);
                core.push_raw(") > 0)");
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
        ExprNode::InSet(value, pid) => {
            let ty = ctx.ty(*value);
            if dialect == RelationalDialect::SqliteHeadless && ty.kind == ValueKind::F64 {
                return Err(RelationalShapeRefusal::FloatMembership);
            }
            let operand = render_expr(ctx, dialect, *value, col_prefix, binds)?;
            render_in_set(dialect, ty, operand, ctx.is_fallible(*value), *pid, binds)
        }
        ExprNode::CaseWhen { arms, else_expr } => {
            let mut c = ChunkList::from_raw("CASE");
            for &(cond, val) in arms {
                c.push_raw(" WHEN ");
                c.append(render_expr(ctx, dialect, cond, col_prefix, binds)?);
                c.push_raw(" THEN ");
                c.append(render_expr(ctx, dialect, val, col_prefix, binds)?);
            }
            c.push_raw(" ELSE ");
            c.append(render_expr(ctx, dialect, *else_expr, col_prefix, binds)?);
            c.push_raw(" END");
            c
        }
        ExprNode::GroupSlot {
            generation, slot, ..
        } => {
            let col = format!("__g{generation}_{slot}");
            if col_prefix.is_empty() {
                ChunkList::from_raw(col)
            } else {
                ChunkList::from_raw(format!("{col_prefix}.{col}"))
            }
        }
        _ => {
            return Err(RelationalShapeRefusal::UnsupportedOperator(
                "unhandled expression node",
            ));
        }
    })
}

fn col_type_for_kind(kind: ValueKind) -> Option<ColType> {
    match kind {
        ValueKind::U64 => Some(ColType::U64),
        ValueKind::I64 => Some(ColType::I64),
        ValueKind::Bool => Some(ColType::Bool),
        ValueKind::Str => Some(ColType::Text),
        ValueKind::Enum(_) => Some(ColType::Sym),
        ValueKind::Bytes => Some(ColType::Bytes),
        ValueKind::F64 => Some(ColType::F64),
        ValueKind::Timestamp => Some(ColType::Timestamp),
        ValueKind::Date => Some(ColType::Date),
        ValueKind::Uuid => Some(ColType::Uuid),
        ValueKind::Decimal => Some(ColType::Decimal),
        ValueKind::Null | ValueKind::List | _ => None,
    }
}

fn render_in_set(
    dialect: RelationalDialect,
    ty: ValueType,
    operand: ChunkList,
    checked: bool,
    pid: ParamId,
    binds: &mut Vec<BindRecipe>,
) -> ChunkList {
    let slot = binds.len();
    if dialect == RelationalDialect::DuckDb {
        let Some(col_ty) = col_type_for_kind(ty.kind) else {
            binds.push(BindRecipe::JsonArray(pid));
            return ChunkList::from_raw("FALSE");
        };
        binds.push(BindRecipe::Array(pid, col_ty));
        let mut sql = ChunkList::from_raw("COALESCE((SELECT BOOL_OR(_e.v IS NOT DISTINCT FROM ");
        sql.append(operand);
        sql.push_raw(") FROM UNNEST(");
        sql.push_bind(slot);
        sql.push_raw(") AS _e(v)), FALSE)");
        return sql;
    }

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
            let mut sql = ChunkList::from_raw("(array_position(");
            sql.push_bind(slot);
            sql.push_raw(", ");
            sql.append(operand);
            sql.push_raw(") IS NOT NULL)");
            return sql;
        }
    }
    binds.push(BindRecipe::JsonArray(pid));
    let mut sql = ChunkList::new();
    if ty.nullable {
        sql.push_raw("(CASE WHEN ");
        sql.append(operand.clone());
        sql.push_raw(if pg {
            " IS NULL THEN EXISTS (SELECT 1 FROM jsonb_array_elements("
        } else {
            " IS NULL THEN EXISTS (SELECT 1 FROM json_each("
        });
        sql.push_bind(slot);
        sql.push_raw(if pg {
            "::jsonb) AS _e WHERE jsonb_typeof(_e) = 'null') ELSE "
        } else {
            ") WHERE type = 'null') ELSE "
        });
    }
    sql.push_raw("COALESCE(");
    if pg {
        let (prefix, suffix, item, kind) = match ty.kind {
            ValueKind::Bytes => ("UPPER(ENCODE(", ", 'hex'))", "_e #>> '{}'", "string"),
            ValueKind::Str | ValueKind::Enum(_) => ("(", " COLLATE \"C\")", "_e #>> '{}'", "string"),
            ValueKind::Bool => ("", "", "(_e)::boolean", "boolean"),
            ValueKind::F64 => ("", "", "(_e)::double precision", "number"),
            ValueKind::I64 | ValueKind::U64 => ("", "", "(_e)::bigint", "number"),
            ValueKind::Decimal => ("", "", "(_e)::numeric", ""),
            _ => unreachable!("membership requires a scalar operand"),
        };
        sql.push_raw(prefix);
        sql.append(operand);
        sql.push_raw(suffix);
        // An empty IN subquery can suppress evaluation of its left expression.
        // A scalar array comparison evaluates both operands, even for an empty array.
        sql.push_raw(if checked { " = ANY(ARRAY(" } else { " IN (" });
        if ty.kind == ValueKind::Decimal {
            sql.push_raw("SELECT (_e)::numeric FROM jsonb_array_elements_text(");
            sql.push_bind(slot);
            sql.push_raw("::jsonb) AS _e WHERE _e IS NOT NULL");
        } else {
            sql.push_raw(&format!("SELECT {item} FROM jsonb_array_elements("));
            sql.push_bind(slot);
            sql.push_raw(&format!("::jsonb) AS _e WHERE jsonb_typeof(_e) = '{kind}'"));
        }
        if checked {
            sql.push_raw(")");
        }
        sql.push_raw("), FALSE)");
    } else {
        let hex = matches!(
            ty.kind,
            ValueKind::Bytes | ValueKind::Uuid | ValueKind::Decimal
        );
        if hex {
            sql.push_raw("HEX(");
        }
        sql.append(operand);
        if hex {
            sql.push_raw(")");
        }
        if matches!(ty.kind, ValueKind::Str | ValueKind::Enum(_)) {
            sql.push_raw(" COLLATE BINARY");
        }
        let item = if ty.kind == ValueKind::F64 {
            "_linqr_f64(value)"
        } else {
            "value"
        };
        sql.push_raw(&format!(" IN (SELECT {item} FROM json_each("));
        sql.push_bind(slot);
        sql.push_raw(")), 0)");
    }
    if ty.nullable {
        sql.push_raw(" END)");
    }
    sql
}

fn render_binary(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let mut chunks = render_expr(ctx, dialect, id, col_prefix, binds)?;
    if matches!(ctx.ty(id).kind, ValueKind::Str | ValueKind::Enum(_)) {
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
            RelationalDialect::DuckDb => {}
        }
    }
    Ok(chunks)
}

fn render_ranked(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let sql = render_binary(ctx, dialect, id, col_prefix, binds)?;
    Ok(match ctx.ty(id).enum_meta().map(|m| m.variants) {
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
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    ordering: &PhysicalOrdering,
    alias: &str,
    tie_breaker: Option<&str>,
    binds: &mut Vec<BindRecipe>,
) -> Result<ChunkList, RelationalShapeRefusal> {
    let mut parts = Vec::new();
    if let PhysicalOrdering::By(keys) = ordering {
        for key in keys {
            let mut expr = render_ranked(ctx, dialect, key.expr, alias, binds)?;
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

// Each term is non-null without requiring any particular value or type from the checked
// expression. Addition consumes all terms and COUNT can count each evaluated input row.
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
    Ok(ChunkList::join(terms, " + "))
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
enum BlockPlacement {
    Terminal,
    BeforeProjection,
    BeforeStage,
}

#[allow(clippy::too_many_arguments)]
fn render_block_subquery(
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
        let mut guarded = ChunkList::from_raw(&format!("(typeof({alias}.{col}) IS NULL OR ("));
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
            let mut guarded = ChunkList::from_raw(&format!("({alias}.{row} IS NULL OR ("));
            guarded.append(predicate);
            guarded.push_raw("))");
            where_clause = Some(guarded);
        }
    } else {
        input.append(from_source);
    }
    if !(require_input && empty) {
        if let Some(predicate) = where_clause.take() {
            input.push_raw(" WHERE ");
            input.append(predicate);
        }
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
    let order = render_order(ctx, dialect, &block.ordering, alias, None, binds)?;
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
            sql.push_raw(if dialect.is_sqlite() {
                " LIMIT -1 OFFSET 0"
            } else {
                " OFFSET 0"
            });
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
    /// Days since 1970-01-01.
    Date(i32),
    /// Microseconds since 1970-01-01T00:00:00Z.
    Timestamp(i64),
    Uuid(u128),
    Array(ColType, Vec<Scalar>),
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
        Scalar::F64(v) => RelationalValue::F64(if v.0 == 0.0 { 0.0 } else { v.0 }),
        Scalar::Timestamp(micros) if bool_as_integer => RelationalValue::I64(*micros),
        Scalar::Date(days) if bool_as_integer => RelationalValue::I64(i64::from(*days)),
        Scalar::Uuid(v) if bool_as_integer => RelationalValue::Bytes(v.to_be_bytes().to_vec()),
        Scalar::Timestamp(micros) => RelationalValue::Timestamp(*micros),
        Scalar::Date(days) => RelationalValue::Date(*days),
        Scalar::Uuid(v) => RelationalValue::Uuid(*v),
        Scalar::Decimal(d) => {
            if bool_as_integer {
                RelationalValue::Bytes(d.to_ordered_bytes().to_vec())
            } else {
                RelationalValue::Text(d.to_string())
            }
        }
        Scalar::List(_) => unreachable!("list parameters require an array bind recipe"),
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
                RelationalValue::Text(format_json_array(items, bool_as_int))
            }
            BindRecipe::Array(pid, ty) => {
                let Scalar::List(items) = &params[pid.0 as usize] else {
                    unreachable!("Array binds a Scalar::List")
                };
                RelationalValue::Array(*ty, items.clone())
            }
        };
        out.push(val);
    }
    Ok(out)
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                write!(out, "\\u{:04x}", c as u32).unwrap();
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Formats a slice of validated column [`Scalar`]s as an RFC-8259 JSON array without external
/// dependencies.
pub fn format_json_array(items: &[Scalar], sqlite: bool) -> String {
    let mut out = String::with_capacity(2 + items.len() * 8);
    out.push('[');
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        match item {
            Scalar::Bytes(bytes) => {
                out.push('"');
                for byte in bytes {
                    write!(out, "{byte:02X}").unwrap();
                }
                out.push('"');
            }
            Scalar::Uuid(value) => {
                write!(out, "\"{value:032X}\"").unwrap();
            }
            Scalar::Decimal(value) => {
                if sqlite {
                    out.push('"');
                    for byte in value.to_ordered_bytes() {
                        write!(out, "{byte:02X}").unwrap();
                    }
                    out.push('"');
                } else {
                    write!(out, "\"{value}\"").unwrap();
                }
            }
            Scalar::Bool(value) => {
                if sqlite {
                    out.push(if *value { '1' } else { '0' });
                } else {
                    out.push_str(if *value { "true" } else { "false" });
                }
            }
            Scalar::Null => out.push_str("null"),
            Scalar::I64(value) | Scalar::Timestamp(value) => {
                write!(out, "{value}").unwrap();
            }
            Scalar::Date(value) => {
                write!(out, "{value}").unwrap();
            }
            Scalar::U64(value) => {
                write!(out, "{value}").unwrap();
            }
            // SQLite's JSON decimal parser can round a finite f64 to an adjacent
            // value. An i64 JSON token transports every bit through json_each.
            Scalar::F64(value) if sqlite => {
                write!(out, "{}", value.0.to_bits() as i64).unwrap();
            }
            Scalar::F64(value) => {
                let f = if value.0 == 0.0 { 0.0 } else { value.0 };
                debug_assert!(f.is_finite());
                write!(out, "{f}").unwrap();
            }
            Scalar::Str(value) => push_json_str(&mut out, value),
            Scalar::Sym(value) => push_json_str(&mut out, value.name()),
            Scalar::List(_) => unreachable!("a membership list holds column values"),
            Scalar::Invalid(_) => {
                unreachable!("invalid scalars are refused before JSON serialization")
            }
        }
    }
    out.push(']');
    out
}
