//! Display formatting shared by the CLI and the TUI.

use chrono::{Local, TimeZone};
use flashfind::{DatabaseStats, Kind, SearchResult};

pub(crate) fn kind_code(kind: &Kind) -> char {
    if matches!(kind, Kind::Directory) {
        'D'
    } else {
        'F'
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
