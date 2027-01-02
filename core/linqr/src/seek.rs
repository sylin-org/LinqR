//! Stateless keyset pagination (`page`) over ordered queries.
//!
//! [`Plan::prepare_seek`] rewrites a sorted query into a single-round-trip
//! [`PreparedSeek`] that applies a null-safe, direction-aware lexicographic seek
//! predicate before sorting, requests `limit + 1` rows, and projects the caller's
//! output columns alongside the sort-key columns needed to mint the next
//! opaque [`Cursor`].

use crate::entity::{DecodeError, FromRow, Queryable, SymVal};
use crate::ir::{
    CmpOp, EnumMeta, EvalError, ExprId, ExprNode, FieldId, LogicalPlan, LogicalStage, OrderState,
    Plan, PlanArena, Real, Scalar, SortDir, SortSpec, UniqueDomain, ValueKind, ValueType,
};
use crate::value::Decimal;
use std::convert::Infallible;
use std::fmt;
use std::marker::PhantomData;
use std::str::FromStr;

const CURSOR_MAGIC: u8 = b'L';
const CURSOR_VERSION: u8 = 1;
const MAX_CURSOR_KEYS: usize = 32;
const MAX_CURSOR_FIELD_LEN: usize = 65_536;
const MAX_DECODED_CURSOR_LEN: usize = 3 + MAX_CURSOR_KEYS * (7 + MAX_CURSOR_FIELD_LEN);
const MAX_ENCODED_CURSOR_LEN: usize = (MAX_DECODED_CURSOR_LEN * 4).div_ceil(3);

const TAG_NULL: u8 = 0;
const TAG_BOOL: u8 = 1;
const TAG_I64: u8 = 2;
const TAG_U64: u8 = 3;
const TAG_STR: u8 = 4;
const TAG_SYM: u8 = 5;
const TAG_BYTES: u8 = 6;
const TAG_F64: u8 = 7;
const TAG_TIMESTAMP: u8 = 8;
const TAG_DATE: u8 = 9;
const TAG_UUID: u8 = 10;
const TAG_DECIMAL: u8 = 11;
const TAG_DURATION: u8 = 12;

const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Opaque, URL-safe keyset pagination cursor.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cursor(String);

/// Cursor inputs are checked against the complete sort when the question is prepared.
/// Omit `.after` for page one, or pass a typed option such as `None::<Cursor>`.
pub trait CursorInput {
    /// A missing token starts at the beginning.
    fn into_cursor(self) -> Option<Cursor>;
}

impl CursorInput for Cursor {
    fn into_cursor(self) -> Option<Cursor> {
        Some(self)
    }
}

impl CursorInput for String {
    fn into_cursor(self) -> Option<Cursor> {
        Some(Cursor(self))
    }
}

impl<C: AsRef<str> + ?Sized> CursorInput for &C {
    fn into_cursor(self) -> Option<Cursor> {
        Some(Cursor(self.as_ref().to_owned()))
    }
}

impl<C: CursorInput> CursorInput for Option<C> {
    fn into_cursor(self) -> Option<Cursor> {
        self.and_then(CursorInput::into_cursor)
    }
}

#[derive(Clone, Default)]
pub(crate) enum Position {
    #[default]
    First,
    After(Option<Cursor>),
    Number(usize),
    Conflict,
}

impl Cursor {
    /// Borrows the encoded URL-safe cursor token.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes this cursor and returns its encoded URL-safe token string.
    pub fn into_string(self) -> String {
        self.0
    }

    pub(crate) fn encode(scalars: &[Scalar]) -> Result<Self, String> {
        if scalars.len() > MAX_CURSOR_KEYS {
            return Err(format!(
                "cursor supports at most {MAX_CURSOR_KEYS} sort keys, got {}",
                scalars.len()
            ));
        }
        let mut buf = Vec::with_capacity(3 + scalars.len() * 9);
        buf.push(CURSOR_MAGIC);
        buf.push(CURSOR_VERSION);
        buf.push(scalars.len() as u8);
        for scalar in scalars {
            encode_scalar(&mut buf, scalar)?;
        }
        Ok(Self(base64url_encode(&buf)))
    }

    pub(crate) fn decode_tokens(&self) -> Result<Vec<DecodedToken>, String> {
        let bytes = base64url_decode(&self.0)?;
        if bytes.len() < 3 || bytes[0] != CURSOR_MAGIC || bytes[1] != CURSOR_VERSION {
            return Err("unrecognized cursor header".into());
        }
        let count = usize::from(bytes[2]);
        if count > MAX_CURSOR_KEYS {
            return Err(format!(
                "cursor sort key count {count} exceeds {MAX_CURSOR_KEYS}"
            ));
        }
        let mut pos = 3usize;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(decode_token(&bytes, &mut pos)?);
        }
        if pos != bytes.len() {
            return Err("trailing bytes in cursor".into());
        }
        Ok(out)
    }
}

impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Cursor {
    type Err = Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.to_owned()))
    }
}

impl AsRef<str> for Cursor {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum DecodedToken {
    Scalar(Scalar),
    Enum { ord: u16, name: String },
}

fn base64url_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(B64_URL[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64_URL[((n >> 12) & 0x3f) as usize] as char);
        out.push(B64_URL[((n >> 6) & 0x3f) as usize] as char);
        out.push(B64_URL[(n & 0x3f) as usize] as char);
        i += 3;
    }
    match input.len() - i {
        1 => {
            let n = (input[i] as u32) << 16;
            out.push(B64_URL[((n >> 18) & 0x3f) as usize] as char);
            out.push(B64_URL[((n >> 12) & 0x3f) as usize] as char);
        }
        2 => {
            let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
            out.push(B64_URL[((n >> 18) & 0x3f) as usize] as char);
            out.push(B64_URL[((n >> 12) & 0x3f) as usize] as char);
            out.push(B64_URL[((n >> 6) & 0x3f) as usize] as char);
        }
        _ => {}
    }
    out
}

#[inline]
fn b64url_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

fn base64url_decode(input: &str) -> Result<Vec<u8>, String> {
    let bytes = input.as_bytes();
    if bytes.len() > MAX_ENCODED_CURSOR_LEN {
        return Err(format!(
            "cursor length {} exceeds maximum {MAX_ENCODED_CURSOR_LEN}",
            bytes.len()
        ));
    }
    let rem = bytes.len() % 4;
    if rem == 1 {
        return Err("invalid base64url cursor length".into());
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3 + rem);
    let full_end = bytes.len() - rem;
    let mut i = 0;
    while i < full_end {
        let a = b64url_val(bytes[i]).ok_or_else(|| "invalid base64url character".to_owned())?;
        let b = b64url_val(bytes[i + 1]).ok_or_else(|| "invalid base64url character".to_owned())?;
        let c = b64url_val(bytes[i + 2]).ok_or_else(|| "invalid base64url character".to_owned())?;
        let d = b64url_val(bytes[i + 3]).ok_or_else(|| "invalid base64url character".to_owned())?;
        let n = ((a as u32) << 18) | ((b as u32) << 12) | ((c as u32) << 6) | (d as u32);
        out.push((n >> 16) as u8);
        out.push((n >> 8) as u8);
        out.push(n as u8);
        i += 4;
    }
    match rem {
        2 => {
            let a = b64url_val(bytes[i]).ok_or_else(|| "invalid base64url character".to_owned())?;
            let b =
                b64url_val(bytes[i + 1]).ok_or_else(|| "invalid base64url character".to_owned())?;
            if b & 0x0f != 0 {
                return Err("non-canonical trailing bits in cursor".into());
            }
            out.push((a << 2) | (b >> 4));
        }
        3 => {
            let a = b64url_val(bytes[i]).ok_or_else(|| "invalid base64url character".to_owned())?;
            let b =
                b64url_val(bytes[i + 1]).ok_or_else(|| "invalid base64url character".to_owned())?;
            let c =
                b64url_val(bytes[i + 2]).ok_or_else(|| "invalid base64url character".to_owned())?;
            if c & 0x03 != 0 {
                return Err("non-canonical trailing bits in cursor".into());
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        }
        _ => {}
    }
    Ok(out)
}

fn encode_len_bytes(buf: &mut Vec<u8>, bytes: &[u8], what: &str) -> Result<(), String> {
    if bytes.len() > MAX_CURSOR_FIELD_LEN {
        return Err(format!(
            "{what} length {} exceeds {MAX_CURSOR_FIELD_LEN}",
            bytes.len()
        ));
    }
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(bytes);
    Ok(())
}

fn encode_scalar(buf: &mut Vec<u8>, scalar: &Scalar) -> Result<(), String> {
    match scalar {
        Scalar::Null => buf.push(TAG_NULL),
        Scalar::Bool(b) => {
            buf.push(TAG_BOOL);
            buf.push(u8::from(*b));
        }
        Scalar::I64(v) => {
            buf.push(TAG_I64);
            buf.extend_from_slice(&v.to_be_bytes());
        }
        Scalar::U64(v) => {
            buf.push(TAG_U64);
            buf.extend_from_slice(&v.to_be_bytes());
        }
        Scalar::Str(s) => {
            buf.push(TAG_STR);
            encode_len_bytes(buf, s.as_bytes(), "string sort key")?;
        }
        Scalar::Sym(sym) => {
            let name = sym
                .variants
                .get(usize::from(sym.ord))
                .ok_or_else(|| format!("invalid enum ordinal {}", sym.ord))?;
            buf.push(TAG_SYM);
            buf.extend_from_slice(&sym.ord.to_be_bytes());
            encode_len_bytes(buf, name.as_bytes(), "enum variant name")?;
        }
        Scalar::Bytes(b) => {
            buf.push(TAG_BYTES);
            encode_len_bytes(buf, b, "byte sort key")?;
        }
        Scalar::F64(r) => {
            if !r.is_finite() {
                return Err("non-finite float cannot appear in cursor".into());
            }
            let normalized = if r.0 == 0.0 { 0.0f64 } else { r.0 };
            buf.push(TAG_F64);
            buf.extend_from_slice(&normalized.to_bits().to_be_bytes());
        }
        Scalar::Timestamp(us) => {
            buf.push(TAG_TIMESTAMP);
            buf.extend_from_slice(&us.to_be_bytes());
        }
        Scalar::Duration(us) => {
            buf.push(TAG_DURATION);
            buf.extend_from_slice(&us.to_be_bytes());
        }
        Scalar::Date(days) => {
            buf.push(TAG_DATE);
            buf.extend_from_slice(&days.to_be_bytes());
        }
        Scalar::Uuid(u) => {
            buf.push(TAG_UUID);
            buf.extend_from_slice(&u.to_be_bytes());
        }
        Scalar::Decimal(d) => {
            buf.push(TAG_DECIMAL);
            buf.extend_from_slice(&d.to_ordered_bytes());
        }
        Scalar::Vector(_) | Scalar::Array(_) | Scalar::List(_) | Scalar::Invalid(_) => {
            return Err(format!(
                "unsupported scalar kind {:?} in cursor",
                scalar.kind()
            ));
        }
    }
    Ok(())
}

fn take_bytes<'a>(bytes: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8], String> {
    let end = pos
        .checked_add(n)
        .filter(|&e| e <= bytes.len())
        .ok_or_else(|| "truncated cursor payload".to_owned())?;
    let slice = &bytes[*pos..end];
    *pos = end;
    Ok(slice)
}

fn read_u32_len_bytes<'a>(bytes: &'a [u8], pos: &mut usize) -> Result<&'a [u8], String> {
    let raw = take_bytes(bytes, pos, 4)?;
    let len = u32::from_be_bytes(raw.try_into().unwrap()) as usize;
    if len > MAX_CURSOR_FIELD_LEN {
        return Err(format!(
            "cursor field length {len} exceeds {MAX_CURSOR_FIELD_LEN}"
        ));
    }
    take_bytes(bytes, pos, len)
}

fn decode_token(bytes: &[u8], pos: &mut usize) -> Result<DecodedToken, String> {
    let tag = take_bytes(bytes, pos, 1)?[0];
    match tag {
        TAG_NULL => Ok(DecodedToken::Scalar(Scalar::Null)),
        TAG_BOOL => {
            let b = take_bytes(bytes, pos, 1)?[0];
            if b > 1 {
                return Err(format!("invalid boolean byte {b} in cursor"));
            }
            Ok(DecodedToken::Scalar(Scalar::Bool(b != 0)))
        }
        TAG_I64 => {
            let raw = take_bytes(bytes, pos, 8)?;
            Ok(DecodedToken::Scalar(Scalar::I64(i64::from_be_bytes(
                raw.try_into().unwrap(),
            ))))
        }
        TAG_U64 => {
            let raw = take_bytes(bytes, pos, 8)?;
            Ok(DecodedToken::Scalar(Scalar::U64(u64::from_be_bytes(
                raw.try_into().unwrap(),
            ))))
        }
        TAG_STR => {
            let slice = read_u32_len_bytes(bytes, pos)?;
            let s = std::str::from_utf8(slice)
                .map_err(|_| "invalid UTF-8 in cursor string".to_owned())?;
            Ok(DecodedToken::Scalar(Scalar::Str(s.to_owned())))
        }
        TAG_SYM => {
            let ord_raw = take_bytes(bytes, pos, 2)?;
            let ord = u16::from_be_bytes(ord_raw.try_into().unwrap());
            let slice = read_u32_len_bytes(bytes, pos)?;
            let name = std::str::from_utf8(slice)
                .map_err(|_| "invalid UTF-8 in cursor enum variant".to_owned())?
                .to_owned();
            Ok(DecodedToken::Enum { ord, name })
        }
        TAG_BYTES => {
            let slice = read_u32_len_bytes(bytes, pos)?;
            Ok(DecodedToken::Scalar(Scalar::Bytes(slice.to_vec())))
        }
        TAG_F64 => {
            let raw = take_bytes(bytes, pos, 8)?;
            let f = f64::from_bits(u64::from_be_bytes(raw.try_into().unwrap()));
            if !f.is_finite() {
                return Err("non-finite float in cursor".into());
            }
            let normalized = if f == 0.0 { 0.0f64 } else { f };
            Ok(DecodedToken::Scalar(Scalar::F64(Real(normalized))))
        }
        TAG_TIMESTAMP => {
            let raw = take_bytes(bytes, pos, 8)?;
            Ok(DecodedToken::Scalar(Scalar::Timestamp(i64::from_be_bytes(
                raw.try_into().unwrap(),
            ))))
        }
        TAG_DURATION => {
            let raw = take_bytes(bytes, pos, 8)?;
            Ok(DecodedToken::Scalar(Scalar::Duration(i64::from_be_bytes(
                raw.try_into().unwrap(),
            ))))
        }
        TAG_DATE => {
            let raw = take_bytes(bytes, pos, 4)?;
            Ok(DecodedToken::Scalar(Scalar::Date(i32::from_be_bytes(
                raw.try_into().unwrap(),
            ))))
        }
        TAG_UUID => {
            let raw = take_bytes(bytes, pos, 16)?;
            Ok(DecodedToken::Scalar(Scalar::Uuid(u128::from_be_bytes(
                raw.try_into().unwrap(),
            ))))
        }
        TAG_DECIMAL => {
            let raw = take_bytes(bytes, pos, 24)?;
            let d = Decimal::from_ordered_bytes(raw.try_into().unwrap())
                .ok_or_else(|| "invalid decimal bytes in cursor".to_owned())?;
            Ok(DecodedToken::Scalar(Scalar::Decimal(d)))
        }
        other => Err(format!("unknown cursor scalar tag {other}")),
    }
}

/// One page returned by [`Query::page`](crate::Query::page) or [`PreparedSeek::finish_rows`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeekPage<T> {
    /// Rows included in this page, in the query's sort order.
    pub items: Vec<T>,
    /// Opaque cursor pointing to the last row when more rows follow, or `None` at the end.
    pub next: Option<Cursor>,
    /// Whether at least one additional row exists after this page.
    pub has_more: bool,
}

/// A page with the matching population before any cursor or numbered offset.
/// A changing source may expose different snapshots to the count and page reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CountedPage<T> {
    /// Rows in query order.
    pub items: Vec<T>,
    /// Token for resuming after this page, if more rows follow.
    pub next: Option<Cursor>,
    /// Whether the page read found another row.
    pub has_more: bool,
    /// Count of all matching rows before pagination.
    pub total: usize,
}

impl<T> SeekPage<T> {
    pub(crate) fn counted(self, total: usize) -> CountedPage<T> {
        let Self {
            items,
            next,
            has_more,
        } = self;
        CountedPage {
            items,
            next,
            has_more,
            total,
        }
    }
}

/// Errors returned when preparing or executing keyset pagination.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SeekError<E = EvalError> {
    /// The requested page limit was zero.
    ZeroLimit,
    /// A page accepts only one position.
    ConflictingPosition,
    /// Page offset or lookahead exceeds the supported range.
    WindowOverflow,
    /// Page numbers start at one.
    ZeroNumber,
    /// The plan does not end with an `order_by` stage.
    RequiresOrderBy,
    /// The trailing `order_by` does not include a unique key for a total order.
    RequiresUniqueSortKey,
    /// The plan already contains a `skip` or `take` stage before `page`.
    WindowBeforeSeek,
    /// The supplied cursor token was malformed or mismatched the sort keys.
    InvalidCursor(String),
    /// The underlying source or evaluator returned an error.
    Source(E),
}

impl<E: fmt::Display> fmt::Display for SeekError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroNumber => f.write_str("Page numbers start at one"),
            Self::WindowOverflow => {
                f.write_str("Page offset or lookahead exceeds the supported range")
            }
            Self::ConflictingPosition => f.write_str("A page accepts only one position"),
            Self::ZeroLimit => f.write_str("seek limit must be greater than zero"),
            Self::RequiresOrderBy => f.write_str("page requires a trailing order_by"),
            Self::RequiresUniqueSortKey => {
                f.write_str("page requires a total order including a unique key")
            }
            Self::WindowBeforeSeek => {
                f.write_str("page cannot be used on a plan that already has skip or take")
            }
            Self::InvalidCursor(reason) => write!(f, "invalid seek cursor: {reason}"),
            Self::Source(err) => err.fmt(f),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for SeekError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(err) => Some(err),
            _ => None,
        }
    }
}

impl<E> SeekError<E> {
    pub(crate) fn map_source<E2>(self, f: impl FnOnce(E) -> E2) -> SeekError<E2> {
        match self {
            Self::ZeroNumber => SeekError::ZeroNumber,
            Self::WindowOverflow => SeekError::WindowOverflow,
            Self::ConflictingPosition => SeekError::ConflictingPosition,
            Self::ZeroLimit => SeekError::ZeroLimit,
            Self::RequiresOrderBy => SeekError::RequiresOrderBy,
            Self::RequiresUniqueSortKey => SeekError::RequiresUniqueSortKey,
            Self::WindowBeforeSeek => SeekError::WindowBeforeSeek,
            Self::InvalidCursor(msg) => SeekError::InvalidCursor(msg),
            Self::Source(e) => SeekError::Source(f(e)),
        }
    }
}

/// Compiled single-round-trip keyset seek plan ready for execution by in-memory
/// collections or database drivers.
pub struct PreparedSeek<T: Queryable, Out> {
    exec_plan: LogicalPlan<T>,
    layout: SeekLayout,
    _out: PhantomData<fn() -> Out>,
}

/// Only the row split and page boundary survive dispatch. In particular an
/// async cursor need not retain a second copy of the plan or cursor token.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SeekLayout {
    pub(crate) limit: usize,
    out_width: usize,
    key_len: usize,
}

impl<T: Queryable, Out> Clone for PreparedSeek<T, Out> {
    fn clone(&self) -> Self {
        Self {
            exec_plan: self.exec_plan.clone(),
            layout: self.layout,
            _out: PhantomData,
        }
    }
}

impl<T: Queryable, Out> fmt::Debug for PreparedSeek<T, Out> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedSeek")
            .field("plan", &self.exec_plan)
            .field("limit", &self.layout.limit)
            .field("out_width", &self.layout.out_width)
            .field("key_len", &self.layout.key_len)
            .finish()
    }
}

impl<T: Queryable, Out, C> crate::Question<T, crate::exec::SeekOp<Out, C>> {
    /// Inspect deferred errors after the full set of requested columns has been checked.
    pub fn into_prepared_seek(self) -> Result<PreparedSeek<T, Out>, SeekError> {
        let layout = self.layout()?;
        Ok(PreparedSeek {
            exec_plan: self.into_parts().0,
            layout,
            _out: PhantomData,
        })
    }
}

impl<T: Queryable> PreparedSeek<T, T> {
    /// Converts this prepared seek into a whole-row [`Plan`] truncated to the page window.
    pub fn into_windowed_plan(self) -> Plan<T> {
        Plan::from_logical(self.window(0))
    }
}

impl<T: Queryable, Out> PreparedSeek<T, Out> {
    /// Discard only the trailing key projection and the lookahead row.
    pub fn into_projected_window(self) -> Plan<T, Out, crate::ir::Projected> {
        let width = self.layout.out_width;
        Plan::from_logical(self.window(width))
    }

    fn window(mut self, width: usize) -> LogicalPlan<T> {
        let data = self.exec_plan.data_mut();
        // The window still consumes its ordering keys. Keep only those intrinsic
        // expressions when a later terminal supplies the actual output projection.
        data.projections.truncate(width);
        if let Some(LogicalStage::Take(n)) = data.stages.last_mut() {
            *n = self.layout.limit;
        }
        self.exec_plan
    }

    fn bind_position(&mut self, position: &Position) -> Result<(), SeekError> {
        let size = self.layout.limit;
        if size == 0 {
            return Err(SeekError::ZeroLimit);
        }
        let offset = match position {
            Position::Conflict => return Err(SeekError::ConflictingPosition),
            Position::Number(n) => n
                .checked_sub(1)
                .ok_or(SeekError::ZeroNumber)?
                .checked_mul(size)
                .ok_or(SeekError::WindowOverflow)?,
            _ => 0,
        };
        offset
            .checked_add(size)
            .and_then(|n| n.checked_add(1))
            .ok_or(SeekError::WindowOverflow)?;
        if let Position::After(Some(token)) = position {
            return self.bind_cursor(token);
        }
        if offset > 0 {
            let stages = &mut self.exec_plan.data_mut().stages;
            stages.insert(stages.len() - 1, LogicalStage::Skip(offset));
            self.exec_plan.validate().map_err(SeekError::Source)?;
        }
        Ok(())
    }

    // Preserve the complete column demand even if binding a token fails.
    // The only suffix built by seek_shape is the effective sort and lookahead.
    fn bind_cursor(&mut self, cur: &Cursor) -> Result<(), SeekError> {
        let data = self.exec_plan.data_mut();
        let index = data.stages.len() - 2;
        let LogicalStage::Sort(effective_keys) = &data.stages[index] else {
            unreachable!("prepared seek ends with sort and take");
        };
        let tokens = cur.decode_tokens().map_err(SeekError::InvalidCursor)?;
        if tokens.len() != effective_keys.len() {
            return Err(SeekError::InvalidCursor(format!(
                "expected {} sort key values, got {}",
                effective_keys.len(),
                tokens.len()
            )));
        }
        let mut vals = Vec::with_capacity(tokens.len());
        for (idx, (tok, key_spec)) in tokens.into_iter().zip(effective_keys).enumerate() {
            let ty = data.arena.ty(key_spec.expr);
            vals.push(validate_cursor_token(tok, ty, idx)?);
        }
        let seek_pred = build_seek_predicate(&mut data.arena, effective_keys, &vals);
        data.stages.insert(index, LogicalStage::Filter(seek_pred));
        data.cursor_stage = Some(index);
        self.exec_plan.validate().map_err(SeekError::Source)
    }

    /// Returns the compiled logical plan including cursor predicate, sort keys, and lookahead limit.
    pub fn logical_plan(&self) -> &LogicalPlan<T> {
        &self.exec_plan
    }

    /// Consumes this prepared seek and returns its compiled [`LogicalPlan`].
    pub fn into_logical_plan(self) -> LogicalPlan<T> {
        self.exec_plan
    }

    /// Returns the caller-requested page size (excluding the extra lookahead row).
    pub fn limit(&self) -> usize {
        self.layout.limit
    }

    /// Consumes the `limit + 1` projected scalar rows returned by executing [`Self::logical_plan`],
    /// decoding up to `limit` output items and building `next` iff `has_more` is `true`.
    pub fn finish_rows(&self, raw_rows: Vec<Vec<Scalar>>) -> Result<SeekPage<Out>, DecodeError>
    where
        Out: FromRow,
    {
        self.layout.finish(raw_rows.into_iter())
    }
}

impl SeekLayout {
    pub(crate) fn finish<Out: FromRow>(
        self,
        raw_rows: impl ExactSizeIterator<Item = Vec<Scalar>>,
    ) -> Result<SeekPage<Out>, DecodeError> {
        let has_more = raw_rows.len() > self.limit;
        let keep = raw_rows.len().min(self.limit);
        let expected_width = self.out_width + self.key_len;
        let mut items = Vec::with_capacity(keep);
        let mut last_keys: Option<Vec<Scalar>> = None;

        for (idx, mut row) in raw_rows.take(self.limit).enumerate() {
            if row.len() != expected_width {
                return Err(DecodeError::new(format!(
                    "seek row width mismatch: expected {expected_width}, got {}",
                    row.len()
                )));
            }
            if has_more && idx + 1 == keep {
                last_keys = Some(row.split_off(self.out_width));
            } else {
                row.truncate(self.out_width);
            }
            items.push(Out::take_row(&mut row)?);
        }

        let next = match last_keys {
            Some(keys) => Some(Cursor::encode(&keys).map_err(DecodeError::new)?),
            None => None,
        };

        Ok(SeekPage {
            items,
            next,
            has_more,
        })
    }
}

fn validate_cursor_token(
    token: DecodedToken,
    ty: ValueType,
    idx: usize,
) -> Result<Scalar, SeekError> {
    match token {
        DecodedToken::Scalar(Scalar::Null) => {
            if ty.nullable || ty.kind == ValueKind::Null {
                Ok(Scalar::Null)
            } else {
                Err(SeekError::InvalidCursor(format!(
                    "null cursor value at key {idx} for non-nullable column"
                )))
            }
        }
        DecodedToken::Enum { ord, name } => match ty.kind {
            ValueKind::Enum(EnumMeta { variants }) => {
                if variants.get(usize::from(ord)).copied() == Some(name.as_str()) {
                    Ok(Scalar::Sym(SymVal { ord, variants }))
                } else {
                    Err(SeekError::InvalidCursor(format!(
                        "enum variant ({ord}, {name:?}) does not match sort key {idx}"
                    )))
                }
            }
            other => Err(SeekError::InvalidCursor(format!(
                "enum cursor value at key {idx} does not match {other:?}"
            ))),
        },
        DecodedToken::Scalar(scalar) => {
            let ok = matches!(
                (&scalar, ty.kind),
                (Scalar::Bool(_), ValueKind::Bool)
                    | (Scalar::I64(_), ValueKind::I64)
                    | (Scalar::U64(_), ValueKind::U64)
                    | (Scalar::Str(_), ValueKind::Str)
                    | (Scalar::Bytes(_), ValueKind::Bytes)
                    | (Scalar::F64(_), ValueKind::F64)
                    | (Scalar::Timestamp(_), ValueKind::Timestamp)
                    | (Scalar::Duration(_), ValueKind::Duration)
                    | (Scalar::Date(_), ValueKind::Date)
                    | (Scalar::Uuid(_), ValueKind::Uuid)
                    | (Scalar::Decimal(_), ValueKind::Decimal)
            );
            if ok {
                Ok(scalar)
            } else {
                Err(SeekError::InvalidCursor(format!(
                    "cursor scalar {:?} at key {idx} does not match {:?}",
                    scalar.kind(),
                    ty.kind
                )))
            }
        }
    }
}

fn after_expr(arena: &mut PlanArena, spec: SortSpec, val: &Scalar) -> ExprId {
    match (spec.dir, val) {
        (SortDir::Asc, Scalar::Null) => arena.intern(ExprNode::IsNotNull(spec.expr)),
        (SortDir::Asc, _) => {
            let param = arena.bind_param(val.clone());
            arena.compare(CmpOp::Gt, spec.expr, param)
        }
        (SortDir::Desc, Scalar::Null) => arena.intern(ExprNode::ConstBool(false)),
        (SortDir::Desc, _) => {
            let param = arena.bind_param(val.clone());
            let lt = arena.compare(CmpOp::Lt, spec.expr, param);
            if arena.ty(spec.expr).nullable {
                let is_null = arena.intern(ExprNode::IsNull(spec.expr));
                arena.mk_or(lt, is_null)
            } else {
                lt
            }
        }
    }
}

fn eq_expr(arena: &mut PlanArena, key: ExprId, val: &Scalar) -> ExprId {
    if *val == Scalar::Null {
        arena.intern(ExprNode::IsNull(key))
    } else {
        let param = arena.bind_param(val.clone());
        arena.compare(CmpOp::Eq, key, param)
    }
}

fn build_seek_predicate(arena: &mut PlanArena, keys: &[SortSpec], vals: &[Scalar]) -> ExprId {
    debug_assert!(!keys.is_empty());
    debug_assert_eq!(keys.len(), vals.len());
    let m = keys.len();
    let mut acc = after_expr(arena, keys[m - 1], &vals[m - 1]);
    for i in (0..m - 1).rev() {
        let eq = eq_expr(arena, keys[i].expr, &vals[i]);
        let after = after_expr(arena, keys[i], &vals[i]);
        let tie = arena.mk_and(eq, acc);
        acc = arena.mk_or(after, tie);
    }
    acc
}

impl<T: Queryable, Out: FromRow, M> Plan<T, Out, M> {
    /// Prepares this plan for stateless keyset pagination after `cursor` with page size `limit`.
    pub fn prepare_seek(
        &self,
        cursor: Option<&Cursor>,
        limit: usize,
    ) -> Result<PreparedSeek<T, Out>, SeekError> {
        let (exec_plan, layout) = self.prepare_page(&Position::After(cursor.cloned()), limit);
        Ok(PreparedSeek {
            exec_plan,
            layout: layout?,
            _out: PhantomData,
        })
    }
}

impl<T: Queryable> LogicalPlan<T> {
    pub(crate) fn prepare_page(
        &self,
        position: &Position,
        limit: usize,
    ) -> (Self, Result<SeekLayout, SeekError>) {
        match self.seek_shape(limit) {
            Ok(mut page) => {
                let layout = page.bind_position(position).map(|_| page.layout);
                (page.exec_plan, layout)
            }
            Err(err) => (self.clone(), Err(err)),
        }
    }

    fn seek_shape(&self, limit: usize) -> Result<PreparedSeek<T, T>, SeekError> {
        self.validate().map_err(SeekError::Source)?;

        if self.has_window() {
            return Err(SeekError::WindowBeforeSeek);
        }
        let stages = self.stages();

        let src_arena = self.arena();
        let (eff, domain) = self.order_with_domain(OrderState::UnorderedBag);
        if eff.keys.is_empty() {
            return Err(SeekError::RequiresOrderBy);
        }

        // Strip only consecutive trailing infallible `Sort` stages; the synthesized trailing
        // `Sort(effective_keys)` subsumes them while preserving earlier checked barriers.
        let mut sort_start = stages.len();
        while sort_start > 0 {
            if let LogicalStage::Sort(keys) = &stages[sort_start - 1]
                && keys.iter().all(|k| !src_arena.is_fallible(k.expr))
            {
                sort_start -= 1;
                continue;
            }
            break;
        }

        let mut out_plan = Plan::<T>::new();
        let data = out_plan.logical.data_mut();
        data.arena = PlanArena::for_schema(T::schema());

        // 1. Prefix stages before the stripped trailing infallible `Sort`(s).
        for stage in &stages[..sort_start] {
            data.stages
                .push(stage.import_into(&mut data.arena, src_arena));
        }

        // 2. Authoritative inherited sort keys from `LogicalPlan::effective_order`.
        let mut effective_keys: Vec<SortSpec> = eff
            .keys
            .iter()
            .map(|k| SortSpec {
                expr: data.arena.import_expr(src_arena, k.expr),
                dir: k.dir,
            })
            .collect();

        // Only entity rows can borrow an implicit tie-breaker from the source.
        // Group keys must be covered by the actual order in this generation.
        if !eff.keys_unique {
            let UniqueDomain::Entity(key @ [_, ..]) = domain else {
                return Err(SeekError::RequiresUniqueSortKey);
            };
            for &pk in key {
                let expr = data.arena.intern(ExprNode::Field(pk));
                if !effective_keys.iter().any(|k| k.expr == expr) {
                    effective_keys.push(SortSpec {
                        expr,
                        dir: SortDir::Asc,
                    });
                }
            }
        }
        data.cursor_requires_entity_key = matches!(domain, UniqueDomain::Entity(_));

        if effective_keys.len() > MAX_CURSOR_KEYS {
            return Err(SeekError::InvalidCursor(format!(
                "sort key count {} exceeds maximum {MAX_CURSOR_KEYS}",
                effective_keys.len()
            )));
        }

        // 3. Trailing Sort(effective_keys).
        let key_len = effective_keys.len();
        data.stages.push(LogicalStage::Sort(effective_keys.clone()));

        // 4. Take(limit + 1) to detect `has_more` in one round-trip.
        data.stages
            .push(LogicalStage::Take(limit.saturating_add(1)));

        // 5. Projections: `[out_0..out_{k-1}, key_0..key_{m-1}]`.
        let mut projections: Vec<ExprId> = if self.projections().is_empty() && !self.has_group() {
            (0..T::LEAVES)
                .map(|i| data.arena.intern(ExprNode::Field(FieldId(i as u16))))
                .collect()
        } else {
            self.projections()
                .iter()
                .map(|&id| data.arena.import_expr(src_arena, id))
                .collect()
        };
        let out_width = projections.len();
        data.cursor_keys
            .extend(effective_keys.iter().map(|k| k.expr));
        projections.extend_from_slice(&data.cursor_keys);
        data.projections = projections;

        out_plan.logical.validate().map_err(SeekError::Source)?;

        Ok(PreparedSeek {
            exec_plan: out_plan.logical,
            layout: SeekLayout {
                limit,
                out_width,
                key_len,
            },
            _out: PhantomData,
        })
    }
}
