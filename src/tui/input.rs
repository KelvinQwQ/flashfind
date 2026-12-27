//! Keyboard and paste handling.

use anyhow::Result;
use crossterm::event::{KeyCode, KeyModifiers};
use flashfind::protocol::Request;
use std::path::Path;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{operate, App, Mode, OperationKind, StatusKind};

pub(super) fn handle_key(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> Result<bool> {
    match app.mode {
        Mode::Search => match code {
            // In search mode, every unmodified printable character—including
            // j/k/q/h—belongs to the query. Navigation/actions are reserved to
            // non-printable keys or Ctrl-combinations to prevent collisions.
            KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => return Ok(true),
            KeyCode::Char('h') if modifiers.contains(KeyModifiers::CONTROL) => {
                pop_grapheme(&mut app.query);
                app.query_edited();
            }
            KeyCode::Char('u') if modifiers.contains(KeyModifiers::CONTROL) => {
                app.query.clear();
                app.query_edited();
            }
            KeyCode::Char('w') if modifiers.contains(KeyModifiers::CONTROL) => {
                pop_word(&mut app.query);
                app.query_edited();
            }
            KeyCode::Backspace => {
                pop_grapheme(&mut app.query);
                app.query_edited();
            }
            KeyCode::Esc => return Ok(true),
            KeyCode::F(1) => app.mode = Mode::Help,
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
            KeyCode::Home => app.selected = 0,
            KeyCode::End => {
                app.selected = app.results.len().saturating_sub(1);
                if app.selected.saturating_add(40) >= app.results.len() {
                    app.load_more();
                }
            }
            KeyCode::Enter if modifiers.contains(KeyModifiers::SHIFT) => {
                operate(app, OperationKind::OpenParent, |path| Request::OpenParent {
                    path,
                })
            }
            KeyCode::Enter => operate(app, OperationKind::Open, |path| Request::Open { path }),
            KeyCode::Delete => {
                if app.can_act() {
                    if let Some(path) = app.selected_path() {
                        app.confirm_delete_path = Some(path);
                        app.mode = Mode::ConfirmDelete;
                    }
                }
            }
            KeyCode::Char('z') if modifiers.contains(KeyModifiers::CONTROL) => {
                if !app.reject_if_busy() {
                    app.start_operation(OperationKind::Undo, Request::Undo);
                }
            }
            KeyCode::Char('s') if modifiers.contains(KeyModifiers::CONTROL) => app.cycle_sort(),
            KeyCode::F(2) => {
                if app.can_act() {
                    if let Some(path) = app.selected_path() {
                        app.rename = Path::new(&path)
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.clone());
                        app.rename_from = Some(path.clone());
                        app.mode = Mode::Rename;
                        app.set_status(format!("重命名：{path}"));
                    }
                }
            }
            KeyCode::Char(character)
                if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                app.query.push(sanitize_control_char(character));
                app.query_edited();
            }
            _ => {}
        },
        Mode::Rename => match code {
            KeyCode::Esc => {
                app.mode = Mode::Search;
                app.rename_from = None;
                app.set_status("已取消重命名");
            }
            KeyCode::Char('u') if modifiers.contains(KeyModifiers::CONTROL) => {
                app.rename.clear();
            }
            KeyCode::Char('h') if modifiers.contains(KeyModifiers::CONTROL) => {
                pop_grapheme(&mut app.rename);
            }
            KeyCode::Backspace => {
                pop_grapheme(&mut app.rename);
            }
            KeyCode::Enter => {
                app.mode = Mode::Search;
                let Some(from) = app.rename_from.take() else {
                    app.set_status_with(StatusKind::Warning, "没有可重命名的文件");
                    return Ok(false);
                };
                match decide_rename(&from, &app.rename) {
                    RenameDecision::Empty => {
                        app.set_status_with(StatusKind::Warning, "名称为空，已取消重命名")
                    }
                    RenameDecision::Unchanged => {
                        app.set_status_with(StatusKind::Warning, "名称未更改，已取消重命名")
                    }
                    RenameDecision::Rename { to } => {
                        app.start_operation(OperationKind::Rename, Request::Rename { from, to });
                    }
                }
            }
            KeyCode::Char(character)
                if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                app.rename.push(sanitize_control_char(character));
            }
            _ => {}
        },
        Mode::ConfirmDelete => match code {
            KeyCode::Char('y') | KeyCode::Enter => {
                app.mode = Mode::Search;
                let path = app.confirm_delete_path.take();
                if !app.reject_if_busy() {
                    if let Some(path) = path {
                        app.start_operation(OperationKind::Delete, Request::Delete { path });
                    }
                }
            }
            _ => {
                app.mode = Mode::Search;
                app.confirm_delete_path = None;
            }
        },
        Mode::Help => match code {
            KeyCode::Esc | KeyCode::F(1) | KeyCode::Enter => app.mode = Mode::Search,
            KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => return Ok(true),
            _ => {}
        },
    }
    Ok(false)
}

pub(super) fn handle_paste(app: &mut App, text: &str) {
    let text = sanitize_controls(text);
    match app.mode {
        Mode::Search => {
            if !text.is_empty() {
                app.query.push_str(&text);
                app.query_edited();
            }
        }
        Mode::Rename => app.rename.push_str(&text),
        Mode::ConfirmDelete | Mode::Help => {}
    }
}

fn sanitize_control_char(character: char) -> char {
    if character.is_control() {
        ' '
    } else {
        character
    }
}

fn sanitize_controls(text: &str) -> String {
    text.chars().map(sanitize_control_char).collect()
}

fn pop_grapheme(text: &mut String) {
    if let Some((offset, _)) = text.grapheme_indices(true).next_back() {
        text.truncate(offset);
    }
}

/// Deletes the trailing whitespace and the word before it, operating on
/// grapheme clusters so combining marks and emoji are never split.
fn pop_word(text: &mut String) {
    let mut end = text.len();
    for (offset, grapheme) in text.grapheme_indices(true).rev() {
        if grapheme.chars().all(char::is_whitespace) {
            end = offset;
        } else {
            break;
        }
    }
    let mut start = end;
    for (offset, grapheme) in text.grapheme_indices(true).rev() {
        if offset >= end {
            continue;
        }
        if grapheme.chars().all(char::is_whitespace) {
            break;
        }
        start = offset;
    }
    text.truncate(start);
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

#[derive(Debug, PartialEq, Eq)]
enum RenameDecision {
    Empty,
    Unchanged,
    Rename { to: String },
}

fn decide_rename(from: &str, input: &str) -> RenameDecision {
    let input = input.trim();
    if input.is_empty() {
        return RenameDecision::Empty;
    }
    let original_name = Path::new(from)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| from.to_owned());
    if input == original_name {
        return RenameDecision::Unchanged;
    }
    let to = rename_target(from, input);
    if to == from {
        return RenameDecision::Unchanged;
    }
    RenameDecision::Rename { to }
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
            matches!(character, '*' | '?' | '&' | '|' | '"' | '(' | ')')
                || character.is_whitespace()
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
    use flashfind::{Kind, SearchResult};
    use std::path::PathBuf;
    use std::sync::mpsc;

    fn result(path: &str) -> SearchResult {
        SearchResult {
            path: PathBuf::from(path),
            kind: Kind::File,
            size: 1,
            modified: None,
        }
    }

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

    #[test]
    fn splits_parentheses_out_of_highlight_literals() {
        let literals = highlight_literals("(report | invoice)");
        assert!(literals.contains(&"report".chars().collect()));
        assert!(literals.contains(&"invoice".chars().collect()));
        assert!(!literals
            .iter()
            .any(|literal| literal.contains(&'(') || literal.contains(&')')));
    }

    #[test]
    fn ctrl_u_clears_query_results_and_loading_state() {
        let mut app = App::new();
        app.query = "报告".into();
        app.results = vec![result("/tmp/a"), result("/tmp/b")];
        app.selected = 1;
        app.has_more = true;
        app.loading_more = true;
        app.searching = true;
        app.status = "2 个结果 · 排序:相关度".into();
        handle_key(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL).unwrap();
        assert_eq!(app.query, "");
        assert!(app.results.is_empty());
        assert_eq!(app.selected, 0);
        assert!(!app.has_more);
        assert!(!app.loading_more);
        assert!(!app.searching);
        assert!(app.status.contains("输入关键词"));
    }

    #[test]
    fn ctrl_w_deletes_previous_word_on_grapheme_boundaries() {
        let mut app = App::new();
        app.query = "报告 文件 ".into();
        app.results = vec![result("/tmp/a"), result("/tmp/b")];
        app.selected = 1;
        handle_key(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL).unwrap();
        assert_eq!(app.query, "报告 ");
        assert_eq!(app.selected, 0);

        app.query = "x👨‍👩‍👧".into();
        handle_key(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL).unwrap();
        assert_eq!(app.query, "");
    }

    #[test]
    fn home_and_end_move_selection_and_end_loads_more() {
        let mut app = App::new();
        app.query = "abc".into();
        app.results = vec![result("/a"), result("/b"), result("/c")];
        app.selected = 2;
        handle_key(&mut app, KeyCode::Home, KeyModifiers::NONE).unwrap();
        assert_eq!(app.selected, 0);
        handle_key(&mut app, KeyCode::End, KeyModifiers::NONE).unwrap();
        assert_eq!(app.selected, 2);
        assert!(!app.loading_more);

        let (sender, receiver) = mpsc::channel();
        app.query_sender = sender;
        app.has_more = true;
        handle_key(&mut app, KeyCode::End, KeyModifiers::NONE).unwrap();
        assert_eq!(app.selected, 2);
        assert!(app.loading_more);
        assert!(app.status.contains("加载"));
        let request = receiver.try_recv().unwrap();
        assert_eq!(request.offset, 3);
    }

    #[test]
    fn query_edits_reset_selection_and_clearing_resets_state() {
        let mut app = App::new();
        app.query = "ab".into();
        app.results = vec![result("/a"), result("/b")];
        app.selected = 1;
        handle_key(&mut app, KeyCode::Backspace, KeyModifiers::NONE).unwrap();
        assert_eq!(app.query, "a");
        assert_eq!(app.selected, 0);
        assert_eq!(app.results.len(), 2);

        app.selected = 1;
        handle_key(&mut app, KeyCode::Char('c'), KeyModifiers::NONE).unwrap();
        assert_eq!(app.query, "ac");
        assert_eq!(app.selected, 0);

        app.selected = 1;
        handle_paste(&mut app, "d");
        assert_eq!(app.query, "acd");
        assert_eq!(app.selected, 0);

        app.query = "a".into();
        app.results = vec![result("/a"), result("/b")];
        app.selected = 1;
        app.has_more = true;
        app.loading_more = true;
        app.searching = true;
        app.status = "2 个结果 · 排序:相关度".into();
        handle_key(&mut app, KeyCode::Backspace, KeyModifiers::NONE).unwrap();
        assert_eq!(app.query, "");
        assert!(app.results.is_empty());
        assert_eq!(app.selected, 0);
        assert!(!app.has_more);
        assert!(!app.loading_more);
        assert!(!app.searching);
        assert!(app.status.contains("输入关键词"));
    }

    #[test]
    fn paste_replaces_control_characters_with_spaces() {
        let mut app = App::new();
        handle_paste(&mut app, "a\x1b[31m\r\nb\t");
        assert_eq!(app.query, "a [31m  b ");

        app.mode = Mode::Rename;
        handle_paste(&mut app, "new\nname\x07");
        assert_eq!(app.rename, "new name ");
    }

    #[test]
    fn rename_decisions_reject_empty_and_unchanged_inputs() {
        assert_eq!(decide_rename("/tmp/a.txt", ""), RenameDecision::Empty);
        assert_eq!(decide_rename("/tmp/a.txt", "   "), RenameDecision::Empty);
        assert_eq!(
            decide_rename("/tmp/a.txt", "a.txt"),
            RenameDecision::Unchanged
        );
        assert_eq!(
            decide_rename("/tmp/a.txt", "/tmp/a.txt"),
            RenameDecision::Unchanged
        );
        assert_eq!(
            decide_rename("/tmp/a.txt", "b.txt"),
            RenameDecision::Rename {
                to: "/tmp/b.txt".into()
            }
        );
        assert_eq!(
            decide_rename("/tmp/a.txt", "/var/b.txt"),
            RenameDecision::Rename {
                to: "/var/b.txt".into()
            }
        );
    }

    #[test]
    fn rename_ctrl_u_clears_the_edit_buffer() {
        let mut app = App::new();
        app.mode = Mode::Rename;
        app.rename = "draft.txt".into();
        handle_key(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL).unwrap();
        assert!(app.rename.is_empty());
    }

    #[test]
    fn rename_enter_cancels_without_sending_for_empty_or_unchanged_names() {
        let mut app = App::new();
        app.results = vec![result("/tmp/report.txt")];
        app.selected = 0;
        let (sender, receiver) = mpsc::channel();
        app.op_sender = sender;

        handle_key(&mut app, KeyCode::F(2), KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Rename);
        assert_eq!(app.rename, "report.txt");
        assert_eq!(app.rename_from.as_deref(), Some("/tmp/report.txt"));
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Search);
        assert!(app.pending_op.is_none());
        assert!(app.status.contains("未更改"));
        assert!(receiver.try_recv().is_err());

        handle_key(&mut app, KeyCode::F(2), KeyModifiers::NONE).unwrap();
        app.rename = "   ".into();
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Search);
        assert!(app.pending_op.is_none());
        assert!(app.status.contains("取消"));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn stale_results_are_not_actionable_while_the_query_is_pending() {
        let mut app = App::new();
        app.query = "report".into();
        app.submitted_query = "report".into();
        app.results = vec![result("/tmp/report.txt")];
        app.selected = 0;
        let (sender, receiver) = mpsc::channel();
        app.op_sender = sender;

        handle_paste(&mut app, "x");
        assert!(app.searching);
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::NONE).unwrap();
        assert!(app.status.contains("搜索中"), "{}", app.status);
        assert!(receiver.try_recv().is_err());

        handle_key(&mut app, KeyCode::F(2), KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Search);
        assert!(app.status.contains("搜索中"), "{}", app.status);

        handle_key(&mut app, KeyCode::Delete, KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Search);
        assert!(app.status.contains("搜索中"), "{}", app.status);
        assert!(receiver.try_recv().is_err());

        // Once the fresh page is ready, actions target the new result.
        app.query = "reportx".into();
        app.submitted_query = "reportx".into();
        app.searching = false;
        app.results = vec![result("/tmp/reportx.txt")];
        app.selected = 0;
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::NONE).unwrap();
        assert_eq!(app.pending_op, Some(OperationKind::Open));
        assert!(matches!(
            receiver.try_recv().unwrap().request,
            Request::Open { .. }
        ));
    }

    #[test]
    fn actions_without_a_selection_explain_why_they_were_ignored() {
        let mut app = App::new();
        let (sender, receiver) = mpsc::channel();
        app.op_sender = sender;

        handle_key(&mut app, KeyCode::Enter, KeyModifiers::NONE).unwrap();
        assert!(app.status.contains("没有可操作的结果"), "{}", app.status);
        handle_key(&mut app, KeyCode::F(2), KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Search);
        assert!(app.status.contains("没有可操作的结果"), "{}", app.status);
        handle_key(&mut app, KeyCode::Delete, KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Search);
        assert!(receiver.try_recv().is_err());

        // Undo remains available even when the current query shows no rows.
        handle_key(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL).unwrap();
        assert_eq!(app.pending_op, Some(OperationKind::Undo));
        assert!(matches!(
            receiver.try_recv().unwrap().request,
            Request::Undo
        ));
    }

    #[test]
    fn f1_opens_help_and_closes_with_f1_esc_or_enter() {
        let mut app = App::new();
        app.query = "needle".into();
        handle_key(&mut app, KeyCode::F(1), KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Help);
        handle_key(&mut app, KeyCode::Char('x'), KeyModifiers::NONE).unwrap();
        handle_paste(&mut app, "ignored");
        assert_eq!(app.mode, Mode::Help);
        assert_eq!(app.query, "needle");
        handle_key(&mut app, KeyCode::Esc, KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Search);
        handle_key(&mut app, KeyCode::F(1), KeyModifiers::NONE).unwrap();
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Search);
        handle_key(&mut app, KeyCode::F(1), KeyModifiers::NONE).unwrap();
        handle_key(&mut app, KeyCode::F(1), KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Search);
        handle_key(&mut app, KeyCode::F(1), KeyModifiers::NONE).unwrap();
        assert!(handle_key(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL).unwrap());
    }

    #[test]
    fn empty_and_unchanged_rename_inputs_report_warnings() {
        let mut app = App::new();
        app.query = "x".into();
        app.submitted_query = "x".into();
        app.results = vec![result("/tmp/report.txt")];
        app.selected = 0;

        handle_key(&mut app, KeyCode::F(2), KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Rename);
        app.rename.clear();
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Search);
        assert_eq!(app.status_kind, StatusKind::Warning);
        assert!(app.status.contains("名称为空"), "{}", app.status);

        handle_key(&mut app, KeyCode::F(2), KeyModifiers::NONE).unwrap();
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::NONE).unwrap();
        assert_eq!(app.status_kind, StatusKind::Warning);
        assert!(app.status.contains("未更改"), "{}", app.status);
    }

    #[test]
    fn file_operation_keys_are_ignored_while_one_is_pending() {
        let mut app = App::new();
        app.results = vec![result("/tmp/a")];
        app.selected = 0;
        let (sender, receiver) = mpsc::channel();
        app.op_sender = sender;
        app.pending_op = Some(OperationKind::Open);
        app.status = "正在打开…".into();

        handle_key(&mut app, KeyCode::Enter, KeyModifiers::NONE).unwrap();
        assert!(app.status.contains("请稍候"));
        assert!(receiver.try_recv().is_err());

        handle_key(&mut app, KeyCode::F(2), KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Search);
        assert!(app.status.contains("请稍候"));
        assert!(receiver.try_recv().is_err());

        handle_key(&mut app, KeyCode::Delete, KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Search);
        assert!(app.status.contains("请稍候"));
        assert!(receiver.try_recv().is_err());

        handle_key(&mut app, KeyCode::Char('z'), KeyModifiers::CONTROL).unwrap();
        assert_eq!(app.pending_op, Some(OperationKind::Open));
        assert!(app.status.contains("请稍候"));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn rename_enter_sends_async_operation_for_new_name() {
        let mut app = App::new();
        app.results = vec![result("/tmp/report.txt")];
        app.selected = 0;
        let (sender, receiver) = mpsc::channel();
        app.op_sender = sender;

        handle_key(&mut app, KeyCode::F(2), KeyModifiers::NONE).unwrap();
        app.rename = "final.txt".into();
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::NONE).unwrap();
        assert_eq!(app.mode, Mode::Search);
        assert_eq!(app.pending_op, Some(OperationKind::Rename));
        assert!(app.status.contains("正在重命名"));
        let operation = receiver.try_recv().unwrap();
        assert_eq!(operation.kind, OperationKind::Rename);
        match operation.request {
            Request::Rename { from, to } => {
                assert_eq!(from, "/tmp/report.txt");
                assert_eq!(to, "/tmp/final.txt");
            }
            _ => panic!("expected rename request"),
        }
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
