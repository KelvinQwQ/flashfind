//! User configuration loaded from the platform configuration directory.
//!
//! All fields are optional and default to the built-in behaviour, so an empty
//! or partial file keeps working. This is the extension point for options that
//! should be persisted rather than passed on every command line.

use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::{APP_NAME, APP_ORGANIZATION, APP_QUALIFIER};

/// Persisted user settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Extra roots to index in addition to the command-line roots.
    pub roots: Vec<PathBuf>,
    /// Glob patterns, relative to each root, that are never indexed.
    ///
    /// Patterns use gitignore-style globs (`node_modules`, `*.tmp`,
    /// `**/cache`). An empty list preserves the historical behaviour of
    /// indexing every readable path.
    pub exclude: Vec<String>,
}

/// Path of the user configuration file.
pub fn config_path() -> Result<PathBuf> {
    let dirs = ProjectDirs::from(APP_QUALIFIER, APP_ORGANIZATION, APP_NAME)
        .context("could not determine an application config directory")?;
    Ok(dirs.config_dir().join("config.json"))
}

/// Loads configuration, returning defaults when the file does not exist.
pub fn load() -> Result<Config> {
    load_from(&config_path()?)
}

/// Loads configuration from an explicit path. Missing files are not an error.
pub fn load_from(path: &Path) -> Result<Config> {
    match fs::read_to_string(path) {
        Ok(contents) => serde_json::from_str(&contents)
            .with_context(|| format!("invalid configuration in {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(label: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "flashfind-config-{label}-{}-{nonce}.json",
            std::process::id()
        ))
    }

    #[test]
    fn missing_file_yields_defaults() {
        let config = load_from(&fixture("missing")).unwrap();
        assert!(config.roots.is_empty());
        assert!(config.exclude.is_empty());
    }

    #[test]
    fn partial_file_keeps_defaults_for_absent_fields() {
        let path = fixture("partial");
        fs::write(&path, r#"{"exclude":["node_modules","*.tmp"]}"#).unwrap();
        let config = load_from(&path).unwrap();
        assert!(config.roots.is_empty());
        assert_eq!(config.exclude, vec!["node_modules", "*.tmp"]);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn invalid_file_is_reported() {
        let path = fixture("invalid");
        fs::write(&path, "{not json").unwrap();
        assert!(load_from(&path).is_err());
        let _ = fs::remove_file(path);
    }
}
