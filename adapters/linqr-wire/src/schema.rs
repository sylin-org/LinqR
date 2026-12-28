use super::*;

// ============================================================================
// Permit-Filtered JSON Schema & MCP Tool Descriptor Generation
// ============================================================================

pub(crate) fn field_name(col: &ColumnDef) -> String {
    col.path.join(".")
}

/// A column and the direct uses offered by this kind of question.
/// Discovery grants no access. Compilation checks the actual operation.
#[derive(Clone, Copy, Debug)]
pub struct OfferedField {
    pub column: &'static ColumnDef,
    pub filter: bool,
    pub sort: bool,
    pub project: bool,
}

impl OfferedField {
    /// Names used by both the tool and text catalog.
    pub fn usages(self) -> Vec<&'static str> {
        [
            (self.filter, "filter"),
            (self.sort, "sort"),
            (self.project, "project"),
        ]
        .into_iter()
        .filter_map(|(allowed, usage)| allowed.then_some(usage))
        .collect()
    }
}

pub(crate) fn fields(
    schema: &'static Schema,
    access: &dyn ColumnAccess,
    delivery: Option<WireDelivery>,
) -> impl Iterator<Item = OfferedField> {
    fields_with_keys(schema, access, delivery, None, false)
}

pub(crate) fn fields_with_keys(
    schema: &'static Schema,
    access: &dyn ColumnAccess,
    delivery: Option<WireDelivery>,
    host: Option<&[String]>,
    ordering: bool,
) -> impl Iterator<Item = OfferedField> {
    let available = delivery != Some(WireDelivery::KeyedSnapshot)
        || compile::resolve_keyed_projection(
            schema,
            None::<&[&str]>,
            &mut compile::DemandRecorder::new(access),
            host,
        )
        .is_ok();
    schema.columns.iter().filter_map(move |col| {
        if !available {
            return None;
        }
        let filter = access.allows(col, ColumnUsage::Filter);
        let sort = match delivery {
            None => true,
            Some(WireDelivery::KeyedSnapshot) if ordering => {
                !access.veils(col) && !matches!(col.ty, ColType::Vector(_) | ColType::Array(_))
            }
            Some(WireDelivery::Answer) => !matches!(col.ty, ColType::Vector(_) | ColType::Array(_)),
            _ => false,
        } && access.allows(col, ColumnUsage::Sort);
        let project =
            delivery != Some(WireDelivery::Rule) && access.allows(col, ColumnUsage::Project);
        (filter || sort || project).then_some(OfferedField {
            column: col,
            filter,
            sort,
            project,
        })
    })
}

fn column_type_schema(col: &ColumnDef, include_nullable: bool) -> Value {
    let mut map = Map::new();
    let base_type = match col.ty {
        ColType::I64 => {
            map.insert("format".into(), Value::String("int64".into()));
            if let ScalarDomain::Signed { min, max } = col.domain
                && (min > i64::MIN || max < i64::MAX)
            {
                map.insert("minimum".into(), json!(min));
                map.insert("maximum".into(), json!(max));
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
        ColType::Duration => {
            map.insert("format".into(), Value::String("duration".into()));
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
        ColType::Vector(dim) => {
            map.insert("items".into(), json!({ "type": "number" }));
            map.insert("minItems".into(), json!(dim));
            map.insert("maxItems".into(), json!(dim));
            "array"
        }
        ColType::Array(elem_ty) => {
            let elem_col = crate::parse::array_elem_column_def(col, elem_ty);
            map.insert("items".into(), column_type_schema(&elem_col, false));
            "array"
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

pub(crate) fn entity_schema(
    entity_name: &str,
    fields: impl IntoIterator<Item = OfferedField>,
) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for field in fields {
        let col = field.column;
        let name = field_name(col);
        let mut field_schema = match column_type_schema(col, true) {
            Value::Object(map) => map,
            _ => unreachable!(),
        };
        field_schema.insert("x-linqr-usages".into(), json!(field.usages()));
        if !col.nullable {
            required.push(Value::String(name.clone()));
        }
        properties.insert(name, Value::Object(field_schema));
    }

    json!({
        "$schema": JSON_SCHEMA_DRAFT_2020_12,
        "title": entity_name,
        "type": "object",
        "additionalProperties": false,
        "properties": properties,
        "required": required,
    })
}

fn scalar_value_schema_for_column(col: &ColumnDef, include_nullable: bool) -> Value {
    if col.ty == ColType::Timestamp {
        let mut branches = vec![
            json!({ "type": "string", "format": "date-time" }),
            json!({ "type": "integer", "format": "int64" }),
        ];
        if include_nullable && col.nullable {
            branches.push(json!({ "type": "null" }));
        }
        json!({ "oneOf": branches })
    } else if col.ty == ColType::Duration {
        let mut branches = vec![
            json!({ "type": "string", "format": "duration" }),
            json!({ "type": "integer", "format": "int64" }),
        ];
        if include_nullable && col.nullable {
            branches.push(json!({ "type": "null" }));
        }
        json!({ "oneOf": branches })
    } else if col.ty == ColType::Decimal {
        let mut branches = vec![
            json!({ "type": "string", "format": "decimal" }),
            json!({ "type": "number" }),
        ];
        if include_nullable && col.nullable {
            branches.push(json!({ "type": "null" }));
        }
        json!({ "oneOf": branches })
    } else {
        column_type_schema(col, include_nullable)
    }
}

fn filter_branches_for_column(col: &ColumnDef, name: &str) -> Vec<Value> {
    let mut branches = Vec::new();
    let scalar = |ops: &[&str], nullable| {
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["field", "op", "value"],
            "properties": {
                "field": { "const": name },
                "op": { "type": "string", "enum": ops },
                "value": scalar_value_schema_for_column(col, nullable),
            }
        })
    };
    branches.push(scalar(&["eq", "ne"], true));
    if !matches!(
        col.ty,
        ColType::Bool | ColType::Vector(_) | ColType::Array(_)
    ) {
        branches.push(scalar(&["lt", "le", "gt", "ge"], false));
    }

    if !matches!(col.ty, ColType::Array(_)) {
        branches.push(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["field", "op", "value"],
            "properties": {
                "field": { "const": name },
                "op": { "const": "in" },
                "value": {
                    "type": "array",
                    "maxItems": MAX_IN_VALUES,
                    "items": scalar_value_schema_for_column(col, false)
                }
            }
        }));
    }

    if let ColType::Array(elem_ty) = col.ty {
        let elem_col = crate::parse::array_elem_column_def(col, elem_ty);
        branches.push(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["field", "op", "value"],
            "properties": {
                "field": { "const": name },
                "op": { "const": "contains" },
                "value": scalar_value_schema_for_column(&elem_col, false)
            }
        }));
    }

    if col.ty == ColType::Text && !matches!(col.domain, ScalarDomain::Char) {
        branches.push(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["field", "op", "value"],
            "properties": {
                "field": { "const": name },
                "op": {
                    "type": "string",
                    "enum": [
                        "contains",
                        "starts_with",
                        "ends_with",
                        "icontains",
                        "istarts_with",
                        "iends_with",
                        "ieq"
                    ]
                },
                "value": { "type": "string" }
            }
        }));
    }

    if col.nullable {
        branches.push(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["field", "op"],
            "properties": {
                "field": { "const": name },
                "op": { "type": "string", "enum": ["is_null", "is_not_null"] }
            }
        }));
    }

    branches
}

fn build_filter_def(filter_branches: Vec<Value>) -> Value {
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
    json!({
        "description": format!(
            "Nests at most {MAX_FILTER_DEPTH} levels. All `in` lists together hold at most {MAX_IN_VALUES} values."
        ),
        "anyOf": filter_variants
    })
}

fn build_select_schema(project_fields: Vec<Value>) -> Value {
    if project_fields.is_empty() {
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
    }
}

pub(crate) fn describe_answers(
    schema: &'static Schema,
    fields: impl Iterator<Item = OfferedField>,
    tool_name: &str,
    description: &str,
    access: &dyn ColumnAccess,
    max_take: usize,
    max_per_group: usize,
) -> Value {
    let entity_name = schema.entity;
    let mut filter_branches = Vec::new();
    let mut sort_fields = Vec::new();
    let mut non_veiled_sort_fields = Vec::new();
    let mut cursor_sort_fields = Vec::new();
    let mut project_fields = Vec::new();
    let mut group_fields = Vec::new();
    let mut per_group_key_fields = Vec::new();
    let mut numeric_agg_fields = Vec::new();
    let mut duration_fields = Vec::new();
    let mut order_agg_fields = Vec::new();
    let mut row = Map::new();

    let columns = fields.inspect(|field| {
        let col = field.column;
        let name = field_name(col);
        if field.filter {
            filter_branches.extend(filter_branches_for_column(col, &name));
        }
        if field.sort {
            sort_fields.push(Value::String(name.clone()));
            if !access.veils(col) {
                non_veiled_sort_fields.push(Value::String(name.clone()));
            }
            if access.allows(col, ColumnUsage::Cursor) {
                cursor_sort_fields.push(Value::String(name.clone()));
            }
        }
        if field.project {
            project_fields.push(Value::String(name.clone()));
            let typed = column_type_schema(col, true);
            let veiled = access.veils(col);
            row.insert(
                name.clone(),
                if veiled {
                    json!({ "anyOf": [typed, { "type": "string" }] })
                } else {
                    typed
                },
            );
            if field.filter && !veiled {
                // Grouping requires the sort grant even for a vector,
                // which cannot itself be an order_by expression.
                let ordered = !matches!(col.ty, ColType::Vector(_) | ColType::Array(_));
                if !matches!(col.ty, ColType::Array(_))
                    && (field.sort || (!ordered && access.allows(col, ColumnUsage::Sort)))
                {
                    group_fields.push(Value::String(name.clone()));
                    if !matches!(
                        col.ty,
                        ColType::F64 | ColType::Vector(_) | ColType::Array(_)
                    ) {
                        per_group_key_fields.push(Value::String(name.clone()));
                    }
                }
                if ordered {
                    order_agg_fields.push(Value::String(name.clone()));
                }
                if matches!(
                    col.ty,
                    ColType::I64 | ColType::U64 | ColType::F64 | ColType::Decimal
                ) {
                    numeric_agg_fields.push(Value::String(name));
                } else if col.ty == ColType::Duration {
                    duration_fields.push(Value::String(name));
                }
            }
        }
    });
    let entity_schema = entity_schema(entity_name, columns);
    let projected_row_schema = json!({
        "title": format!("{entity_name}Row"),
        "type": "object",
        "additionalProperties": false,
        "properties": row
    });

    let take_schema = json!({
        "type": "integer",
        "minimum": 0,
        "maximum": max_take
    });

    let select_schema = build_select_schema(project_fields);

    // Row queries constrain `order_by` to permitted entity sort fields (`$defs.row_order_by`).
    // Grouped queries may also sort by user-defined `aggregate` aliases, so `properties.order_by`
    // accepts any non-empty string field name and `$defs.row_order_by` is applied via `allOf`
    // whenever `group_by` is absent.
    let order_by_schema = json!({
        "type": "array",
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["field"],
            "properties": {
                "field": { "type": "string", "minLength": 1 },
                "dir": { "type": "string", "enum": ["asc", "desc"], "default": "asc" }
            }
        }
    });

    let can_page = !schema.key.is_empty()
        && schema
            .key
            .iter()
            .all(|&fid| access.allows(schema.col(fid), ColumnUsage::Cursor))
        && !cursor_sort_fields.is_empty();
    let row_order_by_def = build_order_def(sort_fields);
    let cursor_order_by_def = if cursor_sort_fields.is_empty() {
        json!({
            "type": "array",
            "maxItems": 0,
            "items": false
        })
    } else {
        json!({
            "type": "array",
            "minItems": 1,
            "maxItems": cursor_sort_fields.len(),
            "items": {
                "type": "object",
                "additionalProperties": false,
                "required": ["field"],
                "properties": {
                    "field": { "type": "string", "enum": cursor_sort_fields },
                    "dir": { "type": "string", "enum": ["asc", "desc"], "default": "asc" }
                }
            }
        })
    };

    let mut agg_branches = vec![json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["op"],
        "properties": {
            "op": { "const": "count" }
        }
    })];
    if !numeric_agg_fields.is_empty() {
        agg_branches.push(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["op", "field"],
            "properties": {
                "op": { "type": "string", "enum": ["sum", "avg"] },
                "field": { "type": "string", "enum": numeric_agg_fields }
            }
        }));
    }
    if !duration_fields.is_empty() {
        agg_branches.push(json!({
            "type": "object", "additionalProperties": false, "required": ["op", "field"],
            "properties": {"op": {"const":"sum"}, "field":{"type":"string","enum":duration_fields}}
        }));
    }
    if !order_agg_fields.is_empty() {
        agg_branches.push(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["op", "field"],
            "properties": {
                "op": { "type": "string", "enum": ["min", "max"] },
                "field": { "type": "string", "enum": order_agg_fields }
            }
        }));
    }
    let agg_map_schema = json!({
        "type": "object",
        "minProperties": 1,
        "additionalProperties": { "oneOf": agg_branches }
    });

    let group_by_schema = if group_fields.is_empty() {
        json!(false)
    } else {
        json!({
            "type": "array",
            "minItems": 1,
            "maxItems": 8,
            "uniqueItems": true,
            "items": { "type": "string", "enum": group_fields }
        })
    };

    // Express runtime delivery compatibility rules in JSON Schema so structural validation agrees
    // with the delivery checks in `compile::validate`.
    let forbid_props = |names: &[&str]| -> Value {
        let branches: Vec<Value> = names
            .iter()
            .map(|&name| {
                if matches!(name, "distinct" | "page") {
                    json!({
                        "required": [name],
                        "properties": { (name): { "const": true } }
                    })
                } else if name == "order_by" {
                    json!({
                        "required": ["order_by"],
                        "properties": { "order_by": { "minItems": 1 } }
                    })
                } else {
                    json!({ "required": [name] })
                }
            })
            .collect();
        json!({ "not": { "anyOf": branches } })
    };

    let analytical_constraints = json!([
        {
            "if": { "required": ["terminal"] },
            "then": forbid_props(&[
                "aggregate", "group_by", "order_by",
                "select", "distinct", "skip", "take", "page", "cursor"
            ])
        },
        {
            "if": { "required": ["aggregate"], "not": { "required": ["group_by"] } },
            "then": forbid_props(&[
                "order_by",
                "select", "distinct", "skip", "take", "page", "cursor"
            ])
        },
        {
            "if": { "required": ["group_by"] },
            "then": forbid_props(&["select", "distinct", "page", "cursor"])
        },
        if can_page {
            json!({
                "if": { "anyOf": [{ "required": ["cursor"] }, {
                    "required": ["page"], "properties": { "page": { "const": true } }
                }] },
                "then": {
                    "required": ["order_by"],
                    "properties": {
                        "order_by": { "$ref": "#/$defs/cursor_order_by" },
                        "take": { "minimum": 1 }
                    },
                    "allOf": [forbid_props(&["skip", "distinct"])]
                }
            })
        } else {
            forbid_props(&["page", "cursor"])
        },
        {
            "if": { "not": { "required": ["group_by"] } },
            "then": {
                "properties": {
                    "order_by": { "$ref": "#/$defs/row_order_by" }
                }
            }
        }
    ]);

    let per_group_schema = if per_group_key_fields.is_empty()
        || non_veiled_sort_fields.is_empty()
        || max_per_group == 0
    {
        json!({ "not": {} })
    } else {
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["group_by", "order_by", "take"],
            "properties": {
                "group_by": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": per_group_key_fields.len().min(8),
                    "uniqueItems": true,
                    "items": { "type": "string", "enum": per_group_key_fields }
                },
                "order_by": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": non_veiled_sort_fields.len(),
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["field"],
                        "properties": {
                            "field": { "type": "string", "enum": non_veiled_sort_fields },
                            "dir": { "type": "string", "enum": ["asc", "desc"], "default": "asc" }
                        }
                    }
                },
                "skip": { "type": "integer", "minimum": 0 },
                "take": { "type": "integer", "minimum": 1, "maximum": max_per_group }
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
        "allOf": analytical_constraints,
        "properties": {
            "filter": { "$ref": "#/$defs/filter" },
            "per_group": per_group_schema,
            "order_by": order_by_schema,
            "select": select_schema,
            "distinct": { "type": "boolean", "default": false },
            "terminal": { "type": "string", "enum": ["count", "exists"] },
            "group_by": group_by_schema,
            "aggregate": agg_map_schema,
            "skip": { "type": "integer", "minimum": 0 },
            "take": take_schema,
            "page": { "type": "boolean", "default": false },
            "cursor": { "type": "string" }
        },
        "$defs": {
            "filter": build_filter_def(filter_branches),
            "row_order_by": row_order_by_def,
            "cursor_order_by": cursor_order_by_def
        },
        "x-linqr-entity": entity_schema
    },
        "outputSchema": {
            "$schema": JSON_SCHEMA_DRAFT_2020_12,
            "oneOf": [
                {
                    "type": "object",
                    "required": ["kind", "data"],
                    "properties": {
                        "kind": { "const": "rows" },
                        "data": { "type": "array", "items": projected_row_schema }
                    }
                },
                {
                    "type": "object",
                    "required": ["kind", "data"],
                    "properties": {
                        "kind": { "const": "page" },
                        "data": {
                            "type": "object",
                            "required": ["items", "next_cursor", "has_more"],
                            "properties": {
                                "items": { "type": "array", "items": projected_row_schema },
                                "next_cursor": { "type": ["string", "null"] },
                                "has_more": { "type": "boolean" }
                            }
                        }
                    }
                },
                {
                    "type": "object",
                    "required": ["kind", "data"],
                    "properties": {
                        "kind": { "const": "count" },
                        "data": { "type": "integer", "minimum": 0 }
                    }
                },
                {
                    "type": "object",
                    "required": ["kind", "data"],
                    "properties": {
                        "kind": { "const": "exists" },
                        "data": { "type": "boolean" }
                    }
                },
                {
                    "type": "object",
                    "required": ["kind", "data"],
                    "properties": {
                        "kind": { "const": "summary" },
                        "data": { "type": "object" }
                    }
                },
                {
                    "type": "object",
                    "required": ["kind", "data"],
                    "properties": {
                        "kind": { "const": "groups" },
                        "data": { "type": "array", "items": { "type": "object" } }
                    }
                }
            ]
        }
    })
}

fn build_order_def(allowed: Vec<Value>) -> Value {
    if allowed.is_empty() {
        json!({
            "type": "array",
            "maxItems": 0,
            "items": false
        })
    } else {
        json!({
            "type": "array",
            "maxItems": allowed.len(),
            "items": {
                "type": "object",
                "additionalProperties": false,
                "required": ["field"],
                "properties": {
                    "field": { "type": "string", "enum": allowed },
                    "dir": { "type": "string", "enum": ["asc", "desc"], "default": "asc" }
                }
            }
        })
    }
}

pub(crate) fn describe_filter(
    entity_name: &'static str,
    schema: &'static linqr::entity::Schema,
    tool_name: &str,
    description: &str,
    fields: impl Iterator<Item = OfferedField>,
    complete: Option<(AllOrError, Option<&[String]>)>,
) -> Value {
    let mut branches = Vec::new();
    let mut projects = Vec::new();
    let mut sorts = Vec::new();
    let columns = fields.inspect(|field| {
        let name = field_name(field.column);
        if field.filter {
            branches.extend(filter_branches_for_column(field.column, &name));
        }
        if field.project {
            projects.push(Value::String(name.clone()));
        }
        if field.sort {
            sorts.push(Value::String(name));
        }
    });
    let entity = entity_schema(entity_name, columns);
    let mut input = json!({
        "$schema": JSON_SCHEMA_DRAFT_2020_12,
        "type": "object",
        "additionalProperties": false,
        "properties": { "filter": { "$ref": "#/$defs/filter" } },
        "$defs": { "filter": build_filter_def(branches) },
        "x-linqr-entity": entity
    });
    if let Some((AllOrError { max_rows }, host)) = complete {
        // A usable key always contributes at least one projected field.
        let available = !projects.is_empty();
        input["x-linqr-max-rows"] = json!(max_rows);
        input["x-linqr-keyed-available"] = json!(available);
        if available {
            input["description"] = json!(format!(
                "Return every matching row with its key. If more than {max_rows} match, the entire read fails."
            ));
            let mut select = build_select_schema(projects);
            let keys = if let Some(keys) = host {
                keys.to_vec()
            } else {
                let keys: Vec<_> = schema
                    .key
                    .iter()
                    .map(|&id| field_name(schema.col(id)))
                    .collect();
                select["minItems"] = json!(keys.len());
                select["allOf"] = Value::Array(
                    keys.iter()
                        .map(|k| json!({"contains":{"const":k}}))
                        .collect(),
                );
                keys
            };
            if !sorts.is_empty() {
                input["properties"]["order_by"] = build_order_def(sorts);
            }
            input["properties"]["select"] = select;
            input["x-linqr-key-fields"] = json!(keys);
        } else {
            input["properties"] = json!({});
            input["not"] = json!({});
            input["x-linqr-key-fields"] = json!([]);
        }
    }
    json!({ "name": tool_name, "description": description, "inputSchema": input })
}
