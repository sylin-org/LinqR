//! Reuse a Rust rule across collections and databases. Follow the answer as it changes.
//!
//! # Which tickets need an owner?
//!
//! A [`Rule`] decides which tickets qualify. Save two [questions](Question)
//! so the dashboard can show a count and the queue can show ticket IDs.
//!
//! ```
//! use linqr::prelude::*;
//!
//! #[derive(Queryable)]
//! struct Ticket { id: i64, open: bool, assignee: Option<String> }
//!
//! let mut tickets = vec![
//!     Ticket { id: 41, open: true, assignee: None },
//!     Ticket { id: 42, open: true, assignee: Some("Jo".into()) },
//!     Ticket { id: 43, open: true, assignee: None },
//!     Ticket { id: 44, open: false, assignee: None },
//! ];
//!
//! let waiting = Ticket::rule(|t| t.open && t.assignee.is_none());
//! let count = waiting.count();
//! let ids = waiting.select(|t| t.id).all();
//!
//! assert_eq!(tickets.ask(&count)?, 2);
//! assert_eq!(tickets.ask(&ids)?, [41, 43]);
//!
//! tickets[0].assignee = Some("Jo".into());
//! assert_eq!(tickets.ask(&ids)?, [43]);
//! # Ok::<(), linqr::EvalError>(())
//! ```
//!
//! # When does a question read rows?
//!
//! `waiting.count()` saves a question. Each `tickets.ask(&count)?` reads
//! the collection as it is now. A [`Plan`] saves stages such as sorting,
//! a window or a projection while leaving the choice of answer open.
//!
//! For a single read, `tickets.query(|t| t.open).count()?` counts all open
//! tickets. Use `.first()` for an optional first match, `.all()` for every
//! match or [`Rows`] to pull results in batches. Attach `.measure()` or
//! `.observe(monitor)` before asking for the answer.
//!
//! # Where else can I ask?
//!
//! - [Ask SQLite](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Follow-a-count.md) with `table.ask(&count).await?`.
//! - [Follow the queue](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Watch-a-queue.md) to see ticket 41 leave even if another ticket takes its place.
//! - [Offer a console or JSON tool](https://github.com/sylin-org/LinqR/blob/main/docs/wiki/Build-a-query-language.md) under the caller's permit.
//!
//! [Prelude](prelude) · [Ticket tour](https://github.com/sylin-org/LinqR/wiki) · [Recipes](https://github.com/sylin-org/LinqR/blob/main/docs/SCENARIOS.md) · [Coding agent playbooks](https://github.com/sylin-org/LinqR/blob/main/docs/AGENT-SKILL.md)
//!
//! # API organization
//!
//! - **Application API**: [`prelude`], [`query`], [`group`], [`join`], [`scoped`],
//!   `guard` *(feature `guard`)*, `policy` *(feature `policy`)*,
//!   `router` *(feature `router`)*, `verify` *(feature `verify`)*,
//!   [`rows`], [`seek`], [`seam`], [`monitor`], [`value`], and [`inspect`].
//! - **Adapter & Storage SPI**: [`entity`], [`ir`], [`exec`], [`question`],
//!   [`collections`], and [`streaming`].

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
    pub use crate::monitor::{Monitor, Observe, Progress, RunFacts, RunReport};
    #[cfg(feature = "policy")]
    #[cfg_attr(docsrs, doc(cfg(feature = "policy")))]
    pub use crate::policy::{Policy, PolicyExt, Rejected, RuleSeverity, Violation};
    pub use crate::query::{FirstRow, LinqSource, Query, SortDirection};
    pub use crate::question::Question;
    #[cfg(feature = "router")]
    #[cfg_attr(docsrs, doc(cfg(feature = "router")))]
    pub use crate::router::{Router, SubId};
    pub use crate::rows::{AsyncForEach, ForEach, PageError, Pages, Rows, RowsExt};
    pub use crate::scoped::{ScopeExt, Scoped, Under};
    pub use crate::seam::{SeamError, locally};
    pub use crate::seek::{Cursor, SeekError, SeekPage};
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
pub use monitor::{Monitor, Observe, Progress, RunFacts, RunReport};
pub use query::{
    AsyncExecutor, BoxFuture, Collect, Executor, Fetch, FirstRow, LinqSource, PlanAlgebraError,
    Query,
};
pub use question::{Cardinality, Question};
pub use rows::{
    AsyncCursor, AsyncForEach, ForEach, PageError, Pages, ReadyCursor, RowSource, Rows, RowsExt,
    SyncCursor, SyncRowSource,
};
pub use scoped::{ScopeExt, Scoped, Under};
pub use seek::{Cursor, SeekError, SeekPage};
pub use value::{Date, Decimal, Duration, Timestamp, Uuid, Vector};
pub use window::{Window, WindowBy};
