use super::*;

/// The owner of the notes the document compiler reads from a schema.
pub const OWNER: &str = "document";

/// Name prefix of temporary sort-key fields added before `$sort` and removed with `$unset`.
pub const SORT_FIELD_PREFIX: &str = "__linqr_s";

/// The collection an entity is stored in: the `collection` note under `"document"`,
/// falling back to the `table` note under `"relational"`, or the type name in snake case
/// with a plain English plural (`user_accounts` for `UserAccount`).
pub fn collection_name(schema: &Schema) -> String {
    if let Some(name) = schema
        .note(OWNER, "collection")
        .or_else(|| schema.note("relational", "table"))
    {
        return name.to_owned();
    }
    crate::default_plural_name(schema.entity)
}

/// Dialect capabilities for document pipeline compilation.
///
/// Allows each document adapter (`linqr-jsondoc`, `linqr-mongodb`) to declare its
/// native capabilities upfront so [`DocumentCompiler`] emits the exact target
/// pipeline in a single pass with zero post-compilation AST rewriting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocDialect {
    /// Engine supports exact fixed-point decimal division (`$exactDecimalDiv`).
    pub exact_decimal_div: bool,
    /// Engine supports native exact fixed-point decimal multiplication (`$exactDecimalMul`);
    /// when `false`, multiplication lowers to checked Decimal128 aggregation operators.
    pub native_exact_decimal_mul: bool,
    /// Engine's `$toLower` / `$toUpper` perform full-Unicode case folding.
    pub unicode_case_fold: bool,
    /// Engine orders binary byte strings lexicographically byte-by-byte.
    pub bytes_order: bool,
    /// Engine evaluates `ExprNode::VectorDistance` operators (`$vecL2`, `$vecCosine`, `$vecInner`).
    pub vector_distance: bool,
    /// Engine stores timestamps as microsecond 64-bit integers (`linqr-jsondoc`) rather than
    /// millisecond BSON `DateTime` values (`linqr-mongodb`).
    pub sub_ms_timestamps: bool,
}

impl DocDialect {
    /// Full-capability in-process document interpreter (`linqr-jsondoc`).
    pub const JSONDOC: Self = Self {
        exact_decimal_div: true,
        native_exact_decimal_mul: true,
        unicode_case_fold: true,
        bytes_order: true,
        vector_distance: true,
        sub_ms_timestamps: true,
    };

    /// MongoDB server aggregation pipeline dialect (`linqr-mongodb`).
    pub const MONGODB: Self = Self {
        exact_decimal_div: false,
        native_exact_decimal_mul: false,
        unicode_case_fold: false,
        bytes_order: false,
        vector_distance: false,
        sub_ms_timestamps: false,
    };
}

/// Engine-agnostic document value AST holding operators, dotted paths, and structural constants,
/// with holes for runtime query parameters ([`DocVal::Param`], [`DocVal::PrefixRegex`],
/// [`DocVal::SuffixRegex`]) and foreign collection names ([`DocVal::Relation`]). Never holds
/// a runtime [`Scalar`] value or collection name string.
#[derive(Clone, Debug, PartialEq)]
pub enum DocVal {
    /// Document `null` literal.
    Null,
    /// Document boolean literal.
    Bool(bool),
    /// Signed 32-bit integer literal.
    I32(i32),
    /// Signed 64-bit integer literal.
    I64(i64),
    /// 64-bit floating-point literal.
    F64(f64),
    /// UTF-8 string literal (or field path / operator name).
    Str(String),
    /// Ordered key-value document object.
    Doc(Vec<(Cow<'static, str>, DocVal)>),
    /// Ordered array of document values.
    Arr(Vec<DocVal>),
    /// Runtime query parameter hole (bound from `&[Scalar]` at execution time).
    Param(ParamId),
    /// String parameter bound as an anchored, PCRE-escaped prefix regex (`^prefix`).
    PrefixRegex(ParamId),
    /// String parameter bound as an anchored, PCRE-escaped suffix regex (`suffix\z`).
    SuffixRegex(ParamId),
    /// Foreign relation name hole for `$lookup.from` (bound from `&[&str]` / relation slice).
    Relation(RelationSlot),
}

pub(crate) fn d<const N: usize>(pairs: [(&'static str, DocVal); N]) -> DocVal {
    DocVal::Doc(
        pairs
            .into_iter()
            .map(|(k, v)| (Cow::Borrowed(k), v))
            .collect(),
    )
}
pub(crate) fn arr<const N: usize>(items: [DocVal; N]) -> DocVal {
    DocVal::Arr(items.into())
}
pub(crate) fn lit_bool(b: bool) -> DocVal {
    DocVal::Bool(b)
}
pub(crate) fn lit_i32(n: i32) -> DocVal {
    DocVal::I32(n)
}
pub(crate) fn lit_i64(n: i64) -> DocVal {
    DocVal::I64(n)
}
pub(crate) fn lit_f64(x: f64) -> DocVal {
    DocVal::F64(x)
}
pub(crate) fn lit_str(s: impl Into<String>) -> DocVal {
    DocVal::Str(s.into())
}
pub(crate) fn null() -> DocVal {
    DocVal::Null
}
/// `x` is neither null nor missing.
pub(crate) fn present(x: DocVal) -> DocVal {
    d([("$gt", arr([x, null()]))])
}

/// Why `DocumentCompiler` declined a template shape.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DocShapeRefusal {
    /// Document pipeline dialect does not translate the named operator.
    Operator(&'static str),
    /// Document equijoin does not support joining on this column type.
    UnsupportedJoinKey(ColType),
}

impl fmt::Display for DocShapeRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DocShapeRefusal::Operator(what) => {
                write!(f, "document pipeline does not translate `{what}`")
            }
            DocShapeRefusal::UnsupportedJoinKey(ty) => {
                write!(f, "document equijoin does not support key type `{ty:?}`")
            }
        }
    }
}
impl std::error::Error for DocShapeRefusal {}

/// Value-free, collection-name-free compiled document aggregation pipeline.
#[derive(Clone, Debug, PartialEq)]
pub struct DocPipeline {
    /// Ordered aggregation pipeline stage documents.
    pub stages: Vec<DocVal>,
    /// Result contract emitted alongside the stages. Consumers never infer it from operator names.
    pub result: DocumentResult,
    /// Output types in slot order.
    pub outputs: Vec<ValueType>,
    /// Non-`None` when the pipeline relies on byte-wise ordering of `ValueKind::Bytes` (supported
    /// by `linqr-jsondoc`, refused by engines such as MongoDB that order binary by length first).
    pub bytes_order_op: Option<&'static str>,
    /// Number of `RelationSlot`s referenced (`>= 1`).
    pub relation_slots: usize,
}

/// The shape of one execution. Aggregate defaults apply only to empty aggregate results.
#[derive(Clone, Debug, PartialEq)]
pub enum DocumentResult {
    /// Whole entity documents decoded via entity column mapping.
    Documents,
    /// Projected documents carrying ordered fields `c0`, `c1`, ...
    Projected,
    /// Single aggregate summary document with default scalar values when the input is empty.
    Aggregate(Vec<Scalar>),
    /// Count summary document.
    Count,
    /// Existence probe returning zero or one document.
    Exists,
}

impl DocPipeline {
    /// Decode the result contract once per batch. Native adapters own field
    /// access and value conversion. Empty aggregate defaults are already scalars.
    pub fn decode_rows<D>(
        &self,
        docs: Vec<D>,
        document: impl FnMut(D) -> Result<Vec<Scalar>, crate::StorageError>,
        mut field: impl FnMut(&mut D, &str, ValueType) -> Result<Scalar, crate::StorageError>,
        count: impl FnOnce(&[D]) -> Result<usize, crate::StorageError>,
    ) -> Result<Vec<Vec<Scalar>>, crate::StorageError> {
        match &self.result {
            DocumentResult::Count => Ok(vec![vec![Scalar::U64(count(&docs)? as u64)]]),
            DocumentResult::Exists => Ok(vec![vec![Scalar::Bool(!docs.is_empty())]]),
            DocumentResult::Documents => docs.into_iter().map(document).collect(),
            DocumentResult::Aggregate(defaults) if docs.is_empty() => Ok(vec![defaults.clone()]),
            DocumentResult::Aggregate(_) if docs.len() != 1 => Err(crate::StorageError::engine(
                "expected one aggregate document",
            )),
            DocumentResult::Projected | DocumentResult::Aggregate(_) => {
                let columns: Vec<_> = self.columns().collect();
                docs.into_iter()
                    .map(|mut doc| {
                        columns
                            .iter()
                            .map(|(key, ty)| field(&mut doc, key, *ty))
                            .collect()
                    })
                    .collect()
            }
        }
    }

    /// Both JSON and BSON expose projected fields under the same ordered names.
    pub fn columns(&self) -> impl Iterator<Item = (String, ValueType)> + '_ {
        self.outputs
            .iter()
            .enumerate()
            .map(|(i, ty)| (format!("c{i}"), *ty))
    }
}

fn push_escaped_pcre(out: &mut String, raw: &str) {
    for ch in raw.chars() {
        if matches!(
            ch,
            '\\' | '^'
                | '$'
                | '.'
                | '|'
                | '?'
                | '*'
                | '+'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '-'
                | '#'
                | '/'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
}

/// Escapes every character that is special in a PCRE pattern and anchors with `^`.
pub fn escape_regex_prefix(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    out.push('^');
    push_escaped_pcre(&mut out, raw);
    out
}

/// Escapes every character that is special in a PCRE pattern and anchors at the absolute end with `\z`.
pub fn escape_regex_suffix(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    push_escaped_pcre(&mut out, raw);
    out.push_str("\\z");
    out
}
