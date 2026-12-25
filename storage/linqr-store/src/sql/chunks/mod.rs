//! Value-free SQL chunk compilation and parameter binding shared across relational adapters.

use crate::plan::{
    GroupSegment, PhysicalJoinKind, PhysicalJoinSpec, PhysicalOrdering, PhysicalSemiJoin,
    PhysicalSubquery, PhysicalTemplate, PhysicalWindow, ProjectionShape, QueryBlock, RelationSlot,
    TRIM_WHITESPACE, TerminalDemand, ValueType,
};
use crate::sql::{column_name, sqlite_udf, table_name};
use linqr::entity::{ColType, Schema};
use linqr::ir::{
    AggregateOp, ArithOp, CmpOp, ExprId, ExprNode, FieldId, GroupSlot, ParamId, SortDir, TypedNode,
    ValueKind, expression_is_fallible,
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
    /// Binds the parameter slot directly as a single SQL parameter.
    Direct(ParamId),
    /// Encodes a list parameter as an RFC-8259 JSON array text value.
    JsonArray(ParamId),
    /// A native array with a known element type even if every member is null.
    Array(ParamId, ColType),
}

/// One structural segment of a compiled SQL template: literal SQL syntax, a 0-based slot into
/// `binds`, or a relation table placeholder keyed by [`RelationSlot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqlChunk {
    /// Literal SQL text.
    Raw(String),
    /// Zero-based index into the compiled statement's `binds` list.
    Bind(usize),
    /// Quoted table-name placeholder resolved at execution time.
    Table {
        /// Relation slot index for the runtime table binding.
        slot: RelationSlot,
        /// Default table name derived from the entity schema.
        default_name: String,
    },
}

/// Coalesced list of [`SqlChunk`]s.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChunkList(Vec<SqlChunk>);

impl ChunkList {
    /// Creates an empty chunk list.
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// Creates a chunk list containing a single raw SQL fragment, or empty if `s` is empty.
    pub fn from_raw(s: impl Into<String>) -> Self {
        let s = s.into();
        if s.is_empty() {
            Self(Vec::new())
        } else {
            Self(vec![SqlChunk::Raw(s)])
        }
    }

    /// Returns `true` if this list contains no chunks.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the underlying slice of [`SqlChunk`]s.
    pub fn as_slice(&self) -> &[SqlChunk] {
        &self.0
    }

    /// Consumes this list and returns the underlying vector of [`SqlChunk`]s.
    pub fn into_vec(self) -> Vec<SqlChunk> {
        self.0
    }

    /// Appends literal SQL text, coalescing with a trailing [`SqlChunk::Raw`] chunk.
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

    /// Appends a bind placeholder referencing 0-based `slot`.
    pub fn push_bind(&mut self, slot: usize) {
        self.0.push(SqlChunk::Bind(slot));
    }

    /// Appends a table-name placeholder for `slot` with its schema-derived `default_name`.
    pub fn push_table(&mut self, slot: RelationSlot, default_name: impl Into<String>) {
        self.0.push(SqlChunk::Table {
            slot,
            default_name: default_name.into(),
        });
    }

    /// Appends all chunks from `other`, coalescing adjacent raw SQL fragments.
    pub fn append(&mut self, other: ChunkList) {
        for chunk in other.0 {
            match chunk {
                SqlChunk::Raw(s) => self.push_raw(&s),
                SqlChunk::Bind(slot) => self.push_bind(slot),
                SqlChunk::Table { slot, default_name } => self.push_table(slot, default_name),
            }
        }
    }

    /// Concatenates `lists` with `sep` inserted between adjacent items.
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
                if let SqlChunk::Table { slot, .. } = chunk
                    && usize::from(slot.0) >= names.len()
                {
                    return Err(crate::StorageError::value(format!(
                        "missing table for relation {}",
                        slot.0
                    )));
                }
            }
        }
        for chunk in &self.0 {
            match chunk {
                SqlChunk::Raw(raw) => emit(SqlPart::Sql(raw)),
                SqlChunk::Bind(slot) => emit(SqlPart::Bind(*slot)),
                SqlChunk::Table { slot, default_name } => {
                    let name =
                        tables.map_or(default_name.as_str(), |t| t[usize::from(slot.0)].as_ref());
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
        self.render_bound::<String>(style, None)
            .expect("schema names need no slot mapping")
    }

    /// Renders SQL using explicit runtime table names for each relation slot.
    pub fn render_with_tables<S: AsRef<str>>(
        &self,
        style: PlaceholderStyle,
        tables: &[S],
    ) -> Result<String, crate::StorageError> {
        self.render_bound(style, Some(tables))
    }

    fn render_bound<S: AsRef<str>>(
        &self,
        style: PlaceholderStyle,
        tables: Option<&[S]>,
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
    /// Literal SQL fragment (including resolved quoted table identifiers).
    Sql(&'a str),
    /// Zero-based index into the compiled statement's `binds` list.
    Bind(usize),
}

/// Value-free compiled relational template ready for caching and binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledRelational {
    /// Compiled SQL fragments and placeholders.
    pub chunks: ChunkList,
    /// Parameter binding recipes indexed by [`SqlChunk::Bind`].
    pub binds: Vec<BindRecipe>,
    /// Output column value types expected from each result row.
    pub outputs: Vec<ValueType>,
}

impl CompiledRelational {
    /// Renders the SQL statement using schema-default table names.
    pub fn render_sql(&self, style: PlaceholderStyle) -> String {
        self.chunks.render(style)
    }

    /// Renders the SQL statement substituting explicit runtime table names.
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
#[non_exhaustive]
pub enum RelationalShapeRefusal {
    /// Dialect cannot perform checked standalone `SUM` without overflowing silently.
    UncheckedStandaloneSum,
    /// Dialect does not support the requested aggregate summary shape.
    SummaryShape,
    /// Dialect does not translate wildcard text patterns.
    TextPattern,
    /// Dialect cannot guarantee checked integer arithmetic semantics.
    UncheckedIntegerArithmetic,
    /// Dialect cannot guarantee checked `Decimal` arithmetic semantics.
    UncheckedDecimalArithmetic,
    /// Dialect does not support floating-point membership lists.
    FloatMembership,
    /// Dialect does not translate the named operator.
    UnsupportedOperator(&'static str),
}

impl std::fmt::Display for RelationalShapeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UncheckedStandaloneSum => {
                f.write_str("relational dialect does not support checked standalone sum")
            }
            Self::SummaryShape => {
                f.write_str("relational dialect does not support this aggregate summary shape")
            }
            Self::TextPattern => {
                f.write_str("relational dialect does not translate wildcard text patterns")
            }
            Self::UncheckedIntegerArithmetic => {
                f.write_str("relational dialect does not support checked integer arithmetic")
            }
            Self::UncheckedDecimalArithmetic => {
                f.write_str("relational dialect does not support checked decimal arithmetic")
            }
            Self::FloatMembership => {
                f.write_str("relational dialect does not support float membership lists")
            }
            Self::UnsupportedOperator(what) => {
                write!(f, "relational dialect does not translate `{what}`")
            }
        }
    }
}

impl std::error::Error for RelationalShapeRefusal {}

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

mod aggregate;
mod dialect;
mod expr;
mod params;
mod predicate;
mod query;

use aggregate::*;
use expr::*;
use predicate::{emit_in_set, emit_predicate, render_predicate};
use query::{BlockPlacement, render_block_subquery, render_block_where};

pub use dialect::{DialectCapabilities, RelationalDialect};
pub use params::*;
pub use predicate::compile_relational_where;
pub use query::compile_relational;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::lower_to_physical;
    use linqr::Fetch;
    use linqr::prelude::*;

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

        for dialect in [
            RelationalDialect::SqliteChecked,
            RelationalDialect::Postgres,
        ] {
            let compiled = compile_relational(&tpl_ew, dialect, false).unwrap();
            // Slot 0 is `fallback` inside COALESCE(tag, ?1); it must be emitted once.
            let slot0_count = compiled
                .chunks
                .as_slice()
                .iter()
                .filter(|c| **c == SqlChunk::Bind(0))
                .count();
            assert_eq!(
                slot0_count, 1,
                "ends_with duplicated lhs bind in {dialect:?}"
            );
        }

        let targets = [Some("a".to_string()), None];
        let plan_in = Plan::<Item>::new().query(q!(
            |r| (if r.id > 0 { r.tag } else { r.alt }).is_in(targets.as_slice())
        ));
        let (tpl_in, _) = lower_to_physical(None, &plan_in, Fetch::All).unwrap();

        for dialect in [
            RelationalDialect::SqliteChecked,
            RelationalDialect::Postgres,
        ] {
            let compiled = compile_relational(&tpl_in, dialect, false).unwrap();
            let sql = compiled.render_sql(dialect.placeholder_style());
            // Slot 0 is `0i64` inside `r.id > ?1`; complex nullable operand is bound once via `_e._v`.
            let slot0_count = compiled
                .chunks
                .as_slice()
                .iter()
                .filter(|c| **c == SqlChunk::Bind(0))
                .count();
            assert_eq!(
                slot0_count, 1,
                "nullable is_in duplicated operand bind in {dialect:?}: {sql}"
            );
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
        assert!(
            l2_sql.contains("::vector"),
            "expected ::vector cast in {l2_sql}"
        );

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
            cos_sql.contains("<=>")
                && cos_sql.contains("LN(CASE WHEN v IS NOT NULL THEN -1.0::double precision"),
            "expected guarded <=> in {cos_sql}"
        );
    }
}
