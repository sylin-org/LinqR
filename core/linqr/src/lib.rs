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
mod describe;
pub mod entity;
pub mod explicit;
#[doc(hidden)]
pub mod expression;
mod ext_types;
mod flat;
pub mod group;
pub mod ir;
pub mod inspect;
pub mod join;
pub mod paging;
mod pattern;
pub mod query;
pub mod question;
pub mod scoped;
pub mod streaming;
pub mod value;
pub mod watch;

pub mod prelude {
    pub use crate::capture::{CharsVal, Leaf, LinqField, Val};
    pub use crate::entity::{ColumnType, DecodeError, EncodeError, FromRow, ProxyOf, Queryable, QueryableEnum};
    pub use crate::explicit::{Ex, Pred, Q};
    pub use crate::ir::{CaptureError, EvalError, Filter, OrderState, Plan, Predicate, Projected, Scalar, SortDir, WholeRow};
    pub use crate::cardinality::CardinalitySource;
    pub use crate::collections::{CollectionResults, IntoSource, RetainQuery};
    pub use crate::inspect::ExplainSource;
    pub use crate::question::Question;
    pub use crate::group::{AggregateSource, Aggregates, GroupBy, Groups, Summarize};
    pub use crate::join::{IndexRelationships, Join, On, With};
    pub use crate::paging::PagingExt;
    pub use crate::query::{LinqSource, Query, SortDirection, Terminals};
    pub use crate::scoped::{ScopeExt, Scoped};
    pub use crate::value::{Date, Decimal, Timestamp, Uuid};
    pub use crate::watch::{Progress, RunFacts, RunReport, WatchExt};
    pub use linqr_macros::{q, queries, Projection, Queryable};
}

pub use describe::ScalarPresenter;
pub use question::Question;
pub use entity::{ColumnType, DecodeError, EncodeError, FromRow, ProxyOf, Queryable, QueryableEnum};
pub use group::AggregateSource;
pub use ir::{AggregateOp, CaptureError, EvalError, Filter, GroupSlot, GroupSpec, Plan, Predicate, Projected, SortDir, WholeRow};
pub use linqr_macros::{q, queries, Projection, Queryable};
pub use query::{AsyncExecutor, BoxFuture, LinqSource, PlanAlgebraError, Query};
pub use scoped::{ScopeExt, Scoped};
pub use value::{Date, Decimal, Timestamp, Uuid};
