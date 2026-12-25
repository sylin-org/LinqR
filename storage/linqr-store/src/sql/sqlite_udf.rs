//! Shared SQLite UDF names used by both the SQL emitter (`linqr-store::sql`) and
//! managed SQLite connection registrars (`linqr-sqlite`, `linqr-sqlx`).

/// Converts an `i64` IEEE-754 bit pattern into a finite SQLite `REAL`.
pub const F64: &str = "_linqr_f64";

/// Full-Unicode lowercase matching Rust `str::to_lowercase`.
pub const LOWER: &str = "_linqr_lower";
/// Full-Unicode uppercase matching Rust `str::to_uppercase`.
pub const UPPER: &str = "_linqr_upper";

/// Checked signed 64-bit integer addition.
pub const ADD: &str = "_linqr_add";
/// Checked signed 64-bit integer subtraction.
pub const SUB: &str = "_linqr_sub";
/// Checked signed 64-bit integer multiplication.
pub const MUL: &str = "_linqr_mul";
/// Checked signed 64-bit integer division.
pub const DIV: &str = "_linqr_div";

/// Checked unsigned 64-bit integer addition.
pub const UADD: &str = "_linqr_uadd";
/// Checked unsigned 64-bit integer subtraction.
pub const USUB: &str = "_linqr_usub";
/// Checked unsigned 64-bit integer multiplication.
pub const UMUL: &str = "_linqr_umul";
/// Checked unsigned 64-bit integer division.
pub const UDIV: &str = "_linqr_udiv";

/// Checked finite 64-bit floating-point addition.
pub const FADD: &str = "_linqr_fadd";
/// Checked finite 64-bit floating-point subtraction.
pub const FSUB: &str = "_linqr_fsub";
/// Checked finite 64-bit floating-point multiplication.
pub const FMUL: &str = "_linqr_fmul";
/// Checked finite 64-bit floating-point division.
pub const FDIV: &str = "_linqr_fdiv";

/// Checked exact `Decimal` addition over 24-byte ordered blobs.
pub const DEC_ADD: &str = "_linqr_dec_add";
/// Checked exact `Decimal` subtraction over 24-byte ordered blobs.
pub const DEC_SUB: &str = "_linqr_dec_sub";
/// Checked exact `Decimal` multiplication over 24-byte ordered blobs.
pub const DEC_MUL: &str = "_linqr_dec_mul";
/// Checked exact `Decimal` division over 24-byte ordered blobs.
pub const DEC_DIV: &str = "_linqr_dec_div";

/// Checked signed 64-bit integer sum aggregate.
pub const SUM_I64: &str = "_linqr_sum_i64";
/// Checked unsigned 64-bit integer sum aggregate.
pub const SUM_U64: &str = "_linqr_sum_u64";
/// Checked finite 64-bit floating-point sum aggregate.
pub const SUM_F64: &str = "_linqr_sum_f64";
/// Checked exact `Decimal` sum aggregate over 24-byte ordered blobs.
pub const SUM_DEC: &str = "_linqr_sum_dec";
/// Checked 64-bit floating-point average aggregate.
pub const AVG: &str = "_linqr_avg";
/// Checked exact `Decimal` average aggregate over 24-byte ordered blobs.
pub const AVG_DEC: &str = "_linqr_avg_dec";

/// Exact Euclidean (L2) vector distance over packed little-endian `f32` blobs.
pub const VEC_L2: &str = "_linqr_vec_l2";
/// Exact cosine vector distance over packed little-endian `f32` blobs.
pub const VEC_COSINE: &str = "_linqr_vec_cosine";
/// Exact vector inner product over packed little-endian `f32` blobs.
pub const VEC_INNER: &str = "_linqr_vec_inner";

/// All SQLite UDF names registered for checked execution.
pub const ALL: &[&str] = &[
    F64, LOWER, UPPER, ADD, SUB, MUL, DIV, UADD, USUB, UMUL, UDIV, FADD, FSUB, FMUL, FDIV, DEC_ADD,
    DEC_SUB, DEC_MUL, DEC_DIV, SUM_I64, SUM_U64, SUM_F64, SUM_DEC, AVG, AVG_DEC, VEC_L2,
    VEC_COSINE, VEC_INNER,
];
