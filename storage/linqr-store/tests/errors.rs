//! One error type for every adapter, with the adapter's own reason inside.

use linqr_store::{EvalError, StorageError};
use std::error::Error;
use std::fmt;

/// An adapter's reason.
#[derive(Debug, PartialEq)]
enum EngineLimit {
    NoNegativeZero,
}
impl fmt::Display for EngineLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("this engine has no negative zero")
    }
}
impl Error for EngineLimit {}

/// What a layer between the adapter and the caller adds, keeping the adapter's reason.
#[derive(Debug)]
struct InTable {
    table: &'static str,
    cause: EngineLimit,
}
impl fmt::Display for InTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "in table `{}`", self.table)
    }
}
impl Error for InTable {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.cause)
    }
}

#[test]
fn the_kind_is_shared_and_the_reason_is_the_adapters() {
    let error = StorageError::value(EngineLimit::NoNegativeZero);
    assert!(matches!(error, StorageError::Value(_)) && error.is_refusal());
    assert_eq!(
        error.reason::<EngineLimit>(),
        Some(&EngineLimit::NoNegativeZero)
    );
    assert!(
        error.reason::<InTable>().is_none(),
        "a reason of another type is not found"
    );
    assert_eq!(
        error.to_string(),
        "the adapter cannot hold this value: this engine has no negative zero"
    );
    assert_eq!(
        error.source().map(ToString::to_string).as_deref(),
        Some("this engine has no negative zero")
    );

    assert!(!StorageError::engine("connection reset").is_refusal());
    let failed: StorageError = EvalError::DivisionByZero.into();
    assert!(
        matches!(failed, StorageError::Eval(EvalError::DivisionByZero)) && !failed.is_refusal()
    );
    assert_eq!(
        failed.source().map(ToString::to_string).as_deref(),
        Some("division by zero")
    );
}

#[test]
fn a_wrapping_layer_keeps_the_adapters_reason_reachable() {
    let error = StorageError::unsupported(InTable {
        table: "people",
        cause: EngineLimit::NoNegativeZero,
    });
    assert_eq!(error.reason::<InTable>().map(|e| e.table), Some("people"));
    assert_eq!(
        error.reason::<EngineLimit>(),
        Some(&EngineLimit::NoNegativeZero),
        "found through the wrapper"
    );

    // The chain reads outermost first, as any Rust error chain does.
    let mut chain = Vec::new();
    let mut next: Option<&(dyn Error + 'static)> = Some(&error);
    while let Some(e) = next {
        chain.push(e.to_string());
        next = e.source();
    }
    assert_eq!(
        chain,
        [
            "the adapter cannot express this query: in table `people`",
            "in table `people`",
            "this engine has no negative zero",
        ]
    );
}

#[test]
fn errors_from_different_adapters_are_one_type() {
    fn both() -> Result<(), StorageError> {
        Err::<(), _>(StorageError::engine("first adapter")).or(Ok::<(), StorageError>(()))?;
        Err(StorageError::value(EngineLimit::NoNegativeZero))
    }
    assert!(both().unwrap_err().is_refusal());
}
