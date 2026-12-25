//! Shell-aware UTF-8 tokenizer with exact byte spans.

use crate::{CodecError, Span};

/// A single shell-tokenized lexeme with its source byte span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    /// Unescaped lexeme text.
    pub text: String,
    /// Exact UTF-8 byte offsets `[start, end)` in the original input string.
    pub span: Span,
    /// `true` if the entire token was delimited by `'...'` or `"..."`.
    pub quoted: bool,
    /// Byte offset inside `text` where the first embedded quoted segment began
    /// (for example in `name="hello world"`).
    pub(crate) first_quote_in_text: Option<usize>,
}

impl Token {
    /// Creates a synthetic unquoted token (used for pre-tokenized CLI argv).
    pub(crate) fn synthetic(text: String, span: Span) -> Self {
        Self {
            text,
            span,
            quoted: false,
            first_quote_in_text: None,
        }
    }

    /// Returns the unquoted prefix of `text` that may be inspected for inline
    /// operators (`=`, `!=`, `>=`, etc.).
    pub(crate) fn unquoted_prefix(&self) -> &str {
        if self.quoted {
            ""
        } else {
            match self.first_quote_in_text {
                Some(idx) => &self.text[..idx],
                None => &self.text,
            }
        }
    }

    /// Returns `true` if the substring starting at `byte_offset` in `text`
    /// came from a quoted segment.
    pub(crate) fn is_quoted_at(&self, byte_offset: usize) -> bool {
        self.quoted || self.first_quote_in_text.is_some_and(|q| q <= byte_offset)
    }
}

/// Tokenizes a query string into shell-aware [`Token`]s with exact UTF-8 byte spans.
///
/// Rules:
/// - Whitespace separates tokens.
/// - Unquoted `(`, `)`, and `,` emit standalone single-character tokens.
/// - Single quotes `'...'` capture characters verbatim until the closing `'`.
/// - Double quotes `"..."` unescape `\"` and `\\`, preserving other backslashes
///   (such as Windows paths).
/// - Unquoted words preserve raw backslashes verbatim (e.g. `\\.\DISPLAY1`),
///   and concatenate inline quoted segments (e.g. `name="hello world"`).
pub fn tokenize(input: &str) -> Result<Vec<Token>, CodecError> {
    let mut tokens = Vec::new();
    let mut iter = input.char_indices().peekable();

    while let Some(&(start, ch)) = iter.peek() {
        if ch.is_whitespace() {
            iter.next();
            continue;
        }

        if matches!(ch, '(' | ')' | ',') {
            iter.next();
            let end = start + ch.len_utf8();
            tokens.push(Token {
                text: ch.to_string(),
                span: Span::new(start, end),
                quoted: false,
                first_quote_in_text: None,
            });
            continue;
        }

        if ch == '\'' || ch == '"' {
            let mut text = String::new();
            let end = read_quoted(input, &mut iter, start, ch, &mut text)?;
            tokens.push(Token {
                text,
                span: Span::new(start, end),
                quoted: true,
                first_quote_in_text: Some(0),
            });
            continue;
        }

        // Unquoted word (possibly containing embedded quoted suffix like `key="a b"`).
        let mut text = String::new();
        let mut end = start;
        let mut first_quote_in_text = None;

        while let Some(&(pos, c)) = iter.peek() {
            if c.is_whitespace() || matches!(c, '(' | ')' | ',') {
                break;
            }
            if c == '\'' || c == '"' {
                if first_quote_in_text.is_none() {
                    first_quote_in_text = Some(text.len());
                }
                end = read_quoted(input, &mut iter, pos, c, &mut text)?;
            } else {
                iter.next();
                text.push(c);
                end = pos + c.len_utf8();
            }
        }

        tokens.push(Token {
            text,
            span: Span::new(start, end),
            quoted: false,
            first_quote_in_text,
        });
    }

    Ok(tokens)
}

fn read_quoted(
    input: &str,
    iter: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
    quote_start: usize,
    quote: char,
    out: &mut String,
) -> Result<usize, CodecError> {
    // Consume the opening quote.
    iter.next();

    while let Some((pos, c)) = iter.next() {
        if c == quote {
            return Ok(pos + c.len_utf8());
        }
        if quote == '"' && c == '\\' {
            match iter.peek().copied() {
                Some((_, '"')) => {
                    iter.next();
                    out.push('"');
                }
                Some((_, '\\')) => {
                    iter.next();
                    out.push('\\');
                }
                Some(_) => {
                    // Preserve raw backslash before non-special characters
                    // (e.g. Windows paths like "C:\Users").
                    out.push('\\');
                }
                None => {
                    return Err(CodecError::Syntax {
                        message: "unclosed double quote".into(),
                        span: Span::new(quote_start, input.len()),
                        hint: Some("add a closing `\"`".into()),
                    });
                }
            }
        } else {
            out.push(c);
        }
    }

    let (kind, closing) = if quote == '\'' {
        ("single", "'")
    } else {
        ("double", "\"")
    };
    Err(CodecError::Syntax {
        message: format!("unclosed {kind} quote"),
        span: Span::new(quote_start, input.len()),
        hint: Some(format!("add a closing `{closing}`")),
    })
}

/// Converts pre-tokenized CLI arguments into [`Token`]s with synthetic
/// contiguous byte spans (separated by a single virtual space).
pub(crate) fn from_argv(tokens: &[String]) -> Vec<Token> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut offset = 0usize;
    for (idx, raw) in tokens.iter().enumerate() {
        if idx > 0 {
            offset += 1;
        }
        let start = offset;
        let end = start + raw.len();
        offset = end;
        out.push(Token::synthetic(raw.clone(), Span::new(start, end)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_quotes_escapes_windows_paths_and_spans() {
        let src = r#"where path = \\.\DISPLAY1 and name = "hello \"world\" \\" and tag='a,b (c)'"#;
        let toks = tokenize(src).unwrap();
        let texts: Vec<&str> = toks.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "where",
                "path",
                "=",
                r"\\.\DISPLAY1",
                "and",
                "name",
                "=",
                r#"hello "world" \"#,
                "and",
                "tag=a,b (c)",
            ]
        );
        assert_eq!(&src[toks[3].span.start..toks[3].span.end], r"\\.\DISPLAY1");
        assert!(toks[7].quoted);
        assert!(!toks[9].quoted);
        assert_eq!(toks[9].first_quote_in_text, Some(4));
    }

    #[test]
    fn tokenizes_parens_and_commas() {
        let src = "where (id in (1, 2, 3) or name=\"a,b\")";
        let toks = tokenize(src).unwrap();
        let texts: Vec<&str> = toks.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "where", "(", "id", "in", "(", "1", ",", "2", ",", "3", ")", "or", "name=a,b", ")"
            ]
        );
    }

    #[test]
    fn reports_unclosed_quotes_with_span() {
        let err = tokenize(r#"where name = "unterminated"#).unwrap_err();
        assert!(matches!(
            err,
            CodecError::Syntax {
                span: Span { start: 13, end: 26 },
                ..
            }
        ));

        let err2 = tokenize("where name = 'unterminated").unwrap_err();
        assert!(matches!(
            err2,
            CodecError::Syntax {
                span: Span { start: 13, end: 26 },
                ..
            }
        ));
    }
}
