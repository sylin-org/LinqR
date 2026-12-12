//! Value types the standard library has no portable form for: a point in time, a calendar date
//! and a UUID. Each is a plain value with a total encoding, so `linqr` defines its meaning
//! without depending on a date or UUID crate.
//!
//! * [`Timestamp`]: an instant, as microseconds since 1970-01-01T00:00:00Z. No time zone.
//! * [`Date`]: a day of the proleptic Gregorian calendar, as days since 1970-01-01.
//! * [`Uuid`]: 128 bits, ordered as its 16 bytes are (the order of its canonical text).
//! * [`Decimal`]: exact base-10 fixed-point decimal (96-bit signed mantissa, scale `0..=28`),
//!   normalized so trailing fractional zeros and `-0` collapse to one value.
//!
//! All four have equality, `<` and a sort order in both frontends; [`Decimal`] also supports
//! checked `+`, `-`, `*`, `/`, `sum`, `min`, `max`, and `avg`.

use crate::capture::{driver_bind_param, driver_decide, driver_intern, IntoScalar, LinqField, Val};
use crate::entity::{
    leaf_column, ColType, ColumnDef, ColumnType, DecodeError, Field, NotNested, StaticDim,
    INERT_EXPR,
};
use crate::explicit::{Cap, EqSem, Ex, NumSem, Operand, OrdSem};
use crate::group::Measure;
use crate::ir::{ArithOp, CmpOp, EvalError, ExprId, ExprNode, FieldId, PlanArena, Scalar};
use std::cmp::Ordering;
use std::fmt;
use std::ops::{Add, Div, Mul, Neg, Sub};
use std::str::FromStr;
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

/// Exact base-10 fixed-point number (`mantissa * 10^-scale`), normalized so trailing fractional
/// zeros and `-0` collapse (`12.50 == 12.5`, `-0.00 == 0`).
///
/// The domain matches 96-bit signed magnitude (`|mantissa| <= 2^96 - 1`) and `scale` in `0..=28`,
/// which round-trips losslessly with `rust_decimal::Decimal`, PostgreSQL `NUMERIC`, and BSON
/// `Decimal128`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Decimal {
    mantissa: i128,
    scale: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct U192([u64; 3]); // [lo, mid, hi]

impl U192 {
    const ZERO: Self = Self([0, 0, 0]);

    #[inline]
    fn mul_u128(a: u128, b: u128) -> Option<Self> {
        let (a0, a1) = (a as u64 as u128, a >> 64);
        let (b0, b1) = (b as u64 as u128, b >> 64);
        let p00 = a0 * b0;
        let p01 = a0 * b1;
        let p10 = a1 * b0;
        let p11 = a1 * b1;
        let w0 = p00 as u64;
        let (mid1, c1) = (p00 >> 64).overflowing_add(p01);
        let (mid2, c2) = mid1.overflowing_add(p10);
        let w1 = mid2 as u64;
        let carry_to_2 = (mid2 >> 64) + ((c1 as u128) << 64) + ((c2 as u128) << 64);
        let w2_wide = p11.checked_add(carry_to_2)?;
        let w2 = u64::try_from(w2_wide).ok()?;
        Some(Self([w0, w1, w2]))
    }

    #[inline]
    fn div_rem_10(self) -> (Self, u64) {
        let r2 = u128::from(self.0[2]);
        let q2 = (r2 / 10) as u64;
        let rem2 = r2 % 10;
        let r1 = (rem2 << 64) | u128::from(self.0[1]);
        let q1 = (r1 / 10) as u64;
        let rem1 = r1 % 10;
        let r0 = (rem1 << 64) | u128::from(self.0[0]);
        let q0 = (r0 / 10) as u64;
        let rem0 = (r0 % 10) as u64;
        (Self([q0, q1, q2]), rem0)
    }

    #[inline]
    fn as_u128(self) -> Option<u128> {
        if self.0[2] != 0 {
            None
        } else {
            Some((u128::from(self.0[1]) << 64) | u128::from(self.0[0]))
        }
    }

    #[inline]
    fn twos_complement_neg(self) -> Self {
        let (n0, c0) = (!self.0[0]).overflowing_add(1);
        let (n1, c1) = (!self.0[1]).overflowing_add(u64::from(c0));
        let n2 = (!self.0[2]).wrapping_add(u64::from(c1));
        Self([n0, n1, n2])
    }

    #[inline]
    fn wrapping_add(self, rhs: Self) -> Self {
        let (w0, c0) = self.0[0].overflowing_add(rhs.0[0]);
        let (t1, c1a) = self.0[1].overflowing_add(rhs.0[1]);
        let (w1, c1b) = t1.overflowing_add(u64::from(c0));
        let w2 = self.0[2]
            .wrapping_add(rhs.0[2])
            .wrapping_add(u64::from(c1a || c1b));
        Self([w0, w1, w2])
    }
}

impl Decimal {
    pub const MAX_SCALE: u8 = 28;
    pub const MAX_MANTISSA: i128 = (1i128 << 96) - 1;
    pub const ZERO: Self = Self { mantissa: 0, scale: 0 };
    pub const ONE: Self = Self { mantissa: 1, scale: 0 };

    /// Constructs a normalized [`Decimal`], returning `None` if the normalized value exceeds
    /// 96-bit signed mantissa capacity or `scale > 28`.
    pub fn try_new(mut mantissa: i128, mut scale: u8) -> Option<Self> {
        if mantissa == 0 {
            return (scale <= 56).then_some(Self::ZERO);
        }
        while scale > 0 && mantissa % 10 == 0 {
            mantissa /= 10;
            scale -= 1;
        }
        if scale > Self::MAX_SCALE || mantissa.unsigned_abs() > (Self::MAX_MANTISSA as u128) {
            return None;
        }
        Some(Self { mantissa, scale })
    }

    /// Const-friendly constructor for 64-bit signed mantissas and `scale <= 28`.
    /// Panics if `scale > 28`.
    pub const fn new(mantissa: i64, mut scale: u8) -> Self {
        assert!(scale <= Self::MAX_SCALE, "Decimal scale must be <= 28");
        let mut m = mantissa as i128;
        if m == 0 {
            return Self::ZERO;
        }
        while scale > 0 && m % 10 == 0 {
            m /= 10;
            scale -= 1;
        }
        Self { mantissa: m, scale }
    }

    pub const fn from_i64(n: i64) -> Self {
        Self::new(n, 0)
    }

    pub const fn mantissa(self) -> i128 {
        self.mantissa
    }

    pub const fn scale(self) -> u8 {
        self.scale
    }

    pub const fn is_zero(self) -> bool {
        self.mantissa == 0
    }

    pub const fn is_negative(self) -> bool {
        self.mantissa < 0
    }

    pub fn to_f64_lossy(self) -> f64 {
        (self.mantissa as f64) / 10f64.powi(i32::from(self.scale))
    }

    fn to_signed_192(self) -> U192 {
        if self.mantissa == 0 {
            return U192::ZERO;
        }
        let factor = 10u128.pow(u32::from(Self::MAX_SCALE - self.scale));
        let mag = U192::mul_u128(self.mantissa.unsigned_abs(), factor)
            .expect("valid Decimal fits in 190 bits at scale 28");
        if self.mantissa < 0 {
            mag.twos_complement_neg()
        } else {
            mag
        }
    }

    fn from_signed_192(signed: U192) -> Option<Self> {
        let neg = (signed.0[2] >> 63) != 0;
        let mag = if neg { signed.twos_complement_neg() } else { signed };
        Self::from_u192_scaled(neg, mag, Self::MAX_SCALE)
    }

    fn from_u192_scaled(neg: bool, mut mag: U192, mut scale: u8) -> Option<Self> {
        if mag == U192::ZERO {
            return Some(Self::ZERO);
        }
        while scale > 0 {
            let (q, rem) = mag.div_rem_10();
            if rem == 0 {
                mag = q;
                scale -= 1;
            } else {
                break;
            }
        }
        if scale > Self::MAX_SCALE {
            return None;
        }
        let abs = mag.as_u128()?;
        if abs > (Self::MAX_MANTISSA as u128) {
            return None;
        }
        let mantissa = if neg { -(abs as i128) } else { abs as i128 };
        Some(Self { mantissa, scale })
    }

    /// Order-preserving 24-byte big-endian encoding of this decimal at fixed scale `10^-28`.
    /// Byte-wise lexicographic comparison on `[u8; 24]` matches exact mathematical order.
    pub fn to_ordered_bytes(self) -> [u8; 24] {
        let mut s = self.to_signed_192();
        s.0[2] ^= 1u64 << 63;
        let mut out = [0u8; 24];
        out[0..8].copy_from_slice(&s.0[2].to_be_bytes());
        out[8..16].copy_from_slice(&s.0[1].to_be_bytes());
        out[16..24].copy_from_slice(&s.0[0].to_be_bytes());
        out
    }

    /// Decodes a 24-byte order-preserving representation back into a normalized [`Decimal`].
    pub fn from_ordered_bytes(bytes: [u8; 24]) -> Option<Self> {
        let mut w2 = u64::from_be_bytes(bytes[0..8].try_into().unwrap());
        let w1 = u64::from_be_bytes(bytes[8..16].try_into().unwrap());
        let w0 = u64::from_be_bytes(bytes[16..24].try_into().unwrap());
        w2 ^= 1u64 << 63;
        Self::from_signed_192(U192([w0, w1, w2]))
    }

    pub fn checked_neg(self) -> Option<Self> {
        Some(Self {
            mantissa: -self.mantissa,
            scale: self.scale,
        })
    }

    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        let sum = self.to_signed_192().wrapping_add(rhs.to_signed_192());
        Self::from_signed_192(sum)
    }

    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        self.checked_add(Self {
            mantissa: -rhs.mantissa,
            scale: rhs.scale,
        })
    }

    pub fn checked_mul(self, rhs: Self) -> Option<Self> {
        if self.mantissa == 0 || rhs.mantissa == 0 {
            return Some(Self::ZERO);
        }
        let neg = (self.mantissa < 0) ^ (rhs.mantissa < 0);
        let mag = U192::mul_u128(self.mantissa.unsigned_abs(), rhs.mantissa.unsigned_abs())?;
        Self::from_u192_scaled(neg, mag, self.scale + rhs.scale)
    }

    /// Divides exactly, returning `None` for a zero divisor or a quotient outside the
    /// representable range or precision. The quotient is never rounded.
    pub fn checked_div(self, rhs: Self) -> Option<Self> {
        self.div_exact(rhs).ok()
    }

    pub(crate) fn div_exact(self, rhs: Self) -> Result<Self, EvalError> {
        if rhs.is_zero() {
            return Err(EvalError::DivisionByZero);
        }
        if self.is_zero() {
            return Ok(Self::ZERO);
        }
        let dividend = self.mantissa.unsigned_abs();
        let divisor = rhs.mantissa.unsigned_abs();
        let mut quotient = Some(dividend / divisor);
        let mut remainder = dividend % divisor;
        let mut scale = i16::from(self.scale) - i16::from(rhs.scale);

        // Generate digits both to absorb a negative scale and to finish the exact quotient.
        // Each step multiplies at most a 96-bit value by ten.
        // A terminating fractional expansion ends with a nonzero digit, so an oversized
        // coefficient cannot be recovered by removing trailing fractional zeros.
        while scale < 0 || remainder != 0 {
            if scale == i16::from(Self::MAX_SCALE) {
                return Err(EvalError::InexactDivision);
            }
            remainder *= 10;
            quotient = quotient.and_then(|m| {
                let next = m * 10 + remainder / divisor;
                (next <= Self::MAX_MANTISSA as u128).then_some(next)
            });
            remainder %= divisor;
            scale += 1;
        }

        let quotient = quotient.ok_or(EvalError::ArithmeticOverflow)?;
        let mantissa = if self.is_negative() ^ rhs.is_negative() {
            -(quotient as i128)
        } else {
            quotient as i128
        };
        Self::try_new(mantissa, scale as u8).ok_or(EvalError::ArithmeticOverflow)
    }
}

impl Default for Decimal {
    fn default() -> Self {
        Self::ZERO
    }
}

impl Neg for Decimal {
    type Output = Self;
    fn neg(self) -> Self {
        Self {
            mantissa: -self.mantissa,
            scale: self.scale,
        }
    }
}

impl Add<Decimal> for Decimal {
    type Output = Self;
    fn add(self, rhs: Decimal) -> Self {
        self.checked_add(rhs).expect("Decimal addition overflow")
    }
}

impl Sub<Decimal> for Decimal {
    type Output = Self;
    fn sub(self, rhs: Decimal) -> Self {
        self.checked_sub(rhs).expect("Decimal subtraction overflow")
    }
}

impl Mul<Decimal> for Decimal {
    type Output = Self;
    fn mul(self, rhs: Decimal) -> Self {
        self.checked_mul(rhs)
            .expect("Decimal multiplication overflow")
    }
}

impl Div<Decimal> for Decimal {
    type Output = Self;
    fn div(self, rhs: Decimal) -> Self {
        self.div_exact(rhs).expect("Decimal division failed")
    }
}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Decimal {
    fn cmp(&self, other: &Self) -> Ordering {
        if self == other {
            return Ordering::Equal;
        }
        match (self.mantissa < 0, other.mantissa < 0) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            _ => self.to_ordered_bytes().cmp(&other.to_ordered_bytes()),
        }
    }
}

impl From<i64> for Decimal {
    fn from(n: i64) -> Self {
        Self::from_i64(n)
    }
}
impl From<i32> for Decimal {
    fn from(n: i32) -> Self {
        Self::from_i64(i64::from(n))
    }
}
impl From<u32> for Decimal {
    fn from(n: u32) -> Self {
        Self::from_i64(i64::from(n))
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.scale == 0 {
            return write!(f, "{}", self.mantissa);
        }
        if self.mantissa < 0 {
            f.write_str("-")?;
        }
        let digits = self.mantissa.unsigned_abs().to_string();
        let sc = usize::from(self.scale);
        if digits.len() <= sc {
            f.write_str("0.")?;
            for _ in 0..(sc - digits.len()) {
                f.write_str("0")?;
            }
            f.write_str(&digits)
        } else {
            let split = digits.len() - sc;
            f.write_str(&digits[..split])?;
            f.write_str(".")?;
            f.write_str(&digits[split..])
        }
    }
}

impl FromStr for Decimal {
    type Err = DecodeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if s.is_empty() {
            return Err(DecodeError("empty decimal string".into()));
        }
        let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
            (true, r)
        } else if let Some(r) = s.strip_prefix('+') {
            (false, r)
        } else {
            (false, s)
        };
        if rest.is_empty() {
            return Err(DecodeError(format!("invalid decimal `{s}`")));
        }
        // Handle optional scientific notation (`1E-5`, `1.25e2`) emitted by BSON Decimal128 / JSON.
        let (coeff, exp10): (&str, i32) = if let Some(idx) = rest.find(['e', 'E']) {
            let exp: i32 = rest[idx + 1..]
                .parse()
                .map_err(|_| DecodeError(format!("invalid decimal exponent in `{s}`")))?;
            (&rest[..idx], exp)
        } else {
            (rest, 0)
        };
        let (int_part, frac_part) = match coeff.split_once('.') {
            Some((a, b)) => (a, b),
            None => (coeff, ""),
        };
        if (int_part.is_empty() && frac_part.is_empty())
            || !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(DecodeError(format!("invalid decimal `{s}`")));
        }
        let mut raw_digits = String::with_capacity(int_part.len() + frac_part.len());
        raw_digits.push_str(int_part);
        raw_digits.push_str(frac_part);
        let trimmed_lead = raw_digits.trim_start_matches('0');
        if trimmed_lead.is_empty() {
            return Ok(Self::ZERO);
        }
        let mut effective_scale: i32 = (frac_part.len() as i32)
            .checked_sub(exp10)
            .ok_or_else(|| DecodeError(format!("decimal scale out of range in `{s}`")))?;
        let mut digits_slice = trimmed_lead;
        while effective_scale > 0 && digits_slice.ends_with('0') {
            digits_slice = &digits_slice[..digits_slice.len() - 1];
            effective_scale -= 1;
        }
        let mut expanded = digits_slice.to_owned();
        if effective_scale < 0 {
            let zeros = usize::try_from(-effective_scale)
                .ok()
                .filter(|&z| z <= 40)
                .ok_or_else(|| DecodeError(format!("decimal `{s}` exceeds 96-bit range")))?;
            for _ in 0..zeros {
                expanded.push('0');
            }
            effective_scale = 0;
        }
        let scale = u8::try_from(effective_scale)
            .ok()
            .filter(|&sc| sc <= Self::MAX_SCALE)
            .ok_or_else(|| DecodeError(format!("decimal `{s}` exceeds scale 28")))?;
        let abs: u128 = expanded
            .parse()
            .map_err(|_| DecodeError(format!("decimal `{s}` exceeds 96-bit range")))?;
        if abs > (Self::MAX_MANTISSA as u128) {
            return Err(DecodeError(format!("decimal `{s}` exceeds 96-bit range")));
        }
        let mantissa = if neg { -(abs as i128) } else { abs as i128 };
        Ok(Self { mantissa, scale })
    }
}

impl ColumnType for Decimal {
    const COL: ColType = ColType::Decimal;
    fn to_scalar(&self) -> Scalar {
        Scalar::Decimal(*self)
    }
    fn dup(&self) -> Self {
        *self
    }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::Decimal(v) => Ok(v),
            other => Err(DecodeError(format!(
                "expected a decimal scalar, got {:?}",
                other.kind()
            ))),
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
value_type!(Timestamp, Date, Uuid, Decimal);

impl NumSem for Decimal {}

impl Add<Val<Decimal>> for Val<Decimal> {
    type Output = Val<Decimal>;
    fn add(self, rhs: Val<Decimal>) -> Val<Decimal> {
        let (a, b) = if self.id <= rhs.id {
            (self.id, rhs.id)
        } else {
            (rhs.id, self.id)
        };
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Add, a, b)))
    }
}
impl Add<Decimal> for Val<Decimal> {
    type Output = Val<Decimal>;
    fn add(self, rhs: Decimal) -> Val<Decimal> {
        let r = driver_bind_param(Scalar::Decimal(rhs));
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Add, self.id, r)))
    }
}
impl Add<Val<Decimal>> for Decimal {
    type Output = Val<Decimal>;
    fn add(self, rhs: Val<Decimal>) -> Val<Decimal> {
        rhs + self
    }
}
impl Sub<Val<Decimal>> for Val<Decimal> {
    type Output = Val<Decimal>;
    fn sub(self, rhs: Val<Decimal>) -> Val<Decimal> {
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Sub, self.id, rhs.id)))
    }
}
impl Sub<Decimal> for Val<Decimal> {
    type Output = Val<Decimal>;
    fn sub(self, rhs: Decimal) -> Val<Decimal> {
        let r = driver_bind_param(Scalar::Decimal(rhs));
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Sub, self.id, r)))
    }
}
impl Sub<Val<Decimal>> for Decimal {
    type Output = Val<Decimal>;
    fn sub(self, rhs: Val<Decimal>) -> Val<Decimal> {
        let l = driver_bind_param(Scalar::Decimal(self));
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Sub, l, rhs.id)))
    }
}
impl Mul<Val<Decimal>> for Val<Decimal> {
    type Output = Val<Decimal>;
    fn mul(self, rhs: Val<Decimal>) -> Val<Decimal> {
        let (a, b) = if self.id <= rhs.id {
            (self.id, rhs.id)
        } else {
            (rhs.id, self.id)
        };
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Mul, a, b)))
    }
}
impl Mul<Decimal> for Val<Decimal> {
    type Output = Val<Decimal>;
    fn mul(self, rhs: Decimal) -> Val<Decimal> {
        let r = driver_bind_param(Scalar::Decimal(rhs));
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Mul, self.id, r)))
    }
}
impl Mul<Val<Decimal>> for Decimal {
    type Output = Val<Decimal>;
    fn mul(self, rhs: Val<Decimal>) -> Val<Decimal> {
        rhs * self
    }
}

impl Div<Val<Decimal>> for Val<Decimal> {
    type Output = Val<Decimal>;
    fn div(self, rhs: Val<Decimal>) -> Val<Decimal> {
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Div, self.id, rhs.id)))
    }
}
impl Div<Decimal> for Val<Decimal> {
    type Output = Val<Decimal>;
    fn div(self, rhs: Decimal) -> Val<Decimal> {
        let r = driver_bind_param(Scalar::Decimal(rhs));
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Div, self.id, r)))
    }
}
impl Div<Val<Decimal>> for Decimal {
    type Output = Val<Decimal>;
    fn div(self, rhs: Val<Decimal>) -> Val<Decimal> {
        let l = driver_bind_param(Scalar::Decimal(self));
        Val::new(driver_intern(ExprNode::Arith(ArithOp::Div, l, rhs.id)))
    }
}

fn decide(column: ExprId, op: CmpOp, value: Scalar) -> bool {
    let rhs = driver_bind_param(value);
    driver_decide(driver_intern(ExprNode::Cmp(op, column, rhs)))
}
