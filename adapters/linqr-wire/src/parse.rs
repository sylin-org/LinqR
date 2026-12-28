use super::*;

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

    if let ScalarDomain::Signed { min, max } = col.domain
        && (signed < min || signed > max)
    {
        return Err(WireError::ValueOutOfRange {
            field: field.to_owned(),
            detail: format!("{signed} is outside [{min}, {max}]"),
        });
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

    if let ScalarDomain::Unsigned { min, max } = col.domain
        && (unsigned < min || unsigned > max)
    {
        return Err(WireError::ValueOutOfRange {
            field: field.to_owned(),
            detail: format!("{unsigned} is outside [{min}, {max}]"),
        });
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
    if !hex.len().is_multiple_of(2) {
        return Err(WireError::TypeMismatch {
            field: field.to_owned(),
            expected: "even-length hex byte string".into(),
            detail: format!("got odd length {}", hex.len()),
        });
    }
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .enumerate()
        .map(|(i, pair)| {
            let digit = |b: u8| (b as char).to_digit(16);
            match (digit(pair[0]), digit(pair[1])) {
                (Some(hi), Some(lo)) => Ok((hi * 16 + lo) as u8),
                _ => Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "hex byte string".into(),
                    detail: format!("invalid hex pair at byte {}", 2 * i),
                }),
            }
        })
        .collect()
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
    if !bytes.len().is_multiple_of(4) {
        return Err(err("base64 length must be a multiple of 4"));
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (idx, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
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
        None => parse_hex(
            field,
            s.strip_prefix("0x")
                .or_else(|| s.strip_prefix("0X"))
                .unwrap_or(s),
        )?,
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
    if bytes[year_len] != b'-'
        || bytes[year_len + 3] != b'-'
        || !bytes[..year_len].iter().all(u8::is_ascii_digit)
    {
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
            if *sign == b'-' { -secs } else { secs }
        }
        _ => return Err(syntax_err()),
    };

    let day_micros = i128::from(date.days()) * 86_400_000_000;
    let seconds = i128::from(hour) * 3600 + i128::from(minute) * 60 + i128::from(second);
    let utc =
        day_micros + (seconds - i128::from(offset_secs)) * 1_000_000 + i128::from(frac_micros);
    let total = i64::try_from(utc).map_err(|_| WireError::ValueOutOfRange {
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
    if let ScalarDomain::Timestamp { min, max } = col.domain
        && (us < min || us > max)
    {
        return Err(WireError::ValueOutOfRange {
            field: field.to_owned(),
            detail: format!("{us} is outside [{min}, {max}]"),
        });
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

pub(crate) fn parse_non_null_scalar(
    field: &str,
    col: &ColumnDef,
    value: &Value,
) -> Result<Scalar, WireError> {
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
                    detail: format!(
                        "char column requires a single Unicode scalar value, got `{s}`"
                    ),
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
            if let ScalarDomain::Date { min, max } = col.domain
                && (days < min || days > max)
            {
                return Err(WireError::ValueOutOfRange {
                    field: field.to_owned(),
                    detail: format!("date `{s}` is outside column domain"),
                });
            }
            Ok(Scalar::Date(days))
        }
        ColType::Timestamp => parse_timestamp(field, col, value),
        ColType::Duration => {
            let us = if let Some(s) = value.as_str() {
                linqr::Duration::parse_str(s)
                    .ok_or_else(|| WireError::TypeMismatch {
                        field: field.to_owned(),
                        expected:
                            "ISO-8601 duration string (e.g. PT1.500000S) or int64 microseconds"
                                .into(),
                        detail: format!("invalid duration `{s}`"),
                    })?
                    .micros()
            } else if let Some(n) = value.as_i64() {
                n
            } else {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "ISO-8601 duration string or int64 microseconds".into(),
                    detail: format!("got {value}"),
                });
            };
            if let ScalarDomain::Duration { min, max } = col.domain
                && (us < min || us > max)
            {
                return Err(WireError::ValueOutOfRange {
                    field: field.to_owned(),
                    detail: format!("duration `{value}` is outside column domain"),
                });
            }
            Ok(Scalar::Duration(us))
        }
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
        ColType::Vector(dim) => {
            let Some(arr) = value.as_array() else {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: format!("array of {dim} finite numbers"),
                    detail: format!("got {value}"),
                });
            };
            if arr.len() != usize::from(dim) {
                return Err(WireError::ValueOutOfRange {
                    field: field.to_owned(),
                    detail: format!("expected vector of length {dim}, got {}", arr.len()),
                });
            }
            let mut coords = Vec::with_capacity(arr.len());
            for elem in arr {
                let Some(num) = elem.as_number() else {
                    return Err(WireError::TypeMismatch {
                        field: field.to_owned(),
                        expected: "finite number".into(),
                        detail: format!("got {elem}"),
                    });
                };
                let raw = num.as_str();
                let f = raw
                    .parse::<f32>()
                    .ok()
                    .filter(|&v| v.is_finite() && preserves_integer(raw, f64::from(v)));
                let Some(f) = f else {
                    return Err(WireError::ValueOutOfRange {
                        field: field.to_owned(),
                        detail: format!("vector coordinate {num} is not a finite f32"),
                    });
                };
                coords.push(if f == 0.0 { 0.0 } else { f });
            }
            Ok(Scalar::Vector(linqr::VectorData::from_slice(&coords)))
        }
        ColType::Array(elem_ty) => {
            let Some(arr) = value.as_array() else {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: "array".into(),
                    detail: format!("got {value}"),
                });
            };
            let elem_col = array_elem_column_def(col, elem_ty);
            let mut out = Vec::with_capacity(arr.len());
            for elem in arr {
                if elem.is_null() {
                    return Err(WireError::TypeMismatch {
                        field: field.to_owned(),
                        expected: "non-null array element".into(),
                        detail: "null elements are not allowed in array columns".into(),
                    });
                }
                out.push(parse_non_null_scalar(field, &elem_col, elem)?);
            }
            Ok(Scalar::Array(out))
        }
        ColType::Sym => {
            let variants = col.variants.unwrap_or(&[]);
            let Some(name) = value.as_str() else {
                return Err(WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: format!("enum variant ({})", variants.join(" | ")),
                    detail: format!("got {value}"),
                });
            };
            let ord = variants.iter().position(|v| *v == name).ok_or_else(|| {
                WireError::TypeMismatch {
                    field: field.to_owned(),
                    expected: format!("enum variant ({})", variants.join(" | ")),
                    detail: format!("unknown variant `{name}`"),
                }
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

pub(crate) fn array_elem_column_def(
    col: &ColumnDef,
    _elem_ty: linqr::entity::ArrayElemType,
) -> ColumnDef {
    col.array_element().expect("array column")
}

#[test]
fn rfc3339_checks_only_the_final_utc_instant() {
    for s in ["+294247-01-11T00:00:00Z", "-290308-01-01T00:00:00Z"] {
        assert!(matches!(
            parse_rfc3339_str("ts", s),
            Err(WireError::ValueOutOfRange { .. })
        ));
    }
    for (day, time, micros) in [
        (106_751_992, "00:00:00+23:00", 9223372026000000000i64),
        (-106_751_992, "23:00:00Z", -9223372026000000000),
    ] {
        let s = format!("{}T{time}", Date::from_days(day));
        assert_eq!(
            parse_rfc3339_str("ts", &s).unwrap(),
            Timestamp::from_micros(micros)
        );
    }
}
