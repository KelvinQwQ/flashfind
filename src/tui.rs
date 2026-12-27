//! Terminal user interface.

mod draw;
mod input;

use anyhow::Result;
use crossterm::{
    cursor::Show,
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event as TerminalEvent, KeyEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use flashfind::protocol::{ErrorKind, Request, Response};
use flashfind::{SearchPage, SearchResult, SortKey};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::io;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::client::send_request;
use crate::daemon::ensure_daemon;
use draw::draw;
use input::{handle_key, handle_paste};

pub(crate) const TUI_PAGE_SIZE: usize = 200;

const EMPTY_QUERY_HINT: &str = "输入关键词；空格/& 为“且”，| 为“或”，支持 * 与 ?";
const SEARCHING_STATUS: &str = "搜索中…";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Search,
    Rename,
    ConfirmDelete,
    Help,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StatusKind {
    Info,
    Success,
    Warning,
    Error,
}

struct StickyStatus {
    message: String,
    kind: StatusKind,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum OperationKind {
    Open,
    OpenParent,
    Rename,
    Delete,
    Undo,
}

struct QueryRequest {
    generation: u64,
    query: String,
    offset: usize,
    sort: SortKey,
}

struct QueryResponse {
    generation: u64,
    offset: usize,
    result: std::result::Result<SearchPage, String>,
}

struct OperationRequest {
    kind: OperationKind,
    request: Request,
}

struct OperationResponse {
    kind: OperationKind,
    result: std::result::Result<Response, String>,
}

struct App {
    query: String,
    results: Vec<SearchResult>,
    selected: usize,
    has_more: bool,
    loading_more: bool,
    searching: bool,
    status: String,
    status_kind: StatusKind,
    mode: Mode,
    rename: String,
    rename_from: Option<String>,
    confirm_delete_path: Option<String>,
    submitted_query: String,
    sort: SortKey,
    generation: u64,
    changed_at: Instant,
    activity_started: Instant,
    pending_selection: Option<PathBuf>,
    /// Operation feedback kept visible across the automatic refresh query.
    sticky_status: Option<StickyStatus>,
    pending_op: Option<OperationKind>,
    query_sender: mpsc::Sender<QueryRequest>,
    query_receiver: mpsc::Receiver<QueryResponse>,
    op_sender: mpsc::Sender<OperationRequest>,
    op_receiver: mpsc::Receiver<OperationResponse>,
}

impl App {
    fn new() -> Self {
        let (query_sender, query_receiver) = start_query_worker();
        let (op_sender, op_receiver) = start_operation_worker();
        Self {
            query: String::new(),
            results: Vec::new(),
            selected: 0,
            has_more: false,
            loading_more: false,
            searching: false,
            status: EMPTY_QUERY_HINT.into(),
            status_kind: StatusKind::Info,
            mode: Mode::Search,
            rename: String::new(),
            rename_from: None,
            confirm_delete_path: None,
            submitted_query: String::new(),
            sort: SortKey::Relevance,
            generation: 0,
            changed_at: Instant::now(),
            activity_started: Instant::now(),
            pending_selection: None,
            sticky_status: None,
            pending_op: None,
            query_sender,
            query_receiver,
            op_sender,
            op_receiver,
        }
    }

    fn selected_path(&self) -> Option<String> {
        self.results
            .get(self.selected)
            .map(|result| result.path.to_string_lossy().into_owned())
    }

    fn selected_path_buf(&self) -> Option<PathBuf> {
        self.results
            .get(self.selected)
            .map(|result| result.path.clone())
    }

    /// Keeps a pending file-operation status visible unless the caller is
    /// explicitly reporting feedback about that operation.
    fn set_status(&mut self, status: impl Into<String>) {
        self.set_status_with(StatusKind::Info, status);
    }

    fn set_status_with(&mut self, kind: StatusKind, status: impl Into<String>) {
        if self.pending_op.is_none() {
            self.status = status.into();
            self.status_kind = kind;
        }
    }

    fn force_status(&mut self, kind: StatusKind, status: impl Into<String>) {
        self.status = status.into();
        self.status_kind = kind;
    }

    fn animating(&self) -> bool {
        self.searching || self.loading_more || self.pending_op.is_some()
    }

    /// Marks the query as edited. Selection resets immediately, while old
    /// results stay visible for a non-empty query until the new page arrives.
    fn query_edited(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.changed_at = Instant::now();
        self.activity_started = Instant::now();
        self.selected = 0;
        self.pending_selection = None;
        self.sticky_status = None;
        self.has_more = false;
        self.loading_more = false;
        self.submitted_query.clear();
        if self.query.trim().is_empty() {
            self.results.clear();
            self.searching = false;
            self.set_status(EMPTY_QUERY_HINT);
        } else {
            self.searching = true;
            self.set_status(SEARCHING_STATUS);
        }
    }

    fn reset_empty_query_state(&mut self) -> bool {
        let mut changed = false;
        if !self.results.is_empty() {
            self.results.clear();
            changed = true;
        }
        if self.selected != 0 {
            self.selected = 0;
            changed = true;
        }
        if self.has_more {
            self.has_more = false;
            changed = true;
        }
        if self.loading_more {
            self.loading_more = false;
            changed = true;
        }
        if self.searching {
            self.searching = false;
            changed = true;
        }
        if !self.submitted_query.is_empty() {
            self.submitted_query.clear();
            changed = true;
        }
        if self.pending_selection.take().is_some() {
            changed = true;
        }
        changed
    }

    /// Cycles the result ordering and forces the next poll to re-query while
    /// remembering the selected entry so it can be restored after reordering.
    fn cycle_sort(&mut self) {
        self.sort = match self.sort {
            SortKey::Relevance => SortKey::Name,
            SortKey::Name => SortKey::Size,
            SortKey::Size => SortKey::Modified,
            SortKey::Modified => SortKey::Relevance,
        };
        self.pending_selection = self.selected_path_buf();
        self.sticky_status = None;
        self.activity_started = Instant::now();
        self.set_status(format!("排序：{}", sort_label(self.sort)));
        if self.query.trim().is_empty() {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        self.changed_at = Instant::now();
        self.submitted_query.clear();
        self.has_more = false;
        self.loading_more = false;
        self.searching = true;
    }

    fn load_more(&mut self) {
        if !self.has_more || self.loading_more || self.query.trim().is_empty() {
            return;
        }
        self.loading_more = true;
        self.sticky_status = None;
        self.activity_started = Instant::now();
        self.set_status("正在加载更多…");
        if self
            .query_sender
            .send(QueryRequest {
                generation: self.generation,
                query: self.query.clone(),
                offset: self.results.len(),
                sort: self.sort,
            })
            .is_err()
        {
            self.loading_more = false;
            self.set_status_with(StatusKind::Error, "搜索线程不可用");
        }
    }

    fn reject_if_busy(&mut self) -> bool {
        let Some(kind) = self.pending_op else {
            return false;
        };
        self.force_status(
            StatusKind::Warning,
            format!("{}，请稍候…", pending_status(kind)),
        );
        true
    }

    /// File actions must not target stale rows while the query is debouncing
    /// or a new page is still loading. Explains why an action was ignored.
    fn can_act(&mut self) -> bool {
        if self.reject_if_busy() {
            return false;
        }
        if self.searching || self.query != self.submitted_query {
            self.set_status(SEARCHING_STATUS);
            return false;
        }
        if self.selected_path().is_none() {
            self.set_status_with(StatusKind::Warning, "没有可操作的结果");
            return false;
        }
        true
    }

    fn start_operation(&mut self, kind: OperationKind, request: Request) -> bool {
        if let Some(pending) = self.pending_op {
            self.force_status(
                StatusKind::Warning,
                format!("{}，请稍候…", pending_status(pending)),
            );
            return false;
        }
        self.pending_op = Some(kind);
        self.sticky_status = None;
        self.activity_started = Instant::now();
        self.force_status(StatusKind::Info, pending_status(kind));
        if self
            .op_sender
            .send(OperationRequest { kind, request })
            .is_err()
        {
            self.pending_op = None;
            self.force_status(StatusKind::Error, "操作线程不可用");
            return false;
        }
        true
    }

    /// Re-queries after a successful file operation so the index reflects the
    /// change (renames, deletes, and undo all alter indexed paths).
    fn schedule_refresh_after_operation(&mut self) {
        if self.query.trim().is_empty() {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        self.changed_at = Instant::now();
        self.submitted_query.clear();
        self.has_more = false;
        self.loading_more = false;
        self.pending_selection = None;
        self.searching = true;
        self.activity_started = Instant::now();
    }

    /// Polling never waits for IPC. A slow database, a cold filesystem cache,
    /// or an obsolete query can therefore never freeze key handling or redraw.
    /// Returns whether any visible state changed and a redraw is needed.
    fn refresh(&mut self) -> bool {
        let mut changed = false;
        while let Ok(response) = self.query_receiver.try_recv() {
            if response.generation != self.generation {
                continue; // An input event superseded this response.
            }
            changed = true;
            if response.offset == 0 {
                self.loading_more = false;
                self.searching = false;
                match response.result {
                    Ok(page) => {
                        self.results = page.results;
                        self.has_more = page.has_more;
                        let restore = self.pending_selection.take();
                        self.selected = restore
                            .and_then(|path| {
                                self.results.iter().position(|result| result.path == path)
                            })
                            .unwrap_or(0);
                        if let Some(sticky) = self.sticky_status.take() {
                            self.set_status_with(sticky.kind, sticky.message);
                        } else {
                            let status = result_status(&self.results, self.has_more, self.sort);
                            self.set_status(status);
                        }
                    }
                    Err(error) => {
                        self.results.clear();
                        self.selected = 0;
                        self.has_more = false;
                        self.pending_selection = None;
                        self.sticky_status = None;
                        self.set_status_with(StatusKind::Error, error);
                    }
                }
            } else {
                self.loading_more = false;
                match response.result {
                    Ok(page) => {
                        self.results.extend(page.results);
                        self.has_more = page.has_more;
                        self.selected = self.selected.min(self.results.len().saturating_sub(1));
                        self.set_status(result_status(&self.results, self.has_more, self.sort));
                    }
                    Err(error) => {
                        // A failed next page leaves the already loaded page intact.
                        self.set_status_with(StatusKind::Error, error);
                    }
                }
            }
        }
        while let Ok(response) = self.op_receiver.try_recv() {
            changed = true;
            self.pending_op = None;
            match response.result {
                Ok(Response::Ok(message)) => {
                    let message = if response.kind == OperationKind::Delete
                        && !message.contains("Ctrl-Z 可撤销")
                    {
                        format!("{message}（Ctrl-Z 可撤销）")
                    } else {
                        message
                    };
                    self.force_status(StatusKind::Success, message);
                    self.sticky_status = Some(StickyStatus {
                        message: self.status.clone(),
                        kind: StatusKind::Success,
                    });
                    self.schedule_refresh_after_operation();
                }
                Ok(Response::Error(error)) => {
                    self.sticky_status = None;
                    self.force_status(StatusKind::Error, error.message);
                }
                Ok(_) => {
                    self.sticky_status = None;
                    self.force_status(StatusKind::Error, "服务响应异常");
                }
                Err(error) => {
                    self.sticky_status = None;
                    self.force_status(StatusKind::Error, error);
                }
            }
        }
        if self.query.trim().is_empty() {
            if self.reset_empty_query_state() {
                self.set_status(EMPTY_QUERY_HINT);
                changed = true;
            }
            return changed;
        }
        if self.query != self.submitted_query
            && self.changed_at.elapsed() >= Duration::from_millis(110)
        {
            self.submitted_query = self.query.clone();
            if !self.searching {
                self.searching = true;
                changed = true;
            }
            if self.pending_op.is_none()
                && self.sticky_status.is_none()
                && self.status != SEARCHING_STATUS
            {
                self.force_status(StatusKind::Info, SEARCHING_STATUS);
                changed = true;
            }
            if self
                .query_sender
                .send(QueryRequest {
                    generation: self.generation,
                    query: self.query.clone(),
                    offset: 0,
                    sort: self.sort,
                })
                .is_err()
            {
                self.searching = false;
                self.set_status_with(StatusKind::Error, "搜索线程不可用");
                changed = true;
            }
        }
        changed
    }
}

fn result_status(results: &[SearchResult], has_more: bool, sort: SortKey) -> String {
    if has_more {
        format!(
            "已加载 {} 个结果 · 排序:{}；继续向下可加载更多",
            results.len(),
            sort_label(sort)
        )
    } else {
        format!("{} 个结果 · 排序:{}", results.len(), sort_label(sort))
    }
}

/// Human-readable label for the current ordering.
fn sort_label(sort: SortKey) -> &'static str {
    match sort {
        SortKey::Relevance => "相关度",
        SortKey::Name => "名称",
        SortKey::Size => "大小",
        SortKey::Modified => "时间",
    }
}

fn sort_arrow(sort: SortKey) -> &'static str {
    match sort {
        SortKey::Relevance | SortKey::Size | SortKey::Modified => "↓",
        SortKey::Name => "↑",
    }
}

fn pending_status(kind: OperationKind) -> &'static str {
    match kind {
        OperationKind::Open => "正在打开…",
        OperationKind::OpenParent => "正在打开所在目录…",
        OperationKind::Rename => "正在重命名…",
        OperationKind::Delete => "正在移入回收站…",
        OperationKind::Undo => "正在撤销…",
    }
}

fn start_query_worker() -> (mpsc::Sender<QueryRequest>, mpsc::Receiver<QueryResponse>) {
    let (request_sender, request_receiver) = mpsc::channel::<QueryRequest>();
    let (response_sender, response_receiver) = mpsc::channel::<QueryResponse>();
    thread::spawn(move || {
        while let Ok(mut request) = request_receiver.recv() {
            // If several keys arrive before this worker starts a query, only
            // execute the newest request; intermediate text is not useful.
            while let Ok(newer) = request_receiver.try_recv() {
                request = newer;
            }
            let result = match send_request(Request::Search {
                query: request.query,
                offset: request.offset,
                limit: TUI_PAGE_SIZE,
                sort: request.sort,
            }) {
                Ok(Response::Results(results)) => Ok(results.into_page()),
                Ok(Response::Error(error)) => Err(match error.kind {
                    ErrorKind::Query => format!("查询语法错误：{}", error.message),
                    _ => error.message,
                }),
                Ok(_) => Err("服务响应异常".into()),
                Err(error) => Err(format!("服务不可用：{error}")),
            };
            if response_sender
                .send(QueryResponse {
                    generation: request.generation,
                    offset: request.offset,
                    result,
                })
                .is_err()
            {
                break;
            }
        }
    });
    (request_sender, response_receiver)
}

fn start_operation_worker() -> (
    mpsc::Sender<OperationRequest>,
    mpsc::Receiver<OperationResponse>,
) {
    let (request_sender, request_receiver) = mpsc::channel::<OperationRequest>();
    let (response_sender, response_receiver) = mpsc::channel::<OperationResponse>();
    thread::spawn(move || {
        while let Ok(operation) = request_receiver.recv() {
            let result = send_request(operation.request).map_err(|error| error.to_string());
            if response_sender
                .send(OperationResponse {
                    kind: operation.kind,
                    result,
                })
                .is_err()
            {
                break;
            }
        }
    });
    (request_sender, response_receiver)
}

type PreviousHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

struct PanicHookGuard {
    slot: Arc<Mutex<Option<PreviousHook>>>,
}

impl Drop for PanicHookGuard {
    fn drop(&mut self) {
        let previous = self.slot.lock().ok().and_then(|mut guard| guard.take());
        if let Some(previous) = previous {
            std::panic::set_hook(previous);
        } else {
            let _ = std::panic::take_hook();
        }
    }
}

fn install_panic_hook() -> PanicHookGuard {
    let previous = std::panic::take_hook();
    let slot = Arc::new(Mutex::new(Some(previous)));
    let hook_slot = Arc::clone(&slot);
    std::panic::set_hook(Box::new(move |info| {
        let _ = restore_terminal();
        let guard = hook_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(previous) = guard.as_ref() {
            previous(info);
        }
    }));
    PanicHookGuard { slot }
}

fn restore_terminal() -> Result<()> {
    let raw = disable_raw_mode();
    let screen = execute!(
        io::stdout(),
        DisableBracketedPaste,
        LeaveAlternateScreen,
        Show
    );
    match (raw, screen) {
        (Err(error), _) | (Ok(()), Err(error)) => Err(error.into()),
        (Ok(()), Ok(())) => Ok(()),
    }
}

pub(crate) fn run_tui() -> Result<()> {
    ensure_daemon()?;
    let _hook_guard = install_panic_hook();
    enable_raw_mode()?;
    if let Err(error) = execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste) {
        let _ = restore_terminal();
        return Err(error.into());
    }
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = match Terminal::new(backend) {
        Ok(terminal) => terminal,
        Err(error) => {
            let _ = restore_terminal();
            return Err(error.into());
        }
    };
    let loop_result = tui_loop(&mut terminal);
    drop(terminal);
    let restore_result = restore_terminal();
    match (loop_result, restore_result) {
        (Err(error), _) => Err(error),
        (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

pub(crate) fn tui_loop(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
    let mut app = App::new();
    terminal.draw(|frame| draw(frame, &app))?;
    loop {
        let changed = app.refresh();
        let mut redraw = changed;
        let animating = app.animating();
        let poll_timeout = if changed {
            Duration::ZERO
        } else if animating {
            Duration::from_millis(70)
        } else {
            Duration::from_millis(35)
        };
        if event::poll(poll_timeout)? {
            match event::read()? {
                TerminalEvent::Key(key) if key.kind == KeyEventKind::Press => {
                    if handle_key(&mut app, key.code, key.modifiers)? {
                        return Ok(());
                    }
                    redraw = true;
                }
                TerminalEvent::Paste(text) => {
                    handle_paste(&mut app, &text);
                    redraw = true;
                }
                TerminalEvent::Key(_) => {}
                _ => redraw = true,
            }
        } else if animating {
            // Keep the spinner alive only while a query or file operation is
            // actually in flight; idle terminals stay redraw-free.
            redraw = true;
        }
        if redraw {
            terminal.draw(|frame| draw(frame, &app))?;
        }
    }
}

fn operate(app: &mut App, kind: OperationKind, build: impl FnOnce(String) -> Request) {
    if !app.can_act() {
        return;
    }
    let Some(path) = app.selected_path() else {
        return;
    };
    app.start_operation(kind, build(path));
}

#[cfg(test)]
mod tests {
    use super::*;
    use flashfind::Kind;

    fn result(path: &str) -> SearchResult {
        SearchResult {
            path: PathBuf::from(path),
            kind: Kind::File,
            size: 1,
            modified: None,
        }
    }

    #[test]
    fn sort_cycle_restores_selected_path_or_falls_back_to_first() {
        let mut app = App::new();
        app.query = "q".into();
        app.results = vec![result("/a"), result("/b"), result("/c")];
        app.selected = 1;
        app.cycle_sort();
        assert_eq!(app.pending_selection, Some(PathBuf::from("/b")));

        let (sender, receiver) = mpsc::channel();
        app.query_receiver = receiver;
        sender
            .send(QueryResponse {
                generation: app.generation,
                offset: 0,
                result: Ok(SearchPage {
                    results: vec![result("/c"), result("/b"), result("/a")],
                    has_more: false,
                }),
            })
            .unwrap();
        assert!(app.refresh());
        assert_eq!(app.selected, 1);

        app.selected = 0;
        app.cycle_sort();
        let (sender, receiver) = mpsc::channel();
        app.query_receiver = receiver;
        sender
            .send(QueryResponse {
                generation: app.generation,
                offset: 0,
                result: Ok(SearchPage {
                    results: vec![result("/x"), result("/y")],
                    has_more: false,
                }),
            })
            .unwrap();
        assert!(app.refresh());
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn operation_success_message_folds_in_and_delete_gets_undo_hint() {
        let mut app = App::new();
        app.pending_op = Some(OperationKind::Delete);
        let (sender, receiver) = mpsc::channel();
        app.op_receiver = receiver;
        sender
            .send(OperationResponse {
                kind: OperationKind::Delete,
                result: Ok(Response::Ok("moved to trash".into())),
            })
            .unwrap();
        assert!(app.refresh());
        assert_eq!(app.status, "moved to trash（Ctrl-Z 可撤销）");
        assert_eq!(app.status_kind, StatusKind::Success);
        assert!(app.pending_op.is_none());

        app.pending_op = Some(OperationKind::Rename);
        let (sender, receiver) = mpsc::channel();
        app.op_receiver = receiver;
        sender
            .send(OperationResponse {
                kind: OperationKind::Rename,
                result: Ok(Response::Ok("renamed to /tmp/new".into())),
            })
            .unwrap();
        assert!(app.refresh());
        assert_eq!(app.status, "renamed to /tmp/new");
    }

    #[test]
    fn operation_feedback_survives_the_automatic_refresh_query() {
        let mut app = App::new();
        app.query = "report".into();
        app.pending_op = Some(OperationKind::Delete);
        let (op_sender, op_receiver) = mpsc::channel();
        app.op_receiver = op_receiver;
        op_sender
            .send(OperationResponse {
                kind: OperationKind::Delete,
                result: Ok(Response::Ok("moved to trash".into())),
            })
            .unwrap();
        assert!(app.refresh());
        assert_eq!(app.status, "moved to trash（Ctrl-Z 可撤销）");
        assert_eq!(app.status_kind, StatusKind::Success);

        // Sending the automatic query must not flash "searching" over the
        // operation feedback either.
        let (query_sender, _query_receiver) = mpsc::channel();
        app.query_sender = query_sender;
        app.changed_at = Instant::now() - Duration::from_millis(200);
        app.refresh();
        assert_eq!(app.status, "moved to trash（Ctrl-Z 可撤销）");

        // The automatic re-query must refresh rows without immediately hiding
        // the operation hint the user still needs for Ctrl-Z.
        app.submitted_query = app.query.clone();
        let (query_sender, query_receiver) = mpsc::channel();
        app.query_receiver = query_receiver;
        query_sender
            .send(QueryResponse {
                generation: app.generation,
                offset: 0,
                result: Ok(SearchPage {
                    results: vec![result("/tmp/kept.txt")],
                    has_more: false,
                }),
            })
            .unwrap();
        assert!(app.refresh());
        assert_eq!(app.results.len(), 1);
        assert_eq!(app.status, "moved to trash（Ctrl-Z 可撤销）");
        assert_eq!(app.status_kind, StatusKind::Success);

        // Editing the query clears the sticky operation message.
        handle_paste(&mut app, "x");
        assert!(app.status.contains("搜索中"));
        assert_eq!(app.status_kind, StatusKind::Info);
    }

    #[test]
    fn query_errors_and_operation_failures_use_error_status_kind() {
        let mut app = App::new();
        app.query = "(".into();
        app.submitted_query = "(".into();
        let (sender, receiver) = mpsc::channel();
        app.query_receiver = receiver;
        sender
            .send(QueryResponse {
                generation: app.generation,
                offset: 0,
                result: Err("查询语法错误：unclosed quote".into()),
            })
            .unwrap();
        assert!(app.refresh());
        assert_eq!(app.status_kind, StatusKind::Error);
        assert!(app.status.contains("查询语法错误"));

        app.pending_op = Some(OperationKind::Open);
        let (sender, receiver) = mpsc::channel();
        app.op_receiver = receiver;
        sender
            .send(OperationResponse {
                kind: OperationKind::Open,
                result: Err("permission denied".into()),
            })
            .unwrap();
        assert!(app.refresh());
        assert_eq!(app.status_kind, StatusKind::Error);
        assert_eq!(app.status, "permission denied");
        assert!(app.sticky_status.is_none());
    }

    #[test]
    fn busy_states_animate_only_while_work_is_in_flight() {
        let mut app = App::new();
        assert!(!app.animating());
        app.searching = true;
        assert!(app.animating());
        app.searching = false;
        app.loading_more = true;
        assert!(app.animating());
        app.loading_more = false;
        app.pending_op = Some(OperationKind::Rename);
        assert!(app.animating());
    }
}
