//! Live SQLite Provider (`rusqlite`), Value-Free `SqliteArtifact` Compiler, and Call-Site Artifact Cache.

use crate::ir::*;
use rusqlite::{types::Value as SqlValue, Connection};
use std::collections::HashMap;
use std::panic::Location;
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
                let col = Product::col_name(*fid);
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
                format!(
                    "({} {sym} {})",
                    Self::render_expr(tpl, *l, col_prefix, binds)?,
                    Self::render_expr(tpl, *r, col_prefix, binds)?
                )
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
                let col = Product::col_name(*fid);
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
                    let expr_sql = Self::render_expr(tpl, k.expr, alias, binds)?;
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
        let all_cols = Product::ALL_COLS.join(", ");

        // Build nested derived-table chain `_q0`, `_q1`, ... for multi-block pipelines!
        let mut current_from = String::from("products AS _q0");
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
// CALL-SITE ARTIFACT CACHE (`#[track_caller]`) — VALUE-INDEPENDENT BY CONSTRUCTION
// ============================================================================

// SPIKE PATCH 7: the archive keyed this cache on (file, line, column, demand) alone. That returns the
// wrong SQL whenever one call site produces more than one plan shape: equal captured values dedup
// into one parameter, a captured `bool` or `.when()` changes the tree, and two calls expanded from
// one macro invocation report the same `Location`. The key is now the value-free template itself
// (hashed, then compared for equality), so a hit is correct by construction. `loc` is kept in the
// signature for the callers but no longer decides anything.
type ArtifactBucket = Vec<(PhysicalTemplate, Arc<SqliteArtifact>)>;
static ARTIFACT_CACHE: OnceLock<Mutex<HashMap<u64, ArtifactBucket>>> = OnceLock::new();

pub fn compile_cached_sqlite(
    _loc: &'static Location<'static>,
    demand_tag: usize,
    tpl: &PhysicalTemplate,
) -> Result<(Arc<SqliteArtifact>, bool), Unsupported> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (demand_tag, tpl).hash(&mut h);
    let key = h.finish();
    let cache = ARTIFACT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(bucket) = cache.lock().unwrap().get(&key) {
        if let Some((_, hit)) = bucket.iter().find(|(t, _)| t == tpl) {
            return Ok((hit.clone(), true));
        }
    }
    let compiled = Arc::new(SqliteCompiler::compile(tpl)?);
    cache.lock().unwrap().entry(key).or_default().push((tpl.clone(), compiled.clone()));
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
                Scalar::Tier(t) => SqlValue::Text(t.as_str().to_owned()),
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
                        Scalar::Tier(t) => json_elems.push(format!("\"{}\"", t.as_str())),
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

pub struct SqliteStore {
    conn: Mutex<Connection>,
}

impl SqliteStore {
    pub fn open_in_memory(seed: &[Product]) -> Result<Self, DriverError> {
        // Reject embedded NULs or u64 > i64::MAX at ingest boundary so SQLite never silently truncates C-strings!
        for (idx, p) in seed.iter().enumerate() {
            if p.name.contains('\0')
                || p.category.contains('\0')
                || p.tag.as_ref().is_some_and(|t| t.contains('\0'))
            {
                return Err(DriverError::DataDomain(DataDomainError::EmbeddedNul { param_index: idx }));
            }
            if p.id > i64::MAX as u64 || p.tenant_id > i64::MAX as u64 {
                return Err(DriverError::DataDomain(DataDomainError::UnsignedOverflow {
                    value: p.id.max(p.tenant_id),
                }));
            }
        }

        let conn = Connection::open_in_memory().map_err(|e| DriverError::Engine(e.to_string()))?;
        conn.execute_batch(
            "PRAGMA case_sensitive_like = ON;
             CREATE TABLE products (
                 id INTEGER PRIMARY KEY,
                 tenant_id INTEGER NOT NULL,
                 name TEXT NOT NULL,
                 category TEXT NOT NULL,
                 available INTEGER NOT NULL,
                 featured INTEGER NOT NULL,
                 adult_only INTEGER NOT NULL,
                 tier TEXT NOT NULL,
                 price INTEGER NOT NULL,
                 discount INTEGER NULL,
                 tag TEXT NULL
             );",
        )
        .map_err(|e| DriverError::Engine(e.to_string()))?;

        {
            let mut stmt = conn
                .prepare(
                    "INSERT INTO products (
                        id, tenant_id, name, category, available, featured,
                        adult_only, tier, price, discount, tag
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                )
                .map_err(|e| DriverError::Engine(e.to_string()))?;

            for p in seed {
                stmt.execute(rusqlite::params![
                    p.id as i64,
                    p.tenant_id as i64,
                    p.name,
                    p.category,
                    if p.available { 1i64 } else { 0i64 },
                    if p.featured { 1i64 } else { 0i64 },
                    if p.adult_only { 1i64 } else { 0i64 },
                    p.tier.as_str(),
                    p.price,
                    p.discount,
                    p.tag,
                ])
                .map_err(|e| DriverError::Engine(e.to_string()))?;
            }
        }

        Ok(Self { conn: Mutex::new(conn) })
    }

    pub fn exec_artifact_products(
        &self,
        artifact: &SqliteArtifact,
        params: &[Scalar],
    ) -> Result<Vec<Product>, DriverError> {
        let sql_params = validate_and_bind_params(artifact, params)?;
        let guard = self.conn.lock().unwrap();
        let mut stmt = guard.prepare(&artifact.sql).map_err(|e| DriverError::Engine(e.to_string()))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(sql_params), |row| {
                Ok(Product {
                    id: row.get::<_, i64>(0)? as u64,
                    tenant_id: row.get::<_, i64>(1)? as u64,
                    name: row.get(2)?,
                    category: row.get(3)?,
                    available: row.get::<_, i64>(4)? != 0,
                    featured: row.get::<_, i64>(5)? != 0,
                    adult_only: row.get::<_, i64>(6)? != 0,
                    tier: Tier::from_str(&row.get::<_, String>(7)?),
                    price: row.get(8)?,
                    discount: row.get(9)?,
                    tag: row.get(10)?,
                })
            })
            .map_err(|e| DriverError::Engine(e.to_string()))?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| DriverError::Engine(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn exec_artifact_pairs<A, B>(
        &self,
        artifact: &SqliteArtifact,
        params: &[Scalar],
    ) -> Result<Vec<(A, B)>, DriverError>
    where
        A: rusqlite::types::FromSql,
        B: rusqlite::types::FromSql,
    {
        let sql_params = validate_and_bind_params(artifact, params)?;
        let guard = self.conn.lock().unwrap();
        let mut stmt = guard.prepare(&artifact.sql).map_err(|e| DriverError::Engine(e.to_string()))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(sql_params), |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|e| DriverError::Engine(e.to_string()))?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| DriverError::Engine(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn exec_artifact_scalar_u64(
        &self,
        artifact: &SqliteArtifact,
        params: &[Scalar],
    ) -> Result<u64, DriverError> {
        let sql_params = validate_and_bind_params(artifact, params)?;
        let guard = self.conn.lock().unwrap();
        let count: i64 = guard
            .query_row(&artifact.sql, rusqlite::params_from_iter(sql_params), |row| row.get(0))
            .map_err(|e| DriverError::Engine(e.to_string()))?;
        Ok(count as u64)
    }
}
