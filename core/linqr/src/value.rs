//! Value types the standard library has no portable form for: a point in time, a calendar date
//! and a UUID. Each is a plain value with a total encoding, so `linqr` defines its meaning
//! without depending on a date or UUID crate.
//!
//! * [`Timestamp`]: an instant, as microseconds since 1970-01-01T00:00:00Z. No time zone.
//! * [`Date`]: a day of the proleptic Gregorian calendar, as days since 1970-01-01.
//! * [`Uuid`]: 128 bits, ordered as its 16 bytes are (the order of its canonical text).
//!
//! All three have equality, `<` and a sort order in both frontends.

use crate::capture::{driver_bind_param, driver_decide, driver_intern, IntoScalar, LinqField, Val};
use crate::entity::{
    leaf_column, ColType, ColumnDef, ColumnType, DecodeError, Field, NotNested, StaticDim,
    INERT_EXPR,
};
use crate::explicit::{Cap, EqSem, Ex, Operand, OrdSem};
use crate::group::Measure;
use crate::ir::{CmpOp, ExprId, ExprNode, FieldId, PlanArena, Scalar};
use std::cmp::Ordering;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MICROS_PER_DAY: i64 = 86_400_000_000;

/// An instant: microseconds since 1970-01-01T00:00:00Z.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(i64);

impl Timestamp {
    pub const EPOCH: Timestamp = Timestamp(0);

    pub const fn from_micros(micros: i64) -> Self {
        Timestamp(micros)
    }
    /// `None` if the instant is outside the representable range.
    pub fn from_millis(millis: i64) -> Option<Self> {
        millis.checked_mul(1_000).map(Timestamp)
    }
    /// `None` if the instant is outside the representable range.
    pub fn from_secs(secs: i64) -> Option<Self> {
        secs.checked_mul(1_000_000).map(Timestamp)
    }
    pub const fn micros(self) -> i64 {
        self.0
    }
    /// The calendar day this instant falls on, in UTC.
    pub fn date(self) -> Date {
        Date(self.0.div_euclid(MICROS_PER_DAY) as i32)
    }
}

/// `Err` if the time is outside the representable range or finer than a microsecond.
impl TryFrom<SystemTime> for Timestamp {
    type Error = ();
    fn try_from(t: SystemTime) -> Result<Self, ()> {
        let (span, sign) = match t.duration_since(UNIX_EPOCH) {
            Ok(after) => (after, 1),
            Err(before) => (before.duration(), -1),
        };
        if span.subsec_nanos() % 1_000 != 0 {
            return Err(());
        }
        i64::try_from(span.as_micros()).map(|m| Timestamp(sign * m)).map_err(|_| ())
    }
}
impl From<Timestamp> for SystemTime {
    fn from(t: Timestamp) -> SystemTime {
        let span = Duration::from_micros(t.0.unsigned_abs());
        if t.0 >= 0 { UNIX_EPOCH + span } else { UNIX_EPOCH - span }
    }
}
/// `1970-01-01T00:00:00.000000Z`.
impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let in_day = self.0.rem_euclid(MICROS_PER_DAY);
        let (secs, micros) = (in_day / 1_000_000, in_day % 1_000_000);
        write!(f, "{}T{:02}:{:02}:{:02}.{:06}Z", self.date(), secs / 3600, secs / 60 % 60, secs % 60, micros)
    }
}

/// A calendar day: days since 1970-01-01 in the proleptic Gregorian calendar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date(i32);

impl Date {
    pub const fn from_days(days: i32) -> Self {
        Date(days)
    }
    pub const fn days(self) -> i32 {
        self.0
    }
    /// `None` if there is no such day (`2023-02-29`, month 13) or it is out of range.
    pub fn from_ymd(year: i32, month: u32, day: u32) -> Option<Self> {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let len = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => return None,
        };
        if day == 0 || day > len {
            return None;
        }
        let (y, m, d) = (i64::from(year) - i64::from(month <= 2), i64::from(month), i64::from(day));
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        i32::try_from(era * 146_097 + doe - 719_468).ok().map(Date)
    }
    /// `(year, month, day)`.
    pub fn ymd(self) -> (i32, u32, u32) {
        let z = i64::from(self.0) + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        ((yoe + era * 400 + i64::from(month <= 2)) as i32, month as u32, day as u32)
    }
    /// Midnight UTC at the start of this day.
    pub fn start(self) -> Timestamp {
        Timestamp(i64::from(self.0) * MICROS_PER_DAY)
    }
}
/// `1970-01-01`.
impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (y, m, d) = self.ymd();
        write!(f, "{y:04}-{m:02}-{d:02}")
    }
}

/// A UUID: 128 bits. Ordered as its bytes, which is the order of its canonical text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Uuid(u128);

impl Uuid {
    pub const NIL: Uuid = Uuid(0);

    pub const fn from_u128(value: u128) -> Self {
        Uuid(value)
    }
    pub const fn as_u128(self) -> u128 {
        self.0
    }
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Uuid(u128::from_be_bytes(bytes))
    }
    pub const fn to_bytes(self) -> [u8; 16] {
        self.0.to_be_bytes()
    }
    /// Parses `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` or the same 32 digits without hyphens.
    pub fn parse_str(text: &str) -> Option<Self> {
        let hyphenated = text.len() == 36;
        if !hyphenated && text.len() != 32 {
            return None;
        }
        let mut value: u128 = 0;
        for (i, ch) in text.chars().enumerate() {
            if hyphenated && matches!(i, 8 | 13 | 18 | 23) {
                if ch != '-' {
                    return None;
                }
                continue;
            }
            value = value << 4 | u128::from(ch.to_digit(16)?);
        }
        Some(Uuid(value))
    }
}
/// Lowercase, hyphenated.
impl fmt::Display for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let v = self.0;
        write!(
            f,
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            v >> 96,
            v >> 80 & 0xffff,
            v >> 64 & 0xffff,
            v >> 48 & 0xffff,
            v & 0xffff_ffff_ffff
        )
    }
}

impl ColumnType for Timestamp {
    const COL: ColType = ColType::Timestamp;
    fn to_scalar(&self) -> Scalar { Scalar::Timestamp(self.0) }
    fn dup(&self) -> Self { *self }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::Timestamp(v) => Ok(Timestamp(v)),
            other => Err(DecodeError(format!("expected a timestamp scalar, got {:?}", other.kind()))),
        }
    }
    fn from_scalar(s: Scalar) -> Self {
        Self::try_from_scalar(s).unwrap_or_else(|e| panic!("{e}"))
    }
}
impl ColumnType for Date {
    const COL: ColType = ColType::Date;
    fn to_scalar(&self) -> Scalar { Scalar::Date(self.0) }
    fn dup(&self) -> Self { *self }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::Date(v) => Ok(Date(v)),
            other => Err(DecodeError(format!("expected a date scalar, got {:?}", other.kind()))),
        }
    }
    fn from_scalar(s: Scalar) -> Self {
        Self::try_from_scalar(s).unwrap_or_else(|e| panic!("{e}"))
    }
}
impl ColumnType for Uuid {
    const COL: ColType = ColType::Uuid;
    fn to_scalar(&self) -> Scalar { Scalar::Uuid(self.0) }
    fn dup(&self) -> Self { *self }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::Uuid(v) => Ok(Uuid(v)),
            other => Err(DecodeError(format!("expected a UUID scalar, got {:?}", other.kind()))),
        }
    }
    fn from_scalar(s: Scalar) -> Self {
        Self::try_from_scalar(s).unwrap_or_else(|e| panic!("{e}"))
    }
}

// A value type is a field like an enum is, through `Field`, so `#[derive(Queryable)]` needs no
// list of their names: any type implemented here can be a column.
macro_rules! value_type {
    ($($t:ty),+) => {$(
        impl Field for $t {
            type Proxy = Val<$t>;
            fn direct_field(path: &[&str]) -> Option<FieldId> { path.is_empty().then_some(FieldId(0)) }
            type Fields = NotNested;
            type Leaf = Ex<$t>;
            const LEAVES: usize = 1;
            const DIMS: usize = 0;
            const STATES: usize = 1;
            fn push_columns(prefix: &[&'static str], name: &'static str, out: &mut Vec<ColumnDef>) {
                out.push(leaf_column::<Self>(prefix, name));
            }
            fn push_static_dims(_: u16, _: &mut Vec<StaticDim>) {}
            fn make_proxy_at(arena: &mut PlanArena, _: &[usize], field_base: u16, _: usize) -> Val<$t> {
                Val::new(arena.intern(ExprNode::Field(FieldId(field_base))))
            }
            fn inert_proxy() -> Val<$t> { Val::new(INERT_EXPR) }
            fn fields_at(_: u16) -> NotNested { NotNested }
            fn leaf_at(a: &mut PlanArena, base: u16) -> Ex<$t> {
                Ex::new(a.intern(ExprNode::Field(FieldId(base))))
            }
            #[inline]
            fn scalar_at(&self, _: usize) -> Scalar { self.to_scalar() }
            fn duplicate(&self) -> Self { *self }
            #[inline]
            fn scan_leaf<Root: crate::entity::Queryable, const BASE: u16>(
                offset: usize,
            ) -> Option<crate::collections::prepared::Field<Root>> {
                (offset == 0)
                    .then(|| crate::collections::prepared::scalar_field::<Root, Self, BASE>())
                    .flatten()
            }
            #[inline]
            fn visit_leaf<Root: crate::entity::Queryable, V: crate::collections::prepared::ColumnVisitor<Root>>(
                offset: usize,
                base: u16,
                visitor: V,
                read: impl Fn(&Root) -> &Self,
            ) -> V::Out {
                if offset == 0 {
                    visitor.column(read)
                } else {
                    visitor.indirect(FieldId(base + offset as u16))
                }
            }
        }
        impl LinqField for $t {
            type Proxy = Val<$t>;
            const BRANCH_STATES: usize = 1;
        }
        impl crate::capture::RuleOutput for $t {
            type Proxy = Val<$t>;
            fn from_expr(id: ExprId) -> Val<$t> { Val::new(id) }
        }
        impl Measure for $t {
            type Base = $t;
        }
        impl IntoScalar for $t {
            fn into_scalar(self) -> Scalar { self.to_scalar() }
        }

        // Unadorned closures.
        impl PartialEq<$t> for Val<$t> {
            fn eq(&self, other: &$t) -> bool { decide(self.id, CmpOp::Eq, other.to_scalar()) }
            fn ne(&self, other: &$t) -> bool { !self.eq(other) }
        }
        impl PartialOrd<$t> for Val<$t> {
            fn partial_cmp(&self, other: &$t) -> Option<Ordering> {
                if self.lt(other) { Some(Ordering::Less) }
                else if self.eq(other) { Some(Ordering::Equal) }
                else { Some(Ordering::Greater) }
            }
            fn ge(&self, other: &$t) -> bool { decide(self.id, CmpOp::Ge, other.to_scalar()) }
            fn lt(&self, other: &$t) -> bool { !self.ge(other) }
            fn gt(&self, other: &$t) -> bool { decide(self.id, CmpOp::Gt, other.to_scalar()) }
            fn le(&self, other: &$t) -> bool { !self.gt(other) }
        }
        impl PartialEq<Val<$t>> for $t {
            fn eq(&self, other: &Val<$t>) -> bool { other.eq(self) }
            fn ne(&self, other: &Val<$t>) -> bool { other.ne(self) }
        }
        impl PartialOrd<Val<$t>> for $t {
            fn partial_cmp(&self, other: &Val<$t>) -> Option<Ordering> {
                if self.lt(other) { Some(Ordering::Less) }
                else if self.eq(other) { Some(Ordering::Equal) }
                else { Some(Ordering::Greater) }
            }
            fn lt(&self, other: &Val<$t>) -> bool { other.gt(self) }
            fn le(&self, other: &Val<$t>) -> bool { other.ge(self) }
            fn gt(&self, other: &Val<$t>) -> bool { other.lt(self) }
            fn ge(&self, other: &Val<$t>) -> bool { other.le(self) }
        }
        impl PartialEq<Option<$t>> for Val<Option<$t>> {
            fn eq(&self, other: &Option<$t>) -> bool {
                match other {
                    None => self.is_none(),
                    Some(v) => {
                        let rhs = driver_bind_param(v.to_scalar());
                        driver_decide(driver_intern(ExprNode::EqNullable(self.id, rhs)))
                    }
                }
            }
            fn ne(&self, other: &Option<$t>) -> bool { !self.eq(other) }
        }

        // `q!`.
        impl Operand<$t> for Cap<'_, $t> {
            fn into_ex(self, a: &mut PlanArena) -> Ex<$t> { Ex::new(a.bind_param(self.0.to_scalar())) }
        }
        impl Operand<Option<$t>> for Cap<'_, Option<$t>> {
            fn into_ex(self, a: &mut PlanArena) -> Ex<Option<$t>> {
                Ex::new(a.bind_param(self.0.map_or(Scalar::Null, |v| v.to_scalar())))
            }
        }
        impl EqSem for $t {
            fn eq(a: &mut PlanArena, l: Ex<Self>, r: Ex<Self>) -> ExprId {
                a.intern(ExprNode::Cmp(CmpOp::Eq, l.id, r.id))
            }
        }
        impl OrdSem for $t {}
    )+};
}
value_type!(Timestamp, Date, Uuid);

fn decide(column: ExprId, op: CmpOp, value: Scalar) -> bool {
    let rhs = driver_bind_param(value);
    driver_decide(driver_intern(ExprNode::Cmp(op, column, rhs)))
}
