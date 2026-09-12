//! Query expression parsing.
//!
//! The parser produces a disjunction of conjunctions (`Vec<Vec<String>>`):
//! the outer vector is OR, the inner vector is AND. [`QuerySyntaxError`] marks
//! malformed input so callers can distinguish a user mistake from an internal
//! failure without string matching.

use anyhow::Result;
use std::fmt;

/// A malformed query expression. Kept as a distinct type so the daemon can
/// classify it on the wire as [`crate::protocol::ErrorKind::Query`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuerySyntaxError(String);

impl QuerySyntaxError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for QuerySyntaxError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for QuerySyntaxError {}

pub(super) fn parse_expression(input: &str) -> Result<Vec<Vec<String>>> {
    let mut tokens = Vec::new();
    let mut text = String::new();
    let mut quoted = false;
    for character in input.chars() {
        match character {
            '"' => quoted = !quoted,
            '&' | '|' if !quoted => {
                if !text.trim().is_empty() {
                    tokens.push(std::mem::take(&mut text).trim().to_owned());
                }
                tokens.push(character.to_string());
            }
            character if character.is_whitespace() && !quoted => {
                if !text.trim().is_empty() {
                    tokens.push(std::mem::take(&mut text).trim().to_owned());
                }
            }
            _ => text.push(character),
        }
    }
    if quoted {
        return Err(QuerySyntaxError::new("unclosed quote in query").into());
    }
    if !text.trim().is_empty() {
        tokens.push(text.trim().to_owned());
    }
    if tokens.is_empty() {
        return Ok(Vec::new());
    }
    let mut groups = vec![Vec::new()];
    let mut needs_term = true;
    for token in tokens {
        match token.as_str() {
            "&" => {
                if needs_term {
                    return Err(QuerySyntaxError::new("`&` needs a term on both sides").into());
                }
                needs_term = true;
            }
            "|" => {
                if needs_term {
                    return Err(QuerySyntaxError::new("`|` needs a term on both sides").into());
                }
                groups.push(Vec::new());
                needs_term = true;
            }
            _ => {
                groups.last_mut().expect("groups is nonempty").push(token);
                needs_term = false;
            }
        }
    }
    if needs_term {
        return Err(QuerySyntaxError::new("query cannot end with an operator").into());
    }
    Ok(groups)
}
