//! SQL compilation, table mapping and parameter binding for LinqR database adapters.
//!
//! [`RelationalQuery`] prepares tables, relationships and joins.
//! [`compile_relational`] produces SQL chunks and a binding recipe for a dialect.
//! Use [`compile_relational_where`] for a predicate inside a caller-owned query.
//!
//! [`table_name`] and [`column_name`] supply default names. Place
//! `#[relational(..)]` above the derive to override them.
//!
//! ```
//! use linqr::prelude::*;
//! use linqr_relational::relational;
//!
//! #[relational(table = "people")]
//! #[derive(Queryable)]
//! struct Person {
//!     id: u64,
//!     #[relational(column = "full_name")]
//!     name: String,
//! }
//!
//! let schema = Person::schema();
//! assert_eq!(linqr_relational::table_name(schema), "people");
//! assert_eq!(linqr_relational::column_name(&schema.columns[1]), "full_name");
//! ```

use linqr::entity::{ColumnDef, Schema};

mod query;
pub use query::{RelationalDatabase, RelationalQuery};

pub mod chunks;
pub use chunks::{
    bind_relational_params, check_relational_scalar, compile_relational, compile_relational_where,
    quote_ident, scalar_to_relational, BindRecipe, ChunkList, CompiledRelational, PlaceholderStyle,
    RelationalDialect, RelationalShapeRefusal, RelationalValue, RelationalValueIssue, SqlChunk,
};
pub use linqr_relational_macros::relational;

/// The owner of the notes this crate reads from a schema.
pub const OWNER: &str = "relational";

/// The table an entity is stored in: the `table` given to `#[relational(..)]`, or the type name
/// in snake case with a plain English plural (`user_accounts` for `UserAccount`).
pub fn table_name(schema: &Schema) -> String {
    if let Some(table) = schema.note(OWNER, "table") {
        return table.to_owned();
    }
    let mut out = String::new();
    for (i, ch) in schema.entity.chars().enumerate() {
        if ch.is_uppercase() && i > 0 {
            out.push('_');
        }
        out.extend(ch.to_lowercase());
    }
    let vowel_before_y = out.len() >= 2 && matches!(out.as_bytes()[out.len() - 2], b'a' | b'e' | b'i' | b'o' | b'u');
    if out.ends_with('y') && !vowel_before_y {
        out.pop();
        out.push_str("ies");
    } else if out.ends_with('s') || out.ends_with('x') || out.ends_with("ch") || out.ends_with("sh") {
        out.push_str("es");
    } else {
        out.push('s');
    }
    out
}

/// The column a field is stored in: the `column` given to `#[relational(..)]`, or the field's
/// path joined with `_` (`meta_priority` for `meta.priority`).
pub fn column_name(column: &ColumnDef) -> String {
    match column.note(OWNER, "column") {
        Some(name) => name.to_owned(),
        None => column.path.join("_"),
    }
}
