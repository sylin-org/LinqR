//! Recursive-descent parser compiling shell-tokenized LinqR + host dialect
//! queries into [`DecodedQuery`] and genuine [`linqr_wire::WireQuery`].

use crate::tokenizer::Token;
use crate::{
    Clause, ClauseBag, ClauseKind, Codec, CodecError, ColumnEntry, DecodedQuery, EntityEntry,
    NestedClause, RESERVED_KEYWORDS, Span, closest_match,
};
use linqr::entity::{ColType, ScalarDomain};
use linqr_wire::{
    MAX_FILTER_DEPTH, MAX_IN_VALUES, WireFilter, WireOp, WireQuery, WireSort, WireSortDir,
    WireTerminal,
};
use serde_json::{Number, Value};
use std::borrow::Cow;
use std::collections::HashSet;

pub(crate) fn parse_query(
    codec: &Codec,
    entity: &EntityEntry,
    tokens: &[Token],
) -> Result<DecodedQuery, CodecError> {
    parse_query_inner(codec, entity, tokens, 0)
}

fn parse_query_inner(
    codec: &Codec,
    entity: &EntityEntry,
    tokens: &[Token],
    nested_depth: usize,
) -> Result<DecodedQuery, CodecError> {
    if nested_depth > MAX_FILTER_DEPTH {
        return Err(CodecError::Complexity {
            message: format!("nested queries exceed maximum depth of {MAX_FILTER_DEPTH}"),
        });
    }

    let mut parser = Parser {
        codec,
        entity,
        tokens,
        pos: 0,
        nested_depth,
        in_values_total: 0,
    };
    parser.parse_top_level()
}

struct Parser<'a> {
    codec: &'a Codec,
    entity: &'a EntityEntry,
    tokens: &'a [Token],
    pos: usize,
    nested_depth: usize,
    in_values_total: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn peek_at(&self, offset: usize) -> Option<&'a Token> {
        self.tokens.get(self.pos + offset)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn eof_span(&self) -> Span {
        self.tokens
            .last()
            .map_or(Span::new(0, 0), |t| Span::new(t.span.end, t.span.end))
    }

    fn parse_top_level(&mut self) -> Result<DecodedQuery, CodecError> {
        let mut query = WireQuery::default();
        let mut clauses = ClauseBag::default();
        while let Some(tok) = self.peek() {
            if !tok.quoted {
                if let Some(clause) = relational_clause(&tok.text) {
                    self.next();
                    let once = |seen| {
                        if seen {
                            Err(CodecError::DuplicateClause {
                                clause: clause.into(),
                                span: tok.span,
                            })
                        } else {
                            Ok(())
                        }
                    };
                    match clause {
                        "where" => {
                            once(query.filter.is_some())?;
                            query.filter = Some(self.parse_or_expr(1)?);
                        }
                        "orderby" => {
                            once(!query.order_by.is_empty())?;
                            query.order_by = self.parse_orderby(tok.span)?;
                        }
                        "select" => {
                            once(query.select.is_some())?;
                            query.select = Some(self.parse_select(tok.span)?);
                        }
                        "distinct" => {
                            once(query.distinct)?;
                            query.distinct = true;
                        }
                        "skip" => {
                            once(query.skip.is_some())?;
                            query.skip = Some(self.parse_usize_arg(clause, tok.span)?);
                        }
                        "take" => {
                            once(query.take.is_some())?;
                            query.take = Some(self.parse_usize_arg(clause, tok.span)?);
                        }
                        "page" => {
                            once(query.page)?;
                            query.page = true;
                        }
                        "cursor" => {
                            once(query.cursor.is_some())?;
                            let token = self.next().ok_or_else(|| CodecError::Syntax {
                                message: "expected a cursor token".into(),
                                span: tok.span,
                                hint: None,
                            })?;
                            query.cursor = Some(token.text.clone());
                        }
                        "count" | "exists" => {
                            once(query.terminal.is_some())?;
                            query.terminal = Some(if clause == "count" {
                                WireTerminal::Count
                            } else {
                                WireTerminal::Exists
                            });
                        }
                        _ => unreachable!(),
                    }
                    continue;
                }

                // Try host clause inline `key=value` / `keyword=value`.
                if let Some((lhs, rhs, rhs_quoted)) = split_inline_kv(tok)
                    && let Some(spec) = self.codec.lookup_clause(lhs)
                    && matches!(spec.kind, ClauseKind::KeyValue | ClauseKind::KeywordValue)
                {
                    let tok = self.next().unwrap();
                    if rhs.is_empty() && !rhs_quoted {
                        return Err(CodecError::Syntax {
                            message: format!("missing value for clause `{}` after `=`", spec.name),
                            span: tok.span,
                            hint: spec.value_hint.as_ref().map(|h| format!("expected <{h}>")),
                        });
                    }
                    self.record_value_clause(spec, rhs, tok.span, &mut clauses)?;
                    continue;
                }

                // Try host clause by keyword (`Flag`, `KeywordValue`, `KeyValue`, `NestedQuery`).
                if let Some(spec) = self.codec.lookup_clause(&tok.text) {
                    let kw = self.next().unwrap();
                    match spec.kind {
                        ClauseKind::Flag => {
                            if !spec.repeatable && clauses.flags.contains(&spec.name) {
                                return Err(CodecError::DuplicateClause {
                                    clause: spec.name.clone(),
                                    span: kw.span,
                                });
                            }
                            clauses.flags.insert(spec.name.clone());
                        }
                        ClauseKind::KeywordValue => {
                            let Some(val_tok) = self.next() else {
                                return Err(CodecError::Syntax {
                                    message: format!("expected a value after `{}`", spec.name),
                                    span: kw.span,
                                    hint: spec
                                        .value_hint
                                        .as_ref()
                                        .map(|h| format!("expected <{h}>")),
                                });
                            };
                            self.record_value_clause(
                                spec,
                                &val_tok.text,
                                val_tok.span,
                                &mut clauses,
                            )?;
                        }
                        ClauseKind::KeyValue => {
                            return Err(CodecError::Syntax {
                                message: format!(
                                    "clause `{}` requires `key=value` syntax",
                                    spec.name
                                ),
                                span: kw.span,
                                hint: Some(format!("write `{}=<value>`", spec.name)),
                            });
                        }
                        ClauseKind::NestedQuery => {
                            if !spec.repeatable && clauses.nested.contains_key(&spec.name) {
                                return Err(CodecError::DuplicateClause {
                                    clause: spec.name.clone(),
                                    span: kw.span,
                                });
                            }
                            let nested = self.parse_nested_clause(spec, kw.span)?;
                            clauses
                                .nested
                                .entry(spec.name.clone())
                                .or_default()
                                .push(nested);
                        }
                    }
                    continue;
                }
            }

            // Unrecognized token at top-level.
            let bad = self.next().unwrap();
            return Err(self.unknown_top_level_token(bad));
        }

        Ok(DecodedQuery {
            entity: self.entity.name.clone(),
            query,
            clauses,
        })
    }

    fn record_value_clause(
        &self,
        spec: &Clause,
        raw_val: &str,
        span: Span,
        clauses: &mut ClauseBag,
    ) -> Result<(), CodecError> {
        if !spec.repeatable && clauses.values.contains_key(&spec.name) {
            return Err(CodecError::DuplicateClause {
                clause: spec.name.clone(),
                span,
            });
        }
        let canonical = if spec.allowed_values.is_empty() {
            raw_val.to_owned()
        } else if let Some(found) = spec
            .allowed_values
            .iter()
            .find(|v| v.eq_ignore_ascii_case(raw_val))
        {
            found.clone()
        } else {
            let suggestion = closest_match(raw_val, spec.allowed_values.iter().map(String::as_str));
            return Err(CodecError::InvalidClauseValue {
                clause: spec.name.clone(),
                value: raw_val.to_owned(),
                allowed: spec.allowed_values.clone(),
                span,
                hint: suggestion.map(|s| format!("did you mean `{s}`?")),
            });
        };
        clauses
            .values
            .entry(spec.name.clone())
            .or_default()
            .push(canonical);
        Ok(())
    }

    fn parse_nested_clause(
        &mut self,
        spec: &Clause,
        kw_span: Span,
    ) -> Result<NestedClause, CodecError> {
        let Some(next_tok) = self.peek() else {
            return Err(CodecError::Syntax {
                message: format!("expected a target entity after `{}`", spec.name),
                span: kw_span,
                hint: Some("provide a registered entity name followed by nested clauses".into()),
            });
        };

        // Form 1: `having (target where ...)`
        if !next_tok.quoted && next_tok.text == "(" {
            let open_idx = self.pos;
            let close_idx = find_matching_paren(self.tokens, open_idx)?;
            let inner = &self.tokens[open_idx + 1..close_idx];
            self.pos = close_idx + 1;
            let Some((target_tok, rest)) = inner.split_first() else {
                return Err(CodecError::Syntax {
                    message: format!("empty nested query after `{}`", spec.name),
                    span: next_tok.span,
                    hint: Some("provide a target entity inside `(...)`".into()),
                });
            };
            let target_entry = self
                .codec
                .resolve_entity_entry(&target_tok.text, target_tok.span)?;
            let decoded = parse_query_inner(self.codec, target_entry, rest, self.nested_depth + 1)?;
            return Ok(NestedClause {
                keyword: spec.name.clone(),
                target: target_entry.name.clone(),
                query: Box::new(decoded),
            });
        }

        // Consume target entity token.
        let target_tok = self.next().unwrap();
        let target_entry = self
            .codec
            .resolve_entity_entry(&target_tok.text, target_tok.span)?;

        // Form 2: `having target (where ...)`
        if let Some(after_target) = self.peek()
            && !after_target.quoted
            && after_target.text == "("
        {
            let open_idx = self.pos;
            let close_idx = find_matching_paren(self.tokens, open_idx)?;
            let inner = &self.tokens[open_idx + 1..close_idx];
            self.pos = close_idx + 1;
            let decoded =
                parse_query_inner(self.codec, target_entry, inner, self.nested_depth + 1)?;
            return Ok(NestedClause {
                keyword: spec.name.clone(),
                target: target_entry.name.clone(),
                query: Box::new(decoded),
            });
        }

        // Form 3: Unparenthesized `having target where ...` until EOF or next NestedQuery clause.
        let start = self.pos;
        let mut paren_depth = 0usize;
        while let Some(tok) = self.peek() {
            if !tok.quoted {
                if tok.text == "(" {
                    paren_depth += 1;
                } else if tok.text == ")" {
                    paren_depth = paren_depth.saturating_sub(1);
                } else if paren_depth == 0
                    && let Some(other) = self.codec.lookup_clause(&tok.text)
                    && other.kind == ClauseKind::NestedQuery
                {
                    break;
                }
            }
            self.pos += 1;
        }
        let slice = &self.tokens[start..self.pos];
        let decoded = parse_query_inner(self.codec, target_entry, slice, self.nested_depth + 1)?;
        Ok(NestedClause {
            keyword: spec.name.clone(),
            target: target_entry.name.clone(),
            query: Box::new(decoded),
        })
    }

    fn parse_usize_arg(&mut self, clause: &str, kw_span: Span) -> Result<usize, CodecError> {
        let Some(tok) = self.next() else {
            return Err(CodecError::Syntax {
                message: format!("expected a non-negative integer after `{clause}`"),
                span: kw_span,
                hint: Some(format!("example: `{clause} 10`")),
            });
        };
        tok.text.parse::<usize>().map_err(|_| CodecError::Syntax {
            message: format!(
                "invalid value `{}` for `{clause}`: expected a non-negative integer",
                tok.text
            ),
            span: tok.span,
            hint: Some(format!("example: `{clause} 10`")),
        })
    }

    fn parse_select(&mut self, span: Span) -> Result<Vec<String>, CodecError> {
        self.field_list(
            "select",
            span,
            |f| f.project,
            |col, _, _| Ok(col.canonical.clone()),
        )
    }

    fn parse_orderby(&mut self, span: Span) -> Result<Vec<WireSort>, CodecError> {
        let mut seen = HashSet::new();
        self.field_list(
            "orderby",
            span,
            |f| f.sort,
            |col, span, dir| {
                if !seen.insert(col.canonical.as_str()) {
                    return Err(CodecError::DuplicateClause {
                        clause: format!("orderby {}", col.canonical),
                        span,
                    });
                }
                Ok(WireSort {
                    field: col.canonical.clone(),
                    dir,
                })
            },
        )
    }

    // The text tokenizer separates commas. CLI arguments may keep commas
    // inside a word or against either edge. Split only in a field list so
    // literal values and host arguments keep their original boundaries.
    fn field_list<R>(
        &mut self,
        clause: &'static str,
        span: Span,
        allows: fn(&linqr_wire::OfferedField) -> bool,
        mut item: impl FnMut(&'a ColumnEntry, Span, WireSortDir) -> Result<R, CodecError>,
    ) -> Result<Vec<R>, CodecError> {
        let mut fields = Vec::new();
        let mut pending = None;
        let mut comma = false;
        while let Some(tok) = self.peek() {
            if !comma && self.is_clause_boundary(tok) {
                break;
            }
            self.next();
            if tok.text.is_empty() {
                return Err(CodecError::Syntax {
                    message: format!("empty field name in `{clause}` list"),
                    span: tok.span,
                    hint: None,
                });
            }
            for piece in tok.text.split_inclusive(|c| !tok.quoted && c == ',') {
                let separator = !tok.quoted && piece.ends_with(',');
                let word = if separator {
                    &piece[..piece.len() - 1]
                } else {
                    piece
                };
                let direction = if clause == "orderby" && pending.is_some() && !tok.quoted {
                    match word {
                        d if d.eq_ignore_ascii_case("asc") => Some(WireSortDir::Asc),
                        d if d.eq_ignore_ascii_case("desc") => Some(WireSortDir::Desc),
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some((col, at)) = pending.take() {
                    fields.push(item(col, at, direction.unwrap_or(WireSortDir::Asc))?);
                }
                if word.is_empty() && (comma || fields.is_empty()) {
                    return Err(CodecError::Syntax {
                        message: format!("unexpected `,` in `{clause}` list"),
                        span: tok.span,
                        hint: Some("provide a column name before `,`".into()),
                    });
                }
                if !word.is_empty() && direction.is_none() {
                    let col = self.resolve_column(word, tok.span, clause, allows)?;
                    if separator {
                        fields.push(item(col, tok.span, WireSortDir::Asc)?);
                    } else {
                        pending = Some((col, tok.span));
                    }
                }
                comma = separator;
            }
        }
        if let Some((col, at)) = pending {
            fields.push(item(col, at, WireSortDir::Asc)?);
        }
        if fields.is_empty() {
            return Err(CodecError::Syntax {
                message: format!("expected at least one field name after `{clause}`"),
                span,
                hint: Some(format!(
                    "valid fields: {}",
                    self.entity.valid_field_names(allows).join(", ")
                )),
            });
        }
        if comma {
            return Err(CodecError::Syntax {
                message: format!("trailing `,` in `{clause}` list"),
                span: self.eof_span(),
                hint: Some("remove the trailing `,` or add another field".into()),
            });
        }
        Ok(fields)
    }

    fn is_clause_boundary(&self, tok: &Token) -> bool {
        if tok.quoted {
            return false;
        }
        if relational_clause(&tok.text).is_some() {
            return true;
        }
        if let Some((lhs, _, _)) = split_inline_kv(tok)
            && let Some(spec) = self.codec.lookup_clause(lhs)
            && matches!(spec.kind, ClauseKind::KeyValue | ClauseKind::KeywordValue)
        {
            return true;
        }
        if let Some(spec) = self.codec.lookup_clause(&tok.text) {
            if spec.kind == ClauseKind::KeyValue {
                return self.entity.lookup_column(&tok.text).is_none();
            }
            return true;
        }
        false
    }

    // =========================================================================
    // Filter Expression Parser (OR < AND < NOT < (...) < Predicate)
    // =========================================================================

    fn parse_or_expr(&mut self, depth: usize) -> Result<WireFilter, CodecError> {
        self.check_depth(depth)?;
        let first = self.parse_and_expr(depth)?;
        if !self.peek_keyword("or") {
            return Ok(first);
        }
        self.check_depth(depth + 1)?;
        let mut items = vec![first];
        while self.peek_keyword("or") {
            self.next();
            items.push(self.parse_and_expr(depth + 1)?);
        }
        Ok(WireFilter::Or { or: items })
    }

    fn parse_and_expr(&mut self, depth: usize) -> Result<WireFilter, CodecError> {
        self.check_depth(depth)?;
        let first = self.parse_not_expr(depth)?;
        if !self.peek_keyword("and") {
            return Ok(first);
        }
        self.check_depth(depth + 1)?;
        let mut items = vec![first];
        while self.peek_keyword("and") {
            self.next();
            items.push(self.parse_not_expr(depth + 1)?);
        }
        Ok(WireFilter::And { and: items })
    }

    fn parse_not_expr(&mut self, depth: usize) -> Result<WireFilter, CodecError> {
        self.check_depth(depth)?;
        if self.peek_keyword("not") {
            self.next();
            self.check_depth(depth + 1)?;
            let inner = self.parse_not_expr(depth + 1)?;
            return Ok(WireFilter::Not {
                not: Box::new(inner),
            });
        }
        self.parse_primary(depth)
    }

    fn parse_primary(&mut self, depth: usize) -> Result<WireFilter, CodecError> {
        self.check_depth(depth)?;
        let Some(tok) = self.peek() else {
            return Err(CodecError::Syntax {
                message: "expected a filter predicate".into(),
                span: self.eof_span(),
                hint: Some("example: `where field = value`".into()),
            });
        };

        if !tok.quoted && tok.text == "(" {
            let open = self.next().unwrap();
            self.check_depth(depth + 1)?;
            let inner = self.parse_or_expr(depth + 1)?;
            match self.next() {
                Some(close) if !close.quoted && close.text == ")" => return Ok(inner),
                Some(other) => {
                    return Err(CodecError::Syntax {
                        message: format!("expected `)` to close `(`, found `{}`", other.text),
                        span: other.span,
                        hint: Some("add a closing `)`".into()),
                    });
                }
                None => {
                    return Err(CodecError::Syntax {
                        message: "unclosed `(` in filter expression".into(),
                        span: open.span,
                        hint: Some("add a closing `)`".into()),
                    });
                }
            }
        }

        self.parse_predicate()
    }

    fn parse_predicate(&mut self) -> Result<WireFilter, CodecError> {
        let tok = self.next().ok_or_else(|| CodecError::Syntax {
            message: "expected a filter predicate".into(),
            span: self.eof_span(),
            hint: None,
        })?;

        // 1. Compact inline operator form (e.g. `status=up`, `working_set_mb>=500`, `name~chrome`).
        if let Some((field_raw, op, val_raw, val_quoted)) = split_inline_predicate(tok) {
            let col = self.resolve_column(field_raw, tok.span, "where", |f| f.filter)?;
            let (raw_val, quoted, val_span) = if val_raw.is_empty() && !val_quoted {
                // Allow `field= value` when operator is glued to field but space precedes value.
                let Some(next_tok) = self.next() else {
                    return Err(CodecError::Syntax {
                        message: format!("missing value after `{}`", tok.text),
                        span: tok.span,
                        hint: None,
                    });
                };
                (next_tok.text.as_str(), next_tok.quoted, next_tok.span)
            } else {
                (val_raw, val_quoted, tok.span)
            };
            let value = parse_op_value(col, op, raw_val, quoted, val_span)?;
            return Ok(WireFilter::Predicate {
                field: col.canonical.clone(),
                op,
                value: Some(value),
            });
        }

        // 2. Spaced predicate form (`<field> <op> [<value>]`).
        let col = self.resolve_column(&tok.text, tok.span, "where", |f| f.filter)?;
        let Some(op_tok) = self.next() else {
            return Err(CodecError::Syntax {
                message: format!("expected an operator after field `{}`", col.canonical),
                span: tok.span,
                hint: Some("try `=`, `!=`, `gt`, `lt`, `contains`, `in`, or `is null`".into()),
            });
        };

        let op = self.parse_wire_op(op_tok)?;
        match op {
            WireOp::IsNull | WireOp::IsNotNull => Ok(WireFilter::Predicate {
                field: col.canonical.clone(),
                op,
                value: None,
            }),
            WireOp::In => {
                let items = self.parse_in_list(col, op_tok.span)?;
                Ok(WireFilter::Predicate {
                    field: col.canonical.clone(),
                    op,
                    value: Some(Value::Array(items)),
                })
            }
            _ => {
                let Some(val_tok) = self.next() else {
                    return Err(CodecError::Syntax {
                        message: format!(
                            "expected a value after `{} {}`",
                            col.canonical, op_tok.text
                        ),
                        span: op_tok.span,
                        hint: None,
                    });
                };
                let value = parse_op_value(col, op, &val_tok.text, val_tok.quoted, val_tok.span)?;
                Ok(WireFilter::Predicate {
                    field: col.canonical.clone(),
                    op,
                    value: Some(value),
                })
            }
        }
    }

    fn parse_wire_op(&mut self, op_tok: &Token) -> Result<WireOp, CodecError> {
        if op_tok.quoted {
            return Err(CodecError::Syntax {
                message: format!(
                    "unexpected quoted token `{}` where operator was expected",
                    op_tok.text
                ),
                span: op_tok.span,
                hint: Some(
                    "use an unquoted operator such as `=`, `gt`, `contains`, `in`, or `is null`"
                        .into(),
                ),
            });
        }
        let lower = op_tok.text.to_ascii_lowercase();
        let op = match lower.as_str() {
            "=" | "==" | "eq" => WireOp::Eq,
            "!=" | "<>" | "ne" => WireOp::Ne,
            "<" | "lt" => WireOp::Lt,
            "<=" | "le" | "lte" => WireOp::Le,
            ">" | "gt" => WireOp::Gt,
            ">=" | "ge" | "gte" => WireOp::Ge,
            "in" => WireOp::In,
            "contains" | "~" | "like" => WireOp::Contains,
            "starts_with" | "startswith" => WireOp::StartsWith,
            "ends_with" | "endswith" => WireOp::EndsWith,
            "icontains" | "ilike" => WireOp::Icontains,
            "istarts_with" | "istartswith" => WireOp::IstartsWith,
            "iends_with" | "iendswith" => WireOp::IendsWith,
            "ieq" => WireOp::Ieq,
            "is_null" => WireOp::IsNull,
            "is_not_null" => WireOp::IsNotNull,
            "is" => {
                let Some(next_tok) = self.next() else {
                    return Err(CodecError::Syntax {
                        message: "expected `null` or `not null` after `is`".into(),
                        span: op_tok.span,
                        hint: Some("use `is null` or `is not null`".into()),
                    });
                };
                if !next_tok.quoted && next_tok.text.eq_ignore_ascii_case("null") {
                    WireOp::IsNull
                } else if !next_tok.quoted && next_tok.text.eq_ignore_ascii_case("not") {
                    let Some(null_tok) = self.next() else {
                        return Err(CodecError::Syntax {
                            message: "expected `null` after `is not`".into(),
                            span: next_tok.span,
                            hint: Some("use `is not null`".into()),
                        });
                    };
                    if !null_tok.quoted && null_tok.text.eq_ignore_ascii_case("null") {
                        WireOp::IsNotNull
                    } else {
                        return Err(CodecError::Syntax {
                            message: format!(
                                "expected `null` after `is not`, found `{}`",
                                null_tok.text
                            ),
                            span: null_tok.span,
                            hint: Some("use `is not null`".into()),
                        });
                    }
                } else {
                    return Err(CodecError::Syntax {
                        message: format!(
                            "expected `null` or `not null` after `is`, found `{}`",
                            next_tok.text
                        ),
                        span: next_tok.span,
                        hint: Some("use `is null` or `is not null`".into()),
                    });
                }
            }
            _ => {
                let suggestion = closest_match(
                    &op_tok.text,
                    [
                        "eq",
                        "ne",
                        "lt",
                        "le",
                        "lte",
                        "gt",
                        "ge",
                        "gte",
                        "in",
                        "contains",
                        "like",
                        "starts_with",
                        "ends_with",
                        "icontains",
                        "ilike",
                        "istarts_with",
                        "iends_with",
                        "ieq",
                        "is_null",
                        "is_not_null",
                    ],
                );
                return Err(CodecError::Syntax {
                    message: format!("unknown operator `{}`", op_tok.text),
                    span: op_tok.span,
                    hint: suggestion
                        .map(|s| format!("did you mean `{s}`?"))
                        .or_else(|| {
                            Some("expected `=`, `!=`, `lt`, `le`, `gt`, `ge`, `in`, `contains`, or `is null`".into())
                        }),
                });
            }
        };
        Ok(op)
    }

    fn parse_in_list(
        &mut self,
        col: &ColumnEntry,
        op_span: Span,
    ) -> Result<Vec<Value>, CodecError> {
        let mut values = Vec::new();

        // Parenthesized list: `field in (1, 2, 3)`
        if let Some(tok) = self.peek()
            && !tok.quoted
            && tok.text == "("
        {
            let open = self.next().unwrap();
            if let Some(next_tok) = self.peek()
                && !next_tok.quoted
                && next_tok.text == ")"
            {
                self.next();
                return Ok(values);
            }
            loop {
                let Some(item_tok) = self.next() else {
                    return Err(CodecError::Syntax {
                        message: "unclosed `(` in `in (...)` list".into(),
                        span: open.span,
                        hint: Some("add a closing `)`".into()),
                    });
                };
                if !item_tok.quoted && item_tok.text == ")" {
                    return Err(CodecError::Syntax {
                        message: "unexpected `)` after `,` in `in (...)` list".into(),
                        span: item_tok.span,
                        hint: None,
                    });
                }
                self.push_in_token(col, item_tok, &mut values)?;
                match self.peek() {
                    Some(sep) if !sep.quoted && sep.text == "," => {
                        self.next();
                    }
                    Some(sep) if !sep.quoted && sep.text == ")" => {
                        self.next();
                        break;
                    }
                    Some(other) => {
                        return Err(CodecError::Syntax {
                            message: format!(
                                "expected `,` or `)` in `in (...)` list, found `{}`",
                                other.text
                            ),
                            span: other.span,
                            hint: None,
                        });
                    }
                    None => {
                        return Err(CodecError::Syntax {
                            message: "unclosed `(` in `in (...)` list".into(),
                            span: open.span,
                            hint: Some("add a closing `)`".into()),
                        });
                    }
                }
            }
            return Ok(values);
        }

        // Bare comma-separated list: `field in 1,2,3` or `field in 1, 2, 3`
        let Some(first) = self.next() else {
            return Err(CodecError::Syntax {
                message: "expected value list after `in`".into(),
                span: op_span,
                hint: Some("example: `in (1, 2, 3)` or `in 1,2,3`".into()),
            });
        };
        self.push_in_token(col, first, &mut values)?;

        while let Some(sep) = self.peek() {
            if !sep.quoted && sep.text == "," {
                let comma = self.next().unwrap();
                let Some(item_tok) = self.next() else {
                    return Err(CodecError::Syntax {
                        message: "expected value after `,` in `in` list".into(),
                        span: comma.span,
                        hint: None,
                    });
                };
                self.push_in_token(col, item_tok, &mut values)?;
            } else {
                break;
            }
        }

        Ok(values)
    }

    fn push_in_token(
        &mut self,
        col: &ColumnEntry,
        tok: &Token,
        values: &mut Vec<Value>,
    ) -> Result<(), CodecError> {
        if !tok.quoted && tok.text.contains(',') {
            for piece in tok.text.split(',') {
                if piece.is_empty() {
                    return Err(CodecError::Syntax {
                        message: "empty value in `in` list".into(),
                        span: tok.span,
                        hint: None,
                    });
                }
                self.check_in_limit()?;
                values.push(parse_literal(col, piece, false, tok.span, false)?);
            }
        } else {
            self.check_in_limit()?;
            values.push(parse_literal(col, &tok.text, tok.quoted, tok.span, false)?);
        }
        Ok(())
    }

    fn check_in_limit(&mut self) -> Result<(), CodecError> {
        self.in_values_total += 1;
        if self.in_values_total > MAX_IN_VALUES {
            return Err(CodecError::Complexity {
                message: format!("`in` lists exceed maximum total of {MAX_IN_VALUES} values"),
            });
        }
        Ok(())
    }

    fn check_depth(&self, depth: usize) -> Result<(), CodecError> {
        if depth > MAX_FILTER_DEPTH {
            return Err(CodecError::Complexity {
                message: format!("filter nesting exceeds maximum depth of {MAX_FILTER_DEPTH}"),
            });
        }
        Ok(())
    }

    fn peek_keyword(&self, kw: &str) -> bool {
        self.peek()
            .is_some_and(|t| !t.quoted && t.text.eq_ignore_ascii_case(kw))
    }

    fn resolve_column(
        &self,
        field: &str,
        span: Span,
        clause: &'static str,
        allows: fn(&linqr_wire::OfferedField) -> bool,
    ) -> Result<&'a ColumnEntry, CodecError> {
        if let Some(col) = self.entity.lookup_column(field) {
            if allows(&col.field) || !self.entity.delivery_supports_clause(clause) {
                return Ok(col);
            }
            return Err(CodecError::DisallowedField {
                entity: self.entity.name.clone(),
                field: col.canonical.clone(),
                clause,
                valid_fields: self.entity.valid_field_names(allows),
                span,
            });
        }
        let valid_fields = self.entity.valid_field_names(allows);
        let suggestion = closest_match(field, valid_fields.iter().map(String::as_str));
        Err(CodecError::UnknownField {
            entity: self.entity.name.clone(),
            field: field.to_owned(),
            suggestion,
            valid_fields,
            span,
        })
    }

    fn unknown_top_level_token(&self, tok: &Token) -> CodecError {
        // Suggest against relational clause keywords + registered host clauses.
        let candidates = RESERVED_KEYWORDS
            .iter()
            .copied()
            .filter(|kw| self.entity.offers(kw))
            .chain(self.codec.clauses.iter().flat_map(|c| {
                std::iter::once(c.name.as_str()).chain(c.aliases.iter().map(String::as_str))
            }));
        let lookup_word = split_inline_kv(tok).map_or(tok.text.as_str(), |(lhs, _, _)| lhs);
        let suggestion = closest_match(lookup_word, candidates);

        // Helpful hint if the user wrote a predicate without `where`.
        let hint = if split_inline_predicate(tok)
            .is_some_and(|(lhs, _, _, _)| self.entity.lookup_column(lhs).is_some())
            || (self.entity.lookup_column(&tok.text).is_some() && self.peek_at(0).is_some())
        {
            Some("did you forget `where` before this filter predicate?".into())
        } else {
            None
        };

        CodecError::UnknownToken {
            token: tok.text.clone(),
            suggestion,
            span: tok.span,
            hint,
        }
    }
}

pub(crate) fn relational_clause(word: &str) -> Option<&'static str> {
    Some(match word.to_ascii_lowercase().as_str() {
        "where" => "where",
        "orderby" | "order_by" | "sortby" | "sort_by" => "orderby",
        "select" | "fields" => "select",
        "distinct" => "distinct",
        "skip" | "offset" => "skip",
        "take" | "limit" | "top" => "take",
        "page" => "page",
        "cursor" => "cursor",
        "count" => "count",
        "exists" => "exists",
        _ => return None,
    })
}

fn split_inline_kv(tok: &Token) -> Option<(&str, &str, bool)> {
    let prefix = tok.unquoted_prefix();
    let eq_idx = prefix.find('=')?;
    if eq_idx == 0 {
        return None;
    }
    // Exclude comparison operators like `!=`, `<=`, `>=`, `==`.
    let prev = prefix.as_bytes()[eq_idx - 1];
    if matches!(prev, b'!' | b'<' | b'>' | b'=') {
        return None;
    }
    if prefix.as_bytes().get(eq_idx + 1) == Some(&b'=') {
        return None;
    }
    let lhs = &tok.text[..eq_idx];
    let rhs = &tok.text[eq_idx + 1..];
    let rhs_quoted = tok.is_quoted_at(eq_idx + 1);
    Some((lhs, rhs, rhs_quoted))
}

fn split_inline_predicate(tok: &Token) -> Option<(&str, WireOp, &str, bool)> {
    let prefix = tok.unquoted_prefix();
    let bytes = prefix.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let two = bytes.get(i..i + 2);
        let matched = match two {
            Some(b"!=") | Some(b"<>") => Some((WireOp::Ne, 2)),
            Some(b"==") => Some((WireOp::Eq, 2)),
            Some(b"<=") => Some((WireOp::Le, 2)),
            Some(b">=") => Some((WireOp::Ge, 2)),
            _ => match bytes[i] {
                b'=' => Some((WireOp::Eq, 1)),
                b'<' => Some((WireOp::Lt, 1)),
                b'>' => Some((WireOp::Gt, 1)),
                b'~' => Some((WireOp::Contains, 1)),
                _ => None,
            },
        };
        if let Some((op, len)) = matched {
            if i == 0 {
                return None;
            }
            let lhs = &tok.text[..i];
            let rhs = &tok.text[i + len..];
            let rhs_quoted = tok.is_quoted_at(i + len);
            return Some((lhs, op, rhs, rhs_quoted));
        }
        i += 1;
    }
    None
}

fn find_matching_paren(tokens: &[Token], open_idx: usize) -> Result<usize, CodecError> {
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        if !tok.quoted {
            if tok.text == "(" {
                depth += 1;
            } else if tok.text == ")" {
                depth -= 1;
                if depth == 0 {
                    return Ok(idx);
                }
            }
        }
    }
    Err(CodecError::Syntax {
        message: "unclosed `(` in nested query".into(),
        span: tokens[open_idx].span,
        hint: Some("add a closing `)`".into()),
    })
}

fn parse_op_value(
    col: &ColumnEntry,
    op: WireOp,
    raw: &str,
    quoted: bool,
    span: Span,
) -> Result<Value, CodecError> {
    let is_string_op = matches!(
        op,
        WireOp::Contains
            | WireOp::StartsWith
            | WireOp::EndsWith
            | WireOp::Icontains
            | WireOp::IstartsWith
            | WireOp::IendsWith
            | WireOp::Ieq
    );
    if is_string_op {
        if col.field.column.ty != ColType::Text {
            return Err(CodecError::InvalidLiteral {
                field: col.canonical.clone(),
                expected: "text column for string matching operator".into(),
                raw: raw.to_owned(),
                span,
            });
        }
        return Ok(Value::String(raw.to_owned()));
    }
    parse_literal(col, raw, quoted, span, true)
}

fn parse_literal(
    col: &ColumnEntry,
    raw: &str,
    quoted: bool,
    span: Span,
    allow_null: bool,
) -> Result<Value, CodecError> {
    if !quoted && raw.eq_ignore_ascii_case("null") {
        if col.field.column.nullable && allow_null {
            return Ok(Value::Null);
        }
        if col.field.column.ty != ColType::Text {
            return Err(CodecError::InvalidLiteral {
                field: col.canonical.clone(),
                expected: if col.field.column.nullable {
                    "non-null literal".into()
                } else {
                    "non-null value (column is not nullable)".into()
                },
                raw: raw.to_owned(),
                span,
            });
        }
    }

    match col.field.column.ty {
        ColType::Bool => match raw.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Ok(Value::Bool(true)),
            "false" | "0" | "no" => Ok(Value::Bool(false)),
            _ => Err(CodecError::InvalidLiteral {
                field: col.canonical.clone(),
                expected: "boolean (true/false/yes/no/1/0)".into(),
                raw: raw.to_owned(),
                span,
            }),
        },
        ColType::I64 => {
            let v = raw.parse::<i64>().map_err(|_| CodecError::InvalidLiteral {
                field: col.canonical.clone(),
                expected: "signed integer".into(),
                raw: raw.to_owned(),
                span,
            })?;
            if let ScalarDomain::Signed { min, max } = col.field.column.domain
                && (v < min || v > max)
            {
                return Err(CodecError::InvalidLiteral {
                    field: col.canonical.clone(),
                    expected: format!("signed integer in [{min}, {max}]"),
                    raw: raw.to_owned(),
                    span,
                });
            }
            Ok(Value::from(v))
        }
        ColType::U64 => {
            let v = raw.parse::<u64>().map_err(|_| CodecError::InvalidLiteral {
                field: col.canonical.clone(),
                expected: "unsigned integer".into(),
                raw: raw.to_owned(),
                span,
            })?;
            if let ScalarDomain::Unsigned { min, max } = col.field.column.domain
                && (v < min || v > max)
            {
                return Err(CodecError::InvalidLiteral {
                    field: col.canonical.clone(),
                    expected: format!("unsigned integer in [{min}, {max}]"),
                    raw: raw.to_owned(),
                    span,
                });
            }
            Ok(Value::from(v))
        }
        ColType::F64 => {
            let trimmed = raw.trim();
            let normalized =
                normalize_json_float(trimmed).ok_or_else(|| CodecError::InvalidLiteral {
                    field: col.canonical.clone(),
                    expected: "finite floating-point number".into(),
                    raw: raw.to_owned(),
                    span,
                })?;
            let num: Number =
                serde_json::from_str(&normalized).map_err(|_| CodecError::InvalidLiteral {
                    field: col.canonical.clone(),
                    expected: "finite floating-point number".into(),
                    raw: raw.to_owned(),
                    span,
                })?;
            Ok(Value::Number(num))
        }
        ColType::Text => Ok(Value::String(raw.to_owned())),
        ColType::Sym => {
            let variants = col.field.column.variants.unwrap_or(&[]);
            if let Some(&exact) = variants.iter().find(|&&v| v == raw) {
                return Ok(Value::String(exact.to_owned()));
            }
            if let Some(&ci) = variants.iter().find(|&&v| v.eq_ignore_ascii_case(raw)) {
                return Ok(Value::String(ci.to_owned()));
            }
            Err(CodecError::InvalidLiteral {
                field: col.canonical.clone(),
                expected: format!("one of [{}]", variants.join(", ")),
                raw: raw.to_owned(),
                span,
            })
        }
        ColType::Timestamp => {
            if !quoted && let Ok(ts) = raw.parse::<i64>() {
                return Ok(Value::from(ts));
            }
            Ok(Value::String(raw.to_owned()))
        }
        ColType::Bytes | ColType::Date | ColType::Uuid | ColType::Decimal => {
            Ok(Value::String(raw.to_owned()))
        }
        _ => Ok(Value::String(raw.to_owned())),
    }
}

/// Normalize decimal/float syntax to strict JSON number syntax while preserving
/// exact digit spelling for `serde_json/arbitrary_precision` validation.
fn normalize_json_float(raw: &str) -> Option<Cow<'_, str>> {
    if raw.is_empty() || !raw.is_ascii() {
        return None;
    }
    let (neg, body) = if let Some(rest) = raw.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = raw.strip_prefix('+') {
        (false, rest)
    } else {
        (false, raw)
    };
    if body.is_empty() {
        return None;
    }
    let needs_zero = body.starts_with('.');
    let normalized: Cow<'_, str> = if needs_zero {
        Cow::Owned(format!("{}0{body}", if neg { "-" } else { "" }))
    } else if raw.starts_with('+') {
        Cow::Borrowed(body)
    } else {
        Cow::Borrowed(raw)
    };
    let s = normalized
        .as_ref()
        .strip_prefix('-')
        .unwrap_or(normalized.as_ref());
    let (mantissa, exp) = match s.find(['e', 'E']) {
        Some(idx) => (&s[..idx], Some(&s[idx + 1..])),
        None => (s, None),
    };
    let (int_part, frac_part) = match mantissa.find('.') {
        Some(idx) => (&mantissa[..idx], Some(&mantissa[idx + 1..])),
        None => (mantissa, None),
    };
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if int_part.len() > 1 && int_part.starts_with('0') {
        return None;
    }
    if let Some(frac) = frac_part
        && (frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    if let Some(exp) = exp {
        let digits = exp.strip_prefix(['+', '-']).unwrap_or(exp);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    Some(normalized)
}
