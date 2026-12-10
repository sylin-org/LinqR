//! `linqr` is a stateless, provider-neutral semantic layer for set queries. It is not an ORM.
//!
//! A query is written as a closure over an entity's proxy, either unadorned or wrapped in `q!`,
//! and captured into a [`Plan`]: an ordered pipeline of filter, sort, skip and take stages over a
//! hash-consed expression arena with bound parameters. [`Query`] pairs a plan with a
//! [`LinqSource`]. Slices are sources and execute in memory; `linqr::driver` is the contract
//! for provider authors (`PhysicalTemplate`, `QueryBlock`, `PlanCompiler`, `ArtifactCache`,
//! `DriverSource`, `DriverError`, `lower_to_physical` and the reference evaluators).
//!
//! The derives and `q!` are re-exported from `linqr-macros`. This crate holds no storage engine
//! and does not depend on `serde`.

// Derive output names `::linqr::..`; this alias lets it compile inside this crate and its tests.
extern crate self as linqr;

pub mod capture;
pub mod collections;
pub mod entity;
pub mod explicit;
pub mod group;
pub mod ir;
pub mod query;
pub mod value;

pub mod driver {
    pub use crate::ir::*;
    pub use crate::query::{Collect, DriverSource, Terminals};
}

pub mod prelude {
    pub use crate::capture::{CharsVal, Leaf, LinqField, Val};
    pub use crate::entity::{ColumnType, FromRow, ProxyOf, Queryable, QueryableEnum};
    pub use crate::explicit::{Ex, Pred, Q};
    pub use crate::ir::{DataDomainError, DriverError, EvalError, OrderState, Plan, Scalar, SortDir, Unsupported};
    pub use crate::collections::{IntoSource, RetainQuery};
    pub use crate::group::{GroupBy, Groups};
    pub use crate::query::{LinqSource, Query};
    pub use crate::value::{Date, Timestamp, Uuid};
    pub use linqr_macros::{q, Projection, Queryable};
}

pub use entity::{ColumnType, FromRow, ProxyOf, Queryable, QueryableEnum};
pub use ir::{DriverError, Plan, SortDir};
pub use linqr_macros::{q, Projection, Queryable};
pub use query::{LinqSource, Query};
pub use value::{Date, Timestamp, Uuid};
