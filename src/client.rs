//! Authenticated local IPC to a running daemon.
//!
//! This module knows only how to find the endpoint, authenticate, and exchange
//! one request. Daemon lifecycle (starting, stopping, logs) lives in
//! [`crate::daemon::manage`], which depends on this module rather than the
//! other way around.

use anyhow::{Context, Result};
use flashfind::data_dir;
use flashfind::protocol::{Request, Response, WireRequest};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::time::Duration;

use crate::daemon::paths::{DAEMON_ENDPOINT_NAME, IPC_TOKEN_NAME};

/// Reads the loopback endpoint the daemon advertised for this data directory.
pub(crate) fn daemon_endpoint() -> Result<std::net::SocketAddr> {
    let path = data_dir()?.join(DAEMON_ENDPOINT_NAME);
    let endpoint = fs::read_to_string(&path)
        .with_context(|| format!("could not read daemon endpoint {}", path.display()))?;
    endpoint
        .trim()
        .parse()
        .with_context(|| format!("invalid daemon endpoint in {}", path.display()))
}

/// Sends one authenticated request and returns the response.
pub(crate) fn send_request(request: Request) -> Result<Response> {
    let mut stream = TcpStream::connect_timeout(&daemon_endpoint()?, Duration::from_millis(250))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    serde_json::to_writer(
        &mut stream,
        &WireRequest {
            token: ipc_token()?,
            request,
        },
    )?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

/// Returns the per-data-directory IPC secret, creating it on first use.
pub(crate) fn ipc_token() -> Result<String> {
    let directory = data_dir()?;
    fs::create_dir_all(&directory)?;
    let path = directory.join(IPC_TOKEN_NAME);
    if let Ok(token) = fs::read_to_string(&path) {
        return Ok(token);
    }
    let mut bytes = [0_u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| anyhow::anyhow!("could not generate IPC secret: {error}"))?;
    let token = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    fs::write(&path, &token)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(token)
}

/// Cheap liveness probe: can a TCP connection be established?
pub(crate) fn daemon_is_listening() -> bool {
    daemon_endpoint().ok().is_some_and(|endpoint| {
        TcpStream::connect_timeout(&endpoint, Duration::from_millis(100)).is_ok()
    })
}
