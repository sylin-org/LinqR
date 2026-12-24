//! Value-free SQL chunk compilation and parameter binding shared across relational adapters.

use crate::plan::{
    GroupSegment, PhysicalJoinKind, PhysicalJoinSpec, PhysicalOrdering, PhysicalSemiJoin,
    PhysicalSubquery, PhysicalTemplate, PhysicalWindow, ProjectionShape, QueryBlock, RelationSlot,
    TerminalDemand, ValueType, TRIM_WHITESPACE,
};
use crate::sql::{column_name, sqlite_udf, table_name};
use linqr::entity::{ColType, Schema};
use linqr::ir::{
    expression_is_fallible, AggregateOp, ArithOp, CmpOp, ExprId, ExprNode, FieldId, GroupSlot,
    ParamId, SortDir, TypedNode, ValueKind,
};
use std::fmt::Write as _;

/// Quotes a SQL identifier (`"name"`, doubling any embedded `"`).
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn sql_col_ident(col: &linqr::entity::ColumnDef) -> String {
    quote_ident(&column_name(col))
}

/// Parameter placeholder rendering convention for textual SQL inspection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceholderStyle {
    /// SQLite numbered placeholders (`?1`, `?2`, ...).
    QuestionNumbered,
    /// PostgreSQL numbered placeholders (`$1`, `$2`, ...).
    DollarNumbered,
}

/// Declarative parameter binding recipe. Stores no runtime [`linqr::ir::Scalar`] values.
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

    /// Resolve all relation slots before emitting any part of the statement.
    /// Only a caller that omits the mapping entirely opts into schema names.
    pub fn visit<S: AsRef<str>>(
        &self,
        tables: Option<&[S]>,
        mut emit: impl FnMut(SqlPart<'_>),
    ) -> Result<(), crate::StorageError> {
        if let Some(names) = tables {
            for chunk in &self.0 {
                if let SqlChunk::Table { slot, .. } = chunk {
                    if usize::from(slot.0) >= names.len() {
                        return Err(crate::StorageError::value(format!("missing table for relation {}", slot.0)));
                    }
                }
            }
        }
        for chunk in &self.0 {
            match chunk {
                SqlChunk::Raw(raw) => emit(SqlPart::Sql(raw)),
                SqlChunk::Bind(slot) => emit(SqlPart::Bind(*slot)),
                SqlChunk::Table { slot, default_name } => {
                    let name = tables.map_or(default_name.as_str(), |t| t[usize::from(slot.0)].as_ref());
                    emit(SqlPart::Sql(&quote_ident(name)));
                }
            }
        }
        Ok(())
    }

    /// Returns `true` when every relation slot in this chunk list matches its default schema name
    /// in `tables`, allowing callers to reuse a pre-rendered SQL string without allocating.
    pub fn matches_default_tables<S: AsRef<str>>(&self, tables: &[S]) -> bool {
        for chunk in &self.0 {
            if let SqlChunk::Table { slot, default_name } = chunk {
                match tables.get(usize::from(slot.0)) {
                    Some(name) if name.as_ref() == default_name.as_str() => {}
                    _ => return false,
                }
            }
        }
        true
    }

    /// Render with the quoted schema names.
    pub fn render(&self, style: PlaceholderStyle) -> String {
        self.render_bound::<String>(style, None).expect("schema names need no slot mapping")
    }

    pub fn render_with_tables<S: AsRef<str>>(
        &self, style: PlaceholderStyle, tables: &[S],
    ) -> Result<String, crate::StorageError> {
        self.render_bound(style, Some(tables))
    }

    fn render_bound<S: AsRef<str>>(
        &self, style: PlaceholderStyle, tables: Option<&[S]>,
    ) -> Result<String, crate::StorageError> {
        let mut sql = String::new();
        let prefix = match style {
            PlaceholderStyle::QuestionNumbered => '?',
            PlaceholderStyle::DollarNumbered => '$',
        };
        self.visit(tables, |part| match part {
            SqlPart::Sql(raw) => sql.push_str(raw),
            SqlPart::Bind(slot) => write!(sql, "{prefix}{}", slot + 1).unwrap(),
        })?;
        Ok(sql)
    }
}

/// A fragment with all relation names resolved. Values remain separate.
pub enum SqlPart<'a> {
    Sql(&'a str),
    Bind(usize),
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
    /// PostgreSQL syntax with `pgvector` extension enabled (`vector(N)`, `<->`, `<=>`, `<#>`).
    PostgresPgVector,
}

/// Explicit physical and syntax capabilities of a relational SQL dialect.
///
/// Separates physical value representation (such as boolean, temporal, UUID,
/// decimal, and JSON-array encoding) from syntax rules so adapters and
/// compilers never infer storage layout from unrelated flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DialectCapabilities {
    pub placeholder_style: PlaceholderStyle,
    /// Booleans are stored as `0`/`1` integers rather than native SQL `BOOLEAN`.
    pub bool_as_integer: bool,
    /// `Date` and `Timestamp` are stored as `INTEGER` (days / microseconds) rather than native types.
    pub temporal_as_integer: bool,
    /// `Uuid` is stored as a 16-byte big-endian `BLOB` rather than a native `UUID` type.
    pub uuid_as_bytes: bool,
    /// `Decimal` is stored as a 24-byte order-preserving `BLOB` rather than SQL `NUMERIC`.
    pub decimal_as_ordered_blob: bool,
    /// `Vector<N>` is bound as `pgvector` text (`"[1,2,3]"`) rather than packed little-endian `BLOB`.
    pub vector_as_text: bool,
    /// `F64` values inside JSON membership arrays travel as `i64` IEEE-754 bit patterns
    /// decoded via `_linqr_f64(value)` so the engine's JSON parser never rounds them.
    pub json_f64_as_i64_bits: bool,
    /// Checked `_linqr_*` scalar and aggregate UDFs are registered on the connection.
    pub checked_udfs: bool,
    /// Native PostgreSQL `pgvector` distance operators (`<->`, `<=>`, `<#>`) are available.
    pub pgvector: bool,
    /// Subquery optimization fence clause.
    pub fence: &'static str,
}

impl RelationalDialect {
    pub const fn capabilities(self) -> DialectCapabilities {
        match self {
            Self::SqliteHeadless => DialectCapabilities {
                placeholder_style: PlaceholderStyle::QuestionNumbered,
                bool_as_integer: true,
                temporal_as_integer: true,
                uuid_as_bytes: true,
                decimal_as_ordered_blob: true,
                vector_as_text: false,
                json_f64_as_i64_bits: true,
                checked_udfs: false,
                pgvector: false,
                fence: " LIMIT -1 OFFSET 0",
            },
            Self::SqliteChecked => DialectCapabilities {
                placeholder_style: PlaceholderStyle::QuestionNumbered,
                bool_as_integer: true,
                temporal_as_integer: true,
                uuid_as_bytes: true,
                decimal_as_ordered_blob: true,
                vector_as_text: false,
                json_f64_as_i64_bits: true,
                checked_udfs: true,
                pgvector: false,
                fence: " LIMIT -1 OFFSET 0",
            },
            Self::Postgres => DialectCapabilities {
                placeholder_style: PlaceholderStyle::DollarNumbered,
                bool_as_integer: false,
                temporal_as_integer: false,
                uuid_as_bytes: false,
                decimal_as_ordered_blob: false,
                vector_as_text: false,
                json_f64_as_i64_bits: false,
                checked_udfs: false,
                pgvector: false,
                fence: " OFFSET 0",
            },
            Self::PostgresPgVector => DialectCapabilities {
                placeholder_style: PlaceholderStyle::DollarNumbered,
                bool_as_integer: false,
                temporal_as_integer: false,
                uuid_as_bytes: false,
                decimal_as_ordered_blob: false,
                vector_as_text: true,
                json_f64_as_i64_bits: false,
                checked_udfs: false,
                pgvector: true,
                fence: " OFFSET 0",
            },
        }
    }

    pub fn placeholder_style(self) -> PlaceholderStyle {
        self.capabilities().placeholder_style
    }

    pub fn bool_as_integer(self) -> bool {
        self.capabilities().bool_as_integer
    }

    fn is_sqlite(self) -> bool {
        matches!(self, Self::SqliteHeadless | Self::SqliteChecked)
    }

    fn is_pg(self) -> bool {
        matches!(self, Self::Postgres | Self::PostgresPgVector)
    }

    /// Closes a subquery to the planner: it is neither merged into the query that reads
    /// it nor handed that query's predicates. The rows it returns are unchanged.
    fn fence(self) -> &'static str {
        self.capabilities().fence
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
    ) -> Result<String, crate::StorageError> {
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
    syn: &'a str,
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
        if fenced { BlockPlacement::FencedInput } else { BlockPlacement::Terminal },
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
            .any(|&filter| expression_is_fallible(&tpl.nodes, filter));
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
                    if dialect.is_pg()
                        && outputs
                            .iter()
                            .any(|vt| matches!(vt.kind, ValueKind::Decimal | ValueKind::Vector(_)))
                    {
                        let cols = current_cols
                            .iter()
                            .zip(&outputs)
                            .map(|(col, vt)| {
                                if matches!(vt.kind, ValueKind::Decimal | ValueKind::Vector(_)) {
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
                        if dialect.is_pg()
                            && matches!(
                                ctx.ty(e).kind,
                                ValueKind::Decimal | ValueKind::U64 | ValueKind::Vector(_)
                            )
                        {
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
                if dialect.is_pg() && matches!(op.output_type_nodes(&tpl.nodes).kind, ValueKind::Decimal | ValueKind::U64) {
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

// Keep a computed child in its own scalar subquery. OFFSET 0 prevents the
// planner from flattening the binding into every use in the check. The
// subquery stays inside any surrounding CASE arm.
fn pg_checked(expr: ChunkList, check: &str) -> ChunkList {
    let mut sql = ChunkList::from_raw(format!("(SELECT {check} FROM (SELECT "));
    sql.append(expr);
    sql.push_raw(" AS v OFFSET 0) AS _checked)");
    sql
}

fn pg_check_decimal(expr: ChunkList) -> ChunkList {
    pg_checked(expr, "CASE WHEN SCALE(TRIM_SCALE(v)) > 28 OR \
        ABS(v * (10::numeric ^ SCALE(TRIM_SCALE(v)))) > 79228162514264337593543950335::numeric \
        THEN (ABS(v) + 100)::numeric(2, 0) ELSE TRIM_SCALE(v) END")
}

fn pg_cast_text(expr: ChunkList) -> ChunkList {
    let mut c = ChunkList::from_raw("(");
    c.append(expr);
    c.push_raw(")::text");
    c
}

fn pg_check_u64(expr: ChunkList) -> ChunkList {
    pg_checked(expr, "CASE WHEN v < 0 OR v > 18446744073709551615::numeric \
        THEN (ABS(v) + 100)::numeric(2, 0) ELSE v END")
}

fn pg_check_f64(expr: ChunkList) -> ChunkList {
    pg_checked(expr, "CASE WHEN v IN ('Infinity'::double precision, '-Infinity'::double precision, \
        'NaN'::double precision) THEN v::bigint::double precision ELSE v END")
}

// Raises PostgreSQL SQLSTATE 2201E (`invalid_argument_for_logarithm`) so adapters map
// non-finite vector distances (such as zero-norm cosine distance) to `EvalError::NonFiniteFloat`.
// Referencing `v` inside `LN(...)` prevents PostgreSQL from constant-folding the error at plan time.
fn pg_check_finite_f64(expr: ChunkList) -> ChunkList {
    pg_checked(expr, "CASE WHEN v IN ('Infinity'::double precision, '-Infinity'::double precision, \
        'NaN'::double precision) THEN LN(CASE WHEN v IS NOT NULL THEN -1.0::double precision ELSE 1.0::double precision END) ELSE v END")
}

/// True when the block reading group `index` filters it with a predicate that can fail.
fn fails_after_group(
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
fn compile_group_segment(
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

    let generation = seg.group.generation;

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

    // Fast path for `.distinct()`: emit `SELECT DISTINCT` across all key expressions.
    if seg.group.distinct && !seg.group.keys.is_empty() {
        let mut select_slots = Vec::with_capacity(seg.group.slots.len());
        let mut out_cols = Vec::with_capacity(seg.group.slots.len());
        for (slot_idx, &slot) in seg.group.slots.iter().enumerate() {
            let GroupSlot::Key(k_idx) = slot else {
                unreachable!("distinct GroupSpec contains only key slots");
            };
            let col_alias = format!("{}g{generation}_{slot_idx}", ctx.syn);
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
        let col_alias = format!("{}g{generation}_{slot_idx}", ctx.syn);
        let mut expr_chunks = match slot {
            GroupSlot::Key(k_idx) => {
                if has_computed_key {
                    ChunkList::from_raw(format!("{current_alias}.{}gk{k_idx}", ctx.syn))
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
            group_keys.push(ChunkList::from_raw(format!("{current_alias}.{}gk{k_idx}", ctx.syn)));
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
    if !dialect.is_pg() || !matches!(ordering, PhysicalOrdering::By(_)) {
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
        Some((keys, true)) => (0..keys.len()).map(|i| format!("{}gk{i}", ctx.syn)).collect(),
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
                    part_parts.push(ChunkList::from_raw(format!("{current_alias}.{}gk{k_idx}", ctx.syn)));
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
        step2_select.push(ChunkList::from_raw(format!("{sval_ref} AS {}sval_{idx}", ctx.syn)));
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
            ValueKind::F64 => ChunkList::from_raw(format!("SUM(CAST({sval_ref} AS DOUBLE PRECISION))")),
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
                        ValueKind::I64 => sqlite_udf::SUM_I64,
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
                        let check = if total == ValueKind::Decimal { pg_check_decimal } else { pg_check_f64 };
                        let prefix = check(ChunkList::from_raw(format!("{alias}.{}rsum_{op_idx}", ctx.syn)));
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
                        ValueKind::I64 => {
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
fn emit_predicate(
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

fn render_predicate(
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
                    return Err(RelationalShapeRefusal::UncheckedDecimalArithmetic);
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

fn render_expr(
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

fn emit_expr(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
    out: &mut ChunkList,
) -> Result<(), RelationalShapeRefusal> {
    let is_pg = dialect.is_pg();
    let bool_int = dialect.bool_as_integer();
    let false_lit = if bool_int { "0" } else { "FALSE" };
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
            emit_expr(ctx, dialect, *x, col_prefix, binds, out)?;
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
                    emit_expr(ctx, dialect, child, col_prefix, binds, out)?;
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
                    emit_predicate(ctx, dialect, child, col_prefix, binds, out)?;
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
            if nullable {
                out.push_raw("COALESCE((");
            } else {
                out.push_raw("(");
            }
            if ordered {
                emit_ranked(ctx, dialect, *l, col_prefix, binds, out)?;
                out.push_raw(sym);
                emit_ranked(ctx, dialect, *r, col_prefix, binds, out)?;
            } else {
                emit_binary(ctx, dialect, *l, col_prefix, binds, out)?;
                out.push_raw(sym);
                emit_expr(ctx, dialect, *r, col_prefix, binds, out)?;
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
            out.push_raw("(");
            emit_binary(ctx, dialect, *l, col_prefix, binds, out)?;
            out.push_raw(op_sql);
            emit_expr(ctx, dialect, *r, col_prefix, binds, out)?;
            out.push_raw(")");
        }
        ExprNode::NeNullable(l, r) => {
            let op_sql = if bool_int {
                " IS NOT "
            } else {
                " IS DISTINCT FROM "
            };
            out.push_raw("(");
            emit_binary(ctx, dialect, *l, col_prefix, binds, out)?;
            out.push_raw(op_sql);
            emit_expr(ctx, dialect, *r, col_prefix, binds, out)?;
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
        _ => {
            return Err(RelationalShapeRefusal::UnsupportedOperator(
                "unhandled expression node",
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_in_set(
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
            ValueKind::Str | ValueKind::Enum(_) => ("(", " COLLATE \"C\")", "_e #>> '{}'", "string"),
            ValueKind::Bool => ("", "", "(_e)::boolean", "boolean"),
            ValueKind::F64 => ("", "", "(_e)::double precision", "number"),
            ValueKind::I64 | ValueKind::U64 => ("", "", "(_e)::bigint", "number"),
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

fn emit_binary(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
    out: &mut ChunkList,
) -> Result<(), RelationalShapeRefusal> {
    if matches!(ctx.ty(id).kind, ValueKind::Str | ValueKind::Enum(_)) {
        match dialect {
            RelationalDialect::Postgres | RelationalDialect::PostgresPgVector => {
                out.push_raw("(");
                emit_expr(ctx, dialect, id, col_prefix, binds, out)?;
                out.push_raw(" COLLATE \"C\")");
            }
            RelationalDialect::SqliteHeadless | RelationalDialect::SqliteChecked => {
                emit_expr(ctx, dialect, id, col_prefix, binds, out)?;
                out.push_raw(" COLLATE BINARY");
            }
        }
        return Ok(());
    }
    emit_expr(ctx, dialect, id, col_prefix, binds, out)
}

fn render_binary(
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

fn emit_ranked(
    ctx: &ExprCtx<'_>,
    dialect: RelationalDialect,
    id: ExprId,
    col_prefix: &str,
    binds: &mut Vec<BindRecipe>,
    out: &mut ChunkList,
) -> Result<(), RelationalShapeRefusal> {
    match ctx.ty(id).enum_meta().map(|m| m.variants) {
        None => emit_binary(ctx, dialect, id, col_prefix, binds, out),
        Some(variants) => {
            out.push_raw("CASE ");
            emit_binary(ctx, dialect, id, col_prefix, binds, out)?;
            for (i, v) in variants.iter().enumerate() {
                let value = v.replace('\'', "''");
                out.push_raw(&format!(" WHEN '{value}' THEN {i}"));
            }
            out.push_raw(" END");
            Ok(())
        }
    }
}

fn render_ranked(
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

fn emit_order(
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
            if dialect.capabilities().pgvector && key.dir == SortDir::Desc {
                if let ExprNode::VectorDistance {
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

fn render_order(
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
enum BlockPlacement {
    Terminal,
    BeforeProjection,
    BeforeStage,
    /// The last block of a join input that a later predicate must not enter.
    FencedInput,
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


mod params;
pub use params::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::lower_to_physical;
    use linqr::prelude::*;
    use linqr::Fetch;

    #[derive(Queryable, Clone, Debug)]
    struct Item {
        id: i64,
        tag: Option<String>,
        alt: Option<String>,
    }

    #[test]
    fn complex_ends_with_and_nullable_in_set_emit_operand_once() {
        let fallback = "fallback".to_string();
        let suffix = "fix".to_string();
        let plan_ew = Plan::<Item>::new()
            .query(|r| r.tag.unwrap_or(fallback.clone()).ends_with(suffix.as_str()));
        let (tpl_ew, _) = lower_to_physical(None, &plan_ew, Fetch::All).unwrap();

        for dialect in [RelationalDialect::SqliteChecked, RelationalDialect::Postgres] {
            let compiled = compile_relational(&tpl_ew, dialect, false).unwrap();
            // Slot 0 is `fallback` inside COALESCE(tag, ?1); it must be emitted once.
            let slot0_count = compiled
                .chunks
                .as_slice()
                .iter()
                .filter(|c| **c == SqlChunk::Bind(0))
                .count();
            assert_eq!(slot0_count, 1, "ends_with duplicated lhs bind in {dialect:?}");
        }

        let targets = [Some("a".to_string()), None];
        let plan_in = Plan::<Item>::new()
            .query(q!(|r| (if r.id > 0 { r.tag } else { r.alt }).is_in(targets.as_slice())));
        let (tpl_in, _) = lower_to_physical(None, &plan_in, Fetch::All).unwrap();

        for dialect in [RelationalDialect::SqliteChecked, RelationalDialect::Postgres] {
            let compiled = compile_relational(&tpl_in, dialect, false).unwrap();
            let sql = compiled.render_sql(dialect.placeholder_style());
            // Slot 0 is `0i64` inside `r.id > ?1`; complex nullable operand is bound once via `_e._v`.
            let slot0_count = compiled
                .chunks
                .as_slice()
                .iter()
                .filter(|c| **c == SqlChunk::Bind(0))
                .count();
            assert_eq!(slot0_count, 1, "nullable is_in duplicated operand bind in {dialect:?}: {sql}");
        }
    }

    #[test]
    fn pgvector_dialect_compiles_distance_operators_and_ip_index_sort() {
        #[derive(Queryable)]
        struct Doc {
            id: u64,
            embedding: linqr::Vector<3>,
        }
        let target = linqr::Vector::new([1.0, 0.0, 0.0]);

        let l2_plan = Doc::plan()
            .order_by(|d| (d.embedding.l2_distance(&target), d.id))
            .take(5)
            .select(|d| (d.id, d.embedding.l2_distance(&target)));
        let (l2_tpl, _) = lower_to_physical(None, &l2_plan, Fetch::All).unwrap();
        assert!(compile_relational(&l2_tpl, RelationalDialect::Postgres, false).is_err());
        let l2_sql = compile_relational(&l2_tpl, RelationalDialect::PostgresPgVector, false)
            .unwrap()
            .render_sql(PlaceholderStyle::DollarNumbered);
        assert!(l2_sql.contains("<->"), "expected <-> in {l2_sql}");
        assert!(l2_sql.contains("::vector"), "expected ::vector cast in {l2_sql}");

        let ip_plan = Doc::plan()
            .order_by(|d| d.embedding.inner_product(&target).desc())
            .take(5)
            .select(|d| (d.id, d.embedding.inner_product(&target)));
        let (ip_tpl, _) = lower_to_physical(None, &ip_plan, Fetch::All).unwrap();
        let ip_sql = compile_relational(&ip_tpl, RelationalDialect::PostgresPgVector, false)
            .unwrap()
            .render_sql(PlaceholderStyle::DollarNumbered);
        assert!(
            ip_sql.contains("<#>") && ip_sql.contains("ASC NULLS LAST"),
            "expected HNSW-friendly `<#> ... ASC NULLS LAST` in {ip_sql}"
        );

        let cos_plan = Doc::plan().select(|d| d.embedding.cosine_distance(&target));
        let (cos_tpl, _) = lower_to_physical(None, &cos_plan, Fetch::All).unwrap();
        let cos_sql = compile_relational(&cos_tpl, RelationalDialect::PostgresPgVector, false)
            .unwrap()
            .render_sql(PlaceholderStyle::DollarNumbered);
        assert!(
            cos_sql.contains("<=>") && cos_sql.contains("LN(CASE WHEN v IS NOT NULL THEN -1.0::double precision"),
            "expected guarded <=> in {cos_sql}"
        );
    }
}
