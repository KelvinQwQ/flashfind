//! Command-line interface definition.

use clap::{Parser, Subcommand};
use std::path::PathBuf;

pub(crate) const CLI_DEFAULT_LIMIT: usize = 1_000;
pub(crate) const MAX_SEARCH_LIMIT: usize = 10_000;

#[derive(Parser)]
#[command(
    name = "flashfind",
    version,
    about = "Everything-like low-privilege file finder"
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Start the interactive search interface (the default command).
    Tui,
    /// Run or manage the per-user index and filesystem-monitoring service.
    Daemon {
        /// Roots to add/build before serving; defaults to the user's home directory on first run.
        #[arg(long = "root", global = true)]
        roots: Vec<PathBuf>,
        /// Print filesystem-index update activity while running in the foreground.
        #[arg(short, long, global = true)]
        verbose: bool,
        #[command(subcommand)]
        action: Option<DaemonAction>,
    },
    /// Build or rebuild index roots; without paths, indexes the current user's home directory.
    Index { roots: Vec<PathBuf> },
    /// Query the service without opening the TUI.
    Search {
        query: String,
        /// Maximum number of matches to print (1..=10000).
        #[arg(short, long, default_value_t = CLI_DEFAULT_LIMIT)]
        limit: usize,
        /// Skip this many matches before printing, for manual pagination.
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Emit a JSON page instead of one path per line, for scripts.
        #[arg(long)]
        json: bool,
        /// Result ordering.
        #[arg(long, value_enum, default_value_t = SortArg::Relevance)]
        sort: SortArg,
    },
    /// Open a path with the system default application.
    Open { path: PathBuf },
    /// Reveal a path in the system file manager.
    Reveal { path: PathBuf },
    /// Rename a path (both arguments are full paths).
    Rename { from: PathBuf, to: PathBuf },
    /// Move a path to the FlashFind trash (recoverable with `trash restore`).
    Delete { path: PathBuf },
    /// Show or remove roots registered for background indexing.
    Roots {
        #[command(subcommand)]
        action: Option<RootsAction>,
        /// Emit a JSON array of roots (list only), for scripts.
        #[arg(long)]
        json: bool,
    },
    /// Inspect or restore paths removed through FlashFind.
    Trash {
        #[command(subcommand)]
        action: Option<TrashAction>,
        /// Emit a JSON array of trashed entries (list only), for scripts.
        #[arg(long)]
        json: bool,
    },
    /// Inspect or reduce local SQLite storage. Compact requires daemon stopped.
    Maintenance {
        #[command(subcommand)]
        action: MaintenanceAction,
    },
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
pub(crate) enum SortArg {
    Relevance,
    Name,
    Size,
    Modified,
}

impl From<SortArg> for flashfind::SortKey {
    fn from(value: SortArg) -> Self {
        match value {
            SortArg::Relevance => flashfind::SortKey::Relevance,
            SortArg::Name => flashfind::SortKey::Name,
            SortArg::Size => flashfind::SortKey::Size,
            SortArg::Modified => flashfind::SortKey::Modified,
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum RootsAction {
    /// List registered roots and their entry counts (the default).
    List,
    /// Unregister a root and remove its indexed entries.
    Remove { path: PathBuf },
}

#[derive(Subcommand)]
pub(crate) enum TrashAction {
    /// List trashed paths, newest first (the default).
    List,
    /// Restore the newest entry, or the entry with the given id.
    Restore {
        /// Trash id to restore; omit to restore the newest entry.
        id: Option<String>,
    },
    /// Permanently delete everything in the trash.
    Purge,
}

#[derive(Subcommand)]
pub(crate) enum MaintenanceAction {
    Stats,
    Checkpoint,
    Compact,
}

#[derive(Subcommand)]
pub(crate) enum DaemonAction {
    /// Run in the foreground (also the default for `flashfind daemon`).
    Run,
    /// Start a managed background daemon and append its output to daemon.log.
    Start {
        /// Wait until native recursive filesystem watches are fully established.
        #[arg(long)]
        wait: bool,
    },
    /// Ask the managed daemon to stop gracefully.
    Stop,
    /// Stop the managed daemon, then start a fresh background daemon.
    Restart,
    /// Show whether a compatible daemon is listening.
    Status {
        /// Emit a JSON status object, for scripts.
        #[arg(long)]
        json: bool,
    },
    /// Print the last lines from the managed background daemon log.
    Logs {
        /// Number of lines to print.
        #[arg(short, long, default_value_t = 100)]
        lines: usize,
        /// Keep printing appended lines until interrupted.
        #[arg(short, long)]
        follow: bool,
    },
}
