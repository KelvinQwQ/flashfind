//! Query expression parsing.
//!
//! The parser turns raw input into an [`Expr`] tree. `&` and adjacent terms
//! form a conjunction, `|` forms a disjunction with lower precedence, and
//! parentheses group explicitly. [`QuerySyntaxError`] marks malformed input so
//! callers can distinguish a user mistake from an internal failure without
//! string matching.

use anyhow::Result;
use std::fmt;

/// A parsed query expression.
///
/// The tree is deliberately explicit rather than a fixed `Vec<Vec<_>>` shape,
/// so precedence and grouping are represented directly instead of being
/// encoded in the container nesting. `&` binds tighter than `|`.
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Term(String),
    And,
    Or,
    LParen,
    RParen,
}

pub(super) fn parse_expression(input: &str) -> Result<Expr> {
    let tokens = tokenize(input)?;
    if tokens.is_empty() {
        return Ok(Expr::Or(Vec::new()));
    }
    let mut parser = Parser {
        tokens,
        position: 0,
    };
    let expression = parser.parse_or()?;
    if parser.position != parser.tokens.len() {
        return Err(QuerySyntaxError::new("unexpected `)` in query").into());
    }
    Ok(expression)
}

fn tokenize(input: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut text = String::new();
    let mut quoted = false;
    for character in input.chars() {
        match character {
            '"' => quoted = !quoted,
            '&' | '|' | '(' | ')' if !quoted => {
                flush(&mut tokens, &mut text);
                tokens.push(match character {
                    '&' => Token::And,
                    '|' => Token::Or,
                    '(' => Token::LParen,
                    _ => Token::RParen,
                });
            }
            character if character.is_whitespace() && !quoted => flush(&mut tokens, &mut text),
            _ => text.push(character),
        }
    }
    if quoted {
        return Err(QuerySyntaxError::new("unclosed quote in query").into());
    }
    flush(&mut tokens, &mut text);
    Ok(tokens)
}

fn flush(tokens: &mut Vec<Token>, text: &mut String) {
    if !text.trim().is_empty() {
        tokens.push(Token::Term(text.trim().to_owned()));
    }
    text.clear();
}

struct Parser {
    tokens: Vec<Token>,
    position: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.position)
    }

    fn advance(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.position).cloned();
        if token.is_some() {
            self.position += 1;
        }
        token
    }

    /// `or := and ('|' and)*`
    fn parse_or(&mut self) -> Result<Expr> {
        let mut terms = vec![self.parse_and()?];
        while matches!(self.peek(), Some(Token::Or)) {
            self.advance();
            terms.push(self.parse_and()?);
        }
        Ok(single_or(terms, Expr::Or))
    }

    /// `and := primary (('&')? primary)*` — adjacency is implicit AND.
    fn parse_and(&mut self) -> Result<Expr> {
        let mut terms = vec![self.parse_primary()?];
        loop {
            match self.peek() {
                Some(Token::And) => {
                    self.advance();
                    terms.push(self.parse_primary()?);
                }
                Some(Token::Term(_)) | Some(Token::LParen) => terms.push(self.parse_primary()?),
                _ => break,
            }
        }
        Ok(single_or(terms, Expr::And))
    }

    /// `primary := '(' or ')' | term`
    fn parse_primary(&mut self) -> Result<Expr> {
        match self.advance() {
            Some(Token::Term(term)) => Ok(Expr::Term(term)),
            Some(Token::LParen) => {
                let inner = self.parse_or()?;
                match self.advance() {
                    Some(Token::RParen) => Ok(inner),
                    _ => Err(QuerySyntaxError::new("missing closing `)` in query").into()),
                }
            }
            Some(Token::And) | Some(Token::Or) => {
                Err(QuerySyntaxError::new("operator needs a term on both sides").into())
            }
            Some(Token::RParen) => Err(QuerySyntaxError::new("unexpected `)` in query").into()),
            None => Err(QuerySyntaxError::new("query cannot end with an operator").into()),
        }
    }
}

/// Collapses a single-element list so parsed trees stay minimal.
fn single_or(mut terms: Vec<Expr>, combine: fn(Vec<Expr>) -> Expr) -> Expr {
    if terms.len() == 1 {
        terms.pop().expect("terms is nonempty")
    } else {
        combine(terms)
    }
}
