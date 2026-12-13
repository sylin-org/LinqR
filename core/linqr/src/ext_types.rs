//! Optional `ColumnType` integrations for ecosystem value crates (`uuid`, `chrono`, `time`).
//!
//! All features are off by default so `linqr` carries no external dependencies unless opted in.

#[cfg(any(
    feature = "uuid",
    feature = "chrono",
    feature = "time",
    feature = "rust_decimal"
))]
macro_rules! external_value_type {
    ($($t:ty),+ $(,)?) => {$(
        impl crate::entity::Field for $t {
            type Proxy = crate::capture::Val<$t>;
            fn direct_field(path: &[&str]) -> Option<crate::ir::FieldId> {
                path.is_empty().then_some(crate::ir::FieldId(0))
            }
            type Fields = crate::entity::NotNested;
            type Leaf = crate::explicit::Ex<$t>;
            type NullableProxy = crate::capture::Val<Option<Self>>;
            type NullableFields = crate::entity::NotNested;
            type NullableLeaf = crate::explicit::Ex<Option<Self>>;
            const LEAVES: usize = 1;
            fn push_columns(
                prefix: &[&'static str],
                name: &'static str,
                out: &mut Vec<crate::entity::ColumnDef>,
            ) {
                out.push(crate::entity::leaf_column::<Self>(prefix, name));
            }
            fn make_proxy_at(
                _: &mut crate::ir::PlanArena,
                _: crate::capture::Probe,
                field_base: u16,
            ) -> crate::capture::Val<$t> {
                crate::capture::Val::field(crate::ir::FieldId(field_base))
            }
            fn inert_proxy() -> crate::capture::Val<$t> {
                crate::capture::Val::new(crate::entity::INERT_EXPR)
            }
            fn fields_at(_: u16) -> crate::entity::NotNested {
                crate::entity::NotNested
            }
            fn leaf_at(a: &mut crate::ir::PlanArena, base: u16) -> crate::explicit::Ex<$t> {
                crate::explicit::Ex::new(
                    a.intern(crate::ir::ExprNode::Field(crate::ir::FieldId(base))),
                )
            }
            fn make_nullable_proxy_at(
                _: &mut crate::ir::PlanArena,
                _: crate::capture::Probe,
                field_base: u16,
            ) -> Self::NullableProxy {
                crate::capture::Val::field(crate::ir::FieldId(field_base))
            }
            fn inert_nullable_proxy() -> Self::NullableProxy {
                crate::capture::Val::new(crate::entity::INERT_EXPR)
            }
            fn nullable_fields_at(_: u16) -> Self::NullableFields {
                crate::entity::NotNested
            }
            fn nullable_leaf_at(a: &mut crate::ir::PlanArena, base: u16) -> Self::NullableLeaf {
                crate::explicit::Ex::new(
                    a.intern(crate::ir::ExprNode::Field(crate::ir::FieldId(base))),
                )
            }
            #[inline]
            fn scalar_at(&self, _: usize) -> crate::ir::Scalar {
                crate::entity::ColumnType::to_scalar(self)
            }
            fn duplicate(&self) -> Self {
                *self
            }
            fn try_field_from_row(
                it: &mut dyn Iterator<Item = crate::ir::Scalar>,
            ) -> Result<Self, crate::entity::DecodeError> {
                <Self as crate::entity::FromRow>::try_from_row(it)
            }
            #[inline]
            fn scan_leaf<Root: crate::entity::Queryable, const BASE: u16>(
                offset: usize,
            ) -> Option<crate::collections::prepared::Field<Root>> {
                (offset == 0)
                    .then(|| crate::collections::prepared::scalar_field::<Root, Self, BASE>())
                    .flatten()
            }
            #[inline]
            fn visit_leaf<
                Root: crate::entity::Queryable,
                V: crate::collections::prepared::ColumnVisitor<Root>,
            >(
                offset: usize,
                base: u16,
                visitor: V,
                read: impl Fn(&Root) -> &Self,
            ) -> V::Out {
                if offset == 0 {
                    visitor.column(read)
                } else {
                    visitor.indirect(crate::ir::FieldId(base + offset as u16))
                }
            }
        }
        impl crate::capture::RuleOutput for $t {
            type Proxy = crate::capture::Val<$t>;
            fn from_expr(id: crate::ir::ExprId) -> crate::capture::Val<$t> {
                crate::capture::Val::new(id)
            }
        }
        impl crate::group::Measure for $t {
            type Base = $t;
        }
        impl crate::capture::IntoScalar for $t {
            fn into_scalar(self) -> crate::ir::Scalar {
                crate::entity::ColumnType::to_scalar(&self)
            }
        }

        #[diagnostic::do_not_recommend]
        impl crate::expression::OrdSem for $t {}
        crate::capture::reversed_comparison!($t);
        crate::entity::leaf_optional_field!($t);
        impl crate::collections::VecElement for $t {
            type Row = Self;
            type Borrowed<'a> = &'a Self;
            fn row(&self) -> &Self {
                self
            }
            fn as_rows(items: &[Self]) -> Option<crate::collections::prepared::Rows<'_, Self>> {
                Some(crate::collections::prepared::Rows::Values(items))
            }
        }
    )+};
}

#[cfg(feature = "uuid")]
mod uuid_support {
    use crate::entity::{ColType, ColumnType, DecodeError};
    use crate::ir::Scalar;

    #[diagnostic::do_not_recommend]
    impl ColumnType for uuid::Uuid {
        const VALIDATES: bool = false;
        const COL: ColType = ColType::Uuid;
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
        fn from_scalar(s: Scalar) -> Self {
            Self::try_from_scalar(s).unwrap_or_else(|e| panic!("{e}"))
        }
    }

    external_value_type!(uuid::Uuid);
}

#[cfg(feature = "chrono")]
mod chrono_support {
    use crate::entity::{ColType, ColumnType, DecodeError, EncodeError};
    use crate::ir::Scalar;
    use chrono::{DateTime, Datelike, NaiveDate, Utc};

    /// `NaiveDate::from_ymd_opt(1970, 1, 1).unwrap().num_days_from_ce()`.
    const UNIX_EPOCH_CE_DAYS: i32 = 719_163;

    #[diagnostic::do_not_recommend]
    impl ColumnType for NaiveDate {
        const COL: ColType = ColType::Date;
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
        fn from_scalar(s: Scalar) -> Self {
            Self::try_from_scalar(s).unwrap_or_else(|e| panic!("{e}"))
        }
    }

    #[diagnostic::do_not_recommend]
    impl ColumnType for DateTime<Utc> {
        const COL: ColType = ColType::Timestamp;
        fn try_to_scalar(&self) -> Result<Scalar, EncodeError> {
            let nanos = self.timestamp_subsec_nanos();
            if nanos >= 1_000_000_000 {
                return Err(EncodeError::new(
                    "leap-second chrono::DateTime<Utc> cannot be represented as UTC microseconds",
                ));
            }
            if nanos % 1_000 != 0 {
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
        fn from_scalar(s: Scalar) -> Self {
            Self::try_from_scalar(s).unwrap_or_else(|e| panic!("{e}"))
        }
    }

    external_value_type!(NaiveDate, DateTime<Utc>);
}

#[cfg(feature = "time")]
mod time_support {
    use crate::entity::{ColType, ColumnType, DecodeError, EncodeError};
    use crate::ir::Scalar;
    use time::{Date, OffsetDateTime, UtcOffset};

    /// `Date::from_calendar_date(1970, Month::January, 1).unwrap().to_julian_day()`.
    const UNIX_EPOCH_JULIAN_DAY: i32 = 2_440_588;

    #[diagnostic::do_not_recommend]
    impl ColumnType for Date {
        const COL: ColType = ColType::Date;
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
        fn from_scalar(s: Scalar) -> Self {
            Self::try_from_scalar(s).unwrap_or_else(|e| panic!("{e}"))
        }
    }

    #[diagnostic::do_not_recommend]
    impl ColumnType for OffsetDateTime {
        const COL: ColType = ColType::Timestamp;
        fn try_to_scalar(&self) -> Result<Scalar, EncodeError> {
            if self.offset() != UtcOffset::UTC {
                return Err(EncodeError::new(format!(
                    "time::OffsetDateTime must use UTC offset, got {}",
                    self.offset()
                )));
            }
            let nanos = self.nanosecond();
            if nanos % 1_000 != 0 {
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
                Scalar::Timestamp(us) => {
                    OffsetDateTime::from_unix_timestamp_nanos(i128::from(us) * 1_000).map_err(|_| {
                        DecodeError(format!(
                            "timestamp {us} us is out of range for time::OffsetDateTime"
                        ))
                    })
                }
                other => Err(DecodeError(format!(
                    "expected a timestamp scalar, got {:?}",
                    other.kind()
                ))),
            }
        }
        fn from_scalar(s: Scalar) -> Self {
            Self::try_from_scalar(s).unwrap_or_else(|e| panic!("{e}"))
        }
    }

    external_value_type!(Date, OffsetDateTime);
}

#[cfg(feature = "rust_decimal")]
mod rust_decimal_support {
    use crate::entity::{ColType, ColumnType, DecodeError};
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
        fn to_scalar(&self) -> Scalar {
            Scalar::Decimal(LinqrDecimal::from(*self))
        }
        fn dup(&self) -> Self {
            *self
        }
        fn try_from_scalar(s: Scalar) -> Result<Self, DecodeError> {
            LinqrDecimal::try_from_scalar(s).map(ExtDecimal::from)
        }
        fn from_scalar(s: Scalar) -> Self {
            Self::try_from_scalar(s).unwrap_or_else(|e| panic!("{e}"))
        }
    }

    external_value_type!(ExtDecimal);

    impl NumSem for ExtDecimal {}

    impl Summable for ExtDecimal {
        type Total = ExtDecimal;
    }

    impl SumTotal for ExtDecimal {
        type Acc = Self;
        const ZERO: Self = ExtDecimal::ZERO;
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
        #[inline]
        fn add(self, value: &Scalar) -> Option<Self> {
            Self::add_acc(self, value)
        }
    }
}
