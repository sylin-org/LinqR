//! Optional `ColumnType` integrations for ecosystem value crates (`uuid`, `chrono`, `time`, `jiff`, `rust_decimal`).
//!
//! All features are off by default so `linqr` carries no external dependencies unless opted in.

#[cfg(feature = "uuid")]
mod uuid_support {
    use crate::entity::{ColType, ColumnType, DecodeError, ScalarDomain};
    use crate::ir::Scalar;

    #[diagnostic::do_not_recommend]
    impl ColumnType for uuid::Uuid {
        const VALIDATES: bool = false;
        const COL: ColType = ColType::Uuid;
        const DOMAIN: ScalarDomain = ScalarDomain::Uuid;
        fn to_scalar(&self) -> Scalar {
            Scalar::Uuid(self.as_u128())
        }
        fn dup(&self) -> Self {
            *self
        }
        fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
            match s {
                Scalar::Uuid(v) => Ok(uuid::Uuid::from_u128(v)),
                other => Err(DecodeError(format!(
                    "expected a UUID scalar, got {:?}",
                    other.kind()
                ))),
            }
        }
    }

    crate::value::impl_value_type!(uuid::Uuid => Scalar::Uuid(0) => crate::entity::ArrayElemType::Uuid);
}

#[cfg(feature = "chrono")]
mod chrono_support {
    use crate::entity::{ColType, ColumnType, DecodeError, EncodeError, ScalarDomain};
    use crate::ir::Scalar;
    use chrono::{DateTime, Datelike, NaiveDate, Utc};

    /// `NaiveDate::from_ymd_opt(1970, 1, 1).unwrap().num_days_from_ce()`.
    const UNIX_EPOCH_CE_DAYS: i32 = 719_163;
    const MIN_CHRONO_DAYS: i32 = DateTime::<Utc>::MIN_UTC.timestamp().div_euclid(86_400) as i32;
    const MAX_CHRONO_DAYS: i32 = DateTime::<Utc>::MAX_UTC.timestamp().div_euclid(86_400) as i32;

    #[diagnostic::do_not_recommend]
    impl ColumnType for NaiveDate {
        const COL: ColType = ColType::Date;
        const DOMAIN: ScalarDomain = ScalarDomain::Date {
            min: MIN_CHRONO_DAYS,
            max: MAX_CHRONO_DAYS,
        };
        fn try_to_scalar(&self) -> Result<Scalar, EncodeError> {
            self.num_days_from_ce()
                .checked_sub(UNIX_EPOCH_CE_DAYS)
                .map(Scalar::Date)
                .ok_or_else(|| EncodeError::new("chrono::NaiveDate is out of range"))
        }
        fn to_scalar(&self) -> Scalar {
            self.try_to_scalar().unwrap_or_else(Scalar::Invalid)
        }
        fn dup(&self) -> Self {
            *self
        }
        fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
            match s {
                Scalar::Date(days) => days
                    .checked_add(UNIX_EPOCH_CE_DAYS)
                    .and_then(NaiveDate::from_num_days_from_ce_opt)
                    .ok_or_else(|| {
                        DecodeError(format!(
                            "date {days} days is out of range for chrono::NaiveDate"
                        ))
                    }),
                other => Err(DecodeError(format!(
                    "expected a date scalar, got {:?}",
                    other.kind()
                ))),
            }
        }
    }

    #[diagnostic::do_not_recommend]
    impl ColumnType for DateTime<Utc> {
        const COL: ColType = ColType::Timestamp;
        const DOMAIN: ScalarDomain = ScalarDomain::Timestamp {
            min: DateTime::<Utc>::MIN_UTC.timestamp_micros(),
            max: DateTime::<Utc>::MAX_UTC.timestamp_micros(),
        };
        fn try_to_scalar(&self) -> Result<Scalar, EncodeError> {
            let nanos = self.timestamp_subsec_nanos();
            if nanos >= 1_000_000_000 {
                return Err(EncodeError::new(
                    "leap-second chrono::DateTime<Utc> cannot be represented as UTC microseconds",
                ));
            }
            if !nanos.is_multiple_of(1_000) {
                return Err(EncodeError::new(format!(
                    "chrono::DateTime<Utc> has sub-microsecond precision ({nanos} ns)"
                )));
            }
            let micros = self
                .timestamp()
                .checked_mul(1_000_000)
                .and_then(|base| base.checked_add(i64::from(nanos / 1_000)))
                .ok_or_else(|| {
                    EncodeError::new("chrono::DateTime<Utc> exceeds 64-bit microsecond range")
                })?;
            Ok(Scalar::Timestamp(micros))
        }
        fn to_scalar(&self) -> Scalar {
            self.try_to_scalar().unwrap_or_else(Scalar::Invalid)
        }
        fn dup(&self) -> Self {
            *self
        }
        fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
            match s {
                Scalar::Timestamp(us) => DateTime::from_timestamp_micros(us).ok_or_else(|| {
                    DecodeError(format!(
                        "timestamp {us} us is out of range for chrono::DateTime<Utc>"
                    ))
                }),
                other => Err(DecodeError(format!(
                    "expected a timestamp scalar, got {:?}",
                    other.kind()
                ))),
            }
        }
    }

    crate::value::impl_value_type!(
        NaiveDate => Scalar::Date(0) => crate::entity::ArrayElemType::Date,
        DateTime<Utc> => Scalar::Timestamp(0) => crate::entity::ArrayElemType::Timestamp,
    );
}

#[cfg(feature = "time")]
mod time_support {
    use crate::entity::{ColType, ColumnType, DecodeError, EncodeError, ScalarDomain};
    use crate::ir::Scalar;
    use time::{Date, OffsetDateTime, UtcOffset};

    /// `Date::from_calendar_date(1970, Month::January, 1).unwrap().to_julian_day()`.
    const UNIX_EPOCH_JULIAN_DAY: i32 = 2_440_588;

    // Cargo can enable time's large-dates through another dependency. Proofs
    // must use the intersection of the host range and LinqR's microseconds.
    const fn timestamp_bound(date: time::PrimitiveDateTime) -> i64 {
        let us = date.assume_utc().unix_timestamp_nanos() / 1_000;
        if us < i64::MIN as i128 {
            i64::MIN
        } else if us > i64::MAX as i128 {
            i64::MAX
        } else {
            us as i64
        }
    }

    #[diagnostic::do_not_recommend]
    impl ColumnType for Date {
        const COL: ColType = ColType::Date;
        const DOMAIN: ScalarDomain = ScalarDomain::Date {
            min: Date::MIN.to_julian_day() - UNIX_EPOCH_JULIAN_DAY,
            max: Date::MAX.to_julian_day() - UNIX_EPOCH_JULIAN_DAY,
        };
        fn try_to_scalar(&self) -> Result<Scalar, EncodeError> {
            self.to_julian_day()
                .checked_sub(UNIX_EPOCH_JULIAN_DAY)
                .map(Scalar::Date)
                .ok_or_else(|| EncodeError::new("time::Date is out of range"))
        }
        fn to_scalar(&self) -> Scalar {
            self.try_to_scalar().unwrap_or_else(Scalar::Invalid)
        }
        fn dup(&self) -> Self {
            *self
        }
        fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
            match s {
                Scalar::Date(days) => days
                    .checked_add(UNIX_EPOCH_JULIAN_DAY)
                    .ok_or(())
                    .and_then(|jd| Date::from_julian_day(jd).map_err(|_| ()))
                    .map_err(|_| {
                        DecodeError(format!("date {days} days is out of range for time::Date"))
                    }),
                other => Err(DecodeError(format!(
                    "expected a date scalar, got {:?}",
                    other.kind()
                ))),
            }
        }
    }

    #[diagnostic::do_not_recommend]
    impl ColumnType for OffsetDateTime {
        const COL: ColType = ColType::Timestamp;
        const DOMAIN: ScalarDomain = ScalarDomain::Timestamp {
            min: timestamp_bound(time::PrimitiveDateTime::MIN),
            max: timestamp_bound(time::PrimitiveDateTime::MAX),
        };
        fn try_to_scalar(&self) -> Result<Scalar, EncodeError> {
            if self.offset() != UtcOffset::UTC {
                return Err(EncodeError::new(format!(
                    "time::OffsetDateTime must use UTC offset, got {}",
                    self.offset()
                )));
            }
            let nanos = self.nanosecond();
            if !nanos.is_multiple_of(1_000) {
                return Err(EncodeError::new(format!(
                    "time::OffsetDateTime has sub-microsecond precision ({nanos} ns)"
                )));
            }
            let micros = i64::try_from(self.unix_timestamp_nanos() / 1_000).map_err(|_| {
                EncodeError::new("time::OffsetDateTime exceeds 64-bit microsecond range")
            })?;
            Ok(Scalar::Timestamp(micros))
        }
        fn to_scalar(&self) -> Scalar {
            self.try_to_scalar().unwrap_or_else(Scalar::Invalid)
        }
        fn dup(&self) -> Self {
            *self
        }
        fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
            match s {
                Scalar::Timestamp(us) => OffsetDateTime::from_unix_timestamp_nanos(
                    i128::from(us) * 1_000,
                )
                .map_err(|_| {
                    DecodeError(format!(
                        "timestamp {us} us is out of range for time::OffsetDateTime"
                    ))
                }),
                other => Err(DecodeError(format!(
                    "expected a timestamp scalar, got {:?}",
                    other.kind()
                ))),
            }
        }
    }

    crate::value::impl_value_type!(
        Date => Scalar::Date(0) => crate::entity::ArrayElemType::Date,
        OffsetDateTime => Scalar::Timestamp(0) => crate::entity::ArrayElemType::Timestamp,
    );
}

#[cfg(feature = "jiff")]
mod jiff_support {
    use crate::entity::{ColType, ColumnType, DecodeError, EncodeError, ScalarDomain};
    use crate::ir::Scalar;
    use crate::value::Date as LinqrDate;

    const fn ymd_to_days(year: i32, month: u32, day: u32) -> i32 {
        let y = year as i64 - if month <= 2 { 1 } else { 0 };
        let m = month as i64;
        let d = day as i64;
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        (era * 146_097 + doe - 719_468) as i32
    }

    const MIN_JIFF_DAYS: i32 = ymd_to_days(-9999, 1, 1);
    const MAX_JIFF_DAYS: i32 = ymd_to_days(9999, 12, 31);
    /// `jiff::Timestamp` reserves `±25:59:59` (`93_599` s) from the civil year extremes.
    const MAX_OFFSET_SECS: i64 = 25 * 3600 + 59 * 60 + 59;
    const MIN_JIFF_MICROS: i64 = ((MIN_JIFF_DAYS as i64) * 86_400 + MAX_OFFSET_SECS) * 1_000_000;
    const MAX_JIFF_MICROS: i64 =
        ((MAX_JIFF_DAYS as i64 + 1) * 86_400 - 1 - MAX_OFFSET_SECS + 1) * 1_000_000 - 1;

    #[diagnostic::do_not_recommend]
    impl ColumnType for jiff::civil::Date {
        const COL: ColType = ColType::Date;
        const DOMAIN: ScalarDomain = ScalarDomain::Date {
            min: MIN_JIFF_DAYS,
            max: MAX_JIFF_DAYS,
        };
        fn try_to_scalar(&self) -> Result<Scalar, EncodeError> {
            LinqrDate::from_ymd(
                i32::from(self.year()),
                u32::from(self.month().unsigned_abs()),
                u32::from(self.day().unsigned_abs()),
            )
            .map(|d| Scalar::Date(d.days()))
            .ok_or_else(|| EncodeError::new("jiff::civil::Date is out of range"))
        }
        fn to_scalar(&self) -> Scalar {
            self.try_to_scalar().unwrap_or_else(Scalar::Invalid)
        }
        fn dup(&self) -> Self {
            *self
        }
        fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
            match s {
                Scalar::Date(days) => {
                    if !(MIN_JIFF_DAYS..=MAX_JIFF_DAYS).contains(&days) {
                        return Err(DecodeError(format!(
                            "date {days} days is out of range for jiff::civil::Date"
                        )));
                    }
                    let (y, m, d) = LinqrDate::from_days(days).ymd();
                    let year = i16::try_from(y).map_err(|_| {
                        DecodeError(format!(
                            "date {days} days is out of range for jiff::civil::Date"
                        ))
                    })?;
                    jiff::civil::Date::new(year, m as i8, d as i8).map_err(|_| {
                        DecodeError(format!(
                            "date {days} days is out of range for jiff::civil::Date"
                        ))
                    })
                }
                other => Err(DecodeError(format!(
                    "expected a date scalar, got {:?}",
                    other.kind()
                ))),
            }
        }
    }

    #[diagnostic::do_not_recommend]
    impl ColumnType for jiff::Timestamp {
        const COL: ColType = ColType::Timestamp;
        const DOMAIN: ScalarDomain = ScalarDomain::Timestamp {
            min: MIN_JIFF_MICROS,
            max: MAX_JIFF_MICROS,
        };
        fn try_to_scalar(&self) -> Result<Scalar, EncodeError> {
            let nanos = self.subsec_nanosecond();
            if nanos % 1_000 != 0 {
                return Err(EncodeError::new(format!(
                    "jiff::Timestamp has sub-microsecond precision ({nanos} ns)"
                )));
            }
            Ok(Scalar::Timestamp(self.as_microsecond()))
        }
        fn to_scalar(&self) -> Scalar {
            self.try_to_scalar().unwrap_or_else(Scalar::Invalid)
        }
        fn dup(&self) -> Self {
            *self
        }
        fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
            match s {
                Scalar::Timestamp(us) => jiff::Timestamp::from_microsecond(us).map_err(|_| {
                    DecodeError(format!(
                        "timestamp {us} us is out of range for jiff::Timestamp"
                    ))
                }),
                other => Err(DecodeError(format!(
                    "expected a timestamp scalar, got {:?}",
                    other.kind()
                ))),
            }
        }
    }

    crate::value::impl_value_type!(
        jiff::civil::Date => Scalar::Date(0) => crate::entity::ArrayElemType::Date,
        jiff::Timestamp => Scalar::Timestamp(0) => crate::entity::ArrayElemType::Timestamp,
    );
}

#[cfg(feature = "rust_decimal")]
mod rust_decimal_support {
    use crate::entity::{ColType, ColumnType, DecodeError, ScalarDomain};
    use crate::expression::NumSem;
    use crate::group::{SumTotal, Summable};
    use crate::ir::{EvalError, Scalar, ValueKind};
    use crate::value::Decimal as LinqrDecimal;
    use rust_decimal::Decimal as ExtDecimal;

    impl From<ExtDecimal> for LinqrDecimal {
        fn from(d: ExtDecimal) -> Self {
            LinqrDecimal::try_new(d.mantissa(), d.scale() as u8)
                .expect("rust_decimal::Decimal fits in linqr::Decimal")
        }
    }

    impl From<LinqrDecimal> for ExtDecimal {
        fn from(d: LinqrDecimal) -> Self {
            ExtDecimal::from_i128_with_scale(d.mantissa(), u32::from(d.scale()))
        }
    }

    #[diagnostic::do_not_recommend]
    impl ColumnType for ExtDecimal {
        const VALIDATES: bool = false;
        const COL: ColType = ColType::Decimal;
        const DOMAIN: ScalarDomain = ScalarDomain::Decimal;
        fn to_scalar(&self) -> Scalar {
            Scalar::Decimal(LinqrDecimal::from(*self))
        }
        fn dup(&self) -> Self {
            *self
        }
        fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
            LinqrDecimal::try_from_scalar(s).map(ExtDecimal::from)
        }
    }

    crate::value::impl_value_type!(
        ExtDecimal => Scalar::Decimal(LinqrDecimal::ZERO) => crate::entity::ArrayElemType::Decimal
    );

    impl NumSem for ExtDecimal {}

    impl Summable for ExtDecimal {
        type Total = ExtDecimal;
    }

    impl SumTotal for ExtDecimal {
        type Acc = Self;
        const ZERO_ACC: Self::Acc = ExtDecimal::ZERO;
        const KIND: ValueKind = ValueKind::Decimal;
        #[inline]
        fn add_acc(acc: Self::Acc, value: &Scalar) -> Option<Self::Acc> {
            match value {
                Scalar::Null => Some(acc),
                Scalar::Decimal(v) => LinqrDecimal::from(acc)
                    .checked_add(*v)
                    .map(ExtDecimal::from),
                other => panic!("expected a decimal, got {:?}", other.kind()),
            }
        }
        #[inline]
        fn finish_acc(acc: Self::Acc) -> Result<Self, EvalError> {
            Ok(acc)
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(feature = "chrono", feature = "time"))]
    use crate::entity::ColumnType;
    use crate::entity::{FromRow, ScalarDomain};
    use crate::ir::{ExprNode, LogicalStage};
    use crate::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, Queryable)]
    struct ValidProfile {
        note: Option<String>,
        handle: String,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Queryable)]
    struct Account {
        id: u64,
        tier: u8,
        initial: char,
        profile: Option<ValidProfile>,
    }

    #[test]
    fn schema_preserves_narrow_domains_and_single_witness_optional_presence() {
        let schema = Account::schema();
        assert_eq!(
            schema.columns[0].domain,
            ScalarDomain::Unsigned {
                min: 0,
                max: u64::MAX
            }
        );
        assert_eq!(
            schema.columns[1].domain,
            ScalarDomain::Signed { min: 0, max: 255 }
        );
        assert_eq!(schema.columns[2].domain, ScalarDomain::Char);

        let present_with_null_note = Account {
            id: 1,
            tier: 3,
            initial: 'L',
            profile: Some(ValidProfile {
                note: None,
                handle: "leo".into(),
            }),
        };
        let absent = Account {
            id: 2,
            tier: 3,
            initial: 'L',
            profile: None,
        };

        // Round-trip through scalar rows preserves `Some(ValidProfile { note: None, .. })` vs `None`.
        let rt_some = <Account as FromRow>::try_from_row(
            &mut present_with_null_note.leaf_scalars().into_iter(),
        )
        .unwrap();
        let rt_none =
            <Account as FromRow>::try_from_row(&mut absent.leaf_scalars().into_iter()).unwrap();
        assert_eq!(rt_some, present_with_null_note);
        assert_eq!(rt_none, absent);

        // `profile.is_none()` compiles to a single witness `IsNull(Field(..))` rather than an N-way `And`.
        let is_none_filter = Account::rule(|a| a.profile.is_none());
        let &[LogicalStage::Filter(root)] = is_none_filter.stages() else {
            panic!("expected single filter stage");
        };
        assert!(matches!(
            is_none_filter.arena().node(root),
            ExprNode::IsNull(_)
        ));
        assert_eq!(is_none_filter.matches(&present_with_null_note), Ok(false));
        assert_eq!(is_none_filter.matches(&absent), Ok(true));
    }

    #[cfg(feature = "chrono")]
    #[test]
    fn chrono_domain_bounds_are_exact() {
        let ScalarDomain::Date { min, max } = <chrono::NaiveDate as ColumnType>::DOMAIN else {
            panic!("expected Date domain");
        };
        assert!(chrono::NaiveDate::try_from_scalar(Scalar::Date(min)).is_ok());
        assert!(chrono::NaiveDate::try_from_scalar(Scalar::Date(max)).is_ok());
        assert!(chrono::NaiveDate::try_from_scalar(Scalar::Date(min - 1)).is_err());
        assert!(chrono::NaiveDate::try_from_scalar(Scalar::Date(max + 1)).is_err());

        let ScalarDomain::Timestamp {
            min: tmin,
            max: tmax,
        } = <chrono::DateTime<chrono::Utc> as ColumnType>::DOMAIN
        else {
            panic!("expected Timestamp domain");
        };
        assert!(chrono::DateTime::<chrono::Utc>::try_from_scalar(Scalar::Timestamp(tmin)).is_ok());
        assert!(chrono::DateTime::<chrono::Utc>::try_from_scalar(Scalar::Timestamp(tmax)).is_ok());
        assert!(
            chrono::DateTime::<chrono::Utc>::try_from_scalar(Scalar::Timestamp(tmin - 1)).is_err()
        );
        assert!(
            chrono::DateTime::<chrono::Utc>::try_from_scalar(Scalar::Timestamp(tmax + 1)).is_err()
        );
    }

    #[cfg(feature = "time")]
    #[test]
    fn time_domain_bounds_are_exact() {
        let ScalarDomain::Date { min, max } = <time::Date as ColumnType>::DOMAIN else {
            panic!("expected Date domain");
        };
        assert!(time::Date::try_from_scalar(Scalar::Date(min)).is_ok());
        assert!(time::Date::try_from_scalar(Scalar::Date(max)).is_ok());
        assert!(time::Date::try_from_scalar(Scalar::Date(min - 1)).is_err());
        assert!(time::Date::try_from_scalar(Scalar::Date(max + 1)).is_err());

        let ScalarDomain::Timestamp {
            min: tmin,
            max: tmax,
        } = <time::OffsetDateTime as ColumnType>::DOMAIN
        else {
            panic!("expected Timestamp domain");
        };
        assert!(tmin < 0 && tmax > 0);
        for bound in [tmin, tmax] {
            let value = time::OffsetDateTime::try_from_scalar(Scalar::Timestamp(bound)).unwrap();
            assert_eq!(value.to_scalar(), Scalar::Timestamp(bound));
        }
        for outside in [tmin.checked_sub(1), tmax.checked_add(1)]
            .into_iter()
            .flatten()
        {
            assert!(time::OffsetDateTime::try_from_scalar(Scalar::Timestamp(outside)).is_err());
        }
    }

    #[cfg(feature = "jiff")]
    #[test]
    fn jiff_domain_bounds_are_exact() {
        let ScalarDomain::Date { min, max } = <jiff::civil::Date as ColumnType>::DOMAIN else {
            panic!("expected Date domain");
        };
        assert_eq!(
            jiff::civil::Date::try_from_scalar(Scalar::Date(min)).unwrap(),
            jiff::civil::Date::MIN
        );
        assert_eq!(
            jiff::civil::Date::try_from_scalar(Scalar::Date(max)).unwrap(),
            jiff::civil::Date::MAX
        );
        assert!(jiff::civil::Date::try_from_scalar(Scalar::Date(min - 1)).is_err());
        assert!(jiff::civil::Date::try_from_scalar(Scalar::Date(max + 1)).is_err());

        let ScalarDomain::Timestamp {
            min: tmin,
            max: tmax,
        } = <jiff::Timestamp as ColumnType>::DOMAIN
        else {
            panic!("expected Timestamp domain");
        };
        assert!(tmin < 0 && tmax > 0);
        for bound in [tmin, tmax] {
            let value = jiff::Timestamp::try_from_scalar(Scalar::Timestamp(bound)).unwrap();
            assert_eq!(value.to_scalar(), Scalar::Timestamp(bound));
        }
        assert!(jiff::Timestamp::try_from_scalar(Scalar::Timestamp(tmin - 1)).is_err());
        assert!(jiff::Timestamp::try_from_scalar(Scalar::Timestamp(tmax + 1)).is_err());
        // Sub-microsecond timestamps are refused on encode.
        let sub_us = jiff::Timestamp::from_nanosecond(1_500).unwrap();
        assert!(sub_us.try_to_scalar().is_err());
    }
}
