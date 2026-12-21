//! Zero-dependency storage engine, value-free [`PhysicalTemplate`] DAG lowering, universal
//! [`Db`] / [`Dataset`] driver shell, and SQL / document compilers for LinqR database adapters.
//!
//! `linqr-store` depends only on `linqr` (and optional `linqr-store-macros` for `#[relational]` /
//! `#[sql]`). Concrete drivers (`linqr-sqlite`, `linqr-sqlx`, `linqr-mongodb`, `linqr-jsondoc`)
//! implement [`SyncDriver`] and/or [`AsyncDriver`] and inherit the full LinqR query surface,
//! multi-relation joins, mandatory row scopes, stateless keyset
//! pagination, and [`Monitor`](linqr::Monitor) lifecycle instrumentation automatically.

pub mod cache;
pub mod driver;
pub mod inspect;
pub mod plan;

#[cfg(feature = "sql")]
pub mod sql;

#[cfg(feature = "doc")]
pub mod doc;

#[cfg(feature = "columnar")]
pub mod columnar;

#[cfg(feature = "kv")]
pub mod kv;

#[cfg(feature = "vector")]
pub mod vector;

pub use cache::{ArtifactCache, ArtifactCacheStats, PlanCompiler};
pub use driver::{
    AsyncDriver, AsyncVerifySchema, Collection, Dataset, Db, DriverBase, Open, PhysicalRequest,
    RelatedDataset, ScopedCollection, ScopedDataset, ScopedTable, Sealed, StoreJoin,
    StoreJoinedSource, SyncDriver, SyncVerifySchema, Table, VerifyExec,
};
pub use inspect::*;
pub use linqr::{AsyncCursor, ReadyCursor, RunFacts, SyncCursor};
pub use plan::*;

#[cfg(feature = "sql")]
pub use linqr_store_macros::{relational, sql};

/// Converts a PascalCase entity name into snake_case with a plain English plural
/// (`UserAccount` -> `user_accounts`, `Category` -> `categories`, `Status` -> `statuses`).
#[cfg(any(
    feature = "sql",
    feature = "doc",
    feature = "columnar",
    feature = "kv",
    feature = "vector"
))]
pub(crate) fn default_plural_name(entity: &str) -> String {
    let mut out = String::new();
    for (i, ch) in entity.chars().enumerate() {
        if ch.is_uppercase() && i > 0 {
            out.push('_');
        }
        out.extend(ch.to_lowercase());
    }
    let vowel_before_y =
        out.len() >= 2 && matches!(out.as_bytes()[out.len() - 2], b'a' | b'e' | b'i' | b'o' | b'u');
    if out.ends_with('y') && !vowel_before_y {
        out.pop();
        out.push_str("ies");
    } else if out.ends_with('s')
        || out.ends_with('x')
        || out.ends_with("ch")
        || out.ends_with("sh")
    {
        out.push_str("es");
    } else {
        out.push('s');
    }
    out
}

/// Computes a synthetic column prefix (`"__"`, `"__linqr0_"`, `"__linqr1_"`, ...) that does not
/// collide with any schema column name or path segment in `schema`.
#[cfg(any(feature = "sql", feature = "doc"))]
pub(crate) fn conflict_free_prefix_for_schema(schema: &linqr::entity::Schema) -> String {
    let mut prefix = String::from("__");
    let mut seq = 0usize;
    let collides = |pfx: &str| {
        schema.columns.iter().any(|col| {
            col.path.iter().any(|seg| seg.starts_with(pfx))
                || col
                    .note("relational", "column")
                    .is_some_and(|name| name.starts_with(pfx))
        })
    };
    while collides(&prefix) {
        prefix = format!("__linqr{seq}_");
        seq += 1;
    }
    prefix
}

/// Computes a synthetic column prefix (`"__"`, `"__linqr0_"`, `"__linqr1_"`, ...) that does not
/// collide with any schema column name or path segment in `template`.
#[cfg(any(feature = "sql", feature = "doc"))]
pub(crate) fn conflict_free_prefix(template: &PhysicalTemplate) -> String {
    conflict_free_prefix_for_schema(template.schema)
}
