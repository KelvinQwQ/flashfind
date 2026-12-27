//! Result list rendering and responsive column layout.

use flashfind::SearchResult;
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::input::{highlight_literals, input_tail};
use super::{sort_label, App, Mode};
use crate::format::{format_modified, format_size, kind_code, sanitize_terminal};

const EMPTY_HELP_BODY: &str =
    "输入关键词开始搜索\n空格 / & 表示“且”，| 表示“或”\n支持 * 与 ?，引号可匹配词组";

#[derive(Clone, Copy)]
struct ResultColumns {
    name_width: usize,
    show_size: bool,
    show_modified: bool,
}

impl ResultColumns {
    fn for_width(width: usize) -> Self {
        // `D  ` consumes three cells. Optional data is separated by exactly
        // two cells: `D  <path>  <size:>8  <timestamp:19>`.
        // Keep at least 13 cells for the full path before showing all metadata.
        if width >= 48 {
            Self {
                name_width: width - 35,
                show_size: true,
                show_modified: true,
            }
        } else if width >= 24 {
            Self {
                name_width: width - 13,
                show_size: true,
                show_modified: false,
            }
        } else {
            Self {
                name_width: width.saturating_sub(3).max(1),
                show_size: false,
                show_modified: false,
            }
        }
    }
}

fn result_item(
    result: &SearchResult,
    highlights: &[Vec<char>],
    columns: ResultColumns,
    selected: bool,
) -> ListItem<'static> {
    let raw_path = result.path.to_string_lossy();
    let path = sanitize_terminal(&raw_path);
    let path = middle_ellipsis(&path, columns.name_width);
    let kind_style = if selected {
        Style::default()
            .fg(Color::Black)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Cyan)
    };
    let text_style = if selected {
        Style::default().fg(Color::Black)
    } else {
        Style::default()
    };
    let metadata_style = if selected {
        Style::default().fg(Color::Black)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let mut spans = vec![Span::styled(
        format!("{}  ", kind_code(&result.kind)),
        kind_style,
    )];
    spans.extend(highlighted_path_spans(&path, highlights, selected));
    let padding = columns
        .name_width
        .saturating_sub(UnicodeWidthStr::width(path.as_str()));
    spans.push(Span::styled(" ".repeat(padding), text_style));
    if columns.show_size {
        spans.push(Span::styled(
            format!("  {:>8}", format_size(result)),
            metadata_style,
        ));
    }
    if columns.show_modified {
        spans.push(Span::styled(
            format!("  {}", format_modified(result.modified)),
            metadata_style,
        ));
    }
    ListItem::new(Line::from(spans))
}

/// The query applies to the leaf name. Render the full path, but do not
/// highlight an identical word in a parent directory, which would suggest a
/// path-match that the search engine intentionally does not perform.
fn highlighted_path_spans(
    path: &str,
    literals: &[Vec<char>],
    selected: bool,
) -> Vec<Span<'static>> {
    let separator = std::path::MAIN_SEPARATOR;
    match path.rfind(separator) {
        Some(offset) => {
            let path_style = if selected {
                Style::default().fg(Color::Black)
            } else {
                Style::default()
            };
            let mut spans = vec![Span::styled(path[..=offset].to_owned(), path_style)];
            spans.extend(highlighted_spans(
                &path[offset + separator.len_utf8()..],
                literals,
                selected,
            ));
            spans
        }
        None => highlighted_spans(path, literals, selected),
    }
}

fn lowercase_char(character: char) -> char {
    character.to_lowercase().next().unwrap_or(character)
}

fn fold_highlight_literals(literals: &[Vec<char>]) -> Vec<Vec<char>> {
    literals
        .iter()
        .map(|literal| {
            literal
                .iter()
                .map(|&character| lowercase_char(character))
                .collect()
        })
        .collect()
}

fn highlighted_spans(value: &str, literals: &[Vec<char>], selected: bool) -> Vec<Span<'static>> {
    let characters = value.chars().collect::<Vec<_>>();
    if characters.is_empty() {
        return Vec::new();
    }
    let folded_value = characters
        .iter()
        .map(|&character| lowercase_char(character))
        .collect::<Vec<_>>();
    let mut mask = vec![false; characters.len()];
    for literal in literals {
        if literal.is_empty() || literal.len() > folded_value.len() {
            continue;
        }
        for start in 0..=folded_value.len() - literal.len() {
            if folded_value[start..start + literal.len()] == literal[..] {
                mask[start..start + literal.len()].fill(true);
            }
        }
    }
    let mut spans = Vec::new();
    let mut start = 0;
    while start < characters.len() {
        let highlighted = mask[start];
        let mut end = start + 1;
        while end < characters.len() && mask[end] == highlighted {
            end += 1;
        }
        let text = characters[start..end].iter().collect::<String>();
        let span = if highlighted {
            let style = if selected {
                Style::default()
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            } else {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            };
            Span::styled(text, style)
        } else if selected {
            Span::styled(text, Style::default().fg(Color::Black))
        } else {
            Span::raw(text)
        };
        spans.push(span);
        start = end;
    }
    spans
}

/// Keeps the beginning of a status message visible within `max_width` cells.
fn prefix_ellipsis(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_owned();
    }
    if max_width <= 1 {
        return "…".into();
    }
    let budget = max_width - 1;
    let mut output = String::new();
    let mut width = 0;
    for grapheme in text.graphemes(true) {
        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if width + grapheme_width > budget {
            break;
        }
        output.push_str(grapheme);
        width += grapheme_width;
    }
    output.push('…');
    output
}

/// Fits a display string by retaining both ends. Paths/names often carry their
/// useful extension or suffix at the end, so `…` is better than tail-only trim.
fn middle_ellipsis(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_owned();
    }
    if max_width <= 1 {
        return "…".into();
    }
    let budget = max_width - 1;
    let left_budget = budget.div_ceil(2);
    let right_budget = budget / 2;
    let graphemes = text.graphemes(true).collect::<Vec<_>>();
    let mut left = String::new();
    let mut left_width = 0;
    for grapheme in &graphemes {
        let width = UnicodeWidthStr::width(*grapheme);
        if left_width + width > left_budget {
            break;
        }
        left.push_str(grapheme);
        left_width += width;
    }
    let mut right_parts = Vec::new();
    let mut right_width = 0;
    for grapheme in graphemes.iter().rev() {
        let width = UnicodeWidthStr::width(*grapheme);
        if right_width + width > right_budget {
            break;
        }
        right_parts.push(*grapheme);
        right_width += width;
    }
    right_parts.reverse();
    format!("{left}…{}", right_parts.concat())
}

pub(super) fn draw(frame: &mut ratatui::Frame, app: &App) {
    let area = frame.area();
    if area.width < 24 || area.height < 7 {
        frame.render_widget(
            Paragraph::new("终端窗口过小（至少 24×7）")
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: true }),
            area,
        );
        return;
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .split(area);
    let title = match app.mode {
        Mode::Search => " 搜索（& / |，支持 * 与 ?，引号支持词组） ".to_owned(),
        Mode::Rename => {
            let from = app
                .rename_from
                .as_deref()
                .map(sanitize_terminal)
                .unwrap_or_else(|| "未选择文件".into());
            format!(" 重命名 {from}：输入新名称或完整路径并回车（Esc 取消） ")
        }
        Mode::ConfirmDelete => " 确认删除：按 y/回车确认，其他键取消 ".to_owned(),
    };
    let raw_input = match app.mode {
        Mode::Rename => app.rename.as_str(),
        _ => app.query.as_str(),
    };
    let sanitized_input = sanitize_terminal(raw_input);
    let input_width = chunks[0].width.saturating_sub(2) as usize;
    let visible_text = input_tail(&sanitized_input, input_width);
    frame.render_widget(
        Paragraph::new(visible_text.as_str())
            .block(Block::default().borders(Borders::ALL).title(title.as_str())),
        chunks[0],
    );

    let result_area = chunks[1];
    let result_title = if app.results.is_empty() {
        " 结果 ".to_owned()
    } else {
        let selected = app.selected.min(app.results.len() - 1);
        format!(
            " 结果 {}/{}{} · 排序:{} ",
            selected + 1,
            app.results.len(),
            if app.has_more { "+" } else { "" },
            sort_label(app.sort)
        )
    };
    if app.results.is_empty() {
        let message = if app.query.trim().is_empty() {
            EMPTY_HELP_BODY
        } else if app.searching {
            "搜索中…"
        } else {
            "没有匹配结果"
        };
        let inner_height = result_area.height.saturating_sub(2);
        let line_count = message.lines().count() as u16;
        let top_padding = inner_height.saturating_sub(line_count) / 2;
        let body = if top_padding == 0 {
            message.to_owned()
        } else {
            format!("{}{}", "\n".repeat(top_padding as usize), message)
        };
        frame.render_widget(
            Paragraph::new(body)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(result_title.as_str()),
                )
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: true }),
            result_area,
        );
    } else {
        let highlights = fold_highlight_literals(&highlight_literals(&app.query));
        let columns = ResultColumns::for_width(result_area.width.saturating_sub(2) as usize);
        let selected = app.selected.min(app.results.len() - 1);
        let visible_rows = result_area.height.saturating_sub(2).max(1) as usize;
        let offset = centered_list_offset(selected, app.results.len(), visible_rows);
        let end = (offset + visible_rows).min(app.results.len());
        let items = app.results[offset..end]
            .iter()
            .enumerate()
            .map(|(index, result)| {
                result_item(result, &highlights, columns, offset + index == selected)
            })
            .collect::<Vec<_>>();
        let mut state = ListState::default().with_offset(0);
        state.select(Some(selected.saturating_sub(offset)));
        frame.render_stateful_widget(
            List::new(items)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(result_title.as_str()),
                )
                .highlight_style(Style::default().bg(Color::Cyan).fg(Color::Black)),
            result_area,
            &mut state,
        );
    }

    let status_text = sanitize_terminal(&app.status);
    let width = chunks[2].width as usize;
    let status_line = prefix_ellipsis(&format!(" {status_text}"), width);
    let status = if width >= 32 {
        let hints = match app.mode {
            Mode::Search if width >= 115 => {
                "↑↓ 选择 · ↵ 打开 · F2 改名 · Del 删除 · Ctrl-Z 撤销 · Ctrl-S 排序 · Ctrl-U 清空 · Ctrl-W 删词 · Home/End · Esc 退出"
            }
            Mode::Search if width >= 64 => {
                "↑↓ 选择 · ↵ 打开 · F2 改名 · Del 删除 · Ctrl-Z 撤销 · Esc 退出"
            }
            Mode::Search => "Enter打开 F2改名 Del删 Esc退出",
            Mode::Rename if width >= 64 => "↵ 确认 · Esc 取消 · Ctrl-U 清空 · Backspace 删字",
            Mode::Rename => "↵确认 Esc取消 Ctrl-U清空",
            Mode::ConfirmDelete => "y/回车 确认 · 其他键取消",
        };
        format!(
            "{status_line}\n {}",
            prefix_ellipsis(hints, width.saturating_sub(2))
        )
    } else {
        status_line
    };
    frame.render_widget(Paragraph::new(status), chunks[2]);

    if app.mode == Mode::ConfirmDelete {
        let dialog_area = centered_dialog(frame.area());
        let path = app
            .confirm_delete_path
            .clone()
            .or_else(|| app.selected_path())
            .unwrap_or_default();
        let path = sanitize_terminal(&path);
        let path = middle_ellipsis(&path, dialog_area.width.saturating_sub(2) as usize);
        frame.render_widget(Clear, dialog_area);
        frame.render_widget(
            Paragraph::new(format!(
                "将移入回收站（可按 Ctrl-Z 撤销）。\n{path}\n按 y 或 Enter 确认；其他键取消。"
            ))
            .block(Block::default().borders(Borders::ALL).title(" 删除确认 "))
            .wrap(Wrap { trim: true }),
            dialog_area,
        );
    }
    let cursor_area = chunks[0];
    if app.mode != Mode::ConfirmDelete {
        let cursor_x = cursor_area.x + 1 + UnicodeWidthStr::width(visible_text.as_str()) as u16;
        frame.set_cursor_position((cursor_x, cursor_area.y + 1));
    }
}

/// Keeps selection in the middle of the list wherever possible. At the first
/// and last page the offset is clamped so the viewport remains filled rather
/// than showing blank rows below the final item.
fn centered_list_offset(selected: usize, item_count: usize, visible_rows: usize) -> usize {
    if item_count <= visible_rows || visible_rows == 0 {
        return 0;
    }
    let middle = visible_rows / 2;
    selected
        .saturating_sub(middle)
        .min(item_count.saturating_sub(visible_rows))
}

/// Centers a dialog that is large enough for the delete prompt and a wrapped
/// path on normal terminals, shrinking only when the terminal itself is small.
fn centered_dialog(area: Rect) -> Rect {
    let width = area.width.saturating_sub(4).clamp(20, 78).min(area.width);
    let height = area.height.saturating_sub(2).clamp(5, 8).min(area.height);
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flashfind::Kind;
    use std::path::PathBuf;

    #[test]
    fn result_columns_drop_metadata_before_filename() {
        let wide = ResultColumns::for_width(80);
        assert!(wide.show_size && wide.show_modified);
        let medium = ResultColumns::for_width(40);
        assert!(medium.show_size && !medium.show_modified);
        let narrow = ResultColumns::for_width(15);
        assert!(!narrow.show_size && !narrow.show_modified);
        assert_eq!(
            middle_ellipsis("very-long-report-name.txt", 12),
            "very-l…e.txt"
        );
    }

    #[test]
    fn formats_compact_metadata() {
        let file = SearchResult {
            path: PathBuf::from("report.txt"),
            kind: Kind::File,
            size: 1_572_864,
            modified: Some(0),
        };
        assert_eq!(format_size(&file), "1.5 MiB");
        let modified = format_modified(file.modified);
        assert_eq!(modified.len(), 19);
        assert!(modified.starts_with("1970-01-01"));
        let directory = SearchResult {
            kind: Kind::Directory,
            ..file
        };
        assert_eq!(format_size(&directory), "-");
    }

    #[test]
    fn keeps_selection_centered_except_at_list_edges() {
        assert_eq!(centered_list_offset(0, 100, 11), 0);
        assert_eq!(centered_list_offset(5, 100, 11), 0);
        assert_eq!(centered_list_offset(40, 100, 11), 35);
        assert_eq!(centered_list_offset(99, 100, 11), 89);
        assert_eq!(centered_list_offset(3, 4, 11), 0);
    }

    #[test]
    fn status_truncation_keeps_the_prefix_and_dialog_fits_content() {
        assert_eq!(prefix_ellipsis("abcdef", 4), "abc…");
        assert_eq!(prefix_ellipsis("报告结果", 5), "报告…");
        assert_eq!(prefix_ellipsis("short", 10), "short");

        let dialog = centered_dialog(Rect::new(0, 0, 80, 24));
        assert_eq!((dialog.width, dialog.height), (76, 8));
        assert_eq!((dialog.x, dialog.y), (2, 8));
        let tiny = centered_dialog(Rect::new(0, 0, 24, 7));
        assert!(tiny.x + tiny.width <= 24 && tiny.y + tiny.height <= 7);
    }

    #[test]
    fn delete_confirmation_renders_path_and_prompt_without_panicking() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut app = App::new();
        app.query = "q".into();
        app.results = vec![SearchResult {
            path: PathBuf::from("/tmp/evil\x1b[2Jname.txt"),
            kind: Kind::File,
            size: 1,
            modified: None,
        }];
        app.confirm_delete_path = Some("/tmp/evil\x1b[2Jname.txt".into());
        app.mode = Mode::ConfirmDelete;
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        let compact = rendered.replace(' ', "");
        assert!(compact.contains("删除确认"), "{rendered}");
        assert!(compact.contains("将移入回收站"), "{rendered}");
        assert!(compact.contains("\\u{1b}[2Jname.txt"), "{rendered}");
        assert!(!rendered.contains('\x1b'));
    }

    #[test]
    fn highlights_case_insensitively_and_skips_literals_longer_than_value() {
        let literals = fold_highlight_literals(&[
            "REPORT".chars().collect::<Vec<_>>(),
            "much-longer-than-value".chars().collect::<Vec<_>>(),
        ]);
        let spans = highlighted_spans("Report.PDF", &literals, false);
        assert_eq!(
            spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
            "Report.PDF"
        );
        assert_eq!(spans[0].content.as_ref(), "Report");
        assert_eq!(spans[0].style.fg, Some(Color::Yellow));
        assert!(spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD | Modifier::UNDERLINED));
        assert_eq!(spans[1].content.as_ref(), ".PDF");
        assert_eq!(spans[1].style.fg, None);

        let selected = highlighted_spans("Report", &literals[..1], true);
        assert_eq!(selected[0].style.fg, Some(Color::Black));
        assert!(selected[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD | Modifier::UNDERLINED));
    }

    #[test]
    fn highlights_only_the_leaf_name_after_the_last_separator() {
        let literals = vec!["report".chars().collect::<Vec<_>>()];
        let spans = highlighted_path_spans("/tmp/report/report.txt", &literals, false);
        assert_eq!(spans[0].content.as_ref(), "/tmp/report/");
        assert_ne!(spans[0].style.fg, Some(Color::Yellow));
        let leaf = spans[1..]
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert_eq!(leaf, "report.txt");
        assert!(spans[1..]
            .iter()
            .any(|span| span.content.as_ref() == "report" && span.style.fg == Some(Color::Yellow)));
    }

    #[test]
    fn draws_tiny_and_minimum_terminals_without_panicking() {
        use ratatui::{backend::TestBackend, Terminal};
        let app = App::new();
        for (width, height) in [(10, 3), (23, 10), (24, 7), (24, 8), (80, 24)] {
            let backend = TestBackend::new(width, height);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|frame| draw(frame, &app)).unwrap();
        }
    }

    fn draw_text(app: &App, width: u16, height: u16) -> String {
        use ratatui::{backend::TestBackend, Terminal};
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn narrow_terminals_keep_a_compact_key_hint_visible() {
        let app = App::new();
        let rendered = draw_text(&app, 40, 12).replace(' ', "");
        assert!(rendered.contains("Enter打开"), "{rendered}");
        assert!(rendered.contains("F2改名"), "{rendered}");
        assert!(rendered.contains("Esc退出"), "{rendered}");
    }

    #[test]
    fn delete_dialog_keeps_prompt_and_path_ends_for_long_paths() {
        let mut app = App::new();
        app.query = "q".into();
        let path = format!("/tmp/{}/very-long-target-suffix.txt", "segment".repeat(60));
        app.confirm_delete_path = Some(path);
        app.mode = Mode::ConfirmDelete;
        let rendered = draw_text(&app, 70, 16).replace(' ', "");
        assert!(rendered.contains("删除确认"), "{rendered}");
        assert!(
            rendered.contains("very-long-target-suffix.txt"),
            "{rendered}"
        );
        assert!(
            rendered.contains("按y或Enter确认；其他键取消"),
            "{rendered}"
        );
        assert!(rendered.contains('…'), "{rendered}");
    }
}
