use super::literals::*;
use super::*;

impl<'a> Parser<'a> {
    pub(super) fn parse_or_expr(&mut self, depth: usize) -> Result<WireFilter, CodecError> {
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

    fn string_op(&self, op: WireOp) -> WireOp {
        if !self.codec.ergonomics.case_insensitive_string_ops {
            return op;
        }
        match op {
            WireOp::Contains => WireOp::Icontains,
            WireOp::StartsWith => WireOp::IstartsWith,
            WireOp::EndsWith => WireOp::IendsWith,
            _ => op,
        }
    }

    fn parse_predicate(&mut self) -> Result<WireFilter, CodecError> {
        let tok = self.next().ok_or_else(|| CodecError::Syntax {
            message: "expected a filter predicate".into(),
            span: self.eof_span(),
            hint: None,
        })?;

        // 1. Compact inline operator form (e.g. `status=up`, `working_set_mb>=500`, `name~chrome`).
        if let Some((field_raw, op, val_raw, val_quoted)) = split_inline_predicate(tok) {
            let op = self.string_op(op);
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
            let value = parse_op_value(
                self.codec.ergonomics.normalize_enum_hyphens,
                col,
                op,
                raw_val,
                quoted,
                val_span,
            )?;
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
        let op = self.string_op(op);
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
                let value = parse_op_value(
                    self.codec.ergonomics.normalize_enum_hyphens,
                    col,
                    op,
                    &val_tok.text,
                    val_tok.quoted,
                    val_tok.span,
                )?;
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
                values.push(parse_literal(
                    self.codec.ergonomics.normalize_enum_hyphens,
                    col,
                    piece,
                    false,
                    tok.span,
                    false,
                )?);
            }
        } else {
            self.check_in_limit()?;
            values.push(parse_literal(
                self.codec.ergonomics.normalize_enum_hyphens,
                col,
                &tok.text,
                tok.quoted,
                tok.span,
                false,
            )?);
        }
        Ok(())
    }
}
