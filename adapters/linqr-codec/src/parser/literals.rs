use super::*;

pub(super) fn split_inline_kv(tok: &Token) -> Option<(&str, &str, bool)> {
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

pub(super) fn split_inline_predicate(tok: &Token) -> Option<(&str, WireOp, &str, bool)> {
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

pub(super) fn find_matching_paren(tokens: &[Token], open_idx: usize) -> Result<usize, CodecError> {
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

pub(super) fn parse_op_value(
    normalize: bool,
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
    parse_literal(normalize, col, raw, quoted, span, true)
}

pub(super) fn parse_literal(
    normalize: bool,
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
            if normalize {
                let canonical = raw.replace('-', "_");
                let mut candidates = variants
                    .iter()
                    .filter(|v| v.replace('-', "_").eq_ignore_ascii_case(&canonical));
                if let (Some(&only), None) = (candidates.next(), candidates.next()) {
                    return Ok(Value::String(only.to_owned()));
                }
            }
            Err(CodecError::InvalidLiteral {
                field: col.canonical.clone(),
                expected: format!("one of [{}]", variants.join(", ")),
                raw: raw.to_owned(),
                span,
            })
        }
        ColType::Timestamp | ColType::Duration => {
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
