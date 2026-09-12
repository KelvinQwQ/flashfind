//! Request execution: the single place that maps protocol requests to index
//! queries and filesystem side effects.
//!
//! Keeping this independent from the socket framing means the request
//! semantics can be unit tested directly, and future clients (a GUI, an MCP
//! bridge) can reuse the same behaviour instead of re-implementing it.

use anyhow::Result;
use flashfind::index::QuerySyntaxError;
use flashfind::platform::{delete_path, open_parent_path, open_path};
use flashfind::protocol::{
    ErrorKind, Request, Response, SearchReply, WatcherHealth, IPC_PROTOCOL_VERSION,
};
use flashfind::Index;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::cli::MAX_SEARCH_LIMIT;

/// Result of one authenticated request.
pub(crate) struct Outcome {
    pub(crate) response: Response,
    pub(crate) shutdown: bool,
}

/// Executes a request against the index and watcher health state.
///
/// Operation failures are reported to the caller as `Response::Error`; this
/// returns `Err` only when a response cannot be produced at all.
pub(crate) fn execute(
    request: Request,
    index: &Index,
    health: &Arc<Mutex<WatcherHealth>>,
) -> Result<Outcome> {
    let response = match request {
        Request::Ping => Response::Pong,
        Request::Status => Response::Status {
            protocol: IPC_PROTOCOL_VERSION,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            watcher: health.lock().expect("watcher health lock poisoned").clone(),
        },
        Request::Search {
            query,
            offset,
            limit,
        } => match index.search_expression_page(&query, offset, limit.clamp(1, MAX_SEARCH_LIMIT)) {
            Ok(results) => Response::Results(SearchReply::Page(results)),
            Err(error) => {
                // A malformed expression is a user error; anything else is a
                // server-side failure worth surfacing differently.
                let kind = if error.downcast_ref::<QuerySyntaxError>().is_some() {
                    ErrorKind::Query
                } else {
                    ErrorKind::Internal
                };
                Response::error(kind, error.to_string())
            }
        },
        Request::Delete { path } => operation(delete_path(Path::new(&path)), "deleted"),
        Request::Rename { from, to } => operation(fs::rename(&from, &to), "renamed"),
        Request::Open { path } => operation(open_path(Path::new(&path)), "opened"),
        Request::OpenParent { path } => operation(
            open_parent_path(Path::new(&path)),
            "opened containing directory",
        ),
        Request::Shutdown => {
            return Ok(Outcome {
                response: Response::Ok("shutting down".into()),
                shutdown: true,
            })
        }
    };
    Ok(Outcome {
        response,
        shutdown: false,
    })
}

fn operation<E: std::fmt::Display>(result: std::result::Result<(), E>, success: &str) -> Response {
    match result {
        Ok(()) => Response::Ok(success.to_owned()),
        Err(error) => Response::error(ErrorKind::Io, error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health() -> Arc<Mutex<WatcherHealth>> {
        Arc::new(Mutex::new(WatcherHealth::default()))
    }

    fn fixture(label: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "flashfind-service-{label}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn search_request_returns_a_page() {
        let dir = fixture("search");
        std::fs::write(dir.join("service-needle.txt"), "x").unwrap();
        let mut index = Index::open(":memory:").unwrap();
        index.index_root(&dir).unwrap();
        let outcome = execute(
            Request::Search {
                query: "service-needle".into(),
                offset: 0,
                limit: 10,
            },
            &index,
            &health(),
        )
        .unwrap();
        match outcome.response {
            Response::Results(reply) => {
                let page = reply.into_page();
                assert!(page
                    .results
                    .iter()
                    .any(|result| result.path.ends_with("service-needle.txt")));
            }
            _ => panic!("expected a results response"),
        }
        assert!(!outcome.shutdown);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn invalid_query_is_reported_as_a_protocol_error() {
        let index = Index::open(":memory:").unwrap();
        let outcome = execute(
            Request::Search {
                query: "\"unclosed".into(),
                offset: 0,
                limit: 10,
            },
            &index,
            &health(),
        )
        .unwrap();
        assert!(matches!(outcome.response, Response::Error(_)));
        assert!(!outcome.shutdown);
    }

    #[test]
    fn shutdown_sets_the_shutdown_flag() {
        let index = Index::open(":memory:").unwrap();
        let outcome = execute(Request::Shutdown, &index, &health()).unwrap();
        assert!(outcome.shutdown);
    }
}
