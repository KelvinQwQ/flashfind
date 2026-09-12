//! Daemon runtime: index writer, watcher event application, and IPC server.

pub(crate) mod manage;

pub(crate) use manage::{daemon_status, print_daemon_log, start_daemon, stop_daemon};

use anyhow::{bail, Context, Result};
use flashfind::platform::{delete_path, open_parent_path, open_path};
use flashfind::protocol::{
    Request, Response, SearchReply, WatcherHealth, WireRequest, IPC_PROTOCOL_VERSION,
};
use flashfind::{default_roots, Index};
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

use crate::cli::MAX_SEARCH_LIMIT;
use crate::client::ipc_token;
use crate::daemon::manage::DaemonPidFile;

pub(crate) const LOOPBACK_ADDRESS: &str = "127.0.0.1:0";
pub(crate) const EVENT_BATCH_WINDOW: Duration = Duration::from_millis(2);
pub(crate) const EVENT_QUEUE_CAPACITY: usize = 4_096;

/// The daemon owns writes and filesystem notifications. TUI clients only read
/// through a separate SQLite connection managed by this local IPC server.
pub(crate) fn run_daemon(extra_roots: Vec<PathBuf>, verbose: bool) -> Result<()> {
    let listener = TcpListener::bind(LOOPBACK_ADDRESS)
        .context("could not bind a local FlashFind IPC endpoint")?;
    listener.set_nonblocking(true)?;
    let endpoint = listener.local_addr()?;
    let _pid_file = DaemonPidFile::create(endpoint)?;
    let token = ipc_token()?;
    let read_index = Index::open_default()?;
    let mut roots = read_index.indexed_roots()?;
    if roots.is_empty() {
        roots = if extra_roots.is_empty() {
            default_roots()?
        } else {
            extra_roots
        };
    } else {
        for root in extra_roots {
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    let writer_roots = roots.clone();
    let server_token = token.clone();
    let watcher_health = Arc::new(Mutex::new(WatcherHealth::default()));
    let writer_health = Arc::clone(&watcher_health);
    thread::spawn(move || {
        if let Err(error) = index_writer(writer_roots, verbose, &writer_health) {
            eprintln!("FlashFind index writer stopped: {error:#}");
            let mut health = writer_health.lock().expect("watcher health lock poisoned");
            health.state = "failed".into();
            health.last_error = Some(format!("{error:#}"));
        }
    });

    // A fixed worker pool bounds memory/threads when a user pastes rapidly or
    // several terminals query at once. SQLite connections are local to workers
    // and WAL still permits the index writer to run concurrently.
    let (client_sender, client_receiver) = mpsc::sync_channel::<TcpStream>(32);
    let client_receiver = Arc::new(Mutex::new(client_receiver));
    let (shutdown_sender, shutdown_receiver) = mpsc::channel::<()>();
    for _ in 0..2 {
        let receiver = Arc::clone(&client_receiver);
        let token = server_token.clone();
        let health = Arc::clone(&watcher_health);
        let shutdown_sender = shutdown_sender.clone();
        thread::spawn(move || {
            let index = match Index::open_default() {
                Ok(index) => index,
                Err(error) => {
                    eprintln!("IPC worker could not open index: {error:#}");
                    return;
                }
            };
            loop {
                let stream = match receiver.lock().expect("IPC queue lock poisoned").recv() {
                    Ok(stream) => stream,
                    Err(_) => return,
                };
                match handle_client(stream, &index, &token, &health) {
                    Ok(true) => {
                        let _ = shutdown_sender.send(());
                        return;
                    }
                    Ok(false) => {}
                    Err(error) => eprintln!("IPC request failed: {error:#}"),
                }
            }
        });
    }
    eprintln!(
        "FlashFind daemon listening on {endpoint} (pid {})",
        std::process::id()
    );
    loop {
        if shutdown_receiver.try_recv().is_ok() {
            eprintln!("FlashFind daemon stopped");
            return Ok(());
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if client_sender.send(stream).is_err() {
                    bail!("FlashFind IPC workers stopped");
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

pub(crate) fn index_writer(
    mut roots: Vec<PathBuf>,
    verbose: bool,
    health: &Arc<Mutex<WatcherHealth>>,
) -> Result<()> {
    let (sender, receiver) = mpsc::sync_channel(EVENT_QUEUE_CAPACITY);
    let queue_rescan = Arc::new(AtomicBool::new(false));
    let callback_sender = sender.clone();
    let callback_rescan = Arc::clone(&queue_rescan);
    let mut watcher = RecommendedWatcher::new(
        move |event: notify::Result<Event>| {
            if event.as_ref().is_ok_and(is_ignored_watch_event) {
                return;
            }
            if callback_sender.try_send(event).is_err() {
                // Do not block notify's native event thread. A rescan restores
                // correctness after user-space queue pressure drops events.
                callback_rescan.store(true, Ordering::Release);
            }
        },
        Config::default(),
    )?;
    let mut index = Index::open_default()?;
    let watch_started = Instant::now();
    let mut watched_roots = 0;
    for root in &roots {
        if !root.is_dir() {
            eprintln!("skip unavailable root: {}", root.display());
            continue;
        }
        {
            let mut state = health.lock().expect("watcher health lock poisoned");
            state.state = "initializing".into();
            state.initializing_root = Some(root.display().to_string());
            state.watched_roots = watched_roots;
        }
        watcher.watch(root, RecursiveMode::Recursive)?;
        watched_roots += 1;
    }
    {
        let mut state = health.lock().expect("watcher health lock poisoned");
        state.state = "healthy".into();
        state.watched_roots = watched_roots;
        state.initializing_root = None;
        state.initial_watch_ms = Some(watch_started.elapsed().as_millis() as u64);
    }
    let empty_roots = index
        .root_summaries()?
        .into_iter()
        .filter(|root| root.entries == 0)
        .map(|root| root.path)
        .collect::<Vec<_>>();
    for root in empty_roots {
        if root.is_dir() {
            match index.index_root(&root) {
                Ok(stats) => {
                    eprintln!(
                        "initially indexed {} ({} entries)",
                        root.display(),
                        stats.indexed
                    );
                    let _ = index.checkpoint();
                }
                Err(error) => eprintln!("could not index {}: {error:#}", root.display()),
            }
        }
    }
    loop {
        match receiver.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(event)) => {
                // Coalesce a short burst. Recursive operations emit one event
                // per child on inotify; handling each in its own SQLite
                // transaction creates avoidable queueing behind the parent
                // directory event.
                let deadline = Instant::now() + EVENT_BATCH_WINDOW;
                let mut events = vec![event];
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    match receiver.recv_timeout(remaining) {
                        Ok(Ok(event)) => events.push(event),
                        Ok(Err(error)) => eprintln!("filesystem watch error: {error}"),
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            bail!("filesystem watcher stopped")
                        }
                    }
                }
                if queue_rescan.swap(false, Ordering::AcqRel) {
                    events.push(Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan));
                    health
                        .lock()
                        .expect("watcher health lock poisoned")
                        .queue_rescans += 1;
                }
                if verbose {
                    for event in &events {
                        eprintln!("watch {:?}: {:?}", event.kind, event.paths);
                    }
                }
                let needs_recovery = events.iter().any(Event::need_rescan);
                {
                    let mut state = health.lock().expect("watcher health lock poisoned");
                    state.last_event_unix_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()
                        .map(|duration| duration.as_millis() as i64);
                    if needs_recovery {
                        state.state = "recovering".into();
                        state.overflow_recoveries += 1;
                    }
                }
                let recovery_started = Instant::now();
                let recovery_succeeded = apply_events(&mut index, &roots, events);
                if needs_recovery {
                    let mut state = health.lock().expect("watcher health lock poisoned");
                    state.last_recovery_ms = Some(recovery_started.elapsed().as_millis() as u64);
                    if recovery_succeeded {
                        state.state = "healthy".into();
                    } else {
                        state.state = "failed".into();
                        state.last_error = Some("filesystem overflow recovery failed".into());
                    }
                }
            }
            Ok(Err(error)) => eprintln!("filesystem watch error: {error}"),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // `flashfind index <new-root>` can run after the daemon has
                // started. Discover it here, index it once, and attach a native
                // watcher without requiring users to restart the service.
                for root in index.indexed_roots()? {
                    if roots.contains(&root) || !root.is_dir() {
                        continue;
                    }
                    watcher.watch(&root, RecursiveMode::Recursive)?;
                    match index.index_root(&root) {
                        Ok(stats) => {
                            eprintln!("added root {} ({} entries)", root.display(), stats.indexed);
                            let _ = index.checkpoint();
                        }
                        Err(error) => eprintln!("could not add root {}: {error:#}", root.display()),
                    }
                    roots.push(root);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("filesystem watcher stopped"),
        }
    }
}

pub(crate) fn is_ignored_watch_event(event: &Event) -> bool {
    matches!(event.kind, EventKind::Access(_))
}

pub(crate) fn apply_events(
    index: &mut Index,
    roots: &[PathBuf],
    events: impl IntoIterator<Item = Event>,
) -> bool {
    let events = events.into_iter().collect::<Vec<_>>();
    // Linux notify emits From, To, and Both for one rename cookie. Both has
    // both paths, so processing its companion From/To events would rebuild the
    // destination subtree multiple times.
    let paired_renames = events
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                EventKind::Modify(notify::event::ModifyKind::Name(
                    notify::event::RenameMode::Both
                ))
            )
        })
        .filter_map(Event::tracker)
        .collect::<HashSet<_>>();
    let data_dir = index.database_path().parent().map(Path::to_path_buf);
    // (path, root, refreshes an entire directory subtree)
    let mut updates: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    for event in events {
        if matches!(
            event.kind,
            EventKind::Modify(notify::event::ModifyKind::Name(
                notify::event::RenameMode::From | notify::event::RenameMode::To
            ))
        ) && event
            .tracker()
            .is_some_and(|tracker| paired_renames.contains(&tracker))
        {
            continue;
        }
        // inotify reports `IN_Q_OVERFLOW` as a rescan flag: events were
        // dropped, so a full rebuild of every root is the only way to recover
        // without losing changes indefinitely.
        if event.need_rescan() {
            eprintln!("filesystem events may have been dropped; rebuilding indexed roots");
            let mut recovered = true;
            for root in roots {
                if let Err(error) = index.index_root(root) {
                    eprintln!("rescan failed for {}: {error:#}", root.display());
                    recovered = false;
                }
            }
            return recovered;
        }
        if is_ignored_watch_event(&event) {
            continue;
        }
        let may_change_tree = matches!(
            event.kind,
            EventKind::Create(_)
                | EventKind::Remove(_)
                | EventKind::Modify(notify::event::ModifyKind::Name(_))
        );
        for path in event.paths {
            // The daemon writes its SQLite database (and WAL/SHM siblings)
            // inside the watched root by default. Reacting to those writes
            // would re-enter the watcher on every refresh and quickly drown
            // out real filesystem events.
            if data_dir.as_ref().is_some_and(|dir| path.starts_with(dir)) {
                continue;
            }
            let Some(root) = roots.iter().find(|root| path.starts_with(root)) else {
                continue;
            };
            // A directory event can represent an entire subtree on some native
            // watcher backends. `is_indexed_directory` covers a removed or
            // renamed directory, which no longer answers true to `is_dir()`.
            let subtree = may_change_tree
                && (path.is_dir() || index.is_indexed_directory(&path).unwrap_or(false));
            if let Some((_, _, existing_subtree)) = updates
                .iter_mut()
                .find(|(known_path, _, _)| known_path == &path)
            {
                *existing_subtree |= subtree;
            } else {
                updates.push((path, root.clone(), subtree));
            }
        }
    }

    // A parent subtree replacement also captures all child events in this
    // burst. Dropping the descendants avoids dozens of redundant transactions
    // for `rm -r` and directory renames while preserving final filesystem state.
    let subtree_paths = updates
        .iter()
        .filter(|(_, _, subtree)| *subtree)
        .map(|(path, _, _)| path.clone())
        .collect::<Vec<_>>();
    updates.retain(|(path, _, _)| {
        !subtree_paths
            .iter()
            .any(|parent| parent != path && path.starts_with(parent))
    });
    let mut file_updates = std::collections::BTreeMap::<PathBuf, Vec<PathBuf>>::new();
    for (path, root, subtree) in updates {
        if subtree {
            if let Err(error) = index.refresh_subtree(&path, &root) {
                eprintln!("subtree refresh failed for {}: {error:#}", path.display());
            }
        } else {
            file_updates.entry(root).or_default().push(path);
        }
    }
    for (root, paths) in file_updates {
        if let Err(error) = index.refresh_paths(paths, &root) {
            eprintln!(
                "file batch refresh failed for {}: {error:#}",
                root.display()
            );
        }
    }
    true
}

/// Returns true only for an authenticated shutdown request.
pub(crate) fn handle_client(
    mut stream: TcpStream,
    index: &Index,
    token: &str,
    health: &Arc<Mutex<WatcherHealth>>,
) -> Result<bool> {
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let mut line = String::new();
    BufReader::new(stream.try_clone()?).read_line(&mut line)?;
    let wire: WireRequest = serde_json::from_str(&line)?;
    if wire.token != token {
        write_response(
            &mut stream,
            &Response::Error("unauthorized local request".into()),
        )?;
        return Ok(false);
    }
    if matches!(wire.request, Request::Shutdown) {
        write_response(&mut stream, &Response::Ok("shutting down".into()))?;
        return Ok(true);
    }
    let response = match wire.request {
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
            Err(error) => Response::Error(error.to_string()),
        },
        Request::Delete { path } => match delete_path(Path::new(&path)) {
            Ok(()) => Response::Ok("deleted".into()),
            Err(error) => Response::Error(error.to_string()),
        },
        Request::Rename { from, to } => match fs::rename(&from, &to) {
            Ok(()) => Response::Ok("renamed".into()),
            Err(error) => Response::Error(error.to_string()),
        },
        Request::Open { path } => match open_path(Path::new(&path)) {
            Ok(()) => Response::Ok("opened".into()),
            Err(error) => Response::Error(error.to_string()),
        },
        Request::OpenParent { path } => match open_parent_path(Path::new(&path)) {
            Ok(()) => Response::Ok("opened containing directory".into()),
            Err(error) => Response::Error(error.to_string()),
        },
        Request::Shutdown => unreachable!("shutdown handled before index request dispatch"),
    };
    write_response(&mut stream, &response)?;
    Ok(false)
}

pub(crate) fn write_response(stream: &mut TcpStream, response: &Response) -> Result<()> {
    serde_json::to_writer(&mut *stream, response)?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::manage::rotate_log_if_oversized;

    fn watcher_test_root(label: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("flashfind-{label}-{}-{nonce}", std::process::id()))
    }

    #[test]
    fn rotates_oversized_daemon_log() {
        let root = watcher_test_root("log-rotation-test");
        std::fs::create_dir_all(&root).unwrap();
        let log = root.join("daemon.log");
        std::fs::write(&log, "old").unwrap();
        // Keep the fixture tiny while exercising the same rotation helper.
        rotate_log_if_oversized(&log, 1).unwrap();
        assert!(!log.exists());
        assert_eq!(
            std::fs::read_to_string(root.join("daemon.log.1")).unwrap(),
            "old"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ignores_non_mutating_watch_access_events() {
        assert!(is_ignored_watch_event(&Event::new(EventKind::Access(
            notify::event::AccessKind::Any,
        ))));
        assert!(!is_ignored_watch_event(&Event::new(EventKind::Modify(
            notify::event::ModifyKind::Data(notify::event::DataChange::Any),
        ))));
    }

    #[test]
    fn watcher_ignores_events_from_its_own_data_directory() {
        let root = watcher_test_root("self-watch-test");
        let data_dir = root.join("data").join("flashfind");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut index = Index::open(data_dir.join("index.sqlite3")).unwrap();
        index.index_root(&root).unwrap();
        let roots = vec![root.clone()];

        let internal = data_dir.join("self-event.txt");
        std::fs::write(&internal, "x").unwrap();
        apply_events(
            &mut index,
            &roots,
            [Event::new(EventKind::Any).add_path(internal)],
        );
        assert!(index.search("self-event", 10).unwrap().is_empty());

        let external = root.join("real-event.txt");
        std::fs::write(&external, "x").unwrap();
        apply_events(
            &mut index,
            &roots,
            [Event::new(EventKind::Any).add_path(external)],
        );
        assert!(index
            .search("real-event", 10)
            .unwrap()
            .iter()
            .any(|result| result.path.ends_with("real-event.txt")));

        drop(index);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn watcher_deduplicates_paired_rename_events() {
        let root = watcher_test_root("rename-pair-test");
        let data_dir = root.join("data").join("flashfind");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut index = Index::open(data_dir.join("index.sqlite3")).unwrap();
        let from = root.join("old-name.txt");
        let to = root.join("new-name.txt");
        std::fs::write(&from, "x").unwrap();
        index.index_root(&root).unwrap();
        std::fs::rename(&from, &to).unwrap();
        let roots = vec![root.clone()];
        let cookie = 42;
        apply_events(
            &mut index,
            &roots,
            [
                Event::new(EventKind::Modify(notify::event::ModifyKind::Name(
                    notify::event::RenameMode::From,
                )))
                .add_path(from.clone())
                .set_tracker(cookie),
                Event::new(EventKind::Modify(notify::event::ModifyKind::Name(
                    notify::event::RenameMode::To,
                )))
                .add_path(to.clone())
                .set_tracker(cookie),
                Event::new(EventKind::Modify(notify::event::ModifyKind::Name(
                    notify::event::RenameMode::Both,
                )))
                .add_path(from)
                .add_path(to)
                .set_tracker(cookie),
            ],
        );
        assert!(index.search("old-name", 10).unwrap().is_empty());
        assert_eq!(index.search("new-name", 10).unwrap().len(), 1);
        drop(index);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn watcher_reports_failed_overflow_recovery() {
        let root = watcher_test_root("overflow-failure-test");
        std::fs::create_dir_all(&root).unwrap();
        let data_dir = root.join("data").join("flashfind");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut index = Index::open(data_dir.join("index.sqlite3")).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(!apply_events(
            &mut index,
            &[root],
            [Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)],
        ));
    }

    #[test]
    fn watcher_rescans_roots_after_notify_overflow() {
        let root = watcher_test_root("overflow-test");
        let data_dir = root.join("data").join("flashfind");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut index = Index::open(data_dir.join("index.sqlite3")).unwrap();
        index.index_root(&root).unwrap();
        let roots = vec![root.clone()];

        let created_while_events_were_lost = root.join("recovered-after-overflow.txt");
        std::fs::write(&created_while_events_were_lost, "x").unwrap();
        apply_events(
            &mut index,
            &roots,
            [Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)],
        );
        assert!(index
            .search("recovered-after-overflow", 10)
            .unwrap()
            .iter()
            .any(|result| result.path.ends_with("recovered-after-overflow.txt")));

        drop(index);
        let _ = std::fs::remove_dir_all(root);
    }
}
