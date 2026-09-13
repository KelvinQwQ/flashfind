//! On-disk locations of daemon coordination files.
//!
//! This is a leaf module: it depends only on the application data directory, so
//! both the IPC client and the lifecycle manager can share it without creating
//! a dependency cycle between them.

use anyhow::Result;
use flashfind::data_dir;
use std::fs;
use std::path::PathBuf;

pub(crate) const DAEMON_LOG_NAME: &str = "daemon.log";
pub(crate) const DAEMON_PID_NAME: &str = "daemon.pid";
pub(crate) const DAEMON_ENDPOINT_NAME: &str = "daemon.addr";
pub(crate) const IPC_TOKEN_NAME: &str = "ipc.token";

/// Path of the managed daemon log file.
pub(crate) fn daemon_log_path() -> Result<PathBuf> {
    Ok(data_dir()?.join(DAEMON_LOG_NAME))
}

/// PID recorded by the running daemon, if the pid file is present and valid.
pub(crate) fn daemon_pid() -> Option<u32> {
    fs::read_to_string(data_dir().ok()?.join(DAEMON_PID_NAME))
        .ok()?
        .trim()
        .parse()
        .ok()
}
