//! SQLite provider for `linqr`, built on `rusqlite`.
//!
//! `SqliteCompiler` lowers a value-free `PhysicalTemplate` into a `SqliteArtifact`: SQL text plus
//! a parameter binding recipe. Artifacts are cached keyed on the template. `SqliteStore` is an
//! in-memory table for one `Queryable` entity, created and decoded from the entity's schema.
//! `AsyncSqliteDb` is the queryable handle (`db.query(|p| ..).await?`) and `ScopedSqliteDb` the
//! same handle sealed behind a mandatory row scope.

use linqr_storage::*;
use linqr::query::IntoFilter;
use linqr::{LinqSource, Plan, Queryable};
mod watch;

/// Why this adapter declines a query or a value. These are facts about this engine. One travels
/// inside a `StorageError` as its source: `error.reason::<SqliteRefusal>()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqliteRefusal {
    CheckedSum,
    /// SQLite's text functions stop at a NUL character.
    EmbeddedNul { param_index: usize },
    /// SQLite stores NaN as NULL.
    NonFiniteFloat,
    /// SQLite integers are signed 64-bit.
    UnsignedOverflow { value: u64 },
}

impl std::fmt::Display for SqliteRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CheckedSum => f.write_str("checked sum is not supported by this adapter"),
            SqliteRefusal::EmbeddedNul { param_index } => write!(f, "value {param_index} is text with a NUL character, which SQLite's text functions stop at"),
            SqliteRefusal::NonFiniteFloat => f.write_str("SQLite stores NaN as NULL, and LinqR has no infinite floats"),
            SqliteRefusal::UnsignedOverflow { value } => write!(f, "{value} does not fit SQLite's signed 64-bit integer"),
        }
    }
}
impl std::error::Error for SqliteRefusal {}

// Table and column names, and the attribute that overrides them, are relational concerns shared
// by every relational adapter.
pub use linqr_relational::{column_name, relational, table_name};
use std::future::{ready, Ready};
use rusqlite::{types::Value as SqlValue, Connection};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

/// Declarative parameter binding recipe. It stores no runtime `Scalar` values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindRecipe {
    Direct(ParamId),
    LikePrefixEscaped(ParamId),
    JsonArray(ParamId), // one JSON string parameter, unpacked via `json_each(?N)`
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqliteArtifact {
    pub sql: String,
    pub binds: Vec<BindRecipe>,
    /// The type of each selected value, to decode what SQLite returns.
    pub outputs: Vec<ValueType>,
}

pub struct SqliteCompiler;

impl SqliteCompiler {
    fn render_expr(
        tpl: &PhysicalTemplate,
        id: ExprId,
        col_prefix: &str,
        binds: &mut Vec<BindRecipe>,
    ) -> Result<String, SqliteRefusal> {

        Ok(match tpl.node(id) {
            ExprNode::ConstBool(true) => "1 = 1".into(),
            ExprNode::ConstBool(false) => "1 = 0".into(),
            ExprNode::Field(fid) => {
                let col = column_name(tpl.schema.col(*fid));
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
            // SQLite `IS` and `IS NOT` implement standard SQL `IS NOT DISTINCT FROM` / `IS DISTINCT FROM` (two-valued nulls).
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
            // Rust `str::len()` UTF-8 octet count in SQLite: `LENGTH(CAST(x AS BLOB))`.
            ExprNode::ByteLen(x) => {
                format!("LENGTH(CAST({} AS BLOB))", Self::render_expr(tpl, *x, col_prefix, binds)?)
            }
            // Unicode code-point count in SQLite: `LENGTH(x)`, guarded by the NUL domain check.
            ExprNode::CharCount(x) => format!("LENGTH({})", Self::render_expr(tpl, *x, col_prefix, binds)?),
            // Case-sensitive UTF-8 prefix match: SQLite `LIKE` is ASCII case-insensitive by default unless
            // PRAGMA case_sensitive_like=ON or `GLOB` / `SUBSTR` is used; `LIKE ? ESCAPE '\'` with
            // `PRAGMA case_sensitive_like = ON` gives exact case-sensitive UTF-8 prefix matching.
            ExprNode::StartsWith(t, pid) => {
                let lhs = Self::render_expr(tpl, *t, col_prefix, binds)?;
                let ph = { binds.push(BindRecipe::LikePrefixEscaped(*pid)); format!("?{}", binds.len()) };
                format!(r"({lhs} LIKE {ph} ESCAPE '\')")
            }
            ExprNode::InSet(fid, pid) => {
                let col = column_name(tpl.schema.col(*fid));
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

    /// An enum-typed expression as its declaration-order rank, for positions where
    /// order matters. The column holds the variant name, whose text order is unrelated to the Rust
    /// enum's `Ord` (`Low < Medium < High < Critical`, but 'Critical' < 'High' < 'Low' < 'Medium').
    /// The variant table is type information from the template, never a bound value.
    fn render_ranked(
        tpl: &PhysicalTemplate,
        id: ExprId,
        col_prefix: &str,
        binds: &mut Vec<BindRecipe>,
    ) -> Result<String, SqliteRefusal> {
        let sql = Self::render_expr(tpl, id, col_prefix, binds)?;
        Ok(match tpl.ty(id).enum_meta().map(|m| m.variants) {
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
    ) -> Result<String, SqliteRefusal> {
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
    type Refusal = SqliteRefusal;

    fn compile(tpl: &PhysicalTemplate) -> Result<Self::Artifact, SqliteRefusal> {
        Self::compile_with_output_total(tpl, false)
    }
}

impl SqliteCompiler {
    fn compile_with_output_total(tpl: &PhysicalTemplate, count_output: bool) -> Result<SqliteArtifact, SqliteRefusal> {
        let mut binds = Vec::new();
        let all_cols = tpl.schema.columns.iter().map(column_name).collect::<Vec<_>>().join(", ");

        // Multi-block pipelines become a nested derived-table chain `_q0`, `_q1`, ...
        let mut current_from = format!("{} AS _q0", table_name(tpl.schema));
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
                let mut select_cols = match proj {
                    ProjectionShape::AllEntityColumns => all_cols,
                    ProjectionShape::Exprs(exprs) => {
                        let mut cols = Vec::with_capacity(exprs.len());
                        for &e in exprs {
                            cols.push(Self::render_expr(tpl, e, &current_alias, &mut binds)?);
                        }
                        cols.join(", ")
                    }
                };
                if count_output {
                    select_cols.push_str(", COUNT(*) OVER ()");
                }
                Self::render_block_subquery(tpl, last_block, &current_from, &current_alias, &select_cols, &mut binds)?
            }
            TerminalDemand::Sum { .. } | TerminalDemand::Summary { .. } => return Err(SqliteRefusal::CheckedSum),
            TerminalDemand::Count => {
                // `Count` respects `Skip` / `Take` windows by counting the windowed subquery.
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
                // `Exists` respects `Skip` / `Take(0)` windows.
                let sub = Self::render_block_subquery(tpl, last_block, &current_from, &current_alias, "1", &mut binds)?;
                format!("SELECT EXISTS({sub})")
            }
        };

        Ok(SqliteArtifact { sql, binds, outputs: tpl.output_types() })
    }
}

// ============================================================================
// Artifact cache, keyed on the value-free `PhysicalTemplate`
// ============================================================================

static ARTIFACT_CACHE: ArtifactCache<SqliteArtifact> = ArtifactCache::new();

/// Returns the compiled artifact and whether it was a cache hit.
pub fn compile_cached_sqlite(tpl: &PhysicalTemplate) -> Result<(Arc<SqliteArtifact>, bool), SqliteRefusal> {
    ARTIFACT_CACHE.get_or_compile::<SqliteCompiler>(tpl)
}

// ============================================================================
// SQLite database engine (`rusqlite::Connection`)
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
) -> Result<Vec<SqlValue>, StorageError> {
    // Domain validation: SQLite C-string functions (`LENGTH`, `LIKE`) truncate at an embedded `\0`,
    // and SQLite `INTEGER` is signed 64-bit (`u64 > i64::MAX` overflows).
    for (idx, p) in params.iter().enumerate() {
        if contains_nul(&p) {
            return Err(StorageError::value(SqliteRefusal::EmbeddedNul { param_index: idx }));
        }
        if p.non_finite() {
            return Err(StorageError::value(SqliteRefusal::NonFiniteFloat));
        }
        if let Scalar::U64(u) = p {
            if *u > i64::MAX as u64 {
                return Err(StorageError::value(SqliteRefusal::UnsignedOverflow { value: *u }));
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
                Scalar::Bytes(b) => SqlValue::Blob(b.clone()),
                Scalar::F64(v) => SqlValue::Real(v.0),
                Scalar::Timestamp(_) | Scalar::Date(_) | Scalar::Uuid(_) => scalar_to_sql(params[pid.0 as usize].clone()),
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

/// One in-memory table for any `Queryable` entity. `CREATE TABLE`,
/// `INSERT` and row decoding are driven by
/// `Queryable::schema()`. A nested `1:1` value struct is stored as flattened columns
/// (`meta_priority`), named by [`column_name`].
pub struct SqliteStore<T: Queryable> {
    conn: Mutex<Connection>,
    uri: String,
    _entity: PhantomData<fn() -> T>,
}

fn open_connection(uri: &str) -> Result<Connection, StorageError> {
    let conn = Connection::open(uri).map_err(engine)?;
    conn.execute_batch("PRAGMA case_sensitive_like = ON;").map_err(engine)?;
    Ok(conn)
}

fn engine(e: rusqlite::Error) -> StorageError {
    StorageError::engine(e.to_string())
}

fn scalar_to_sql(s: Scalar) -> SqlValue {
    match s {
        Scalar::Null => SqlValue::Null,
        Scalar::Bool(b) => SqlValue::Integer(b as i64),
        Scalar::I64(n) => SqlValue::Integer(n),
        Scalar::U64(u) => SqlValue::Integer(u as i64),
        Scalar::Str(t) => SqlValue::Text(t),
        Scalar::Sym(t) => SqlValue::Text(t.name().to_owned()),
        Scalar::Bytes(b) => SqlValue::Blob(b),
        Scalar::F64(v) => SqlValue::Real(v.0),
        // Microseconds and days as integers; a UUID as its 16 bytes, which `memcmp` orders as
        // the query does.
        Scalar::Timestamp(micros) => SqlValue::Integer(micros),
        Scalar::Date(days) => SqlValue::Integer(i64::from(days)),
        Scalar::Uuid(v) => SqlValue::Blob(v.to_be_bytes().to_vec()),
        Scalar::List(_) => unreachable!("a column value is never a list"),
    }
}

/// What SQLite returned, as the value the query asked for. SQLite has four storage classes, so
/// this is where an integer becomes a `bool`, a timestamp or a date again, text an enum variant
/// and a blob a UUID. The stored forms are the ones `scalar_to_sql` writes.
fn decode(ty: ValueType, raw: Scalar) -> Result<Scalar, StorageError> {
    Ok(match (ty.kind, raw) {
        (_, Scalar::Null) => Scalar::Null,
        (ValueKind::Bool, Scalar::I64(v)) => Scalar::Bool(v != 0),
        (ValueKind::I64, Scalar::I64(v)) => Scalar::I64(v),
        (ValueKind::U64, Scalar::I64(v)) if v >= 0 => Scalar::U64(v as u64),
        (ValueKind::Str, Scalar::Str(v)) => Scalar::Str(v),
        (ValueKind::Bytes, Scalar::Bytes(v)) => Scalar::Bytes(v),
        (ValueKind::F64, Scalar::F64(v)) => Scalar::F64(v),
        (ValueKind::Timestamp, Scalar::I64(v)) => Scalar::Timestamp(v),
        (ValueKind::Date, Scalar::I64(v)) if i32::try_from(v).is_ok() => Scalar::Date(v as i32),
        (ValueKind::Uuid, Scalar::Bytes(v)) if v.len() == 16 => Scalar::Uuid(u128::from_be_bytes(v.try_into().expect("16 bytes"))),
        (ValueKind::Enum(meta), Scalar::Str(name)) => match enum_value(meta, &name) {
            Some(value) => value,
            None => return Err(StorageError::engine(format!("`{name}` is not a variant of the stored enum"))),
        },
        (kind, raw) => return Err(StorageError::engine(format!("a stored {:?} is not a value of type {kind:?}", raw.kind()))),
    })
}

fn read_scalars(row: &rusqlite::Row<'_>, n: usize) -> rusqlite::Result<Vec<Scalar>> {
    (0..n)
        .map(|i| {
            Ok(match row.get::<_, SqlValue>(i)? {
                SqlValue::Null => Scalar::Null,
                SqlValue::Integer(v) => Scalar::I64(v),
                SqlValue::Text(t) => Scalar::Str(t),
                SqlValue::Blob(b) => Scalar::Bytes(b),
                SqlValue::Real(v) => Scalar::F64(Real(v)),
            })
        })
        .collect()
}

fn decode_row(raw: Vec<Scalar>, outputs: &[ValueType]) -> Result<Vec<Scalar>, StorageError> {
    raw.into_iter().zip(outputs).map(|(raw, ty)| decode(*ty, raw)).collect()
}

impl<T: Queryable> SqliteStore<T> {
    pub fn open_in_memory(seed: &[T]) -> Result<Self, StorageError> {
        let schema = T::schema();
        let n = schema.columns.len();
        // Embedded NULs and u64 > i64::MAX are rejected at the ingest boundary, so SQLite never silently truncates a C-string.
        let mut rows: Vec<Vec<SqlValue>> = Vec::with_capacity(seed.len());
        for (idx, r) in seed.iter().enumerate() {
            let mut vals = Vec::with_capacity(n);
            for f in 0..n {
                let v = r.field_scalar(FieldId(f as u16));
                if contains_nul(&v) {
                    return Err(StorageError::value(SqliteRefusal::EmbeddedNul { param_index: idx }));
                }
                // SQLite stores NaN as NULL.
                if v.non_finite() {
                    return Err(StorageError::value(SqliteRefusal::NonFiniteFloat));
                }
                if let Scalar::U64(u) = v {
                    if u > i64::MAX as u64 {
                        return Err(StorageError::value(SqliteRefusal::UnsignedOverflow { value: u }));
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
                    ColType::Bytes => "BLOB",
                    ColType::F64 => "REAL",
                    ColType::Timestamp | ColType::Date => "INTEGER",
                    ColType::Uuid => "BLOB",
                };
                let constraint = if Some(FieldId(i as u16)) == schema.key {
                    "PRIMARY KEY"
                } else if c.nullable {
                    "NULL"
                } else {
                    "NOT NULL"
                };
                format!("{} {ty} {constraint}", column_name(c))
            })
            .collect();

        // The anchor keeps this database alive. A watch opens its own reader, so delivering a
        // row under backpressure never holds the ordinary query connection.
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_STORE: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_STORE.fetch_add(1, Ordering::Relaxed);
        let uri = format!("file:linqr_sqlite_{id}?mode=memory&cache=shared");
        let conn = open_connection(&uri)?;
        conn.execute_batch(&format!(
            "CREATE TABLE {} ({});",
            table_name(schema),
            cols.join(", ")
        ))
        .map_err(engine)?;

        {
            let names: Vec<String> = schema.columns.iter().map(column_name).collect();
            let holes: Vec<String> = (1..=n).map(|i| format!("?{i}")).collect();
            let mut stmt = conn
                .prepare(&format!(
                    "INSERT INTO {} ({}) VALUES ({})",
                    table_name(schema),
                    names.join(", "),
                    holes.join(", ")
                ))
                .map_err(engine)?;
            for vals in rows {
                stmt.execute(rusqlite::params_from_iter(vals)).map_err(engine)?;
            }
        }

        Ok(Self { conn: Mutex::new(conn), uri, _entity: PhantomData })
    }

    fn exec_scalar_rows(
        &self,
        artifact: &SqliteArtifact,
        params: &[Scalar],
        width: usize,
    ) -> Result<Vec<Vec<Scalar>>, StorageError> {
        let sql_params = validate_and_bind_params(artifact, params)?;
        let guard = self.conn.lock().unwrap();
        let mut stmt = guard.prepare(&artifact.sql).map_err(engine)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(sql_params), |row| read_scalars(row, width))
            .map_err(engine)?;
        rows.map(|r| decode_row(r.map_err(engine)?, &artifact.outputs)).collect()
    }

    /// Runs an all-columns artifact and decodes entity rows.
    pub fn exec_artifact_rows(&self, artifact: &SqliteArtifact, params: &[Scalar]) -> Result<Vec<T>, StorageError> {
        self.exec_artifact_out(artifact, params)
    }

    /// Runs an artifact whose SELECT list is `Out::WIDTH` values wide: the entity, one projected
    /// value, a tuple, or a `#[derive(Projection)]` struct.
    pub fn exec_artifact_out<Out: FromRow>(
        &self,
        artifact: &SqliteArtifact,
        params: &[Scalar],
    ) -> Result<Vec<Out>, StorageError> {
        let rows = self.exec_scalar_rows(artifact, params, Out::WIDTH)?;
        Ok(rows.into_iter().map(|r| Out::from_row(&mut r.into_iter())).collect())
    }

    pub fn exec_artifact_scalar_u64(&self, artifact: &SqliteArtifact, params: &[Scalar]) -> Result<u64, StorageError> {
        let sql_params = validate_and_bind_params(artifact, params)?;
        let guard = self.conn.lock().unwrap();
        let mut stmt = guard.prepare(&artifact.sql).map_err(engine)?;
        let count: i64 = stmt
            .query_row(rusqlite::params_from_iter(sql_params), |row| row.get(0))
            .map_err(engine)?;
        Ok(count as u64)
    }
}

// ============================================================================
// Query sources: `AsyncSqliteDb` and the sealed `ScopedSqliteDb`
// ============================================================================

/// A queryable handle to one entity's table: `db.query(|p| ..).await?`.
pub struct AsyncSqliteDb<T: Queryable> {
    store: Arc<SqliteStore<T>>,
    exact_output_total: bool,
}
impl<T: Queryable> Clone for AsyncSqliteDb<T> {
    fn clone(&self) -> Self {
        Self { store: self.store.clone(), exact_output_total: self.exact_output_total }
    }
}

impl<T: Queryable> AsyncSqliteDb<T> {
    pub fn new(store: Arc<SqliteStore<T>>) -> Self {
        Self { store, exact_output_total: false }
    }

    /// A handle that can only see the rows matching `f`. The scope is held privately, kept apart
    /// from the caller's stages, and applied ahead of stage 0 when the plan is lowered.
    pub fn scoped<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(&self, f: F) -> ScopedSqliteDb<T> {
        ScopedSqliteDb {
            store: self.store.clone(),
            mandatory_scope: Plan::new().query(f),
            exact_output_total: self.exact_output_total,
        }
    }
}

/// Row-scoped capability handle. `mandatory_scope` is private: a query built on this handle
/// cannot read, replace or widen it.
pub struct ScopedSqliteDb<T: Queryable> {
    store: Arc<SqliteStore<T>>,
    mandatory_scope: Plan<T>,
    exact_output_total: bool,
}
impl<T: Queryable> Clone for ScopedSqliteDb<T> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            mandatory_scope: self.mandatory_scope.clone(),
            exact_output_total: self.exact_output_total,
        }
    }
}

fn run_rows<T: Queryable, Out: FromRow>(
    store: &SqliteStore<T>,
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    demand: TerminalDemand,
) -> Result<Vec<Out>, StorageError> {
    let (tpl, params) = lower_to_physical(scope, plan, demand);
    let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
    store.exec_artifact_out(&art, &params)
}

fn run_scalar<T: Queryable>(
    store: &SqliteStore<T>,
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    demand: TerminalDemand,
) -> Result<u64, StorageError> {
    let (tpl, params) = lower_to_physical(scope, plan, demand);
    let (art, _) = compile_cached_sqlite(&tpl).map_err(StorageError::unsupported)?;
    store.exec_artifact_scalar_u64(&art, &params)
}

fn run_cardinality<T: Queryable>(
    store: &SqliteStore<T>,
    scope: Option<&Plan<T>>,
    plan: &LogicalPlan<T>,
    question: linqr::cardinality::Cardinality,
) -> Result<bool, StorageError> {
    let bound = question.bound();
    if let Some(answer) = question.decisive(0) {
        return Ok(answer);
    }
    // SQLite's LIMIT takes a signed 64-bit integer.
    let (template, params) = if i64::try_from(bound).is_ok() {
        lower_bounded_count(scope, plan, bound)
    } else {
        lower_to_physical(scope, plan, TerminalDemand::Count)
    };
    let (artifact, _) = compile_cached_sqlite(&template).map_err(StorageError::unsupported)?;
    let selected = store.exec_artifact_scalar_u64(&artifact, &params)?;
    Ok(question.finish(usize::try_from(selected).unwrap_or(usize::MAX)))
}

macro_rules! sqlite_source {
    ($handle:ident, |$this:ident| $scope:expr) => {
        // Implemented for `&handle`, so `db.query(..)` borrows the handle instead of consuming it.
        impl<T: Queryable> LinqSource for &$handle<T> {
            type Entity = T;
        }
        impl<T: Queryable> Executor for &$handle<T> {
            type Error = StorageError;
            fn fetch<Out: FromRow>(&self, plan: &LogicalPlan<T>, fetch: Fetch) -> Result<Vec<Out>, StorageError> {
                let $this = *self;
                run_rows(&$this.store, $scope, plan, fetch.into())
            }
            fn count(&self, plan: &LogicalPlan<T>) -> Result<usize, StorageError> {
                let $this = *self;
                run_scalar(&$this.store, $scope, plan, TerminalDemand::Count).map(|n| n as usize)
            }
            fn exists(&self, plan: &LogicalPlan<T>) -> Result<bool, StorageError> {
                let $this = *self;
                run_scalar(&$this.store, $scope, plan, TerminalDemand::Exists).map(|n| n != 0)
            }
        }
        impl<T: Queryable> linqr::cardinality::CardinalitySource for &$handle<T> {
            type Decision = Ready<Result<bool, StorageError>>;

            fn run_cardinality(
                self,
                plan: LogicalPlan<T>,
                question: linqr::cardinality::Cardinality,
            ) -> Self::Decision {
                let $this = self;
                ready(run_cardinality(&$this.store, $scope, &plan, question))
            }
        }
        impl<T: Queryable> Terminals for &$handle<T> {
            type Count = Ready<Result<usize, StorageError>>;
            type Exists = Ready<Result<bool, StorageError>>;
            fn run_count(self, plan: LogicalPlan<T>) -> Self::Count {
                ready(Executor::count(&self, &plan))
            }
            fn run_exists(self, plan: LogicalPlan<T>) -> Self::Exists {
                ready(Executor::exists(&self, &plan))
            }
        }
    };
}
sqlite_source!(AsyncSqliteDb, |db| None);
sqlite_source!(ScopedSqliteDb, |db| Some(&db.mandatory_scope));
