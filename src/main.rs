//! FlashFind executable: CLI dispatch, daemon management, and the TUI.

mod cli;
mod client;
mod daemon;
mod format;
mod tui;

use anyhow::{bail, Result};
use clap::Parser;
use flashfind::protocol::{Request, Response, IPC_PROTOCOL_VERSION};
use flashfind::trash::TrashBin;
use flashfind::{default_roots, Index, IndexedRoot, SortKey};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use cli::{
    Cli, Command, DaemonAction, MaintenanceAction, RootsAction, TrashAction, MAX_SEARCH_LIMIT,
};
use client::{daemon_is_listening, send_request};
use daemon::{
    daemon_status, ensure_daemon, print_daemon_log, run_daemon, start_daemon, stop_daemon,
};
use format::{format_modified, kind_code, print_database_stats, sanitize_terminal};
use tui::run_tui;

fn display_path(path: &Path) -> String {
    sanitize_terminal(&path.to_string_lossy())
}

fn main() {
    if let Err(error) = run() {
        let mut chain = error.chain();
        if let Some(first) = chain.next() {
            eprintln!("Error: {}", sanitize_terminal(&first.to_string()));
        }
        for cause in chain {
            eprintln!("Caused by: {}", sanitize_terminal(&cause.to_string()));
        }
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    match Cli::parse().command.unwrap_or(Command::Tui) {
        Command::Tui => run_tui(),
        Command::Daemon {
            roots,
            verbose,
            action,
        } => run_daemon_command(roots, verbose, action),
        Command::Index { roots } => run_index(roots),
        Command::Search {
            query,
            limit,
            offset,
            json,
            sort,
        } => run_search(query, limit, offset, json, sort.into()),
        Command::Open { path } => run_request(Request::Open {
            path: absolute_path_argument(&path)?,
        }),
        Command::Reveal { path } => run_request(Request::OpenParent {
            path: absolute_path_argument(&path)?,
        }),
        Command::Rename { from, to } => run_request(Request::Rename {
            from: absolute_path_argument(&from)?,
            to: absolute_path_argument(&to)?,
        }),
        Command::Delete { path } => run_request(Request::Delete {
            path: absolute_path_argument(&path)?,
        }),
        Command::Roots { action, json } => run_roots(action, json),
        Command::Trash { action, json } => run_trash(action, json),
        Command::Maintenance { action } => run_maintenance(action),
    }
}

fn run_daemon_command(
    roots: Vec<PathBuf>,
    verbose: bool,
    action: Option<DaemonAction>,
) -> Result<()> {
    match action.unwrap_or(DaemonAction::Run) {
        DaemonAction::Run => run_daemon(roots, verbose),
        DaemonAction::Start { wait } => start_daemon(&roots, wait),
        DaemonAction::Stop => stop_daemon(),
        DaemonAction::Restart => {
            stop_daemon()?;
            start_daemon(&roots, true)
        }
        DaemonAction::Status { json } => daemon_status(json),
        DaemonAction::Logs { lines, follow } => print_daemon_log(lines, follow),
    }
}

/// Resolves the roots to index: explicit paths win, otherwise the user's home
/// directory plus any configured `roots`.
fn resolved_roots(explicit: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    if !explicit.is_empty() {
        return Ok(explicit);
    }
    let mut roots = default_roots()?;
    for root in flashfind::config::load()?.roots {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    Ok(roots)
}

fn run_index(roots: Vec<PathBuf>) -> Result<()> {
    let roots = resolved_roots(roots)?;
    if daemon_is_listening() {
        match send_request(Request::Status) {
            Ok(Response::Status {
                protocol, version, ..
            }) if protocol == IPC_PROTOCOL_VERSION && version == env!("CARGO_PKG_VERSION") => {
                // The daemon resolves relative paths against its own working
                // directory, so resolve them in the caller's directory first.
                let request_roots = roots
                    .iter()
                    .map(|root| absolute_path_argument(root))
                    .collect::<Result<Vec<_>>>()?;
                let response = send_request(Request::Index {
                    roots: request_roots,
                })?;
                match response {
                    Response::Indexed(stats) => {
                        for stat in stats {
                            println!(
                                "{}: indexed {}, skipped {}",
                                display_path(&stat.path),
                                stat.indexed,
                                stat.skipped
                            );
                        }
                        let index = Index::open_default()?;
                        println!("\nRegistered roots:");
                        print_root_rows(&index)?;
                        return Ok(());
                    }
                    Response::Error(error) => bail!("{}", error.message),
                    _ => bail!("unexpected service response"),
                }
            }
            _ => bail!(
                "an incompatible FlashFind daemon is running; run `flashfind daemon restart` before indexing"
            ),
        }
    }
    let mut index = Index::open_default()?;
    for root in roots {
        let stats = index.index_root(&root)?;
        println!(
            "{}: indexed {}, skipped {}",
            display_path(&root),
            stats.indexed,
            stats.skipped
        );
    }
    println!("\nRegistered roots:");
    print_root_rows(&index)
}

fn run_search(query: String, limit: usize, offset: usize, json: bool, sort: SortKey) -> Result<()> {
    if !(1..=MAX_SEARCH_LIMIT).contains(&limit) {
        bail!("--limit must be between 1 and {MAX_SEARCH_LIMIT}");
    }
    let no_match_label = if !json && std::io::stdout().is_terminal() {
        Some(sanitize_terminal(&query))
    } else {
        None
    };
    ensure_daemon()?;
    match send_request(Request::Search {
        query,
        offset,
        limit,
        sort,
    })? {
        Response::Results(page) => {
            let page = page.into_page();
            if json {
                println!("{}", serde_json::to_string_pretty(&page)?);
                return Ok(());
            }
            let has_more = page.has_more;
            if page.results.is_empty() {
                if let Some(label) = no_match_label {
                    eprintln!("no matches for {label}");
                }
            } else {
                for result in page.results {
                    println!(
                        "{}  {}",
                        kind_code(&result.kind),
                        sanitize_terminal(&result.path.to_string_lossy())
                    );
                }
            }
            if has_more {
                eprintln!(
                    "more results available; continue with --offset {}",
                    offset.saturating_add(limit)
                );
            }
            Ok(())
        }
        Response::Error(error) => bail!("{}", error.message),
        _ => bail!("unexpected service response"),
    }
}

/// Resolves a path operand against the caller's working directory, normalizing
/// `.`/`..` lexically without requiring the target to exist.
fn absolute_path_argument(path: &Path) -> Result<String> {
    let cleaned = flashfind::absolute_normalized_path(path)?;
    cleaned
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("path is not valid UTF-8: {}", cleaned.display()))
}

/// Runs one filesystem request through the daemon so CLI side effects share the
/// exact semantics (trash, watcher refresh) of the TUI.
fn run_request(request: Request) -> Result<()> {
    let is_delete = matches!(&request, Request::Delete { .. });
    ensure_daemon()?;
    match send_request(request)? {
        Response::Ok(message) => {
            if is_delete && message == "moved to trash" {
                println!("moved to trash (restore with `flashfind trash restore`)");
            } else {
                println!("{}", sanitize_terminal(&message));
            }
            Ok(())
        }
        Response::Error(error) => bail!("{}", error.message),
        _ => bail!("unexpected service response"),
    }
}

fn run_roots(action: Option<RootsAction>, json: bool) -> Result<()> {
    match action.unwrap_or(RootsAction::List) {
        RootsAction::List => {
            let index = Index::open_default()?;
            let roots = index.root_summaries()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&roots)?);
            } else if roots.is_empty() {
                eprintln!(
                    "no roots registered; run `flashfind index` to index your home directory"
                );
            } else {
                print_root_summaries(&roots);
            }
            Ok(())
        }
        RootsAction::Remove { path } => {
            if json {
                bail!("--json is only supported for roots list");
            }
            let resolved = absolute_path_argument(&path)?;
            if daemon_is_listening() {
                if let Ok(Response::Status {
                    protocol, version, ..
                }) = send_request(Request::Status)
                {
                    if protocol == IPC_PROTOCOL_VERSION && version == env!("CARGO_PKG_VERSION") {
                        return match send_request(Request::RemoveRoot { path: resolved })? {
                            Response::Ok(message) => {
                                println!("{}", sanitize_terminal(&message));
                                Ok(())
                            }
                            Response::Error(error) => bail!("{}", error.message),
                            _ => bail!("unexpected service response"),
                        };
                    }
                }
            }
            let resolved = PathBuf::from(resolved);
            let mut index = Index::open_default()?;
            if index.remove_root(&resolved)? {
                println!("removed {}", display_path(&resolved));
            } else {
                println!("not a registered root: {}", display_path(&resolved));
            }
            Ok(())
        }
    }
}

fn print_root_rows(index: &Index) -> Result<()> {
    let roots = index.root_summaries()?;
    if roots.is_empty() {
        return Ok(());
    }
    print_root_summaries(&roots);
    Ok(())
}

fn print_root_summaries(roots: &[IndexedRoot]) {
    for root in roots {
        println!("{:>10}  {}", root.entries, display_path(&root.path));
    }
}

fn run_trash(action: Option<TrashAction>, json: bool) -> Result<()> {
    let action = action.unwrap_or(TrashAction::List);
    if json && !matches!(action, TrashAction::List) {
        bail!("--json is only supported for trash list");
    }
    let bin = TrashBin::open_default()?;
    match action {
        TrashAction::List => {
            let entries = bin.list()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
                return Ok(());
            }
            if entries.is_empty() {
                println!("trash is empty");
                return Ok(());
            }
            for entry in entries {
                println!(
                    "{}  {}  {}",
                    entry.id,
                    format_modified(Some(entry.trashed_at)),
                    display_path(&entry.original)
                );
            }
            Ok(())
        }
        TrashAction::Restore { id } => {
            let entry = bin.restore(id.as_deref())?;
            println!("restored {}", display_path(&entry.original));
            Ok(())
        }
        TrashAction::Purge => {
            let removed = bin.purge()?;
            println!(
                "purged {removed} entr{}",
                if removed == 1 { "y" } else { "ies" }
            );
            Ok(())
        }
    }
}

fn run_maintenance(action: MaintenanceAction) -> Result<()> {
    let index = Index::open_default()?;
    let stats = match action {
        MaintenanceAction::Stats => index.database_stats()?,
        MaintenanceAction::Checkpoint => index.checkpoint()?,
        MaintenanceAction::Compact => {
            if daemon_is_listening() {
                bail!("stop the FlashFind daemon before compacting: VACUUM requires exclusive database access")
            }
            index.compact()?
        }
    };
    print_database_stats(&stats);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_arguments_are_absolutized_before_ipc() {
        let cwd = std::env::current_dir().unwrap();
        let relative = Path::new("some-relative-root");
        assert_eq!(
            PathBuf::from(absolute_path_argument(relative).unwrap()),
            cwd.join(relative)
        );
        assert_eq!(
            PathBuf::from(absolute_path_argument(Path::new("./some/../relative/target")).unwrap()),
            cwd.join("relative/target")
        );
        let absolute = std::env::temp_dir();
        assert_eq!(
            absolute_path_argument(&absolute).unwrap(),
            absolute.to_str().unwrap()
        );
    }

    #[test]
    fn every_path_operand_is_absolutized_relative_to_caller() {
        let cwd = std::env::current_dir().unwrap();
        let operands = [
            ("open-target", "open-target"),
            ("reveal-target", "reveal-target"),
            ("rename-from", "rename-from"),
            ("rename-to", "rename-to"),
            ("delete-target", "delete-target"),
        ];
        for (operand, expected) in operands {
            let resolved = absolute_path_argument(Path::new(operand)).unwrap();
            assert_eq!(PathBuf::from(resolved), cwd.join(expected));
        }
    }
}
