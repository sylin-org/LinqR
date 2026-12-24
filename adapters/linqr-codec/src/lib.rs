//! Give a Rust application a text query language over its own types.
//!
//! A support console can accept `tickets where open = true count`.
//! Bind [`Console`] to the caller's [`Questions`]. Parse a command, ask a
//! source and send the presented answer with [`WireFormat::write`].
//! Use [`CodecBuilder::questions`] for aliases and host extensions.
//!
//! # What can a user type?
//!
//! The built-in clauses are `where`, `orderby`, `select`, `distinct`, `skip`,
//! `take`, `page`, `cursor`, `count` and `exists`. Add a [`ClauseKind::Flag`] like `watch`,
//! a [`ClauseKind::KeywordValue`], a [`ClauseKind::KeyValue`] or a
//! [`ClauseKind::NestedQuery`]. Your application implements their meaning.
//! Use [`Codec::decode`] to consume these extensions, then call
//! [`ClauseBag::reject_unhandled`] before running the question.
//!
//! [`Codec::describe`] lists the grammar. [`Codec::encode`] formats a decoded
//! command. Parse errors include UTF-8 byte spans and spelling suggestions.
//! For repeated input, [`HotCodecCache`] caches decoded commands by entity,
//! input and epoch.

// The crate README compiles and runs with the documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

mod cache;
mod format;
mod parser;
mod tokenizer;
pub mod wire;

pub use cache::{HotCodecCache, HotCodecStats};
pub use tokenizer::{Token, tokenize};
pub use wire::WireFormat;

use linqr::entity::{ColType, Queryable, Schema};
use linqr_wire::{OfferedField, Questions, WireDelivery, WireError, WireQuery};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

/// Reserved LinqR relational grammar keywords.
///
/// Host clauses (and their aliases) may not collide with any keyword in this
/// list; collisions are rejected eagerly by [`CodecBuilder::build`].
pub const RESERVED_KEYWORDS: &[&str] = &[
    "where", "orderby", "order_by", "sortby", "sort_by", "select", "fields", "distinct", "skip",
    "offset", "take", "limit", "top", "page", "cursor", "count", "exists", "and", "or", "not", "is", "null", "asc",
    "desc",
];

/// Returns `true` if `word` matches a reserved LinqR relational keyword
/// (ASCII case-insensitive).
pub fn is_reserved_keyword(word: &str) -> bool {
    RESERVED_KEYWORDS
        .iter()
        .any(|kw| kw.eq_ignore_ascii_case(word))
}

/// Half-open UTF-8 byte offset span `[start, end)` in a decoded query string.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    /// Creates a new byte span `[start, end)`.
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    /// Merges two spans into the smallest span covering both.
    pub fn merge(self, other: Self) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }
}

/// Syntactic shape of a declarative host extension clause.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClauseKind {
    /// Boolean switch (e.g. `details`, `--details`, `changes_only`, `--dry-run`).
    Flag,
    /// Keyword followed by one value token (e.g. `as multipart/x-mixed-replace`,
    /// `every .5s`, or inline `as=image/png`).
    KeywordValue,
    /// Key-value pair (`key=value`, e.g. `width=256`, `compression=auto`;
    /// optionally also `key value` when `allow_space_sep` is enabled).
    KeyValue,
    /// Target entity plus a recursively decoded nested query
    /// (e.g. `having dependencies where target=RpcSs`).
    NestedQuery,
}

/// Declarative specification of a host extension clause registered at boot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClauseSpec {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub kind: ClauseKind,
    #[serde(default)]
    pub repeatable: bool,
    #[serde(default)]
    pub allow_space_sep: bool,
    #[serde(default)]
    pub doc: Option<String>,
    #[serde(default)]
    pub value_hint: Option<String>,
    #[serde(default)]
    pub allowed_values: Vec<String>,
}

impl ClauseSpec {
    /// Creates a new clause specification with sensible defaults for `kind`.
    pub fn new(name: impl Into<String>, kind: ClauseKind) -> Self {
        Self {
            name: name.into(),
            aliases: Vec::new(),
            kind,
            repeatable: matches!(kind, ClauseKind::NestedQuery),
            allow_space_sep: matches!(kind, ClauseKind::KeywordValue),
            doc: None,
            value_hint: None,
            allowed_values: Vec::new(),
        }
    }

    /// Adds aliases for this clause.
    pub fn with_aliases(mut self, aliases: &[&str]) -> Self {
        self.aliases = aliases.iter().map(|s| (*s).to_owned()).collect();
        self
    }

    /// Controls whether this clause may appear multiple times in a single query.
    pub fn repeatable(mut self, repeatable: bool) -> Self {
        self.repeatable = repeatable;
        self
    }

    /// Controls whether a [`ClauseKind::KeyValue`] clause also accepts `key value`
    /// whitespace separation in addition to `key=value`.
    pub fn allow_space_sep(mut self, allow: bool) -> Self {
        self.allow_space_sep = allow;
        self
    }

    /// Sets human-readable documentation exported by [`Codec::describe`].
    pub fn with_doc(mut self, doc: impl Into<String>) -> Self {
        self.doc = Some(doc.into());
        self
    }

    /// Sets a short value hint (e.g. `"duration"`, `"mime"`, `"pixels"`).
    pub fn with_value_hint(mut self, hint: impl Into<String>) -> Self {
        self.value_hint = Some(hint.into());
        self
    }

    /// Restricts accepted clause values to an explicit allowlist (matched
    /// case-insensitively and canonicalized to the declared spelling).
    pub fn with_allowed_values(mut self, values: &[&str]) -> Self {
        self.allowed_values = values.iter().map(|s| (*s).to_owned()).collect();
        self
    }
}

/// Errors reported eagerly at boot by [`CodecBuilder::build`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodecBuildError {
    /// A clause name or alias collided with a reserved LinqR relational keyword.
    ReservedKeywordCollision { clause: String, token: String },
    /// Two clauses (or two aliases) claimed the same token.
    DuplicateClause {
        token: String,
        existing: String,
        new: String,
    },
    /// Two entities (or two aliases) claimed the same token.
    DuplicateEntity {
        token: String,
        existing: String,
        new: String,
    },
    /// An entity or clause name/alias was empty or contained illegal syntax characters.
    InvalidName {
        kind: &'static str,
        name: String,
        reason: &'static str,
    },
    /// A metadata chainer (such as `.clause_doc`) referenced an unregistered clause.
    UnknownClauseRef { clause: String },
}

impl fmt::Display for CodecBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReservedKeywordCollision { clause, token } => write!(
                f,
                "host clause `{clause}` uses reserved LinqR keyword `{token}`"
            ),
            Self::DuplicateClause {
                token,
                existing,
                new,
            } => write!(
                f,
                "duplicate host clause token `{token}` (already registered on `{existing}`, conflicts with `{new}`)"
            ),
            Self::DuplicateEntity {
                token,
                existing,
                new,
            } => write!(
                f,
                "duplicate entity token `{token}` (already registered on `{existing}`, conflicts with `{new}`)"
            ),
            Self::InvalidName { kind, name, reason } => {
                write!(f, "invalid {kind} name `{name}`: {reason}")
            }
            Self::UnknownClauseRef { clause } => write!(
                f,
                "cannot attach metadata to unregistered host clause `{clause}`"
            ),
        }
    }
}

impl std::error::Error for CodecBuildError {}

/// Errors produced when decoding a query string or token slice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodecError {
    /// The command parsed but the permitted question refused it.
    Refused(WireError),
    /// The named entity is not registered in this [`Codec`].
    UnknownEntity {
        entity: String,
        suggestion: Option<String>,
        valid_entities: Vec<String>,
        span: Span,
    },
    /// A referenced column does not exist on the target entity schema.
    UnknownField {
        entity: String,
        field: String,
        suggestion: Option<String>,
        valid_fields: Vec<String>,
        span: Span,
    },
    /// An unrecognized clause keyword or bare token appeared at clause level.
    UnknownToken {
        token: String,
        suggestion: Option<String>,
        span: Span,
        hint: Option<String>,
    },
    /// Malformed syntax (unclosed quote, missing operand, invalid integer, etc.).
    Syntax {
        message: String,
        span: Span,
        hint: Option<String>,
    },
    /// A host clause value was not in its declared `allowed_values` set.
    InvalidClauseValue {
        clause: String,
        value: String,
        allowed: Vec<String>,
        span: Span,
        hint: Option<String>,
    },
    /// A relational parse encountered a clause that requires a host handler.
    UnhandledClause { clause: String, span: Span },
    /// A non-repeatable clause appeared more than once.
    DuplicateClause { clause: String, span: Span },
    /// A filter literal could not be parsed as the target column's schema type.
    InvalidLiteral {
        field: String,
        expected: String,
        raw: String,
        span: Span,
    },
    /// Filter nesting depth or total `in`-list cardinality exceeded `linqr-wire` bounds.
    Complexity { message: String },
}

impl CodecError {
    /// Returns the source byte [`Span`] associated with this error, if any.
    pub fn span(&self) -> Option<Span> {
        match self {
            Self::UnknownEntity { span, .. }
            | Self::UnknownField { span, .. }
            | Self::UnknownToken { span, .. }
            | Self::Syntax { span, .. }
            | Self::InvalidClauseValue { span, .. }
            | Self::UnhandledClause { span, .. }
            | Self::DuplicateClause { span, .. }
            | Self::InvalidLiteral { span, .. } => Some(*span),
            Self::Complexity { .. } | Self::Refused(_) => None,
        }
    }
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownEntity {
                entity,
                suggestion,
                valid_entities,
                ..
            } => {
                write!(f, "unknown entity `{entity}`")?;
                if let Some(s) = suggestion {
                    write!(f, " (did you mean `{s}`?)")?;
                }
                if !valid_entities.is_empty() {
                    write!(f, "; valid entities: {}", valid_entities.join(", "))?;
                }
                Ok(())
            }
            Self::UnknownField {
                entity,
                field,
                suggestion,
                valid_fields,
                ..
            } => {
                write!(f, "unknown field `{field}` on entity `{entity}`")?;
                if let Some(s) = suggestion {
                    write!(f, " (did you mean `{s}`?)")?;
                }
                if !valid_fields.is_empty() {
                    write!(f, "; valid fields: {}", valid_fields.join(", "))?;
                }
                Ok(())
            }
            Self::UnknownToken {
                token,
                suggestion,
                hint,
                ..
            } => {
                write!(f, "unknown clause or token `{token}`")?;
                if let Some(s) = suggestion {
                    write!(f, " (did you mean `{s}`?)")?;
                }
                if let Some(h) = hint {
                    write!(f, "; {h}")?;
                }
                Ok(())
            }
            Self::UnhandledClause { clause, .. } => write!(f, "unhandled host clause `{clause}`"),
            Self::Syntax { message, hint, .. } => {
                write!(f, "syntax error: {message}")?;
                if let Some(h) = hint {
                    write!(f, " ({h})")?;
                }
                Ok(())
            }
            Self::InvalidClauseValue {
                clause,
                value,
                allowed,
                hint,
                ..
            } => {
                write!(
                    f,
                    "invalid value `{value}` for clause `{clause}`; allowed values: {}",
                    allowed.join(", ")
                )?;
                if let Some(h) = hint {
                    write!(f, " ({h})")?;
                }
                Ok(())
            }
            Self::DuplicateClause { clause, .. } => {
                write!(f, "duplicate clause `{clause}`")
            }
            Self::InvalidLiteral {
                field,
                expected,
                raw,
                ..
            } => write!(
                f,
                "invalid literal `{raw}` for field `{field}` (expected {expected})"
            ),
            // The host can inspect the typed refusal. Keep grant internals
            // and unavailable key names out of console diagnostics.
            Self::Refused(WireError::AccessDenied(_)) => f.write_str("field use denied"),
            Self::Refused(WireError::MissingKeyColumn { .. }) => f.write_str("a complete visible key is required"),
            Self::Refused(err) => err.fmt(f),
            Self::Complexity { message } => write!(f, "query complexity limit exceeded: {message}"),
        }
    }
}

impl std::error::Error for CodecError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refused(err) => Some(err),
            _ => None,
        }
    }
}

/// A recursively decoded nested host clause (e.g. `having dependencies where target=RpcSs`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NestedClause {
    /// Canonical host clause name (e.g. `"having"`).
    pub keyword: String,
    /// Canonical target entity name (e.g. `"dependencies"`).
    pub target: String,
    /// Recursively decoded nested query targeting `target`.
    pub query: Box<DecodedQuery>,
}

/// Decoded host extension clauses attached to a [`DecodedQuery`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ClauseBag {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub flags: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub nested: BTreeMap<String, Vec<NestedClause>>,
}

impl ClauseBag {
    /// Returns `true` if the canonical flag clause `name` was present.
    pub fn has_flag(&self, name: &str) -> bool {
        self.flags.contains(name)
    }

    /// Returns the first value of a `KeywordValue` or `KeyValue` clause.
    pub fn value(&self, name: &str) -> Option<&str> {
        self.values
            .get(name)
            .and_then(|vals| vals.first())
            .map(String::as_str)
    }

    /// Returns all values recorded for a `KeywordValue` or `KeyValue` clause.
    pub fn values(&self, name: &str) -> &[String] {
        self.values.get(name).map_or(&[], Vec::as_slice)
    }

    /// Returns the first nested clause recorded for `name`.
    pub fn nested(&self, name: &str) -> Option<&NestedClause> {
        self.nested.get(name).and_then(|vals| vals.first())
    }

    /// Returns all nested clauses recorded for `name`.
    pub fn nested_all(&self, name: &str) -> &[NestedClause] {
        self.nested.get(name).map_or(&[], Vec::as_slice)
    }

    /// Returns `true` if no host clauses were decoded.
    pub fn is_empty(&self) -> bool {
        self.flags.is_empty() && self.values.is_empty() && self.nested.is_empty()
    }

    /// Returns sorted canonical names of any decoded host clauses not listed in `handled`.
    ///
    /// Embedding hosts can call this (or [`ClauseBag::reject_unhandled`]) to guarantee that no
    /// caller-supplied host clause is silently dropped.
    pub fn unconsumed(&self, handled: &[&str]) -> Vec<String> {
        let mut extra = BTreeSet::new();
        for name in self
            .flags
            .iter()
            .chain(self.values.keys())
            .chain(self.nested.keys())
        {
            if !handled.iter().any(|h| *h == name) {
                extra.insert(name.clone());
            }
        }
        extra.into_iter().collect()
    }

    /// Returns `Err(clause_name)` with the first decoded host clause not listed in `handled`.
    pub fn reject_unhandled(&self, handled: &[&str]) -> Result<(), String> {
        match self.unconsumed(handled).into_iter().next() {
            Some(name) => Err(name),
            None => Ok(()),
        }
    }
}

/// Output of decoding a query string or CLI token slice via [`Codec`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DecodedQuery {
    /// Canonical registered entity name.
    pub entity: String,
    /// Genuine [`linqr_wire::WireQuery`] ready for execution against any `LinqSource` + `Permit`.
    pub query: WireQuery,
    /// Decoded declarative host extension clauses.
    #[serde(default, skip_serializing_if = "ClauseBag::is_empty")]
    pub clauses: ClauseBag,
}

/// Self-describing column entry inside [`EntityDescriptor`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnDescriptor {
    /// Supported uses in this catalog. The compiler enforces the current grant.
    pub usages: Vec<String>,
    pub name: String,
    pub ty: String,
    pub nullable: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<String>,
}

/// Self-describing entity entry inside [`CodecDescriptor`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityDescriptor {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    pub columns: Vec<ColumnDescriptor>,
}

/// Self-describing host clause entry inside [`CodecDescriptor`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClauseDescriptor {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    pub kind: ClauseKind,
    pub repeatable: bool,
    pub allow_space_sep: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_values: Vec<String>,
}

/// Serializable manifest describing the entire loaded query dialect.
///
/// Exported by [`Codec::describe`] for CLI `--help`, Web UI autocomplete, and
/// MCP prompt generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodecDescriptor {
    pub entities: Vec<EntityDescriptor>,
    pub clauses: Vec<ClauseDescriptor>,
    pub relational_keywords: Vec<String>,
}

pub(crate) struct ColumnEntry {
    pub(crate) canonical: String,
    pub(crate) field: OfferedField,
}

pub(crate) struct EntityEntry {
    delivery: Option<WireDelivery>,
    pub(crate) name: String,
    pub(crate) aliases: Vec<String>,
    pub(crate) schema: &'static Schema,
    pub(crate) column_index: HashMap<String, usize>,
    pub(crate) columns: Vec<ColumnEntry>,
}

impl EntityEntry {
    pub(crate) fn lookup_column(&self, field: &str) -> Option<&ColumnEntry> {
        self.column_index
            .get(&field.to_ascii_lowercase())
            .map(|&idx| &self.columns[idx])
    }

    fn valid_field_names(&self, allows: fn(&OfferedField) -> bool) -> Vec<String> {
        self.columns.iter().filter(|c| allows(&c.field)).map(|c| c.canonical.clone()).collect()
    }

    fn offers(&self, word: &str) -> bool {
        match self.delivery {
            None => true,
            Some(WireDelivery::KeyedSnapshot) if self.columns.is_empty() => false,
            Some(delivery) => match parser::relational_clause(word).unwrap_or(word) {
                "where" | "and" | "or" | "not" | "is" | "null" => self.columns.iter().any(|c| c.field.filter),
                "select" => self.columns.iter().any(|c| c.field.project),
                "orderby" | "asc" | "desc" => self.columns.iter().any(|c| c.field.sort),
                _ => delivery == WireDelivery::Answer,
            },
        }
    }
}

enum ClauseMetaPatch {
    Doc(String),
    ValueHint(String),
    AllowedValues(Vec<String>),
    Repeatable(bool),
    AllowSpaceSep(bool),
}

/// Boot-time builder for an immutable [`Codec`].
#[derive(Default)]
pub struct CodecBuilder {
    entities: Vec<EntityEntry>,
    clauses: Vec<ClauseSpec>,
    patches: Vec<(String, ClauseMetaPatch)>,
}

impl CodecBuilder {
    /// Creates an empty [`CodecBuilder`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a `#[derive(Queryable)]` entity under `name`.
    pub fn entity<T: Queryable>(self, name: &str) -> Self {
        self.schema(name, T::schema())
    }

    /// Registers a `#[derive(Queryable)]` entity under `name` with optional `aliases`.
    pub fn entity_with_aliases<T: Queryable>(self, name: &str, aliases: &[&str]) -> Self {
        self.schema_with_aliases(name, aliases, T::schema())
    }

    /// Registers an entity schema dynamically under `name`.
    pub fn schema(self, name: &str, schema: &'static Schema) -> Self {
        self.schema_with_aliases(name, &[], schema)
    }

    /// Registers an entity schema dynamically under `name` with optional `aliases`.
    pub fn schema_with_aliases(
        self,
        name: &str,
        aliases: &[&str],
        schema: &'static Schema,
    ) -> Self {
        self.register(name, aliases, schema, None, schema.columns.iter().map(|column| OfferedField {
            column, filter: true, sort: true, project: true,
        }))
    }

    /// Index the permitted fields for a host dialect or a multi-entity catalog.
    /// The host handles its extensions and compiles under the same authority.
    pub fn questions<Q: Questions>(self, name: &str, aliases: &[&str], questions: &Q) -> Self {
        self.register(name, aliases, Q::Entity::schema(), Some(Q::DELIVERY), questions.fields())
    }

    fn register(
        mut self,
        name: &str,
        aliases: &[&str],
        schema: &'static Schema,
        delivery: Option<WireDelivery>,
        fields: impl Iterator<Item = OfferedField>,
    ) -> Self {
        let mut column_index = HashMap::new();
        let columns = fields.enumerate().map(|(i, field)| {
            let canonical = field.column.path.join(".");
            column_index.insert(canonical.to_ascii_lowercase(), i);
            ColumnEntry { canonical, field }
        }).collect();
        self.entities.push(EntityEntry {
            name: name.to_owned(),
            aliases: aliases.iter().map(|s| (*s).to_owned()).collect(),
            schema, delivery, column_index, columns,
        });
        self
    }

    /// Registers a boolean [`ClauseKind::Flag`] host clause.
    pub fn flag(mut self, name: &str, aliases: &[&str]) -> Self {
        self.clauses
            .push(ClauseSpec::new(name, ClauseKind::Flag).with_aliases(aliases));
        self
    }

    /// Registers a [`ClauseKind::KeywordValue`] host clause (`keyword value` or `keyword=value`).
    pub fn keyword(mut self, name: &str, aliases: &[&str]) -> Self {
        self.clauses
            .push(ClauseSpec::new(name, ClauseKind::KeywordValue).with_aliases(aliases));
        self
    }

    /// Registers a [`ClauseKind::KeyValue`] host clause (`key=value`).
    pub fn kv(mut self, name: &str, aliases: &[&str]) -> Self {
        self.clauses
            .push(ClauseSpec::new(name, ClauseKind::KeyValue).with_aliases(aliases));
        self
    }

    /// Registers a [`ClauseKind::NestedQuery`] host clause (`keyword <target> <nested query>`).
    pub fn nested_query(mut self, name: &str, aliases: &[&str]) -> Self {
        self.clauses
            .push(ClauseSpec::new(name, ClauseKind::NestedQuery).with_aliases(aliases));
        self
    }

    /// Registers a full [`ClauseSpec`] directly.
    pub fn clause(mut self, spec: ClauseSpec) -> Self {
        self.clauses.push(spec);
        self
    }

    /// Attaches documentation text to a registered clause.
    pub fn clause_doc(mut self, name: &str, doc: &str) -> Self {
        self.patches
            .push((name.to_owned(), ClauseMetaPatch::Doc(doc.to_owned())));
        self
    }

    /// Attaches a value hint (e.g. `"duration"`, `"mime"`) to a registered clause.
    pub fn clause_value_hint(mut self, name: &str, hint: &str) -> Self {
        self.patches
            .push((name.to_owned(), ClauseMetaPatch::ValueHint(hint.to_owned())));
        self
    }

    /// Restricts a registered clause to an allowlist of values (case-insensitive).
    pub fn clause_values(mut self, name: &str, values: &[&str]) -> Self {
        self.patches.push((
            name.to_owned(),
            ClauseMetaPatch::AllowedValues(values.iter().map(|s| (*s).to_owned()).collect()),
        ));
        self
    }

    /// Configures whether a registered clause may appear multiple times in one query.
    pub fn clause_repeatable(mut self, name: &str, repeatable: bool) -> Self {
        self.patches
            .push((name.to_owned(), ClauseMetaPatch::Repeatable(repeatable)));
        self
    }

    /// Configures whether a registered `KeyValue` clause also accepts `key value` syntax.
    pub fn clause_allow_space_sep(mut self, name: &str, allow: bool) -> Self {
        self.patches
            .push((name.to_owned(), ClauseMetaPatch::AllowSpaceSep(allow)));
        self
    }

    /// Validates all registered entities and clauses and freezes an immutable,
    /// O(1)-indexed [`Codec`].
    pub fn build(self) -> Result<Codec, CodecBuildError> {
        let entities = self.entities;
        let mut entity_index: HashMap<String, usize> = HashMap::new();

        for (idx, pending) in entities.iter().enumerate() {
            validate_token_name("entity", &pending.name)?;

            let mut all_tokens = Vec::with_capacity(1 + pending.aliases.len());
            all_tokens.push(pending.name.as_str());
            for alias in &pending.aliases {
                validate_token_name("entity alias", alias)?;
                all_tokens.push(alias.as_str());
            }

            for raw_tok in all_tokens {
                let key = raw_tok.to_ascii_lowercase();
                if let Some(&existing_idx) = entity_index.get(&key) {
                    return Err(CodecBuildError::DuplicateEntity {
                        token: raw_tok.to_owned(),
                        existing: entities[existing_idx].name.clone(),
                        new: pending.name.clone(),
                    });
                }
                entity_index.insert(key, idx);
            }
        }

        // 2. Validate and index clauses.
        let mut clauses = self.clauses;
        let mut clause_index: HashMap<String, usize> = HashMap::new();

        for (idx, spec) in clauses.iter().enumerate() {
            validate_token_name("clause", &spec.name)?;
            let mut tokens = Vec::with_capacity(1 + spec.aliases.len());
            tokens.push(spec.name.as_str());
            for alias in &spec.aliases {
                validate_token_name("clause alias", alias)?;
                tokens.push(alias.as_str());
            }

            for raw_tok in tokens {
                if is_reserved_keyword(raw_tok) {
                    return Err(CodecBuildError::ReservedKeywordCollision {
                        clause: spec.name.clone(),
                        token: raw_tok.to_owned(),
                    });
                }
                let key = raw_tok.to_ascii_lowercase();
                if let Some(&existing_idx) = clause_index.get(&key) {
                    return Err(CodecBuildError::DuplicateClause {
                        token: raw_tok.to_owned(),
                        existing: clauses[existing_idx].name.clone(),
                        new: spec.name.clone(),
                    });
                }
                clause_index.insert(key, idx);
            }
        }

        // 3. Apply metadata patches.
        for (target, patch) in self.patches {
            let key = target.to_ascii_lowercase();
            let Some(&idx) = clause_index.get(&key) else {
                return Err(CodecBuildError::UnknownClauseRef { clause: target });
            };
            let spec = &mut clauses[idx];
            match patch {
                ClauseMetaPatch::Doc(doc) => spec.doc = Some(doc),
                ClauseMetaPatch::ValueHint(hint) => spec.value_hint = Some(hint),
                ClauseMetaPatch::AllowedValues(vals) => spec.allowed_values = vals,
                ClauseMetaPatch::Repeatable(rep) => spec.repeatable = rep,
                ClauseMetaPatch::AllowSpaceSep(allow) => spec.allow_space_sep = allow,
            }
        }

        Ok(Codec {
            entities,
            entity_index,
            clauses,
            clause_index,
        })
    }
}

fn validate_token_name(kind: &'static str, name: &str) -> Result<(), CodecBuildError> {
    if name.is_empty() {
        return Err(CodecBuildError::InvalidName {
            kind,
            name: String::new(),
            reason: "name cannot be empty",
        });
    }
    if name
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '=' | '(' | ')' | ',' | '"' | '\''))
    {
        return Err(CodecBuildError::InvalidName {
            kind,
            name: name.to_owned(),
            reason: "name cannot contain whitespace, quotes, `=`, `,`, or parentheses",
        });
    }
    Ok(())
}

/// A single permitted command language. The catalog is built once and
/// borrowed authority compiles each command before it reaches the source.
/// Rebuild it when the audience or available fields change.
pub struct Console<'a, Q> {
    questions: &'a Q,
    codec: Codec,
}

impl<'a, Q: Questions> Console<'a, Q> {
    pub fn new(name: &str, questions: &'a Q) -> Result<Self, CodecBuildError> {
        let codec = Codec::builder().questions(name, &[], questions).build()?;
        Ok(Self { questions, codec })
    }

    pub fn describe(&self) -> CodecDescriptor {
        self.codec.describe()
    }

    /// Parse a full command, including the registered entity name.
    pub fn parse(&self, text: &str) -> Result<Q::Question, CodecError> {
        self.questions.compile(&self.codec.parse(text)?.query).map_err(CodecError::Refused)
    }

    /// Parse a CLI command without joining or re-tokenizing arguments.
    pub fn parse_tokens(&self, tokens: &[String]) -> Result<Q::Question, CodecError> {
        self.questions.compile(&self.codec.parse_tokens(tokens)?.query).map_err(CodecError::Refused)
    }
}

/// Immutable, thread-safe (`Send + Sync`) query codec and dialect bootloader.
///
/// Construct once at startup with [`Codec::builder`], optionally wrap in
/// [`HotCodecCache`], and share across threads via `Arc<Codec>`.
pub struct Codec {
    pub(crate) entities: Vec<EntityEntry>,
    pub(crate) entity_index: HashMap<String, usize>,
    pub(crate) clauses: Vec<ClauseSpec>,
    pub(crate) clause_index: HashMap<String, usize>,
}

impl fmt::Debug for Codec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Codec")
            .field("entities", &self.entities.len())
            .field("clauses", &self.clauses.len())
            .finish()
    }
}

impl Codec {
    /// Starts a new [`CodecBuilder`].
    pub fn builder() -> CodecBuilder {
        CodecBuilder::new()
    }

    /// Decodes a query string targeting a known `entity` name or alias.
    pub fn decode_for(&self, entity: &str, input: &str) -> Result<DecodedQuery, CodecError> {
        let entry = self.resolve_entity_entry(entity, Span::new(0, 0))?;
        self.decode_entry(entry, input)
    }

    fn decode_entry(&self, entry: &EntityEntry, input: &str) -> Result<DecodedQuery, CodecError> {
        let tokens = tokenizer::tokenize(input)?;
        parser::parse_query(self, entry, &tokens)
    }

    /// Decodes a pre-tokenized CLI argument slice targeting a known `entity` name or alias.
    pub fn decode_tokens_for(
        &self,
        entity: &str,
        tokens: &[String],
    ) -> Result<DecodedQuery, CodecError> {
        let entry = self.resolve_entity_entry(entity, Span::new(0, 0))?;
        let lexed = tokenizer::from_argv(tokens);
        parser::parse_query(self, entry, &lexed)
    }

    /// Parse a relational command. Registered host extensions require an
    /// explicit host handler and cannot silently disappear into a question.
    pub fn parse(&self, input: &str) -> Result<DecodedQuery, CodecError> {
        let command = self.decode(input)?;
        command.require_relational(input.len())?;
        Ok(command)
    }

    /// Parse a relational command for a known entity or alias.
    pub fn parse_for(&self, entity: &str, input: &str) -> Result<DecodedQuery, CodecError> {
        let command = self.decode_for(entity, input)?;
        command.require_relational(input.len())?;
        Ok(command)
    }

    /// Parse a relational command including the entity from CLI arguments.
    pub fn parse_tokens(&self, tokens: &[String]) -> Result<DecodedQuery, CodecError> {
        let command = self.decode_tokens(tokens)?;
        command.require_relational(argv_len(tokens))?;
        Ok(command)
    }

    /// Parse relational CLI arguments for a known entity or alias.
    pub fn parse_tokens_for(
        &self,
        entity: &str,
        tokens: &[String],
    ) -> Result<DecodedQuery, CodecError> {
        let command = self.decode_tokens_for(entity, tokens)?;
        command.require_relational(argv_len(tokens))?;
        Ok(command)
    }

    /// Decodes a full command string where the first token names a registered
    /// entity (or alias) and the remaining tokens are relational and host clauses.
    pub fn decode(&self, input: &str) -> Result<DecodedQuery, CodecError> {
        let tokens = tokenizer::tokenize(input)?;
        let Some((first, rest)) = tokens.split_first() else {
            return Err(CodecError::Syntax {
                message: "expected an entity name".into(),
                span: Span::new(0, input.len()),
                hint: self.valid_entities_hint(),
            });
        };
        let entry = self.resolve_entity_entry(&first.text, first.span)?;
        parser::parse_query(self, entry, rest)
    }

    /// Decodes a pre-tokenized CLI command slice where the first token names a
    /// registered entity (or alias).
    pub fn decode_tokens(&self, tokens: &[String]) -> Result<DecodedQuery, CodecError> {
        let lexed = tokenizer::from_argv(tokens);
        let Some((first, rest)) = lexed.split_first() else {
            return Err(CodecError::Syntax {
                message: "expected an entity name".into(),
                span: Span::new(0, 0),
                hint: self.valid_entities_hint(),
            });
        };
        let entry = self.resolve_entity_entry(&first.text, first.span)?;
        parser::parse_query(self, entry, rest)
    }

    /// Encodes a [`DecodedQuery`] back into canonical round-trippable text,
    /// prefixed with its entity name.
    pub fn encode(&self, decoded: &DecodedQuery) -> String {
        format::encode_full(self, decoded)
    }

    /// Encodes only the relational and host clauses of a [`DecodedQuery`] into
    /// canonical round-trippable text (without the leading entity name).
    pub fn encode_clauses(&self, decoded: &DecodedQuery) -> String {
        format::encode_clauses(self, decoded)
    }

    /// Generates a `syntax = "proto3";` schema document for `entity` (canonical
    /// name or alias) when every field is visible, with an optional `package`.
    pub fn proto_schema(&self, entity: &str, package: Option<&str>) -> Option<String> {
        self.schema(entity)
            .map(|schema| wire::protobuf::schema_to_proto3(schema, package))
    }

    /// Exports a serializable, self-describing manifest of all registered
    /// entities, schemas, host clauses, and reserved LinqR keywords.
    pub fn describe(&self) -> CodecDescriptor {
        let entities = self
            .entities
            .iter()
            .map(|e| EntityDescriptor {
                name: e.name.clone(),
                aliases: e.aliases.clone(),
                columns: e
                    .columns
                    .iter()
                    .map(|c| ColumnDescriptor {
                        name: c.canonical.clone(),
                        usages: c.field.usages().into_iter().map(String::from).collect(),
                        ty: col_type_label(c.field.column.ty),
                        nullable: c.field.column.nullable,
                        variants: c
                            .field.column
                            .variants
                            .unwrap_or(&[])
                            .iter()
                            .map(|v| (*v).to_owned())
                            .collect(),
                    })
                    .collect(),
            })
            .collect();

        let clauses = self
            .clauses
            .iter()
            .map(|c| ClauseDescriptor {
                name: c.name.clone(),
                aliases: c.aliases.clone(),
                kind: c.kind,
                repeatable: c.repeatable,
                allow_space_sep: c.allow_space_sep,
                doc: c.doc.clone(),
                value_hint: c.value_hint.clone(),
                allowed_values: c.allowed_values.clone(),
            })
            .collect();

        CodecDescriptor {
            entities,
            clauses,
            relational_keywords: RESERVED_KEYWORDS
                .iter()
                .filter(|kw| self.entities.is_empty() || self.entities.iter().any(|e| e.offers(kw)))
                .map(|kw| (*kw).to_owned())
                .collect(),
        }
    }

    /// Returns the static LinqR [`Schema`] only when every field is projectable.
    /// For partial schemas use [`Self::describe`].
    pub fn schema(&self, entity: &str) -> Option<&'static Schema> {
        self.entity_index
            .get(&entity.to_ascii_lowercase())
            .map(|&idx| &self.entities[idx])
            .filter(|e| e.columns.len() == e.schema.columns.len() && e.columns.iter().all(|c| c.field.project))
            .map(|e| e.schema)
    }

    /// Resolves an entity name or alias to its canonical registered name.
    pub fn resolve_entity(&self, name: &str) -> Option<&str> {
        self.entity_index
            .get(&name.to_ascii_lowercase())
            .map(|&idx| self.entities[idx].name.as_str())
    }

    /// Returns the number of registered entities.
    pub fn entity_count(&self) -> usize {
        self.entities.len()
    }

    /// Returns the number of registered host clauses.
    pub fn clause_count(&self) -> usize {
        self.clauses.len()
    }

    pub(crate) fn resolve_entity_entry(
        &self,
        name: &str,
        span: Span,
    ) -> Result<&EntityEntry, CodecError> {
        if let Some(&idx) = self.entity_index.get(&name.to_ascii_lowercase()) {
            return Ok(&self.entities[idx]);
        }
        let valid_entities: Vec<String> = self.entities.iter().map(|e| e.name.clone()).collect();
        let all_candidates = self.entities.iter().flat_map(|e| {
            std::iter::once(e.name.as_str()).chain(e.aliases.iter().map(String::as_str))
        });
        let suggestion = closest_match(name, all_candidates).map(|matched| {
            self.resolve_entity(&matched)
                .map(str::to_owned)
                .unwrap_or(matched)
        });
        Err(CodecError::UnknownEntity {
            entity: name.to_owned(),
            suggestion,
            valid_entities,
            span,
        })
    }

    pub(crate) fn lookup_clause(&self, name: &str) -> Option<&ClauseSpec> {
        self.clause_index
            .get(&name.to_ascii_lowercase())
            .map(|&idx| &self.clauses[idx])
    }

    fn valid_entities_hint(&self) -> Option<String> {
        if self.entities.is_empty() {
            None
        } else {
            let names: Vec<&str> = self.entities.iter().map(|e| e.name.as_str()).collect();
            Some(format!("registered entities: {}", names.join(", ")))
        }
    }
}

fn col_type_label(ty: ColType) -> String {
    match ty {
        ColType::I64 => "i64".into(),
        ColType::U64 => "u64".into(),
        ColType::F64 => "f64".into(),
        ColType::Bool => "bool".into(),
        ColType::Text => "text".into(),
        ColType::Bytes => "bytes".into(),
        ColType::Date => "date".into(),
        ColType::Timestamp => "timestamp".into(),
        ColType::Uuid => "uuid".into(),
        ColType::Decimal => "decimal".into(),
        ColType::Vector(dim) => format!("vector({dim})"),
        ColType::Sym => "enum".into(),
        other => format!("{other:?}").to_ascii_lowercase(),
    }
}

/// Computes ASCII case-insensitive Levenshtein edit distance between `a` and `b`.
pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    let a_bytes: Vec<u8> = a.bytes().map(|c| c.to_ascii_lowercase()).collect();
    let b_bytes: Vec<u8> = b.bytes().map(|c| c.to_ascii_lowercase()).collect();
    let m = a_bytes.len();
    let n = b_bytes.len();
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];
    for i in 1..=m {
        curr[0] = i;
        for j in 1..=n {
            let cost = usize::from(a_bytes[i - 1] != b_bytes[j - 1]);
            curr[j] = (prev[j] + 1)
                .min(curr[j - 1] + 1)
                .min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[n]
}

/// Returns the closest candidate within a conservative typo distance threshold.
pub(crate) fn closest_match<'a>(
    needle: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    if needle.is_empty() {
        return None;
    }
    let max_dist = (needle.len() / 2).clamp(1, 3);
    let mut best: Option<(&'a str, usize)> = None;
    for cand in candidates {
        let dist = edit_distance(needle, cand);
        if dist <= max_dist && best.is_none_or(|(_, best_d)| dist < best_d) {
            best = Some((cand, dist));
        }
    }
    best.map(|(c, _)| c.to_owned())
}

fn argv_len(tokens: &[String]) -> usize {
    tokens.iter().map(String::len).sum::<usize>() + tokens.len().saturating_sub(1)
}

impl DecodedQuery {
    fn require_relational(&self, len: usize) -> Result<(), CodecError> {
        self.clauses.reject_unhandled(&[]).map_err(|clause| CodecError::UnhandledClause {
            clause,
            span: Span::new(0, len),
        })
    }
}
