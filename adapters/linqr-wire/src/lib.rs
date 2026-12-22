//! MCP, agent, and REST dynamic JSON wire query compiler and `Permit`-filtered
//! JSON Schema generator for LinqR.
//!
//! This adapter bridges untrusted JSON query payloads and LLM/REST tool schemas
//! with LinqR's zero-trust [`Permit`] authorization and parameterized [`PredicateBuilder`]
//! intermediate representation:
//!
//! - [`entity_json_schema`] emits a JSON Schema (`draft/2020-12`) for `T`,
//!   omitting columns denied across all usages and annotating permitted usages
//!   with `"x-linqr-usages"`.
//! - [`mcp_query_tool_descriptor`] emits an MCP-ready tool descriptor whose
//!   `inputSchema` strictly constrains filterable, sortable, and projectable
//!   columns, enum variants, and `max_take`.
//! - [`WireQuery`] deserializes untrusted JSON queries and compiles them into
//!   [Compiled] operations. Binding a source retains the original restriction
//!   and checks the caller's stages against that source. JSON output applies
//!   all bound views. Literals travel as parameters in the plan arena.
//! - A request is bounded whatever it holds. [`WireLimits`] gives every request a row
//!   limit. A field sorts once, a filter nests at most [`MAX_FILTER_DEPTH`] levels, and its
//!   `in` lists hold at most [`MAX_IN_VALUES`] values together. The size of the request
//!   body is the receiving server's to limit.
//! - [`scalar_row_to_json`] and [`rows_to_json`] encode projected [`ScalarRow`]s
//!   back into JSON objects, applying any [`Permit`] veil or redaction.
//!
//! # Example
//!
//! ```
//! use linqr::guard::Permit;
//! use linqr::prelude::*;
//! use linqr_wire::{WireLimits, WireQuery};
//! use serde_json::json;
//!
//! #[derive(Queryable)]
//! struct Ticket {
//!     id: u64,
//!     tenant_id: u64,
//!     open: bool,
//!     points: i64,
//! }
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let tickets = vec![
//!         Ticket { id: 41, tenant_id: 42, open: true, points: 3 },
//!         Ticket { id: 42, tenant_id: 42, open: true, points: 8 },
//!         Ticket { id: 43, tenant_id: 7, open: true, points: 13 },
//!     ];
//!
//!     // A request as a client or an agent sends it.
//!     let request = WireQuery::from_json_value(json!({
//!         "filter": { "field": "open", "op": "eq", "value": true },
//!         "order_by": [{ "field": "points", "dir": "desc" }],
//!         "select": ["id", "points"]
//!     }))?;
//!
//!     // The caller sees tenant 42 only, whatever the request asks for.
//!     let permit = Permit::from_filter(Ticket::filter(|t| t.tenant_id == 42));
//!     let limits = WireLimits { default_take: 10, max_take: 50 };
//!     let rows = request.execute_sync(&tickets, Some(&permit), limits)?;
//!
//!     assert_eq!(rows, [json!({ "id": 42, "points": 8 }), json!({ "id": 41, "points": 3 })]);
//!     Ok(())
//! }
//! ```

// The crate README compiles and runs with the documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

use linqr::entity::{ColType, ColumnDef, FromRow, Queryable, ScalarDomain, Schema, SymVal};
use linqr::exec::{AllOp, ExecAsync, ExecSync, SeekOp};
use linqr::explicit::Q;
use linqr::guard::{
    ColumnUsage, Columns, Denied, GuardedError, IntoRestricted, OwnedRestricted, Permit,
};
use linqr::scoped::NarrowScope;
use linqr::ir::{
    CmpOp, ExprNode, FieldAggregate, FieldId, Filter, Plan, PredicateBuilder, PredicateExpr,
    Projected, Real, Scalar, ScalarRow, SortDir,
};
use linqr::query::LinqSource;
use linqr::question::{Exists, Measures, Question, RowCount};
use linqr::seek::{Cursor, SeekError, SeekPage};
use linqr::value::{Date, Decimal, Timestamp, Uuid};
use linqr::{PlanAlgebraError, ScalarPresenter};
use serde::de::{DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Map, Value};
use std::fmt::{self, Write as _};
use std::str::FromStr;

const JSON_SCHEMA_DRAFT_2020_12: &str = "https://json-schema.org/draft/2020-12/schema";

/// The deepest nesting of `and`, `or` and `not` a request's filter may have.
///
/// A request read from text also meets the JSON reader's own nesting limit. A chain of `and`
/// or `or` reaches it at this depth and reads to 63 levels; a chain of `not` reads to 64.
pub const MAX_FILTER_DEPTH: usize = 64;

/// The most values the `in` lists of one filter may hold together. A list is compared with
/// every row a query visits, so the values of a request are counted as one total.
pub const MAX_IN_VALUES: usize = 1_024;

/// Request text inside an error message. Control characters are escaped and long text is cut,
/// so a message is safe to log and stays short whatever the request held.
struct Shown<'a>(&'a str);

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const MOST: usize = 120;
        let mut chars = self.0.chars();
        for c in chars.by_ref().take(MOST) {
            if c.is_control() {
                write!(f, "{}", c.escape_default())?;
            } else {
                f.write_char(c)?;
            }
        }
        if chars.next().is_some() {
            f.write_char('…')?;
        }
        Ok(())
    }
}

/// Requested delivery mode for a [`WireQuery`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireDelivery {
    /// Single-answer row query (`execute_*`, `compile_scalar_plan`, `compile_whole_plan`).
    Rows,
    /// Stateless keyset-paginated row query (`execute_seek_*`, `compile_seek_plan`).
    SeekPage,
    /// Unified single-answer dispatch (`answer_*`, `compile_answer`).
    Answer,
    /// Complete keyed-row snapshot for change reconciliation (`compile_keyed_selection`).
    KeyedSnapshot,
}

impl fmt::Display for WireDelivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rows => f.write_str("row"),
            Self::SeekPage => f.write_str("seek-page"),
            Self::Answer => f.write_str("answer"),
            Self::KeyedSnapshot => f.write_str("keyed-snapshot"),
        }
    }
}

/// Errors produced when parsing, validating, authorizing, or compiling a [`WireQuery`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireError {
    /// A referenced field path does not exist on the target entity schema.
    UnknownField(String),
    /// The supplied [`Permit`] denied the requested column usage.
    AccessDenied(Denied),
    /// A JSON literal or operator did not match the target column's type.
    TypeMismatch {
        field: String,
        expected: String,
        detail: String,
    },
    /// A literal value was outside the target column's representable range.
    ValueOutOfRange { field: String, detail: String },
    /// The requested `take` limit exceeded [`WireLimits::max_take`].
    TakeExceedsLimit { requested: usize, max: usize },
    /// No columns were selected or permitted for projection.
    EmptyProjection,
    /// `select` named the same field more than once.
    DuplicateProjection(String),
    /// `order_by` named the same field more than once.
    DuplicateSort(String),
    /// The `in` lists of a filter held more than [`MAX_IN_VALUES`] values together. `field`
    /// names the list that passed the limit.
    TooManyListValues { field: String, max: usize },
    /// A keyset pagination cursor token or seek configuration was invalid.
    InvalidCursor(String),
    /// A query clause or mode is not supported by the requested [`WireDelivery`].
    UnsupportedOperation {
        operation: &'static str,
        delivery: WireDelivery,
        alternative: Option<&'static str>,
    },
    /// A required identity key column was missing, undeclared, or veiled for keyed delivery.
    MissingKeyColumn {
        field: String,
        reason: &'static str,
    },
    /// A completeness-checked snapshot exceeded the authorized `max_rows` capacity budget.
    SnapshotCapacityExceeded { max_rows: usize },
    /// The compiled filter exceeded the engine's expression or parameter complexity bounds.
    QueryComplexity(String),
    /// JSON deserialization failed.
    Json(String),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownField(field) => write!(f, "unknown field `{}`", Shown(field)),
            Self::AccessDenied(denied) => denied.fmt(f),
            Self::TypeMismatch {
                field,
                expected,
                detail,
            } => write!(
                f,
                "type mismatch for `{}` (expected {expected}): {}",
                Shown(field),
                Shown(detail)
            ),
            Self::ValueOutOfRange { field, detail } => {
                write!(f, "value out of range for `{}`: {}", Shown(field), Shown(detail))
            }
            Self::TakeExceedsLimit { requested, max } => {
                write!(f, "requested take {requested} exceeds max_take {max}")
            }
            Self::EmptyProjection => {
                f.write_str("projection requires at least one permitted column")
            }
            Self::DuplicateProjection(field) => {
                write!(f, "`select` names `{}` more than once", Shown(field))
            }
            Self::DuplicateSort(field) => {
                write!(f, "`order_by` names `{}` more than once", Shown(field))
            }
            Self::TooManyListValues { field, max } => write!(
                f,
                "the `in` lists of a filter hold more than {max} values together (at `{}`)",
                Shown(field)
            ),
            Self::InvalidCursor(reason) => write!(f, "invalid cursor: {}", Shown(reason)),
            Self::UnsupportedOperation {
                operation,
                delivery,
                alternative,
            } => {
                write!(
                    f,
                    "operation `{operation}` is not supported for {delivery} delivery"
                )?;
                if let Some(alt) = alternative {
                    write!(f, "; use {alt}")?;
                }
                Ok(())
            }
            Self::MissingKeyColumn { field, reason } => {
                write!(f, "key column `{}` unavailable: {reason}", Shown(field))
            }
            Self::SnapshotCapacityExceeded { max_rows } => {
                write!(
                    f,
                    "complete snapshot exceeded authorized capacity of {max_rows} rows"
                )
            }
            Self::QueryComplexity(reason) => {
                write!(f, "query exceeded complexity limits: {}", Shown(reason))
            }
            Self::Json(err) => write!(f, "invalid wire JSON: {}", Shown(err)),
        }
    }
}

impl std::error::Error for WireError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::AccessDenied(denied) => Some(denied),
            _ => None,
        }
    }
}

impl From<Denied> for WireError {
    fn from(denied: Denied) -> Self {
        Self::AccessDenied(denied)
    }
}

impl From<serde_json::Error> for WireError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err.to_string())
    }
}

/// Combined compilation or source-execution error returned by [`WireQuery::execute_sync`]
/// and [`WireQuery::execute_async`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireExecError<E> {
    /// Parsing, validation, [`WireLimits`], or [`Permit`] column authorization failed before execution.
    Wire(WireError),
    /// The underlying [`LinqSource`] failed during query execution.
    Source(E),
}

impl<E: fmt::Display> fmt::Display for WireExecError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Wire(err) => err.fmt(f),
            Self::Source(err) => err.fmt(f),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for WireExecError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Wire(err) => Some(err),
            Self::Source(err) => Some(err),
        }
    }
}

impl<E> From<WireError> for WireExecError<E> {
    fn from(err: WireError) -> Self {
        Self::Wire(err)
    }
}

/// JSON-serialized stateless keyset page returned by [`WireQuery::execute_seek_sync`]
/// and [`WireQuery::execute_seek_async`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WireSeekPage {
    pub items: Vec<Value>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

/// Server-enforced row limit policy applied when compiling a [`WireQuery`]. Every request is
/// bounded: one that names no `take` receives `default_take` rows at most.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WireLimits {
    /// The row limit of a request that names no `take`. A value above `max_take` counts as
    /// `max_take`.
    pub default_take: usize,
    /// The most rows any request receives. A request whose `take` exceeds it is refused.
    pub max_take: usize,
}

impl Default for WireLimits {
    fn default() -> Self {
        Self {
            default_take: 50,
            max_take: 500,
        }
    }
}

/// Whole-query scalar terminal mode for [`WireQuery`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireTerminal {
    Count,
    Exists,
}

/// Aggregate operation in [`WireQuery::summarize`] or [`WireQuery::aggregates`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireAggOp {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

/// One named aggregate measure in a [`WireQuery`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireAggregate {
    pub op: WireAggOp,
    #[serde(default)]
    pub field: Option<String>,
}

/// Unified analytical / row JSON response returned by [`WireQuery::answer_sync`]
/// and [`WireQuery::answer_async`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum WireResponse {
    Rows(Vec<Value>),
    Count(u64),
    Exists(bool),
    Summary(Map<String, Value>),
    Groups(Vec<Value>),
}

/// Untrusted JSON wire query payload for MCP tools, agents, and REST endpoints.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WireQuery {
    pub filter: Option<WireFilter>,
    #[serde(default)]
    pub order_by: Vec<WireSort>,
    pub select: Option<Vec<String>>,
    #[serde(default)]
    pub distinct: bool,
    pub terminal: Option<WireTerminal>,
    pub summarize: Option<std::collections::BTreeMap<String, WireAggregate>>,
    pub group_by: Option<Vec<String>>,
    pub aggregates: Option<std::collections::BTreeMap<String, WireAggregate>>,
    pub skip: Option<usize>,
    pub take: Option<usize>,
    pub cursor: Option<String>,
}

impl WireQuery {
    /// Parses a [`WireQuery`] from a raw JSON string.
    pub fn from_json_str(raw: &str) -> Result<Self, WireError> {
        serde_json::from_str(raw).map_err(WireError::from)
    }

    /// Parses a [`WireQuery`] from a [`serde_json::Value`].
    pub fn from_json_value(value: Value) -> Result<Self, WireError> {
        serde_json::from_value(value).map_err(WireError::from)
    }
}

/// Sort specification in a [`WireQuery`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireSort {
    pub field: String,
    #[serde(default)]
    pub dir: WireSortDir,
}

/// Sort direction in a [`WireSort`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WireSortDir {
    #[default]
    Asc,
    Desc,
}

impl From<WireSortDir> for SortDir {
    fn from(dir: WireSortDir) -> Self {
        match dir {
            WireSortDir::Asc => SortDir::Asc,
            WireSortDir::Desc => SortDir::Desc,
        }
    }
}

/// Structured, injection-free filter AST deserialized from JSON.
///
/// A filter object has exactly one shape: `and`, `or`, `not`, or a `field` with an `op` and an
/// optional `value`. Reading one takes a single pass and refuses nesting deeper than
/// [`MAX_FILTER_DEPTH`].
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum WireFilter {
    And {
        and: Vec<WireFilter>,
    },
    Or {
        or: Vec<WireFilter>,
    },
    Not {
        not: Box<WireFilter>,
    },
    Predicate {
        field: String,
        op: WireOp,
        #[serde(skip_serializing_if = "Option::is_none")]
        value: Option<Value>,
    },
}

impl<'de> Deserialize<'de> for WireFilter {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        FilterAt { depth: 1 }.deserialize(deserializer)
    }
}

/// Reads one filter object at a known nesting depth. A derived untagged reader buffers each
/// object and reads it once per shape, at every level, so a nested request cost memory in
/// proportion to its size times its depth.
#[derive(Clone, Copy)]
struct FilterAt {
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for FilterAt {
    type Value = WireFilter;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<WireFilter, D::Error> {
        deserializer.deserialize_map(self)
    }
}

/// Reads the filters of an `and` or `or` list, each one level below `depth`.
struct FiltersBelow {
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for FiltersBelow {
    type Value = Vec<WireFilter>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Vec<WireFilter>, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for FiltersBelow {
    type Value = Vec<WireFilter>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list of filters")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<WireFilter>, A::Error> {
        let mut filters = Vec::new();
        while let Some(filter) = seq.next_element_seed(FilterAt { depth: self.depth + 1 })? {
            filters.push(filter);
        }
        Ok(filters)
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum FilterKey {
    And,
    Or,
    Not,
    Field,
    Op,
    Value,
}

impl<'de> Visitor<'de> for FilterAt {
    type Value = WireFilter;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a filter object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<WireFilter, A::Error> {
        if self.depth > MAX_FILTER_DEPTH {
            return Err(A::Error::custom(format_args!(
                "a filter nests deeper than {MAX_FILTER_DEPTH} levels"
            )));
        }
        let (mut and, mut or, mut not) = (None, None, None);
        let (mut field, mut op, mut value) = (None::<String>, None::<WireOp>, None::<Value>);
        fn once<T, E: serde::de::Error>(slot: &mut Option<T>, key: &'static str, value: T) -> Result<(), E> {
            match slot.replace(value) {
                Some(_) => Err(E::duplicate_field(key)),
                None => Ok(()),
            }
        }
        while let Some(key) = map.next_key()? {
            match key {
                FilterKey::And => once(&mut and, "and", map.next_value_seed(FiltersBelow { depth: self.depth })?)?,
                FilterKey::Or => once(&mut or, "or", map.next_value_seed(FiltersBelow { depth: self.depth })?)?,
                FilterKey::Not => {
                    let inner = map.next_value_seed(FilterAt { depth: self.depth + 1 })?;
                    once(&mut not, "not", Box::new(inner))?;
                }
                FilterKey::Field => once(&mut field, "field", map.next_value()?)?,
                FilterKey::Op => once(&mut op, "op", map.next_value()?)?,
                // A `value` that is present and null stays `Some(Value::Null)`.
                FilterKey::Value => once(&mut value, "value", map.next_value()?)?,
            }
        }
        let leaf = field.is_some() || op.is_some() || value.is_some();
        match (and, or, not, leaf) {
            (Some(and), None, None, false) => Ok(WireFilter::And { and }),
            (None, Some(or), None, false) => Ok(WireFilter::Or { or }),
            (None, None, Some(not), false) => Ok(WireFilter::Not { not }),
            (None, None, None, true) => Ok(WireFilter::Predicate {
                field: field.ok_or_else(|| A::Error::missing_field("field"))?,
                op: op.ok_or_else(|| A::Error::missing_field("op"))?,
                value,
            }),
            _ => Err(A::Error::custom(
                "a filter is exactly one of `and`, `or`, `not`, or a `field` with an `op`",
            )),
        }
    }
}

/// Supported wire filter predicate operators.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    In,
    Contains,
    StartsWith,
    EndsWith,
    Icontains,
    IstartsWith,
    IendsWith,
    Ieq,
    IsNull,
    IsNotNull,
}

impl WireOp {
    fn as_str(self) -> &'static str {
        match self {
            Self::Eq => "eq",
            Self::Ne => "ne",
            Self::Lt => "lt",
            Self::Le => "le",
            Self::Gt => "gt",
            Self::Ge => "ge",
            Self::In => "in",
            Self::Contains => "contains",
            Self::StartsWith => "starts_with",
            Self::EndsWith => "ends_with",
            Self::Icontains => "icontains",
            Self::IstartsWith => "istarts_with",
            Self::IendsWith => "iends_with",
            Self::Ieq => "ieq",
            Self::IsNull => "is_null",
            Self::IsNotNull => "is_not_null",
        }
    }
}



mod schema;
mod present;
mod parse;
mod compile;
mod exec;

pub use schema::*;
pub use present::*;
pub use exec::{
    BoundKeyedSelection, BoundKeyedSelectionFuture, BoundSelection, BoundSelectionFuture, Compiled,
    KeyedRow, KeyedRowPresenter, KeyedSelection, PreparedAnswer, Selection, Window,
};
use compile::ColumnAccess;
