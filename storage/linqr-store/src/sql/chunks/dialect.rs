use super::*;

/// Dialect syntax profile for relational compilation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelationalDialect {
    /// Standard SQLite syntax without connection-registered arithmetic UDFs.
    SqliteHeadless,
    /// Managed SQLite syntax calling `_linqr_add` / `_linqr_sub` / `_linqr_mul` / `_linqr_div`,
    /// `_linqr_uadd` / `_linqr_usub` / `_linqr_umul` / `_linqr_udiv`,
    /// `_linqr_fadd` / `_linqr_fsub` / `_linqr_fmul` / `_linqr_fdiv`,
    /// `_linqr_dec_*`, `_linqr_lower` / `_linqr_upper`, and `_linqr_sum_*` / `_linqr_avg*`.
    SqliteChecked,
    /// PostgreSQL syntax (`$1`, `COLLATE "C"`, `IS NOT DISTINCT FROM`, `OCTET_LENGTH`,
    /// `CHAR_LENGTH`, `STARTS_WITH`, `STRPOS`, `jsonb_array_elements`, pure-SQL checked sums,
    /// `OFFSET n`).
    Postgres,
    /// PostgreSQL syntax with `pgvector` extension enabled (`vector(N)`, `<->`, `<=>`, `<#>`).
    PostgresPgVector,
}

/// Explicit physical and syntax capabilities of a relational SQL dialect.
///
/// Separates physical value representation (such as boolean, temporal, UUID,
/// decimal, and JSON-array encoding) from syntax rules so adapters and
/// compilers never infer storage layout from unrelated flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DialectCapabilities {
    /// Placeholder syntax used when rendering textual SQL for this dialect.
    pub placeholder_style: PlaceholderStyle,
    /// Booleans are stored as `0`/`1` integers rather than native SQL `BOOLEAN`.
    pub bool_as_integer: bool,
    /// `Date` and `Timestamp` are stored as `INTEGER` (days / microseconds) rather than native types.
    pub temporal_as_integer: bool,
    /// `Uuid` is stored as a 16-byte big-endian `BLOB` rather than a native `UUID` type.
    pub uuid_as_bytes: bool,
    /// `Decimal` is stored as a 24-byte order-preserving `BLOB` rather than SQL `NUMERIC`.
    pub decimal_as_ordered_blob: bool,
    /// `Vector<N>` is bound as `pgvector` text (`"[1,2,3]"`) rather than packed little-endian `BLOB`.
    pub vector_as_text: bool,
    /// `F64` values inside JSON membership arrays travel as `i64` IEEE-754 bit patterns
    /// decoded via `_linqr_f64(value)` so the engine's JSON parser never rounds them.
    pub json_f64_as_i64_bits: bool,
    /// Checked `_linqr_*` scalar and aggregate UDFs are registered on the connection.
    pub checked_udfs: bool,
    /// Native PostgreSQL `pgvector` distance operators (`<->`, `<=>`, `<#>`) are available.
    pub pgvector: bool,
    /// Subquery optimization fence clause.
    pub fence: &'static str,
}

impl RelationalDialect {
    /// Returns the explicit capability profile for this dialect.
    pub const fn capabilities(self) -> DialectCapabilities {
        match self {
            Self::SqliteHeadless => DialectCapabilities {
                placeholder_style: PlaceholderStyle::QuestionNumbered,
                bool_as_integer: true,
                temporal_as_integer: true,
                uuid_as_bytes: true,
                decimal_as_ordered_blob: true,
                vector_as_text: false,
                json_f64_as_i64_bits: true,
                checked_udfs: false,
                pgvector: false,
                fence: " LIMIT -1 OFFSET 0",
            },
            Self::SqliteChecked => DialectCapabilities {
                placeholder_style: PlaceholderStyle::QuestionNumbered,
                bool_as_integer: true,
                temporal_as_integer: true,
                uuid_as_bytes: true,
                decimal_as_ordered_blob: true,
                vector_as_text: false,
                json_f64_as_i64_bits: true,
                checked_udfs: true,
                pgvector: false,
                fence: " LIMIT -1 OFFSET 0",
            },
            Self::Postgres => DialectCapabilities {
                placeholder_style: PlaceholderStyle::DollarNumbered,
                bool_as_integer: false,
                temporal_as_integer: false,
                uuid_as_bytes: false,
                decimal_as_ordered_blob: false,
                vector_as_text: false,
                json_f64_as_i64_bits: false,
                checked_udfs: false,
                pgvector: false,
                fence: " OFFSET 0",
            },
            Self::PostgresPgVector => DialectCapabilities {
                placeholder_style: PlaceholderStyle::DollarNumbered,
                bool_as_integer: false,
                temporal_as_integer: false,
                uuid_as_bytes: false,
                decimal_as_ordered_blob: false,
                vector_as_text: true,
                json_f64_as_i64_bits: false,
                checked_udfs: false,
                pgvector: true,
                fence: " OFFSET 0",
            },
        }
    }

    /// Returns the parameter placeholder rendering style for this dialect.
    pub fn placeholder_style(self) -> PlaceholderStyle {
        self.capabilities().placeholder_style
    }

    /// Returns `true` if this dialect stores booleans as `0`/`1` integers.
    pub fn bool_as_integer(self) -> bool {
        self.capabilities().bool_as_integer
    }

    pub(super) fn is_sqlite(self) -> bool {
        matches!(self, Self::SqliteHeadless | Self::SqliteChecked)
    }

    pub(super) fn is_pg(self) -> bool {
        matches!(self, Self::Postgres | Self::PostgresPgVector)
    }

    /// Closes a subquery to the planner: it is neither merged into the query that reads
    /// it nor handed that query's predicates. The rows it returns are unchanged.
    pub(super) fn fence(self) -> &'static str {
        self.capabilities().fence
    }
}
