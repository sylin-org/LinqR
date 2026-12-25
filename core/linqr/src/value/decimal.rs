use super::*;

/// Exact base-10 fixed-point number (`mantissa * 10^-scale`), normalized so trailing fractional
/// zeros and `-0` collapse (`12.50 == 12.5`, `-0.00 == 0`).
///
/// The domain matches 96-bit signed magnitude (`|mantissa| <= 2^96 - 1`) and `scale` in `0..=28`,
/// so conversion to and from `rust_decimal::Decimal` is lossless.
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
    /// Maximum base-10 fractional scale (`28`).
    pub const MAX_SCALE: u8 = 28;
    /// Maximum 96-bit signed mantissa magnitude (`2^96 - 1`).
    pub const MAX_MANTISSA: i128 = (1i128 << 96) - 1;
    /// Minimum representable [`Decimal`] (`-(2^96 - 1)`).
    pub const MIN: Self = Self {
        mantissa: -Self::MAX_MANTISSA,
        scale: 0,
    };
    /// Maximum representable [`Decimal`] (`2^96 - 1`).
    pub const MAX: Self = Self {
        mantissa: Self::MAX_MANTISSA,
        scale: 0,
    };
    /// Additive identity (`0`).
    pub const ZERO: Self = Self {
        mantissa: 0,
        scale: 0,
    };
    /// Multiplicative identity (`1`).
    pub const ONE: Self = Self {
        mantissa: 1,
        scale: 0,
    };

    /// Smallest representable [`Decimal`] strictly greater than `self`, or `None` at [`Self::MAX`].
    pub fn next_up(self) -> Option<Self> {
        if self == Self::MAX {
            return None;
        }
        if self.mantissa == 0 {
            return Some(Self {
                mantissa: 1,
                scale: Self::MAX_SCALE,
            });
        }
        if self.mantissa < 0 {
            return (-self).next_down().map(|d| -d);
        }
        let m = self.mantissa.unsigned_abs();
        let max_m = Self::MAX_MANTISSA as u128;
        let mut best: Option<Self> = None;
        for t in 0..=Self::MAX_SCALE {
            let candidate_m = if t >= self.scale {
                let Some(factor) = 10u128.checked_pow(u32::from(t - self.scale)) else {
                    continue;
                };
                let Some(scaled) = m.checked_mul(factor) else {
                    continue;
                };
                scaled.checked_add(1)
            } else {
                let factor = 10u128.pow(u32::from(self.scale - t));
                (m / factor).checked_add(1)
            };
            if let Some(cm) = candidate_m.filter(|&v| v <= max_m)
                && let Some(cand) = Self::try_new(cm as i128, t)
            {
                debug_assert!(cand > self);
                best = Some(match best {
                    Some(prev) if prev <= cand => prev,
                    _ => cand,
                });
            }
        }
        best
    }

    /// Largest representable [`Decimal`] strictly less than `self`, or `None` at [`Self::MIN`].
    pub fn next_down(self) -> Option<Self> {
        if self == Self::MIN {
            return None;
        }
        if self.mantissa == 0 {
            return Some(Self {
                mantissa: -1,
                scale: Self::MAX_SCALE,
            });
        }
        if self.mantissa < 0 {
            return (-self).next_up().map(|d| -d);
        }
        let m = self.mantissa.unsigned_abs();
        let max_m = Self::MAX_MANTISSA as u128;
        let mut best: Option<Self> = None;
        for t in self.scale..=Self::MAX_SCALE {
            let factor = 10u128.pow(u32::from(t - self.scale));
            let cm = match U192::mul_u128(m, factor) {
                Some(prod) => match prod.as_u128() {
                    Some(0) => 0,
                    Some(v) => (v - 1).min(max_m),
                    None => max_m,
                },
                None => max_m,
            };
            if let Some(cand) = Self::try_new(cm as i128, t)
                && cand < self
            {
                best = Some(match best {
                    Some(prev) if prev >= cand => prev,
                    _ => cand,
                });
            }
        }
        best
    }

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

    /// Constructs an exact integer [`Decimal`] from an `i64`.
    pub const fn from_i64(n: i64) -> Self {
        Self::new(n, 0)
    }

    /// Returns the normalized signed mantissa.
    pub const fn mantissa(self) -> i128 {
        self.mantissa
    }

    /// Returns the normalized base-10 scale (`0..=28`).
    pub const fn scale(self) -> u8 {
        self.scale
    }

    /// Returns `true` if `self` is zero.
    pub const fn is_zero(self) -> bool {
        self.mantissa == 0
    }

    /// Returns `true` if `self` is strictly negative.
    pub const fn is_negative(self) -> bool {
        self.mantissa < 0
    }

    /// Converts `self` to `f64`, potentially losing precision beyond 53 significand bits.
    pub fn to_f64_lossy(self) -> f64 {
        const POW10_F64: [f64; 29] = [
            1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
            1e16, 1e17, 1e18, 1e19, 1e20, 1e21, 1e22, 1e23, 1e24, 1e25, 1e26, 1e27, 1e28,
        ];
        (self.mantissa as f64) / POW10_F64[usize::from(self.scale)]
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
        let mag = if neg {
            signed.twos_complement_neg()
        } else {
            signed
        };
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

    /// Checked negation, returning `Some(-self)`.
    pub fn checked_neg(self) -> Option<Self> {
        Some(Self {
            mantissa: -self.mantissa,
            scale: self.scale,
        })
    }

    /// Checked addition, returning `None` if the sum exceeds [`Decimal`] range or precision.
    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        let sum = self.to_signed_192().wrapping_add(rhs.to_signed_192());
        Self::from_signed_192(sum)
    }

    /// Checked subtraction, returning `None` if the difference exceeds [`Decimal`] range or precision.
    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        self.checked_add(Self {
            mantissa: -rhs.mantissa,
            scale: rhs.scale,
        })
    }

    /// Checked multiplication, returning `None` if the exact product exceeds [`Decimal`] range or precision.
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
        // Handle optional scientific notation (`1E-5`, `1.25e2`).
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
    const SCAN_READ: Option<crate::collections::prepared::NativeRead<Self>> =
        Some(crate::collections::prepared::NativeRead::Decimal(|v| *v));
    const VALIDATES: bool = false;
    const COL: ColType = ColType::Decimal;
    const DOMAIN: ScalarDomain = ScalarDomain::Decimal;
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
}

// A value type is a field like an enum is, through `Field`, so `#[derive(Queryable)]` needs no
// list of their names: any type implemented here can be a column.
