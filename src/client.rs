//! Local IPC client and daemon bootstrap used by the CLI and TUI.

use anyhow::{bail, Context, Result};
use flashfind::data_dir;
use flashfind::protocol::{Request, Response, WatcherHealth, WireRequest, IPC_PROTOCOL_VERSION};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::time::Duration;

use crate::daemon::manage::{start_daemon, DAEMON_ENDPOINT_NAME};

pub(crate) fn daemon_endpoint() -> Result<std::net::SocketAddr> {
    let path = data_dir()?.join(DAEMON_ENDPOINT_NAME);
    let endpoint = fs::read_to_string(&path)
        .with_context(|| format!("could not read daemon endpoint {}", path.display()))?;
    endpoint
        .trim()
        .parse()
        .with_context(|| format!("invalid daemon endpoint in {}", path.display()))
}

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

pub(crate) fn ipc_token() -> Result<String> {
    let directory = data_dir()?;
    fs::create_dir_all(&directory)?;
    let path = directory.join("ipc.token");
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

pub(crate) fn daemon_is_listening() -> bool {
    daemon_endpoint().ok().is_some_and(|endpoint| {
        TcpStream::connect_timeout(&endpoint, Duration::from_millis(100)).is_ok()
    })
}

pub(crate) fn daemon_status_response() -> Result<(u16, String, WatcherHealth)> {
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
