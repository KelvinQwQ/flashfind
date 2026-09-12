//! Versioned local IPC protocol shared by the CLI/TUI clients and the daemon.

use serde::{Deserialize, Serialize};

use crate::index::{SearchPage, SearchResult};

/// Bumped whenever the wire format changes incompatibly.
pub const IPC_PROTOCOL_VERSION: u16 = 6;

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

#[derive(Serialize, Deserialize)]
pub enum Response {
    Pong,
    Status {
        protocol: u16,
        version: String,
        watcher: WatcherHealth,
    },
    Results(SearchReply),
    Ok(String),
    Error(String),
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
            },
        };
        let json = serde_json::to_string(&wire).unwrap();
        let back: WireRequest = serde_json::from_str(&json).unwrap();
        match back.request {
            Request::Search {
                query,
                offset,
                limit,
            } => {
                assert_eq!(query, "报告 & *.pdf");
                assert_eq!((offset, limit), (20, 50));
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
    fn status_response_round_trips() {
        let response = Response::Status {
            protocol: IPC_PROTOCOL_VERSION,
            version: "0.1.16".into(),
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
}
