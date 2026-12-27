//! Daemon lifecycle: pid/endpoint files, log rotation, and start/stop/status.

use anyhow::{bail, Context, Result};
use flashfind::ensure_data_dir;
use flashfind::protocol::{Request, Response, WatcherHealth, IPC_PROTOCOL_VERSION};
use std::fs;
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::client::{daemon_endpoint, daemon_is_listening, send_request};
use crate::daemon::paths::{
    daemon_log_path, daemon_pid, DAEMON_ENDPOINT_NAME, DAEMON_LOG_NAME, DAEMON_PID_NAME,
};

const DAEMON_LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;

pub(crate) struct DaemonPidFile {
    pid_path: PathBuf,
    endpoint_path: PathBuf,
}

/// Held for the lifetime of a foreground daemon; prevents two daemons from
/// serving and writing the same data directory.
pub(crate) struct DaemonInstanceLock {
    _file: fs::File,
}

pub(crate) fn acquire_daemon_lock() -> Result<DaemonInstanceLock> {
    let directory = ensure_data_dir()?;
    let path = directory.join("daemon.lock");
    let file = open_private_file(&path, false)?;
    if let Err(error) = file.try_lock() {
        bail!(
            "another FlashFind daemon is already running for {} ({error})",
            directory.display()
        );
    }
    Ok(DaemonInstanceLock { _file: file })
}

fn open_private_file(path: &Path, truncate: bool) -> Result<fs::File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    if truncate {
        options.truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .with_context(|| format!("could not open {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn write_private(path: &Path, contents: &str) -> Result<()> {
    let mut file = open_private_file(path, true)?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

impl DaemonPidFile {
    pub(crate) fn create(endpoint: std::net::SocketAddr) -> Result<Self> {
        let directory = ensure_data_dir()?;
        let pid_path = directory.join(DAEMON_PID_NAME);
        let endpoint_path = directory.join(DAEMON_ENDPOINT_NAME);
        let temporary_endpoint =
            directory.join(format!("{DAEMON_ENDPOINT_NAME}.{}", std::process::id()));
        write_private(&pid_path, &std::process::id().to_string())?;
        write_private(&temporary_endpoint, &endpoint.to_string())?;
        if let Err(error) = fs::rename(&temporary_endpoint, &endpoint_path) {
            let _ = fs::remove_file(&temporary_endpoint);
            return Err(error).context("could not publish daemon endpoint");
        }
        Ok(Self {
            pid_path,
            endpoint_path,
        })
    }
}

impl Drop for DaemonPidFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.pid_path);
        let _ = fs::remove_file(&self.endpoint_path);
    }
}

/// Queries a running daemon for its protocol, version, and watcher health.
fn daemon_status_response() -> Result<(u16, String, WatcherHealth)> {
    match send_request(Request::Status)? {
        Response::Status {
            protocol,
            version,
            watcher,
        } => Ok((protocol, version, watcher)),
        Response::Error(error) => bail!("{}", error.message),
        _ => bail!("unexpected daemon status response"),
    }
}

pub(crate) fn daemon_status() -> Result<()> {
    match daemon_status_response() {
        Ok((protocol, version, watcher)) => {
            let compatible =
                protocol == IPC_PROTOCOL_VERSION && version == env!("CARGO_PKG_VERSION");
            println!(
                "daemon: running{}\nprotocol: {protocol}\nversion: {version}",
                daemon_pid()
                    .map(|pid| format!(" (pid {pid})"))
                    .unwrap_or_default()
            );
            println!("compatible: {}", if compatible { "yes" } else { "no" });
            println!(
                "watcher: {} (roots {}, overflows {}, queue rescans {})",
                watcher.state,
                watcher.watched_roots,
                watcher.overflow_recoveries,
                watcher.queue_rescans
            );
            if let Some(root) = watcher.initializing_root {
                println!("initializing root: {root}");
            }
            if let Some(watch_ms) = watcher.initial_watch_ms {
                println!("initial watch setup: {watch_ms} ms");
            }
            if let Some(recovery_ms) = watcher.last_recovery_ms {
                println!("last overflow recovery: {recovery_ms} ms");
            }
            println!("endpoint: {}", daemon_endpoint()?);
            if let Some(last_event) = watcher.last_event_unix_ms {
                println!("last event unix ms: {last_event}");
            }
            if let Some(error) = watcher.last_error {
                println!("watcher error: {error}");
            }
            println!("log: {}", daemon_log_path()?.display());
            Ok(())
        }
        Err(error) if daemon_is_listening() => {
            println!("daemon: listening but incompatible or unresponsive");
            println!("compatible: no");
            println!("log: {}", daemon_log_path()?.display());
            eprintln!("status request failed: {error:#}");
            Ok(())
        }
        Err(_) => {
            println!("daemon: stopped");
            println!("log: {}", daemon_log_path()?.display());
            Ok(())
        }
    }
}

/// Ensures a compatible daemon is running, starting one if necessary.
pub(crate) fn ensure_daemon() -> Result<()> {
    match send_request(Request::Status) {
        Ok(Response::Status {
            protocol, version, ..
        }) if protocol == IPC_PROTOCOL_VERSION && version == env!("CARGO_PKG_VERSION") => {
            return Ok(())
        }
        Ok(Response::Status {
            protocol, version, ..
        }) if protocol == IPC_PROTOCOL_VERSION => {
            bail!("FlashFind daemon version {version} differs from this CLI ({}); run `flashfind daemon restart`", env!("CARGO_PKG_VERSION"))
        }
        Ok(Response::Status {
            protocol, version, ..
        }) => {
            bail!("FlashFind daemon protocol {protocol} (version {version}) is incompatible; restart the background daemon after upgrading")
        }
        // An old daemon does not recognize Status. Confirm it answers the
        // legacy ping, then fail explicitly instead of trying to spawn a new
        // daemon that cannot bind its already occupied local port.
        _ if matches!(send_request(Request::Ping), Ok(Response::Pong)) => {
            bail!("an older FlashFind daemon is still running; restart it so the current binary can migrate and use the new index")
        }
        _ => {}
    }
    start_daemon(&[], false)
}

pub(crate) fn start_daemon(roots: &[PathBuf], wait_ready: bool) -> Result<()> {
    match daemon_status_response() {
        Ok((protocol, version, _)) => {
            if protocol == IPC_PROTOCOL_VERSION && version == env!("CARGO_PKG_VERSION") {
                println!("FlashFind daemon is already running");
                return Ok(());
            }
            bail!("an incompatible daemon is listening for this data directory (protocol {protocol}, version {version}); stop it before starting this version")
        }
        Err(_) if daemon_is_listening() => {
            bail!("an older or unresponsive daemon is listening for this data directory; stop that process before starting this version")
        }
        Err(_) => {}
    }
    let executable = std::env::current_exe().context("could not locate FlashFind executable")?;
    let directory = ensure_data_dir()?;
    let log_path = directory.join(DAEMON_LOG_NAME);
    rotate_daemon_log(&log_path)?;
    let mut log_options = OpenOptions::new();
    log_options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        log_options.mode(0o600);
    }
    let log = log_options
        .open(&log_path)
        .with_context(|| format!("could not open daemon log {}", log_path.display()))?;
    let mut command = ProcessCommand::new(executable);
    command.arg("daemon").arg("run");
    for root in roots {
        command.arg("--root").arg(root);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .spawn()
        .context("could not start background daemon")?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(80));
        if let Ok((protocol, version, watcher)) = daemon_status_response() {
            if protocol == IPC_PROTOCOL_VERSION && version == env!("CARGO_PKG_VERSION") {
                match watcher.state.as_str() {
                    "healthy" | "degraded" => {
                        println!("FlashFind daemon started (log: {})", log_path.display());
                        return Ok(());
                    }
                    "failed" => bail!(
                        "FlashFind daemon watcher failed during startup: {}; inspect {}",
                        watcher.last_error.unwrap_or_else(|| "unknown error".into()),
                        log_path.display()
                    ),
                    _ if !wait_ready => {
                        println!(
                            "FlashFind daemon started; watcher is initializing (log: {})",
                            log_path.display()
                        );
                        return Ok(());
                    }
                    _ => {}
                }
            }
        }
    }
    bail!(
        "FlashFind daemon watcher did not become ready within 30 seconds; inspect {}",
        log_path.display()
    )
}

pub(crate) fn stop_daemon() -> Result<()> {
    match send_request(Request::Shutdown) {
        Ok(Response::Ok(_)) => {}
        Ok(Response::Error(error)) => bail!("{}", error.message),
        Ok(_) => bail!("unexpected daemon shutdown response"),
        Err(error) => {
            if daemon_is_listening() {
                bail!("a daemon is listening for this data directory but does not support managed shutdown; stop its process manually, then run `flashfind daemon start` ({error:#})")
            }
            if daemon_pid().is_some() {
                bail!("could not contact managed daemon for shutdown: {error:#}")
            }
            println!("FlashFind daemon is not running");
            return Ok(());
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(40));
        if daemon_status_response().is_err() {
            println!("FlashFind daemon stopped");
            return Ok(());
        }
    }
    bail!("daemon acknowledged shutdown but is still listening")
}

pub(crate) fn rotate_daemon_log(path: &Path) -> Result<()> {
    rotate_log_if_oversized(path, DAEMON_LOG_MAX_BYTES)
}

pub(crate) fn rotate_log_if_oversized(path: &Path, max_bytes: u64) -> Result<()> {
    if fs::metadata(path).is_ok_and(|metadata| metadata.len() >= max_bytes) {
        let previous = path.with_extension("log.1");
        let _ = fs::remove_file(&previous);
        fs::rename(path, previous)?;
    }
    Ok(())
}

pub(crate) fn print_daemon_log(lines: usize, follow: bool) -> Result<()> {
    let path = daemon_log_path()?;
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            println!("no daemon log yet: {}", path.display());
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let lines = lines.max(1);
    let output = contents.lines().rev().take(lines).collect::<Vec<_>>();
    for line in output.into_iter().rev() {
        println!("{line}");
    }
    if !follow {
        return Ok(());
    }
    let mut offset = contents.len() as u64;
    loop {
        thread::sleep(Duration::from_millis(250));
        let length = fs::metadata(&path)?.len();
        if length < offset {
            offset = 0; // daemon restarted and rotated/truncated the log
        }
        if length == offset {
            continue;
        }
        let mut file = fs::File::open(&path)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut appended = String::new();
        file.read_to_string(&mut appended)?;
        print!("{appended}");
        io::stdout().flush()?;
        offset = length;
    }
}
