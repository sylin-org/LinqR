//! Zero-dependency storage engine, value-free [`PhysicalTemplate`] DAG lowering, universal
//! [`Db`] / [`Dataset`] driver shell, and SQL / document compilers for LinqR database adapters.
//!
//! `linqr-store` depends only on `linqr` (and optional `linqr-store-macros` for `#[relational]` /
//! `#[sql]`). Concrete drivers (`linqr-sqlite`, `linqr-sqlx`, `linqr-mongodb`, `linqr-jsondoc`)
//! implement [`SyncDriver`] and/or [`AsyncDriver`] and inherit the full LinqR query surface,
//! multi-relation joins, sealed [`Permit`](linqr::guard::Permit) scopes, stateless keyset
//! pagination, and [`Monitor`](linqr::Monitor) lifecycle instrumentation automatically.

pub mod cache;
pub mod driver;
pub mod inspect;
pub mod plan;

#[cfg(feature = "sql")]
pub mod sql;

#[cfg(feature = "doc")]
pub mod doc;

pub use cache::{ArtifactCache, ArtifactCacheStats, PlanCompiler};
pub use driver::{
    AsyncDriver, Collection, Dataset, Db, DriverBase, Open, PhysicalRequest, RelatedDataset,
    ScopedCollection, ScopedDataset, ScopedTable, Sealed, StoreJoin, StoreJoinedSource, SyncDriver,
    Table,
};
pub use inspect::*;
pub use linqr::{AsyncCursor, ReadyCursor, RunFacts, SyncCursor};
pub use plan::*;

#[cfg(feature = "sql")]
pub use linqr_store_macros::{relational, sql};
