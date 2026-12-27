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
    DatabaseStats, Index, IndexStats, IndexedRoot, IndexedRootStats, Kind, QuerySyntaxError,
    SearchPage, SearchResult, SortKey,
};
pub use trash::{TrashBin, TrashedEntry};

use anyhow::{bail, Context, Result};
use directories::ProjectDirs;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const APP_QUALIFIER: &str = "io";
const APP_ORGANIZATION: &str = "FlashFind";
const APP_NAME: &str = "FlashFind";

pub fn data_dir() -> Result<PathBuf> {
    let dirs = ProjectDirs::from(APP_QUALIFIER, APP_ORGANIZATION, APP_NAME)
        .context("could not determine an application data directory")?;
    Ok(dirs.data_local_dir().to_path_buf())
}

/// Returns the per-user data directory, creating it with owner-only permissions.
pub fn ensure_data_dir() -> Result<PathBuf> {
    let dir = data_dir()?;
    ensure_private_dir(&dir)?;
    Ok(dir)
}

/// Creates `dir` if needed and restricts it to the current user.
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = fs::symlink_metadata(dir) {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                bail!(
                    "refusing symlinked or non-directory data path {}",
                    dir.display()
                );
            }
        }
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(dir)
            .with_context(|| format!("could not create data directory {}", dir.display()))?;
        let metadata = fs::symlink_metadata(dir)
            .with_context(|| format!("could not inspect data directory {}", dir.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            bail!(
                "refusing symlinked or non-directory data path {}",
                dir.display()
            );
        }
        if metadata.uid() != current_user_id() {
            bail!(
                "data directory {} is not owned by the current user",
                dir.display()
            );
        }
        // Tighten directories created by older versions as well.
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("could not restrict permissions on {}", dir.display()))?;
    }
    #[cfg(not(unix))]
    fs::create_dir_all(dir)
        .with_context(|| format!("could not create data directory {}", dir.display()))?;
    Ok(())
}

#[cfg(unix)]
fn current_user_id() -> u32 {
    // SAFETY: `geteuid` is a thread-safe libc query with no preconditions.
    unsafe { libc::geteuid() }
}

fn check_private_file(file: &fs::File, path: &Path) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != current_user_id() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} is not owned by the current user", path.display()),
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn set_private_permissions(file: &fs::File, path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| format!("could not restrict permissions on {}", path.display()))
}

#[cfg(not(unix))]
fn set_private_permissions(_file: &fs::File, _path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn private_open_options(read: bool, write: bool, append: bool, create: bool) -> fs::OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = fs::OpenOptions::new();
    options
        .read(read)
        .write(write)
        .append(append)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    options
}

#[cfg(not(unix))]
fn private_open_options(read: bool, write: bool, append: bool, create: bool) -> fs::OpenOptions {
    let mut options = fs::OpenOptions::new();
    options
        .read(read)
        .write(write)
        .append(append)
        .create(create);
    options
}

/// Opens or creates a private coordination file without following symlinks and
/// restricts its mode to the current user.
pub fn open_private_file(path: &Path, truncate: bool) -> Result<fs::File> {
    let mut options = private_open_options(true, true, false, true);
    if truncate {
        options.truncate(true);
    }
    let file = options
        .open(path)
        .with_context(|| format!("could not open {}", path.display()))?;
    check_private_file(&file, path)
        .with_context(|| format!("unsafe private file {}", path.display()))?;
    set_private_permissions(&file, path)?;
    Ok(file)
}

/// Opens or creates an append-only private file without following symlinks.
pub fn open_private_file_append(path: &Path) -> Result<fs::File> {
    let file = private_open_options(false, true, true, true)
        .open(path)
        .with_context(|| format!("could not open {}", path.display()))?;
    check_private_file(&file, path)
        .with_context(|| format!("unsafe private file {}", path.display()))?;
    set_private_permissions(&file, path)?;
    Ok(file)
}

/// Opens an existing private file for reading without following symlinks.
pub fn open_private_file_read(path: &Path) -> io::Result<fs::File> {
    let file = private_open_options(true, false, false, false).open(path)?;
    check_private_file(&file, path)?;
    Ok(file)
}

/// Reads a small private file without following symlinks or allocating
/// unbounded memory.
pub fn read_private_file(path: &Path) -> io::Result<String> {
    const MAX_PRIVATE_READ_BYTES: u64 = 4096;
    let file = open_private_file_read(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_PRIVATE_READ_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PRIVATE_READ_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "private file exceeds size limit",
        ));
    }
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Tightens an existing private file's mode without following symlinks.
pub fn tighten_private_file_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let file = private_open_options(true, true, false, false)
            .open(path)
            .with_context(|| format!("could not open {}", path.display()))?;
        check_private_file(&file, path)
            .with_context(|| format!("unsafe private file {}", path.display()))?;
        set_private_permissions(&file, path)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub fn default_roots() -> Result<Vec<PathBuf>> {
    let home = directories::UserDirs::new()
        .context("could not determine the current user's home directory")?;
    Ok(vec![home.home_dir().to_path_buf()])
}

/// Resolves `path` against the current working directory and removes `.`/`..`
/// segments lexically, without resolving symlinks or requiring the path to
/// exist. Used so CLI and daemon processes agree on relative operands.
pub fn absolute_normalized_path(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut cleaned = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                let _ = cleaned.pop();
            }
            other => cleaned.push(other.as_os_str()),
        }
    }
    Ok(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_normalized_path_cleans_dot_segments_lexically() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            absolute_normalized_path(Path::new("./a/../b/./c")).unwrap(),
            cwd.join("b/c")
        );
        let absolute = std::env::temp_dir().join("flashfind-path-test/../target");
        assert_eq!(
            absolute_normalized_path(&absolute).unwrap(),
            std::env::temp_dir().join("target")
        );
    }

    #[cfg(unix)]
    #[test]
    fn private_directories_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("flashfind-private-dir-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        ensure_private_dir(&dir).unwrap();
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn private_file_helpers_reject_symlinks_and_oversized_files() {
        use std::os::unix::fs::symlink;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "flashfind-private-file-test-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target");
        fs::write(&target, "secret").unwrap();
        let link = dir.join("link");
        symlink(&target, &link).unwrap();

        assert!(open_private_file(&link, false).is_err());
        assert!(open_private_file_append(&link).is_err());
        assert!(read_private_file(&link).is_err());
        assert!(tighten_private_file_permissions(&link).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "secret");

        let oversized = dir.join("oversized");
        fs::write(&oversized, vec![b'a'; 4097]).unwrap();
        assert!(read_private_file(&oversized).is_err());

        let linked_dir = dir.join("linked-dir");
        symlink(&dir, &linked_dir).unwrap();
        assert!(ensure_private_dir(&linked_dir).is_err());
        let _ = fs::remove_dir_all(dir);
    }
}
