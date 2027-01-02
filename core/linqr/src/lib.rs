//! Write a typed query once. Run it on a Rust collection or a database.
//!
//! # 80% · Typed Rust queries
//!
//! Which open tickets still need an owner? Use `.query()` for a single read.
//! Name a [`Rule`] when the queue and the dashboard need the same filter.
//!
//! ```
//! use linqr::prelude::*;
//!
//! #[derive(Queryable)]
//! struct Ticket { id: i64, open: bool, assignee: Option<String>, points: i64 }
//!
//! let mut tickets = vec![
//!     Ticket { id: 41, open: true, assignee: None, points: 3 },
//!     Ticket { id: 42, open: true, assignee: Some("Jo".into()), points: 8 },
//!     Ticket { id: 43, open: true, assignee: None, points: 13 },
//!     Ticket { id: 44, open: false, assignee: None, points: 21 },
//! ];
//!
//! assert_eq!(tickets.query(|t| t.open).count()?, 3);
//!
//! let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
//! let ids = waiting.order_by(|t| t.points).select(|t| t.id).all();
//! let workload = waiting.aggregate(|g| (g.count(), g.points.sum()));
//! assert_eq!(tickets.ask(&ids)?, [41, 43]);
//! assert_eq!(tickets.ask(&workload)?, (2, 16));
//!
//! let by_owner = tickets.query(|t| t.open)
//!     .group_by(|t| t.assignee)
//!     .select(|g| (g.key(), g.points.sum()))
//!     .all()?;
//! assert_eq!(by_owner, [(None, 16), (Some("Jo".into()), 8)]);
//!
//! tickets[0].assignee = Some("Jo".into());
//! assert_eq!(tickets.ask(&ids)?, [43]);
//! assert_eq!(tickets.ask(&workload)?, (1, 13));
//! # Ok::<(), linqr::EvalError>(())
//! ```
//!
//! A [`Plan`] saves stages such as sorting and projection. A [`Question`]
//! like `workload` also fixes the answer shape. Each `ask` reads the current
//! rows. With a [SQLite table](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-sqlite/README.md),
//! use `table.ask(&workload).await?` on the worker or `table.ask(&workload)?`
//! on a blocking handle. Use [`Rows`] to pull a large result in batches.
//!
//! [Prelude](prelude) · [Recipes](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md) · [Ticket tour](https://github.com/sylin-org/LinqR/wiki)
//!
//! # 15% · Live streams, files and bounded history
//!
//! - With [`linqr-stream`](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-stream/README.md),
//!   `table.follow(signals).ask(&workload)` refreshes on each signal and skips
//!   unchanged totals. Use `feed.running().ask(&workload)` to count arrivals.
//! - With [`linqr-fs`](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-fs/README.md),
//!   filter directory entries and call `.changes()` to follow matching paths.
//! - With [`linqr-sqlite`](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-sqlite/README.md#retain-repeated-observations),
//!   append observations to a log bounded by `HistoryRetention::MaxRows`.
//!   Reopen with `HistorySchemaPolicy::AdditiveNullable` to add trailing optional
//!   fields. Older rows yield `None`. Ordinary opens require an exact match.
//!
//! [From five numbers to a live monitor](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/From-five-numbers-to-a-live-monitor.md)
//!
//! # 5% · When you need it — untrusted callers, proofs and federation
//!
//! When someone else supplies the query, use a `Permit` to limit rows, a
//! `Guard` to control column use and a `Veil` to mask presented values.
//! [`linqr-wire`](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-wire/README.md)
//! describes the allowed JSON requests and MCP tools.
//! [`linqr-codec`](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-codec/README.md)
//! uses the same limits for its shell grammar.
//!
//! - Enable `verify` to [prove rule implications or find counterexamples](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Test-a-rule.md).
//! - Combine complete, independently authorized results with
//!   [`federated::merge_responses`](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-wire/README.md#combining-partial-answers).
//! - Attach [`linqr-tracing`](https://github.com/sylin-org/LinqR/blob/main/adapters/linqr-tracing/README.md)
//!   with `.observe(monitor)` for timings and row counts.
//!
//! [How S² queries live systems](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Case-study-S2.md)

#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs)]

// Derive output names `::linqr::..`; this alias lets it compile inside this crate and its tests.
extern crate self as linqr;

// The crate README and bundled agent skill compile and run with the documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

#[cfg(doctest)]
#[doc = include_str!("../SKILL.md")]
struct Skill;

#[doc(hidden)]
pub mod capture;
pub mod collections;
mod describe;
pub mod entity;
pub mod exec;
#[doc(hidden)]
pub mod explicit;
#[doc(hidden)]
pub mod expression;
mod ext_types;
mod flat;
pub mod group;
#[cfg(feature = "guard")]
#[cfg_attr(docsrs, doc(cfg(feature = "guard")))]
pub mod guard;
pub mod inspect;
pub mod ir;
pub mod join;
pub mod lookup;
pub mod monitor;
mod pattern;
#[cfg(feature = "policy")]
#[cfg_attr(docsrs, doc(cfg(feature = "policy")))]
pub mod policy;
pub mod query;
pub mod question;
#[cfg(feature = "router")]
#[cfg_attr(docsrs, doc(cfg(feature = "router")))]
pub mod router;
pub mod rows;
pub mod scoped;
pub mod seam;
pub mod seek;
pub mod snapshot;
pub mod streaming;
pub mod value;
#[cfg(feature = "verify")]
#[cfg_attr(docsrs, doc(cfg(feature = "verify")))]
pub mod verify;
pub mod window;

/// Import the row derives, query operators, execution handles, and monitors with `use linqr::prelude::*;`.
pub mod prelude {
    pub use crate::capture::{CharsVal, Leaf, Val};
    pub use crate::collections::{IntoSource, RetainMatching};
    pub use crate::entity::{
        ColumnType, DecodeError, EncodeError, FromRow, HasKey, ProxyOf, Queryable, QueryableEnum,
    };
    pub use crate::explicit::{Ex, Pred, Q};
    pub use crate::group::{GroupBy, Groups};
    #[cfg(feature = "guard")]
    #[cfg_attr(docsrs, doc(cfg(feature = "guard")))]
    pub use crate::guard::{Guard, Permit};
    pub use crate::inspect::ExplainSource;
    pub use crate::ir::{
        CaptureError, Delta, EvalError, FrameBound, OrderState, Plan, Predicate, Projected, Rule,
        Scalar, ScalarRow, SortDir, WholeRow, WindowFrame,
    };
    pub use crate::join::{AskInputs, IndexRelationships, Join, LeftJoin, On, Rel, With};
    pub use crate::lookup::Lookup;
    pub use crate::monitor::{Monitor, Observe, Progress, RunFacts, RunReport};
    #[cfg(feature = "policy")]
    #[cfg_attr(docsrs, doc(cfg(feature = "policy")))]
    pub use crate::policy::{
        DeclaredPolicy, Policy, PolicyExt, Rejected, RuleError, RuleSeverity, Violation,
    };
    pub use crate::query::{FirstRow, LinqSource, Query, Refine, SortDirection};
    pub use crate::question::Question;
    #[cfg(feature = "router")]
    #[cfg_attr(docsrs, doc(cfg(feature = "router")))]
    pub use crate::router::{Router, SubId};
    pub use crate::rows::{AsyncForEach, Chunks, ChunksExt, ForEach, PageError, Rows, RowsExt};
    pub use crate::scoped::{ScopeExt, Scoped, Under};
    pub use crate::seam::{SeamError, locally};
    pub use crate::seek::{CountedPage, Cursor, SeekError, SeekPage};
    pub use crate::value::{Date, Decimal, Duration, Timestamp, Uuid, Vector};
    #[cfg(feature = "verify")]
    #[cfg_attr(docsrs, doc(cfg(feature = "verify")))]
    pub use crate::verify::{Proof, Satisfiability};
    pub use crate::window::{Window, WindowBy};
    #[cfg(feature = "guard")]
    #[cfg_attr(docsrs, doc(cfg(feature = "guard")))]
    pub use linqr_macros::guard;
    #[cfg(feature = "policy")]
    #[cfg_attr(docsrs, doc(cfg(feature = "policy")))]
    pub use linqr_macros::rules;
    pub use linqr_macros::{Projection, Queryable, q};
}

pub use describe::ScalarPresenter;
pub use entity::{
    ArrayElem, ColumnType, DecodeError, EncodeError, FromRow, HasKey, ProxyOf, Queryable,
    QueryableEnum,
};
pub use exec::{AsyncAdapter, ExecAsync, ExecSync, InMemory, SyncAdapter};
pub use ir::{
    AggregateOp, AnalyticSlot, AnalyticSpec, CaptureError, Delta, EvalError, FrameBound, GroupSlot,
    GroupSpec, Plan, Predicate, Projected, Rule, ScalarRow, SortDir, VectorData, VectorMetric,
    WholeRow, WindowFrame, WindowOp,
};
pub use join::{Join, LeftJoin, On, Rel, With};
#[cfg(feature = "guard")]
#[cfg_attr(docsrs, doc(cfg(feature = "guard")))]
pub use linqr_macros::guard;
#[cfg(feature = "policy")]
#[cfg_attr(docsrs, doc(cfg(feature = "policy")))]
pub use linqr_macros::rules;
pub use linqr_macros::{Projection, Queryable, q};
pub use lookup::Lookup;
pub use monitor::{Monitor, Observe, Progress, RunFacts, RunReport};
pub use query::{
    AsyncExecutor, BoxFuture, Collect, Executor, Fetch, FirstRow, LinqSource, PlanAlgebraError,
    Query, Refine,
};
pub use question::{Cardinality, Question};
pub use rows::{
    AsyncCursor, AsyncForEach, Chunks, ChunksExt, ForEach, PageError, ReadyCursor, RowSource, Rows,
    RowsExt, SyncCursor, SyncRowSource,
};
pub use scoped::{ScopeExt, Scoped, Under};
pub use seek::{CountedPage, Cursor, SeekError, SeekPage};
pub use value::{Date, Decimal, Duration, Timestamp, Uuid, Vector};
pub use window::{Window, WindowBy};
