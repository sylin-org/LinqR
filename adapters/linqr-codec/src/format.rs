//! Bidirectional canonical text encoder for [`DecodedQuery`].

use crate::{ClauseKind, Codec, DecodedQuery, is_reserved_keyword};
use linqr_wire::{WireFilter, WireOp, WireSortDir, WireTerminal};
use serde_json::Value;

pub(crate) fn encode_full(codec: &Codec, decoded: &DecodedQuery) -> String {
    let clauses = encode_clauses(codec, decoded);
    let entity = format_word(&decoded.entity);
    if clauses.is_empty() {
        entity
    } else {
        format!("{entity} {clauses}")
    }
}

pub(crate) fn encode_clauses(codec: &Codec, decoded: &DecodedQuery) -> String {
    let mut parts: Vec<String> = Vec::new();
    let q = &decoded.query;

    if let Some(filter) = &q.filter {
        parts.push(format!("where {}", format_filter(filter, 0)));
    }

    if codec.ergonomics.analytics {
        if let Some(keys) = &q.group_by {
            parts.push(format!("groupby {}", keys.join(", ")));
        }
        if let Some(measures) = &q.aggregate {
            let arg = if measures.len() == 1
                && measures
                    .get("count")
                    .is_some_and(|m| m.op == linqr_wire::WireAggOp::Count && m.field.is_none())
            {
                "count".to_owned()
            } else {
                quote_double(&serde_json::to_string(measures).expect("serializable wire measures"))
            };
            parts.push(format!("aggregate {arg}"));
        }
    }

    if let Some(pg) = &q.per_group {
        let keys = pg.group_by.join(", ");
        let order: Vec<String> = pg
            .order_by
            .iter()
            .map(|s| match s.dir {
                WireSortDir::Asc => s.field.clone(),
                WireSortDir::Desc => format!("{} desc", s.field),
            })
            .collect();
        let mut clause = format!("per_group {keys} orderby {}", order.join(", "));
        if let Some(skip) = pg.skip {
            clause.push_str(&format!(" skip {skip}"));
        }
        clause.push_str(&format!(" take {}", pg.take));
        parts.push(clause);
    }

    if !q.order_by.is_empty() {
        let items: Vec<String> = q
            .order_by
            .iter()
            .map(|s| {
                let name = if codec.ergonomics.analytics
                    && q.aggregate
                        .as_ref()
                        .is_some_and(|m| m.contains_key(&s.field))
                {
                    quote_double(&s.field)
                } else {
                    s.field.clone()
                };
                match s.dir {
                    WireSortDir::Asc => name,
                    WireSortDir::Desc => format!("{name} desc"),
                }
            })
            .collect();
        parts.push(format!("orderby {}", items.join(", ")));
    }

    if let Some(select) = &q.select
        && !select.is_empty()
    {
        parts.push(format!("select {}", select.join(", ")));
    }

    if q.distinct {
        parts.push("distinct".into());
    }

    if let Some(skip) = q.skip {
        parts.push(format!("skip {skip}"));
    }

    if let Some(take) = q.take {
        parts.push(format!("take {take}"));
    }

    if q.page {
        parts.push("page".into());
    }
    if let Some(cursor) = &q.cursor {
        parts.push(format!("cursor {}", quote_double(cursor)));
    }
    if let Some(terminal) = q.terminal {
        match terminal {
            WireTerminal::Count => parts.push("count".into()),
            WireTerminal::Exists => parts.push("exists".into()),
        }
    }

    // Host clauses in deterministic BTree order.
    for flag in &decoded.clauses.flags {
        parts.push(flag.clone());
    }

    for (name, vals) in &decoded.clauses.values {
        let kind = codec
            .lookup_clause(name)
            .map_or(ClauseKind::KeyValue, |spec| spec.kind);
        for val in vals {
            let formatted_val = format_word(val);
            match kind {
                ClauseKind::KeywordValue => parts.push(format!("{name} {formatted_val}")),
                _ => parts.push(format!("{name}={formatted_val}")),
            }
        }
    }

    for nested_list in decoded.clauses.nested.values() {
        for nested in nested_list {
            let inner = encode_clauses(codec, &nested.query);
            let target = format_word(&nested.target);
            if inner.is_empty() {
                parts.push(format!("{} {target}", nested.keyword));
            } else {
                parts.push(format!("{} {target} ({inner})", nested.keyword));
            }
        }
    }

    parts.join(" ")
}

fn filter_precedence(filter: &WireFilter) -> u8 {
    match filter {
        WireFilter::Or { .. } => 1,
        WireFilter::And { .. } => 2,
        WireFilter::Not { .. } => 3,
        WireFilter::Predicate { .. } => 4,
    }
}

fn format_filter(filter: &WireFilter, parent_prec: u8) -> String {
    let my_prec = filter_precedence(filter);
    let body = match filter {
        WireFilter::Or { or } => or
            .iter()
            .map(|child| format_filter(child, my_prec))
            .collect::<Vec<_>>()
            .join(" or "),
        WireFilter::And { and } => and
            .iter()
            .map(|child| format_filter(child, my_prec))
            .collect::<Vec<_>>()
            .join(" and "),
        WireFilter::Not { not } => {
            // `not not x` needs no parens; `not (a and b)` / `not (a or b)` needs parens.
            let inner = match not.as_ref() {
                WireFilter::Not { .. } | WireFilter::Predicate { .. } => format_filter(not, 0),
                WireFilter::And { .. } | WireFilter::Or { .. } => {
                    format!("({})", format_filter(not, 0))
                }
            };
            format!("not {inner}")
        }
        WireFilter::Predicate { field, op, value } => match op {
            WireOp::IsNull => format!("{field} is null"),
            WireOp::IsNotNull => format!("{field} is not null"),
            WireOp::In => {
                let items = match value {
                    Some(Value::Array(arr)) => {
                        arr.iter().map(format_value).collect::<Vec<_>>().join(", ")
                    }
                    Some(other) => format_value(other),
                    None => String::new(),
                };
                format!("{field} in ({items})")
            }
            _ => {
                let op_str = canonical_op_str(*op);
                let val_str = value.as_ref().map_or_else(|| "null".into(), format_value);
                format!("{field} {op_str} {val_str}")
            }
        },
    };

    if parent_prec > 0 && my_prec <= parent_prec {
        format!("({body})")
    } else {
        body
    }
}

fn canonical_op_str(op: WireOp) -> &'static str {
    match op {
        WireOp::Eq => "=",
        WireOp::Ne => "!=",
        WireOp::Lt => "<",
        WireOp::Le => "<=",
        WireOp::Gt => ">",
        WireOp::Ge => ">=",
        WireOp::In => "in",
        WireOp::Contains => "contains",
        WireOp::StartsWith => "starts_with",
        WireOp::EndsWith => "ends_with",
        WireOp::Icontains => "icontains",
        WireOp::IstartsWith => "istarts_with",
        WireOp::IendsWith => "iends_with",
        WireOp::Ieq => "ieq",
        WireOp::IsNull => "is null",
        WireOp::IsNotNull => "is not null",
    }
}

fn format_value(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            if is_safe_bare_literal(s) {
                s.clone()
            } else {
                quote_double(s)
            }
        }
        Value::Array(items) => {
            let joined = items
                .iter()
                .map(format_value)
                .collect::<Vec<_>>()
                .join(", ");
            format!("({joined})")
        }
        Value::Object(_) => quote_double(&value.to_string()),
    }
}

fn is_safe_bare_literal(s: &str) -> bool {
    !s.is_empty()
        && !s.eq_ignore_ascii_case("null")
        && !is_reserved_keyword(s)
        && s.parse::<i64>().is_err()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':'))
}

fn format_word(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':'))
    {
        s.to_owned()
    } else {
        quote_double(s)
    }
}

fn quote_double(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}
