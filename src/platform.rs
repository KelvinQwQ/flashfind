//! Small platform-specific file operations used by the daemon service layer.

use anyhow::{Context, Result};
use std::fs;
use std::path::Path;
use std::process::{Command as ProcessCommand, Stdio};

pub fn delete_path(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub fn containing_directory(path: &Path) -> Result<&Path> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .context("selected path has no containing directory")
}

pub fn open_parent_path(path: &Path) -> Result<()> {
    open_path(containing_directory(path)?)
}

pub fn open_path(path: &Path) -> Result<()> {
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = ProcessCommand::new("explorer");
        command.arg(path);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = ProcessCommand::new("open");
        command.arg(path);
        command
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut command = ProcessCommand::new("xdg-open");
        command.arg(path);
        command
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_containing_directory_without_opening_it() {
        assert_eq!(
            containing_directory(Path::new("/home/think/report.txt")).unwrap(),
            Path::new("/home/think")
        );
        assert!(containing_directory(Path::new("")).is_err());
    }
}
