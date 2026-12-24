//! SQL compilation, table mapping, static index advising, and parameter binding for LinqR
//! relational database adapters.
//!
//! [`compile_relational`] produces SQL chunks and a binding recipe for a dialect.
//! Use [`compile_relational_where`] for a predicate inside a caller-owned query.
//! [`IndexAdvisor`] and [`IndexDialect::advise_indexes`] synthesize DDL index recommendations from LinqR plans.
//!
//! [`table_name`] and [`column_name`] supply default names. Place `#[relational(..)]` or
//! `#[sql(..)]` above `#[derive(Queryable)]` to override them.

use crate::{PlanStep, StepKind};
use linqr::entity::{ColumnDef, Schema};

pub mod advisor;
pub use advisor::*;

pub mod chunks;
pub use chunks::*;

pub mod sqlite_udf;

pub use linqr_store_macros::{relational, sql};

/// The owner of the notes this module reads from a schema.
pub const OWNER: &str = "relational";

/// The table an entity is stored in: the `table` given to `#[relational(..)]` / `#[sql(..)]`,
/// or the type name in snake case with a plain English plural (`user_accounts` for `UserAccount`).
pub fn table_name(schema: &Schema) -> String {
    if let Some(table) = schema.note(OWNER, "table") {
        return table.to_owned();
    }
    crate::default_plural_name(schema.entity)
}

/// The column a field is stored in: the `column` given to `#[relational(..)]` / `#[sql(..)]`,
/// or the field's path joined with `_` (`meta_priority` for `meta.priority`).
pub fn column_name(column: &ColumnDef) -> String {
    match column.note(OWNER, "column") {
        Some(name) => name.to_owned(),
        None => column.path.join("_"),
    }
}

/// Live SQLite column metadata obtained from `PRAGMA table_xinfo`.
#[derive(Clone, Debug)]
pub struct SqliteColumnInfo {
    pub name: String,
    pub decl_type: String,
    pub notnull: bool,
    pub pk: i64,
}

fn sqlite_type_matches(col_ty: linqr::entity::ColType, decl_type: &str) -> bool {
    let up = decl_type.trim().to_ascii_uppercase();
    match col_ty {
        linqr::entity::ColType::I64
        | linqr::entity::ColType::U64
        | linqr::entity::ColType::Bool
        | linqr::entity::ColType::Timestamp
        | linqr::entity::ColType::Date => {
            up.contains("INT") || up == "BOOL" || up == "BOOLEAN"
        }
        linqr::entity::ColType::Text | linqr::entity::ColType::Sym => {
            up.contains("CHAR") || up.contains("CLOB") || up.contains("TEXT")
        }
        linqr::entity::ColType::Bytes
        | linqr::entity::ColType::Uuid
        | linqr::entity::ColType::Decimal
        | linqr::entity::ColType::Vector(_) => up.contains("BLOB"),
        linqr::entity::ColType::F64 => {
            up.contains("REAL") || up.contains("FLOA") || up.contains("DOUB")
        }
        _ => true,
    }
}

fn sqlite_expected_type(col_ty: linqr::entity::ColType) -> &'static str {
    match col_ty {
        linqr::entity::ColType::I64
        | linqr::entity::ColType::U64
        | linqr::entity::ColType::Bool
        | linqr::entity::ColType::Timestamp
        | linqr::entity::ColType::Date => "INTEGER",
        linqr::entity::ColType::Text | linqr::entity::ColType::Sym => "TEXT",
        linqr::entity::ColType::Bytes
        | linqr::entity::ColType::Uuid
        | linqr::entity::ColType::Decimal
        | linqr::entity::ColType::Vector(_) => "BLOB",
        linqr::entity::ColType::F64 => "REAL",
        _ => "UNKNOWN",
    }
}

/// Validates live SQLite catalog metadata against `schema`, returning [`crate::SchemaDrift`] on mismatch.
pub fn verify_sqlite_catalog(
    table: &str,
    schema: &'static Schema,
    columns: &[SqliteColumnInfo],
    unique_indexes: &[Vec<String>],
    create_sql: Option<&str>,
) -> Result<(), crate::StorageError> {
    use crate::{SchemaDrift, StorageError};
    if columns.is_empty() {
        return Err(StorageError::engine(SchemaDrift::MissingTable {
            table: table.to_owned(),
        }));
    }
    let ddl_upper = create_sql.map(|s| s.to_ascii_uppercase());
    for col in &schema.columns {
        let expected_name = column_name(col);
        let Some(actual) = columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(&expected_name))
        else {
            return Err(StorageError::engine(SchemaDrift::MissingColumn {
                table: table.to_owned(),
                column: expected_name,
            }));
        };
        if !sqlite_type_matches(col.ty, &actual.decl_type) {
            return Err(StorageError::engine(SchemaDrift::TypeMismatch {
                table: table.to_owned(),
                column: expected_name,
                expected: sqlite_expected_type(col.ty).to_owned(),
                actual: actual.decl_type.clone(),
            }));
        }
        let actual_nullable = !actual.notnull && actual.pk == 0;
        if !col.nullable && actual_nullable {
            return Err(StorageError::engine(SchemaDrift::NullabilityMismatch {
                table: table.to_owned(),
                column: expected_name,
                expected_nullable: false,
                actual_nullable: true,
            }));
        }
        if matches!(
            col.ty,
            linqr::entity::ColType::Text | linqr::entity::ColType::Sym
        ) {
            if let Some(ddl) = ddl_upper.as_deref() {
                let col_up = expected_name.to_ascii_uppercase();
                // Check if the column clause specifies a non-BINARY collation (NOCASE / RTRIM).
                for part in ddl.split([',', '(', ')']) {
                    let trimmed = part.trim();
                    let starts_with_col = trimmed
                        .trim_start_matches('"')
                        .trim_start_matches('`')
                        .starts_with(&col_up);
                    if starts_with_col {
                        if let Some(pos) = trimmed.find("COLLATE ") {
                            let coll = trimmed[pos + 8..]
                                .split_whitespace()
                                .next()
                                .unwrap_or("")
                                .trim_matches('"');
                            if !coll.is_empty() && coll != "BINARY" {
                                return Err(StorageError::engine(SchemaDrift::CollationMismatch {
                                    table: table.to_owned(),
                                    column: expected_name,
                                    expected: "BINARY".to_owned(),
                                    actual: coll.to_owned(),
                                }));
                            }
                        }
                    }
                }
            }
        }
    }
    if !schema.key.is_empty() {
        let mut expected_keys: Vec<String> = schema
            .key
            .iter()
            .map(|&fid| column_name(schema.col(fid)).to_ascii_lowercase())
            .collect();
        expected_keys.sort();

        let mut pk_cols: Vec<String> = columns
            .iter()
            .filter(|c| c.pk > 0)
            .map(|c| c.name.to_ascii_lowercase())
            .collect();
        pk_cols.sort();

        let pk_matches = pk_cols == expected_keys;
        let idx_matches = unique_indexes.iter().any(|idx_cols| {
            let mut sorted: Vec<String> = idx_cols
                .iter()
                .map(|c| c.to_ascii_lowercase())
                .collect();
            sorted.sort();
            sorted == expected_keys
        });
        if !pk_matches && !idx_matches {
            return Err(StorageError::engine(SchemaDrift::MissingUniqueKey {
                table: table.to_owned(),
                columns: schema
                    .key
                    .iter()
                    .map(|&fid| column_name(schema.col(fid)))
                    .collect(),
            }));
        }
    }
    Ok(())
}

/// Classify a SQLite EXPLAIN QUERY PLAN row without exposing storage names
/// or the predicates added by a mandatory scope.
pub fn sqlite_plan_step(detail: &str) -> PlanStep {
    let (name, kind) = if detail.starts_with("USE TEMP B-TREE FOR ORDER BY")
        || detail.starts_with("USE TEMP B-TREE FOR LAST ")
    {
        ("USE TEMP B-TREE FOR ORDER BY", StepKind::Sort)
    } else if detail.starts_with("SEARCH ") || detail.starts_with("SCAN ") {
        let search = detail.starts_with("SEARCH ");
        if detail.contains(" USING ")
            && (detail.contains("INDEX ") || detail.contains("PRIMARY KEY"))
        {
            (
                if search {
                    "SEARCH USING INDEX"
                } else {
                    "SCAN USING INDEX"
                },
                StepKind::Index,
            )
        } else if search {
            ("SEARCH", StepKind::Other)
        } else {
            ("SCAN", StepKind::Scan)
        }
    } else {
        let operation = match detail.split_whitespace().next() {
            Some("CO-ROUTINE") => "CO-ROUTINE",
            Some("MATERIALIZE") => "MATERIALIZE",
            _ => "OTHER",
        };
        (operation, StepKind::Other)
    };
    PlanStep::new(name, kind)
}
