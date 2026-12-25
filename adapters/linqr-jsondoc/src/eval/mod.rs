//! Independent JSON document pipeline interpreter for `linqr-jsondoc`.
//!
//! Executes a compiled [`DocPipeline`] directly over JSON document collections (`&[&[Value]]`),
//! supporting dotted paths, two-valued query matchers, `$expr`, exact 96-bit [`Decimal`]
//! arithmetic & ordering, `$lookup` joins and semi-joins, `$unwind`, `$setWindowFields`,
//! `$group` / `.distinct()`, `$reduce`, `$sort`, `$skip`, `$limit`, `$project`, and `$count`.

use crate::{BYTES_KEY, DECIMAL_KEY, JsonDocRefusal, bytes_hex, decimal_str, from_hex, to_hex};
use linqr::Decimal;
use linqr_store::doc::{
    DocPipeline, DocVal, INVALID_COLUMN_TAG, NON_FINITE_TAG, OVERFLOW_TAG, ZERO_DIVISOR_TAG,
    escape_regex_prefix, escape_regex_suffix,
};
use linqr_store::{ArithOp, EvalError, ParamId, Scalar, StorageError};
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

mod expr;
mod stages;
mod value;

use expr::*;
pub(crate) use stages::{doc_val_to_json, exec_pipeline_docs};
use value::*;
