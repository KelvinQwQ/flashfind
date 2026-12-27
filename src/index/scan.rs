//! Bulk root indexing and incremental refresh after filesystem events.

use anyhow::{bail, Context, Result};
use ignore::overrides::{Override, OverrideBuilder};
use ignore::WalkBuilder;
use rusqlite::{params, Transaction};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{SystemTime, UNIX_EPOCH};

use super::search::fold;
use super::{Index, IndexStats, Kind, INSERT_SQL, SCAN_CHANNEL_CAPACITY};

impl Index {
    /// Rebuilds one root atomically. Traversal uses `ignore`'s parallel walker;
    /// inaccessible children are skipped rather than aborting the whole index.
    pub fn index_root(&mut self, root: impl AsRef<Path>) -> Result<IndexStats> {
        self.invalidate_page_cache();
        let root = self.prepare_root(root)?;
        let root_text = root
            .to_str()
            .context("index root path is not valid UTF-8")?
            .to_owned();
        self.connection.execute(
            "INSERT OR IGNORE INTO roots(root, added) VALUES (?1, ?2)",
            params![root_text, unix_seconds(SystemTime::now())],
        )?;
        let (sender, receiver) = mpsc::sync_channel(SCAN_CHANNEL_CAPACITY);
        let walk_root = root.clone();
        let excluded_data_dirs = self.excluded_data_dirs.clone();
        let overrides = self.overrides_for(&root)?;
        let worker_sender = sender.clone();

        std::thread::scope(|scope| {
            scope.spawn(move || {
                let mut builder = WalkBuilder::new(walk_root);
                builder
                    .hidden(false)
                    .ignore(false)
                    .git_ignore(false)
                    .git_global(false)
                    .git_exclude(false)
                    .follow_links(false);
                if let Some(overrides) = overrides {
                    builder.overrides(overrides);
                }
                if !excluded_data_dirs.is_empty() {
                    builder.filter_entry(move |entry| {
                        !excluded_data_dirs
                            .iter()
                            .any(|directory| entry.path().starts_with(directory))
                    });
                }
                builder.build_parallel().run(|| {
                    let sender = worker_sender.clone();
                    Box::new(move |entry| {
                        if let Ok(entry) = entry {
                            let _ = sender.send(entry.into_path());
                        }
                        ignore::WalkState::Continue
                    })
                });
            });
            drop(sender);
            self.replace_root(&root_text, receiver)
        })
    }

    /// Validates `root` and returns the normalized absolute path that
    /// [`Self::index_root`] stores and watches. Callers that must establish a
    /// watcher before a scan can resolve the root first.
    pub fn prepare_root(&self, root: impl AsRef<Path>) -> Result<PathBuf> {
        let root = normalize_root_path(root.as_ref())?;
        self.ensure_root_is_nonoverlapping(&root)?;
        Ok(root)
    }

    /// Unregisters a root and deletes its indexed entries.
    ///
    /// Returns whether the root was registered. A running daemon notices the
    /// removal within its reconciliation interval and drops the native watch.
    pub fn remove_root(&mut self, root: impl AsRef<Path>) -> Result<bool> {
        self.invalidate_page_cache();
        let absolute = absolute_normalized(root.as_ref())?;
        let absolute_text = absolute.to_str().map(str::to_owned);
        let canonical = fs::canonicalize(&absolute).ok();
        let targets = self
            .indexed_roots()?
            .into_iter()
            .filter(|existing| {
                absolute_text.as_deref() == existing.to_str()
                    || canonical.as_ref().is_some_and(|canonical| {
                        fs::canonicalize(existing)
                            .ok()
                            .is_some_and(|existing| existing == *canonical)
                    })
            })
            .collect::<Vec<_>>();
        if targets.is_empty() {
            return Ok(false);
        }
        let transaction = self.connection.transaction()?;
        for target in targets {
            let root_text = path_text(&target);
            remove_root(&transaction, &root_text)?;
            transaction.execute("DELETE FROM roots WHERE root = ?1", [&root_text])?;
        }
        transaction.commit()?;
        Ok(true)
    }

    fn ensure_root_is_nonoverlapping(&self, candidate: &Path) -> Result<()> {
        let candidate_canonical = fs::canonicalize(candidate).ok();
        for existing in self.indexed_roots()? {
            if existing == candidate {
                continue;
            }
            let existing_canonical = fs::canonicalize(&existing).ok();
            let overlaps = match (&candidate_canonical, &existing_canonical) {
                (Some(candidate_canonical), Some(existing_canonical)) => {
                    candidate_canonical.starts_with(existing_canonical)
                        || existing_canonical.starts_with(candidate_canonical)
                }
                _ => candidate.starts_with(&existing) || existing.starts_with(candidate),
            };
            if overlaps {
                bail!(
                    "index root {} overlaps existing root {}; remove one of them first",
                    candidate.display(),
                    existing.display()
                );
            }
        }
        Ok(())
    }

    fn replace_root(&mut self, root: &str, paths: Receiver<PathBuf>) -> Result<IndexStats> {
        let transaction = self.connection.transaction()?;
        remove_root(&transaction, root)?;
        let mut stats = IndexStats::default();
        {
            let mut insert = transaction.prepare_cached(INSERT_SQL)?;
            for path in paths {
                match insert_path(&mut insert, &path, root) {
                    Ok(true) => stats.indexed += 1,
                    Ok(false) => stats.skipped += 1,
                    Err(error) if is_skippable_filesystem_error(&error) => stats.skipped += 1,
                    // Database/schema failures are never silently counted as
                    // inaccessible files: that would produce a false-success
                    // index with zero entries.
                    Err(error) => {
                        return Err(error.context(format!("could not index {}", path.display())))
                    }
                }
            }
        }
        transaction.commit()?;
        // Large root replacement can grow WAL close to the database size.
        // PASSIVE checkpoint never blocks active readers and caps long-term
        // disk growth; explicit maintenance can later truncate the file.
        let _ = self
            .connection
            .execute_batch("PRAGMA wal_checkpoint(PASSIVE)");
        Ok(stats)
    }

    /// Whether `path` was indexed as a directory before an event. This lets the
    /// watcher distinguish a removed directory (no longer on disk) from a file.
    pub fn is_indexed_directory(&self, path: impl AsRef<Path>) -> Result<bool> {
        let path = absolute_normalized(path.as_ref())?;
        let Some(path) = path.to_str() else {
            return Ok(false);
        };
        Ok(self
            .connection
            .query_row(
                "SELECT kind = 'directory' FROM files WHERE path = ?1",
                [path],
                |row| row.get(0),
            )
            .unwrap_or(false))
    }

    /// Updates or removes a single path after a filesystem notification.
    pub fn refresh_path(&mut self, path: impl AsRef<Path>, root: impl AsRef<Path>) -> Result<()> {
        self.invalidate_page_cache();
        let path = absolute_normalized(path.as_ref())?;
        let root_path = absolute_normalized(root.as_ref())?;
        let root = path_text(&root_path);
        let Some(path_text_value) = path.to_str().map(str::to_owned) else {
            return Ok(());
        };
        let overrides = self.overrides_for(&root_path)?;
        let transaction = self.connection.transaction()?;
        let mut delete = transaction.prepare_cached(DELETE_EXACT_PATH_SQL)?;
        remove_exact_path(&mut delete, &path_text_value)?;
        drop(delete);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if !is_excluded(overrides.as_ref(), &path, metadata.is_dir()) {
                    let mut insert = transaction.prepare_cached(INSERT_SQL)?;
                    if let Err(error) =
                        insert_path_with_metadata(&mut insert, &path, &root, &metadata)
                    {
                        if !is_skippable_filesystem_error(&error) {
                            return Err(
                                error.context(format!("could not refresh {}", path.display()))
                            );
                        }
                    }
                }
            }
            Err(error) if is_missing_or_inaccessible(&error) => {}
            Err(error) => {
                return Err(error).context(format!("could not refresh {}", path.display()))
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Updates several ordinary file paths in one SQLite transaction. Paths
    /// are deduplicated by the writer before reaching this method.
    pub fn refresh_paths(
        &mut self,
        paths: impl IntoIterator<Item = PathBuf>,
        root: impl AsRef<Path>,
    ) -> Result<()> {
        self.invalidate_page_cache();
        let root_path = absolute_normalized(root.as_ref())?;
        let root = path_text(&root_path);
        let overrides = self.overrides_for(&root_path)?;
        let transaction = self.connection.transaction()?;
        let mut insert = transaction.prepare_cached(INSERT_SQL)?;
        let mut delete = transaction.prepare_cached(DELETE_EXACT_PATH_SQL)?;
        for path in paths {
            let path = absolute_normalized(&path)?;
            let Some(path_text_value) = path.to_str().map(str::to_owned) else {
                continue;
            };
            remove_exact_path(&mut delete, &path_text_value)?;
            match fs::symlink_metadata(&path) {
                Ok(metadata) => {
                    if !is_excluded(overrides.as_ref(), &path, metadata.is_dir()) {
                        if let Err(error) =
                            insert_path_with_metadata(&mut insert, &path, &root, &metadata)
                        {
                            if !is_skippable_filesystem_error(&error) {
                                return Err(
                                    error.context(format!("could not refresh {}", path.display()))
                                );
                            }
                        }
                    }
                }
                Err(error) if is_missing_or_inaccessible(&error) => {}
                Err(error) => {
                    return Err(error).context(format!("could not refresh {}", path.display()))
                }
            }
        }
        drop(delete);
        drop(insert);
        transaction.commit()?;
        Ok(())
    }

    /// Replaces the indexed representation of one directory subtree.
    ///
    /// Directory create, remove, and rename notifications commonly describe a
    /// whole subtree. Rebuilding only that subtree preserves correctness while
    /// avoiding an expensive rebuild of an unrelated large root. A path that
    /// no longer exists is handled as a cheap descendant delete.
    pub fn refresh_subtree(
        &mut self,
        path: impl AsRef<Path>,
        root: impl AsRef<Path>,
    ) -> Result<IndexStats> {
        self.invalidate_page_cache();
        let path = absolute_normalized(path.as_ref())?;
        let root_path = absolute_normalized(root.as_ref())?;
        let root = path_text(&root_path);
        let Some(path_text) = path.to_str().map(str::to_owned) else {
            return Ok(IndexStats::default());
        };
        let overrides = self.overrides_for(&root_path)?;
        let is_dir = path.is_dir();
        if !is_dir || is_excluded(overrides.as_ref(), &path, is_dir) {
            let transaction = self.connection.transaction()?;
            remove_subtree(&transaction, &path_text)?;
            transaction.commit()?;
            return Ok(IndexStats::default());
        }
        let (sender, receiver) = mpsc::sync_channel(SCAN_CHANNEL_CAPACITY);
        let walk_root = path.clone();
        let excluded_data_dirs = self.excluded_data_dirs.clone();
        let worker_sender = sender.clone();

        std::thread::scope(|scope| {
            scope.spawn(move || {
                let mut builder = WalkBuilder::new(walk_root);
                builder
                    .hidden(false)
                    .ignore(false)
                    .git_ignore(false)
                    .git_global(false)
                    .git_exclude(false)
                    .follow_links(false);
                if let Some(overrides) = overrides {
                    builder.overrides(overrides);
                }
                if !excluded_data_dirs.is_empty() {
                    builder.filter_entry(move |entry| {
                        !excluded_data_dirs
                            .iter()
                            .any(|directory| entry.path().starts_with(directory))
                    });
                }
                builder.build_parallel().run(|| {
                    let sender = worker_sender.clone();
                    Box::new(move |entry| {
                        if let Ok(entry) = entry {
                            let _ = sender.send(entry.into_path());
                        }
                        ignore::WalkState::Continue
                    })
                });
            });
            drop(sender);
            self.replace_subtree(&path_text, &root, receiver)
        })
    }

    fn replace_subtree(
        &mut self,
        path: &str,
        root: &str,
        paths: Receiver<PathBuf>,
    ) -> Result<IndexStats> {
        let transaction = self.connection.transaction()?;
        remove_subtree(&transaction, path)?;
        let mut stats = IndexStats::default();
        {
            let mut insert = transaction.prepare_cached(INSERT_SQL)?;
            for path in paths {
                match insert_path(&mut insert, &path, root) {
                    Ok(true) => stats.indexed += 1,
                    Ok(false) => stats.skipped += 1,
                    Err(error) if is_skippable_filesystem_error(&error) => stats.skipped += 1,
                    Err(error) => {
                        return Err(error.context(format!("could not refresh {}", path.display())))
                    }
                }
            }
        }
        transaction.commit()?;
        Ok(stats)
    }
}

impl Index {
    /// Builds an `ignore` override matcher for `root` from the configured
    /// exclusion patterns. Patterns are exclusion globs, so each is prefixed
    /// with `!` to select the ignore branch of the override semantics.
    fn overrides_for(&self, root: &Path) -> Result<Option<Override>> {
        if self.exclude.is_empty() {
            return Ok(None);
        }
        let mut builder = OverrideBuilder::new(root);
        for pattern in &self.exclude {
            builder.add(&format!("!{pattern}"))?;
        }
        Ok(Some(builder.build()?))
    }
}

fn is_excluded(overrides: Option<&Override>, path: &Path, is_dir: bool) -> bool {
    overrides.is_some_and(|overrides| overrides.matched(path, is_dir).is_ignore())
}

fn is_missing_or_inaccessible(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
    )
}

fn is_skippable_filesystem_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<std::io::Error>().is_some_and(|error| {
        matches!(
            error.kind(),
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound
        )
    })
}

fn remove_root(transaction: &Transaction<'_>, root: &str) -> Result<()> {
    transaction.execute("DELETE FROM files WHERE root = ?1", [root])?;
    Ok(())
}

const DELETE_EXACT_PATH_SQL: &str = "DELETE FROM files WHERE path = ?1";

/// Deletes one file path through the `path UNIQUE` index. Ordinary file
/// updates must not scan possible descendants in a large index.
fn remove_exact_path(statement: &mut rusqlite::CachedStatement<'_>, path: &str) -> Result<()> {
    statement.execute([path])?;
    Ok(())
}

/// Deletes a directory and all descendants through a BINARY-collated path
/// range. Unlike `substr(path, ...)`, this lets SQLite use `path UNIQUE` while
/// still distinguishing `/tree` from the sibling `/tree2`.
fn remove_subtree(transaction: &Transaction<'_>, path: &str) -> Result<()> {
    let separator = std::path::MAIN_SEPARATOR;
    let prefix = if path.ends_with(separator) {
        path.to_owned()
    } else {
        format!("{path}{separator}")
    };
    // Both native separators are ASCII (`/` or `\\`), so the immediately
    // following byte forms an exclusive upper range bound for every child.
    let next_separator = char::from(separator as u8 + 1);
    let upper = format!("{}{}", &prefix[..prefix.len() - 1], next_separator);
    transaction.execute(
        "DELETE FROM files WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
        params![path, prefix, upper],
    )?;
    Ok(())
}

fn insert_path(
    statement: &mut rusqlite::CachedStatement<'_>,
    path: &Path,
    root: &str,
) -> Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    insert_path_with_metadata(statement, path, root, &metadata)
}

fn insert_path_with_metadata(
    statement: &mut rusqlite::CachedStatement<'_>,
    path: &Path,
    root: &str,
    metadata: &fs::Metadata,
) -> Result<bool> {
    // Paths outside valid UTF-8 cannot cross the JSON/text wire format. Skip
    // them rather than storing a lossy `�` alias that could collide with a
    // real file or send destructive operations to the wrong path.
    let Some(path_text_value) = path.to_str() else {
        return Ok(false);
    };
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path_text_value)
        .to_owned();
    let kind = Kind::from_metadata(metadata);
    let modified = metadata.modified().ok().and_then(unix_seconds);
    statement.execute(params![
        path_text_value,
        name,
        fold(&name),
        kind.as_str(),
        metadata.len() as i64,
        modified,
        root,
    ])?;
    Ok(true)
}

fn normalize_root_path(path: &Path) -> Result<PathBuf> {
    let absolute = absolute_normalized(path)?;
    if !absolute.is_dir() {
        bail!("index root is not a directory: {}", absolute.display());
    }
    if absolute.to_str().is_none() {
        bail!("index root path is not valid UTF-8: {}", absolute.display());
    }
    Ok(absolute)
}

fn absolute_normalized(path: &Path) -> Result<PathBuf> {
    // Keep the spelling the user chose (including symlinked directories) so
    // stored paths stay portable and match watcher event prefixes. Physical
    // resolution is only used for overlap checks.
    crate::absolute_normalized_path(path)
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub(super) fn unix_seconds(time: SystemTime) -> Option<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs() as i64)
}
