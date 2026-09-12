//! Query expression parsing.

use anyhow::{bail, Result};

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
        bail!("unclosed quote in query");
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
                    bail!("`&` needs a term on both sides");
                }
                needs_term = true;
            }
            "|" => {
                if needs_term {
                    bail!("`|` needs a term on both sides");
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
        bail!("query cannot end with an operator");
    }
    Ok(groups)
}
