use super::*;

// ============================================================================
// Permit-Filtered JSON Schema & MCP Tool Descriptor Generation
// ============================================================================

pub(crate) fn field_name(col: &ColumnDef) -> String {
    col.path.join(".")
}

fn permitted_usages(col: &ColumnDef, access: Option<&dyn ColumnAccess>) -> Vec<&'static str> {
    let mut usages = Vec::with_capacity(3);
    let allowed = |usage| access.is_none_or(|p| p.allows(col, usage));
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
        ColType::Vector(dim) => {
            map.insert("items".into(), json!({ "type": "number" }));
            map.insert("minItems".into(), json!(dim));
            map.insert("maxItems".into(), json!(dim));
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

/// Generates a JSON Schema (`draft/2020-12`) for entity `T`, omitting any column
/// denied across all usages (`Filter`, `Sort`, `Project`) by `permit` and
/// annotating allowed fields with `"x-linqr-usages"`.
pub fn entity_json_schema<T: Queryable>(permit: Option<&Permit<T>>) -> Value {
    entity_json_schema_inner(T::NAME, T::schema(), permit.map(|p| p as &dyn ColumnAccess))
}

fn entity_json_schema_inner(
    entity_name: &'static str,
    schema: &'static linqr::entity::Schema,
    access: Option<&dyn ColumnAccess>,
) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();

    for col in &schema.columns {
        let usages = permitted_usages(col, access);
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
    let scalar_ops: &[&str] = match col.ty {
        ColType::Bool | ColType::Vector(_) => &["eq", "ne"],
        _ => &["eq", "ne", "lt", "le", "gt", "ge"],
    };
    branches.push(json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["field", "op", "value"],
        "properties": {
            "field": { "const": name },
            "op": { "type": "string", "enum": scalar_ops },
            "value": scalar_value_schema_for_column(col, true),
        }
    }));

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

/// Emits an MCP-ready tool descriptor whose `inputSchema` strictly constrains
/// `filter`, `order_by`, `select`, `distinct`, `terminal`, `summarize`, `group_by`,
/// `aggregates`, `skip`, `take` (capped at `max_take`), and `cursor` to the columns
/// and enum variants permitted by `permit`, alongside `outputSchema`.
pub fn mcp_query_tool_descriptor<T: Queryable>(
    tool_name: &str,
    description: &str,
    permit: Option<&Permit<T>>,
    max_take: usize,
) -> Value {
    mcp_query_tool_descriptor_inner(
        T::NAME,
        T::schema(),
        tool_name,
        description,
        permit.map(|p| p as &dyn ColumnAccess),
        max_take,
    )
}

fn mcp_query_tool_descriptor_inner(
    entity_name: &'static str,
    schema: &'static linqr::entity::Schema,
    tool_name: &str,
    description: &str,
    access: Option<&dyn ColumnAccess>,
    max_take: usize,
) -> Value {
    let allowed = |col: &ColumnDef, usage: ColumnUsage| {
        access.is_none_or(|p| p.allows(col, usage))
    };
    let veiled = |col: &ColumnDef| access.is_some_and(|p| p.veils(col));

    let mut filter_branches = Vec::new();
    let mut sort_fields = Vec::new();
    let mut project_fields = Vec::new();
    let mut group_fields = Vec::new();
    let mut numeric_agg_fields = Vec::new();
    let mut order_agg_fields = Vec::new();

    for col in &schema.columns {
        let name = field_name(col);
        let can_filter = allowed(col, ColumnUsage::Filter);
        let can_sort = allowed(col, ColumnUsage::Sort);
        let can_project = allowed(col, ColumnUsage::Project);
        let is_veiled = veiled(col);

        let is_ordered = !matches!(col.ty, ColType::Vector(_));
        if can_filter {
            filter_branches.extend(filter_branches_for_column(col, &name));
        }
        if can_sort && is_ordered {
            sort_fields.push(Value::String(name.clone()));
        }
        if can_project {
            project_fields.push(Value::String(name.clone()));
        }
        if can_filter && can_sort && can_project && !is_veiled {
            group_fields.push(Value::String(name.clone()));
        }
        if can_filter && can_project && !is_veiled {
            if is_ordered {
                order_agg_fields.push(Value::String(name.clone()));
            }
            if matches!(
                col.ty,
                ColType::I64 | ColType::U64 | ColType::F64 | ColType::Decimal
            ) {
                numeric_agg_fields.push(Value::String(name));
            }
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
        json!({ "type": "array", "maxItems": 0, "items": false })
    } else {
        json!({
            "type": "array",
            "minItems": 1,
            "maxItems": 8,
            "uniqueItems": true,
            "items": { "type": "string", "enum": group_fields }
        })
    };

    let entity_schema = entity_json_schema_inner(entity_name, schema, access);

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
                "distinct": { "type": "boolean", "default": false },
                "terminal": { "type": "string", "enum": ["count", "exists"] },
                "summarize": agg_map_schema.clone(),
                "group_by": group_by_schema,
                "aggregates": agg_map_schema,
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
            "x-linqr-entity": entity_schema.clone()
        },
        "outputSchema": {
            "$schema": JSON_SCHEMA_DRAFT_2020_12,
            "oneOf": [
                {
                    "type": "object",
                    "required": ["kind", "data"],
                    "properties": {
                        "kind": { "const": "rows" },
                        "data": { "type": "array", "items": entity_schema }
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

