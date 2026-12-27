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
use flashfind::{default_roots, Index, SortKey};
use std::path::PathBuf;

use cli::{
    Cli, Command, DaemonAction, MaintenanceAction, RootsAction, TrashAction, MAX_SEARCH_LIMIT,
};
use client::{daemon_is_listening, send_request};
use daemon::{
    daemon_status, ensure_daemon, print_daemon_log, run_daemon, start_daemon, stop_daemon,
};
use format::{format_modified, kind_code, print_database_stats};
use tui::run_tui;

fn main() -> Result<()> {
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
            path: path_text(path),
        }),
        Command::Reveal { path } => run_request(Request::OpenParent {
            path: path_text(path),
        }),
        Command::Rename { from, to } => run_request(Request::Rename {
            from: path_text(from),
            to: path_text(to),
        }),
        Command::Delete { path } => run_request(Request::Delete {
            path: path_text(path),
        }),
        Command::Roots { action } => run_roots(action),
        Command::Trash { action } => run_trash(action),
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
        DaemonAction::Status => daemon_status(),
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
                    .map(|root| absolute_root_argument(root))
                    .collect::<Result<Vec<_>>>()?;
                let response = send_request(Request::Index {
                    roots: request_roots,
                })?;
                match response {
                    Response::Indexed(stats) => {
                        for stat in stats {
                            println!(
                                "{}: indexed {}, skipped {}",
                                stat.path.display(),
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
            root.display(),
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
            for result in page.results {
                println!("{}  {}", kind_code(&result.kind), result.path.display());
            }
            if page.has_more {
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

fn path_text(path: PathBuf) -> String {
    path.to_string_lossy().into_owned()
}

fn absolute_root_argument(root: &std::path::Path) -> Result<String> {
    let absolute = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()?.join(root)
    };
    absolute.to_str().map(str::to_owned).ok_or_else(|| {
        anyhow::anyhow!("index root path is not valid UTF-8: {}", absolute.display())
    })
}

/// Runs one filesystem request through the daemon so CLI side effects share the
/// exact semantics (trash, watcher refresh) of the TUI.
fn run_request(request: Request) -> Result<()> {
    ensure_daemon()?;
    match send_request(request)? {
        Response::Ok(message) => {
            println!("{message}");
            Ok(())
        }
        Response::Error(error) => bail!("{}", error.message),
        _ => bail!("unexpected service response"),
    }
}

fn run_roots(action: Option<RootsAction>) -> Result<()> {
    match action.unwrap_or(RootsAction::List) {
        RootsAction::List => print_root_rows(&Index::open_default()?),
        RootsAction::Remove { path } => {
            let mut index = Index::open_default()?;
            if index.remove_root(&path)? {
                println!("removed {}", path.display());
            } else {
                println!("not a registered root: {}", path.display());
            }
            Ok(())
        }
    }
}

fn print_root_rows(index: &Index) -> Result<()> {
    for root in index.root_summaries()? {
        println!("{:>10}  {}", root.entries, root.path.display());
    }
    Ok(())
}

fn run_trash(action: Option<TrashAction>) -> Result<()> {
    let bin = TrashBin::open_default()?;
    match action.unwrap_or(TrashAction::List) {
        TrashAction::List => {
            let entries = bin.list()?;
            if entries.is_empty() {
                println!("trash is empty");
                return Ok(());
            }
            for entry in entries {
                println!(
                    "{}  {}  {}",
                    entry.id,
                    format_modified(Some(entry.trashed_at)),
                    entry.original.display()
                );
            }
            Ok(())
        }
        TrashAction::Restore { id } => {
            let entry = bin.restore(id.as_deref())?;
            println!("restored {}", entry.original.display());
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
    use std::path::Path;

    #[test]
    fn index_arguments_are_absolutized_before_ipc() {
        let relative = Path::new("some-relative-root");
        let resolved = absolute_root_argument(relative).unwrap();
        assert_eq!(
            PathBuf::from(&resolved),
            std::env::current_dir().unwrap().join(relative)
        );
        let absolute = std::env::temp_dir();
        assert_eq!(
            absolute_root_argument(&absolute).unwrap(),
            absolute.to_str().unwrap()
        );
    }
}
