//! Translate between Cedar policy conditions and LinqR filter plans.
//!
//! Both directions support Boolean, signed and unsigned integer, string, and unit-enum resource
//! attributes, as well as `Option<T>` attributes guarded by Cedar `has` checks.
//! The Rust schema's leaf paths must match the corresponding Cedar attributes.

mod emit;
mod lift;

pub use cedar_policy;
pub use emit::{emit_when, CedarEmitRefusal};
pub use lift::{lift_authorization, CedarLiftRefusal};

use linqr::ir::{CmpOp, ValueKind};

fn supports_kind(kind: ValueKind) -> bool {
    matches!(
        kind,
        ValueKind::Bool
            | ValueKind::I64
            | ValueKind::U64
            | ValueKind::Str
            | ValueKind::Enum(_)
    )
}

fn supports_kind_cmp(op: CmpOp, left: ValueKind, right: ValueKind) -> bool {
    supports_kind(left)
        && left == right
        && (matches!(left, ValueKind::I64 | ValueKind::U64)
            || matches!(op, CmpOp::Eq | CmpOp::Ne))
}
