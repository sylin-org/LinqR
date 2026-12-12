//! LinqR is a native query engine for Rust.
//!
//! Import the [prelude], derive `Queryable` on a row type and query a collection
//! directly. Save a question when you need the same answer from several sources.
//!
//! ```
//! use linqr::prelude::*;
//!
//! #[derive(Queryable)]
//! struct Invoice { paid: bool, days_overdue: i64 }
//!
//! let overdue = Invoice::plan().query(|i| !i.paid && i.days_overdue > 0).count();
//! let invoices = vec![
//!     Invoice { paid: false, days_overdue: 7 },
//!     Invoice { paid: true, days_overdue: 3 },
//! ];
//!
//! assert_eq!(invoices.run(&overdue)?, 1);
//! # Ok::<(), linqr::EvalError>(())
//! ```
//!
//! # From a query to an answer
//!
//! - A [`Plan`] describes which rows to select and how to transform them.
//!   [`Query`] pairs a plan with a [`LinqSource`]. Use `source.apply(&plan)`
//!   to keep composing a saved plan.
//! - A [`Question`] pairs a plan with a terminal such as `count` or `sum`.
//!   Use `source.run(&question)` to get the answer. An asynchronous source
//!   returns a future.
//! - The [collection executor](collections) evaluates the plan in memory.
//!   Database adapters translate supported plans into native database requests.
//!   Stream adapters evaluate incoming rows in arrival order.
//!
//! # Writing expressions
//!
//! Both plain closures and [`q!`] build typed expressions over a row proxy.
//! Keep closures pure. Capture can call a plain closure more than once.
//! The [prelude] includes the derives and macros from `linqr-macros`.
//!
//! The core defines the query language and the [execution contracts](query).
//! `linqr-storage` and the database adapters own physical plans, storage mappings
//! and driver calls.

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

/// Import the row derives, query operators and result types with `use linqr::prelude::*;`.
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
