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
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::cli::MAX_SEARCH_LIMIT;
use crate::daemon::WriterHandle;

const MAX_INDEX_ROOTS: usize = 64;
const MAX_ROOT_PATH_BYTES: usize = 4096;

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
    pub(crate) writer: Option<&'a WriterHandle>,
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
        writer,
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
        Request::Index { roots } => {
            if roots.len() > MAX_INDEX_ROOTS {
                Response::error(
                    ErrorKind::Other,
                    format!(
                        "too many index roots ({}); maximum is {MAX_INDEX_ROOTS}",
                        roots.len()
                    ),
                )
            } else if let Some(root) = roots.iter().find(|root| root.len() > MAX_ROOT_PATH_BYTES) {
                Response::error(
                    ErrorKind::Other,
                    format!(
                        "index root path is too long ({} bytes; maximum is {MAX_ROOT_PATH_BYTES})",
                        root.len()
                    ),
                )
            } else {
                match writer {
                    Some(writer) => {
                        let roots = roots.into_iter().map(std::path::PathBuf::from).collect();
                        match writer.index_roots(roots) {
                            Ok(stats) => Response::Indexed(stats),
                            Err(error) => Response::error(ErrorKind::Io, error.to_string()),
                        }
                    }
                    None => Response::error(ErrorKind::Internal, "index writer is unavailable"),
                }
            }
        }
        Request::RemoveRoot { path } => match writer {
            Some(writer) => match writer.remove_root(PathBuf::from(&path)) {
                Ok(true) => Response::Ok(format!("removed {path}")),
                Ok(false) => Response::Ok(format!("not a registered root: {path}")),
                Err(error) => Response::error(ErrorKind::Io, error.to_string()),
            },
            None => Response::error(ErrorKind::Internal, "index writer is unavailable"),
        },
        Request::Delete { path } => match trash.trash(Path::new(&path)) {
            Ok(_) => Response::Ok("moved to trash".into()),
            Err(error) => Response::error(ErrorKind::Io, error.to_string()),
        },
        Request::Undo => match trash.restore(None) {
            Ok(entry) => Response::Ok(format!("restored {}", entry.original.display())),
            Err(error) => Response::error(ErrorKind::Io, error.to_string()),
        },
        Request::Rename { from, to } => {
            let from_path = Path::new(&from);
            let to_path = Path::new(&to);
            if from_path == to_path {
                Response::error(
                    ErrorKind::Io,
                    format!(
                        "source and destination are the same path: {}",
                        from_path.display()
                    ),
                )
            } else if fs::symlink_metadata(to_path).is_ok() {
                // Refuse silent replacement of an existing entry (Unix rename
                // would overwrite it atomically, destroying the destination).
                Response::error(
                    ErrorKind::Io,
                    format!("destination already exists: {}", to_path.display()),
                )
            } else {
                match flashfind::platform::rename_noreplace(from_path, to_path) {
                    Ok(()) => Response::Ok(format!("renamed to {to}")),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        Response::error(
                            ErrorKind::Io,
                            format!("destination already exists: {}", to_path.display()),
                        )
                    }
                    Err(error) => {
                        let kind = if error.kind() == std::io::ErrorKind::NotFound {
                            ErrorKind::NotFound
                        } else {
                            ErrorKind::Io
                        };
                        Response::error(
                            kind,
                            format!(
                                "could not rename {} to {}: {error}",
                                from_path.display(),
                                to_path.display()
                            ),
                        )
                    }
                }
            }
        }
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
    use crate::daemon::{process_writer_commands, writer_channel};
    use flashfind::index::SortKey;
    use notify::{Config, RecommendedWatcher, Watcher};
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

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
                writer: None,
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
                writer: None,
            },
        )
        .unwrap();
        match &deleted.response {
            Response::Ok(message) => assert_eq!(message, "moved to trash"),
            _ => panic!("expected delete to succeed"),
        }
        assert!(!file.exists());

        let undone = execute(
            Request::Undo,
            Context {
                index: &index,
                health: &health,
                trash: &trash,
                writer: None,
            },
        )
        .unwrap();
        assert!(matches!(undone.response, Response::Ok(_)));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "payload");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rename_refuses_to_overwrite_an_existing_destination() {
        let dir = fixture("rename-conflict");
        let index = Index::open(":memory:").unwrap();
        let health = health();
        let trash = TrashBin::open(dir.join("trash")).unwrap();
        let source = dir.join("source.txt");
        let destination = dir.join("existing.txt");
        fs::write(&source, "source").unwrap();
        fs::write(&destination, "keep me").unwrap();
        let outcome = execute(
            Request::Rename {
                from: source.to_string_lossy().into_owned(),
                to: destination.to_string_lossy().into_owned(),
            },
            Context {
                index: &index,
                health: &health,
                trash: &trash,
                writer: None,
            },
        )
        .unwrap();
        match &outcome.response {
            Response::Error(error) => {
                assert_eq!(error.kind, ErrorKind::Io);
                assert!(error.message.contains("destination already exists"));
            }
            _ => panic!("expected rename conflict"),
        }
        assert_eq!(fs::read_to_string(&destination).unwrap(), "keep me");
        assert!(source.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rename_rejects_same_source_and_destination() {
        let dir = fixture("rename-same");
        let index = Index::open(":memory:").unwrap();
        let health = health();
        let trash = TrashBin::open(dir.join("trash")).unwrap();
        let file = dir.join("same.txt");
        fs::write(&file, "keep").unwrap();
        let path = file.to_string_lossy().into_owned();
        let outcome = execute(
            Request::Rename {
                from: path.clone(),
                to: path,
            },
            Context {
                index: &index,
                health: &health,
                trash: &trash,
                writer: None,
            },
        )
        .unwrap();
        match outcome.response {
            Response::Error(error) => {
                assert_eq!(error.kind, ErrorKind::Io);
                assert!(error
                    .message
                    .contains("source and destination are the same path"));
            }
            _ => panic!("expected same-path error"),
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rename_reports_missing_source_as_not_found() {
        let dir = fixture("rename-missing");
        let index = Index::open(":memory:").unwrap();
        let health = health();
        let trash = TrashBin::open(dir.join("trash")).unwrap();
        let source = dir.join("missing.txt");
        let destination = dir.join("replacement.txt");
        let outcome = execute(
            Request::Rename {
                from: source.to_string_lossy().into_owned(),
                to: destination.to_string_lossy().into_owned(),
            },
            Context {
                index: &index,
                health: &health,
                trash: &trash,
                writer: None,
            },
        )
        .unwrap();
        match outcome.response {
            Response::Error(error) => {
                assert_eq!(error.kind, ErrorKind::NotFound);
                assert!(error.message.contains(&source.display().to_string()));
                assert!(error.message.contains(&destination.display().to_string()));
            }
            _ => panic!("expected not-found error"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rename_reports_the_destination_on_success() {
        let dir = fixture("rename-success");
        let index = Index::open(":memory:").unwrap();
        let health = health();
        let trash = TrashBin::open(dir.join("trash")).unwrap();
        let source = dir.join("before.txt");
        let destination = dir.join("after.txt");
        fs::write(&source, "payload").unwrap();
        let outcome = execute(
            Request::Rename {
                from: source.to_string_lossy().into_owned(),
                to: destination.to_string_lossy().into_owned(),
            },
            Context {
                index: &index,
                health: &health,
                trash: &trash,
                writer: None,
            },
        )
        .unwrap();
        match outcome.response {
            Response::Ok(message) => {
                assert_eq!(message, format!("renamed to {}", destination.display()));
            }
            _ => panic!("expected rename success"),
        }
        assert!(!source.exists());
        assert_eq!(fs::read_to_string(&destination).unwrap(), "payload");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn index_requests_reject_excessive_root_counts_and_paths() {
        let dir = fixture("index-limits");
        let index = Index::open(":memory:").unwrap();
        let health = health();
        let trash = TrashBin::open(dir.join("trash")).unwrap();
        let context = || Context {
            index: &index,
            health: &health,
            trash: &trash,
            writer: None,
        };

        let too_many = execute(
            Request::Index {
                roots: (0..MAX_INDEX_ROOTS + 1)
                    .map(|index| format!("/tmp/root-{index}"))
                    .collect(),
            },
            context(),
        )
        .unwrap()
        .response;
        match too_many {
            Response::Error(error) => assert!(error.message.contains("too many index roots")),
            _ => panic!("expected root-count error"),
        }

        let too_long = execute(
            Request::Index {
                roots: vec!["/".repeat(MAX_ROOT_PATH_BYTES + 1)],
            },
            context(),
        )
        .unwrap()
        .response;
        match too_long {
            Response::Error(error) => assert!(error.message.contains("path is too long")),
            _ => panic!("expected root-path error"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn remove_root_request_updates_writer_and_reports_unknown_roots() {
        let dir = fixture("remove-root");
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        let registered = dir.join("registered");
        let unknown = dir.join("unknown");
        fs::create_dir_all(&registered).unwrap();
        fs::create_dir_all(&unknown).unwrap();
        fs::write(registered.join("needle.txt"), "x").unwrap();
        let mut writer_index = Index::open(data.join("index.sqlite3")).unwrap();
        writer_index.index_root(&registered).unwrap();

        let (handle, receiver) = writer_channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop);
        let worker_root = registered.clone();
        let worker = thread::spawn(move || {
            let mut watcher = RecommendedWatcher::new(|_| {}, Config::default()).unwrap();
            let mut roots = vec![worker_root.clone()];
            let mut watched = HashSet::from([worker_root]);
            let mut unwatched = HashSet::new();
            while !stop_worker.load(Ordering::Acquire) {
                process_writer_commands(
                    &receiver,
                    &mut writer_index,
                    &mut watcher,
                    &mut roots,
                    &mut watched,
                    &mut unwatched,
                );
                thread::sleep(Duration::from_millis(2));
            }
            (writer_index, roots, watched, unwatched)
        });

        let index = Index::open(":memory:").unwrap();
        let health = health();
        let trash = TrashBin::open(dir.join("trash")).unwrap();

        let removed = execute(
            Request::RemoveRoot {
                path: registered.to_string_lossy().into_owned(),
            },
            Context {
                index: &index,
                health: &health,
                trash: &trash,
                writer: Some(&handle),
            },
        )
        .unwrap();
        match removed.response {
            Response::Ok(message) => {
                assert_eq!(message, format!("removed {}", registered.display()));
            }
            _ => panic!("expected root removal"),
        }

        let missing = execute(
            Request::RemoveRoot {
                path: unknown.to_string_lossy().into_owned(),
            },
            Context {
                index: &index,
                health: &health,
                trash: &trash,
                writer: Some(&handle),
            },
        )
        .unwrap();
        match missing.response {
            Response::Ok(message) => {
                assert_eq!(
                    message,
                    format!("not a registered root: {}", unknown.display())
                );
            }
            _ => panic!("expected not-registered response"),
        }

        drop(handle);
        stop.store(true, Ordering::Release);
        let (writer_index, roots, watched, unwatched) = worker.join().unwrap();
        assert!(roots.is_empty());
        assert!(watched.is_empty());
        assert!(unwatched.is_empty());
        assert!(writer_index.indexed_roots().unwrap().is_empty());
        assert!(writer_index.search("needle", 10).unwrap().is_empty());
        let _ = fs::remove_dir_all(dir);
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
                writer: None,
            },
        )
        .unwrap();
        assert!(outcome.shutdown);
        let _ = std::fs::remove_dir_all(dir);
    }
}
