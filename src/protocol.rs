//! Versioned local IPC protocol shared by the CLI/TUI clients and the daemon.

use serde::{Deserialize, Serialize};

use crate::index::{IndexedRootStats, SearchPage, SearchResult, SortKey};

/// Bumped whenever the wire format changes incompatibly.
pub const IPC_PROTOCOL_VERSION: u16 = 10;

#[derive(Serialize, Deserialize)]
pub struct WireRequest {
    pub token: String,
    pub request: Request,
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    Ping,
    Status,
    Search {
        query: String,
        offset: usize,
        limit: usize,
        #[serde(default)]
        sort: SortKey,
    },
    /// Rebuild one or more roots through the daemon's writer thread.
    Index {
        roots: Vec<String>,
    },
    /// Unregister a root and stop watching it through the daemon's writer thread.
    RemoveRoot {
        path: String,
    },
    Delete {
        path: String,
    },
    Rename {
        from: String,
        to: String,
    },
    Open {
        path: String,
    },
    OpenParent {
        path: String,
    },
    /// Restore the most recently trashed path.
    Undo,
    Shutdown,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum SearchReply {
    Page(SearchPage),
    // A freshly upgraded TUI/CLI can still query an old daemon until that
    // daemon is restarted; older daemons returned Results(Vec<SearchResult>).
    Legacy(Vec<SearchResult>),
}

impl SearchReply {
    pub fn into_page(self) -> SearchPage {
        match self {
            Self::Page(page) => page,
            Self::Legacy(results) => SearchPage {
                results,
                has_more: false,
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatcherHealth {
    pub state: String,
    pub watched_roots: usize,
    pub last_event_unix_ms: Option<i64>,
    pub last_error: Option<String>,
    pub overflow_recoveries: u64,
    pub last_recovery_ms: Option<u64>,
    pub queue_rescans: u64,
    pub initializing_root: Option<String>,
    pub initial_watch_ms: Option<u64>,
}

impl Default for WatcherHealth {
    fn default() -> Self {
        Self {
            state: "starting".into(),
            watched_roots: 0,
            last_event_unix_ms: None,
            last_error: None,
            overflow_recoveries: 0,
            last_recovery_ms: None,
            queue_rescans: 0,
            initializing_root: None,
            initial_watch_ms: None,
        }
    }
}

/// Machine-readable classification for a failed request.
///
/// Clients use this for control flow and user-facing wording instead of
/// parsing the human-readable message. Unknown variants decode as [`Other`],
/// so an older client can still read a newer daemon's error.
///
/// [`Other`]: ErrorKind::Other
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Missing or wrong IPC token.
    Unauthorized,
    /// Malformed search expression.
    Query,
    /// The requested path does not exist.
    NotFound,
    /// A filesystem operation failed.
    Io,
    /// Client/daemon protocol or version mismatch.
    Incompatible,
    /// Unexpected server-side failure.
    Internal,
    #[serde(other)]
    Other,
}

/// Reads both the current `{kind, message}` object and a legacy bare string,
/// so a new client can still understand an old daemon's error reply.
#[derive(Deserialize)]
#[serde(untagged)]
enum RawError {
    Message(String),
    Detailed { kind: ErrorKind, message: String },
}

/// A typed request failure. Serialized as `{kind, message}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "RawError")]
pub struct ProtocolError {
    pub kind: ErrorKind,
    pub message: String,
}

impl ProtocolError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl From<RawError> for ProtocolError {
    fn from(raw: RawError) -> Self {
        match raw {
            RawError::Message(message) => Self::new(ErrorKind::Other, message),
            RawError::Detailed { kind, message } => Self::new(kind, message),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub enum Response {
    Pong,
    Status {
        protocol: u16,
        version: String,
        watcher: WatcherHealth,
    },
    Results(SearchReply),
    Indexed(Vec<IndexedRootStats>),
    Ok(String),
    Error(ProtocolError),
}

impl Response {
    /// Builds a typed error response.
    pub fn error(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self::Error(ProtocolError::new(kind, message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_request_round_trips() {
        let wire = WireRequest {
            token: "t".into(),
            request: Request::Search {
                query: "报告 & *.pdf".into(),
                offset: 20,
                limit: 50,
                sort: SortKey::Size,
            },
        };
        let json = serde_json::to_string(&wire).unwrap();
        let back: WireRequest = serde_json::from_str(&json).unwrap();
        match back.request {
            Request::Search {
                query,
                offset,
                limit,
                sort,
            } => {
                assert_eq!(query, "报告 & *.pdf");
                assert_eq!((offset, limit), (20, 50));
                assert_eq!(sort, SortKey::Size);
            }
            _ => panic!("wrong request variant"),
        }
    }

    #[test]
    fn legacy_result_reply_is_upgraded_to_a_page() {
        let reply = SearchReply::Legacy(vec![SearchResult {
            path: std::path::PathBuf::from("/tmp/report.txt"),
            kind: crate::index::Kind::File,
            size: 7,
            modified: None,
        }]);
        let page = reply.into_page();
        assert_eq!(page.results.len(), 1);
        assert!(!page.has_more);
    }

    #[test]
    fn typed_error_round_trips_with_its_kind() {
        let response = Response::error(ErrorKind::Query, "unclosed quote");
        let json = serde_json::to_string(&response).unwrap();
        let back: Response = serde_json::from_str(&json).unwrap();
        match back {
            Response::Error(error) => {
                assert_eq!(error.kind, ErrorKind::Query);
                assert_eq!(error.message, "unclosed quote");
            }
            _ => panic!("expected an error response"),
        }
    }

    #[test]
    fn legacy_string_error_decodes_as_other() {
        // An older daemon sent `{"Error":"message"}`.
        let back: Response = serde_json::from_str(r#"{"Error":"boom"}"#).unwrap();
        match back {
            Response::Error(error) => {
                assert_eq!(error.kind, ErrorKind::Other);
                assert_eq!(error.message, "boom");
            }
            _ => panic!("expected an error response"),
        }
    }

    #[test]
    fn status_response_round_trips() {
        let response = Response::Status {
            protocol: IPC_PROTOCOL_VERSION,
            version: "0.1.17".into(),
            watcher: WatcherHealth {
                state: "healthy".into(),
                watched_roots: 1,
                ..WatcherHealth::default()
            },
        };
        let json = serde_json::to_string(&response).unwrap();
        let back: Response = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            back,
            Response::Status { protocol, .. } if protocol == IPC_PROTOCOL_VERSION
        ));
    }

    #[test]
    fn remove_root_request_round_trips() {
        let wire = WireRequest {
            token: "t".into(),
            request: Request::RemoveRoot {
                path: "/tmp/removed-root".into(),
            },
        };
        let json = serde_json::to_string(&wire).unwrap();
        let back: WireRequest = serde_json::from_str(&json).unwrap();
        match back.request {
            Request::RemoveRoot { path } => assert_eq!(path, "/tmp/removed-root"),
            _ => panic!("wrong request variant"),
        }
    }

    #[test]
    fn index_request_and_reply_round_trip() {
        let wire = WireRequest {
            token: "t".into(),
            request: Request::Index {
                roots: vec!["/tmp/a".into()],
            },
        };
        let json = serde_json::to_string(&wire).unwrap();
        let back: WireRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(back.request, Request::Index { roots } if roots == ["/tmp/a"]));

        let reply = Response::Indexed(vec![crate::index::IndexedRootStats {
            path: "/tmp/a".into(),
            indexed: 3,
            skipped: 1,
        }]);
        let json = serde_json::to_string(&reply).unwrap();
        let back: Response = serde_json::from_str(&json).unwrap();
        assert!(
            matches!(back, Response::Indexed(stats) if stats.len() == 1 && stats[0].indexed == 3)
        );
    }
}
