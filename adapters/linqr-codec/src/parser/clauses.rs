use super::literals::*;
use super::*;
use linqr_wire::{WireAggOp, WireAggregate};
use std::collections::BTreeMap;
type Measures = BTreeMap<String, WireAggregate>;

impl<'a> Parser<'a> {
    pub(super) fn parse_top_level(&mut self) -> Result<DecodedQuery, CodecError> {
        let mut query = WireQuery::default();
        let mut clauses = ClauseBag::default();
        while let Some(tok) = self.peek() {
            if !tok.quoted {
                if let Some(clause) = self.clause(&tok.text) {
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
                            once(
                                query.filter.is_some()
                                    && !self.codec.ergonomics.merge_multiple_where,
                            )?;
                            let next = self.parse_or_expr(1)?;
                            query.filter = Some(match query.filter.take() {
                                None => next,
                                Some(previous) => {
                                    let mut and = match previous {
                                        WireFilter::And { and } => and,
                                        other => vec![other],
                                    };
                                    match next {
                                        WireFilter::And { and: more } => and.extend(more),
                                        other => and.push(other),
                                    }
                                    WireFilter::And { and }
                                }
                            });
                        }
                        "group_by" => {
                            once(query.group_by.is_some())?;
                            query.group_by = Some(self.field_list(
                                clause,
                                tok.span,
                                |f| f.filter && f.sort && f.project,
                                None,
                                |name, _, _| Ok(name),
                            )?);
                        }
                        "aggregate" => {
                            once(query.aggregate.is_some())?;
                            query.aggregate = Some(self.measures(tok.span)?);
                        }
                        "per_group" => {
                            once(query.per_group.is_some())?;
                            query.per_group = Some(self.parse_per_group(tok.span)?);
                        }
                        "orderby" => {
                            once(!query.order_by.is_empty())?;
                            query.order_by =
                                self.parse_orderby(tok.span, query.aggregate.as_ref())?;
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

    fn parse_per_group(
        &mut self,
        kw_span: Span,
    ) -> Result<linqr_wire::WireGroupWindow, CodecError> {
        let group_by = self.parse_select(kw_span)?;
        let Some(ob_tok) = self.peek() else {
            return Err(CodecError::Syntax {
                message: "per_group requires `orderby <columns> take <n>`".into(),
                span: kw_span,
                hint: Some("write `per_group <key> orderby <col desc> take <n>`".into()),
            });
        };
        if ob_tok.quoted || relational_clause(&ob_tok.text) != Some("orderby") {
            return Err(CodecError::Syntax {
                message: "expected `orderby` after `per_group` keys".into(),
                span: ob_tok.span,
                hint: Some("write `per_group <key> orderby <col desc> take <n>`".into()),
            });
        }
        let ob_span = self.next().unwrap().span;
        let order_by = self.parse_orderby(ob_span, None)?;

        let mut skip = None;
        if let Some(tok) = self.peek()
            && !tok.quoted
            && self.clause(&tok.text) == Some("skip")
        {
            let skip_span = self.next().unwrap().span;
            skip = Some(self.parse_usize_arg("skip", skip_span)?);
        }

        let Some(take_tok) = self.peek() else {
            return Err(CodecError::Syntax {
                message: "per_group requires `take <n>`".into(),
                span: kw_span,
                hint: Some("write `per_group <key> orderby <col desc> take <n>`".into()),
            });
        };
        if take_tok.quoted || relational_clause(&take_tok.text) != Some("take") {
            return Err(CodecError::Syntax {
                message: "expected `take <n>` in `per_group` clause".into(),
                span: take_tok.span,
                hint: Some("write `per_group <key> orderby <col desc> take <n>`".into()),
            });
        }
        let take_span = self.next().unwrap().span;
        let take = self.parse_usize_arg("take", take_span)?;
        Ok(linqr_wire::WireGroupWindow {
            group_by,
            order_by,
            skip,
            take,
        })
    }

    fn clause(&self, word: &str) -> Option<&'static str> {
        if self.codec.ergonomics.analytics {
            if word.eq_ignore_ascii_case("groupby") || word.eq_ignore_ascii_case("group_by") {
                return Some("group_by");
            }
            if word.eq_ignore_ascii_case("aggregate") {
                return Some("aggregate");
            }
        }
        relational_clause(word)
    }

    fn measures(&mut self, span: Span) -> Result<Measures, CodecError> {
        let bad = |span| CodecError::Syntax {
            message: "expected count or a named aggregate map".into(),
            span,
            hint: Some(
                r#"try aggregate count or aggregate '{"total":{"op":"sum","field":"amount"}}'"#
                    .into(),
            ),
        };
        let tok = self.next().ok_or_else(|| bad(span))?;
        if tok.text.eq_ignore_ascii_case("count") {
            return Ok(BTreeMap::from([(
                "count".into(),
                WireAggregate {
                    op: WireAggOp::Count,
                    field: None,
                },
            )]));
        }
        let mut measures: Measures = serde_json::from_str(&tok.text).map_err(|_| bad(tok.span))?;
        if measures.is_empty() {
            return Err(bad(tok.span));
        }
        for measure in measures.values_mut() {
            match (measure.op, measure.field.as_mut()) {
                (WireAggOp::Count, None) => {}
                (WireAggOp::Count, Some(_)) | (_, None) => return Err(bad(tok.span)),
                (_, Some(field)) => {
                    let col = self
                        .resolve_column(field, tok.span, "aggregate", |f| f.filter && f.project)?;
                    field.clone_from(&col.canonical);
                }
            }
        }
        Ok(measures)
    }

    fn parse_select(&mut self, span: Span) -> Result<Vec<String>, CodecError> {
        self.field_list("select", span, |f| f.project, None, |name, _, _| Ok(name))
    }

    fn parse_orderby(
        &mut self,
        span: Span,
        measures: Option<&Measures>,
    ) -> Result<Vec<WireSort>, CodecError> {
        let mut seen = HashSet::new();
        self.field_list(
            "orderby",
            span,
            |f| f.sort,
            measures,
            |name, span, dir| {
                if !seen.insert(name.clone()) {
                    return Err(CodecError::DuplicateClause {
                        clause: format!("orderby {name}"),
                        span,
                    });
                }
                Ok(WireSort { field: name, dir })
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
        measures: Option<&Measures>,
        mut item: impl FnMut(String, Span, WireSortDir) -> Result<R, CodecError>,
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
                    let col = if measures.is_some_and(|m| m.contains_key(word)) {
                        word.to_owned()
                    } else {
                        self.resolve_column(word, tok.span, clause, allows)?
                            .canonical
                            .clone()
                    };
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
        if self.clause(&tok.text).is_some() {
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
}

pub(crate) fn relational_clause(word: &str) -> Option<&'static str> {
    Some(match word.to_ascii_lowercase().as_str() {
        "where" => "where",
        "per_group" | "pergroup" => "per_group",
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
