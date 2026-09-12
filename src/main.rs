//! FlashFind executable: CLI dispatch, daemon management, and the TUI.

mod cli;
mod client;
mod daemon;
mod format;
mod tui;

use anyhow::{bail, Result};
use clap::Parser;
use flashfind::protocol::{Request, Response};
use flashfind::{default_roots, Index};

use cli::{Cli, Command, DaemonAction, MaintenanceAction, MAX_SEARCH_LIMIT};
use client::{daemon_is_listening, ensure_daemon, send_request};
use daemon::{daemon_status, print_daemon_log, run_daemon, start_daemon, stop_daemon};
use format::{kind_code, print_database_stats};
use tui::run_tui;

fn main() -> Result<()> {
    match Cli::parse().command.unwrap_or(Command::Tui) {
        Command::Tui => run_tui(),
        Command::Daemon {
            roots,
            verbose,
            action,
        } => match action.unwrap_or(DaemonAction::Run) {
            DaemonAction::Run => run_daemon(roots, verbose),
            DaemonAction::Start { wait } => start_daemon(&roots, wait),
            DaemonAction::Stop => stop_daemon(),
            DaemonAction::Restart => {
                stop_daemon()?;
                start_daemon(&roots, true)
            }
            DaemonAction::Status => daemon_status(),
            DaemonAction::Logs { lines, follow } => print_daemon_log(lines, follow),
        },
        Command::Index { roots } => {
            let roots = if roots.is_empty() {
                let mut roots = default_roots()?;
                for root in flashfind::config::load()?.roots {
                    if !roots.contains(&root) {
                        roots.push(root);
                    }
                }
                roots
            } else {
                roots
            };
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
            for root in index.root_summaries()? {
                println!("{:>10}  {}", root.entries, root.path.display());
            }
            Ok(())
        }
        Command::Search {
            query,
            limit,
            offset,
        } => {
            if !(1..=MAX_SEARCH_LIMIT).contains(&limit) {
                bail!("--limit must be between 1 and {MAX_SEARCH_LIMIT}");
            }
            ensure_daemon()?;
            match send_request(Request::Search {
                query,
                offset,
                limit,
            })? {
                Response::Results(page) => {
                    let page = page.into_page();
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
        Command::Roots => {
            let index = Index::open_default()?;
            for root in index.root_summaries()? {
                println!("{:>10}  {}", root.entries, root.path.display());
            }
            Ok(())
        }
        Command::Maintenance { action } => {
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
    }
}
