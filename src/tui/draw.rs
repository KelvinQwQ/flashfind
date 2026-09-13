//! Result list rendering and responsive column layout.

use flashfind::SearchResult;
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::input::{highlight_literals, input_tail};
use super::{App, Mode};
use crate::format::{format_modified, format_size, kind_code};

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
    let path = result.path.to_string_lossy().into_owned();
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

fn highlighted_spans(value: &str, literals: &[Vec<char>], selected: bool) -> Vec<Span<'static>> {
    let characters = value.chars().collect::<Vec<_>>();
    let mut mask = vec![false; characters.len()];
    for literal in literals {
        if literal.is_empty() || literal.len() > characters.len() {
            continue;
        }
        for start in 0..=characters.len() - literal.len() {
            if characters[start..start + literal.len()]
                .iter()
                .zip(literal)
                .all(|(value, needle)| value.to_lowercase().eq(needle.to_lowercase()))
            {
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
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .split(frame.area());
    let title = match app.mode {
        Mode::Search => " 搜索（& / |，支持 * 与 ?，引号支持词组） ",
        Mode::Rename => " 重命名：输入文件名并回车（也可输入完整路径） ",
        Mode::ConfirmDelete => " 确认删除：按 y/回车确认，其他键取消 ",
    };
    let text = match app.mode {
        Mode::Rename => &app.rename,
        _ => &app.query,
    };
    let input_width = chunks[0].width.saturating_sub(2) as usize;
    let visible_text = input_tail(text, input_width);
    frame.render_widget(
        Paragraph::new(visible_text.as_str())
            .block(Block::default().borders(Borders::ALL).title(title)),
        chunks[0],
    );
    let highlights = highlight_literals(&app.query);
    let columns = ResultColumns::for_width(chunks[1].width.saturating_sub(2) as usize);
    let items = app
        .results
        .iter()
        .enumerate()
        .map(|(index, result)| result_item(result, &highlights, columns, index == app.selected))
        .collect::<Vec<_>>();
    let visible_rows = chunks[1].height.saturating_sub(2).max(1) as usize;
    let offset = centered_list_offset(app.selected, app.results.len(), visible_rows);
    let mut state = ListState::default().with_offset(offset);
    if !app.results.is_empty() {
        state.select(Some(app.selected));
    }
    frame.render_stateful_widget(
        List::new(items)
            .block(Block::default().borders(Borders::ALL))
            .highlight_style(Style::default().bg(Color::Cyan).fg(Color::Black)),
        chunks[1],
        &mut state,
    );
    frame.render_widget(
        Paragraph::new(format!(
            " {}  │ ↑↓ 选择 · ↵ 打开 · F2 改名 · Del 删除 · Ctrl-Z 撤销 · Ctrl-S 排序 · Esc 退出",
            app.status
        ))
        .wrap(Wrap { trim: true }),
        chunks[2],
    );
    if app.mode == Mode::ConfirmDelete {
        let area = centered_rect(66, 20, frame.area());
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new("将移入回收站（可按 Ctrl-Z 撤销）。\n按 y 或 Enter 确认；其他键取消。")
                .block(Block::default().borders(Borders::ALL).title(" 删除确认 "))
                .wrap(Wrap { trim: true }),
            area,
        );
    }
    let cursor_area = chunks[0];
    if app.mode != Mode::ConfirmDelete {
        frame.set_cursor_position((
            cursor_area.x + 1 + UnicodeWidthStr::width(visible_text.as_str()) as u16,
            cursor_area.y + 1,
        ));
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

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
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
}
