//! Recursive-descent parser compiling shell-tokenized LinqR + host dialect
//! queries into [`DecodedQuery`] and genuine [`linqr_wire::WireQuery`].

use crate::tokenizer::Token;
use crate::{
    Clause, ClauseBag, ClauseKind, Codec, CodecError, ColumnEntry, DecodedQuery, EntityEntry,
    NestedClause, RESERVED_KEYWORDS, Span, closest_match,
};
use linqr::entity::{ColType, ScalarDomain};
use linqr_wire::{
    MAX_FILTER_DEPTH, MAX_IN_VALUES, WireFilter, WireOp, WireQuery, WireSort, WireSortDir,
    WireTerminal,
};
use serde_json::{Number, Value};
use std::borrow::Cow;
use std::collections::HashSet;

mod clauses;
mod expr;
mod literals;

pub(crate) use clauses::relational_clause;
use literals::{split_inline_kv, split_inline_predicate};

pub(crate) fn parse_query(
    codec: &Codec,
    entity: &EntityEntry,
    tokens: &[Token],
) -> Result<DecodedQuery, CodecError> {
    parse_query_inner(codec, entity, tokens, 0)
}

fn parse_query_inner(
    codec: &Codec,
    entity: &EntityEntry,
    tokens: &[Token],
    nested_depth: usize,
) -> Result<DecodedQuery, CodecError> {
    if nested_depth > MAX_FILTER_DEPTH {
        return Err(CodecError::Complexity {
            message: format!("nested queries exceed maximum depth of {MAX_FILTER_DEPTH}"),
        });
    }

    let mut parser = Parser {
        codec,
        entity,
        tokens,
        pos: 0,
        nested_depth,
        in_values_total: 0,
    };
    parser.parse_top_level()
}

struct Parser<'a> {
    codec: &'a Codec,
    entity: &'a EntityEntry,
    tokens: &'a [Token],
    pos: usize,
    nested_depth: usize,
    in_values_total: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn peek_at(&self, offset: usize) -> Option<&'a Token> {
        self.tokens.get(self.pos + offset)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn eof_span(&self) -> Span {
        self.tokens
            .last()
            .map_or(Span::new(0, 0), |t| Span::new(t.span.end, t.span.end))
    }

    fn check_in_limit(&mut self) -> Result<(), CodecError> {
        self.in_values_total += 1;
        if self.in_values_total > MAX_IN_VALUES {
            return Err(CodecError::Complexity {
                message: format!("`in` lists exceed maximum total of {MAX_IN_VALUES} values"),
            });
        }
        Ok(())
    }

    fn check_depth(&self, depth: usize) -> Result<(), CodecError> {
        if depth > MAX_FILTER_DEPTH {
            return Err(CodecError::Complexity {
                message: format!("filter nesting exceeds maximum depth of {MAX_FILTER_DEPTH}"),
            });
        }
        Ok(())
    }

    fn peek_keyword(&self, kw: &str) -> bool {
        self.peek()
            .is_some_and(|t| !t.quoted && t.text.eq_ignore_ascii_case(kw))
    }

    fn resolve_column(
        &self,
        field: &str,
        span: Span,
        clause: &'static str,
        allows: fn(&linqr_wire::OfferedField) -> bool,
    ) -> Result<&'a ColumnEntry, CodecError> {
        if let Some(col) = self.entity.lookup_column(field) {
            if allows(&col.field) || !self.entity.delivery_supports_clause(clause) {
                return Ok(col);
            }
            return Err(CodecError::DisallowedField {
                entity: self.entity.name.clone(),
                field: col.canonical.clone(),
                clause,
                valid_fields: self.entity.valid_field_names(allows),
                span,
            });
        }
        let valid_fields = self.entity.valid_field_names(allows);
        let suggestion = closest_match(field, valid_fields.iter().map(String::as_str));
        Err(CodecError::UnknownField {
            entity: self.entity.name.clone(),
            field: field.to_owned(),
            suggestion,
            valid_fields,
            span,
        })
    }

    fn unknown_top_level_token(&self, tok: &Token) -> CodecError {
        // Suggest against relational clause keywords + registered host clauses.
        let candidates = RESERVED_KEYWORDS
            .iter()
            .copied()
            .filter(|kw| self.entity.offers(kw))
            .chain(self.codec.clauses.iter().flat_map(|c| {
                std::iter::once(c.name.as_str()).chain(c.aliases.iter().map(String::as_str))
            }));
        let lookup_word = split_inline_kv(tok).map_or(tok.text.as_str(), |(lhs, _, _)| lhs);
        let suggestion = closest_match(lookup_word, candidates);

        // Helpful hint if the user wrote a predicate without `where`.
        let hint = if split_inline_predicate(tok)
            .is_some_and(|(lhs, _, _, _)| self.entity.lookup_column(lhs).is_some())
            || (self.entity.lookup_column(&tok.text).is_some() && self.peek_at(0).is_some())
        {
            Some("did you forget `where` before this filter predicate?".into())
        } else {
            None
        };

        CodecError::UnknownToken {
            token: tok.text.clone(),
            suggestion,
            span: tok.span,
            hint,
        }
    }
}
