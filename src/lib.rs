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

use anyhow::{Context, Result};
use directories::ProjectDirs;
use std::fs;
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
        use std::os::unix::fs::PermissionsExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(dir)
            .with_context(|| format!("could not create data directory {}", dir.display()))?;
        // Tighten directories created by older versions as well.
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("could not restrict permissions on {}", dir.display()))?;
    }
    #[cfg(not(unix))]
    fs::create_dir_all(dir)
        .with_context(|| format!("could not create data directory {}", dir.display()))?;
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
}
