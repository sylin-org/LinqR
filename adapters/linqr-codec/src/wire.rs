//! Zero-dependency, `#![forbid(unsafe_code)]` binary and streaming wire output
//! encoders (RFC 8949 CBOR, RFC 8742 CBOR Sequences, and Protobuf v3 driven
//! directly by LinqR [`linqr::entity::Schema`]).

use serde::{Deserialize, Serialize};

/// Supported wire output formats for negotiated REST, CLI, and streaming endpoints.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireFormat {
    /// Standard JSON (`application/json`).
    Json,
    /// Newline-delimited JSON (`application/x-ndjson`).
    Ndjson,
    /// RFC 8949 Concise Binary Object Representation (`application/cbor`).
    Cbor,
    /// RFC 8742 CBOR Sequence (`application/cbor-seq`).
    CborSeq,
    /// Schema-driven Protocol Buffers v3 wire encoding (`application/x-protobuf`).
    Protobuf,
    /// Generated `syntax = "proto3";` schema document (`text/x-protobuf`).
    ProtoSchema,
    /// Server-Sent Events (`text/event-stream`).
    Sse,
    /// Multipart streaming replacement (`multipart/x-mixed-replace`).
    MultipartMixedReplace,
}

/// How to present an answer at the transport boundary.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum WireFraming {
    /// Preserve the complete answer, as in [`WireFormat::write`].
    #[default]
    TaggedAnswer,
    /// Present rows and groups as bare records. Counts, existence checks,
    /// summaries and pages retain their envelope, including any cursor.
    BareRows,
}

impl WireFormat {
    /// Write an answer with the requested record framing.
    pub fn write_with(
        self,
        answer: &linqr_wire::WireResponse,
        framing: WireFraming,
        sink: impl std::io::Write,
    ) -> std::io::Result<()> {
        use linqr_wire::WireResponse::{Groups, Rows};
        match (framing, answer) {
            (WireFraming::BareRows, Rows(rows) | Groups(rows)) => self.write_rows(rows, sink),
            _ => self.write(answer, sink),
        }
    }

    /// Write an array for JSON or CBOR, or one record per row for NDJSON,
    /// SSE and CBOR sequences. Empty streams contain no records.
    pub fn write_rows(
        self,
        rows: &[serde_json::Value],
        mut sink: impl std::io::Write,
    ) -> std::io::Result<()> {
        match self {
            Self::Json => serde_json::to_writer(sink, rows)?,
            Self::Ndjson | Self::Sse => {
                for row in rows {
                    if self == Self::Sse {
                        sink.write_all(b"data: ")?;
                    }
                    serde_json::to_writer(&mut sink, row)?;
                    sink.write_all(if self == Self::Sse { b"\n\n" } else { b"\n" })?;
                }
            }
            Self::Cbor | Self::CborSeq => {
                let mut buf = Vec::new();
                if self == Self::Cbor {
                    cbor::write_head(&mut buf, 4, rows.len() as u64);
                    sink.write_all(&buf)?;
                }
                for row in rows {
                    buf.clear();
                    cbor::write_value(&mut buf, row);
                    sink.write_all(&buf)?;
                }
            }
            Self::Protobuf | Self::ProtoSchema | Self::MultipartMixedReplace => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "format requires a row schema or multipart boundary",
                ));
            }
        }
        Ok(())
    }

    /// Write one complete, already presented answer per record. A page keeps
    /// its cursor even when empty. Schema-driven rows and multipart streams
    /// require a schema or a boundary and cannot encode an arbitrary answer.
    pub fn write(
        self,
        answer: &linqr_wire::WireResponse,
        mut sink: impl std::io::Write,
    ) -> std::io::Result<()> {
        match self {
            Self::Json | Self::Ndjson | Self::Sse => {
                if self == Self::Sse {
                    sink.write_all(b"data: ")?;
                }
                serde_json::to_writer(&mut sink, answer)?;
                match self {
                    Self::Ndjson => sink.write_all(b"\n"),
                    Self::Sse => sink.write_all(b"\n\n"),
                    _ => Ok(()),
                }
            }
            Self::Cbor | Self::CborSeq => {
                sink.write_all(&cbor::encode_cbor_value(&serde_json::to_value(answer)?))
            }
            Self::Protobuf | Self::ProtoSchema | Self::MultipartMixedReplace => {
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "format requires a row schema or multipart boundary",
                ))
            }
        }
    }

    /// Parses a MIME type or short format alias (case-insensitive, ignoring
    /// trailing `;charset=...` / `;boundary=...` parameters).
    pub fn parse(raw: &str) -> Option<Self> {
        let base = raw.split(';').next()?.trim().to_ascii_lowercase();
        match base.as_str() {
            "application/json" | "json" => Some(Self::Json),
            "application/x-ndjson" | "application/ndjson" | "ndjson" | "jsonl" => {
                Some(Self::Ndjson)
            }
            "application/cbor" | "cbor" => Some(Self::Cbor),
            "application/cbor-seq" | "cbor-seq" | "cborseq" => Some(Self::CborSeq),
            "application/x-protobuf"
            | "application/protobuf"
            | "application/vnd.google.protobuf"
            | "protobuf"
            | "pb" => Some(Self::Protobuf),
            "text/x-protobuf" | "proto" | "proto3" | "proto-schema" => Some(Self::ProtoSchema),
            "text/event-stream" | "sse" | "event-stream" => Some(Self::Sse),
            "multipart/x-mixed-replace" | "multipart" | "mjpeg" => {
                Some(Self::MultipartMixedReplace)
            }
            _ => None,
        }
    }

    /// Parses an HTTP `Accept` header list, ignoring wildcard ranges (`*/*`,
    /// `type/*`) and honoring optional `;q=<weight>` quality preferences.
    pub fn from_accept_header(accept: &str) -> Option<Self> {
        let mut best: Option<(Self, f32)> = None;

        for entry in accept.split(',') {
            let mut parts = entry.split(';');
            let media_range = parts.next().map(str::trim).unwrap_or("");
            if media_range.is_empty() || media_range.contains('*') || !media_range.contains('/') {
                continue;
            }
            let Some(fmt) = Self::parse(media_range) else {
                continue;
            };
            let mut q = 1.0_f32;
            for param in parts {
                if let Some((k, v)) = param.split_once('=')
                    && k.trim().eq_ignore_ascii_case("q")
                    && let Ok(parsed) = v.trim().parse::<f32>()
                    && parsed.is_finite()
                {
                    q = parsed.clamp(0.0, 1.0);
                }
            }
            if q <= 0.0 {
                continue;
            }
            if best.is_none_or(|(_, best_q)| q > best_q) {
                best = Some((fmt, q));
            }
        }

        best.map(|(fmt, _)| fmt)
    }

    /// Returns the canonical MIME type for this format.
    pub const fn as_mime(self) -> &'static str {
        match self {
            Self::Json => "application/json",
            Self::Ndjson => "application/x-ndjson",
            Self::Cbor => "application/cbor",
            Self::CborSeq => "application/cbor-seq",
            Self::Protobuf => "application/x-protobuf",
            Self::ProtoSchema => "text/x-protobuf",
            Self::Sse => "text/event-stream",
            Self::MultipartMixedReplace => "multipart/x-mixed-replace",
        }
    }

    /// Returns `true` for binary wire encodings.
    pub const fn is_binary(self) -> bool {
        matches!(
            self,
            Self::Cbor | Self::CborSeq | Self::Protobuf | Self::MultipartMixedReplace
        )
    }

    /// Returns `true` for incremental/streaming wire formats.
    pub const fn is_streaming(self) -> bool {
        matches!(
            self,
            Self::Ndjson | Self::CborSeq | Self::Sse | Self::MultipartMixedReplace
        )
    }
}

// ============================================================================
// RFC 8949 CBOR & RFC 8742 CBOR Sequences
// ============================================================================

/// Pure-Rust RFC 8949 CBOR and RFC 8742 CBOR Sequence encoder/decoder.
pub mod cbor {
    use crate::{CodecError, Span};
    use linqr_wire::MAX_FILTER_DEPTH;
    use serde_json::{Map, Number, Value};

    /// Decoded CBOR data item preserving raw major-2 byte strings.
    #[derive(Clone, Debug, PartialEq)]
    pub enum CborItem {
        Null,
        Bool(bool),
        Unsigned(u64),
        Negative(i64),
        Float(f64),
        Bytes(Vec<u8>),
        Text(String),
        Array(Vec<CborItem>),
        Map(Vec<(CborItem, CborItem)>),
    }

    /// Encodes a [`serde_json::Value`] into RFC 8949 CBOR bytes.
    pub fn encode_cbor_value(value: &Value) -> Vec<u8> {
        let mut out = Vec::new();
        write_value(&mut out, value);
        out
    }

    /// Encodes a metadata object merged with raw binary fields encoded directly
    /// as CBOR major-2 byte strings (zero Base64 overhead).
    ///
    /// Any key present in `binary_fields` supersedes an identically named key
    /// in `meta` so the resulting CBOR map has no duplicate keys.
    pub fn encode_cbor_map_with_bytes(
        meta: &Map<String, Value>,
        binary_fields: &[(&str, &[u8])],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let meta_count = meta
            .keys()
            .filter(|k| !binary_fields.iter().any(|(bk, _)| *bk == k.as_str()))
            .count();
        let total = meta_count + binary_fields.len();

        write_head(&mut out, 5, total as u64);
        for (k, v) in meta {
            if binary_fields.iter().any(|(bk, _)| *bk == k.as_str()) {
                continue;
            }
            write_text(&mut out, k);
            write_value(&mut out, v);
        }
        for (k, bytes) in binary_fields {
            write_text(&mut out, k);
            write_bytes(&mut out, bytes);
        }
        out
    }

    /// Encodes a single self-delimiting RFC 8742 CBOR Sequence item.
    pub fn encode_cbor_seq_item(value: &Value) -> Vec<u8> {
        encode_cbor_value(value)
    }

    /// Decodes a single RFC 8949 CBOR item into a [`serde_json::Value`] and
    /// returns `(value, bytes_consumed)`.
    ///
    /// Major-2 byte strings decode to a JSON array of byte integers (`0..=255`).
    /// For zero-copy-friendly raw `Vec<u8>` access, see [`decode_cbor_item`].
    pub fn decode_cbor_value(bytes: &[u8]) -> Result<(Value, usize), CodecError> {
        let (item, consumed) = decode_cbor_item(bytes)?;
        let json = item_to_json(item)?;
        Ok((json, consumed))
    }

    /// Decodes a single RFC 8949 CBOR item into a typed [`CborItem`] preserving
    /// raw major-2 byte strings, returning `(item, bytes_consumed)`.
    pub fn decode_cbor_item(bytes: &[u8]) -> Result<(CborItem, usize), CodecError> {
        let mut cursor = 0usize;
        let item = read_item(bytes, &mut cursor, 1)?;
        Ok((item, cursor))
    }

    pub(super) fn write_head(out: &mut Vec<u8>, major: u8, val: u64) {
        let prefix = major << 5;
        if val < 24 {
            out.push(prefix | (val as u8));
        } else if val <= u64::from(u8::MAX) {
            out.push(prefix | 24);
            out.push(val as u8);
        } else if val <= u64::from(u16::MAX) {
            out.push(prefix | 25);
            out.extend_from_slice(&(val as u16).to_be_bytes());
        } else if val <= u64::from(u32::MAX) {
            out.push(prefix | 26);
            out.extend_from_slice(&(val as u32).to_be_bytes());
        } else {
            out.push(prefix | 27);
            out.extend_from_slice(&val.to_be_bytes());
        }
    }

    fn write_text(out: &mut Vec<u8>, s: &str) {
        write_head(out, 3, s.len() as u64);
        out.extend_from_slice(s.as_bytes());
    }

    fn write_bytes(out: &mut Vec<u8>, b: &[u8]) {
        write_head(out, 2, b.len() as u64);
        out.extend_from_slice(b);
    }

    pub(super) fn write_value(out: &mut Vec<u8>, value: &Value) {
        match value {
            Value::Null => out.push(0xF6),
            Value::Bool(false) => out.push(0xF4),
            Value::Bool(true) => out.push(0xF5),
            Value::Number(n) => {
                if let Some(u) = n.as_u64() {
                    write_head(out, 0, u);
                } else if let Some(i) = n.as_i64() {
                    if i >= 0 {
                        write_head(out, 0, i as u64);
                    } else {
                        // RFC 8949 major type 1 encodes `-1 - n`.
                        let encoded = (-1_i128 - i128::from(i)) as u64;
                        write_head(out, 1, encoded);
                    }
                } else if let Some(f) = n.as_f64() {
                    out.push(0xFB);
                    out.extend_from_slice(&f.to_be_bytes());
                } else {
                    write_text(out, &n.to_string());
                }
            }
            Value::String(s) => write_text(out, s),
            Value::Array(items) => {
                write_head(out, 4, items.len() as u64);
                for item in items {
                    write_value(out, item);
                }
            }
            Value::Object(map) => {
                write_head(out, 5, map.len() as u64);
                for (k, v) in map {
                    write_text(out, k);
                    write_value(out, v);
                }
            }
        }
    }

    fn cbor_err(pos: usize, msg: impl Into<String>) -> CodecError {
        CodecError::Syntax {
            message: msg.into(),
            span: Span::new(pos, pos),
            hint: None,
        }
    }

    fn read_byte(bytes: &[u8], pos: &mut usize) -> Result<u8, CodecError> {
        let b = *bytes
            .get(*pos)
            .ok_or_else(|| cbor_err(*pos, "unexpected end of CBOR input"))?;
        *pos += 1;
        Ok(b)
    }

    fn read_slice<'a>(
        bytes: &'a [u8],
        pos: &mut usize,
        len: usize,
    ) -> Result<&'a [u8], CodecError> {
        let end = pos
            .checked_add(len)
            .ok_or_else(|| cbor_err(*pos, "CBOR length overflow"))?;
        let slice = bytes
            .get(*pos..end)
            .ok_or_else(|| cbor_err(*pos, "truncated CBOR payload"))?;
        *pos = end;
        Ok(slice)
    }

    fn read_arg(bytes: &[u8], pos: &mut usize, ai: u8) -> Result<u64, CodecError> {
        match ai {
            0..=23 => Ok(u64::from(ai)),
            24 => Ok(u64::from(read_byte(bytes, pos)?)),
            25 => {
                let b = read_slice(bytes, pos, 2)?;
                Ok(u64::from(u16::from_be_bytes([b[0], b[1]])))
            }
            26 => {
                let b = read_slice(bytes, pos, 4)?;
                Ok(u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])))
            }
            27 => {
                let b = read_slice(bytes, pos, 8)?;
                Ok(u64::from_be_bytes([
                    b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                ]))
            }
            other => Err(cbor_err(
                *pos,
                format!("invalid CBOR additional info {other}"),
            )),
        }
    }

    fn decode_f16(bits: u16) -> f64 {
        let sign = if (bits & 0x8000) != 0 {
            -1.0_f64
        } else {
            1.0_f64
        };
        let exp = (bits >> 10) & 0x1F;
        let mant = bits & 0x03FF;
        if exp == 0 {
            sign * (f64::from(mant) / 1024.0) * 2.0_f64.powi(-14)
        } else if exp == 31 {
            if mant == 0 {
                sign * f64::INFINITY
            } else {
                f64::NAN
            }
        } else {
            sign * (1.0 + f64::from(mant) / 1024.0) * 2.0_f64.powi(i32::from(exp) - 15)
        }
    }

    fn read_item(bytes: &[u8], pos: &mut usize, depth: usize) -> Result<CborItem, CodecError> {
        if depth > MAX_FILTER_DEPTH {
            return Err(CodecError::Complexity {
                message: format!("CBOR nesting exceeds maximum depth of {MAX_FILTER_DEPTH}"),
            });
        }
        let start = *pos;
        let head = read_byte(bytes, pos)?;
        let major = head >> 5;
        let ai = head & 0x1F;

        match major {
            0 => Ok(CborItem::Unsigned(read_arg(bytes, pos, ai)?)),
            1 => {
                let n = read_arg(bytes, pos, ai)?;
                let signed = -1_i128 - i128::from(n);
                let val = i64::try_from(signed).map_err(|_| {
                    cbor_err(
                        start,
                        format!("CBOR negative integer {signed} overflows i64"),
                    )
                })?;
                Ok(CborItem::Negative(val))
            }
            2 => {
                if ai == 31 {
                    let mut buf = Vec::new();
                    loop {
                        if bytes.get(*pos) == Some(&0xFF) {
                            *pos += 1;
                            break;
                        }
                        match read_item(bytes, pos, depth + 1)? {
                            CborItem::Bytes(chunk) => buf.extend_from_slice(&chunk),
                            _ => {
                                return Err(cbor_err(
                                    *pos,
                                    "non-bytes chunk inside indefinite CBOR byte string",
                                ));
                            }
                        }
                    }
                    Ok(CborItem::Bytes(buf))
                } else {
                    let len = usize::try_from(read_arg(bytes, pos, ai)?)
                        .map_err(|_| cbor_err(start, "CBOR byte string length exceeds usize"))?;
                    Ok(CborItem::Bytes(read_slice(bytes, pos, len)?.to_vec()))
                }
            }
            3 => {
                if ai == 31 {
                    let mut out = String::new();
                    loop {
                        if bytes.get(*pos) == Some(&0xFF) {
                            *pos += 1;
                            break;
                        }
                        match read_item(bytes, pos, depth + 1)? {
                            CborItem::Text(chunk) => out.push_str(&chunk),
                            _ => {
                                return Err(cbor_err(
                                    *pos,
                                    "non-text chunk inside indefinite CBOR text string",
                                ));
                            }
                        }
                    }
                    Ok(CborItem::Text(out))
                } else {
                    let len = usize::try_from(read_arg(bytes, pos, ai)?)
                        .map_err(|_| cbor_err(start, "CBOR text string length exceeds usize"))?;
                    let slice = read_slice(bytes, pos, len)?;
                    let s = std::str::from_utf8(slice)
                        .map_err(|e| cbor_err(start, format!("invalid UTF-8 in CBOR text: {e}")))?;
                    Ok(CborItem::Text(s.to_owned()))
                }
            }
            4 => {
                let mut items = Vec::new();
                if ai == 31 {
                    while bytes.get(*pos) != Some(&0xFF) {
                        items.push(read_item(bytes, pos, depth + 1)?);
                    }
                    *pos += 1;
                } else {
                    let count = usize::try_from(read_arg(bytes, pos, ai)?)
                        .map_err(|_| cbor_err(start, "CBOR array length exceeds usize"))?;
                    items.reserve(count.min(1024));
                    for _ in 0..count {
                        items.push(read_item(bytes, pos, depth + 1)?);
                    }
                }
                Ok(CborItem::Array(items))
            }
            5 => {
                let mut pairs = Vec::new();
                if ai == 31 {
                    while bytes.get(*pos) != Some(&0xFF) {
                        let k = read_item(bytes, pos, depth + 1)?;
                        let v = read_item(bytes, pos, depth + 1)?;
                        pairs.push((k, v));
                    }
                    *pos += 1;
                } else {
                    let count = usize::try_from(read_arg(bytes, pos, ai)?)
                        .map_err(|_| cbor_err(start, "CBOR map length exceeds usize"))?;
                    pairs.reserve(count.min(1024));
                    for _ in 0..count {
                        let k = read_item(bytes, pos, depth + 1)?;
                        let v = read_item(bytes, pos, depth + 1)?;
                        pairs.push((k, v));
                    }
                }
                Ok(CborItem::Map(pairs))
            }
            6 => {
                // Semantic tag: consume tag number and decode tagged payload.
                let _tag = read_arg(bytes, pos, ai)?;
                read_item(bytes, pos, depth + 1)
            }
            7 => match ai {
                20 => Ok(CborItem::Bool(false)),
                21 => Ok(CborItem::Bool(true)),
                22 | 23 => Ok(CborItem::Null),
                25 => {
                    let b = read_slice(bytes, pos, 2)?;
                    Ok(CborItem::Float(decode_f16(u16::from_be_bytes([
                        b[0], b[1],
                    ]))))
                }
                26 => {
                    let b = read_slice(bytes, pos, 4)?;
                    let f = f32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                    Ok(CborItem::Float(f64::from(f)))
                }
                27 => {
                    let b = read_slice(bytes, pos, 8)?;
                    let f = f64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
                    Ok(CborItem::Float(f))
                }
                other => Err(cbor_err(
                    start,
                    format!("unsupported CBOR simple value {other}"),
                )),
            },
            _ => unreachable!(),
        }
    }

    fn item_to_json(item: CborItem) -> Result<Value, CodecError> {
        match item {
            CborItem::Null => Ok(Value::Null),
            CborItem::Bool(b) => Ok(Value::Bool(b)),
            CborItem::Unsigned(u) => Ok(Value::from(u)),
            CborItem::Negative(i) => Ok(Value::from(i)),
            CborItem::Float(f) => {
                let num = Number::from_f64(f).ok_or_else(|| {
                    cbor_err(
                        0,
                        format!("non-finite CBOR float {f} cannot convert to JSON"),
                    )
                })?;
                Ok(Value::Number(num))
            }
            CborItem::Bytes(bytes) => {
                Ok(Value::Array(bytes.into_iter().map(Value::from).collect()))
            }
            CborItem::Text(s) => Ok(Value::String(s)),
            CborItem::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for it in items {
                    out.push(item_to_json(it)?);
                }
                Ok(Value::Array(out))
            }
            CborItem::Map(pairs) => {
                let mut map = Map::with_capacity(pairs.len());
                for (k, v) in pairs {
                    let key = match k {
                        CborItem::Text(s) => s,
                        CborItem::Unsigned(u) => u.to_string(),
                        CborItem::Negative(i) => i.to_string(),
                        other => {
                            return Err(cbor_err(
                                0,
                                format!("non-string CBOR map key {other:?} cannot convert to JSON"),
                            ));
                        }
                    };
                    map.insert(key, item_to_json(v)?);
                }
                Ok(Value::Object(map))
            }
        }
    }
}

// ============================================================================
// Schema-Driven Protobuf Wire Format v3
// ============================================================================

/// Pure-Rust, zero-`protoc` Protocol Buffers v3 wire encoder and `.proto`
/// generator driven directly by LinqR [`linqr::entity::Schema`].
pub mod protobuf {
    use crate::{CodecError, Span};
    use linqr::entity::{ColType, ColumnDef, Schema};
    use serde_json::{Map, Value};
    use std::fmt::Write as _;

    /// Encodes an unsigned 64-bit integer as a standard Protobuf base-128 varint.
    pub fn write_varint(out: &mut Vec<u8>, mut value: u64) {
        while value >= 0x80 {
            out.push(((value as u8) & 0x7F) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }

    /// Decodes a standard Protobuf base-128 varint, returning `(value, bytes_consumed)`.
    pub fn decode_varint(bytes: &[u8]) -> Result<(u64, usize), CodecError> {
        let mut value = 0_u64;
        let mut shift = 0_u32;
        for (idx, &b) in bytes.iter().enumerate() {
            if idx == 10 || (idx == 9 && b > 1) {
                return Err(CodecError::Syntax {
                    message: "protobuf varint overflow".into(),
                    span: Span::new(idx, idx + 1),
                    hint: None,
                });
            }
            value |= u64::from(b & 0x7F) << shift;
            if (b & 0x80) == 0 {
                return Ok((value, idx + 1));
            }
            shift += 7;
        }
        Err(CodecError::Syntax {
            message: "truncated protobuf varint".into(),
            span: Span::new(bytes.len(), bytes.len()),
            hint: None,
        })
    }

    /// Encodes a single JSON object row into Protobuf v3 wire format using
    /// deterministic 1-based field numbers matching `schema.columns`.
    pub fn encode_protobuf_row(
        schema: &'static Schema,
        row: &Value,
    ) -> Result<Vec<u8>, CodecError> {
        let Some(map) = row.as_object() else {
            return Err(CodecError::Syntax {
                message: "protobuf row encoding expects a JSON object".into(),
                span: Span::new(0, 0),
                hint: None,
            });
        };

        let mut out = Vec::new();
        for (idx, col) in schema.columns.iter().enumerate() {
            let field_num = (idx + 1) as u32;
            let Some(val) = lookup_row_field(map, col) else {
                continue;
            };
            if val.is_null() {
                continue;
            }
            encode_column_value(&mut out, field_num, col, val)?;
        }
        Ok(out)
    }

    /// Encodes a slice of JSON object rows as a `<Entity>Batch { repeated <Entity> rows = 1; }`
    /// Protobuf v3 message.
    pub fn encode_protobuf_rows(
        schema: &'static Schema,
        rows: &[Value],
    ) -> Result<Vec<u8>, CodecError> {
        let mut out = Vec::new();
        for row in rows {
            let encoded = encode_protobuf_row(schema, row)?;
            // Field number 1, wire type 2 (length-delimited): (1 << 3) | 2 = 0x0A.
            out.push(0x0A);
            write_varint(&mut out, encoded.len() as u64);
            out.extend_from_slice(&encoded);
        }
        Ok(out)
    }

    /// Wraps a serialized Protobuf message with a leading varint length prefix
    /// (standard `writeDelimitedTo` streaming frame).
    pub fn encode_protobuf_delimited(msg_bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(msg_bytes.len() + 5);
        write_varint(&mut out, msg_bytes.len() as u64);
        out.extend_from_slice(msg_bytes);
        out
    }

    /// Generates a standards-compliant `syntax = "proto3";` schema document for
    /// `schema`, including both `<Entity>` and `<Entity>Batch`.
    pub fn schema_to_proto3(schema: &'static Schema, package: Option<&str>) -> String {
        let mut out = String::new();
        let msg_name = sanitize_ident(schema.entity);

        out.push_str("syntax = \"proto3\";\n\n");
        if let Some(pkg) = package
            && !pkg.trim().is_empty()
        {
            let _ = writeln!(out, "package {};\n", pkg.trim());
        }

        let _ = writeln!(out, "message {msg_name} {{");
        for (idx, col) in schema.columns.iter().enumerate() {
            let field_num = idx + 1;
            let field_name = sanitize_field_name(&col.path);
            let (modifier, proto_ty) = proto3_field_type(col.ty);

            let mut notes = Vec::new();
            if col.nullable {
                notes.push("nullable".to_owned());
            }
            if let Some(variants) = col.variants
                && !variants.is_empty()
            {
                notes.push(format!("enum: {}", variants.join(" | ")));
            }
            if let ColType::Vector(dim) = col.ty {
                notes.push(format!("dim={dim}"));
            }

            if notes.is_empty() {
                let _ = writeln!(out, "  {modifier} {proto_ty} {field_name} = {field_num};");
            } else {
                let _ = writeln!(
                    out,
                    "  {modifier} {proto_ty} {field_name} = {field_num}; // {}",
                    notes.join(", ")
                );
            }
        }
        out.push_str("}\n\n");

        let _ = writeln!(out, "message {msg_name}Batch {{");
        let _ = writeln!(out, "  repeated {msg_name} rows = 1;");
        out.push_str("}\n");

        out
    }

    fn write_tag(out: &mut Vec<u8>, field_num: u32, wire_type: u8) {
        write_varint(out, (u64::from(field_num) << 3) | u64::from(wire_type));
    }

    fn lookup_row_field<'a>(map: &'a Map<String, Value>, col: &ColumnDef) -> Option<&'a Value> {
        let flat_key = col.path.join(".");
        if let Some(v) = map.get(&flat_key) {
            return Some(v);
        }
        if col.path.len() > 1 {
            let mut current = map.get(col.path[0])?;
            for segment in &col.path[1..] {
                current = current.as_object()?.get(*segment)?;
            }
            return Some(current);
        }
        None
    }

    fn encode_column_value(
        out: &mut Vec<u8>,
        field_num: u32,
        col: &ColumnDef,
        val: &Value,
    ) -> Result<(), CodecError> {
        let field_name = col.path.join(".");
        match col.ty {
            ColType::Bool => {
                let b = val.as_bool().ok_or_else(|| CodecError::InvalidLiteral {
                    field: field_name,
                    expected: "boolean".into(),
                    raw: val.to_string(),
                    span: Span::new(0, 0),
                })?;
                write_tag(out, field_num, 0);
                write_varint(out, u64::from(b));
            }
            ColType::I64 => {
                let v = val.as_i64().ok_or_else(|| CodecError::InvalidLiteral {
                    field: field_name,
                    expected: "i64".into(),
                    raw: val.to_string(),
                    span: Span::new(0, 0),
                })?;
                write_tag(out, field_num, 0);
                // Standard proto3 `int64`: two's-complement 64-bit unsigned varint.
                write_varint(out, v as u64);
            }
            ColType::U64 => {
                let v = val.as_u64().ok_or_else(|| CodecError::InvalidLiteral {
                    field: field_name,
                    expected: "u64".into(),
                    raw: val.to_string(),
                    span: Span::new(0, 0),
                })?;
                write_tag(out, field_num, 0);
                write_varint(out, v);
            }
            ColType::F64 => {
                let f = val.as_f64().ok_or_else(|| CodecError::InvalidLiteral {
                    field: field_name,
                    expected: "f64".into(),
                    raw: val.to_string(),
                    span: Span::new(0, 0),
                })?;
                write_tag(out, field_num, 1);
                out.extend_from_slice(&f.to_le_bytes());
            }
            ColType::Text
            | ColType::Sym
            | ColType::Timestamp
            | ColType::Duration
            | ColType::Date
            | ColType::Uuid
            | ColType::Decimal => {
                let owned;
                let s = if let Some(text) = val.as_str() {
                    text
                } else {
                    owned = val.to_string();
                    owned.as_str()
                };
                write_tag(out, field_num, 2);
                write_varint(out, s.len() as u64);
                out.extend_from_slice(s.as_bytes());
            }
            ColType::Bytes => {
                let raw_bytes = decode_json_bytes(&field_name, val)?;
                write_tag(out, field_num, 2);
                write_varint(out, raw_bytes.len() as u64);
                out.extend_from_slice(&raw_bytes);
            }
            ColType::Vector(_) => {
                let arr = val.as_array().ok_or_else(|| CodecError::InvalidLiteral {
                    field: field_name.clone(),
                    expected: "array of numbers".into(),
                    raw: val.to_string(),
                    span: Span::new(0, 0),
                })?;
                if !arr.is_empty() {
                    let mut packed = Vec::with_capacity(arr.len() * 4);
                    for elem in arr {
                        let f = elem.as_f64().ok_or_else(|| CodecError::InvalidLiteral {
                            field: field_name.clone(),
                            expected: "finite float".into(),
                            raw: elem.to_string(),
                            span: Span::new(0, 0),
                        })? as f32;
                        packed.extend_from_slice(&f.to_le_bytes());
                    }
                    write_tag(out, field_num, 2);
                    write_varint(&mut *out, packed.len() as u64);
                    out.extend_from_slice(&packed);
                }
            }
            ColType::Array(_) => {
                let arr = val.as_array().ok_or_else(|| CodecError::InvalidLiteral {
                    field: field_name.clone(),
                    expected: "array".into(),
                    raw: val.to_string(),
                    span: Span::new(0, 0),
                })?;
                let elem_col = col.array_element().expect("array column");
                for elem in arr {
                    encode_column_value(out, field_num, &elem_col, elem)?;
                }
            }
            _ => {
                let s = val.to_string();
                write_tag(out, field_num, 2);
                write_varint(out, s.len() as u64);
                out.extend_from_slice(s.as_bytes());
            }
        }
        Ok(())
    }

    fn decode_json_bytes(field: &str, val: &Value) -> Result<Vec<u8>, CodecError> {
        if let Some(arr) = val.as_array() {
            let mut out = Vec::with_capacity(arr.len());
            for elem in arr {
                let b = elem
                    .as_u64()
                    .and_then(|u| u8::try_from(u).ok())
                    .ok_or_else(|| CodecError::InvalidLiteral {
                        field: field.to_owned(),
                        expected: "byte (0..=255)".into(),
                        raw: elem.to_string(),
                        span: Span::new(0, 0),
                    })?;
                out.push(b);
            }
            return Ok(out);
        }
        if let Some(s) = val.as_str() {
            let hex = s
                .strip_prefix("0x")
                .or_else(|| s.strip_prefix("0X"))
                .unwrap_or(s);
            if hex.len().is_multiple_of(2) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                let mut out = Vec::with_capacity(hex.len() / 2);
                for &[hi_b, lo_b] in hex.as_bytes().as_chunks::<2>().0 {
                    let hi = (hi_b as char).to_digit(16).unwrap_or(0);
                    let lo = (lo_b as char).to_digit(16).unwrap_or(0);
                    out.push(((hi << 4) | lo) as u8);
                }
                return Ok(out);
            }
            return Ok(s.as_bytes().to_vec());
        }
        Err(CodecError::InvalidLiteral {
            field: field.to_owned(),
            expected: "hex string or byte array".into(),
            raw: val.to_string(),
            span: Span::new(0, 0),
        })
    }

    fn proto3_field_type(ty: ColType) -> (&'static str, &'static str) {
        match ty {
            ColType::Bool => ("optional", "bool"),
            ColType::I64 => ("optional", "int64"),
            ColType::U64 => ("optional", "uint64"),
            ColType::F64 => ("optional", "double"),
            ColType::Bytes => ("optional", "bytes"),
            ColType::Vector(_) => ("repeated", "float"),
            ColType::Array(elem) => ("repeated", proto3_field_type(elem.col_type()).1),
            ColType::Text
            | ColType::Sym
            | ColType::Timestamp
            | ColType::Duration
            | ColType::Date
            | ColType::Uuid
            | ColType::Decimal => ("optional", "string"),
            _ => ("optional", "string"),
        }
    }

    fn sanitize_ident(raw: &str) -> String {
        let mut out: String = raw
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if out.is_empty() || out.as_bytes()[0].is_ascii_digit() {
            out.insert(0, '_');
        }
        out
    }

    fn sanitize_field_name(path: &[&str]) -> String {
        sanitize_ident(&path.join("_"))
    }
}
