//! Recoverable deletion: a small trash with a journal.
//!
//! Removing a path moves it under the application data directory and records
//! its original location, so it can be restored. This is deliberately
//! self-contained instead of the desktop trash: restore has to be reliable,
//! testable, and identical on every platform and data directory.
//!
//! The journal is re-read on every operation, so a short-lived CLI process
//! (`flashfind trash ...`) and a long-running daemon agree on its contents.
//! Mutations are serialized per process; a single user is not expected to race
//! the daemon and a CLI restore against each other.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_TRASH_JOURNAL_BYTES: u64 = 16 * 1024 * 1024;

/// One path currently held in the trash.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrashedEntry {
    /// Opaque identifier, also the stored file name inside the trash.
    pub id: String,
    /// Where the path lived before it was trashed.
    pub original: PathBuf,
    /// Unix seconds when it was trashed.
    pub trashed_at: i64,
}

/// A journaled trash rooted at a directory.
pub struct TrashBin {
    root: PathBuf,
    journal: PathBuf,
    process_lock: Mutex<()>,
    journal_lock: fs::File,
}

impl TrashBin {
    /// Opens the per-user trash under the application data directory.
    pub fn open_default() -> Result<Self> {
        Self::open(crate::ensure_data_dir()?.join("trash"))
    }

    /// Opens (and creates) a trash rooted at `root`.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        crate::ensure_private_dir(&root)?;
        crate::ensure_private_dir(&root.join("files"))?;
        let journal_lock = open_lock_file(&root.join("journal.lock"))?;
        Ok(Self {
            journal: root.join("journal.json"),
            root,
            process_lock: Mutex::new(()),
            journal_lock,
        })
    }

    /// Serializes access across threads and across processes (CLI + daemon).
    fn locked<T>(&self, action: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        let _guard = self.process_lock.lock().expect("trash lock poisoned");
        self.journal_lock
            .lock()
            .with_context(|| format!("could not lock trash {}", self.root.display()))?;
        let result = action(self);
        let _ = self.journal_lock.unlock();
        result
    }

    /// Moves `path` into the trash and returns its journal entry.
    pub fn trash(&self, path: &Path) -> Result<TrashedEntry> {
        self.locked(|bin| bin.trash_locked(path))
    }

    fn trash_locked(&self, path: &Path) -> Result<TrashedEntry> {
        let path = absolute(path)?;
        let mut entries = read_journal(&self.journal)?;
        let id = self.unique_id(&entries);
        let stored = self.files_dir().join(&id);
        move_path(&path, &stored)?;
        let entry = TrashedEntry {
            id,
            original: path,
            trashed_at: unix_now(),
        };
        entries.push(entry.clone());
        if let Err(error) = write_journal(&self.journal, &entries) {
            // Roll the move back so the journal and the filesystem stay in sync.
            let _ = move_path(&stored, &entry.original);
            return Err(error);
        }
        Ok(entry)
    }

    /// Restores the newest entry, or a specific entry when `id` is given.
    pub fn restore(&self, id: Option<&str>) -> Result<TrashedEntry> {
        self.locked(|bin| bin.restore_locked(id))
    }

    fn restore_locked(&self, id: Option<&str>) -> Result<TrashedEntry> {
        let mut entries = read_journal(&self.journal)?;
        let index = match id {
            Some(id) => entries
                .iter()
                .position(|entry| entry.id == id)
                .with_context(|| format!("no trash entry with id {id}"))?,
            None => entries.len().checked_sub(1).context("trash is empty")?,
        };
        let entry = entries[index].clone();
        if entry.original.exists() || fs::symlink_metadata(&entry.original).is_ok() {
            bail!(
                "cannot restore {}: destination already exists",
                entry.original.display()
            );
        }
        if let Some(parent) = entry.original.parent() {
            fs::create_dir_all(parent)?;
        }
        move_path(&self.files_dir().join(&entry.id), &entry.original)?;
        entries.remove(index);
        write_journal(&self.journal, &entries)?;
        Ok(entry)
    }

    /// Lists active entries, newest first.
    pub fn list(&self) -> Result<Vec<TrashedEntry>> {
        self.locked(|bin| bin.list_locked())
    }

    fn list_locked(&self) -> Result<Vec<TrashedEntry>> {
        let mut entries = read_journal(&self.journal)?;
        entries.reverse();
        Ok(entries)
    }

    /// Permanently deletes every trashed entry and returns how many were freed.
    pub fn purge(&self) -> Result<usize> {
        self.locked(|bin| bin.purge_locked())
    }

    fn purge_locked(&self) -> Result<usize> {
        let entries = read_journal(&self.journal)?;
        let mut removed = 0;
        let mut remaining = Vec::new();
        for entry in entries {
            let stored = self.files_dir().join(&entry.id);
            match fs::symlink_metadata(&stored) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // The stored copy is already gone; there is nothing to purge.
                    continue;
                }
                Err(_) => {
                    // Permission or I/O errors must not drop the only record of
                    // content that still exists in the trash.
                    remaining.push(entry);
                    continue;
                }
                Ok(_) => {}
            }
            match crate::platform::delete_path(&stored) {
                Ok(()) => removed += 1,
                Err(_) => remaining.push(entry),
            }
        }
        // Keep entries whose files could not be deleted so purge never loses
        // the record of content that still exists on disk.
        write_journal(&self.journal, &remaining)?;
        Ok(removed)
    }

    fn files_dir(&self) -> PathBuf {
        self.root.join("files")
    }

    /// Allocates an id that is unique among journal entries and stored files.
    fn unique_id(&self, entries: &[TrashedEntry]) -> String {
        let base = format!("{}-{}", unix_now(), std::process::id());
        let mut id = base.clone();
        let mut suffix = 0_u32;
        while entries.iter().any(|entry| entry.id == id) || self.files_dir().join(&id).exists() {
            suffix += 1;
            id = format!("{base}-{suffix}");
        }
        id
    }
}

fn absolute(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn read_journal(path: &Path) -> Result<Vec<TrashedEntry>> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_symlink()
                || !metadata.is_file()
                || metadata.len() > MAX_TRASH_JOURNAL_BYTES =>
        {
            bail!("refusing invalid trash journal {}", path.display());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", path.display()))
        }
    }
    match fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(Vec::new()),
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("invalid trash journal {}", path.display())),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

fn write_journal(path: &Path, entries: &[TrashedEntry]) -> Result<()> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let temporary = path.with_extension(format!("json.tmp.{}.{nonce}", std::process::id()));
    let write = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temporary)
            .with_context(|| format!("could not write {}", temporary.display()))?;
        file.write_all(&serde_json::to_vec_pretty(entries)?)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if write.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write?;
    // Make the rename durable on Unix; failure here is not fatal for the
    // journal contents themselves.
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        if let Ok(directory) = fs::File::open(parent) {
            let _ = directory.sync_all();
        }
    }
    Ok(())
}

fn open_lock_file(path: &Path) -> Result<fs::File> {
    crate::open_private_file(path, false)
        .with_context(|| format!("could not open trash lock {}", path.display()))
}

/// Moves a path, falling back to copy+delete across filesystem boundaries.
fn move_path(from: &Path, to: &Path) -> Result<()> {
    match crate::platform::rename_noreplace(from, to) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => {
            copy_then_remove(from, to)
        }
        Err(error) => Err(error)
            .with_context(|| format!("could not move {} to {}", from.display(), to.display())),
    }
}

fn copy_then_remove(from: &Path, to: &Path) -> Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        bail!("destination already exists: {}", to.display());
    }
    let metadata = fs::symlink_metadata(from)?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        recreate_symlink(from, to)?;
        fs::remove_file(from)?;
    } else if file_type.is_dir() {
        copy_dir(from, to)?;
        fs::remove_dir_all(from)?;
    } else {
        fs::copy(from, to)?;
        fs::remove_file(from)?;
    }
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else if file_type.is_symlink() {
            recreate_symlink(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn recreate_symlink(from: &Path, to: &Path) -> Result<()> {
    let target = fs::read_link(from)?;
    std::os::unix::fs::symlink(&target, to)
        .with_context(|| format!("could not recreate symlink {}", to.display()))?;
    Ok(())
}

#[cfg(not(unix))]
fn recreate_symlink(from: &Path, to: &Path) -> Result<()> {
    // Windows symlink creation needs extra privileges; preserve the content
    // rather than failing the whole trash operation.
    fs::copy(from, to)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "flashfind-trash-{label}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn trashes_and_restores_a_file_by_content() {
        let work = fixture("file");
        let bin = TrashBin::open(work.join("bin")).unwrap();
        let file = work.join("report.txt");
        fs::write(&file, "payload").unwrap();

        let entry = bin.trash(&file).unwrap();
        assert!(!file.exists());
        assert_eq!(bin.list().unwrap().len(), 1);

        let restored = bin.restore(Some(&entry.id)).unwrap();
        assert_eq!(restored.original, file);
        assert_eq!(fs::read_to_string(&file).unwrap(), "payload");
        assert!(bin.list().unwrap().is_empty());
        let _ = fs::remove_dir_all(work);
    }

    #[test]
    fn trashes_and_restores_a_directory_tree() {
        let work = fixture("dir");
        let bin = TrashBin::open(work.join("bin")).unwrap();
        let directory = work.join("tree");
        fs::create_dir_all(directory.join("nested")).unwrap();
        fs::write(directory.join("nested/leaf.txt"), "x").unwrap();

        bin.trash(&directory).unwrap();
        assert!(!directory.exists());
        bin.restore(None).unwrap();
        assert_eq!(
            fs::read_to_string(directory.join("nested/leaf.txt")).unwrap(),
            "x"
        );
        let _ = fs::remove_dir_all(work);
    }

    #[test]
    fn restore_refuses_when_the_destination_exists() {
        let work = fixture("conflict");
        let bin = TrashBin::open(work.join("bin")).unwrap();
        let file = work.join("keep.txt");
        fs::write(&file, "old").unwrap();
        bin.trash(&file).unwrap();
        fs::write(&file, "new").unwrap();

        assert!(bin.restore(None).is_err());
        // The conflicting file is untouched and the entry stays restorable.
        assert_eq!(fs::read_to_string(&file).unwrap(), "new");
        assert_eq!(bin.list().unwrap().len(), 1);
        let _ = fs::remove_dir_all(work);
    }

    #[test]
    fn oversized_journal_is_rejected_before_reading() {
        let work = fixture("journal-limit");
        let bin = TrashBin::open(work.join("bin")).unwrap();
        let journal = work.join("bin/journal.json");
        let file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&journal)
            .unwrap();
        file.set_len(MAX_TRASH_JOURNAL_BYTES + 1).unwrap();
        let error = bin.list().unwrap_err();
        assert!(
            error.to_string().contains("refusing invalid trash journal"),
            "{error}"
        );
        let _ = fs::remove_dir_all(work);
    }

    #[test]
    fn journal_survives_reopening() {
        let work = fixture("reopen");
        let file = work.join("durable.txt");
        fs::write(&file, "x").unwrap();
        {
            let bin = TrashBin::open(work.join("bin")).unwrap();
            bin.trash(&file).unwrap();
        }
        let bin = TrashBin::open(work.join("bin")).unwrap();
        let entries = bin.list().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].original, file);
        let _ = fs::remove_dir_all(work);
    }

    #[test]
    fn purge_frees_stored_content() {
        let work = fixture("purge");
        let bin = TrashBin::open(work.join("bin")).unwrap();
        let file = work.join("gone.txt");
        fs::write(&file, "x").unwrap();
        bin.trash(&file).unwrap();
        assert_eq!(bin.purge().unwrap(), 1);
        assert!(bin.list().unwrap().is_empty());
        let _ = fs::remove_dir_all(work);
    }

    #[cfg(unix)]
    #[test]
    fn copy_dir_preserves_symlinks() {
        let work = fixture("symlink-copy");
        let from = work.join("from");
        fs::create_dir_all(&from).unwrap();
        fs::write(from.join("target.txt"), "payload").unwrap();
        std::os::unix::fs::symlink("target.txt", from.join("link")).unwrap();
        let to = work.join("to");
        copy_dir(&from, &to).unwrap();
        let link = to.join("link");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from("target.txt"));
        assert_eq!(
            fs::read_to_string(to.join("target.txt")).unwrap(),
            "payload"
        );
        let _ = fs::remove_dir_all(work);
    }

    #[test]
    fn newest_entry_is_restored_by_default() {
        let work = fixture("newest");
        let bin = TrashBin::open(work.join("bin")).unwrap();
        let first = work.join("first.txt");
        let second = work.join("second.txt");
        fs::write(&first, "1").unwrap();
        fs::write(&second, "2").unwrap();
        bin.trash(&first).unwrap();
        bin.trash(&second).unwrap();

        let restored = bin.restore(None).unwrap();
        assert_eq!(restored.original, second);
        assert!(second.exists() && !first.exists());
        let _ = fs::remove_dir_all(work);
    }
}
