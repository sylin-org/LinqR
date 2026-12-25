use super::*;

const MICROS_PER_DAY: i64 = 86_400_000_000;

/// An instant: microseconds since 1970-01-01T00:00:00Z.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(i64);

impl Timestamp {
    /// The Unix epoch (`1970-01-01T00:00:00Z`).
    pub const EPOCH: Timestamp = Timestamp(0);

    /// Constructs a [`Timestamp`] from signed microseconds since the Unix epoch.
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
    /// Returns signed microseconds since the Unix epoch.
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
        i64::try_from(span.as_micros())
            .map(|m| Timestamp(sign * m))
            .map_err(|_| ())
    }
}
impl From<Timestamp> for SystemTime {
    fn from(t: Timestamp) -> SystemTime {
        let span = Duration::from_micros(t.0.unsigned_abs());
        if t.0 >= 0 {
            UNIX_EPOCH + span
        } else {
            UNIX_EPOCH - span
        }
    }
}
/// `1970-01-01T00:00:00.000000Z`.
impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let in_day = self.0.rem_euclid(MICROS_PER_DAY);
        let (secs, micros) = (in_day / 1_000_000, in_day % 1_000_000);
        write!(
            f,
            "{}T{:02}:{:02}:{:02}.{:06}Z",
            self.date(),
            secs / 3600,
            secs / 60 % 60,
            secs % 60,
            micros
        )
    }
}

/// A calendar day: days since 1970-01-01 in the proleptic Gregorian calendar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date(i32);

impl Date {
    /// Constructs a [`Date`] from signed days since `1970-01-01`.
    pub const fn from_days(days: i32) -> Self {
        Date(days)
    }
    /// Returns signed days since `1970-01-01`.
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
        let (y, m, d) = (
            i64::from(year) - i64::from(month <= 2),
            i64::from(month),
            i64::from(day),
        );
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
        (
            (yoe + era * 400 + i64::from(month <= 2)) as i32,
            month as u32,
            day as u32,
        )
    }
    /// Midnight UTC at the start of this day.
    pub fn start(self) -> Timestamp {
        Timestamp(i64::from(self.0) * MICROS_PER_DAY)
    }
}
/// `1970-01-01`. A year outside 0000 to 9999 carries its sign and at least four digits, as
/// ISO 8601 writes it: `-0001-01-01`, `+10000-01-01`.
impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (y, m, d) = self.ymd();
        let sign = if y < 0 {
            "-"
        } else if y > 9999 {
            "+"
        } else {
            ""
        };
        write!(f, "{sign}{:04}-{m:02}-{d:02}", y.unsigned_abs())
    }
}

/// A UUID: 128 bits. Ordered as its bytes, which is the order of its canonical text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Uuid(u128);

impl Uuid {
    /// The all-zero nil UUID (`00000000-0000-0000-0000-000000000000`).
    pub const NIL: Uuid = Uuid(0);

    /// Constructs a [`Uuid`] from a big-endian 128-bit integer.
    pub const fn from_u128(value: u128) -> Self {
        Uuid(value)
    }
    /// Returns this UUID as a big-endian 128-bit integer.
    pub const fn as_u128(self) -> u128 {
        self.0
    }
    /// Constructs a [`Uuid`] from 16 raw bytes in canonical network byte order.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Uuid(u128::from_be_bytes(bytes))
    }
    /// Returns the 16 raw bytes in canonical network byte order.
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
    const SCAN_READ: Option<crate::collections::prepared::NativeRead<Self>> =
        Some(crate::collections::prepared::NativeRead::Timestamp(|v| v.0));
    const VALIDATES: bool = false;
    const COL: ColType = ColType::Timestamp;
    const DOMAIN: ScalarDomain = ScalarDomain::Timestamp {
        min: i64::MIN,
        max: i64::MAX,
    };
    fn to_scalar(&self) -> Scalar {
        Scalar::Timestamp(self.0)
    }
    fn dup(&self) -> Self {
        *self
    }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::Timestamp(v) => Ok(Timestamp(v)),
            other => Err(DecodeError(format!(
                "expected a timestamp scalar, got {:?}",
                other.kind()
            ))),
        }
    }
}
impl ColumnType for Date {
    const SCAN_READ: Option<crate::collections::prepared::NativeRead<Self>> =
        Some(crate::collections::prepared::NativeRead::Date(|v| v.0));
    const VALIDATES: bool = false;
    const COL: ColType = ColType::Date;
    const DOMAIN: ScalarDomain = ScalarDomain::Date {
        min: i32::MIN,
        max: i32::MAX,
    };
    fn to_scalar(&self) -> Scalar {
        Scalar::Date(self.0)
    }
    fn dup(&self) -> Self {
        *self
    }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::Date(v) => Ok(Date(v)),
            other => Err(DecodeError(format!(
                "expected a date scalar, got {:?}",
                other.kind()
            ))),
        }
    }
}
impl ColumnType for Uuid {
    const SCAN_READ: Option<crate::collections::prepared::NativeRead<Self>> =
        Some(crate::collections::prepared::NativeRead::Uuid(|v| v.0));
    const VALIDATES: bool = false;
    const COL: ColType = ColType::Uuid;
    const DOMAIN: ScalarDomain = ScalarDomain::Uuid;
    fn to_scalar(&self) -> Scalar {
        Scalar::Uuid(self.0)
    }
    fn dup(&self) -> Self {
        *self
    }
    fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
        match s {
            Scalar::Uuid(v) => Ok(Uuid(v)),
            other => Err(DecodeError(format!(
                "expected a UUID scalar, got {:?}",
                other.kind()
            ))),
        }
    }
}
