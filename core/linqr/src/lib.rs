//! `linqr` is Language Integrated Query for Rust: a query is a typed, inspectable value. It is
//! not an ORM and knows nothing about storage.
//!
//! A query is written as a closure over an entity's proxy, either unadorned or wrapped in `q!`,
//! and captured into a [`Plan`]: an ordered pipeline of filter, sort, skip and take stages over a
//! hash-consed expression arena with bound parameters. [`Query`] pairs a plan with a
//! [`LinqSource`]. Rust collections are sources and execute in memory.
//!
//! This crate is the whole of the query language and knows nothing about storage. A source that
//! runs a plan elsewhere implements [`query::Executor`]; how a plan is translated for an engine
//! is the business of `linqr-storage` and the adapters built on it.
//!
//! The derives and `q!` are re-exported from `linqr-macros`.

// Derive output names `::linqr::..`; this alias lets it compile inside this crate and its tests.
extern crate self as linqr;

pub mod capture;
pub mod cardinality;
pub mod collections;
pub mod entity;
pub mod explicit;
mod flat;
pub mod group;
pub mod ir;
pub mod join;
pub mod paging;
pub mod query;
pub mod streaming;
pub mod value;
pub mod watch;

pub mod prelude {
    pub use crate::capture::{CharsVal, Leaf, LinqField, Val};
    pub use crate::entity::{ColumnType, FromRow, ProxyOf, Queryable, QueryableEnum};
    pub use crate::explicit::{Ex, Pred, Q};
    pub use crate::ir::{EvalError, OrderState, Plan, Scalar, SortDir};
    pub use crate::collections::{CollectionResults, IntoSource, RetainQuery};
    pub use crate::group::{Aggregates, GroupBy, Groups};
    pub use crate::join::{IndexRelationships, Join, On, With};
    pub use crate::query::{LinqSource, Query, SortDirection};
    pub use crate::value::{Date, Timestamp, Uuid};
    pub use crate::watch::{Progress, RunFacts};
    pub use linqr_macros::{q, queries, Projection, Queryable};
}

pub use entity::{ColumnType, FromRow, ProxyOf, Queryable, QueryableEnum};
pub use ir::{EvalError, Plan, SortDir};
pub use linqr_macros::{q, queries, Projection, Queryable};
pub use query::{LinqSource, Query};
pub use value::{Date, Timestamp, Uuid};
