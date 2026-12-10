//! Live SQLite Provider (`rusqlite`), Value-Free `SqliteArtifact` Compiler, and Call-Site Artifact Cache.

use crate::ir::*;
use rusqlite::{types::Value as SqlValue, Connection};
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, OnceLock};

/// Declarative parameter binding recipe — stores ZERO runtime `Scalar` values!
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindRecipe {
    Direct(ParamId),
    LikePrefixEscaped(ParamId),
    JsonArray(ParamId), // Single JSON string parameter unpacked via `json_each(?N)`!
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqliteArtifact {
    pub sql: String,
    pub binds: Vec<BindRecipe>,
}

pub trait PlanCompiler {
    type Artifact: Send + Sync + 'static;
    /// Pure structural compilation — receives `&PhysicalTemplate` (ZERO runtime parameter values!).
    fn compile(template: &PhysicalTemplate) -> Result<Self::Artifact, Unsupported>;
}

pub struct SqliteCompiler;

impl SqliteCompiler {
    fn render_expr(
        tpl: &PhysicalTemplate,
        id: ExprId,
        col_prefix: &str,
        binds: &mut Vec<BindRecipe>,
    ) -> Result<String, Unsupported> {

        Ok(match tpl.node(id) {
            ExprNode::ConstBool(true) => "1 = 1".into(),
            ExprNode::ConstBool(false) => "1 = 0".into(),
            ExprNode::Field(fid) => {
                let col = tpl.schema.col_name(*fid);
                if col_prefix.is_empty() { col.to_string() } else { format!("{col_prefix}.{col}") }
            }
            ExprNode::Param(pid) => { binds.push(BindRecipe::Direct(*pid)); format!("?{}", binds.len()) },
            ExprNode::Not(x) => format!("NOT ({})", Self::render_expr(tpl, *x, col_prefix, binds)?),
            ExprNode::And(items) => {
                let mut parts = Vec::with_capacity(items.len());
                for &c in items {
                    parts.push(format!("({})", Self::render_expr(tpl, c, col_prefix, binds)?));
                }
                parts.join(" AND ")
            }
            ExprNode::Or(items) => {
                let mut parts = Vec::with_capacity(items.len());
                for &c in items {
                    parts.push(format!("({})", Self::render_expr(tpl, c, col_prefix, binds)?));
                }
                parts.join(" OR ")
            }
            ExprNode::Cmp(op, l, r) => {
                let sym = match op {
                    CmpOp::Eq => "=", CmpOp::Ne => "!=",
                    CmpOp::Lt => "<", CmpOp::Le => "<=",
                    CmpOp::Gt => ">", CmpOp::Ge => ">=",
                };
                // Enum columns are TEXT; `<` on them must follow declaration order, not the text.
                let ordered = !matches!(op, CmpOp::Eq | CmpOp::Ne);
                let (ls, rs) = if ordered {
                    (Self::render_ranked(tpl, *l, col_prefix, binds)?, Self::render_ranked(tpl, *r, col_prefix, binds)?)
                } else {
                    (Self::render_expr(tpl, *l, col_prefix, binds)?, Self::render_expr(tpl, *r, col_prefix, binds)?)
                };
                format!("({ls} {sym} {rs})")
            }
            ExprNode::Arith(op, l, r) => {
                let sym = match op {
                    ArithOp::Add => "+", ArithOp::Sub => "-",
                    ArithOp::Mul => "*", ArithOp::Div => "/",
                };
                format!(
                    "({} {sym} {})",
                    Self::render_expr(tpl, *l, col_prefix, binds)?,
                    Self::render_expr(tpl, *r, col_prefix, binds)?
                )
            }
            ExprNode::IsNull(x) => format!("({} IS NULL)", Self::render_expr(tpl, *x, col_prefix, binds)?),
            ExprNode::IsNotNull(x) => format!("({} IS NOT NULL)", Self::render_expr(tpl, *x, col_prefix, binds)?),
            // SQLite `IS` and `IS NOT` implement standard SQL `IS NOT DISTINCT FROM` / `IS DISTINCT FROM` (2VL NULLs)!
            ExprNode::EqNullable(l, r) => format!(
                "({} IS {})",
                Self::render_expr(tpl, *l, col_prefix, binds)?,
                Self::render_expr(tpl, *r, col_prefix, binds)?
            ),
            ExprNode::NeNullable(l, r) => format!(
                "({} IS NOT {})",
                Self::render_expr(tpl, *l, col_prefix, binds)?,
                Self::render_expr(tpl, *r, col_prefix, binds)?
            ),
            ExprNode::Coalesce(l, r) => format!(
                "COALESCE({}, {})",
                Self::render_expr(tpl, *l, col_prefix, binds)?,
                Self::render_expr(tpl, *r, col_prefix, binds)?
            ),
            ExprNode::Trim(x) => format!("TRIM({}, ' ')", Self::render_expr(tpl, *x, col_prefix, binds)?),
            // Exact Rust `str::len()` UTF-8 octet count in SQLite (`LENGTH(CAST(x AS BLOB))`)!
            ExprNode::ByteLen(x) => {
                format!("LENGTH(CAST({} AS BLOB))", Self::render_expr(tpl, *x, col_prefix, binds)?)
            }
            // Exact Unicode code-point count in SQLite (`LENGTH(x)` — guarded by NUL domain check!)
            ExprNode::CharCount(x) => format!("LENGTH({})", Self::render_expr(tpl, *x, col_prefix, binds)?),
            // Case-sensitive UTF-8 prefix match: SQLite `LIKE` is ASCII case-insensitive by default unless
            // PRAGMA case_sensitive_like=ON or `GLOB` / `SUBSTR` is used; `LIKE ? ESCAPE '\'` with
            // `PRAGMA case_sensitive_like = ON` gives exact case-sensitive UTF-8 prefix matching!
            ExprNode::StartsWith(t, pid) => {
                let lhs = Self::render_expr(tpl, *t, col_prefix, binds)?;
                let ph = { binds.push(BindRecipe::LikePrefixEscaped(*pid)); format!("?{}", binds.len()) };
                format!(r"({lhs} LIKE {ph} ESCAPE '\')")
            }
            ExprNode::InSet(fid, pid) => {
                let col = tpl.schema.col_name(*fid);
                let qualified = if col_prefix.is_empty() { col.to_string() } else { format!("{col_prefix}.{col}") };
                let ph = { binds.push(BindRecipe::JsonArray(*pid)); format!("?{}", binds.len()) };
                format!("({qualified} IN (SELECT value FROM json_each({ph})))")
            }
            ExprNode::CaseWhen { arms, else_expr } => {
                let mut out = String::from("CASE");
                for &(c, v) in arms {
                    out.push_str(&format!(
                        " WHEN {} THEN {}",
                        Self::render_expr(tpl, c, col_prefix, binds)?,
                        Self::render_expr(tpl, v, col_prefix, binds)?
                    ));
                }
                out.push_str(&format!(" ELSE {} END", Self::render_expr(tpl, *else_expr, col_prefix, binds)?));
                out
            }
        })
    }

    /// SPIKE ADDITION: an enum-typed expression as its declaration-order rank, for positions where
    /// order matters. The column holds the variant NAME, whose text order is unrelated to the Rust
    /// enum's `Ord` (`Low < Medium < High < Critical`, but 'Critical' < 'High' < 'Low' < 'Medium').
    /// The variant table is type information from the template, never a bound value.
    fn render_ranked(
        tpl: &PhysicalTemplate,
        id: ExprId,
        col_prefix: &str,
        binds: &mut Vec<BindRecipe>,
    ) -> Result<String, Unsupported> {
        let sql = Self::render_expr(tpl, id, col_prefix, binds)?;
        Ok(match tpl.sym_variants(id) {
            None => sql,
            Some(variants) => {
                let mut out = format!("CASE {sql}");
                for (i, v) in variants.iter().enumerate() {
                    out.push_str(&format!(" WHEN '{v}' THEN {i}"));
                }
                out.push_str(" END");
                out
            }
        })
    }

    fn render_block_subquery(
        tpl: &PhysicalTemplate,
        block: &QueryBlock,
        from_source: &str,
        alias: &str,
        select_cols: &str,
        binds: &mut Vec<BindRecipe>,
    ) -> Result<String, Unsupported> {
        let mut sql = format!("SELECT {select_cols} FROM {from_source}");
        if let Some(fid) = block.filter {
            sql.push_str(&format!(" WHERE {}", Self::render_expr(tpl, fid, alias, binds)?));
        }
        match &block.ordering {
            PhysicalOrdering::Unordered => {}
            PhysicalOrdering::By(keys) => {
                let mut ord_parts = Vec::with_capacity(keys.len());
                for k in keys {
                    let expr_sql = Self::render_ranked(tpl, k.expr, alias, binds)?;
                    let dir_sql = match k.dir {
                        SortDir::Asc => "ASC NULLS FIRST",
                        SortDir::Desc => "DESC NULLS LAST",
                    };
                    ord_parts.push(format!("{expr_sql} {dir_sql}"));
                }
                sql.push_str(&format!(" ORDER BY {}", ord_parts.join(", ")));
            }
        }
        match block.window {
            PhysicalWindow::Unbounded => {}
            PhysicalWindow::Empty => sql.push_str(" LIMIT 0"),
            PhysicalWindow::Take(n) => sql.push_str(&format!(" LIMIT {}", n.get())),
            PhysicalWindow::Offset { skip, take: None } => {
                sql.push_str(&format!(" LIMIT -1 OFFSET {}", skip.get()));
            }
            PhysicalWindow::Offset { skip, take: Some(t) } => {
                sql.push_str(&format!(" LIMIT {} OFFSET {}", t.get(), skip.get()));
            }
        }
        Ok(sql)
    }
}

impl PlanCompiler for SqliteCompiler {
    type Artifact = SqliteArtifact;

    fn compile(tpl: &PhysicalTemplate) -> Result<Self::Artifact, Unsupported> {
        let mut binds = Vec::new();
        let all_cols = tpl.schema.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(", ");

        // Build nested derived-table chain `_q0`, `_q1`, ... for multi-block pipelines!
        let mut current_from = format!("{} AS _q0", tpl.schema.table);
        let mut current_alias = String::from("_q0");

        let total_blocks = tpl.blocks.len();
        for (i, block) in tpl.blocks[..total_blocks - 1].iter().enumerate() {
            let sub = Self::render_block_subquery(tpl, block, &current_from, &current_alias, &all_cols, &mut binds)?;
            let next_alias = format!("_q{}", i + 1);
            current_from = format!("({sub}) AS {next_alias}");
            current_alias = next_alias;
        }

        let last_block = &tpl.blocks[total_blocks - 1];

        let sql = match &tpl.demand {
            TerminalDemand::Rows(proj) | TerminalDemand::First(proj) => {
                let select_cols = match proj {
                    ProjectionShape::AllEntityColumns => all_cols,
                    ProjectionShape::Exprs(exprs) => {
                        let mut cols = Vec::with_capacity(exprs.len());
                        for &e in exprs {
                            cols.push(Self::render_expr(tpl, e, &current_alias, &mut binds)?);
                        }
                        cols.join(", ")
                    }
                };
                Self::render_block_subquery(tpl, last_block, &current_from, &current_alias, &select_cols, &mut binds)?
            }
            TerminalDemand::Count => {
                // Respects `Skip` / `Take` windows on `Count` by counting the windowed subquery!
                if last_block.window == PhysicalWindow::Unbounded && total_blocks == 1 {
                    let mut s = format!("SELECT COUNT(*) FROM {current_from}");
                    if let Some(fid) = last_block.filter {
                        s.push_str(&format!(" WHERE {}", Self::render_expr(tpl, fid, &current_alias, &mut binds)?));
                    }
                    s
                } else {
                    let sub = Self::render_block_subquery(tpl, last_block, &current_from, &current_alias, "1", &mut binds)?;
                    format!("SELECT COUNT(*) FROM ({sub}) AS _cnt")
                }
            }
            TerminalDemand::Exists => {
                // Respects `Skip` / `Take(0)` windows on `Exists`!
                let sub = Self::render_block_subquery(tpl, last_block, &current_from, &current_alias, "1", &mut binds)?;
                format!("SELECT EXISTS({sub})")
            }
        };

        Ok(SqliteArtifact { sql, binds })
    }
}

// ============================================================================
// ARTIFACT CACHE — KEYED ON THE VALUE-FREE `PhysicalTemplate`
// ============================================================================

// SPIKE PATCH 7: the archive keyed this cache on (file, line, column, demand). That returns the
// wrong SQL whenever one call site produces more than one plan shape: equal captured values dedup
// into one parameter, a captured `bool` or `.when()` changes the tree, and two calls expanded from
// one macro invocation report the same `Location`. The key is the template itself (`Eq + Hash`;
// it holds the schema, expression nodes, parameter KINDS, blocks and demand, and no parameter
// value), so a hit is correct by construction. The call site and the demand tag are gone from the
// signature: `#[track_caller]` is no longer needed anywhere, and the lookup formats no strings.
static ARTIFACT_CACHE: OnceLock<Mutex<HashMap<PhysicalTemplate, Arc<SqliteArtifact>>>> = OnceLock::new();

/// Returns the compiled artifact and whether it was a cache hit.
pub fn compile_cached_sqlite(tpl: &PhysicalTemplate) -> Result<(Arc<SqliteArtifact>, bool), Unsupported> {
    let cache = ARTIFACT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(hit) = cache.lock().unwrap().get(tpl) {
        return Ok((hit.clone(), true));
    }
    let compiled = Arc::new(SqliteCompiler::compile(tpl)?);
    cache.lock().unwrap().insert(tpl.clone(), compiled.clone());
    Ok((compiled, false))
}

// ============================================================================
// LIVE SQLITE DATABASE ENGINE (`rusqlite::Connection`)
// ============================================================================

fn escape_like_prefix(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    for ch in raw.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

fn validate_and_bind_params(
    artifact: &SqliteArtifact,
    params: &[Scalar],
) -> Result<Vec<SqlValue>, DriverError> {
    // Domain validation: SQLite C-string functions (`LENGTH`, `LIKE`) truncate at embedded `\0`!
    // And SQLite `INTEGER` is signed 64-bit (`u64 > i64::MAX` overflows)!
    for (idx, p) in params.iter().enumerate() {
        if p.contains_nul() {
            return Err(DriverError::DataDomain(DataDomainError::EmbeddedNul { param_index: idx }));
        }
        if let Scalar::U64(u) = p {
            if *u > i64::MAX as u64 {
                return Err(DriverError::DataDomain(DataDomainError::UnsignedOverflow { value: *u }));
            }
        }
    }

    let mut out = Vec::with_capacity(artifact.binds.len());
    for recipe in &artifact.binds {
        let val = match recipe {
            BindRecipe::Direct(pid) => match &params[pid.0 as usize] {
                Scalar::Null => SqlValue::Null,
                Scalar::Bool(b) => SqlValue::Integer(if *b { 1 } else { 0 }),
                Scalar::I64(n) => SqlValue::Integer(*n),
                Scalar::U64(u) => SqlValue::Integer(*u as i64),
                Scalar::Str(s) => SqlValue::Text(s.clone()),
                Scalar::Sym(t) => SqlValue::Text(t.name().to_owned()),
                Scalar::List(_) => unreachable!("List must bind via JsonArray"),
            },
            BindRecipe::LikePrefixEscaped(pid) => {
                let Scalar::Str(raw) = &params[pid.0 as usize] else { unreachable!() };
                SqlValue::Text(escape_like_prefix(raw))
            }
            BindRecipe::JsonArray(pid) => {
                let Scalar::List(items) = &params[pid.0 as usize] else { unreachable!() };
                let mut json_elems = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        Scalar::I64(n) => json_elems.push(n.to_string()),
                        Scalar::U64(u) => json_elems.push(u.to_string()),
                        Scalar::Sym(t) => json_elems.push(format!("\"{}\"", t.name())),
                        Scalar::Str(s) => {
                            let esc = s.replace('\\', "\\\\").replace('"', "\\\"");
                            json_elems.push(format!("\"{esc}\""));
                        }
                        _ => unreachable!(),
                    }
                }
                SqlValue::Text(format!("[{}]", json_elems.join(",")))
            }
        };
        out.push(val);
    }
    Ok(out)
}

/// SPIKE CHANGE: one in-memory table for any `Queryable` entity. The archive's `CREATE TABLE`,
/// `INSERT` and row decoding were written out column by column for `Product`; they are driven by
/// `Queryable::schema()` now. A nested `1:1` value struct is stored as flattened columns
/// (`meta_priority`), which is what the schema's column names already are.
pub struct SqliteStore<T: Queryable = crate::fixture::Product> {
    conn: Mutex<Connection>,
    _entity: PhantomData<fn() -> T>,
}

fn engine(e: rusqlite::Error) -> DriverError {
    DriverError::Engine(e.to_string())
}

fn scalar_to_sql(s: Scalar) -> SqlValue {
    match s {
        Scalar::Null => SqlValue::Null,
        Scalar::Bool(b) => SqlValue::Integer(b as i64),
        Scalar::I64(n) => SqlValue::Integer(n),
        Scalar::U64(u) => SqlValue::Integer(u as i64),
        Scalar::Str(t) => SqlValue::Text(t),
        Scalar::Sym(t) => SqlValue::Text(t.name().to_owned()),
        Scalar::List(_) => unreachable!("a column value is never a list"),
    }
}

fn read_scalars(row: &rusqlite::Row<'_>, n: usize) -> rusqlite::Result<Vec<Scalar>> {
    (0..n)
        .map(|i| {
            Ok(match row.get::<_, SqlValue>(i)? {
                SqlValue::Null => Scalar::Null,
                SqlValue::Integer(v) => Scalar::I64(v),
                SqlValue::Text(t) => Scalar::Str(t),
                other => {
                    return Err(rusqlite::Error::InvalidColumnType(i, "unsupported".into(), other.data_type()))
                }
            })
        })
        .collect()
}

impl<T: Queryable> SqliteStore<T> {
    pub fn open_in_memory(seed: &[T]) -> Result<Self, DriverError> {
        let schema = T::schema();
        let n = schema.columns.len();
        // Reject embedded NULs or u64 > i64::MAX at ingest boundary so SQLite never silently truncates C-strings!
        let mut rows: Vec<Vec<SqlValue>> = Vec::with_capacity(seed.len());
        for (idx, r) in seed.iter().enumerate() {
            let mut vals = Vec::with_capacity(n);
            for f in 0..n {
                let v = r.field_scalar(FieldId(f as u16));
                if v.contains_nul() {
                    return Err(DriverError::DataDomain(DataDomainError::EmbeddedNul { param_index: idx }));
                }
                if let Scalar::U64(u) = v {
                    if u > i64::MAX as u64 {
                        return Err(DriverError::DataDomain(DataDomainError::UnsignedOverflow { value: u }));
                    }
                }
                vals.push(scalar_to_sql(v));
            }
            rows.push(vals);
        }

        let cols: Vec<String> = schema
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let ty = match c.ty {
                    ColType::U64 | ColType::I64 | ColType::Bool => "INTEGER",
                    ColType::Text | ColType::Sym => "TEXT",
                };
                let constraint = if Some(FieldId(i as u16)) == schema.key {
                    "PRIMARY KEY"
                } else if c.nullable {
                    "NULL"
                } else {
                    "NOT NULL"
                };
                format!("{} {ty} {constraint}", c.name)
            })
            .collect();

        let conn = Connection::open_in_memory().map_err(engine)?;
        conn.execute_batch(&format!(
            "PRAGMA case_sensitive_like = ON; CREATE TABLE {} ({});",
            schema.table,
            cols.join(", ")
        ))
        .map_err(engine)?;

        {
            let names: Vec<&str> = schema.columns.iter().map(|c| c.name.as_str()).collect();
            let holes: Vec<String> = (1..=n).map(|i| format!("?{i}")).collect();
            let mut stmt = conn
                .prepare(&format!(
                    "INSERT INTO {} ({}) VALUES ({})",
                    schema.table,
                    names.join(", "),
                    holes.join(", ")
                ))
                .map_err(engine)?;
            for vals in rows {
                stmt.execute(rusqlite::params_from_iter(vals)).map_err(engine)?;
            }
        }

        Ok(Self { conn: Mutex::new(conn), _entity: PhantomData })
    }

    fn exec_scalar_rows(
        &self,
        artifact: &SqliteArtifact,
        params: &[Scalar],
        width: usize,
    ) -> Result<Vec<Vec<Scalar>>, DriverError> {
        let sql_params = validate_and_bind_params(artifact, params)?;
        let guard = self.conn.lock().unwrap();
        let mut stmt = guard.prepare(&artifact.sql).map_err(engine)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(sql_params), |row| read_scalars(row, width))
            .map_err(engine)?;
        rows.map(|r| r.map_err(engine)).collect()
    }

    /// Runs an all-columns artifact and decodes entity rows.
    pub fn exec_artifact_rows(&self, artifact: &SqliteArtifact, params: &[Scalar]) -> Result<Vec<T>, DriverError> {
        self.exec_artifact_out(artifact, params)
    }

    /// Runs an artifact whose SELECT list is `Out::WIDTH` values wide: the entity, one projected
    /// value, a tuple, or a `#[derive(Projection)]` struct.
    pub fn exec_artifact_out<Out: FromRow>(
        &self,
        artifact: &SqliteArtifact,
        params: &[Scalar],
    ) -> Result<Vec<Out>, DriverError> {
        let rows = self.exec_scalar_rows(artifact, params, Out::WIDTH)?;
        Ok(rows.into_iter().map(|r| Out::from_row(&mut r.into_iter())).collect())
    }

    pub fn exec_artifact_scalar_u64(&self, artifact: &SqliteArtifact, params: &[Scalar]) -> Result<u64, DriverError> {
        let sql_params = validate_and_bind_params(artifact, params)?;
        let guard = self.conn.lock().unwrap();
        let mut stmt = guard.prepare(&artifact.sql).map_err(engine)?;
        let count: i64 = stmt
            .query_row(rusqlite::params_from_iter(sql_params), |row| row.get(0))
            .map_err(engine)?;
        Ok(count as u64)
    }
}
