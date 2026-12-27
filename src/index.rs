//! The per-user file index.
//!
//! Submodules split by concern: `schema` owns SQLite DDL and migrations,
//! `scan` owns bulk indexing and incremental refresh, `search` owns query
//! execution, and `query` owns expression parsing.

mod query;
mod scan;
mod schema;
mod search;

pub use query::QuerySyntaxError;

#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const SCAN_CHANNEL_CAPACITY: usize = 4_096;

pub(crate) const INSERT_SQL: &str = r#"
    INSERT INTO files(path, name, name_folded, kind, size, modified, root)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    File,
    Directory,
    Symlink,
    Other,
}

impl Kind {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        let kind = meta.file_type();
        if kind.is_dir() {
            Self::Directory
        } else if kind.is_symlink() {
            Self::Symlink
        } else if kind.is_file() {
            Self::File
        } else {
            Self::Other
        }
    }

    fn as_str(&self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "directory",
            Self::Symlink => "symlink",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub path: PathBuf,
    pub kind: Kind,
    pub size: u64,
    pub modified: Option<i64>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct IndexStats {
    pub indexed: u64,
    pub skipped: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexedRoot {
    pub path: PathBuf,
    pub entries: u64,
}

/// Result of rebuilding one root, returned to `flashfind index` clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexedRootStats {
    pub path: PathBuf,
    pub indexed: u64,
    pub skipped: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchPage {
    pub results: Vec<SearchResult>,
    pub has_more: bool,
}

#[derive(Debug, Clone)]
pub struct DatabaseStats {
    pub database_bytes: u64,
    pub wal_bytes: u64,
    pub free_pages: u64,
    pub page_count: u64,
}

/// Ordering applied to a result page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SortKey {
    /// Most relevant matches first: exact name matches, then prefix matches,
    /// then inner substrings, with matched-term score summed for AND queries.
    #[default]
    Relevance,
    /// Entry file name ascending (case-folded), then full path ascending.
    Name,
    /// Largest file first.
    Size,
    /// Most recently modified first.
    Modified,
}

/// Memoized ranking for the most recently paged expression.
///
/// `data_version` is SQLite's cross-connection revision counter: it changes
/// when the daemon writer commits, which invalidates the entry for reader
/// connections automatically. Writes on the same connection call
/// [`Index::invalidate_page_cache`] explicitly.
pub(super) struct PageCache {
    pub(super) expression: String,
    pub(super) sort: SortKey,
    pub(super) data_version: i64,
    pub(super) results: Vec<SearchResult>,
    /// True when the ranking is known to be the complete match set.
    pub(super) complete: bool,
}

pub struct Index {
    connection: Connection,
    database_path: PathBuf,
    excluded_data_dirs: Vec<PathBuf>,
    exclude: Vec<String>,
    /// Interior mutability keeps search methods taking `&self` while caching a
    /// page ranking. An `Index` is owned by a single thread at a time (one
    /// daemon worker or one CLI process), so no lock is needed.
    page_cache: RefCell<Option<PageCache>>,
}

impl Index {
    /// Opens the per-user index. Its default location is platform appropriate:
    /// `%LOCALAPPDATA%` on Windows, `~/Library/Application Support` on macOS,
    /// and `$XDG_DATA_HOME` / `~/.local/share` on Linux.
    ///
    /// Exclusion patterns are loaded from the user configuration file.
    pub fn open_default() -> Result<Self> {
        let data_dir = crate::ensure_data_dir()?;
        let config = crate::config::load()?;
        // Keep both spellings: watcher paths and normalized roots may use
        // either the raw data-directory path or its symlink-resolved form.
        let mut excluded_data_dirs = vec![data_dir.clone()];
        if let Ok(canonical) = fs::canonicalize(&data_dir) {
            if canonical != data_dir {
                excluded_data_dirs.push(canonical);
            }
        }
        Self::open_with_excluded_data_dirs(
            data_dir.join("index.sqlite3"),
            excluded_data_dirs,
            config.exclude,
        )
    }

    pub fn open(database: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_excluded_data_dirs(database, Vec::new(), Vec::new())
    }

    /// Replaces the exclusion patterns used for subsequent scans and refreshes.
    pub fn set_exclusions(&mut self, patterns: Vec<String>) {
        self.exclude = patterns;
    }

    fn open_with_excluded_data_dirs(
        database: impl AsRef<Path>,
        excluded_data_dirs: Vec<PathBuf>,
        exclude: Vec<String>,
    ) -> Result<Self> {
        let database_path = database.as_ref().to_path_buf();
        let mut connection =
            Connection::open(&database_path).context("could not open SQLite index")?;
        // Set this before any write-capable PRAGMA/schema operation. Concurrent
        // CLI clients can all open a fresh database at once; WAL setup must wait
        // for the first connection rather than immediately returning BUSY.
        connection.busy_timeout(std::time::Duration::from_secs(3))?;
        let journal_mode: String =
            connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            let wal_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            loop {
                match connection.pragma_update(None, "journal_mode", "WAL") {
                    Ok(()) => break,
                    Err(error)
                        if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                            && std::time::Instant::now() < wal_deadline =>
                    {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    Err(error) => return Err(error).context("could not enable SQLite WAL mode"),
                }
            }
        }
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        connection.pragma_update(None, "temp_store", "MEMORY")?;
        schema::initialize(&mut connection)?;
        Ok(Self {
            connection,
            database_path,
            excluded_data_dirs,
            exclude,
            page_cache: RefCell::new(None),
        })
    }

    /// Whether `path` belongs to FlashFind's own data directory and must not
    /// be indexed or reacted to as a filesystem event.
    pub fn is_internal_path(&self, path: &Path) -> bool {
        self.excluded_data_dirs
            .iter()
            .any(|directory| path.starts_with(directory))
            || self
                .database_path
                .parent()
                .is_some_and(|directory| path.starts_with(directory))
    }

    /// SQLite's cross-connection revision counter for this database.
    ///
    /// The value changes when another connection (the daemon's writer) commits,
    /// which lets a reader decide whether its cached ranking is still valid.
    pub fn data_version(&self) -> Result<i64> {
        Ok(self
            .connection
            .query_row("PRAGMA data_version", [], |row| row.get(0))?)
    }

    /// Drops the memoized page ranking.
    ///
    /// Writes on this connection must call this because `data_version` only
    /// moves for commits made by *other* connections.
    pub(super) fn invalidate_page_cache(&self) {
        self.page_cache.borrow_mut().take();
    }

    /// Path of the SQLite database backing this index. For an index opened
    /// with [`Self::open_default`], its parent is the daemon data directory;
    /// the watcher ignores events below that directory to avoid reacting to
    /// its own SQLite `-wal` and `-shm` writes.
    pub fn database_path(&self) -> &Path {
        &self.database_path
    }

    pub fn database_stats(&self) -> Result<DatabaseStats> {
        let database_bytes = fs::metadata(&self.database_path)
            .map(|meta| meta.len())
            .unwrap_or(0);
        let wal_path = PathBuf::from(format!("{}-wal", self.database_path.display()));
        let wal_bytes = fs::metadata(wal_path).map(|meta| meta.len()).unwrap_or(0);
        Ok(DatabaseStats {
            database_bytes,
            wal_bytes,
            free_pages: self
                .connection
                .query_row("PRAGMA freelist_count", [], |row| row.get(0))?,
            page_count: self
                .connection
                .query_row("PRAGMA page_count", [], |row| row.get(0))?,
        })
    }

    /// Safely folds committed WAL pages into the main database and truncates
    /// the WAL if no reader holds an old snapshot.
    pub fn checkpoint(&self) -> Result<DatabaseStats> {
        let _: (i64, i64, i64) =
            self.connection
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
        self.database_stats()
    }

    /// Rewrites the database into a dense file. Call only while the daemon is
    /// stopped; SQLite VACUUM requires an exclusive write lock.
    pub fn compact(&self) -> Result<DatabaseStats> {
        self.checkpoint()?;
        self.connection.execute_batch("VACUUM")?;
        self.checkpoint()
    }

    pub fn indexed_roots(&self) -> Result<Vec<PathBuf>> {
        Ok(self
            .root_summaries()?
            .into_iter()
            .map(|root| root.path)
            .collect())
    }

    /// Lists every registered root, including empty roots. A zero count means
    /// the root is registered but currently has no readable indexed entries.
    pub fn root_summaries(&self) -> Result<Vec<IndexedRoot>> {
        let mut statement = self.connection.prepare(
            "SELECT r.root, COUNT(f.id)
             FROM roots r LEFT JOIN files f ON f.root = r.root
             GROUP BY r.root ORDER BY r.root",
        )?;
        let roots = statement
            .query_map([], |row| {
                Ok(IndexedRoot {
                    path: PathBuf::from(row.get::<_, String>(0)?),
                    entries: row.get::<_, i64>(1)? as u64,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(roots)
    }
}
