//! Query expression parsing.
//!
//! The parser turns raw input into an [`Expr`] tree. `&` and adjacent terms
//! form a conjunction; `|` forms a disjunction with lower precedence.
//! [`QuerySyntaxError`] marks malformed input so callers can distinguish a user
//! mistake from an internal failure without string matching.

use anyhow::Result;
use std::fmt;

/// A parsed query expression.
///
/// The tree is deliberately explicit rather than a fixed `Vec<Vec<_>>` shape,
/// so precedence, negation, and (later) grouping are represented directly
/// instead of being encoded in the container nesting. `&` binds tighter than
/// `|`, matching the user-facing documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    /// A single term; may contain `*`/`?` globs.
    Term(String),
    /// All children must match.
    And(Vec<Expr>),
    /// At least one child must match.
    Or(Vec<Expr>),
}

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

pub(super) fn parse_expression(input: &str) -> Result<Expr> {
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
        return Ok(Expr::Or(Vec::new()));
    }
    let mut groups: Vec<Vec<Expr>> = vec![Vec::new()];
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
                groups
                    .last_mut()
                    .expect("groups is nonempty")
                    .push(Expr::Term(token));
                needs_term = false;
            }
        }
    }
    if needs_term {
        return Err(QuerySyntaxError::new("query cannot end with an operator").into());
    }
    let terms = groups
        .into_iter()
        .map(|mut group| {
            if group.len() == 1 {
                group.pop().expect("group is nonempty")
            } else {
                Expr::And(group)
            }
        })
        .collect::<Vec<_>>();
    Ok(if terms.len() == 1 {
        terms.into_iter().next().expect("terms is nonempty")
    } else {
        Expr::Or(terms)
    })
}
