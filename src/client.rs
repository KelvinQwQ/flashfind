//! Authenticated local IPC to a running daemon.
//!
//! This module knows only how to find the endpoint, authenticate, and exchange
//! one request. Daemon lifecycle (starting, stopping, logs) lives in
//! [`crate::daemon::manage`], which depends on this module rather than the
//! other way around.

use anyhow::{bail, Context, Result};
use flashfind::protocol::{Request, Response, WireRequest};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::daemon::paths::{DAEMON_ENDPOINT_NAME, IPC_TOKEN_NAME};

/// Reads the loopback endpoint the daemon advertised for this data directory.
pub(crate) fn daemon_endpoint() -> Result<std::net::SocketAddr> {
    let path = flashfind::data_dir()?.join(DAEMON_ENDPOINT_NAME);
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
    let _ = stream.set_nodelay(true);
    let timeout = match &request {
        Request::Index { .. } => {
            // Rebuilding a root can take minutes; the daemon writer replies when
            // the transactional rebuild has finished.
            Duration::from_secs(3600)
        }
        // Moving a large directory across filesystems to/from the trash is a
        // synchronous copy that can legitimately outlive the normal IPC limit.
        Request::Delete { .. } | Request::Undo => Duration::from_secs(600),
        _ => Duration::from_secs(15),
    };
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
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
    let directory = flashfind::ensure_data_dir()?;
    let path = directory.join(IPC_TOKEN_NAME);
    if let Ok(token) = fs::read_to_string(&path) {
        if token_is_complete(&token) {
            restrict_token_permissions(&path);
            return Ok(token);
        }
    }
    let mut bytes = [0_u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| anyhow::anyhow!("could not generate IPC secret: {error}"))?;
    let token = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let temporary = directory.join(format!("ipc.token.tmp.{}.{nonce}", std::process::id()));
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
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    // Publish the complete token without overwriting a concurrent creator.
    let published = fs::hard_link(&temporary, &path);
    let _ = fs::remove_file(&temporary);
    match published {
        Ok(()) => Ok(token),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            for _ in 0..50 {
                if let Ok(existing) = fs::read_to_string(&path) {
                    if token_is_complete(&existing) {
                        restrict_token_permissions(&path);
                        return Ok(existing);
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            bail!(
                "IPC token file is incomplete or invalid: {}",
                path.display()
            )
        }
        Err(error) => Err(error).with_context(|| format!("could not create {}", path.display())),
    }
}

fn token_is_complete(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn restrict_token_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Cheap liveness probe: can a TCP connection be established?
pub(crate) fn daemon_is_listening() -> bool {
    daemon_endpoint().ok().is_some_and(|endpoint| {
        TcpStream::connect_timeout(&endpoint, Duration::from_millis(100)).is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_must_be_64_hex_characters() {
        assert!(token_is_complete(&"ab".repeat(32)));
        assert!(!token_is_complete(""));
        assert!(!token_is_complete(&"ab".repeat(31)));
        assert!(!token_is_complete(&format!("{}zz", "a".repeat(62))));
        assert!(!token_is_complete(&format!("{} ", "a".repeat(63))));
    }
}
