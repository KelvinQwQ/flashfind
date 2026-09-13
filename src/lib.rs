//! FlashFind core library.
//!
//! Reusable parts of the project: the per-user SQLite index, the local IPC
//! protocol, and small platform-specific file helpers. The interactive TUI,
//! the daemon runtime, and the CLI live in the `flashfind` binary.

pub mod config;
pub mod index;
pub mod platform;
pub mod protocol;
pub mod trash;

pub use config::Config;
pub use index::{
    DatabaseStats, Index, IndexStats, IndexedRoot, Kind, QuerySyntaxError, SearchPage,
    SearchResult, SortKey,
};
pub use trash::{TrashBin, TrashedEntry};

use anyhow::{Context, Result};
use directories::ProjectDirs;
use std::path::PathBuf;

const APP_QUALIFIER: &str = "io";
const APP_ORGANIZATION: &str = "FlashFind";
const APP_NAME: &str = "FlashFind";

pub fn data_dir() -> Result<PathBuf> {
    let dirs = ProjectDirs::from(APP_QUALIFIER, APP_ORGANIZATION, APP_NAME)
        .context("could not determine an application data directory")?;
    Ok(dirs.data_local_dir().to_path_buf())
}

pub fn default_roots() -> Result<Vec<PathBuf>> {
    let home = directories::UserDirs::new()
        .context("could not determine the current user's home directory")?;
    Ok(vec![home.home_dir().to_path_buf()])
}
