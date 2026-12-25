use linqr::entity::{FromRow, SymVal};
use linqr::ir::{EnumMeta, EvalError, Real, Scalar};
use std::fmt;

/// Structured diagnostic describing how a live database table diverges from a LinqR entity schema.
///
/// Returned inside [`StorageError::Engine`] by `table.verify()`
/// and inspectable via `err.reason::<SchemaDrift>()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchemaDrift {
    MissingTable {
        table: String,
    },
    MissingColumn {
        table: String,
        column: String,
    },
    TypeMismatch {
        table: String,
        column: String,
        expected: String,
        actual: String,
    },
    NullabilityMismatch {
        table: String,
        column: String,
        expected_nullable: bool,
        actual_nullable: bool,
    },
    CollationMismatch {
        table: String,
        column: String,
        expected: String,
        actual: String,
    },
    MissingUniqueKey {
        table: String,
        columns: Vec<String>,
    },
}

impl fmt::Display for SchemaDrift {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SchemaDrift::MissingTable { table } => {
                write!(f, "table `{table}` does not exist")
            }
            SchemaDrift::MissingColumn { table, column } => {
                write!(f, "table `{table}` is missing expected column `{column}`")
            }
            SchemaDrift::TypeMismatch {
                table,
                column,
                expected,
                actual,
            } => write!(
                f,
                "column `{table}.{column}` has type `{actual}`, expected `{expected}`"
            ),
            SchemaDrift::NullabilityMismatch {
                table,
                column,
                expected_nullable,
                actual_nullable,
            } => write!(
                f,
                "column `{table}.{column}` nullability mismatch: database nullable={actual_nullable}, entity nullable={expected_nullable}"
            ),
            SchemaDrift::CollationMismatch {
                table,
                column,
                expected,
                actual,
            } => write!(
                f,
                "column `{table}.{column}` uses collation `{actual}`, expected `{expected}` for binary UTF-8 order"
            ),
            SchemaDrift::MissingUniqueKey { table, columns } => write!(
                f,
                "table `{table}` lacks a PRIMARY KEY or UNIQUE index covering ({})",
                columns.join(", ")
            ),
        }
    }
}

impl std::error::Error for SchemaDrift {}

/// An adapter's own account of what went wrong: any error type it defines.
pub type Reason = Box<dyn std::error::Error + Send + Sync + 'static>;

/// The outcome of an adapter operation that did not succeed. It is one type for every adapter.
///
/// Match the variant to handle a failure across providers. Use [`reason`](StorageError::reason)
/// to inspect an adapter's own error when the caller knows its type.
///
/// ```
/// use linqr_store::StorageError;
/// use std::io::{Error, ErrorKind};
///
/// let error = StorageError::engine(Error::from(ErrorKind::ConnectionReset));
/// assert_eq!(error.reason::<Error>().unwrap().kind(), ErrorKind::ConnectionReset);
/// ```
///
/// A layer between an adapter and the caller may wrap the adapter's reason in its own error,
/// keeping the original as that error's source.
#[derive(Debug)]
pub enum StorageError {
    /// The adapter cannot express this query, and says so instead of approximating it.
    Unsupported(Reason),
    /// The adapter cannot hold, bind or return this value exactly.
    Value(Reason),
    /// The query itself fails, as it would over a Rust collection (overflow, division by zero).
    Eval(EvalError),
    /// The engine reported a failure.
    Engine(Reason),
}

impl StorageError {
    pub fn unsupported(reason: impl Into<Reason>) -> Self {
        StorageError::Unsupported(reason.into())
    }
    pub fn value(reason: impl Into<Reason>) -> Self {
        StorageError::Value(reason.into())
    }
    pub fn engine(reason: impl Into<Reason>) -> Self {
        StorageError::Engine(reason.into())
    }

    /// True when the adapter declined rather than failed.
    pub fn is_refusal(&self) -> bool {
        matches!(self, StorageError::Unsupported(_) | StorageError::Value(_))
    }

    /// The reason, if it is a `T`. Looks through wrapping errors, so a reason an intermediate
    /// layer wrapped is still found.
    pub fn reason<T: std::error::Error + 'static>(&self) -> Option<&T> {
        let mut next = std::error::Error::source(self);
        while let Some(error) = next {
            if let Some(found) = error.downcast_ref::<T>() {
                return Some(found);
            }
            next = error.source();
        }
        None
    }
}

/// Decode a normalized row after the driver has converted native values to scalars.
pub fn decode_row<Out: FromRow>(mut row: Vec<Scalar>) -> Result<Out, StorageError> {
    Out::take_row(&mut row).map_err(StorageError::engine)
}

/// Decode a result set in order, stopping at the first malformed row.
pub fn decode_rows<Out: FromRow>(rows: Vec<Vec<Scalar>>) -> Result<Vec<Out>, StorageError> {
    rows.into_iter().map(decode_row).collect()
}

impl From<EvalError> for StorageError {
    fn from(e: EvalError) -> Self {
        StorageError::Eval(e)
    }
}
impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageError::Unsupported(reason) => {
                write!(f, "the adapter cannot express this query: {reason}")
            }
            StorageError::Value(reason) => {
                write!(f, "the adapter cannot hold this value: {reason}")
            }
            StorageError::Eval(error) => write!(f, "the query failed: {error}"),
            StorageError::Engine(reason) => write!(f, "the engine failed: {reason}"),
        }
    }
}
impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StorageError::Unsupported(reason)
            | StorageError::Value(reason)
            | StorageError::Engine(reason) => Some(reason.as_ref()),
            StorageError::Eval(error) => Some(error),
        }
    }
}

/// True if a string value, or a string inside a list, contains a NUL character. Several engines
/// cannot hold one.
pub fn contains_nul(value: &Scalar) -> bool {
    match value {
        Scalar::Str(s) => s.contains('\0'),
        Scalar::Sym(sym) => sym.name().contains('\0'),
        Scalar::List(items) => items.iter().any(contains_nul),
        _ => false,
    }
}

/// The value of an enum whose variant is called `name`, or `None` if it has no such variant.
pub fn enum_value(meta: EnumMeta, name: &str) -> Option<Scalar> {
    meta.rank(name).map(|ord| {
        Scalar::Sym(SymVal {
            ord: ord as u16,
            variants: meta.variants,
        })
    })
}

/// Canonicalizes a finite floating-point value, mapping `-0.0` to `0.0` and returning `None`
/// for `NaN` or infinities.
#[inline]
pub fn canonical_finite_f64(value: f64) -> Option<Real> {
    if value.is_finite() {
        Some(Real(if value == 0.0 { 0.0 } else { value }))
    } else {
        None
    }
}

/// Converts a stored integer to a 64-bit float only when it is represented exactly.
/// Wider integers (such as $2^{53} + 1$) are refused rather than rounded.
#[inline]
pub fn exact_int_to_f64(
    stored: impl Into<i128> + Copy + fmt::Display,
) -> Result<Scalar, StorageError> {
    let wide: i128 = stored.into();
    let float = wide as f64;
    if float as i128 == wide {
        Ok(Scalar::F64(Real(if float == 0.0 { 0.0 } else { float })))
    } else {
        Err(StorageError::engine(format!(
            "the stored integer {stored} is not exactly a 64-bit float"
        )))
    }
}

#[test]
fn nul_checks_reach_nested_enum_names() {
    let sym = SymVal {
        ord: 0,
        variants: &["bad\0name"],
    };
    assert!(contains_nul(&Scalar::List(vec![Scalar::Sym(sym)])));
    assert!(!contains_nul(&Scalar::Bytes(vec![0])));
}
