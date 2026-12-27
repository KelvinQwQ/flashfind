//! Display formatting shared by the CLI and the TUI.

use chrono::{Local, TimeZone};
use flashfind::{DatabaseStats, Kind, SearchResult};

pub(crate) fn kind_code(kind: &Kind) -> char {
    match kind {
        Kind::Directory => 'D',
        Kind::Symlink => 'L',
        Kind::File | Kind::Other => 'F',
    }
}

pub(crate) fn format_size(result: &SearchResult) -> String {
    if matches!(result.kind, Kind::Directory) {
        return "-".into();
    }
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = result.size as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} B", result.size)
    } else if value >= 10.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub(crate) fn format_modified(modified: Option<i64>) -> String {
    modified
        .and_then(|seconds| Local.timestamp_opt(seconds, 0).single())
        .map(|time| time.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "-".into())
}

pub(crate) fn print_database_stats(stats: &DatabaseStats) {
    println!("database: {}", format_bytes(stats.database_bytes));
    println!("wal:      {}", format_bytes(stats.wal_bytes));
    println!("pages:    {} (free {})", stats.page_count, stats.free_pages);
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "MiB", "GiB", "TiB"];
    if bytes < 1024 * 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / (1024.0 * 1024.0);
    let mut unit = 1;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Whether a character can control terminal state or visually reorder text.
/// Unicode bidi controls are not `is_control()` but can spoof displayed names.
pub(crate) fn is_unsafe_display_char(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// Replaces terminal control characters with visible escapes so filenames
/// cannot inject escape sequences or forge lines in TUI/CLI output.
pub(crate) fn sanitize_terminal(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for character in text.chars() {
        if is_unsafe_display_char(character) {
            output.extend(character.escape_default());
        } else {
            output.push(character);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_codes_distinguish_directories_symlinks_and_files() {
        assert_eq!(kind_code(&Kind::Directory), 'D');
        assert_eq!(kind_code(&Kind::Symlink), 'L');
        assert_eq!(kind_code(&Kind::File), 'F');
        assert_eq!(kind_code(&Kind::Other), 'F');
    }

    #[test]
    fn sanitize_terminal_escapes_controls_but_keeps_unicode() {
        assert_eq!(
            sanitize_terminal("报告\x1b[2J\n.txt"),
            "报告\\u{1b}[2J\\n.txt"
        );
        assert_eq!(sanitize_terminal("plain 名字.txt"), "plain 名字.txt");
        assert_eq!(
            sanitize_terminal("safe\u{202E}txt.exe"),
            "safe\\u{202e}txt.exe"
        );
    }
}
