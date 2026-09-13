//! Keyboard and paste handling.

use anyhow::Result;
use crossterm::event::{KeyCode, KeyModifiers};
use flashfind::protocol::Request;
use std::path::Path;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{operate, send_request_status, App, Mode};

pub(super) fn handle_key(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> Result<bool> {
    match app.mode {
        Mode::Search => match code {
            // In search mode, every unmodified printable character—including
            // j/k/q/h—belongs to the query. Navigation/actions are reserved to
            // non-printable keys or Ctrl-combinations to prevent collisions.
            KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => return Ok(true),
            KeyCode::Char('h') if modifiers.contains(KeyModifiers::CONTROL) => {
                pop_grapheme(&mut app.query);
                app.query_changed();
            }
            KeyCode::Backspace => {
                pop_grapheme(&mut app.query);
                app.query_changed();
            }
            KeyCode::Esc => return Ok(true),
            KeyCode::Up => app.selected = app.selected.saturating_sub(1),
            KeyCode::Down => {
                app.selected = (app.selected + 1).min(app.results.len().saturating_sub(1));
                if app.selected.saturating_add(40) >= app.results.len() {
                    app.load_more();
                }
            }
            KeyCode::PageUp => app.selected = app.selected.saturating_sub(10),
            KeyCode::PageDown => {
                app.selected = (app.selected + 10).min(app.results.len().saturating_sub(1));
                if app.selected.saturating_add(40) >= app.results.len() {
                    app.load_more();
                }
            }
            KeyCode::Enter if modifiers.contains(KeyModifiers::SHIFT) => {
                operate(app, |path| Request::OpenParent { path })
            }
            KeyCode::Enter => operate(app, |path| Request::Open { path }),
            KeyCode::Delete => {
                if app.selected_path().is_some() {
                    app.mode = Mode::ConfirmDelete;
                }
            }
            KeyCode::Char('z') if modifiers.contains(KeyModifiers::CONTROL) => {
                send_request_status(app, Request::Undo);
            }
            KeyCode::Char('s') if modifiers.contains(KeyModifiers::CONTROL) => app.cycle_sort(),
            KeyCode::F(2) => {
                if let Some(path) = app.selected_path() {
                    app.rename = Path::new(&path)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or(path);
                    app.mode = Mode::Rename;
                }
            }
            KeyCode::Char(character)
                if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                app.query.push(character);
                app.query_changed();
            }
            _ => {}
        },
        Mode::Rename => match code {
            KeyCode::Esc => app.mode = Mode::Search,
            KeyCode::Char('h') if modifiers.contains(KeyModifiers::CONTROL) => {
                pop_grapheme(&mut app.rename);
            }
            KeyCode::Backspace => {
                pop_grapheme(&mut app.rename);
            }
            KeyCode::Enter => {
                if let Some(from) = app.selected_path() {
                    let target = rename_target(&from, &app.rename);
                    operate(app, |_| Request::Rename { from, to: target });
                }
                app.mode = Mode::Search;
            }
            KeyCode::Char(character)
                if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                app.rename.push(character)
            }
            _ => {}
        },
        Mode::ConfirmDelete => match code {
            KeyCode::Char('y') | KeyCode::Enter => {
                operate(app, |path| Request::Delete { path });
                app.mode = Mode::Search;
            }
            _ => app.mode = Mode::Search,
        },
    }
    Ok(false)
}

pub(super) fn handle_paste(app: &mut App, text: &str) {
    let text = text.replace(['\r', '\n'], " ");
    match app.mode {
        Mode::Search => {
            app.query.push_str(&text);
            app.query_changed();
        }
        Mode::Rename => app.rename.push_str(&text),
        Mode::ConfirmDelete => {}
    }
}

fn pop_grapheme(text: &mut String) {
    if let Some((offset, _)) = text.grapheme_indices(true).next_back() {
        text.truncate(offset);
    }
}

/// Resolves a rename input. An absolute path replaces the whole path; a bare
/// name is joined to the original entry's directory.
fn rename_target(from: &str, input: &str) -> String {
    let candidate = Path::new(input);
    if candidate.is_absolute() {
        return input.to_owned();
    }
    Path::new(from)
        .parent()
        .map(|parent| parent.join(candidate).to_string_lossy().into_owned())
        .unwrap_or_else(|| input.to_owned())
}

pub(super) fn input_tail(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_owned();
    }
    let ellipsis_width = UnicodeWidthStr::width("…");
    let available = max_width.saturating_sub(ellipsis_width);
    let mut width = 0;
    let mut start = text.len();
    for (offset, grapheme) in text.grapheme_indices(true).rev() {
        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if width + grapheme_width > available {
            break;
        }
        width += grapheme_width;
        start = offset;
    }
    format!("…{}", &text[start..])
}

pub(super) fn highlight_literals(query: &str) -> Vec<Vec<char>> {
    let mut literals = query
        .split(|character: char| {
            matches!(character, '*' | '?' | '&' | '|' | '"') || character.is_whitespace()
        })
        .filter(|literal| !literal.is_empty())
        .map(|literal| literal.chars().collect::<Vec<_>>())
        .collect::<Vec<_>>();
    literals.sort_by_key(|literal| std::cmp::Reverse(literal.len()));
    literals.dedup();
    literals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_removes_an_entire_chinese_grapheme() {
        let mut text = "报告👨‍👩‍👧".to_owned();
        pop_grapheme(&mut text);
        assert_eq!(text, "报告");
        pop_grapheme(&mut text);
        assert_eq!(text, "报");
    }

    #[test]
    fn visible_input_uses_terminal_cell_width() {
        assert_eq!(input_tail("abcd", 3), "…cd");
        assert_eq!(input_tail("搜索报告", 5), "…报告");
    }

    #[test]
    fn all_plain_characters_are_available_for_search() {
        let mut app = App::new();
        for character in "jkq中文".chars() {
            handle_key(&mut app, KeyCode::Char(character), KeyModifiers::NONE).unwrap();
        }
        assert_eq!(app.query, "jkq中文");
        handle_key(&mut app, KeyCode::Backspace, KeyModifiers::NONE).unwrap();
        assert_eq!(app.query, "jkq中");
    }

    #[test]
    fn extracts_literals_for_highlighting() {
        let literals = highlight_literals("报告 & *.pdf | final");
        assert!(literals.contains(&"报告".chars().collect()));
        assert!(literals.contains(&".pdf".chars().collect()));
        assert!(literals.contains(&"final".chars().collect()));
    }
}

#[test]
fn rename_input_joins_relative_names_to_the_original_directory() {
    assert_eq!(
        rename_target("/home/user/report.txt", "final.txt"),
        "/home/user/final.txt"
    );
    assert_eq!(
        rename_target("/home/user/report.txt", "/tmp/elsewhere.txt"),
        "/tmp/elsewhere.txt"
    );
}
