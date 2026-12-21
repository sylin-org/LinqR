//! Recursive-descent parser compiling shell-tokenized LinqR + host dialect
//! queries into [`DecodedQuery`] and genuine [`linqr_wire::WireQuery`].

use crate::tokenizer::Token;
use crate::{
    ClauseBag, ClauseKind, ClauseSpec, Codec, CodecError, ColumnEntry, DecodedQuery, EntityEntry,
    NestedClause, RESERVED_KEYWORDS, Span, closest_match,
};
use linqr::entity::{ColType, ScalarDomain};
use linqr_wire::{
    MAX_FILTER_DEPTH, MAX_IN_VALUES, WireFilter, WireOp, WireQuery, WireSort, WireSortDir,
    WireTerminal,
};
use serde_json::{Number, Value};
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
        let mut seen_where = false;
        let mut seen_orderby = false;
        let mut seen_select = false;
        let mut seen_distinct = false;
        let mut seen_skip = false;
        let mut seen_take = false;
        let mut seen_terminal = false;

        while let Some(tok) = self.peek() {
            if !tok.quoted {
                let lower = tok.text.to_ascii_lowercase();
                match lower.as_str() {
                    "where" => {
                        let kw = self.next().unwrap();
                        if seen_where {
                            return Err(CodecError::DuplicateClause {
                                clause: "where".into(),
                                span: kw.span,
                            });
                        }
                        seen_where = true;
                        let filter = self.parse_or_expr(1)?;
                        query.filter = Some(filter);
                        continue;
                    }
                    "orderby" | "order_by" | "sortby" | "sort_by" => {
                        let kw = self.next().unwrap();
                        if seen_orderby {
                            return Err(CodecError::DuplicateClause {
                                clause: "orderby".into(),
                                span: kw.span,
                            });
                        }
                        seen_orderby = true;
                        query.order_by = self.parse_orderby(kw.span)?;
                        continue;
                    }
                    "select" | "fields" => {
                        let kw = self.next().unwrap();
                        if seen_select {
                            return Err(CodecError::DuplicateClause {
                                clause: "select".into(),
                                span: kw.span,
                            });
                        }
                        seen_select = true;
                        query.select = Some(self.parse_select(kw.span)?);
                        continue;
                    }
                    "distinct" => {
                        let kw = self.next().unwrap();
                        if seen_distinct {
                            return Err(CodecError::DuplicateClause {
                                clause: "distinct".into(),
                                span: kw.span,
                            });
                        }
                        seen_distinct = true;
                        query.distinct = true;
                        continue;
                    }
                    "skip" | "offset" => {
                        let kw = self.next().unwrap();
                        if seen_skip {
                            return Err(CodecError::DuplicateClause {
                                clause: "skip".into(),
                                span: kw.span,
                            });
                        }
                        seen_skip = true;
                        query.skip = Some(self.parse_usize_arg("skip", kw.span)?);
                        continue;
                    }
                    "take" | "limit" | "top" => {
                        let kw = self.next().unwrap();
                        if seen_take {
                            return Err(CodecError::DuplicateClause {
                                clause: "take".into(),
                                span: kw.span,
                            });
                        }
                        seen_take = true;
                        query.take = Some(self.parse_usize_arg("take", kw.span)?);
                        continue;
                    }
                    "count" => {
                        let kw = self.next().unwrap();
                        if seen_terminal {
                            return Err(CodecError::DuplicateClause {
                                clause: "count".into(),
                                span: kw.span,
                            });
                        }
                        seen_terminal = true;
                        query.terminal = Some(WireTerminal::Count);
                        continue;
                    }
                    "exists" => {
                        let kw = self.next().unwrap();
                        if seen_terminal {
                            return Err(CodecError::DuplicateClause {
                                clause: "exists".into(),
                                span: kw.span,
                            });
                        }
                        seen_terminal = true;
                        query.terminal = Some(WireTerminal::Exists);
                        continue;
                    }
                    _ => {}
                }

                // Try host clause inline `key=value` / `keyword=value`.
                if let Some((lhs, rhs, rhs_quoted)) = split_inline_kv(tok)
                    && let Some(spec) = self.codec.lookup_clause(lhs)
                    && matches!(spec.kind, ClauseKind::KeyValue | ClauseKind::KeywordValue)
                {
                    let tok = self.next().unwrap();
                    if rhs.is_empty() && !rhs_quoted {
                        return Err(CodecError::Syntax {
                            message: format!(
                                "missing value for clause `{}` after `=`",
                                spec.name
                            ),
                            span: tok.span,
                            hint: spec
                                .value_hint
                                .as_ref()
                                .map(|h| format!("expected <{h}>")),
                        });
                    }
                    self.record_value_clause(spec, rhs, tok.span, &mut clauses)?;
                    continue;
                }

                // Try host clause by keyword (`Flag`, `KeywordValue`, `KeyValue` with space sep, `NestedQuery`).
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
                            if !spec.allow_space_sep {
                                return Err(CodecError::Syntax {
                                    message: format!(
                                        "clause `{}` requires `key=value` syntax",
                                        spec.name
                                    ),
                                    span: kw.span,
                                    hint: Some(format!("write `{}=<value>`", spec.name)),
                                });
                            }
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
        spec: &ClauseSpec,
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
            let suggestion = closest_match(
                raw_val,
                spec.allowed_values.iter().map(String::as_str),
            );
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
        spec: &ClauseSpec,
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

    fn parse_select(&mut self, kw_span: Span) -> Result<Vec<String>, CodecError> {
        let mut fields = Vec::new();
        let mut expect_field = true;

        while let Some(tok) = self.peek() {
            if !expect_field {
                if !tok.quoted && tok.text == "," {
                    self.next();
                    expect_field = true;
                    continue;
                }
                if self.is_clause_boundary(tok) {
                    break;
                }
            } else if !tok.quoted && tok.text == "," {
                return Err(CodecError::Syntax {
                    message: "unexpected `,` in `select` list".into(),
                    span: tok.span,
                    hint: Some("provide a column name before `,`".into()),
                });
            } else if fields.is_empty() && self.is_clause_boundary(tok) {
                break;
            }

            let tok = self.next().unwrap();
            if !tok.quoted && tok.text.contains(',') {
                for piece in tok.text.split(',') {
                    if piece.is_empty() {
                        return Err(CodecError::Syntax {
                            message: "empty field name in `select` list".into(),
                            span: tok.span,
                            hint: None,
                        });
                    }
                    let col = self.resolve_column(piece, tok.span)?;
                    fields.push(col.canonical.clone());
                }
            } else {
                let col = self.resolve_column(&tok.text, tok.span)?;
                fields.push(col.canonical.clone());
            }
            expect_field = false;
        }

        if fields.is_empty() {
            return Err(CodecError::Syntax {
                message: "expected at least one field name after `select`".into(),
                span: kw_span,
                hint: Some(format!(
                    "valid fields: {}",
                    self.entity.valid_field_names().join(", ")
                )),
            });
        }
        if expect_field {
            return Err(CodecError::Syntax {
                message: "trailing `,` in `select` list".into(),
                span: self.eof_span(),
                hint: Some("remove the trailing `,` or add another field".into()),
            });
        }

        Ok(fields)
    }

    fn parse_orderby(&mut self, kw_span: Span) -> Result<Vec<WireSort>, CodecError> {
        let mut sorts = Vec::new();
        let mut seen_fields: HashSet<String> = HashSet::new();
        let mut expect_field = true;

        while let Some(tok) = self.peek() {
            if !expect_field {
                if !tok.quoted && tok.text == "," {
                    self.next();
                    expect_field = true;
                    continue;
                }
                if self.is_clause_boundary(tok) {
                    break;
                }
            } else if !tok.quoted && tok.text == "," {
                return Err(CodecError::Syntax {
                    message: "unexpected `,` in `orderby` list".into(),
                    span: tok.span,
                    hint: Some("provide a column name before `,`".into()),
                });
            } else if sorts.is_empty() && self.is_clause_boundary(tok) {
                break;
            }

            let tok = self.next().unwrap();
            let pieces: Vec<&str> = if !tok.quoted && tok.text.contains(',') {
                tok.text.split(',').collect()
            } else {
                vec![tok.text.as_str()]
            };

            for (idx, piece) in pieces.iter().enumerate() {
                if piece.is_empty() {
                    return Err(CodecError::Syntax {
                        message: "empty field name in `orderby` list".into(),
                        span: tok.span,
                        hint: None,
                    });
                }
                let col = self.resolve_column(piece, tok.span)?;
                if !seen_fields.insert(col.canonical.clone()) {
                    return Err(CodecError::DuplicateClause {
                        clause: format!("orderby {}", col.canonical),
                        span: tok.span,
                    });
                }
                let is_last = idx + 1 == pieces.len();
                let dir = if is_last {
                    match self.peek() {
                        Some(d) if !d.quoted && d.text.eq_ignore_ascii_case("asc") => {
                            self.next();
                            WireSortDir::Asc
                        }
                        Some(d) if !d.quoted && d.text.eq_ignore_ascii_case("desc") => {
                            self.next();
                            WireSortDir::Desc
                        }
                        _ => WireSortDir::Asc,
                    }
                } else {
                    WireSortDir::Asc
                };
                sorts.push(WireSort {
                    field: col.canonical.clone(),
                    dir,
                });
            }
            expect_field = false;
        }

        if sorts.is_empty() {
            return Err(CodecError::Syntax {
                message: "expected at least one field name after `orderby`".into(),
                span: kw_span,
                hint: Some(format!(
                    "valid fields: {}",
                    self.entity.valid_field_names().join(", ")
                )),
            });
        }
        if expect_field {
            return Err(CodecError::Syntax {
                message: "trailing `,` in `orderby` list".into(),
                span: self.eof_span(),
                hint: Some("remove the trailing `,` or add another sort field".into()),
            });
        }

        Ok(sorts)
    }

    fn is_clause_boundary(&self, tok: &Token) -> bool {
        if tok.quoted {
            return false;
        }
        if is_relational_clause_keyword(&tok.text) {
            return true;
        }
        if let Some((lhs, _, _)) = split_inline_kv(tok)
            && let Some(spec) = self.codec.lookup_clause(lhs)
            && matches!(spec.kind, ClauseKind::KeyValue | ClauseKind::KeywordValue)
        {
            return true;
        }
        if let Some(spec) = self.codec.lookup_clause(&tok.text) {
            if spec.kind == ClauseKind::KeyValue && !spec.allow_space_sep {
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
            let col = self.resolve_column(field_raw, tok.span)?;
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
        let col = self.resolve_column(&tok.text, tok.span)?;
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
                message: format!("unexpected quoted token `{}` where operator was expected", op_tok.text),
                span: op_tok.span,
                hint: Some("use an unquoted operator such as `=`, `gt`, `contains`, `in`, or `is null`".into()),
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
                            message: format!("expected `null` after `is not`, found `{}`", null_tok.text),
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
                message: format!(
                    "`in` lists exceed maximum total of {MAX_IN_VALUES} values"
                ),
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

    fn resolve_column(&self, field: &str, span: Span) -> Result<&'a ColumnEntry, CodecError> {
        if let Some(col) = self.entity.lookup_column(field) {
            return Ok(col);
        }
        let valid_fields = self.entity.valid_field_names();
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
        let candidates = RESERVED_KEYWORDS.iter().copied().chain(
            self.codec.clauses.iter().flat_map(|c| {
                std::iter::once(c.name.as_str()).chain(c.aliases.iter().map(String::as_str))
            }),
        );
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

fn is_relational_clause_keyword(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "where"
            | "orderby"
            | "order_by"
            | "sortby"
            | "sort_by"
            | "select"
            | "fields"
            | "distinct"
            | "skip"
            | "offset"
            | "take"
            | "limit"
            | "top"
            | "count"
            | "exists"
    )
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
        if col.def.ty != ColType::Text {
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
        if col.def.nullable && allow_null {
            return Ok(Value::Null);
        }
        if col.def.ty != ColType::Text {
            return Err(CodecError::InvalidLiteral {
                field: col.canonical.clone(),
                expected: if col.def.nullable {
                    "non-null literal".into()
                } else {
                    "non-null value (column is not nullable)".into()
                },
                raw: raw.to_owned(),
                span,
            });
        }
    }

    match col.def.ty {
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
            if let ScalarDomain::Signed { min, max } = col.def.domain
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
            if let ScalarDomain::Unsigned { min, max } = col.def.domain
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
            let f = raw
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(|| CodecError::InvalidLiteral {
                    field: col.canonical.clone(),
                    expected: "finite floating-point number".into(),
                    raw: raw.to_owned(),
                    span,
                })?;
            let normalized = if f == 0.0 { 0.0 } else { f };
            let num = Number::from_f64(normalized).ok_or_else(|| CodecError::InvalidLiteral {
                field: col.canonical.clone(),
                expected: "finite floating-point number".into(),
                raw: raw.to_owned(),
                span,
            })?;
            Ok(Value::Number(num))
        }
        ColType::Text => Ok(Value::String(raw.to_owned())),
        ColType::Sym => {
            let variants = col.def.variants.unwrap_or(&[]);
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
            if !quoted
                && let Ok(ts) = raw.parse::<i64>()
            {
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
