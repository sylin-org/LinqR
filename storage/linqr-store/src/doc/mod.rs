//! Shared pipeline compiler for LinqR document adapters.
//!
//! [`DocumentCompiler`] translates a [`PhysicalTemplate`] into a [`DocPipeline`].
//! It handles filters, inner and left joins with composite equijoin keys, relationship
//! checks, grouping, distinct rows, checked arithmetic, text search, and whole-query
//! aggregates.
//!
//! An [`ArtifactCache`] can reuse the pipeline across executions. The JsonDoc and
//! MongoDB adapters supply the concrete values for [`DocVal::Param`],
//! [`DocVal::PrefixRegex`], [`DocVal::SuffixRegex`], and [`DocVal::Relation`] when
//! they bind parameters, patterns, and collection names.

mod ast;
mod expr;
mod fold;
mod pipeline;

pub use ast::*;
pub(crate) use expr::*;
pub use pipeline::*;
use pipeline::{comparison_name, compile_subquery, validate_join_key, validate_nodes};

pub use crate::cache::{ArtifactCache, ArtifactCacheStats, PlanCompiler};
pub use crate::plan::{PhysicalTemplate, RelationSlot};
pub use fold::{
    COUNTED_ROW_FIELD, COUNTED_TOTAL_FIELD, INVALID_COLUMN_TAG, NON_FINITE_TAG, OVERFLOW_TAG,
    ZERO_DIVISOR_TAG, lower_decimal128_product,
};

use crate::plan::{
    ArithOp, CmpOp, ColType, ExprId, ExprNode, FieldId, GroupSegment, ParamId, PhysicalJoinKind,
    PhysicalOrdering, PhysicalSemiJoin, PhysicalSubquery, PhysicalWindow, ProjectionShape,
    QueryBlock, Scalar, Schema, SortDir, SortSpec, TRIM_WHITESPACE, TerminalDemand, TypedNode,
    ValueKind, ValueType, expression_is_fallible,
};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;
