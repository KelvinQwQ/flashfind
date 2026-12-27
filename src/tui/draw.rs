//! Result list rendering and responsive column layout.

use flashfind::SearchResult;
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use std::ffi::OsStr;
use std::sync::LazyLock;
use std::time::Duration;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::input::{highlight_literals, input_tail};
use super::{sort_arrow, sort_label, App, Mode, StatusKind};
use crate::format::{format_modified, format_size, kind_code, sanitize_terminal};

const EMPTY_QUERY_TITLE: &str = "搜索文件、目录与符号链接";
const COMPACT_SEARCH_MAX_HEIGHT: u16 = 19;
/// A one-cell selection gutter, one kind cell, and two cells before the path.
const PANEL_PREFIX_WIDTH: usize = 5;
const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Semantic colors and modifiers for the TUI.
///
/// Non-selected text uses the terminal's default colors (Reset), so the
/// palette follows the user's terminal theme. Selection uses reverse video
/// rather than a hard-coded background, and `NO_COLOR`/`TERM=dumb` disable all
/// color while keeping text and modifiers (dim, bold, underline, reverse).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Theme {
    color: bool,
}

impl Theme {
    fn detect() -> Self {
        static COLOR_ENABLED: LazyLock<bool> = LazyLock::new(|| {
            !env_disables_color(
                std::env::var_os("NO_COLOR").as_deref(),
                std::env::var_os("TERM").as_deref(),
            )
        });
        Self {
            color: *COLOR_ENABLED,
        }
    }

    #[cfg(test)]
    fn with_color(color: bool) -> Self {
        Self { color }
    }

    fn paint(&self, color: Color) -> Style {
        if self.color {
            Style::default().fg(color)
        } else {
            Style::default()
        }
    }

    fn accent(&self) -> Style {
        self.paint(Color::Cyan)
    }

    fn accent_bold(&self) -> Style {
        self.accent().add_modifier(Modifier::BOLD)
    }

    fn directory(&self) -> Style {
        self.paint(Color::Cyan)
    }

    fn symlink(&self) -> Style {
        self.paint(Color::Magenta)
    }

    fn matched(&self) -> Style {
        self.paint(Color::Yellow)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    }

    fn selected(&self) -> Style {
        Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
    }

    fn muted(&self) -> Style {
        Style::default().add_modifier(Modifier::DIM)
    }

    fn border(&self) -> Style {
        self.paint(Color::DarkGray)
    }

    fn active_border(&self) -> Style {
        if self.color {
            self.accent()
        } else {
            Style::default().add_modifier(Modifier::BOLD)
        }
    }

    fn title(&self) -> Style {
        self.accent_bold()
    }

    fn key(&self) -> Style {
        self.accent_bold()
    }

    fn success(&self) -> Style {
        self.paint(Color::Green).add_modifier(Modifier::BOLD)
    }

    fn warning(&self) -> Style {
        self.paint(Color::Yellow).add_modifier(Modifier::BOLD)
    }

    fn error(&self) -> Style {
        self.paint(Color::Red).add_modifier(Modifier::BOLD)
    }

    fn status(&self, kind: StatusKind, busy: bool) -> Style {
        if busy {
            return self.accent_bold();
        }
        match kind {
            StatusKind::Info => Style::default(),
            StatusKind::Success => self.success(),
            StatusKind::Warning => self.warning(),
            StatusKind::Error => self.error(),
        }
    }
}

fn env_disables_color(no_color: Option<&OsStr>, term: Option<&OsStr>) -> bool {
    no_color.is_some_and(|value| !value.is_empty()) || term == Some(OsStr::new("dumb"))
}

#[derive(Clone, Copy)]
struct ResultColumns {
    name_width: usize,
    show_size: bool,
    show_modified: bool,
}

impl ResultColumns {
    fn for_width(width: usize) -> Self {
        // Prefix `▌ D  ` consumes five cells. Optional data is separated by
        // exactly two cells: `<name>  <size:>8  <timestamp:19>`.
        // Keep at least 12 cells for the full path before showing all metadata.
        if width >= 48 {
            Self {
                name_width: width.saturating_sub(PANEL_PREFIX_WIDTH + 10 + 21),
                show_size: true,
                show_modified: true,
            }
        } else if width >= 24 {
            Self {
                name_width: width.saturating_sub(PANEL_PREFIX_WIDTH + 10),
                show_size: true,
                show_modified: false,
            }
        } else {
            Self {
                name_width: width.saturating_sub(PANEL_PREFIX_WIDTH).max(1),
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
    theme: Theme,
) -> ListItem<'static> {
    ListItem::new(Line::from(result_spans(
        result, highlights, columns, selected, theme,
    )))
}

fn result_spans(
    result: &SearchResult,
    highlights: &[Vec<char>],
    columns: ResultColumns,
    selected: bool,
    theme: Theme,
) -> Vec<Span<'static>> {
    let raw_path = result.path.to_string_lossy();
    let path = sanitize_terminal(&raw_path);
    let path = middle_ellipsis(&path, columns.name_width);
    let gutter = if selected { "▌ " } else { "  " };
    let kind_style = if selected {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        match result.kind {
            flashfind::Kind::Directory => theme.directory(),
            flashfind::Kind::Symlink => theme.symlink(),
            flashfind::Kind::File | flashfind::Kind::Other => Style::default(),
        }
    };
    let metadata_style = if selected {
        Style::default()
    } else {
        theme.muted()
    };
    let mut spans = vec![
        Span::styled(gutter.to_owned(), Style::default()),
        Span::styled(format!("{}  ", kind_code(&result.kind)), kind_style),
    ];
    spans.extend(highlighted_path_spans(&path, highlights, theme, selected));
    let padding = columns
        .name_width
        .saturating_sub(UnicodeWidthStr::width(path.as_str()));
    spans.push(Span::raw(" ".repeat(padding)));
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
    spans
}

/// The query applies to the leaf name. Render the full path, but do not
/// highlight an identical word in a parent directory, which would suggest a
/// path-match that the search engine intentionally does not perform.
fn highlighted_path_spans(
    path: &str,
    literals: &[Vec<char>],
    theme: Theme,
    selected: bool,
) -> Vec<Span<'static>> {
    let separator = std::path::MAIN_SEPARATOR;
    let parent_style = if selected {
        Style::default()
    } else {
        theme.muted()
    };
    let leaf_style = Style::default().add_modifier(Modifier::BOLD);
    match path.rfind(separator) {
        Some(offset) => {
            let mut spans = vec![Span::styled(path[..=offset].to_owned(), parent_style)];
            spans.extend(highlighted_spans(
                &path[offset + separator.len_utf8()..],
                literals,
                theme,
                selected,
                leaf_style,
            ));
            spans
        }
        None => highlighted_spans(path, literals, theme, selected, leaf_style),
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

fn highlighted_spans(
    value: &str,
    literals: &[Vec<char>],
    theme: Theme,
    selected: bool,
    base_style: Style,
) -> Vec<Span<'static>> {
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
    let highlight_style = if selected {
        Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    } else {
        theme.matched()
    };
    let mut spans = Vec::new();
    let mut start = 0;
    while start < characters.len() {
        let highlighted = mask[start];
        let mut end = start + 1;
        while end < characters.len() && mask[end] == highlighted {
            end += 1;
        }
        let text = characters[start..end].iter().collect::<String>();
        spans.push(Span::styled(
            text,
            if highlighted {
                highlight_style
            } else {
                base_style
            },
        ));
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
    draw_with_theme(frame, app, Theme::detect());
}

fn draw_with_theme(frame: &mut ratatui::Frame, app: &App, theme: Theme) {
    let area = frame.area();
    if area.width < 24 || area.height < 7 {
        frame.render_widget(
            Paragraph::new("终端窗口过小（至少 24×7）")
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: true })
                .style(theme.warning()),
            area,
        );
        return;
    }
    let compact_search = area.height < COMPACT_SEARCH_MAX_HEIGHT;
    let search_height = if compact_search { 1 } else { 3 };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(search_height),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .split(area);

    let raw_input = match app.mode {
        Mode::Rename => app.rename.as_str(),
        _ => app.query.as_str(),
    };
    let sanitized_input = sanitize_terminal(raw_input);
    let compact_prefix = match app.mode {
        Mode::Rename => " 改名 › ",
        _ => " / ",
    };
    let input_prefix = if compact_search { compact_prefix } else { "" };
    let prefix_width = UnicodeWidthStr::width(input_prefix);
    // Keep one cell for the terminal cursor when the input fills its area.
    let input_width = if compact_search {
        (area.width as usize).saturating_sub(prefix_width + 1)
    } else {
        chunks[0].width.saturating_sub(3) as usize
    };
    let visible_text = input_tail(&sanitized_input, input_width);

    let input_active = matches!(app.mode, Mode::Search | Mode::Rename);
    if compact_search {
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(input_prefix, theme.accent_bold()),
                Span::raw(visible_text.as_str()),
            ])),
            chunks[0],
        );
    } else {
        let input_title = match app.mode {
            Mode::Rename => " 重命名 · Esc 取消 ".to_owned(),
            _ => " 搜索 ".to_owned(),
        };
        let border = if input_active {
            theme.active_border()
        } else {
            theme.border()
        };
        let title_style = if input_active {
            theme.title()
        } else {
            theme.muted().add_modifier(Modifier::BOLD)
        };
        frame.render_widget(
            Paragraph::new(visible_text.as_str()).block(panel_block(
                input_title,
                border,
                title_style,
            )),
            chunks[0],
        );
    }

    let result_area = chunks[1];
    let result_title = result_title(app, result_area.width as usize);
    let result_block = panel_block(
        result_title,
        theme.border(),
        theme.muted().add_modifier(Modifier::BOLD),
    );
    if app.results.is_empty() {
        let inner_width = result_area.width.saturating_sub(2) as usize;
        let inner_height = result_area.height.saturating_sub(2);
        let lines = empty_state_lines(app, inner_width, theme);
        let line_count = lines.len() as u16;
        let top_padding = inner_height.saturating_sub(line_count) / 2;
        let mut body = Vec::with_capacity(lines.len() + top_padding as usize);
        for _ in 0..top_padding {
            body.push(Line::from(""));
        }
        body.extend(lines);
        frame.render_widget(
            Paragraph::new(body)
                .block(result_block)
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
                result_item(
                    result,
                    &highlights,
                    columns,
                    offset + index == selected,
                    theme,
                )
            })
            .collect::<Vec<_>>();
        let mut state = ListState::default().with_offset(0);
        state.select(Some(selected.saturating_sub(offset)));
        frame.render_stateful_widget(
            List::new(items)
                .block(result_block)
                .highlight_style(theme.selected()),
            result_area,
            &mut state,
        );
    }

    let width = chunks[2].width as usize;
    let status_line = if app.mode == Mode::Rename && app.rename_from.is_some() {
        rename_path_line(app.rename_from.as_deref().unwrap_or_default(), width, theme)
    } else {
        status_line(app, width, theme)
    };
    let mut status_lines = vec![status_line];
    if width >= 32 {
        let hints = hint_for_mode(app.mode, width);
        status_lines.push(Line::from(Span::styled(
            format!(" {}", prefix_ellipsis(hints, width.saturating_sub(2))),
            theme.muted(),
        )));
    }
    frame.render_widget(Paragraph::new(Text::from(status_lines)), chunks[2]);

    if app.mode == Mode::ConfirmDelete {
        draw_delete_dialog(frame, app, theme);
    }
    if app.mode == Mode::Help {
        draw_help_dialog(frame, theme, area.height);
    }
    if !matches!(app.mode, Mode::ConfirmDelete | Mode::Help) {
        let text_width = UnicodeWidthStr::width(visible_text.as_str()) as u16;
        let (cursor_x, cursor_y) = if compact_search {
            (chunks[0].x + prefix_width as u16 + text_width, chunks[0].y)
        } else {
            (chunks[0].x + 1 + text_width, chunks[0].y + 1)
        };
        frame.set_cursor_position((cursor_x, cursor_y));
    }
}

fn panel_block(title: String, border_style: Style, title_style: Style) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .title(Line::from(Span::styled(title, title_style)))
}

fn result_title(app: &App, width: usize) -> String {
    if app.results.is_empty() {
        return " 结果 ".to_owned();
    }
    let selected = app.selected.min(app.results.len() - 1);
    let more = if app.has_more { "+" } else { "" };
    if width < 32 {
        format!(" 结果 {}/{}{} ", selected + 1, app.results.len(), more)
    } else {
        format!(
            " 结果 {}/{}{} · {} {} ",
            selected + 1,
            app.results.len(),
            more,
            sort_label(app.sort),
            sort_arrow(app.sort)
        )
    }
}

fn empty_state_lines(app: &App, width: usize, theme: Theme) -> Vec<Line<'static>> {
    if app.query.trim().is_empty() {
        let mut lines = vec![Line::from(Span::styled(EMPTY_QUERY_TITLE, theme.title()))];
        lines.push(Line::from(""));
        if width >= 64 {
            lines.push(Line::from(vec![
                Span::styled("试试  ", theme.accent_bold()),
                Span::raw("report & 2024   ·   *.pdf | *.docx   ·   \"季度 报告\""),
            ]));
        } else {
            lines.push(Line::from(Span::styled("试试", theme.accent_bold())));
            lines.push(Line::from("report & 2024  ·  *.pdf | *.docx"));
            lines.push(Line::from("\"季度 报告\""));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "空格 / & 表示“且”，| 表示“或”",
            theme.muted(),
        )));
        lines.push(Line::from(Span::styled(
            "支持 * 与 ?，引号可匹配词组",
            theme.muted(),
        )));
        lines.push(Line::from(Span::styled(
            "按 F1 查看完整语法与快捷键",
            theme.accent_bold(),
        )));
        return lines;
    }
    if app.searching {
        let spinner = spinner_frame(app.activity_started.elapsed());
        return vec![Line::from(Span::styled(
            format!("{spinner} 搜索中…"),
            theme.accent_bold(),
        ))];
    }
    if app.status_kind == StatusKind::Error {
        let message = sanitize_terminal(&app.status);
        return vec![Line::from(Span::styled(
            format!("✗ {message}"),
            theme.error(),
        ))];
    }
    let mut lines = vec![Line::from(Span::styled("没有匹配结果", theme.title()))];
    lines.push(Line::from(""));
    if width >= 48 {
        lines.push(Line::from(Span::styled(
            "试试减少关键词，或检查 & / | 与引号配对",
            theme.muted(),
        )));
    } else {
        lines.push(Line::from(Span::styled("试试减少关键词", theme.muted())));
        lines.push(Line::from(Span::styled(
            "检查 & / | 与引号配对",
            theme.muted(),
        )));
    }
    lines.push(Line::from(Span::styled(
        "按 F1 查看搜索语法",
        theme.accent_bold(),
    )));
    lines
}

fn spinner_frame(elapsed: Duration) -> &'static str {
    let index = (elapsed.as_millis() / 90) as usize % SPINNER_FRAMES.len();
    SPINNER_FRAMES[index]
}

fn status_line(app: &App, width: usize, theme: Theme) -> Line<'static> {
    let busy = app.animating() && app.status_kind == StatusKind::Info;
    let (glyph, style) = if busy {
        (
            Some(spinner_frame(app.activity_started.elapsed())),
            theme.status(app.status_kind, true),
        )
    } else {
        match app.status_kind {
            StatusKind::Info => (None, theme.status(app.status_kind, false)),
            StatusKind::Success => (Some("✓"), theme.status(app.status_kind, false)),
            StatusKind::Warning => (Some("!"), theme.status(app.status_kind, false)),
            StatusKind::Error => (Some("✗"), theme.status(app.status_kind, false)),
        }
    };
    let raw = sanitize_terminal(&app.status);
    let prefix = match glyph {
        Some(glyph) => format!(" {glyph} {raw}"),
        None => format!(" {raw}"),
    };
    Line::from(Span::styled(prefix_ellipsis(&prefix, width), style))
}

fn rename_path_line(from: &str, width: usize, theme: Theme) -> Line<'static> {
    let label = " 原路径: ";
    let label_width = UnicodeWidthStr::width(label);
    let budget = width.saturating_sub(label_width + 1).max(1);
    let path = middle_ellipsis(&sanitize_terminal(from), budget);
    Line::from(vec![
        Span::styled(label.to_owned(), theme.accent_bold()),
        Span::raw(path),
    ])
}

fn hint_for_mode(mode: Mode, width: usize) -> &'static str {
    let candidates: &[&'static str] = match mode {
        Mode::Search => &[
            "↑↓ 选择 · ↵ 打开 · F2 改名 · Del 删除 · Ctrl-Z 撤销 · Ctrl-S 排序 · Ctrl-U 清空 · Ctrl-W 删词 · F1 帮助 · Esc 退出",
            "↑↓ 选择 · ↵ 打开 · F2 改名 · Del 删除 · Ctrl-Z 撤销 · F1 帮助 · Esc 退出",
            "Enter打开 F2改名 Del删 F1帮助 Esc退出",
            "Enter打开 F2改名 Del删 Esc退出",
        ],
        Mode::Rename => &[
            "↵ 确认 · Esc 取消 · Ctrl-U 清空 · Backspace 删字",
            "↵确认 Esc取消 Ctrl-U清空",
            "↵确认 Esc取消",
        ],
        Mode::ConfirmDelete => &["y/Enter 确认 · Esc 取消"],
        Mode::Help => &["F1 / Esc / Enter 关闭帮助"],
    };
    let budget = width.saturating_sub(2);
    candidates
        .iter()
        .copied()
        .find(|hint| UnicodeWidthStr::width(*hint) <= budget)
        .unwrap_or_else(|| candidates.last().copied().unwrap_or(""))
}

fn draw_delete_dialog(frame: &mut ratatui::Frame, app: &App, theme: Theme) {
    let dialog_area = centered_dialog(frame.area());
    let raw_path = app
        .confirm_delete_path
        .clone()
        .or_else(|| app.selected_path())
        .unwrap_or_default();
    let path = sanitize_terminal(&raw_path);
    let path = fit_delete_path(&path, dialog_area.width.saturating_sub(2) as usize);
    let path_line = || Line::from(styled_path_spans(&path, theme));
    let full_message = || {
        Line::from(Span::styled(
            "将移入回收站（可按 Ctrl-Z 撤销）",
            theme.warning(),
        ))
    };
    let short_message = || Line::from(Span::styled("将移入回收站", theme.warning()));
    let full_prompt = || {
        Line::from(vec![
            Span::styled("[y/Enter]", theme.key()),
            Span::raw(" 确认   "),
            Span::styled("[Esc]", theme.key()),
            Span::raw(" 取消"),
        ])
    };
    let short_prompt = || {
        Line::from(vec![
            Span::styled("Enter", theme.key()),
            Span::raw("确认  "),
            Span::styled("Esc", theme.key()),
            Span::raw("取消"),
        ])
    };
    let inner_height = dialog_area.height.saturating_sub(2);
    let lines = if inner_height >= 6 {
        vec![
            Line::from(""),
            full_message(),
            Line::from(""),
            path_line(),
            Line::from(""),
            full_prompt(),
        ]
    } else if inner_height == 5 {
        vec![
            Line::from(""),
            full_message(),
            path_line(),
            Line::from(""),
            full_prompt(),
        ]
    } else if inner_height == 4 {
        vec![full_message(), path_line(), Line::from(""), full_prompt()]
    } else {
        vec![short_message(), path_line(), short_prompt()]
    };
    let block = panel_block(" 删除确认 ".to_owned(), theme.error(), theme.error());
    // Clear the whole frame rather than only the dialog rectangle, otherwise
    // the selected row and border fragments peek out beside the modal.
    frame.render_widget(Clear, frame.area());
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
        dialog_area,
    );
}

/// Fits the delete-dialog path. When a narrow dialog would slice through the
/// leaf name itself, prefer showing the complete leaf rather than a fragment
/// of the basename with an unhelpful parent prefix; otherwise keep both path
/// ends with a middle ellipsis.
fn fit_delete_path(path: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(path) <= max_width {
        return path.to_owned();
    }
    let leaf = path
        .rsplit(std::path::MAIN_SEPARATOR)
        .next()
        .unwrap_or(path);
    let leaf_width = UnicodeWidthStr::width(leaf);
    if !leaf.is_empty() && leaf_width <= max_width && leaf_width * 2 > max_width {
        return leaf.to_owned();
    }
    middle_ellipsis(path, max_width)
}

fn styled_path_spans(path: &str, theme: Theme) -> Vec<Span<'static>> {
    let separator = std::path::MAIN_SEPARATOR;
    let leaf_style = Style::default().add_modifier(Modifier::BOLD);
    match path.rfind(separator) {
        Some(offset) => vec![
            Span::styled(path[..=offset].to_owned(), theme.muted()),
            Span::styled(path[offset + separator.len_utf8()..].to_owned(), leaf_style),
        ],
        None => vec![Span::styled(path.to_owned(), leaf_style)],
    }
}

fn draw_help_dialog(frame: &mut ratatui::Frame, theme: Theme, terminal_height: u16) {
    let dialog_area = centered_help(frame.area());
    let block = panel_block(
        " 帮助 · F1 / Esc 关闭 ".to_owned(),
        theme.active_border(),
        theme.title(),
    );
    frame.render_widget(Clear, frame.area());
    frame.render_widget(
        Paragraph::new(help_lines(theme, terminal_height < 20))
            .block(block)
            .wrap(Wrap { trim: false }),
        dialog_area,
    );
}

fn help_lines(theme: Theme, compact: bool) -> Vec<Line<'static>> {
    if compact {
        return vec![
            Line::from(Span::styled("搜索语法", theme.title())),
            Line::from("  &/空格 且 · | 或 · * ? 通配"),
            Line::from("  \"引号\" 词组 · ( ) 分组"),
            Line::from(Span::styled("快捷键", theme.title())),
            Line::from("  ↵打开 · Shift+↵目录 · F2改名"),
            Line::from("  Del删除 Ctrl-Z撤销 Ctrl-S排序"),
            Line::from("  Ctrl-U/W清空/删词 · F1/Esc关闭"),
        ];
    }
    vec![
        Line::from(Span::styled("搜索语法", theme.title())),
        help_entry("空格 / &", "“且”运算，所有词都需匹配", theme),
        help_entry("|", "“或”运算，匹配任一词即可", theme),
        help_entry("*  ?", "通配符；\"引号\" 匹配完整词组", theme),
        help_entry("( )", "改变优先级，最多 64 层嵌套", theme),
        Line::from(""),
        Line::from(Span::styled("快捷键", theme.title())),
        help_entry("↑/↓ PgUp/PgDn Home/End", "移动选择", theme),
        help_entry("Enter / Shift+Enter", "打开 / 打开所在目录", theme),
        help_entry("F2 / Delete", "重命名 / 移入回收站（Ctrl-Z 撤销）", theme),
        help_entry("Ctrl-S", "切换排序：相关度 → 名称 → 大小 → 时间", theme),
        help_entry(
            "Ctrl-U / Ctrl-W / Ctrl-H",
            "清空查询 / 删除词 / 删除字",
            theme,
        ),
        help_entry("F1 / Esc / Ctrl-C", "帮助 / 退出", theme),
        Line::from(""),
        Line::from(vec![
            Span::styled("排序方向  ", theme.muted()),
            Span::raw("相关度 ↓ · 名称 ↑ · 大小 ↓ · 时间 ↓"),
        ]),
    ]
}

fn help_entry(key: &'static str, description: &'static str, theme: Theme) -> Line<'static> {
    const KEY_COLUMN_WIDTH: usize = 27;
    let padding = KEY_COLUMN_WIDTH.saturating_sub(UnicodeWidthStr::width(key));
    Line::from(vec![
        Span::styled(format!("  {key}{}", " ".repeat(padding)), theme.key()),
        Span::raw(description),
    ])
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
    let width = area.width.saturating_sub(4).clamp(24, 78).min(area.width);
    let height = area.height.saturating_sub(2).clamp(5, 8).min(area.height);
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
}

fn centered_help(area: Rect) -> Rect {
    let width = area.width.saturating_sub(4).clamp(24, 78).min(area.width);
    let height = area.height.saturating_sub(2).clamp(5, 18).min(area.height);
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

    fn result(path: &str, kind: Kind) -> SearchResult {
        SearchResult {
            path: PathBuf::from(path),
            kind,
            size: 1024,
            modified: Some(0),
        }
    }

    fn draw_text(app: &App, width: u16, height: u16) -> String {
        use ratatui::{backend::TestBackend, Terminal};
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw_with_theme(frame, app, Theme::with_color(true)))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn span_text(spans: &[Span<'_>]) -> String {
        spans.iter().map(|span| span.content.as_ref()).collect()
    }

    #[test]
    fn result_columns_drop_metadata_before_filename() {
        let wide = ResultColumns::for_width(80);
        assert!(wide.show_size && wide.show_modified);
        assert_eq!(wide.name_width, 44);
        let medium = ResultColumns::for_width(40);
        assert!(medium.show_size && !medium.show_modified);
        assert_eq!(medium.name_width, 25);
        let narrow = ResultColumns::for_width(15);
        assert!(!narrow.show_size && !narrow.show_modified);
        assert_eq!(narrow.name_width, 10);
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
        let help = centered_help(Rect::new(0, 0, 80, 24));
        assert_eq!((help.width, help.height), (76, 18));
    }

    #[test]
    fn delete_confirmation_renders_path_and_prompt_without_panicking() {
        let mut app = App::new();
        app.query = "q".into();
        app.results = vec![result("/tmp/evil\x1b[2Jname.txt", Kind::File)];
        app.confirm_delete_path = Some("/tmp/evil\x1b[2Jname.txt".into());
        app.mode = Mode::ConfirmDelete;
        let rendered = draw_text(&app, 80, 24);
        let compact = rendered.replace(' ', "");
        assert!(compact.contains("删除确认"), "{rendered}");
        assert!(compact.contains("将移入回收站"), "{rendered}");
        assert!(compact.contains("\\u{1b}[2Jname.txt"), "{rendered}");
        assert!(compact.contains("[y/Enter]确认"), "{rendered}");
        assert!(compact.contains("[Esc]取消"), "{rendered}");
        assert!(!rendered.contains('\x1b'));
    }

    #[test]
    fn highlights_case_insensitively_and_skips_literals_longer_than_value() {
        let theme = Theme::with_color(true);
        let literals = fold_highlight_literals(&[
            "REPORT".chars().collect::<Vec<_>>(),
            "much-longer-than-value".chars().collect::<Vec<_>>(),
        ]);
        let leaf_style = Style::default().add_modifier(Modifier::BOLD);
        let spans = highlighted_spans("Report.PDF", &literals, theme, false, leaf_style);
        assert_eq!(span_text(&spans), "Report.PDF");
        assert_eq!(spans[0].content.as_ref(), "Report");
        assert_eq!(spans[0].style.fg, Some(Color::Yellow));
        assert!(spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD | Modifier::UNDERLINED));
        assert_eq!(spans[1].content.as_ref(), ".PDF");
        assert_eq!(spans[1].style.fg, None);
        assert!(spans[1].style.add_modifier.contains(Modifier::BOLD));

        let selected = highlighted_spans("Report", &literals[..1], theme, true, leaf_style);
        assert_eq!(selected[0].style.fg, None);
        assert!(selected[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD | Modifier::UNDERLINED));
    }

    #[test]
    fn highlights_only_the_leaf_name_after_the_last_separator() {
        let theme = Theme::with_color(true);
        let literals = vec!["report".chars().collect::<Vec<_>>()];
        let spans = highlighted_path_spans("/tmp/report/report.txt", &literals, theme, false);
        assert_eq!(spans[0].content.as_ref(), "/tmp/report/");
        assert_eq!(spans[0].style.fg, None);
        assert!(spans[0].style.add_modifier.contains(Modifier::DIM));
        let leaf = span_text(&spans[1..]);
        assert_eq!(leaf, "report.txt");
        assert!(spans[1..].iter().any(|span| {
            span.content.as_ref() == "report"
                && span.style.fg == Some(Color::Yellow)
                && span
                    .style
                    .add_modifier
                    .contains(Modifier::BOLD | Modifier::UNDERLINED)
        }));
        assert!(spans[1..]
            .iter()
            .filter(|span| span.content.as_ref() != "report")
            .all(|span| span.style.add_modifier.contains(Modifier::BOLD)));
    }

    #[test]
    fn selected_rows_use_reverse_video_instead_of_hard_coded_colors() {
        let theme = Theme::with_color(true);
        let spans = result_spans(
            &result("/tmp/report.txt", Kind::File),
            &Vec::new(),
            ResultColumns::for_width(60),
            true,
            theme,
        );
        assert!(span_text(&spans).starts_with("▌ F  "));
        assert!(spans
            .iter()
            .all(|span| span.style.fg.is_none() && span.style.bg.is_none()));

        let mut app = App::new();
        app.query = "report".into();
        app.submitted_query = "report".into();
        app.results = vec![result("/tmp/report.txt", Kind::File)];
        app.selected = 0;
        use ratatui::{backend::TestBackend, Terminal};
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw_with_theme(frame, &app, theme))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut rendered = String::new();
        for x in 1..79 {
            let cell = buffer.cell((x, 4)).unwrap();
            rendered.push_str(cell.symbol());
            assert!(
                cell.style().add_modifier.contains(Modifier::REVERSED),
                "row cell {x} was not reverse-video styled"
            );
        }
        assert!(rendered.contains('▌'), "{rendered}");
    }

    #[test]
    fn theme_is_semantic_and_honors_no_color() {
        assert!(env_disables_color(Some(OsStr::new("1")), None));
        assert!(!env_disables_color(Some(OsStr::new("")), None));
        assert!(env_disables_color(None, Some(OsStr::new("dumb"))));
        assert!(!env_disables_color(
            None,
            Some(OsStr::new("xterm-256color"))
        ));

        let color = Theme::with_color(true);
        assert_eq!(color.matched().fg, Some(Color::Yellow));
        assert_eq!(color.error().fg, Some(Color::Red));
        assert_eq!(color.selected().fg, None);
        assert_eq!(color.selected().bg, None);
        assert!(color.selected().add_modifier.contains(Modifier::REVERSED));

        let mono = Theme::with_color(false);
        assert_eq!(mono.matched().fg, None);
        assert_eq!(mono.error().fg, None);
        assert_eq!(mono.accent().fg, None);
        assert!(mono
            .matched()
            .add_modifier
            .contains(Modifier::BOLD | Modifier::UNDERLINED));
    }

    #[test]
    fn status_icons_distinguish_success_warnings_and_errors() {
        let mut app = App::new();
        app.query = "q".into();
        app.status = "moved to trash（Ctrl-Z 可撤销）".into();
        app.status_kind = StatusKind::Success;
        assert!(draw_text(&app, 80, 24).contains("✓ moved to trash"));
        app.status = "destination exists".into();
        app.status_kind = StatusKind::Error;
        assert!(draw_text(&app, 80, 24).contains("✗ destination exists"));
        app.status = "没有可操作的结果".into();
        app.status_kind = StatusKind::Warning;
        let rendered = draw_text(&app, 80, 24).replace(' ', "");
        assert!(rendered.contains("!没有可操作的结果"), "{rendered}");
    }

    #[test]
    fn searching_empty_state_shows_a_spinner() {
        let mut app = App::new();
        app.query = "needle".into();
        app.searching = true;
        app.status = "搜索中…".into();
        let rendered = draw_text(&app, 80, 24);
        assert!(
            SPINNER_FRAMES.iter().any(|frame| rendered.contains(frame)),
            "{rendered}"
        );
        assert!(rendered.replace(' ', "").contains("搜索中…"));
    }

    #[test]
    fn query_errors_are_shown_in_the_empty_result_area() {
        let mut app = App::new();
        app.query = "(".into();
        app.status = "查询语法错误：unclosed quote in query".into();
        app.status_kind = StatusKind::Error;
        let rendered = draw_text(&app, 80, 24).replace(' ', "");
        assert!(rendered.contains("查询语法错误"), "{rendered}");
        assert!(rendered.contains("✗"), "{rendered}");
    }

    #[test]
    fn empty_query_shows_examples_and_help_hint() {
        let app = App::new();
        let rendered = draw_text(&app, 80, 24).replace(' ', "");
        assert!(rendered.contains("搜索文件、目录与符号链接"), "{rendered}");
        assert!(rendered.contains("report&2024"), "{rendered}");
        assert!(rendered.contains("季度报告"), "{rendered}");
        assert!(rendered.contains("按F1"), "{rendered}");
    }

    #[test]
    fn rename_mode_shows_compact_title_and_middle_ellipsized_source_path() {
        let mut app = App::new();
        app.mode = Mode::Rename;
        app.rename_from = Some(format!(
            "/tmp/{}/very-long-report-name.txt",
            "segment".repeat(40)
        ));
        app.rename = "renamed.txt".into();
        let rendered = draw_text(&app, 80, 24).replace(' ', "");
        assert!(rendered.contains("重命名·Esc取消"), "{rendered}");
        assert!(rendered.contains("原路径:"), "{rendered}");
        assert!(rendered.contains("very-long-report-name.txt"), "{rendered}");
        assert!(rendered.contains('…'), "{rendered}");
    }

    #[test]
    fn help_overlay_lists_syntax_shortcuts_and_closes_with_f1() {
        let mut app = App::new();
        app.mode = Mode::Help;
        let rendered = draw_text(&app, 80, 24).replace(' ', "");
        assert!(rendered.contains("帮助·F1/Esc关闭"), "{rendered}");
        assert!(rendered.contains("搜索语法"), "{rendered}");
        assert!(rendered.contains("快捷键"), "{rendered}");
        assert!(rendered.contains("Ctrl-S"), "{rendered}");
        assert!(rendered.contains("排序方向"), "{rendered}");
        let compact = draw_text(&app, 40, 12).replace(' ', "");
        assert!(compact.contains("搜索语法"), "{compact}");
        assert!(compact.contains("F1/Esc关闭"), "{compact}");
    }

    #[test]
    fn draws_tiny_and_minimum_terminals_without_panicking() {
        use ratatui::{backend::TestBackend, Terminal};
        for mode in [Mode::Search, Mode::Rename, Mode::ConfirmDelete, Mode::Help] {
            let mut app = App::new();
            app.mode = mode;
            for (width, height) in [(10, 3), (23, 10), (24, 7), (24, 8), (40, 12), (80, 24)] {
                let backend = TestBackend::new(width, height);
                let mut terminal = Terminal::new(backend).unwrap();
                terminal
                    .draw(|frame| draw_with_theme(frame, &app, Theme::with_color(true)))
                    .unwrap();
                terminal
                    .draw(|frame| draw_with_theme(frame, &app, Theme::with_color(false)))
                    .unwrap();
            }
        }
    }

    #[test]
    fn narrow_terminals_keep_a_compact_key_hint_visible() {
        let app = App::new();
        let rendered = draw_text(&app, 40, 12).replace(' ', "");
        assert!(rendered.contains("Enter打开"), "{rendered}");
        assert!(rendered.contains("F2改名"), "{rendered}");
        assert!(rendered.contains("F1帮助"), "{rendered}");
        assert!(rendered.contains("Esc退出"), "{rendered}");
        let tiny = draw_text(&app, 32, 12).replace(' ', "");
        assert!(tiny.contains("Enter打开"), "{tiny}");
        assert!(tiny.contains("Esc退出"), "{tiny}");
    }

    #[test]
    fn footer_hints_scale_to_the_terminal_width() {
        let app = App::new();
        let wide = draw_text(&app, 120, 24).replace(' ', "");
        assert!(wide.contains("Ctrl-S排序"), "{wide}");
        assert!(wide.contains("F1帮助"), "{wide}");
        let medium = draw_text(&app, 80, 24).replace(' ', "");
        assert!(medium.contains("F1帮助"), "{medium}");
        assert!(!medium.contains("Ctrl-S排序"), "{medium}");
        assert_eq!(
            hint_for_mode(Mode::Search, 40),
            "Enter打开 F2改名 Del删 F1帮助 Esc退出"
        );
        assert_eq!(
            hint_for_mode(Mode::Search, 32),
            "Enter打开 F2改名 Del删 Esc退出"
        );
    }

    #[test]
    fn narrow_delete_dialog_prefers_the_complete_filename() {
        assert_eq!(
            fit_delete_path("/tmp/archive/victim-name.txt", 18),
            "victim-name.txt"
        );
        let widened = fit_delete_path("/very/long/archive/path/to/report.txt", 30);
        assert!(widened.contains('…'), "{widened}");
        assert!(widened.ends_with("report.txt"), "{widened}");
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
        assert!(rendered.contains("[y/Enter]确认"), "{rendered}");
        assert!(rendered.contains("[Esc]取消"), "{rendered}");
        assert!(rendered.contains('…'), "{rendered}");
    }
}
