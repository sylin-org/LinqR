use linqr::entity::{ColType, ColumnDef, Queryable, SymVal};
use linqr::ir::{Real, Scalar};
use proptest::prelude::*;
use std::fmt;

/// A generated row that can be printed in proptest failures without a `Debug` bound on the entity.
pub struct GeneratedRow<T: Queryable>(pub T);

impl<T: Queryable> fmt::Debug for GeneratedRow<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(T::NAME)
            .field("columns", &self.0.leaf_scalars())
            .finish()
    }
}

/// Generates a row from its schema using the column domains shared by the reference adapters.
///
/// Columns that share a schema kind draw from a common domain. For example, text values contain
/// one Unicode scalar to support both `char` and `String`, and the `I64` kind uses values accepted
/// by both `i8` and `u8`. Custom column decoders must accept the generated values of their
/// declared kind. The strategy generates each row independently and permits duplicate keys.
pub fn arbitrary_row<T: Queryable>() -> impl Strategy<Value = GeneratedRow<T>> {
    T::schema()
        .columns
        .iter()
        .map(column)
        .collect::<Vec<_>>()
        .prop_map(|values| {
            GeneratedRow(T::try_from_row(&mut values.into_iter()).expect("valid generated row"))
        })
}

fn column(col: &ColumnDef) -> BoxedStrategy<Scalar> {
    let value = match col.ty {
        ColType::U64 => (0..=(i64::MAX as u64).min(usize::MAX as u64))
            .prop_map(Scalar::U64)
            .boxed(),
        ColType::I64 => (0..=127i64).prop_map(Scalar::I64).boxed(),
        ColType::Bool => any::<bool>().prop_map(Scalar::Bool).boxed(),
        ColType::Text => any::<char>()
            .prop_filter("SQLite text excludes NUL", |&c| c != '\0')
            .prop_map(|c| Scalar::Str(c.to_string()))
            .boxed(),
        ColType::Sym => {
            let variants = col.variants.expect("an enum column has a variant table");
            (0..variants.len())
                .prop_map(move |ord| {
                    Scalar::Sym(SymVal {
                        ord: ord as u16,
                        variants,
                    })
                })
                .boxed()
        }
        ColType::Bytes => prop::collection::vec(any::<u8>(), 0..32)
            .prop_map(Scalar::Bytes)
            .boxed(),
        ColType::F64 => any::<f32>()
            .prop_filter("float columns are finite", |v| v.is_finite())
            .prop_map(|v| Scalar::F64(Real(f64::from(v))))
            .boxed(),
        ColType::Timestamp => (-62_135_596_800_000..=253_402_300_799_999i64)
            .prop_map(|millis| Scalar::Timestamp(millis * 1_000))
            .boxed(),
        ColType::Duration => (-86_400_000_000i64..=86_400_000_000i64)
            .prop_map(Scalar::Duration)
            .boxed(),
        ColType::Date => (-719_162..=2_932_896).prop_map(Scalar::Date).boxed(),
        ColType::Uuid => any::<u128>().prop_map(Scalar::Uuid).boxed(),
        ColType::Decimal => (-1_000_000_000_000i64..=1_000_000_000_000i64, 0..=6u8)
            .prop_map(|(m, s)| Scalar::Decimal(linqr::Decimal::new(m, s)))
            .boxed(),
        _ => unreachable!("unhandled ColType in arbitrary_row"),
    };
    if col.nullable {
        prop::option::of(value)
            .prop_map(|v| v.unwrap_or(Scalar::Null))
            .boxed()
    } else {
        value
    }
}
