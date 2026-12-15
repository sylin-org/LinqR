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

use linqr::entity::{ColType, ColumnDef, FromRow, Queryable, ScalarDomain, SymVal};
use linqr::exec::{AllOp, ExecAsync, ExecSync, SeekOp};
use linqr::explicit::Q;
use linqr::guard::{ColumnUsage, Denied, Permit, Columns, GuardedError, IntoRestricted, Restricted};
use linqr::ir::{
    CmpOp, ExprNode, FieldId, Filter, Plan, PredicateBuilder, PredicateExpr, Projected, Real, Scalar, ScalarRow,
    SortDir,
};
use linqr::query::LinqSource;
use linqr::question::Question;
use linqr::seek::{Cursor, SeekError, SeekPage};
use linqr::value::{Date, Decimal, Timestamp, Uuid};
use linqr::PlanAlgebraError;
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

/// Untrusted JSON wire query payload for MCP tools, agents, and REST endpoints.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WireQuery {
    pub filter: Option<WireFilter>,
    #[serde(default)]
    pub order_by: Vec<WireSort>,
    pub select: Option<Vec<String>>,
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
            Self::Ieq => "ieq",
            Self::IsNull => "is_null",
            Self::IsNotNull => "is_not_null",
        }
    }
}

// ============================================================================
// Permit-Filtered JSON Schema & MCP Tool Descriptor Generation
// ============================================================================

fn field_name(col: &ColumnDef) -> String {
    col.path.join(".")
}

fn permitted_usages<T: Queryable>(col: &ColumnDef, permit: Option<&Permit<T>>) -> Vec<&'static str> {
    let mut usages = Vec::with_capacity(3);
    let allowed = |usage| permit.is_none_or(|p| p.is_column_allowed(col, usage));
    if allowed(ColumnUsage::Filter) {
        usages.push("filter");
    }
    if allowed(ColumnUsage::Sort) {
        usages.push("sort");
    }
    if allowed(ColumnUsage::Project) {
        usages.push("project");
    }
    usages
}

fn column_type_schema(col: &ColumnDef, include_nullable: bool) -> Value {
    let mut map = Map::new();
    let base_type = match col.ty {
        ColType::I64 => {
            map.insert("format".into(), Value::String("int64".into()));
            if let ScalarDomain::Signed { min, max } = col.domain {
                if min > i64::MIN || max < i64::MAX {
                    map.insert("minimum".into(), json!(min));
                    map.insert("maximum".into(), json!(max));
                }
            }
            "integer"
        }
        ColType::U64 => {
            map.insert("format".into(), Value::String("uint64".into()));
            map.insert("minimum".into(), json!(0));
            if let ScalarDomain::Unsigned { min, max } = col.domain {
                map.insert("minimum".into(), json!(min));
                if max < u64::MAX {
                    map.insert("maximum".into(), json!(max));
                }
            }
            "integer"
        }
        ColType::F64 => {
            if matches!(col.domain, ScalarDomain::F32) {
                map.insert("format".into(), Value::String("float".into()));
            }
            "number"
        }
        ColType::Bool => "boolean",
        ColType::Text => {
            if matches!(col.domain, ScalarDomain::Char) {
                map.insert("minLength".into(), json!(1));
                map.insert("maxLength".into(), json!(1));
            }
            "string"
        }
        ColType::Bytes => {
            map.insert("format".into(), Value::String("hex".into()));
            map.insert("contentEncoding".into(), Value::String("hex".into()));
            "string"
        }
        ColType::Date => {
            map.insert("format".into(), Value::String("date".into()));
            "string"
        }
        ColType::Timestamp => {
            map.insert("format".into(), Value::String("date-time".into()));
            "string"
        }
        ColType::Uuid => {
            map.insert("format".into(), Value::String("uuid".into()));
            "string"
        }
        ColType::Decimal => {
            map.insert("format".into(), Value::String("decimal".into()));
            "string"
        }
        ColType::Sym => {
            let variants = col.variants.unwrap_or(&[]);
            let mut enum_vals: Vec<Value> = variants
                .iter()
                .map(|v| Value::String((*v).to_owned()))
                .collect();
            if include_nullable && col.nullable {
                enum_vals.push(Value::Null);
            }
            map.insert("enum".into(), Value::Array(enum_vals));
            "string"
        }
        _ => "string",
    };

    if include_nullable && col.nullable {
        map.insert("type".into(), json!([base_type, "null"]));
    } else {
        map.insert("type".into(), Value::String(base_type.into()));
    }
    Value::Object(map)
}

/// Generates a JSON Schema (`draft/2020-12`) for entity `T`, omitting any column
/// denied across all usages (`Filter`, `Sort`, `Project`) by `permit` and
/// annotating allowed fields with `"x-linqr-usages"`.
pub fn entity_json_schema<T: Queryable>(permit: Option<&Permit<T>>) -> Value {
    let schema = T::schema();
    let mut properties = Map::new();
    let mut required = Vec::new();

    for col in &schema.columns {
        let usages = permitted_usages(col, permit);
        if usages.is_empty() {
            continue;
        }
        let name = field_name(col);
        let mut field_schema = match column_type_schema(col, true) {
            Value::Object(map) => map,
            _ => unreachable!(),
        };
        field_schema.insert("x-linqr-usages".into(), json!(usages));
        if !col.nullable {
            required.push(Value::String(name.clone()));
        }
        properties.insert(name, Value::Object(field_schema));
    }

    json!({
        "$schema": JSON_SCHEMA_DRAFT_2020_12,
        "title": T::NAME,
        "type": "object",
        "additionalProperties": false,
        "properties": properties,
        "required": required,
    })
}

fn allowed_ops_for_column(col: &ColumnDef) -> Vec<&'static str> {
    let mut ops = match col.ty {
        ColType::Text if matches!(col.domain, ScalarDomain::Char) => vec!["eq", "ne", "lt", "le", "gt", "ge", "in"],
        ColType::Text => vec![
            "eq",
            "ne",
            "lt",
            "le",
            "gt",
            "ge",
            "in",
            "contains",
            "starts_with",
            "ends_with",
            "icontains",
            "ieq",
        ],
        ColType::Bool => vec!["eq", "ne", "in"],
        _ => vec!["eq", "ne", "lt", "le", "gt", "ge", "in"],
    };
    if col.nullable {
        ops.push("is_null");
        ops.push("is_not_null");
    }
    ops
}

fn filter_value_schema_for_column(col: &ColumnDef) -> Value {
    let item_schema = column_type_schema(col, false);
    let scalar_schema = if col.ty == ColType::Timestamp {
        let mut branches = vec![
            json!({ "type": "string", "format": "date-time" }),
            json!({ "type": "integer", "format": "int64" }),
        ];
        if col.nullable {
            branches.push(json!({ "type": "null" }));
        }
        json!({ "oneOf": branches })
    } else if col.ty == ColType::Decimal {
        let mut branches = vec![
            json!({ "type": "string", "format": "decimal" }),
            json!({ "type": "number" }),
        ];
        if col.nullable {
            branches.push(json!({ "type": "null" }));
        }
        json!({ "oneOf": branches })
    } else {
        column_type_schema(col, true)
    };

    json!({
        "oneOf": [
            scalar_schema,
            {
                "type": "array",
                "maxItems": MAX_IN_VALUES,
                "items": item_schema
            }
        ]
    })
}

/// Emits an MCP-ready tool descriptor whose `inputSchema` strictly constrains
/// `filter`, `order_by`, `select`, `skip`, `take` (capped at `max_take`), and
/// `cursor` to the columns and enum variants permitted by `permit`.
pub fn mcp_query_tool_descriptor<T: Queryable>(
    tool_name: &str,
    description: &str,
    permit: Option<&Permit<T>>,
    max_take: usize,
) -> Value {
    let schema = T::schema();
    let allowed = |col: &ColumnDef, usage: ColumnUsage| {
        permit.is_none_or(|p| p.is_column_allowed(col, usage))
    };

    let mut filter_branches = Vec::new();
    let mut sort_fields = Vec::new();
    let mut project_fields = Vec::new();

    for col in &schema.columns {
        let name = field_name(col);
        if allowed(col, ColumnUsage::Filter) {
            filter_branches.push(json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["field", "op"],
                "properties": {
                    "field": { "const": name },
                    "op": { "type": "string", "enum": allowed_ops_for_column(col) },
                    "value": filter_value_schema_for_column(col),
                }
            }));
        }
        if allowed(col, ColumnUsage::Sort) {
            sort_fields.push(Value::String(name.clone()));
        }
        if allowed(col, ColumnUsage::Project) {
            project_fields.push(Value::String(name));
        }
    }

    let mut filter_variants = vec![
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["and"],
            "properties": {
                "and": { "type": "array", "items": { "$ref": "#/$defs/filter" } }
            }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["or"],
            "properties": {
                "or": { "type": "array", "items": { "$ref": "#/$defs/filter" } }
            }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["not"],
            "properties": {
                "not": { "$ref": "#/$defs/filter" }
            }
        }),
    ];
    filter_variants.extend(filter_branches);

    let take_schema = if max_take == 0 {
        json!({ "type": "integer", "minimum": 0, "maximum": 0 })
    } else {
        json!({ "type": "integer", "minimum": 1, "maximum": max_take })
    };

    let select_schema = if project_fields.is_empty() {
        json!({
            "type": "array",
            "maxItems": 0,
            "items": false
        })
    } else {
        json!({
            "type": "array",
            "minItems": 1,
            "uniqueItems": true,
            "items": {
                "type": "string",
                "enum": project_fields
            }
        })
    };

    let order_by_schema = if sort_fields.is_empty() {
        json!({
            "type": "array",
            "maxItems": 0,
            "items": false
        })
    } else {
        json!({
            "type": "array",
            "maxItems": sort_fields.len(),
            "items": {
                "type": "object",
                "additionalProperties": false,
                "required": ["field"],
                "properties": {
                    "field": { "type": "string", "enum": sort_fields },
                    "dir": { "type": "string", "enum": ["asc", "desc"], "default": "asc" }
                }
            }
        })
    };

    json!({
        "name": tool_name,
        "description": description,
        "inputSchema": {
            "$schema": JSON_SCHEMA_DRAFT_2020_12,
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "filter": { "$ref": "#/$defs/filter" },
                "order_by": order_by_schema,
                "select": select_schema,
                "skip": { "type": "integer", "minimum": 0 },
                "take": take_schema,
                "cursor": { "type": "string" }
            },
            "$defs": {
                "filter": {
                    "description": format!(
                        "Nests at most {MAX_FILTER_DEPTH} levels. All `in` lists together hold at most {MAX_IN_VALUES} values."
                    ),
                    "anyOf": filter_variants
                }
            },
            "x-linqr-entity": entity_json_schema::<T>(permit)
        }
    })
}

// ============================================================================
// Schema Resolution & Type-Checked Scalar Parsing
// ============================================================================

/// Resolve a field and ask the grants in force for this use before any operand is read,
/// so a refused column reports the refusal and nothing about its type or domain.
fn resolve_column<T: Queryable>(
    grants: Option<&Columns<'_, T>>,
    path: &str,
    usage: ColumnUsage,
) -> Result<(FieldId, &'static ColumnDef), WireError> {
    let (idx, col) = T::schema()
        .columns
        .iter()
        .enumerate()
        .find(|(_, col)| col.path.join(".") == path)
        .ok_or_else(|| WireError::UnknownField(path.to_owned()))?;
    if let Some(grants) = grants {
        grants.check_column(col, usage)?;
    }
    Ok((FieldId(idx as u16), col))
}

fn parse_signed_int(field: &str, col: &ColumnDef, value: &Value) -> Result<Scalar, WireError> {
    let Some(num) = value.as_number() else {
        return Err(WireError::TypeMismatch {
            field: field.to_owned(),
            expected: "integer".into(),
            detail: format!("got {value}"),
        });
    };
    let signed = if let Some(v) = num.as_i64() {
        v
    } else if num.is_u64() {
        return Err(WireError::ValueOutOfRange {
            field: field.to_owned(),
            detail: format!("{num} is outside signed 64-bit integer range"),
        });
    } else {
        return Err(WireError::TypeMismatch {
            field: field.to_owned(),
            expected: "integer".into(),
            detail: format!("got non-integer number {num}"),
        });
    };

    if let ScalarDomain::Signed { min, max } = col.domain {
        if signed < min || signed > max {
            return Err(WireError::ValueOutOfRange {
                field: field.to_owned(),
                detail: format!("{signed} is outside [{min}, {max}]"),
            });
        }
    }
    Ok(Scalar::I64(signed))
}

fn parse_unsigned_int(field: &str, col: &ColumnDef, value: &Value) -> Result<Scalar, WireError> {
    let Some(num) = value.as_number() else {
        return Err(WireError::TypeMismatch {
            field: field.to_owned(),
            expected: "non-negative integer".into(),
            detail: format!("got {value}"),
        });
    };
    let unsigned = if let Some(v) = num.as_u64() {
        v
    } else if num.as_i64().is_some_and(|v| v < 0) {
        return Err(WireError::ValueOutOfRange {
            field: field.to_owned(),
            detail: format!("{num} cannot be negative for unsigned integer"),
        });
    } else if num.as_i64() == Some(0) {
        // `-0` is zero. Text keeps its sign, which a value read from the same text has lost.
        0
    } else {
        return Err(WireError::TypeMismatch {
            field: field.to_owned(),
            expected: "non-negative integer".into(),
            detail: format!("got non-integer number {num}"),
        });
    };

    if let ScalarDomain::Unsigned { min, max } = col.domain {
        if unsigned < min || unsigned > max {
            return Err(WireError::ValueOutOfRange {
                field: field.to_owned(),
                detail: format!("{unsigned} is outside [{min}, {max}]"),
            });
        }
    }
    Ok(Scalar::U64(unsigned))
}

// Compare integral JSON values with the actual binary value before accepting
// the conversion. Keep the spelling until the field width is known: parsing to
// f64 first would lose information above 2^53 and double-round some fractions.
fn preserves_integer(raw: &str, rounded: f64) -> bool {
    let magnitude = raw.trim_start_matches('-');
    let (mantissa, exponent) = magnitude
        .split_once(['e', 'E'])
        .map_or((magnitude, 0), |(m, e)| {
            (m, e.parse::<i64>().unwrap_or(i64::MIN))
        });
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return true;
    }
    if rounded == 0.0 {
        return false;
    }
    let core = significant.trim_end_matches('0');
    let scale = exponent
        .saturating_sub(fraction.len() as i64)
        .saturating_add((significant.len() - core.len()) as i64);
    if scale < 0 {
        // A fractional literal has the same rounding semantics as a Rust literal.
        return true;
    }
    let actual = format!("{:.0}", rounded.abs());
    actual.trim_end_matches('0') == core && (actual.len() - core.len()) as i64 == scale
}

fn parse_f64(field: &str, col: &ColumnDef, value: &Value) -> Result<Scalar, WireError> {
    let Some(num) = value.as_number() else {
        return Err(WireError::TypeMismatch {
            field: field.to_owned(),
            expected: "finite number".into(),
            detail: format!("got {value}"),
        });
    };
    let raw = num.as_str();
    let value = match col.domain {
        ScalarDomain::F32 => raw.parse::<f32>().map(f64::from),
        _ => raw.parse::<f64>(),
    };
    let invalid = || WireError::ValueOutOfRange {
        field: field.to_owned(),
        detail: format!("{num} is not representable in {:?}", col.domain),
    };
    let f = value.map_err(|_| invalid())?;
    if !f.is_finite() || !preserves_integer(raw, f) {
        return Err(invalid());
    }
    Ok(Scalar::F64(Real(if f == 0.0 { 0.0 } else { f })))
}

fn parse_hex(field: &str, hex: &str) -> Result<Vec<u8>, WireError> {
    if hex.len() % 2 != 0 {
        return Err(WireError::TypeMismatch {
            field: field.to_owned(),
            expected: "even-length hex byte string".into(),
            detail: format!("got odd length {}", hex.len()),
        });
    }
    hex.as_bytes().chunks_exact(2).enumerate().map(|(i, pair)| {
        let digit = |b: u8| (b as char).to_digit(16);
        match (digit(pair[0]), digit(pair[1])) {
            (Some(hi), Some(lo)) => Ok((hi * 16 + lo) as u8),
            _ => Err(WireError::TypeMismatch {
                field: field.to_owned(),
                expected: "hex byte string".into(),
                detail: format!("invalid hex pair at byte {}", 2 * i),
            }),
        }
    }).collect()
}

fn b64_std_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn parse_base64(field: &str, input: &str) -> Result<Vec<u8>, WireError> {
    let err = |msg: &str| WireError::TypeMismatch {
        field: field.to_owned(),
        expected: "base64 byte string after `base64:`".into(),
        detail: msg.to_owned(),
    };
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() % 4 != 0 {
        return Err(err("base64 length must be a multiple of 4"));
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let a = b64_std_val(chunk[0]).ok_or_else(|| err("invalid base64 character"))?;
        let b = b64_std_val(chunk[1]).ok_or_else(|| err("invalid base64 character"))?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' || (b & 0x0f) != 0 {
                return Err(err("invalid base64 padding"));
            }
            out.push((a << 2) | (b >> 4));
        } else if chunk[3] == b'=' {
            if !is_last {
                return Err(err("invalid base64 padding"));
            }
            let c = b64_std_val(chunk[2]).ok_or_else(|| err("invalid base64 character"))?;
            if (c & 0x03) != 0 {
                return Err(err("invalid base64 padding"));
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = b64_std_val(chunk[2]).ok_or_else(|| err("invalid base64 character"))?;
            let d = b64_std_val(chunk[3]).ok_or_else(|| err("invalid base64 character"))?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }
    Ok(out)
}

fn parse_bytes(field: &str, value: &Value) -> Result<Scalar, WireError> {
    let Some(s) = value.as_str() else {
        return Err(WireError::TypeMismatch {
            field: field.to_owned(),
            expected: "hex string, or `base64:` and a base64 string".into(),
            detail: format!("got {value}"),
        });
    };
    // Bare text is hex, as a returned row writes it. Text that is both valid hex and valid
    // base64 spells different bytes in each, so base64 is read only when the prefix asks.
    let bytes = match s.strip_prefix("base64:") {
        Some(b64) => parse_base64(field, b64)?,
        None => parse_hex(field, s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s))?,
    };
    Ok(Scalar::Bytes(bytes))
}

fn parse_two_digits(bytes: &[u8]) -> Option<u32> {
    if bytes.len() != 2 || !bytes[0].is_ascii_digit() || !bytes[1].is_ascii_digit() {
        return None;
    }
    Some(u32::from(bytes[0] - b'0') * 10 + u32::from(bytes[1] - b'0'))
}

fn parse_iso_date_str(field: &str, s: &str) -> Result<Date, WireError> {
    let syntax_err = || WireError::TypeMismatch {
        field: field.to_owned(),
        expected: "ISO-8601 date (YYYY-MM-DD)".into(),
        detail: format!("got `{s}`"),
    };
    let range_err = || WireError::ValueOutOfRange {
        field: field.to_owned(),
        detail: format!("invalid calendar date `{s}`"),
    };
    // A year outside 0000 to 9999 carries a sign and more digits, as a returned day does.
    let (neg, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let bytes = rest.as_bytes();
    let Some(year_len) = bytes.len().checked_sub(6).filter(|&len| len >= 4) else {
        return Err(syntax_err());
    };
    if bytes[year_len] != b'-' || bytes[year_len + 3] != b'-' || !bytes[..year_len].iter().all(u8::is_ascii_digit) {
        return Err(syntax_err());
    }
    let month = parse_two_digits(&bytes[year_len + 1..year_len + 3]).ok_or_else(syntax_err)?;
    let day = parse_two_digits(&bytes[year_len + 4..]).ok_or_else(syntax_err)?;
    let y_abs: i32 = rest[..year_len].parse().map_err(|_| range_err())?;
    let year = if neg { -y_abs } else { y_abs };

    Date::from_ymd(year, month, day).ok_or_else(range_err)
}

fn parse_rfc3339_str(field: &str, s: &str) -> Result<Timestamp, WireError> {
    let syntax_err = || WireError::TypeMismatch {
        field: field.to_owned(),
        expected: "RFC3339 timestamp or integer microseconds".into(),
        detail: format!("got `{s}`"),
    };
    let sep = s.find(['T', 't']).ok_or_else(syntax_err)?;
    let date = parse_iso_date_str(field, &s[..sep])?;
    let time_and_tz = &s[sep + 1..];
    let bytes = time_and_tz.as_bytes();
    if bytes.len() < 9 || bytes[2] != b':' || bytes[5] != b':' {
        return Err(syntax_err());
    }
    let hour = parse_two_digits(&bytes[0..2]).ok_or_else(syntax_err)?;
    let minute = parse_two_digits(&bytes[3..5]).ok_or_else(syntax_err)?;
    let second = parse_two_digits(&bytes[6..8]).ok_or_else(syntax_err)?;
    if hour > 23 || minute > 59 || second > 59 {
        return Err(WireError::ValueOutOfRange {
            field: field.to_owned(),
            detail: format!("invalid time-of-day in `{s}`"),
        });
    }

    let mut pos = 8usize;
    let mut frac_micros = 0i64;
    if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        let frac_start = pos;
        while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        let frac = &bytes[frac_start..pos];
        if frac.is_empty() {
            return Err(syntax_err());
        }
        if frac.len() > 6 && frac[6..].iter().any(|&b| b != b'0') {
            return Err(WireError::ValueOutOfRange {
                field: field.to_owned(),
                detail: format!("timestamp `{s}` is finer than microsecond resolution"),
            });
        }
        let mut mul = 100_000i64;
        for &d in frac.iter().take(6) {
            frac_micros += i64::from(d - b'0') * mul;
            mul /= 10;
        }
    }

    let tz = &bytes[pos..];
    let offset_secs: i64 = match tz {
        [b'Z'] | [b'z'] => 0,
        [sign @ (b'+' | b'-'), h0, h1, b':', m0, m1] => {
            let off_h = parse_two_digits(&[*h0, *h1]).ok_or_else(syntax_err)?;
            let off_m = parse_two_digits(&[*m0, *m1]).ok_or_else(syntax_err)?;
            if off_h > 23 || off_m > 59 {
                return Err(WireError::ValueOutOfRange {
                    field: field.to_owned(),
                    detail: format!("invalid timezone offset in `{s}`"),
                });
            }
            let secs = i64::from(off_h) * 3600 + i64::from(off_m) * 60;
            if *sign == b'-' {
                -secs
            } else {
                secs
            }
        }
        _ => return Err(syntax_err()),
    };

    let day_micros = date.start().micros();
    let tod_secs = i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second);
    let total = day_micros
        .checked_add(tod_secs * 1_000_000)
        .and_then(|v| v.checked_add(frac_micros))
        .and_then(|v| v.checked_sub(offset_secs * 1_000_000))
        .ok_or_else(|| WireError::ValueOutOfRange {
            field: field.to_owned(),
            detail: format!("timestamp `{s}` overflows 64-bit microseconds"),
        })?;
    Ok(Timestamp::from_micros(total))
}

fn parse_timestamp(field: &str, col: &ColumnDef, value: &Value) -> Result<Scalar, WireError> {
    let us = match value {
        Value::String(s) => parse_rfc3339_str(field, s)?.micros(),
        Value::Number(num) => {
            if let Some(us) = num.as_i64() {
                us
            } else if num.is_u64() {
                return Err(WireError::ValueOutOfRange {
                    field: field.to_owned(),
                    detail: format!("{num} overflows signed 64-bit timestamp microseconds"),
                });
            } else {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "RFC3339 timestamp or integer microseconds".into(),
                    detail: format!("got non-integer number {num}"),
                });
            }
        }
        other => {
            return Err(WireError::TypeMismatch {
                field: field.to_owned(),
                expected: "RFC3339 timestamp or integer microseconds".into(),
                detail: format!("got {other}"),
            });
        }
    };
    if let ScalarDomain::Timestamp { min, max } = col.domain {
        if us < min || us > max {
            return Err(WireError::ValueOutOfRange {
                field: field.to_owned(),
                detail: format!("{us} is outside [{min}, {max}]"),
            });
        }
    }
    Ok(Scalar::Timestamp(us))
}

/// Whether `text` is written as a decimal number, whatever its magnitude or scale.
fn is_decimal_numeral(text: &str) -> bool {
    let text = text.trim();
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (coefficient, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((coefficient, exponent)) => (coefficient, Some(exponent)),
        None => (unsigned, None),
    };
    let (whole, fraction) = coefficient.split_once('.').unwrap_or((coefficient, ""));
    !(whole.is_empty() && fraction.is_empty())
        && digits(whole)
        && digits(fraction)
        && exponent.is_none_or(|e| {
            let e = e.strip_prefix(['+', '-']).unwrap_or(e);
            !e.is_empty() && digits(e)
        })
}

fn parse_decimal(field: &str, value: &Value) -> Result<Scalar, WireError> {
    let text = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return Ok(Scalar::Decimal(Decimal::from_i64(i)));
            }
            if let Some(u) = n.as_u64() {
                return Decimal::try_new(i128::from(u), 0)
                    .map(Scalar::Decimal)
                    .ok_or_else(|| WireError::ValueOutOfRange {
                        field: field.to_owned(),
                        detail: format!("{u} exceeds Decimal 96-bit mantissa"),
                    });
            }
            n.to_string()
        }
        other => {
            return Err(WireError::TypeMismatch {
                field: field.to_owned(),
                expected: "decimal string or number".into(),
                detail: format!("got {other}"),
            });
        }
    };
    match Decimal::from_str(&text) {
        Ok(d) => Ok(Scalar::Decimal(d)),
        Err(err) => {
            // The reason quotes the literal, so the literal must not classify itself.
            if is_decimal_numeral(&text) {
                Err(WireError::ValueOutOfRange {
                    field: field.to_owned(),
                    detail: err.0,
                })
            } else {
                Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "decimal string".into(),
                    detail: err.0,
                })
            }
        }
    }
}

fn parse_non_null_scalar(field: &str, col: &ColumnDef, value: &Value) -> Result<Scalar, WireError> {
    match col.ty {
        ColType::I64 => parse_signed_int(field, col, value),
        ColType::U64 => parse_unsigned_int(field, col, value),
        ColType::F64 => parse_f64(field, col, value),
        ColType::Bool => value
            .as_bool()
            .map(Scalar::Bool)
            .ok_or_else(|| WireError::TypeMismatch {
                field: field.to_owned(),
                expected: "boolean".into(),
                detail: format!("got {value}"),
            }),
        ColType::Text => {
            let Some(s) = value.as_str() else {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "string".into(),
                    detail: format!("got {value}"),
                });
            };
            if matches!(col.domain, ScalarDomain::Char) && s.chars().count() != 1 {
                return Err(WireError::ValueOutOfRange {
                    field: field.to_owned(),
                    detail: format!("char column requires a single Unicode scalar value, got `{s}`"),
                });
            }
            Ok(Scalar::Str(s.to_owned()))
        }
        ColType::Bytes => parse_bytes(field, value),
        ColType::Date => {
            let Some(s) = value.as_str() else {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "ISO-8601 date string".into(),
                    detail: format!("got {value}"),
                });
            };
            let days = parse_iso_date_str(field, s)?.days();
            if let ScalarDomain::Date { min, max } = col.domain {
                if days < min || days > max {
                    return Err(WireError::ValueOutOfRange {
                        field: field.to_owned(),
                        detail: format!("date `{s}` is outside column domain"),
                    });
                }
            }
            Ok(Scalar::Date(days))
        }
        ColType::Timestamp => parse_timestamp(field, col, value),
        ColType::Uuid => {
            let Some(s) = value.as_str() else {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "UUID string".into(),
                    detail: format!("got {value}"),
                });
            };
            let uuid = Uuid::parse_str(s).ok_or_else(|| WireError::TypeMismatch {
                field: field.to_owned(),
                expected: "UUID string".into(),
                detail: format!("invalid UUID `{s}`"),
            })?;
            Ok(Scalar::Uuid(uuid.as_u128()))
        }
        ColType::Decimal => parse_decimal(field, value),
        ColType::Sym => {
            let variants = col.variants.unwrap_or(&[]);
            let Some(name) = value.as_str() else {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: format!("enum variant ({})", variants.join(" | ")),
                    detail: format!("got {value}"),
                });
            };
            let ord = variants
                .iter()
                .position(|v| *v == name)
                .ok_or_else(|| WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: format!("enum variant ({})", variants.join(" | ")),
                    detail: format!("unknown variant `{name}`"),
                })?;
            Ok(Scalar::Sym(SymVal {
                ord: ord as u16,
                variants,
            }))
        }
        other => Err(WireError::TypeMismatch {
            field: field.to_owned(),
            expected: format!("{other:?}"),
            detail: "unsupported column type".into(),
        }),
    }
}

// ============================================================================
// Filter, Sort, Window & Plan Compilation
// ============================================================================

/// `list_values` counts the `in` values of the whole filter so far.
fn compile_predicate<'id, T: Queryable>(
    arena: &mut PredicateBuilder<'id>,
    grants: Option<&Columns<'_, T>>,
    list_values: &mut usize,
    field: &str,
    op: WireOp,
    value: Option<&Value>,
) -> Result<PredicateExpr<'id>, WireError> {
    let (fid, col) = resolve_column(grants, field, ColumnUsage::Filter)?;

    let field_expr = arena.intern(ExprNode::Field(fid));

    match op {
        WireOp::IsNull | WireOp::IsNotNull => {
            if let Some(v) = value {
                if !v.is_null() {
                    return Err(WireError::TypeMismatch {
                        field: field.to_owned(),
                        expected: "null or omitted value".into(),
                        detail: format!("`{}` does not accept {v}", op.as_str()),
                    });
                }
            }
            Ok(arena.intern(if op == WireOp::IsNull {
                ExprNode::IsNull(field_expr)
            } else {
                ExprNode::IsNotNull(field_expr)
            }))
        }
        WireOp::Eq | WireOp::Ne => {
            let v = value.ok_or_else(|| WireError::TypeMismatch {
                field: field.to_owned(),
                expected: "comparison value".into(),
                detail: format!("missing `value` for `{}`", op.as_str()),
            })?;
            if v.is_null() {
                if !col.nullable {
                    return Err(WireError::TypeMismatch {
                        field: field.to_owned(),
                        expected: "non-null value".into(),
                        detail: "cannot compare non-nullable column to null".into(),
                    });
                }
                return Ok(arena.intern(if op == WireOp::Eq {
                    ExprNode::IsNull(field_expr)
                } else {
                    ExprNode::IsNotNull(field_expr)
                }));
            }
            let scalar = parse_non_null_scalar(field, col, v)?;
            Ok(arena.compare_literal(if op == WireOp::Ne { CmpOp::Ne } else { CmpOp::Eq }, field_expr, scalar))
        }
        WireOp::Lt | WireOp::Le | WireOp::Gt | WireOp::Ge => {
            if col.ty == ColType::Bool {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "ordered column".into(),
                    detail: format!(
                        "operator `{}` is not supported on unordered columns",
                        op.as_str()
                    ),
                });
            }
            let v = value.ok_or_else(|| WireError::TypeMismatch {
                field: field.to_owned(),
                expected: "comparison value".into(),
                detail: format!("missing `value` for `{}`", op.as_str()),
            })?;
            if v.is_null() {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "non-null value".into(),
                    detail: format!("operator `{}` requires a non-null operand", op.as_str()),
                });
            }
            let scalar = parse_non_null_scalar(field, col, v)?;
            let cmp_op = match op {
                WireOp::Lt => CmpOp::Lt,
                WireOp::Le => CmpOp::Le,
                WireOp::Gt => CmpOp::Gt,
                WireOp::Ge => CmpOp::Ge,
                _ => unreachable!(),
            };
            Ok(arena.compare_literal(cmp_op, field_expr, scalar))
        }
        WireOp::In => {
            let v = value.ok_or_else(|| WireError::TypeMismatch {
                field: field.to_owned(),
                expected: "array".into(),
                detail: "missing `value` for `in`".into(),
            })?;
            let Some(arr) = v.as_array() else {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "array".into(),
                    detail: format!("got {v}"),
                });
            };
            *list_values = list_values.saturating_add(arr.len());
            if *list_values > MAX_IN_VALUES {
                return Err(WireError::TooManyListValues {
                    field: field.to_owned(),
                    max: MAX_IN_VALUES,
                });
            }
            let mut scalars = Vec::with_capacity(arr.len());
            for item in arr {
                if item.is_null() {
                    return Err(WireError::TypeMismatch {
                        field: field.to_owned(),
                        expected: "non-null list element".into(),
                        detail: "null elements are not allowed in `in` lists; use `is_null`"
                            .into(),
                    });
                }
                scalars.push(parse_non_null_scalar(field, col, item)?);
            }
            let pid = arena.alloc_param_id(Scalar::List(scalars));
            Ok(arena.intern(ExprNode::InSet(field_expr, pid)))
        }
        WireOp::Contains
        | WireOp::StartsWith
        | WireOp::EndsWith
        | WireOp::Icontains
        | WireOp::Ieq => {
            if col.ty != ColType::Text || matches!(col.domain, ScalarDomain::Char) {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "text column".into(),
                    detail: format!("operator `{}` requires a string column", op.as_str()),
                });
            }
            let v = value.ok_or_else(|| WireError::TypeMismatch {
                field: field.to_owned(),
                expected: "string".into(),
                detail: format!("missing `value` for `{}`", op.as_str()),
            })?;
            let Some(text) = v.as_str() else {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "string".into(),
                    detail: format!("got {v}"),
                });
            };
            Ok(match op {
                WireOp::Contains => {
                    let pid = arena.alloc_param_id(Scalar::Str(text.to_owned()));
                    arena.intern(ExprNode::Contains(field_expr, pid))
                }
                WireOp::StartsWith => {
                    let pid = arena.alloc_param_id(Scalar::Str(text.to_owned()));
                    arena.intern(ExprNode::StartsWith(field_expr, pid))
                }
                WireOp::EndsWith => {
                    let pid = arena.alloc_param_id(Scalar::Str(text.to_owned()));
                    arena.intern(ExprNode::EndsWith(field_expr, pid))
                }
                WireOp::Icontains => arena.icontains(field_expr, text),
                WireOp::Ieq => arena.ieq(field_expr, text),
                _ => unreachable!(),
            })
        }
    }
}

fn compile_filter_node<'id, T: Queryable>(
    arena: &mut PredicateBuilder<'id>,
    grants: Option<&Columns<'_, T>>,
    list_values: &mut usize,
    node: &WireFilter,
) -> Result<PredicateExpr<'id>, WireError> {
    match node {
        WireFilter::And { and } => {
            if and.is_empty() {
                return Ok(arena.intern(ExprNode::ConstBool(true)));
            }
            let mut acc = compile_filter_node(arena, grants, list_values, &and[0])?;
            for child in &and[1..] {
                let rhs = compile_filter_node(arena, grants, list_values, child)?;
                acc = arena.mk_and(acc, rhs);
            }
            Ok(acc)
        }
        WireFilter::Or { or } => {
            if or.is_empty() {
                return Ok(arena.intern(ExprNode::ConstBool(false)));
            }
            let mut acc = compile_filter_node(arena, grants, list_values, &or[0])?;
            for child in &or[1..] {
                let rhs = compile_filter_node(arena, grants, list_values, child)?;
                acc = arena.mk_or(acc, rhs);
            }
            Ok(acc)
        }
        WireFilter::Not { not } => {
            let inner = compile_filter_node(arena, grants, list_values, not)?;
            Ok(arena.mk_negated(inner))
        }
        WireFilter::Predicate { field, op, value } => {
            compile_predicate(arena, grants, list_values, field, *op, value.as_ref())
        }
    }
}

/// The row limit of a request. One that names no `take` receives the default, so every
/// request has a limit and none exceeds `max_take`.
fn resolve_take(requested: Option<usize>, limits: WireLimits) -> Result<usize, WireError> {
    match requested {
        Some(n) if n > limits.max_take => Err(WireError::TakeExceedsLimit {
            requested: n,
            max: limits.max_take,
        }),
        Some(n) => Ok(n),
        None => Ok(limits.default_take.min(limits.max_take)),
    }
}

fn resolve_sort_specs<T: Queryable>(
    order_by: &[WireSort],
    grants: Option<&Columns<'_, T>>,
) -> Result<Vec<(FieldId, SortDir)>, WireError> {
    // A field sorts once, so a request has at most one key per column.
    let mut specs: Vec<(FieldId, SortDir)> = Vec::new();
    for item in order_by {
        let (fid, _) = resolve_column(grants, &item.field, ColumnUsage::Sort)?;
        if specs.iter().any(|(seen, _)| *seen == fid) {
            return Err(WireError::DuplicateSort(item.field.clone()));
        }
        specs.push((fid, SortDir::from(item.dir)));
    }
    Ok(specs)
}

fn map_seek_error<E: fmt::Display>(err: SeekError<E>) -> WireError {
    match err {
        SeekError::ZeroLimit => WireError::InvalidCursor("seek limit must be greater than zero".into()),
        SeekError::RequiresOrderBy => {
            WireError::InvalidCursor("cursor pagination requires non-empty order_by".into())
        }
        SeekError::RequiresUniqueSortKey => {
            WireError::InvalidCursor("cursor pagination requires a unique sort key".into())
        }
        SeekError::WindowBeforeSeek => {
            WireError::InvalidCursor("skip/take cannot precede cursor pagination".into())
        }
        SeekError::InvalidCursor(reason) => WireError::InvalidCursor(reason),
        SeekError::Source(e) => WireError::InvalidCursor(e.to_string()),
        other => WireError::InvalidCursor(other.to_string()),
    }
}

fn compile_user_filter<T: Queryable>(
    wire: &WireQuery,
    grants: Option<&Columns<'_, T>>,
) -> Result<Filter<T>, WireError> {
    let Some(ref root) = wire.filter else {
        return Ok(Filter::empty());
    };
    let mut list_values = 0;
    Filter::try_build(|arena| compile_filter_node(arena, grants, &mut list_values, root))
}

impl From<PlanAlgebraError> for WireError {
    fn from(error: PlanAlgebraError) -> Self {
        match error {
            PlanAlgebraError::Capture(cap) => Self::ValueOutOfRange {
                field: "<filter>".into(),
                detail: cap.to_string(),
            },
            other => Self::TypeMismatch {
                field: "<filter>".into(),
                expected: "boolean predicate".into(),
                detail: other.to_string(),
            },
        }
    }
}

/// A row is a JSON object keyed by field name, so each name appears at most once.
/// An implicit selection is every column the bound source lets the caller project.
fn resolve_projection<T: Queryable>(
    select: Option<&[String]>,
    grants: Option<&Columns<'_, T>>,
    bound: Option<&Columns<'_, T>>,
) -> Result<(Vec<FieldId>, Vec<&'static ColumnDef>), WireError> {
    let schema = T::schema();
    match select {
        Some(fields) => {
            if fields.is_empty() {
                return Err(WireError::EmptyProjection);
            }
            let mut ids = Vec::with_capacity(fields.len());
            let mut cols = Vec::with_capacity(fields.len());
            for name in fields {
                let (fid, col) = resolve_column(grants, name, ColumnUsage::Project)?;
                if ids.contains(&fid) {
                    return Err(WireError::DuplicateProjection(name.clone()));
                }
                ids.push(fid);
                cols.push(col);
            }
            Ok((ids, cols))
        }
        None => {
            let mut ids = Vec::new();
            let mut cols = Vec::new();
            for (idx, col) in schema.columns.iter().enumerate() {
                if bound.is_none_or(|grants| grants.allows(col, ColumnUsage::Project)) {
                    ids.push(FieldId(idx as u16));
                    cols.push(col);
                }
            }
            if ids.is_empty() {
                return Err(WireError::EmptyProjection);
            }
            Ok((ids, cols))
        }
    }
}

type Checked<'g, S> = Restricted<'g, <S as IntoRestricted>::Base>;
type RowOp = AllOp<ScalarRow, Projected>;
type PageOp = SeekOp<ScalarRow>;

/// Bound execution keeps the result and the exact presentation rules together.
#[must_use = "a BoundSelection does nothing unless `.await`ed or `.run()` is called"]
pub struct BoundSelection<'g, S: LinqSource, K> {
    exec: linqr::Exec<Restricted<'g, S>, Question<S::Entity, K>>,
    columns: Vec<&'static ColumnDef>,
    presenter: Columns<'g, S::Entity>,
    nested: bool,
}

impl<'g, S: LinqSource, K> BoundSelection<'g, S, K> {
    pub fn columns(&self) -> &[&'static ColumnDef] {
        &self.columns
    }

    /// Return nested objects for fields with a multi-part path.
    pub fn nested(mut self) -> Self {
        self.nested = true;
        self
    }
}

fn encode<T: Queryable>(
    columns: &[&ColumnDef],
    presenter: &Columns<'_, T>,
    nested: bool,
    rows: &[ScalarRow],
) -> Vec<Value> {
    let veil = presenter.projected();
    let encode_row = if nested {
        scalar_row_to_nested_json
    } else {
        scalar_row_to_json
    };
    rows.iter()
        .map(|row| encode_row(columns, row, Some(&veil)))
        .collect()
}

#[doc(hidden)]
pub struct BoundSelectionFuture<'g, T: Queryable, Fut, Raw, Out> {
    fut: Fut,
    columns: Vec<&'static ColumnDef>,
    presenter: Columns<'g, T>,
    nested: bool,
    finish: fn(&[&ColumnDef], &Columns<'_, T>, bool, Raw) -> Out,
}

impl<'g, T: Queryable, Fut, Raw, Out, E> std::future::Future
    for BoundSelectionFuture<'g, T, Fut, Raw, Out>
where
    Fut: std::future::Future<Output = Result<Raw, E>> + Unpin,
{
    type Output = Result<Out, E>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.get_mut();
        std::pin::Pin::new(&mut this.fut)
            .poll(cx)
            .map_ok(|raw| (this.finish)(&this.columns, &this.presenter, this.nested, raw))
    }
}

macro_rules! bound_output {
    ($op:ty, $rows:ty, $output:ty, |$value:ident, $format:ident| $body:expr) => {
        impl<'g, S: LinqSource> BoundSelection<'g, S, $op> {
            fn finish_output(
                columns: &[&ColumnDef],
                presenter: &Columns<'_, S::Entity>,
                nested: bool,
                $value: $rows,
            ) -> $output {
                let $format = |rows: &[ScalarRow]| encode(columns, presenter, nested, rows);
                $body
            }

            pub fn run<E>(self) -> Result<$output, E>
            where
                Question<S::Entity, $op>: ExecSync<Restricted<'g, S>, Output = $rows, Error = E>,
            {
                let rows = self.exec.run()?;
                Ok(Self::finish_output(
                    &self.columns,
                    &self.presenter,
                    self.nested,
                    rows,
                ))
            }
        }

        impl<'g, S: LinqSource> std::future::IntoFuture for BoundSelection<'g, S, $op>
        where
            Question<S::Entity, $op>: ExecAsync<Restricted<'g, S>, Output = $rows>,
        {
            type Output = Result<
                $output,
                <Question<S::Entity, $op> as ExecAsync<Restricted<'g, S>>>::Error,
            >;
            type IntoFuture = BoundSelectionFuture<
                'g,
                S::Entity,
                <linqr::Exec<Restricted<'g, S>, Question<S::Entity, $op>> as std::future::IntoFuture>::IntoFuture,
                $rows,
                $output,
            >;

            fn into_future(self) -> Self::IntoFuture {
                BoundSelectionFuture {
                    fut: std::future::IntoFuture::into_future(self.exec),
                    columns: self.columns,
                    presenter: self.presenter,
                    nested: self.nested,
                    finish: Self::finish_output,
                }
            }
        }
    };
}

bound_output!(RowOp, Vec<ScalarRow>, Vec<Value>, |rows, format| format(&rows));
bound_output!(PageOp, SeekPage<ScalarRow>, WireSeekPage, |page, format| WireSeekPage {
    items: format(&page.items),
    next_cursor: page.next_cursor.map(Cursor::into_string),
    has_more: page.has_more,
});

/// A compiled caller operation together with its sealed source restriction.
/// Binding combines the caller permit with the base source restrictions.
pub struct Compiled<T: Queryable, Op> {
    operation: Op,
    permit: Option<Permit<T>>,
}

impl<T: Queryable, Op> Compiled<T, Op> {
    fn new(operation: Op, permit: Option<&Permit<T>>) -> Self {
        Self {
            operation,
            permit: permit.cloned(),
        }
    }
}

fn restrict<'g, S: IntoRestricted + 'g>(
    source: S,
    permit: Option<&Permit<S::Entity>>,
) -> Checked<'g, S> {
    let checked = source.into_restricted();
    match permit {
        Some(p) => checked.permit(p),
        None => checked,
    }
}

/// An ordinary window or a complete keyset question, including deferred errors.
pub enum Window<T: Queryable, Out = T, M = linqr::ir::WholeRow> {
    Rows(Plan<T, Out, M>),
    Page(Question<T, SeekOp<Out>>),
}

impl<T: Queryable, Out, M> Window<T, Out, M> {
    fn plan(&self) -> &linqr::ir::LogicalPlan<T> {
        match self {
            Self::Rows(plan) => plan,
            Self::Page(page) => page.plan(),
        }
    }

    fn bind<S: LinqSource<Entity = T>>(
        &self, source: &Restricted<'_, S>,
        window: impl FnOnce(linqr::seek::PreparedSeek<T, Out>) -> Plan<T, Out, M>,
    ) -> Result<Plan<T, Out, M>, WireError> {
        match self {
            Self::Rows(plan) => Ok(plan.clone()),
            Self::Page(page) => match page.clone().into_prepared_seek() {
                Ok(prepared) => Ok(window(prepared)),
                Err(error) => {
                    source.validate_rows(page.plan()).map_err(WireError::AccessDenied)?;
                    Err(map_seek_error(error))
                }
            },
        }
    }
}

impl<T: Queryable> Compiled<T, Window<T>> {
    pub fn bind<'g, S: IntoRestricted<Entity = T> + 'g>(
        &self, source: S,
    ) -> Result<linqr::Query<Checked<'g, S>, T, linqr::ir::WholeRow>, WireError> {
        let source = restrict(source, self.permit.as_ref());
        let plan = self.operation.bind(&source, |p| p.into_windowed_plan())?;
        Ok(source.apply(&plan))
    }

    pub fn plan(&self) -> &linqr::ir::LogicalPlan<T> {
        self.operation.plan()
    }
}

impl<T: Queryable> Compiled<T, Filter<T>> {
    pub fn bind<'g, S: IntoRestricted<Entity = T> + 'g>(
        &self, source: S,
    ) -> linqr::Query<Checked<'g, S>, T, linqr::ir::Predicate> {
        restrict(source, self.permit.as_ref()).apply(&self.operation)
    }

    pub fn plan(&self) -> &linqr::ir::LogicalPlan<T> {
        &self.operation
    }

    pub fn matches(&self, row: &T) -> Result<bool, GuardedError<linqr::EvalError>> {
        match &self.permit {
            Some(p) => p.matches(&self.operation, row),
            None => self
                .operation
                .matches(row)
                .map_err(GuardedError::Source),
        }
    }
}

struct PageRequest {
    after: Option<Cursor>,
    limit: usize,
}

impl PageRequest {
    fn question<T: Queryable, Out: FromRow, M>(&self, plan: Plan<T, Out, M>) -> Question<T, SeekOp<Out>> {
        plan.seek_after(self.after.as_ref(), self.limit)
    }
}

/// Rebuild only implicit selections narrowed by a source.
pub struct Selection<T: Queryable, K> {
    intent: K,
    columns: Vec<&'static ColumnDef>,
    implicit: Option<(Plan<T>, Option<PageRequest>)>,
    permit: Option<Permit<T>>,
}

type ScalarWindow<T> = Window<T, ScalarRow, Projected>;

fn project<T: Queryable>(
    plan: Plan<T>,
    ids: &[FieldId],
) -> Result<Plan<T, ScalarRow, Projected>, WireError> {
    plan.select_fields(ids).map_err(|_| WireError::EmptyProjection)
}

fn window<T: Queryable, O: FromRow, M>(plan: Plan<T, O, M>, page: Option<&PageRequest>) -> Window<T, O, M> {
    match page {
        Some(page) => Window::Page(page.question(plan)),
        None => Window::Rows(plan),
    }
}

impl<T: Queryable, K> Selection<T, K> {
    fn request<'g, S: IntoRestricted<Entity = T> + 'g, Op>(
        &self,
        source: S,
        rebuild: impl FnOnce(Plan<T, ScalarRow, Projected>, Option<&PageRequest>) -> K,
        finish: impl FnOnce(&K, &Checked<'g, S>) -> Result<Question<T, Op>, WireError>,
    ) -> Result<BoundSelection<'g, S::Base, Op>, WireError> {
        let source = restrict(source, self.permit.as_ref());
        let presenter = source.columns().clone();
        let rebuilt;
        let (columns, intent) = match &self.implicit {
            Some((plan, page)) => {
                let (ids, columns) = resolve_projection::<T>(None, None, Some(&presenter))?;
                if columns.len() == self.columns.len() {
                    (columns, &self.intent)
                } else {
                    rebuilt = rebuild(project(plan.clone(), &ids)?, page.as_ref());
                    (columns, &rebuilt)
                }
            }
            None => (self.columns.clone(), &self.intent),
        };
        let question = finish(intent, &source)?;
        Ok(BoundSelection {
            columns, presenter, nested: false, exec: linqr::Exec::new(source, question),
        })
    }
}

impl<T: Queryable> Selection<T, ScalarWindow<T>> {
    pub fn plan(&self) -> &linqr::ir::LogicalPlan<T> { self.intent.plan() }

    pub fn bind<'g, S: IntoRestricted<Entity = T> + 'g>(
        &self, source: S,
    ) -> Result<BoundSelection<'g, S::Base, RowOp>, WireError> {
        self.request(source, window, |intent, source| {
            Ok(intent.bind(source, |p| p.into_projected_window())?.all())
        })
    }
}

impl<T: Queryable> Selection<T, Question<T, PageOp>> {
    pub fn plan(&self) -> &linqr::ir::LogicalPlan<T> { self.intent.plan() }

    pub fn bind<'g, S: IntoRestricted<Entity = T> + 'g>(
        &self, source: S,
    ) -> Result<BoundSelection<'g, S::Base, PageOp>, WireError> {
        self.request(source, |plan, page| page.expect("page selection").question(plan),
            |question, _| Ok(question.clone()))
    }
}

impl WireQuery {
    fn ordered<T: Queryable>(&self, grants: Option<&Columns<'_, T>>) -> Result<Plan<T>, WireError> {
        let filter = compile_user_filter(self, grants)?;
        let order = resolve_sort_specs(&self.order_by, grants)?;
        let plan = filter.into_plan();
        Ok(if order.is_empty() { plan } else { plan.order_by(|_| Q(order.as_slice())) })
    }

    fn page(&self, limits: WireLimits) -> Result<PageRequest, WireError> {
        if self.skip.is_some() {
            return Err(WireError::InvalidCursor(
                "skip cannot be combined with cursor pagination".into(),
            ));
        }
        let limit = resolve_take(self.take, limits)?;
        let cursor = self
            .cursor
            .as_deref()
            .map(|raw| Cursor::from_str(raw).expect("Cursor::from_str is infallible"));
        Ok(PageRequest {
            after: cursor,
            limit,
        })
    }

    fn window<T: Queryable>(
        &self,
        plan: Plan<T>,
        limits: WireLimits,
    ) -> Result<Plan<T>, WireError> {
        Ok(plan
            .skip_opt(self.skip)
            .take(resolve_take(self.take, limits)?))
    }

    /// Compile a predicate with its mandatory restriction sealed outside the predicate.
    pub fn compile_filter<T: Queryable>(
        &self,
        permit: Option<&Permit<T>>,
    ) -> Result<Compiled<T, Filter<T>>, WireError> {
        Ok(Compiled::new(compile_user_filter(self, permit.map(Permit::presenter))?, permit))
    }

    fn base<T: Queryable>(
        &self, grants: Option<&Columns<'_, T>>, limits: WireLimits,
    ) -> Result<(Plan<T>, Option<PageRequest>), WireError> {
        let plan = self.ordered(grants)?;
        if self.cursor.is_some() {
            Ok((plan, Some(self.page(limits)?)))
        } else {
            Ok((self.window(plan, limits)?, None))
        }
    }

    /// Compile a restricted, reusable whole-row query.
    pub fn compile_whole_plan<T: Queryable>(
        &self, permit: Option<&Permit<T>>, limits: WireLimits,
    ) -> Result<Compiled<T, Window<T>>, WireError> {
        let (base, page) = self.base(permit.map(Permit::presenter), limits)?;
        Ok(Compiled::new(window(base, page.as_ref()), permit))
    }

    /// Compile the caller's selection. Binding determines the final visible columns.
    ///
    /// Only `permit` is asked here. A grant that a source carries is asked at binding, after
    /// the operands have been read. The `execute_*` methods ask both before any operand.
    pub fn compile_scalar_plan<T: Queryable>(
        &self, permit: Option<&Permit<T>>, limits: WireLimits,
    ) -> Result<Selection<T, ScalarWindow<T>>, WireError> {
        self.scalar_plan(permit.map(Permit::presenter), permit, limits)
    }

    /// `grants` are asked about every field the request names before its operand is read.
    fn scalar_plan<T: Queryable>(
        &self, grants: Option<&Columns<'_, T>>, permit: Option<&Permit<T>>, limits: WireLimits,
    ) -> Result<Selection<T, ScalarWindow<T>>, WireError> {
        let (base, page) = self.base(grants, limits)?;
        let (ids, columns) = resolve_projection(self.select.as_deref(), grants, None)?;
        let intent = window(project(base.clone(), &ids)?, page.as_ref());
        Ok(Selection {
            intent, columns, implicit: self.select.is_none().then_some((base, page)), permit: permit.cloned(),
        })
    }

    /// Prepare a keyset page, keeping the implicit key demand through binding.
    pub fn compile_seek_plan<T: Queryable>(
        &self, permit: Option<&Permit<T>>, limits: WireLimits,
    ) -> Result<Selection<T, Question<T, PageOp>>, WireError> {
        self.seek_plan(permit.map(Permit::presenter), permit, limits)
    }

    fn seek_plan<T: Queryable>(
        &self, grants: Option<&Columns<'_, T>>, permit: Option<&Permit<T>>, limits: WireLimits,
    ) -> Result<Selection<T, Question<T, PageOp>>, WireError> {
        let base = self.ordered(grants)?;
        let (ids, columns) = resolve_projection(self.select.as_deref(), grants, None)?;
        let page = self.page(limits)?;
        let intent = page.question(project(base.clone(), &ids)?);
        Ok(Selection {
            intent, columns, implicit: self.select.is_none().then_some((base, Some(page))), permit: permit.cloned(),
        })
    }

    /// Atomically compiles, authorizes (both [`Permit`] column usages and mandatory row scope),
    /// executes synchronously against `source`, and serializes veiled flat JSON row objects.
    ///
    /// Every `execute_*` method asks `permit` and the grants `source` carries about each field
    /// the request names before it reads that field's operand.
    pub fn execute_sync<'g, S>(
        &self,
        source: S,
        permit: Option<&Permit<S::Entity>>,
        limits: WireLimits,
    ) -> Result<
        Vec<Value>,
        WireExecError<
            <Question<S::Entity, AllOp<ScalarRow, Projected>> as ExecSync<Checked<'g, S>>>::Error,
        >,
    >
    where
        S: IntoRestricted + 'g,
        Question<S::Entity, AllOp<ScalarRow, Projected>>:
            ExecSync<Checked<'g, S>, Output = Vec<ScalarRow>>,
    {
        let source = restrict(source, permit);
        let selection = self.scalar_plan(Some(source.columns()), permit, limits)?;
        selection.bind(source)?.run().map_err(WireExecError::Source)
    }

    /// Atomically compiles, authorizes (both [`Permit`] column usages and mandatory row scope),
    /// executes asynchronously against `source`, and serializes veiled flat JSON row objects.
    pub async fn execute_async<'g, S>(
        &self,
        source: S,
        permit: Option<&Permit<S::Entity>>,
        limits: WireLimits,
    ) -> Result<
        Vec<Value>,
        WireExecError<
            <Question<S::Entity, AllOp<ScalarRow, Projected>> as ExecAsync<Checked<'g, S>>>::Error,
        >,
    >
    where
        S: IntoRestricted + 'g,
        Question<S::Entity, AllOp<ScalarRow, Projected>>:
            ExecAsync<Checked<'g, S>, Output = Vec<ScalarRow>>,
    {
        let source = restrict(source, permit);
        let selection = self.scalar_plan(Some(source.columns()), permit, limits)?;
        selection.bind(source)?.await.map_err(WireExecError::Source)
    }

    /// Atomically compiles, authorizes, executes synchronously against `source`, and serializes
    /// veiled nested JSON row objects following each column's structural `path`.
    pub fn execute_nested_sync<'g, S>(
        &self,
        source: S,
        permit: Option<&Permit<S::Entity>>,
        limits: WireLimits,
    ) -> Result<
        Vec<Value>,
        WireExecError<
            <Question<S::Entity, AllOp<ScalarRow, Projected>> as ExecSync<Checked<'g, S>>>::Error,
        >,
    >
    where
        S: IntoRestricted + 'g,
        Question<S::Entity, AllOp<ScalarRow, Projected>>:
            ExecSync<Checked<'g, S>, Output = Vec<ScalarRow>>,
    {
        let source = restrict(source, permit);
        let selection = self.scalar_plan(Some(source.columns()), permit, limits)?;
        selection.bind(source)?.nested().run().map_err(WireExecError::Source)
    }

    /// Atomically compiles, authorizes, executes asynchronously against `source`, and serializes
    /// veiled nested JSON row objects following each column's structural `path`.
    pub async fn execute_nested_async<'g, S>(
        &self,
        source: S,
        permit: Option<&Permit<S::Entity>>,
        limits: WireLimits,
    ) -> Result<
        Vec<Value>,
        WireExecError<
            <Question<S::Entity, AllOp<ScalarRow, Projected>> as ExecAsync<Checked<'g, S>>>::Error,
        >,
    >
    where
        S: IntoRestricted + 'g,
        Question<S::Entity, AllOp<ScalarRow, Projected>>:
            ExecAsync<Checked<'g, S>, Output = Vec<ScalarRow>>,
    {
        let source = restrict(source, permit);
        let selection = self.scalar_plan(Some(source.columns()), permit, limits)?;
        selection.bind(source)?.nested().await.map_err(WireExecError::Source)
    }

    /// Atomically compiles, authorizes, executes stateless keyset pagination synchronously against
    /// `source`, and returns a veiled [`WireSeekPage`].
    pub fn execute_seek_sync<'g, S>(
        &self,
        source: S,
        permit: Option<&Permit<S::Entity>>,
        limits: WireLimits,
    ) -> Result<
        WireSeekPage,
        WireExecError<<Question<S::Entity, SeekOp<ScalarRow>> as ExecSync<Checked<'g, S>>>::Error>,
    >
    where
        S: IntoRestricted + 'g,
        Question<S::Entity, SeekOp<ScalarRow>>:
            ExecSync<Checked<'g, S>, Output = SeekPage<ScalarRow>>,
    {
        let source = restrict(source, permit);
        let selection = self.seek_plan(Some(source.columns()), permit, limits)?;
        selection.bind(source)?.run().map_err(WireExecError::Source)
    }

    /// Atomically compiles, authorizes, executes stateless keyset pagination asynchronously against
    /// `source`, and returns a veiled [`WireSeekPage`].
    pub async fn execute_seek_async<'g, S>(
        &self,
        source: S,
        permit: Option<&Permit<S::Entity>>,
        limits: WireLimits,
    ) -> Result<
        WireSeekPage,
        WireExecError<<Question<S::Entity, SeekOp<ScalarRow>> as ExecAsync<Checked<'g, S>>>::Error>,
    >
    where
        S: IntoRestricted + 'g,
        Question<S::Entity, SeekOp<ScalarRow>>:
            ExecAsync<Checked<'g, S>, Output = SeekPage<ScalarRow>>,
    {
        let source = restrict(source, permit);
        let selection = self.seek_plan(Some(source.columns()), permit, limits)?;
        selection.bind(source)?.await.map_err(WireExecError::Source)
    }
}

// ============================================================================
// ScalarRow JSON Serialization (Applying Permit Veils)
// ============================================================================

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Converts a [`Scalar`] into a JSON [`Value`].
pub fn scalar_to_json(scalar: &Scalar) -> Value {
    match scalar {
        Scalar::Null => Value::Null,
        Scalar::Bool(b) => Value::Bool(*b),
        Scalar::I64(n) => Value::Number((*n).into()),
        Scalar::U64(n) => Value::Number((*n).into()),
        Scalar::F64(r) => serde_json::Number::from_f64(r.0)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        Scalar::Str(s) => Value::String(s.clone()),
        Scalar::Sym(sym) => Value::String(sym.name().to_owned()),
        Scalar::Bytes(b) => Value::String(bytes_to_hex(b)),
        Scalar::Timestamp(us) => Value::String(Timestamp::from_micros(*us).to_string()),
        Scalar::Date(days) => Value::String(Date::from_days(*days).to_string()),
        Scalar::Uuid(u) => Value::String(Uuid::from_u128(*u).to_string()),
        Scalar::Decimal(d) => Value::String(d.to_string()),
        Scalar::List(items) => Value::Array(items.iter().map(scalar_to_json).collect()),
        Scalar::Invalid(_) => Value::Null,
    }
}

fn present_scalar_to_json(
    col: &ColumnDef,
    scalar: &Scalar,
    permit: Option<&dyn linqr::ScalarPresenter>,
) -> Value {
    match permit.and_then(|p| p.replacement(Some(col), scalar)) {
        Some(text) => Value::String(text),
        None => scalar_to_json(scalar),
    }
}

/// Serializes a single projected [`ScalarRow`] into a JSON object keyed by
/// `col.path.join(".")`, applying `permit`'s veil/redaction presenter when active.
pub fn scalar_row_to_json(
    cols: &[&ColumnDef],
    row: &ScalarRow,
    permit: Option<&dyn linqr::ScalarPresenter>,
) -> Value {
    let mut map = Map::with_capacity(cols.len());
    for (col, val) in cols.iter().zip(row.as_slice().iter()) {
        map.insert(field_name(col), present_scalar_to_json(col, val, permit));
    }
    Value::Object(map)
}

/// Serializes a single projected [`ScalarRow`] into a nested JSON object tree
/// following each column's `path`, applying `permit`'s veil/redaction presenter when active.
pub fn scalar_row_to_nested_json(
    cols: &[&ColumnDef],
    row: &ScalarRow,
    permit: Option<&dyn linqr::ScalarPresenter>,
) -> Value {
    let mut root = Value::Object(Map::new());
    for (col, val) in cols.iter().zip(row.as_slice().iter()) {
        let Some((last, parents)) = col.path.split_last() else {
            continue;
        };
        let mut cursor = &mut root;
        for seg in parents {
            cursor = cursor
                .as_object_mut()
                .expect("nested path parent must be an object")
                .entry(*seg)
                .or_insert_with(|| Value::Object(Map::new()));
        }
        cursor
            .as_object_mut()
            .expect("nested path leaf parent must be an object")
            .insert((*last).to_owned(), present_scalar_to_json(col, val, permit));
    }
    root
}

/// Serializes a slice of projected [`ScalarRow`]s into JSON objects keyed by
/// `col.path.join(".")`, applying `permit`'s veil/redaction presenter when active.
pub fn rows_to_json(
    cols: &[&ColumnDef],
    rows: &[ScalarRow],
    permit: Option<&dyn linqr::ScalarPresenter>,
) -> Vec<Value> {
    rows.iter()
        .map(|row| scalar_row_to_json(cols, row, permit))
        .collect()
}
