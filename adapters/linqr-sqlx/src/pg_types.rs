use crate::{SqlxRefusal, map_value_issue};
use linqr_store::sql::{BindRecipe, RelationalDialect, RelationalValue, bind_relational_params};
use linqr_store::{ColType, Scalar, StorageError};
use sqlx::encode::IsNull;
use sqlx::error::BoxDynError;
use sqlx::postgres::types::Oid;
use sqlx::postgres::{PgArgumentBuffer, PgHasArrayType, PgTypeInfo, PgValueFormat, PgValueRef};
use sqlx::types::Uuid;
use sqlx::{Decode, Encode, Postgres, QueryBuilder, Type};

// PostgreSQL uses 2000-01-01 as its epoch. See src/include/datatype/timestamp.h
// in PostgreSQL for the finite wire ranges and the two infinity sentinels.
const EPOCH_DAYS: i32 = 10_957;
const EPOCH_MICROS: i64 = EPOCH_DAYS as i64 * 86_400_000_000;
const DATE_RANGE: std::ops::Range<i32> = -2_451_545..(2_147_483_494 - 2_451_545);
const TIMESTAMP_RANGE: std::ops::Range<i64> = -211_813_488_000_000_000..9_223_371_331_200_000_000;

// Encode the binary format directly to retain PostgreSQL's full finite date range
// and microsecond resolution independently of Rust calendar libraries.
macro_rules! wire_type {
    ($name:ident, $int:ty, $oid:literal, $array_oid:literal) => {
        #[derive(Clone, Copy)]
        pub(crate) struct $name($int);

        impl Type<Postgres> for $name {
            fn type_info() -> PgTypeInfo {
                PgTypeInfo::with_oid(Oid($oid))
            }
        }

        impl PgHasArrayType for $name {
            fn array_type_info() -> PgTypeInfo {
                PgTypeInfo::with_oid(Oid($array_oid))
            }
        }

        impl Encode<'_, Postgres> for $name {
            fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
                Encode::<Postgres>::encode(self.0, buf)
            }

            fn size_hint(&self) -> usize {
                std::mem::size_of::<$int>()
            }
        }

        impl Decode<'_, Postgres> for $name {
            fn decode(value: PgValueRef<'_>) -> Result<Self, BoxDynError> {
                if matches!(value.format(), PgValueFormat::Text) {
                    return Err("expected a binary PostgreSQL datetime value".into());
                }
                Decode::<Postgres>::decode(value).map(Self)
            }
        }
    };
}

wire_type!(PgDate, i32, 1082, 1182);
wire_type!(PgTimestamp, i64, 1184, 1185);

impl PgDate {
    pub(crate) fn from_unix(days: i32) -> Result<Self, SqlxRefusal> {
        days.checked_sub(EPOCH_DAYS)
            .filter(|days| DATE_RANGE.contains(days))
            .map(Self)
            .ok_or(SqlxRefusal::PostgresDateRange)
    }

    pub(crate) fn to_unix(self) -> Result<i32, SqlxRefusal> {
        if DATE_RANGE.contains(&self.0) {
            Ok(self.0 + EPOCH_DAYS)
        } else {
            Err(SqlxRefusal::PostgresDateRange)
        }
    }
}

impl PgTimestamp {
    pub(crate) fn from_unix(micros: i64) -> Result<Self, SqlxRefusal> {
        micros
            .checked_sub(EPOCH_MICROS)
            .filter(|micros| TIMESTAMP_RANGE.contains(micros))
            .map(Self)
            .ok_or(SqlxRefusal::PostgresTimestampRange)
    }

    pub(crate) fn to_unix(self) -> Result<i64, SqlxRefusal> {
        if TIMESTAMP_RANGE.contains(&self.0) {
            self.0
                .checked_add(EPOCH_MICROS)
                .ok_or(SqlxRefusal::PostgresTimestampRange)
        } else {
            Err(SqlxRefusal::PostgresTimestampRange)
        }
    }
}

pub(crate) fn check_temporal_scalar(value: &Scalar) -> Result<(), StorageError> {
    match value {
        Scalar::Date(days) => PgDate::from_unix(*days)
            .map(|_| ())
            .map_err(StorageError::value),
        Scalar::Timestamp(micros) => PgTimestamp::from_unix(*micros)
            .map(|_| ())
            .map_err(StorageError::value),
        Scalar::List(values) | Scalar::Array(values) => {
            values.iter().try_for_each(check_temporal_scalar)
        }
        _ => Ok(()),
    }
}

pub(crate) fn bind_postgres_params(
    binds: &[BindRecipe],
    params: &[Scalar],
    pgvector: bool,
) -> Result<Vec<RelationalValue>, StorageError> {
    params.iter().try_for_each(check_temporal_scalar)?;
    let dialect = if pgvector {
        RelationalDialect::PostgresPgVector
    } else {
        RelationalDialect::Postgres
    };
    bind_relational_params(binds, params, dialect).map_err(map_value_issue)
}

pub(crate) fn push_postgres_array(
    builder: &mut QueryBuilder<Postgres>,
    element: ColType,
    values: &[Scalar],
) {
    match element {
        ColType::Bool => {
            builder.push_bind(
                values
                    .iter()
                    .map(|value| match value {
                        Scalar::Bool(b) => Some(*b),
                        Scalar::Null => None,
                        _ => unreachable!("bool array item"),
                    })
                    .collect::<Vec<_>>(),
            );
        }
        ColType::I64 => {
            builder.push_bind(
                values
                    .iter()
                    .map(|value| match value {
                        Scalar::I64(n) => Some(*n),
                        Scalar::Null => None,
                        _ => unreachable!("i64 array item"),
                    })
                    .collect::<Vec<_>>(),
            );
        }
        ColType::U64 => {
            builder.push_bind(
                values
                    .iter()
                    .map(|value| match value {
                        Scalar::U64(n) => Some(*n as i64),
                        Scalar::Null => None,
                        _ => unreachable!("u64 array item"),
                    })
                    .collect::<Vec<_>>(),
            );
        }
        ColType::F64 => {
            builder.push_bind(
                values
                    .iter()
                    .map(|value| match value {
                        Scalar::F64(v) => Some(if v.0 == 0.0 { 0.0 } else { v.0 }),
                        Scalar::Null => None,
                        _ => unreachable!("f64 array item"),
                    })
                    .collect::<Vec<_>>(),
            );
        }
        ColType::Text => {
            builder.push_bind(
                values
                    .iter()
                    .map(|value| match value {
                        Scalar::Str(s) => Some(s.clone()),
                        Scalar::Null => None,
                        _ => unreachable!("text array item"),
                    })
                    .collect::<Vec<_>>(),
            );
        }
        ColType::Sym => {
            builder.push_bind(
                values
                    .iter()
                    .map(|value| match value {
                        Scalar::Sym(s) => Some(s.name().to_owned()),
                        Scalar::Null => None,
                        _ => unreachable!("enum array item"),
                    })
                    .collect::<Vec<_>>(),
            );
        }
        ColType::Decimal => {
            builder.push_bind(
                values
                    .iter()
                    .map(|value| match value {
                        Scalar::Decimal(d) => Some(d.to_string()),
                        Scalar::Null => None,
                        _ => unreachable!("decimal array item"),
                    })
                    .collect::<Vec<_>>(),
            );
        }
        ColType::Uuid => {
            builder.push_bind(
                values
                    .iter()
                    .map(|value| match value {
                        Scalar::Uuid(value) => Some(Uuid::from_u128(*value)),
                        Scalar::Null => None,
                        _ => unreachable!("UUID array item"),
                    })
                    .collect::<Vec<_>>(),
            );
        }
        ColType::Date => {
            builder.push_bind(
                values
                    .iter()
                    .map(|value| match value {
                        Scalar::Date(days) => {
                            Some(PgDate::from_unix(*days).expect("validated date"))
                        }
                        Scalar::Null => None,
                        _ => unreachable!("date array item"),
                    })
                    .collect::<Vec<_>>(),
            );
        }
        ColType::Timestamp => {
            builder.push_bind(
                values
                    .iter()
                    .map(|value| match value {
                        Scalar::Timestamp(micros) => {
                            Some(PgTimestamp::from_unix(*micros).expect("validated timestamp"))
                        }
                        Scalar::Null => None,
                        _ => unreachable!("timestamp array item"),
                    })
                    .collect::<Vec<_>>(),
            );
        }
        ColType::Duration => {
            builder.push_bind(
                values
                    .iter()
                    .map(|value| match value {
                        Scalar::Duration(micros) => Some(*micros),
                        Scalar::Null => None,
                        _ => unreachable!("duration array item"),
                    })
                    .collect::<Vec<_>>(),
            );
        }
        _ => unreachable!("unsupported PostgreSQL array element type"),
    }
}
