//! Build queries over a [`LinqSource`] and read answers directly or with [`Rows`](crate::Rows).
//!
//! A [`Query`] combines a source with the relational stages the caller has composed.
//! [`Executor`] and [`AsyncExecutor`] describe how sources execute finished plans.
//!
//! # One entry point for both frontends
//!
//! `.query(..)`, `.order_by(..)` and `.select(..)` each take one argument bounded as
//!
//! ```text
//! fn query<R: IntoFilter<T>, F: Fn(&T::Proxy) -> R>(self, f: F) -> Self
//! ```
//!
//! and the frontend is chosen by the closure's return type `R`:
//!
//! * an unadorned closure returns `bool` (or sort keys / a projection made of proxy fields) and is
//!   captured by concolic probing;
//! * `q!(|p| ..)` expands to a closure returning `Q<..>` and is run exactly once.
//! * `rule.test()` lends a captured predicate. It shares the original plan at the source
//!   and imports the expression when it forms part of another condition.
//!
//! The argument has to be bounded by `Fn` directly. rustc only gives an untyped `|p|` its
//! parameter type when the expected type carries an `Fn*` bound it can read the signature from;
//! it does not look through a user trait (`A: IntoFilter<T>` with one impl for closures and one
//! for a `q!` value leaves `p` untyped and `p.available` fails with E0282; see
//! `core/linqr/tests/ui/naive_arg_trait_loses_closure_inference.rs`). Putting the polymorphism on the return
//! type keeps the `Fn` bound, so `|p| p.available && p.price >= min` needs no annotation.

use crate::capture::*;
use crate::entity::HasKey;
use crate::exec::{AllOp, Answer, AnswerOf, CollectOp, FirstOp, KeyArg, SeekOp};
use crate::explicit::{Ex, ExShape, ExSortKeys, Q, run_explicit};
use crate::ir::*;
use crate::join::QueryInput;
use crate::question::{Cardinality, Exists, Measures, NotExists, Question, RowCount};
use crate::seek::Cursor;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Display;
use std::future::Future;
use std::hash::{BuildHasher, Hash};
use std::marker::PhantomData;

mod plan_ext;
mod shapes;
mod source;

pub use plan_ext::*;
pub use shapes::*;
pub use source::*;
