//! Terminal user interface.

mod draw;
mod input;

use anyhow::Result;
use crossterm::{
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event as TerminalEvent, KeyEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use flashfind::protocol::{ErrorKind, Request, Response};
use flashfind::{SearchResult, SortKey};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::io;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::client::send_request;
use crate::daemon::ensure_daemon;
use draw::draw;
use input::{handle_key, handle_paste};

pub(crate) const TUI_PAGE_SIZE: usize = 200;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Search,
    Rename,
    ConfirmDelete,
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
    result: std::result::Result<flashfind::SearchPage, String>,
}

struct App {
    query: String,
    results: Vec<SearchResult>,
    selected: usize,
    has_more: bool,
    loading_more: bool,
    status: String,
    mode: Mode,
    rename: String,
    submitted_query: String,
    sort: SortKey,
    generation: u64,
    changed_at: Instant,
    query_sender: mpsc::Sender<QueryRequest>,
    query_receiver: mpsc::Receiver<QueryResponse>,
}

impl App {
    fn new() -> Self {
        let (query_sender, query_receiver) = start_query_worker();
        Self {
            query: String::new(),
            results: Vec::new(),
            selected: 0,
            has_more: false,
            loading_more: false,
            status: "输入关键词；空格/& 为“且”，| 为“或”，支持 * 与 ?".into(),
            mode: Mode::Search,
            rename: String::new(),
            submitted_query: String::new(),
            sort: SortKey::Relevance,
            generation: 0,
            changed_at: Instant::now(),
            query_sender,
            query_receiver,
        }
    }

    fn selected_path(&self) -> Option<String> {
        self.results
            .get(self.selected)
            .map(|result| result.path.to_string_lossy().into_owned())
    }

    fn query_changed(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.changed_at = Instant::now();
        self.has_more = false;
        self.loading_more = false;
    }

    /// Cycles the result ordering and forces the next poll to re-query.
    fn cycle_sort(&mut self) {
        self.sort = match self.sort {
            SortKey::Relevance => SortKey::Name,
            SortKey::Name => SortKey::Size,
            SortKey::Size => SortKey::Modified,
            SortKey::Modified => SortKey::Relevance,
        };
        self.submitted_query.clear();
        self.query_changed();
        self.status = format!("排序：{}", sort_label(self.sort));
    }

    fn load_more(&mut self) {
        if !self.has_more || self.loading_more || self.query.trim().is_empty() {
            return;
        }
        self.loading_more = true;
        let _ = self.query_sender.send(QueryRequest {
            generation: self.generation,
            query: self.query.clone(),
            offset: self.results.len(),
            sort: self.sort,
        });
    }

    /// Polling never waits for IPC. A slow database, a cold filesystem cache,
    /// or an obsolete query can therefore never freeze key handling or redraw.
    fn refresh(&mut self) {
        while let Ok(response) = self.query_receiver.try_recv() {
            if response.generation != self.generation {
                continue; // An input event superseded this response.
            }
            self.loading_more = false;
            match response.result {
                Ok(page) => {
                    if response.offset == 0 {
                        self.results = page.results;
                    } else {
                        self.results.extend(page.results);
                    }
                    self.has_more = page.has_more;
                    self.selected = self.selected.min(self.results.len().saturating_sub(1));
                    self.status = if self.has_more {
                        format!(
                            "已加载 {} 个结果 · 排序:{}；继续向下可加载更多",
                            self.results.len(),
                            sort_label(self.sort)
                        )
                    } else {
                        format!(
                            "{} 个结果 · 排序:{}",
                            self.results.len(),
                            sort_label(self.sort)
                        )
                    };
                }
                Err(error) => {
                    if response.offset == 0 {
                        self.results.clear();
                    }
                    self.status = error;
                }
            }
        }
        if self.query.trim().is_empty() {
            self.results.clear();
            self.selected = 0;
            self.has_more = false;
            self.loading_more = false;
            self.submitted_query.clear();
            return;
        }
        if self.query == self.submitted_query
            || self.changed_at.elapsed() < Duration::from_millis(110)
        {
            return;
        }
        self.status = "搜索中…".into();
        self.submitted_query = self.query.clone();
        let _ = self.query_sender.send(QueryRequest {
            generation: self.generation,
            query: self.query.clone(),
            offset: 0,
            sort: self.sort,
        });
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

pub(crate) fn run_tui() -> Result<()> {
    ensure_daemon()?;
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let result = tui_loop(&mut terminal);
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        DisableBracketedPaste,
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()?;
    result
}

pub(crate) fn tui_loop(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
    let mut app = App::new();
    loop {
        app.refresh();
        terminal.draw(|frame| draw(frame, &app))?;
        if event::poll(Duration::from_millis(35))? {
            match event::read()? {
                TerminalEvent::Key(key) if key.kind == KeyEventKind::Press => {
                    if handle_key(&mut app, key.code, key.modifiers)? {
                        return Ok(());
                    }
                }
                TerminalEvent::Paste(text) => handle_paste(&mut app, &text),
                _ => {}
            }
        }
    }
}

fn operate(app: &mut App, build: impl FnOnce(String) -> Request) {
    let Some(path) = app.selected_path() else {
        return;
    };
    send_request_status(app, build(path));
}

/// Sends one request and folds the outcome into the status line, refreshing the
/// result list when the index may have changed.
fn send_request_status(app: &mut App, request: Request) {
    match send_request(request) {
        Ok(Response::Ok(message)) => {
            app.status = message;
            app.submitted_query.clear();
            app.query_changed();
        }
        Ok(Response::Error(error)) => app.status = error.message,
        Ok(_) => app.status = "服务响应异常".into(),
        Err(error) => app.status = error.to_string(),
    }
}
