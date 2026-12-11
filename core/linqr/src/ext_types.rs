//! Optional `ColumnType` integrations for ecosystem value crates (`uuid`, `chrono`, `time`).
//!
//! All features are off by default so `linqr` carries no external dependencies unless opted in.

#[cfg(any(feature = "uuid", feature = "chrono", feature = "time"))]
macro_rules! external_value_type {
    ($($t:ty),+ $(,)?) => {$(
        impl crate::entity::Field for $t {
            type Proxy = crate::capture::Val<$t>;
            fn direct_field(path: &[&str]) -> Option<crate::ir::FieldId> {
                path.is_empty().then_some(crate::ir::FieldId(0))
            }
            type Fields = crate::entity::NotNested;
            type Leaf = crate::explicit::Ex<$t>;
            const LEAVES: usize = 1;
            const DIMS: usize = 0;
            const STATES: usize = 1;
            fn push_columns(
                prefix: &[&'static str],
                name: &'static str,
                out: &mut Vec<crate::entity::ColumnDef>,
            ) {
                out.push(crate::entity::leaf_column::<Self>(prefix, name));
            }
            fn push_static_dims(_: u16, _: &mut Vec<crate::entity::StaticDim>) {}
            fn make_proxy_at(
                arena: &mut crate::ir::PlanArena,
                _: &[usize],
                field_base: u16,
                _: usize,
            ) -> crate::capture::Val<$t> {
                crate::capture::Val::new(
                    arena.intern(crate::ir::ExprNode::Field(crate::ir::FieldId(field_base))),
                )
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
            #[inline]
            fn scalar_at(&self, _: usize) -> crate::ir::Scalar {
                crate::entity::ColumnType::to_scalar(self)
            }
            fn duplicate(&self) -> Self {
                *self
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
        impl crate::capture::LinqField for $t {
            type Proxy = crate::capture::Val<$t>;
            const BRANCH_STATES: usize = 1;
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

        impl PartialEq<$t> for crate::capture::Val<$t> {
            fn eq(&self, other: &$t) -> bool {
                super::ext_decide(
                    self.id,
                    crate::ir::CmpOp::Eq,
                    crate::entity::ColumnType::to_scalar(other),
                )
            }
            fn ne(&self, other: &$t) -> bool {
                !self.eq(other)
            }
        }
        impl PartialOrd<$t> for crate::capture::Val<$t> {
            fn partial_cmp(&self, other: &$t) -> Option<std::cmp::Ordering> {
                if self.lt(other) {
                    Some(std::cmp::Ordering::Less)
                } else if self.eq(other) {
                    Some(std::cmp::Ordering::Equal)
                } else {
                    Some(std::cmp::Ordering::Greater)
                }
            }
            fn ge(&self, other: &$t) -> bool {
                super::ext_decide(
                    self.id,
                    crate::ir::CmpOp::Ge,
                    crate::entity::ColumnType::to_scalar(other),
                )
            }
            fn lt(&self, other: &$t) -> bool {
                !self.ge(other)
            }
            fn gt(&self, other: &$t) -> bool {
                super::ext_decide(
                    self.id,
                    crate::ir::CmpOp::Gt,
                    crate::entity::ColumnType::to_scalar(other),
                )
            }
            fn le(&self, other: &$t) -> bool {
                !self.gt(other)
            }
        }
        impl PartialEq<crate::capture::Val<$t>> for $t {
            fn eq(&self, other: &crate::capture::Val<$t>) -> bool {
                other.eq(self)
            }
            fn ne(&self, other: &crate::capture::Val<$t>) -> bool {
                other.ne(self)
            }
        }
        impl PartialOrd<crate::capture::Val<$t>> for $t {
            fn partial_cmp(&self, other: &crate::capture::Val<$t>) -> Option<std::cmp::Ordering> {
                if self.lt(other) {
                    Some(std::cmp::Ordering::Less)
                } else if self.eq(other) {
                    Some(std::cmp::Ordering::Equal)
                } else {
                    Some(std::cmp::Ordering::Greater)
                }
            }
            fn lt(&self, other: &crate::capture::Val<$t>) -> bool {
                other.gt(self)
            }
            fn le(&self, other: &crate::capture::Val<$t>) -> bool {
                other.ge(self)
            }
            fn gt(&self, other: &crate::capture::Val<$t>) -> bool {
                other.lt(self)
            }
            fn ge(&self, other: &crate::capture::Val<$t>) -> bool {
                other.le(self)
            }
        }
        impl PartialEq<Option<$t>> for crate::capture::Val<Option<$t>> {
            fn eq(&self, other: &Option<$t>) -> bool {
                match other {
                    None => self.is_none(),
                    Some(v) => {
                        let rhs = crate::capture::driver_bind_param(
                            crate::entity::ColumnType::to_scalar(v),
                        );
                        crate::capture::driver_decide(crate::capture::driver_intern(
                            crate::ir::ExprNode::EqNullable(self.id, rhs),
                        ))
                    }
                }
            }
            fn ne(&self, other: &Option<$t>) -> bool {
                !self.eq(other)
            }
        }

        impl crate::explicit::Operand<$t> for crate::explicit::Cap<'_, $t> {
            fn into_ex(self, a: &mut crate::ir::PlanArena) -> crate::explicit::Ex<$t> {
                crate::explicit::Ex::new(
                    a.bind_param(crate::entity::ColumnType::to_scalar(self.0)),
                )
            }
        }
        impl crate::explicit::Operand<Option<$t>> for crate::explicit::Cap<'_, Option<$t>> {
            fn into_ex(self, a: &mut crate::ir::PlanArena) -> crate::explicit::Ex<Option<$t>> {
                crate::explicit::Ex::new(a.bind_param(
                    self.0
                        .as_ref()
                        .map_or(crate::ir::Scalar::Null, crate::entity::ColumnType::to_scalar),
                ))
            }
        }
        impl crate::explicit::EqSem for $t {
            fn eq(
                a: &mut crate::ir::PlanArena,
                l: crate::explicit::Ex<Self>,
                r: crate::explicit::Ex<Self>,
            ) -> crate::ir::ExprId {
                a.intern(crate::ir::ExprNode::Cmp(crate::ir::CmpOp::Eq, l.id, r.id))
            }
        }
        #[diagnostic::do_not_recommend]
        impl crate::explicit::OrdSem for $t {}
    )+};
}

#[cfg(any(feature = "uuid", feature = "chrono", feature = "time"))]
fn ext_decide(column: crate::ir::ExprId, op: crate::ir::CmpOp, value: crate::ir::Scalar) -> bool {
    let rhs = crate::capture::driver_bind_param(value);
    crate::capture::driver_decide(crate::capture::driver_intern(crate::ir::ExprNode::Cmp(
        op, column, rhs,
    )))
}

#[cfg(feature = "uuid")]
mod uuid_support {
    use crate::entity::{ColType, ColumnType, DecodeError};
    use crate::ir::Scalar;

    #[diagnostic::do_not_recommend]
    impl ColumnType for uuid::Uuid {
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
