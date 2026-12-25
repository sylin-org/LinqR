//! The entity contract: everything a query needs to know about a row type.
//!
//! The arena, the tracer and the evaluator are generic over these traits.
//! `#[derive(Queryable)]` (on structs and on unit enums) and `#[derive(Projection)]` (in
//! `linqr-macros`) are the intended way to implement them; the workspace contains no
//! hand-written implementation.
//!
//! A `FieldId` is the index of a leaf column. A nested `1:1` value struct contributes its leaves
//! inline, each with a path (`["meta", "priority"]`).
//!
//! Nothing here says where or how an entity is stored. A schema names the type and the paths of
//! its fields; table and collection names, column names and stored types belong to an adapter.
//! An adapter that wants something written beside the type attaches a [`Note`].

use crate::collections::prepared::NativeRead;
use crate::ir::{ExprNode, FieldId, PlanArena, Scalar};

mod column;
mod field;
mod row;
mod schema;

pub use column::*;
pub use field::*;
pub use row::*;
pub use schema::*;
