//! Daemon lifecycle: pid/endpoint files, log rotation, and start/stop/status.

use anyhow::{bail, Context, Result};
use flashfind::ensure_data_dir;
use flashfind::protocol::{Request, Response, WatcherHealth, IPC_PROTOCOL_VERSION};
use serde::Serialize;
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
use crate::format::{is_unsafe_display_char, sanitize_terminal};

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

/// Machine-readable daemon status shared by text and JSON output.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct DaemonStatus {
    pub(crate) running: bool,
    pub(crate) listening: bool,
    pub(crate) compatible: bool,
    pub(crate) pid: Option<u32>,
    pub(crate) protocol: Option<u16>,
    pub(crate) version: Option<String>,
    pub(crate) watcher: Option<WatcherHealth>,
    pub(crate) endpoint: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) log: String,
}

fn collect_daemon_status() -> Result<DaemonStatus> {
    let log = daemon_log_path()?.display().to_string();
    match daemon_status_response() {
        Ok((protocol, version, watcher)) => {
            let compatible =
                protocol == IPC_PROTOCOL_VERSION && version == env!("CARGO_PKG_VERSION");
            let endpoint = daemon_endpoint()?;
            Ok(DaemonStatus {
                running: true,
                listening: true,
                compatible,
                pid: daemon_pid(),
                protocol: Some(protocol),
                version: Some(version),
                watcher: Some(watcher),
                endpoint: Some(endpoint.to_string()),
                error: None,
                log,
            })
        }
        Err(error) if daemon_is_listening() => Ok(DaemonStatus {
            running: true,
            listening: true,
            compatible: false,
            pid: daemon_pid(),
            protocol: None,
            version: None,
            watcher: None,
            endpoint: daemon_endpoint().ok().map(|endpoint| endpoint.to_string()),
            error: Some(format!("{error:#}")),
            log,
        }),
        Err(_) => Ok(DaemonStatus {
            running: false,
            listening: false,
            compatible: false,
            pid: None,
            protocol: None,
            version: None,
            watcher: None,
            endpoint: None,
            error: None,
            log,
        }),
    }
}

fn print_daemon_status(status: &DaemonStatus) {
    let log = sanitize_terminal(&status.log);
    if !status.listening {
        println!("daemon: stopped");
        println!("log: {log}");
        return;
    }
    if let (Some(watcher), Some(protocol), Some(version)) =
        (&status.watcher, status.protocol, status.version.as_deref())
    {
        println!(
            "daemon: running{}",
            status
                .pid
                .map(|pid| format!(" (pid {pid})"))
                .unwrap_or_default()
        );
        println!("protocol: {protocol}");
        println!("version: {version}");
        println!(
            "compatible: {}",
            if status.compatible { "yes" } else { "no" }
        );
        println!(
            "watcher: {} (roots {}, overflows {}, queue rescans {})",
            watcher.state,
            watcher.watched_roots,
            watcher.overflow_recoveries,
            watcher.queue_rescans
        );
        if let Some(root) = &watcher.initializing_root {
            println!("initializing root: {}", sanitize_terminal(root));
        }
        if let Some(watch_ms) = watcher.initial_watch_ms {
            println!("initial watch setup: {watch_ms} ms");
        }
        if let Some(recovery_ms) = watcher.last_recovery_ms {
            println!("last overflow recovery: {recovery_ms} ms");
        }
        if let Some(endpoint) = &status.endpoint {
            println!("endpoint: {}", sanitize_terminal(endpoint));
        }
        if let Some(last_event) = watcher.last_event_unix_ms {
            println!("last event unix ms: {last_event}");
        }
        if let Some(error) = &watcher.last_error {
            println!("watcher error: {}", sanitize_terminal(error));
        }
        println!("log: {log}");
    } else {
        println!("daemon: listening but incompatible or unresponsive");
        println!("compatible: no");
        println!("log: {log}");
        if let Some(error) = &status.error {
            eprintln!("status request failed: {}", sanitize_terminal(error));
        }
    }
}

pub(crate) fn daemon_status(json: bool) -> Result<()> {
    let status = collect_daemon_status()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }
    print_daemon_status(&status);
    Ok(())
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
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            println!(
                "no daemon log yet: {}",
                sanitize_terminal(&path.display().to_string())
            );
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let contents = String::from_utf8_lossy(&bytes);
    let lines = lines.max(1);
    let output = contents.lines().rev().take(lines).collect::<Vec<_>>();
    for line in output.into_iter().rev() {
        println!("{}", sanitize_log_text(line));
    }
    if !follow {
        return Ok(());
    }
    let mut offset = bytes.len() as u64;
    let mut pending = Vec::new();
    loop {
        thread::sleep(Duration::from_millis(250));
        let mut stdout = io::stdout().lock();
        emit_appended_log(&path, &mut offset, &mut pending, &mut stdout)?;
    }
}

/// Tail the log file from `offset`, resetting on rotation/truncation and
/// emitting valid UTF-8 incrementally while buffering incomplete characters.
fn emit_appended_log(
    path: &Path,
    offset: &mut u64,
    pending: &mut Vec<u8>,
    writer: &mut impl Write,
) -> Result<()> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Daemon restart/rotation can briefly remove the log path; replay
            // the replacement file from the start once it appears.
            *offset = 0;
            pending.clear();
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let length = metadata.len();
    if length < *offset {
        // Daemon restarted and rotated/truncated the log.
        *offset = 0;
        pending.clear();
    }
    if length == *offset {
        return Ok(());
    }
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            *offset = 0;
            pending.clear();
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    file.seek(SeekFrom::Start(*offset))?;
    let mut appended = Vec::new();
    file.read_to_end(&mut appended)?;
    *offset += appended.len() as u64;
    pending.extend_from_slice(&appended);
    let output = decode_utf8_incremental(pending);
    if !output.is_empty() {
        writer.write_all(sanitize_log_text(&output).as_bytes())?;
        writer.flush()?;
    }
    Ok(())
}

/// Keeps log line structure while escaping terminal control sequences.
fn sanitize_log_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for character in text.chars() {
        if character == '\n' {
            output.push('\n');
        } else if is_unsafe_display_char(character) {
            output.extend(character.escape_default());
        } else {
            output.push(character);
        }
    }
    output
}

/// Decodes as much valid UTF-8 as possible, keeping an incomplete trailing
/// sequence in `pending` for the next chunk. Invalid bytes become U+FFFD.
fn decode_utf8_incremental(pending: &mut Vec<u8>) -> String {
    let mut output = String::new();
    loop {
        match std::str::from_utf8(pending) {
            Ok(text) => {
                output.push_str(text);
                pending.clear();
                break;
            }
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                let valid = std::str::from_utf8(&pending[..valid_up_to])
                    .expect("valid_up_to marks a valid UTF-8 prefix");
                output.push_str(valid);
                match error.error_len() {
                    None => {
                        pending.drain(..valid_up_to);
                        break;
                    }
                    Some(invalid_len) => {
                        output.push('\u{FFFD}');
                        pending.drain(..valid_up_to + invalid_len);
                    }
                }
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_path(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "flashfind-manage-{label}-{}-{nonce}",
            std::process::id()
        ))
    }

    #[test]
    fn daemon_status_serializes_expected_fields() {
        let watcher = WatcherHealth {
            state: "healthy".into(),
            watched_roots: 2,
            ..WatcherHealth::default()
        };
        let status = DaemonStatus {
            running: true,
            listening: true,
            compatible: true,
            pid: Some(42),
            protocol: Some(IPC_PROTOCOL_VERSION),
            version: Some("1.2.3".into()),
            watcher: Some(watcher),
            endpoint: Some("127.0.0.1:1234".into()),
            error: None,
            log: "/tmp/daemon.log".into(),
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["running"], true);
        assert_eq!(value["listening"], true);
        assert_eq!(value["compatible"], true);
        assert_eq!(value["pid"], 42);
        assert_eq!(value["protocol"], IPC_PROTOCOL_VERSION);
        assert_eq!(value["version"], "1.2.3");
        assert_eq!(value["watcher"]["state"], "healthy");
        assert_eq!(value["watcher"]["watched_roots"], 2);
        assert_eq!(value["endpoint"], "127.0.0.1:1234");
        assert!(value["error"].is_null());
        assert_eq!(value["log"], "/tmp/daemon.log");
    }

    #[test]
    fn log_follow_handles_truncation_and_missing_file() {
        let path = test_path("follow-truncate");
        fs::write(&path, b"hello\nworld\n").unwrap();
        let mut offset = fs::metadata(&path).unwrap().len();
        let mut pending = Vec::new();
        let mut output = Vec::new();

        fs::write(&path, b"new\n").unwrap();
        emit_appended_log(&path, &mut offset, &mut pending, &mut output).unwrap();
        assert_eq!(output, b"new\n");
        assert_eq!(offset, 4);

        fs::remove_file(&path).unwrap();
        emit_appended_log(&path, &mut offset, &mut pending, &mut output).unwrap();
        assert_eq!(offset, 0);

        fs::write(&path, b"back\n").unwrap();
        emit_appended_log(&path, &mut offset, &mut pending, &mut output).unwrap();
        assert_eq!(output, b"new\nback\n");
        assert_eq!(offset, 5);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn log_follow_buffers_split_utf8_sequences() {
        let path = test_path("follow-utf8");
        fs::write(&path, b"").unwrap();
        let mut offset = 0;
        let mut pending = Vec::new();
        let mut output = Vec::new();

        fs::write(&path, [0xE6, 0x8A]).unwrap();
        emit_appended_log(&path, &mut offset, &mut pending, &mut output).unwrap();
        assert!(output.is_empty());
        assert_eq!(offset, 2);
        assert_eq!(pending, vec![0xE6, 0x8A]);

        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&[0xA5, b'\n']).unwrap();
        drop(file);
        emit_appended_log(&path, &mut offset, &mut pending, &mut output).unwrap();
        assert_eq!(String::from_utf8(output).unwrap(), "报\n");
        assert_eq!(offset, 4);
        assert!(pending.is_empty());
        let _ = fs::remove_file(&path);
    }
}
