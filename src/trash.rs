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
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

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
    lock: Mutex<()>,
}

impl TrashBin {
    /// Opens the per-user trash under the application data directory.
    pub fn open_default() -> Result<Self> {
        Self::open(crate::data_dir()?.join("trash"))
    }

    /// Opens (and creates) a trash rooted at `root`.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("files"))
            .with_context(|| format!("could not create trash directory {}", root.display()))?;
        Ok(Self {
            journal: root.join("journal.json"),
            root,
            lock: Mutex::new(()),
        })
    }

    /// Moves `path` into the trash and returns its journal entry.
    pub fn trash(&self, path: &Path) -> Result<TrashedEntry> {
        let _guard = self.lock.lock().expect("trash lock poisoned");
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
        let _guard = self.lock.lock().expect("trash lock poisoned");
        let mut entries = read_journal(&self.journal)?;
        let index = match id {
            Some(id) => entries
                .iter()
                .position(|entry| entry.id == id)
                .with_context(|| format!("no trash entry with id {id}"))?,
            None => entries.len().checked_sub(1).context("trash is empty")?,
        };
        let entry = entries[index].clone();
        if entry.original.exists() {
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
        let _guard = self.lock.lock().expect("trash lock poisoned");
        let mut entries = read_journal(&self.journal)?;
        entries.reverse();
        Ok(entries)
    }

    /// Permanently deletes every trashed entry and returns how many were freed.
    pub fn purge(&self) -> Result<usize> {
        let _guard = self.lock.lock().expect("trash lock poisoned");
        let entries = read_journal(&self.journal)?;
        let mut removed = 0;
        for entry in &entries {
            let stored = self.files_dir().join(&entry.id);
            if stored.exists() && crate::platform::delete_path(&stored).is_ok() {
                removed += 1;
            }
        }
        write_journal(&self.journal, &[])?;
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
    match fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(Vec::new()),
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("invalid trash journal {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

fn write_journal(path: &Path, entries: &[TrashedEntry]) -> Result<()> {
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, serde_json::to_vec_pretty(entries)?)
        .with_context(|| format!("could not write {}", temporary.display()))?;
    fs::rename(&temporary, path)?;
    Ok(())
}

/// Moves a path, falling back to copy+delete across filesystem boundaries.
fn move_path(from: &Path, to: &Path) -> Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => {
            copy_then_remove(from, to)
        }
        Err(error) => Err(error)
            .with_context(|| format!("could not move {} to {}", from.display(), to.display())),
    }
}

fn copy_then_remove(from: &Path, to: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(from)?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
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
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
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
