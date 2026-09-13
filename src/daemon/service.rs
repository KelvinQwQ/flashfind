//! Request execution: the single place that maps protocol requests to index
//! queries and filesystem side effects.
//!
//! Keeping this independent from the socket framing means the request
//! semantics can be unit tested directly, and future clients (a GUI, an MCP
//! bridge) can reuse the same behaviour instead of re-implementing it.

use anyhow::Result;
use flashfind::index::QuerySyntaxError;
use flashfind::platform::{open_parent_path, open_path};
use flashfind::protocol::{
    ErrorKind, Request, Response, SearchReply, WatcherHealth, IPC_PROTOCOL_VERSION,
};
use flashfind::trash::TrashBin;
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

/// Everything a request may act on, passed explicitly so semantics can be
/// tested without sockets or the real per-user data directory.
pub(crate) struct Context<'a> {
    pub(crate) index: &'a Index,
    pub(crate) health: &'a Arc<Mutex<WatcherHealth>>,
    pub(crate) trash: &'a TrashBin,
}

/// Executes a request against the index, watcher health, and trash.
///
/// Operation failures are reported to the caller as `Response::Error`; this
/// returns `Err` only when a response cannot be produced at all.
pub(crate) fn execute(request: Request, context: Context<'_>) -> Result<Outcome> {
    let Context {
        index,
        health,
        trash,
    } = context;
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
            sort,
        } => {
            match index.search_expression_page(
                &query,
                offset,
                limit.clamp(1, MAX_SEARCH_LIMIT),
                sort,
            ) {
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
            }
        }
        Request::Delete { path } => match trash.trash(Path::new(&path)) {
            Ok(_) => Response::Ok("moved to trash (Ctrl-Z to undo)".into()),
            Err(error) => Response::error(ErrorKind::Io, error.to_string()),
        },
        Request::Undo => match trash.restore(None) {
            Ok(entry) => Response::Ok(format!("restored {}", entry.original.display())),
            Err(error) => Response::error(ErrorKind::Io, error.to_string()),
        },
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
    use flashfind::index::SortKey;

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

    fn health() -> Arc<Mutex<WatcherHealth>> {
        Arc::new(Mutex::new(WatcherHealth::default()))
    }

    fn search(
        index: &Index,
        health: &Arc<Mutex<WatcherHealth>>,
        trash: &TrashBin,
        query: &str,
    ) -> Response {
        execute(
            Request::Search {
                query: query.into(),
                offset: 0,
                limit: 10,
                sort: SortKey::Relevance,
            },
            Context {
                index,
                health,
                trash,
            },
        )
        .unwrap()
        .response
    }

    #[test]
    fn search_request_returns_a_page() {
        let dir = fixture("search");
        std::fs::write(dir.join("service-needle.txt"), "x").unwrap();
        let mut index = Index::open(":memory:").unwrap();
        index.index_root(&dir).unwrap();
        let health = health();
        let trash = TrashBin::open(dir.join("trash")).unwrap();
        match search(&index, &health, &trash, "service-needle") {
            Response::Results(reply) => {
                let page = reply.into_page();
                assert!(page
                    .results
                    .iter()
                    .any(|result| result.path.ends_with("service-needle.txt")));
            }
            _ => panic!("expected a results response"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn invalid_query_is_reported_as_a_protocol_error() {
        let dir = fixture("query");
        let index = Index::open(":memory:").unwrap();
        let health = health();
        let trash = TrashBin::open(dir.join("trash")).unwrap();
        assert!(matches!(
            search(&index, &health, &trash, "\"unclosed"),
            Response::Error(_)
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn delete_moves_to_trash_and_undo_restores() {
        let dir = fixture("undo");
        let index = Index::open(":memory:").unwrap();
        let health = health();
        let trash = TrashBin::open(dir.join("trash")).unwrap();
        let file = dir.join("doomed.txt");
        std::fs::write(&file, "payload").unwrap();

        let deleted = execute(
            Request::Delete {
                path: file.to_string_lossy().into_owned(),
            },
            Context {
                index: &index,
                health: &health,
                trash: &trash,
            },
        )
        .unwrap();
        assert!(matches!(deleted.response, Response::Ok(_)));
        assert!(!file.exists());

        let undone = execute(
            Request::Undo,
            Context {
                index: &index,
                health: &health,
                trash: &trash,
            },
        )
        .unwrap();
        assert!(matches!(undone.response, Response::Ok(_)));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "payload");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn shutdown_sets_the_shutdown_flag() {
        let dir = fixture("shutdown");
        let index = Index::open(":memory:").unwrap();
        let health = health();
        let trash = TrashBin::open(dir.join("trash")).unwrap();
        let outcome = execute(
            Request::Shutdown,
            Context {
                index: &index,
                health: &health,
                trash: &trash,
            },
        )
        .unwrap();
        assert!(outcome.shutdown);
        let _ = std::fs::remove_dir_all(dir);
    }
}
