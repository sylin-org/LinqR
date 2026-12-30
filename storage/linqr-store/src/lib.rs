//! Lower LinqR questions to a value-free [`PhysicalTemplate`] and run them through
//! [`Db`] and [`Dataset`]. The five optional compiler families are `sql`, `doc`,
//! `columnar`, `kv` and `vector`.
//!
//! `linqr-sqlite`, `linqr-sqlx`, `linqr-mongodb` and `linqr-jsondoc` implement
//! [`SyncDriver`] or [`AsyncDriver`]. `linqr-parquet`, `linqr-redb` and
//! `linqr-qdrant` implement [`InputDriver`] to share query execution over native rows.
//! Drivers inherit joins, mandatory row scopes, keyset pagination and [`Monitor`](linqr::Monitor).
//! The only dependencies are `linqr` and optional `linqr-store-macros`.
//!
//! # Crate organization
//!
//! - **Driver Shell & Lowering**: [`driver`], [`plan`], [`cache`], [`inspect`].
//! - **Compiler Families**: `sql` *(feature `sql`)*, `doc` *(feature `doc`)*,
//!   `columnar` *(feature `columnar`)*, `kv` *(feature `kv`)*, and
//!   `vector` *(feature `vector`)*.

#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs)]

pub mod cache;
pub mod driver;
mod fingerprint;
pub use fingerprint::schema_fingerprint;
pub mod inspect;
pub mod plan;

#[cfg(feature = "sql")]
#[cfg_attr(docsrs, doc(cfg(feature = "sql")))]
pub mod sql;

#[cfg(feature = "doc")]
#[cfg_attr(docsrs, doc(cfg(feature = "doc")))]
pub mod doc;

#[cfg(feature = "columnar")]
#[cfg_attr(docsrs, doc(cfg(feature = "columnar")))]
pub mod columnar;

#[cfg(feature = "kv")]
#[cfg_attr(docsrs, doc(cfg(feature = "kv")))]
pub mod kv;

#[cfg(feature = "vector")]
#[cfg_attr(docsrs, doc(cfg(feature = "vector")))]
pub mod vector;

pub use cache::{ArtifactCache, ArtifactCacheStats, PlanCompiler};
pub use driver::{
    AsyncDriver, CandidateLimit, Collection, Dataset, Db, DriverBase, Local, Open, PhysicalRequest,
    RelatedDataset, ScopedCollection, ScopedDataset, ScopedTable, Sealed, SplitDriver, StoreJoin,
    StoreJoinedSource, SyncDriver, Table, VerifySchema,
};
pub use inspect::*;
pub use linqr::{AsyncCursor, ReadyCursor, RunFacts, SyncCursor};
pub use plan::*;

#[cfg(feature = "sql")]
#[cfg_attr(docsrs, doc(cfg(feature = "sql")))]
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
    let vowel_before_y = out.len() >= 2
        && matches!(
            out.as_bytes()[out.len() - 2],
            b'a' | b'e' | b'i' | b'o' | b'u'
        );
    if out.ends_with('y') && !vowel_before_y {
        out.pop();
        out.push_str("ies");
    } else if out.ends_with('s') || out.ends_with('x') || out.ends_with("ch") || out.ends_with("sh")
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
