use super::*;

// ============================================================================
// Permit-Filtered JSON Schema & MCP Tool Descriptor Generation
// ============================================================================

pub(crate) fn field_name(col: &ColumnDef) -> String {
    col.path.join(".")
}

fn permitted_usages(col: &ColumnDef, access: &dyn ColumnAccess) -> Vec<&'static str> {
    let mut usages = Vec::with_capacity(3);
    let allowed = |usage| access.allows(col, usage);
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

/// Compile and describe requests under the same authority.
pub trait WirePermit<T: Queryable> {
    fn schema(&self) -> Value;
    fn compile(&self, query: &WireQuery) -> Result<AuthorizedRule<T>, WireError>;
    fn answers(&self, limits: WireLimits) -> Requests<T, WireLimits>;
    fn keyed(&self, capacity: usize) -> Requests<T, usize>;
}

impl<T: Queryable> WirePermit<T> for Permit<T> {
    fn schema(&self) -> Value {
        entity_json_schema_inner(T::NAME, T::schema(), self.columns())
    }
    fn compile(&self, query: &WireQuery) -> Result<AuthorizedRule<T>, WireError> {
        AuthorizedRule::new(self.clone(), query)
    }
    fn answers(&self, limits: WireLimits) -> Requests<T, WireLimits> {
        Requests { permit: self.clone(), limit: limits }
    }
    fn keyed(&self, capacity: usize) -> Requests<T, usize> {
        Requests { permit: self.clone(), limit: capacity }
    }
}

fn entity_json_schema_inner(
    entity_name: &'static str,
    schema: &'static linqr::entity::Schema,
    access: &dyn ColumnAccess,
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
    let scalar = |ops: &[&str], nullable| json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["field", "op", "value"],
        "properties": {
            "field": { "const": name },
            "op": { "type": "string", "enum": ops },
            "value": scalar_value_schema_for_column(col, nullable),
        }
    });
    branches.push(scalar(&["eq", "ne"], true));
    if !matches!(col.ty, ColType::Bool | ColType::Vector(_)) {
        branches.push(scalar(&["lt", "le", "gt", "ge"], false));
    }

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
fn projected_row_json_schema_inner(
    entity_name: &'static str,
    schema: &'static linqr::entity::Schema,
    access: &dyn ColumnAccess,
) -> Value {
    let mut properties = Map::new();
    for col in &schema.columns {
        if !access.allows(col, ColumnUsage::Project) {
            continue;
        }
        let name = field_name(col);
        let typed = column_type_schema(col, true);
        let is_veiled = access.veils(col);
        let field_schema = if is_veiled {
            json!({ "anyOf": [typed, { "type": "string" }] })
        } else {
            typed
        };
        properties.insert(name, field_schema);
    }

    json!({
        "title": format!("{entity_name}Row"),
        "type": "object",
        "additionalProperties": false,
        "properties": properties
    })
}

impl<T: Queryable> Requests<T, WireLimits> {
    /// Describe the accepted request shapes and the presented response envelope.
    pub fn describe_tool(&self, name: &str) -> Value {
        self.describe_tool_with(name, &format!("Query {}", T::NAME))
    }

    /// Describe this tool in the host's vocabulary, preserving the permitted schema.
    pub fn describe_tool_with(&self, name: &str, description: &str) -> Value {
        describe_answers(T::NAME, T::schema(), name, description,
            self.permit.columns(), self.limit.max_take)
    }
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

fn describe_answers(
    entity_name: &'static str,
    schema: &'static linqr::entity::Schema,
    tool_name: &str,
    description: &str,
    access: &dyn ColumnAccess,
    max_take: usize,
) -> Value {
    let allowed = |col: &ColumnDef, usage: ColumnUsage| {
        access.allows(col, usage)
    };
    let veiled = |col: &ColumnDef| access.veils(col);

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

    let take_schema = json!({
        "type": "integer",
        "minimum": 0,
        "maximum": max_take
    });

    let select_schema = build_select_schema(project_fields);

    // Row queries constrain `order_by` to permitted entity sort fields (`$defs.row_order_by`).
    // Grouped queries may also sort by user-defined `aggregates` aliases, so `properties.order_by`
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

    let row_order_by_def = if sort_fields.is_empty() {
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
    let projected_row_schema = projected_row_json_schema_inner(entity_name, schema, access);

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
                "summarize", "group_by", "aggregates", "order_by",
                "select", "distinct", "skip", "take", "page", "cursor"
            ])
        },
        {
            "if": { "required": ["summarize"] },
            "then": forbid_props(&[
                "terminal", "group_by", "aggregates", "order_by",
                "select", "distinct", "skip", "take", "page", "cursor"
            ])
        },
        {
            "if": { "required": ["group_by"] },
            "then": forbid_props(&["terminal", "summarize", "select", "distinct", "page", "cursor"])
        },
        {
            "if": { "anyOf": [{ "required": ["cursor"] }, {
                "required": ["page"], "properties": { "page": { "const": true } }
            }] },
            "then": {
                "required": ["order_by"],
                "properties": { "order_by": { "minItems": 1 }, "take": { "minimum": 1 } },
                "allOf": [forbid_props(&["skip", "distinct"])]
            }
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

    json!({
        "name": tool_name,
        "description": description,
        "inputSchema": {
            "$schema": JSON_SCHEMA_DRAFT_2020_12,
            "type": "object",
            "additionalProperties": false,
            "dependentRequired": {
                "aggregates": ["group_by"]
            },
            "allOf": analytical_constraints,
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
                "page": { "type": "boolean", "default": false },
                "cursor": { "type": "string" }
            },
            "$defs": {
                "filter": build_filter_def(filter_branches),
                "row_order_by": row_order_by_def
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

impl<T: Queryable> Requests<T, usize> {
    /// An unavailable key yields a schema that accepts no request and names no hidden key.
    pub fn describe_tool(&self, name: &str) -> Value {
        self.describe_tool_with(name, &format!("Watch {}", T::NAME))
    }

    /// Describe this tool in the host's vocabulary, preserving the permitted schema.
    pub fn describe_tool_with(&self, name: &str, description: &str) -> Value {
        describe_keyed(T::NAME, T::schema(), name, description,
            self.permit.columns(), self.limit)
    }
}

fn describe_keyed(
    entity_name: &'static str,
    schema: &'static linqr::entity::Schema,
    tool_name: &str,
    description: &str,
    access: &dyn ColumnAccess,
    max_rows: usize,
) -> Value {
    let allowed = |col: &ColumnDef, usage: ColumnUsage| {
        access.allows(col, usage)
    };
    let entity_schema = entity_json_schema_inner(entity_name, schema, access);
    let keyed_available = compile::resolve_keyed_projection(
        schema, None::<&[&str]>, &mut compile::DemandRecorder::new(access)
    ).is_ok();

    if !keyed_available {
        return json!({
            "name": tool_name,
            "description": description,
            "inputSchema": {
                "$schema": JSON_SCHEMA_DRAFT_2020_12,
                "type": "object",
                "additionalProperties": false,
                "properties": {},
                "not": {},
                "x-linqr-entity": entity_schema,
                "x-linqr-keyed-available": false,
                "x-linqr-key-fields": [],
                "x-linqr-max-rows": max_rows
            }
        });
    }

    let mut filter_branches = Vec::new();
    let mut project_fields = Vec::new();
    for col in &schema.columns {
        let name = field_name(col);
        if allowed(col, ColumnUsage::Filter) {
            filter_branches.extend(filter_branches_for_column(col, &name));
        }
        if allowed(col, ColumnUsage::Project) {
            project_fields.push(Value::String(name));
        }
    }

    let key_fields: Vec<Value> = schema
        .key
        .iter()
        .map(|&fid| Value::String(field_name(schema.col(fid))))
        .collect();

    let required_keys: Vec<Value> = key_fields
        .iter()
        .map(|k| json!({ "contains": { "const": k } }))
        .collect();
    let mut select_schema = build_select_schema(project_fields);
    if let Some(obj) = select_schema.as_object_mut() {
        obj.insert("minItems".into(), json!(key_fields.len()));
        obj.insert("allOf".into(), Value::Array(required_keys));
    }

    json!({
        "name": tool_name,
        "description": description,
        "inputSchema": {
            "$schema": JSON_SCHEMA_DRAFT_2020_12,
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "filter": { "$ref": "#/$defs/filter" },
                "select": select_schema
            },
            "$defs": {
                "filter": build_filter_def(filter_branches)
            },
            "x-linqr-entity": entity_schema,
            "x-linqr-keyed-available": true,
            "x-linqr-key-fields": key_fields,
            "x-linqr-max-rows": max_rows
        }
    })
}

