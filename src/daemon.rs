//! Daemon runtime: index writer, watcher event application, and IPC server.

pub(crate) mod manage;
pub(crate) mod paths;
mod service;

pub(crate) use manage::{
    daemon_status, ensure_daemon, print_daemon_log, start_daemon, stop_daemon,
};

use anyhow::{bail, Context, Result};
use flashfind::index::IndexedRoot;
use flashfind::protocol::{ErrorKind, Response, WatcherHealth, WireRequest};
use flashfind::trash::TrashBin;
use flashfind::{default_roots, Index, IndexedRootStats};
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

use crate::client::ipc_token;
use crate::daemon::manage::DaemonPidFile;

pub(crate) const LOOPBACK_ADDRESS: &str = "127.0.0.1:0";
pub(crate) const EVENT_BATCH_WINDOW: Duration = Duration::from_millis(2);
pub(crate) const EVENT_QUEUE_CAPACITY: usize = 4_096;
const MAX_REQUEST_BYTES: u64 = 64 * 1024;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(2);
const WRITER_POLL_INTERVAL: Duration = Duration::from_millis(25);
const ROOT_RECONCILE_FALLBACK_INTERVAL: Duration = Duration::from_secs(30);
const UNWATCHED_RESCAN_INTERVAL: Duration = Duration::from_secs(60);

/// Commands accepted by the single index-writer thread.
pub(crate) enum WriterCommand {
    Index {
        roots: Vec<PathBuf>,
        reply: mpsc::SyncSender<std::result::Result<Vec<IndexedRootStats>, String>>,
    },
    RemoveRoot {
        path: PathBuf,
        reply: mpsc::SyncSender<std::result::Result<bool, String>>,
    },
}

/// Cloneable handle used by IPC workers to reach the writer thread.
#[derive(Clone)]
pub(crate) struct WriterHandle {
    sender: mpsc::Sender<WriterCommand>,
    index_gate: Arc<Mutex<()>>,
}

impl WriterHandle {
    pub(crate) fn index_roots(&self, roots: Vec<PathBuf>) -> Result<Vec<IndexedRootStats>> {
        self.round_trip(|reply| WriterCommand::Index { roots, reply })
    }

    pub(crate) fn remove_root(&self, path: PathBuf) -> Result<bool> {
        self.round_trip(|reply| WriterCommand::RemoveRoot { path, reply })
    }

    fn round_trip<T>(
        &self,
        command: impl FnOnce(mpsc::SyncSender<std::result::Result<T, String>>) -> WriterCommand,
    ) -> Result<T> {
        let _gate = self
            .index_gate
            .try_lock()
            .map_err(|_| anyhow::anyhow!("another index operation is already running"))?;
        let (reply_sender, reply_receiver) = mpsc::sync_channel(1);
        self.sender
            .send(command(reply_sender))
            .map_err(|_| anyhow::anyhow!("index writer is not running"))?;
        reply_receiver
            .recv()
            .map_err(|_| anyhow::anyhow!("index writer stopped before replying"))?
            .map_err(|message| anyhow::anyhow!(message))
    }
}

fn writer_channel() -> (WriterHandle, mpsc::Receiver<WriterCommand>) {
    let (sender, receiver) = mpsc::channel();
    (
        WriterHandle {
            sender,
            index_gate: Arc::new(Mutex::new(())),
        },
        receiver,
    )
}

fn ensure_root_watched(
    watcher: &mut RecommendedWatcher,
    root: &Path,
    roots: &mut Vec<PathBuf>,
    watched: &mut HashSet<PathBuf>,
    unwatched: &mut HashSet<PathBuf>,
) {
    if !roots.iter().any(|known| known == root) {
        roots.push(root.to_path_buf());
    }
    if watched.contains(root) {
        return;
    }
    match watcher.watch(root, RecursiveMode::Recursive) {
        Ok(()) => {
            watched.insert(root.to_path_buf());
            unwatched.remove(root);
        }
        Err(error) => {
            eprintln!(
                "could not watch {}: {error:#}; falling back to periodic rescans",
                root.display()
            );
            unwatched.insert(root.to_path_buf());
        }
    }
}

fn publish_watch_health(
    health: &Arc<Mutex<WatcherHealth>>,
    watched: &HashSet<PathBuf>,
    unwatched: &HashSet<PathBuf>,
) {
    let mut state = health.lock().expect("watcher health lock poisoned");
    state.watched_roots = watched.len();
    if unwatched.is_empty() {
        if matches!(state.state.as_str(), "degraded" | "initializing") {
            state.state = "healthy".into();
            state.last_error = None;
        }
    } else if matches!(
        state.state.as_str(),
        "healthy" | "degraded" | "initializing"
    ) {
        let message = format!(
            "{} root(s) could not be watched; periodic rescan fallback active (Linux: check fs.inotify.max_user_watches)",
            unwatched.len()
        );
        state.state = "degraded".into();
        if state.last_error.as_deref() != Some(message.as_str()) {
            state.last_error = Some(message);
        }
    }
}

fn roots_needing_initial_scan(roots: &[PathBuf], summaries: &[IndexedRoot]) -> Vec<PathBuf> {
    roots
        .iter()
        .filter(|root| {
            if !root.is_dir() {
                return false;
            }
            match summaries.iter().find(|summary| summary.path == **root) {
                Some(summary) => summary.entries == 0,
                None => true,
            }
        })
        .cloned()
        .collect()
}

fn unwatch_unregistered_roots(
    registered: &HashSet<PathBuf>,
    watcher: &mut RecommendedWatcher,
    roots: &mut Vec<PathBuf>,
    watched: &mut HashSet<PathBuf>,
    unwatched: &mut HashSet<PathBuf>,
) {
    let stale = roots
        .iter()
        .filter(|root| !registered.contains(*root))
        .cloned()
        .collect::<Vec<_>>();
    for root in stale {
        let _ = watcher.unwatch(&root);
        roots.retain(|watched| watched != &root);
        watched.remove(&root);
        unwatched.remove(&root);
        eprintln!("stopped watching removed root {}", root.display());
    }
}

fn process_writer_commands(
    commands: &mpsc::Receiver<WriterCommand>,
    index: &mut Index,
    watcher: &mut RecommendedWatcher,
    roots: &mut Vec<PathBuf>,
    watched: &mut HashSet<PathBuf>,
    unwatched: &mut HashSet<PathBuf>,
) -> bool {
    let mut processed = false;
    while let Ok(command) = commands.try_recv() {
        processed = true;
        match command {
            WriterCommand::Index {
                roots: requested,
                reply,
            } => {
                let mut stats = Vec::new();
                let mut failure = None;
                for requested_root in requested {
                    let resolved = match index.prepare_root(&requested_root) {
                        Ok(path) => path,
                        Err(error) => {
                            failure = Some(format!(
                                "could not index {}: {error:#}",
                                requested_root.display()
                            ));
                            break;
                        }
                    };
                    // Watch before scanning so changes made during the scan
                    // are queued as events instead of falling through a gap.
                    ensure_root_watched(watcher, &resolved, roots, watched, unwatched);
                    match index.index_root(&resolved) {
                        Ok(result) => stats.push(IndexedRootStats {
                            path: requested_root,
                            indexed: result.indexed,
                            skipped: result.skipped,
                        }),
                        Err(error) => {
                            failure = Some(format!(
                                "could not index {}: {error:#}",
                                requested_root.display()
                            ));
                            break;
                        }
                    }
                }
                let outcome = match failure {
                    Some(message) => Err(message),
                    None => Ok(stats),
                };
                let _ = reply.send(outcome);
            }
            WriterCommand::RemoveRoot { path, reply } => {
                let removal = index.remove_root(&path).map_err(|error| {
                    format!("could not remove root {}: {error:#}", path.display())
                });
                let reconciliation = index
                    .root_summaries()
                    .map_err(|error| format!("could not reconcile watched roots: {error:#}"));
                let outcome = match reconciliation {
                    Ok(summaries) => {
                        let registered = summaries
                            .iter()
                            .map(|summary| summary.path.clone())
                            .collect::<HashSet<_>>();
                        unwatch_unregistered_roots(&registered, watcher, roots, watched, unwatched);
                        removal
                    }
                    Err(error) => Err(match removal {
                        Ok(_) => error,
                        Err(removal_error) => removal_error,
                    }),
                };
                let _ = reply.send(outcome);
            }
        }
    }
    processed
}

/// The daemon owns writes and filesystem notifications. TUI clients only read
/// through a separate SQLite connection managed by this local IPC server.
pub(crate) fn run_daemon(extra_roots: Vec<PathBuf>, verbose: bool) -> Result<()> {
    // Resolve relative `--root` arguments before the daemon chooses its roots,
    // so stored root spellings and watcher prefixes agree across processes.
    let extra_roots = extra_roots
        .iter()
        .map(|root| flashfind::absolute_normalized_path(root))
        .collect::<Result<Vec<_>>>()?;
    let _instance_lock = manage::acquire_daemon_lock()?;
    // The lock only protects builds that know about it. Refuse to start while
    // any older daemon is still listening for this data directory.
    if crate::client::daemon_is_listening() {
        bail!(
            "another FlashFind daemon is already listening for this data directory; stop it before starting this version"
        );
    }
    let listener = TcpListener::bind(LOOPBACK_ADDRESS)
        .context("could not bind a local FlashFind IPC endpoint")?;
    let endpoint = listener.local_addr()?;
    let _pid_file = DaemonPidFile::create(endpoint)?;
    let token = ipc_token()?;
    let mut roots = {
        let read_index = Index::open_default()?;
        read_index.indexed_roots()?
    };
    if roots.is_empty() {
        roots = if extra_roots.is_empty() {
            let mut roots = default_roots()?;
            for root in flashfind::config::load()?.roots {
                if !roots.contains(&root) {
                    roots.push(root);
                }
            }
            roots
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
    let trash = Arc::new(TrashBin::open_default()?);
    let writer_health = Arc::clone(&watcher_health);
    let (writer_handle, writer_commands) = writer_channel();
    thread::spawn(move || {
        if let Err(error) = index_writer(writer_roots, verbose, &writer_health, writer_commands) {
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
    let shutdown_requested = Arc::new(AtomicBool::new(false));
    for _ in 0..4 {
        let receiver = Arc::clone(&client_receiver);
        let token = server_token.clone();
        let health = Arc::clone(&watcher_health);
        let trash = Arc::clone(&trash);
        let writer = writer_handle.clone();
        let shutdown_requested = Arc::clone(&shutdown_requested);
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
                match handle_client(stream, &index, &token, &health, &trash, Some(&writer)) {
                    Ok(true) => {
                        shutdown_requested.store(true, Ordering::Release);
                        // Wake the blocking accept loop so it observes the flag.
                        let _ = TcpStream::connect_timeout(&endpoint, Duration::from_secs(1));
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
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nodelay(true);
                if shutdown_requested.load(Ordering::Acquire) {
                    break;
                }
                match client_sender.try_send(stream) {
                    Ok(()) => {}
                    Err(mpsc::TrySendError::Full(_)) => {
                        // Shed excess connections instead of blocking accept
                        // when authenticated requests already fill the queue.
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        bail!("FlashFind IPC workers stopped")
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    eprintln!("FlashFind daemon stopped listening on {endpoint}");
    Ok(())
}

pub(crate) fn index_writer(
    mut roots: Vec<PathBuf>,
    verbose: bool,
    health: &Arc<Mutex<WatcherHealth>>,
    commands: mpsc::Receiver<WriterCommand>,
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
    let mut watched: HashSet<PathBuf> = HashSet::new();
    let mut unwatched: HashSet<PathBuf> = HashSet::new();
    for root in &roots {
        if !root.is_dir() {
            eprintln!("skip unavailable root: {}", root.display());
            unwatched.insert(root.clone());
            health.lock().expect("watcher health lock poisoned").state = "initializing".into();
            continue;
        }
        {
            let mut state = health.lock().expect("watcher health lock poisoned");
            state.state = "initializing".into();
            state.initializing_root = Some(root.display().to_string());
            state.watched_roots = watched.len();
        }
        match watcher.watch(root, RecursiveMode::Recursive) {
            Ok(()) => {
                watched.insert(root.clone());
            }
            Err(error) => {
                eprintln!(
                    "could not watch {}: {error:#}; falling back to periodic rescans",
                    root.display()
                );
                unwatched.insert(root.clone());
            }
        }
    }
    {
        let mut state = health.lock().expect("watcher health lock poisoned");
        state.initializing_root = None;
        state.initial_watch_ms = Some(watch_started.elapsed().as_millis() as u64);
    }
    publish_watch_health(health, &watched, &unwatched);

    let mut last_fallback = Instant::now();
    let mut last_reconcile = Instant::now();
    let mut last_roots_version = index.data_version()?;
    let mut last_full_reconcile = Instant::now();
    let summaries = index.root_summaries()?;
    let initial_roots = roots_needing_initial_scan(&roots, &summaries);
    for root in initial_roots {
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
    loop {
        match receiver.recv_timeout(WRITER_POLL_INTERVAL) {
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
                    {
                        let mut state = health.lock().expect("watcher health lock poisoned");
                        state.last_recovery_ms =
                            Some(recovery_started.elapsed().as_millis() as u64);
                        if recovery_succeeded {
                            state.state = "healthy".into();
                        } else {
                            state.state = "failed".into();
                            state.last_error = Some("filesystem overflow recovery failed".into());
                        }
                    }
                    publish_watch_health(health, &watched, &unwatched);
                }
            }
            Ok(Err(error)) => eprintln!("filesystem watch error: {error}"),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("filesystem watcher stopped"),
        }
        if process_writer_commands(
            &commands,
            &mut index,
            &mut watcher,
            &mut roots,
            &mut watched,
            &mut unwatched,
        ) {
            publish_watch_health(health, &watched, &unwatched);
        }
        // Timers run after every iteration, not only when the event queue is
        // idle, so a busy directory cannot starve reconciliation or fallback.
        if last_reconcile.elapsed() >= Duration::from_secs(2) {
            last_reconcile = Instant::now();
            let roots_version = index.data_version()?;
            let periodic = last_full_reconcile.elapsed() >= ROOT_RECONCILE_FALLBACK_INTERVAL;
            let mut health_changed = false;
            if roots_version != last_roots_version || periodic {
                last_roots_version = roots_version;
                last_full_reconcile = Instant::now();
                // `flashfind roots remove` (and externally added roots) can
                // change the database while the daemon is up. Reconcile the
                // watched set without a restart, but avoid re-aggregating
                // every indexed row every two seconds when nothing changed.
                let summaries = index.root_summaries()?;
                let registered = summaries
                    .iter()
                    .map(|summary| summary.path.clone())
                    .collect::<HashSet<_>>();
                unwatch_unregistered_roots(
                    &registered,
                    &mut watcher,
                    &mut roots,
                    &mut watched,
                    &mut unwatched,
                );
                for summary in &summaries {
                    let root = summary.path.clone();
                    if roots.iter().any(|known| known == &root) || !root.is_dir() {
                        continue;
                    }
                    ensure_root_watched(
                        &mut watcher,
                        &root,
                        &mut roots,
                        &mut watched,
                        &mut unwatched,
                    );
                    // Register the watch first, then scan so the scan closes any
                    // change window from a root added outside the IPC path.
                    match index.index_root(&root) {
                        Ok(stats) => {
                            eprintln!("added root {} ({} entries)", root.display(), stats.indexed);
                            let _ = index.checkpoint();
                        }
                        Err(error) => {
                            eprintln!("could not add root {}: {error:#}", root.display());
                        }
                    }
                }
                health_changed = true;
            }
            if !unwatched.is_empty() && last_fallback.elapsed() >= UNWATCHED_RESCAN_INTERVAL {
                last_fallback = Instant::now();
                for root in unwatched.iter().cloned().collect::<Vec<_>>() {
                    if !root.is_dir() {
                        continue;
                    }
                    match watcher.watch(&root, RecursiveMode::Recursive) {
                        Ok(()) => {
                            watched.insert(root.clone());
                            unwatched.remove(&root);
                            eprintln!("now watching {}", root.display());
                            if let Err(error) = index.index_root(&root) {
                                eprintln!("rescan failed for {}: {error:#}", root.display());
                            }
                        }
                        Err(error) => {
                            eprintln!(
                                "still cannot watch {}: {error:#}; rescanning instead",
                                root.display()
                            );
                            if let Err(error) = index.index_root(&root) {
                                eprintln!("rescan failed for {}: {error:#}", root.display());
                            }
                        }
                    }
                }
                health_changed = true;
            }
            if health_changed {
                publish_watch_health(health, &watched, &unwatched);
            }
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
    // (path, root, refreshes an entire directory subtree)
    let mut updates: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    let mut update_positions: HashMap<PathBuf, usize> = HashMap::new();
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
            if index.is_internal_path(&path) {
                continue;
            }
            let Some(root) = roots.iter().find(|root| path.starts_with(root)) else {
                continue;
            };
            // A directory event can represent an entire subtree on some native
            // watcher backends. Only consult the index when the path no longer
            // exists, since a removed or renamed directory cannot be stat'ed
            // as a directory anymore. Existing non-directory paths avoid a
            // database round trip on every file event.
            let subtree = may_change_tree
                && match fs::symlink_metadata(&path) {
                    Ok(metadata) => metadata.is_dir(),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        index.is_indexed_directory(&path).unwrap_or(false)
                    }
                    Err(_) => false,
                };
            if let Some(&index) = update_positions.get(&path) {
                updates[index].2 |= subtree;
            } else {
                update_positions.insert(path.clone(), updates.len());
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
        .collect::<HashSet<_>>();
    if !subtree_paths.is_empty() {
        updates.retain(|(path, _, _)| {
            !path
                .ancestors()
                .skip(1)
                .any(|ancestor| subtree_paths.contains(ancestor))
        });
    }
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

/// Compares IPC tokens without returning early on the first mismatched byte.
fn tokens_match(provided: &str, expected: &str) -> bool {
    let provided = provided.as_bytes();
    let expected = expected.as_bytes();
    let max_len = provided.len().max(expected.len());
    let mut difference = provided.len() ^ expected.len();
    for index in 0..max_len {
        let left = usize::from(provided.get(index).copied().unwrap_or(0));
        let right = usize::from(expected.get(index).copied().unwrap_or(0));
        difference |= left ^ right;
    }
    difference == 0
}

/// Returns true only for an authenticated shutdown request.
pub(crate) fn handle_client(
    mut stream: TcpStream,
    index: &Index,
    token: &str,
    health: &Arc<Mutex<WatcherHealth>>,
    trash: &TrashBin,
    writer: Option<&WriterHandle>,
) -> Result<bool> {
    stream.set_read_timeout(Some(REQUEST_READ_TIMEOUT))?;
    let mut line = String::new();
    BufReader::new(stream.try_clone()?)
        .take(MAX_REQUEST_BYTES)
        .read_line(&mut line)?;
    if line.is_empty() || !line.ends_with('\n') {
        write_response(
            &mut stream,
            &Response::error(ErrorKind::Other, "invalid or oversized local request"),
        )?;
        return Ok(false);
    }
    let wire: WireRequest = match serde_json::from_str(&line) {
        Ok(wire) => wire,
        Err(_) => {
            write_response(
                &mut stream,
                &Response::error(ErrorKind::Other, "malformed local request"),
            )?;
            return Ok(false);
        }
    };
    if !tokens_match(&wire.token, token) {
        write_response(
            &mut stream,
            &Response::error(ErrorKind::Unauthorized, "unauthorized local request"),
        )?;
        return Ok(false);
    }
    let outcome = service::execute(
        wire.request,
        service::Context {
            index,
            health,
            trash,
            writer,
        },
    )?;
    write_response(&mut stream, &outcome.response)?;
    Ok(outcome.shutdown)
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
    fn writer_command_watches_then_indexes_and_replies() {
        let root = watcher_test_root("writer-command-test");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("commanded.txt"), "x").unwrap();
        let mut index = Index::open(":memory:").unwrap();
        let (handle, receiver) = writer_channel();
        let (reply_sender, reply_receiver) = mpsc::sync_channel(1);
        handle
            .sender
            .send(WriterCommand::Index {
                roots: vec![root.clone()],
                reply: reply_sender,
            })
            .unwrap();
        let mut watcher = RecommendedWatcher::new(|_| {}, Config::default()).unwrap();
        let mut roots = Vec::new();
        let mut watched = HashSet::new();
        let mut unwatched = HashSet::new();
        assert!(process_writer_commands(
            &receiver,
            &mut index,
            &mut watcher,
            &mut roots,
            &mut watched,
            &mut unwatched
        ));
        assert!(watched.contains(&root));
        assert!(unwatched.is_empty());
        assert_eq!(roots, vec![root.clone()]);
        let stats = reply_receiver.recv().unwrap().unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].path, root);
        assert!(stats[0].indexed >= 2);
        assert!(index
            .search("commanded", 10)
            .unwrap()
            .iter()
            .any(|result| result.path.ends_with("commanded.txt")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn concurrent_index_requests_are_rejected_while_one_is_active() {
        let (handle, _receiver) = writer_channel();
        let _held = handle.index_gate.lock().unwrap();
        let error = handle.index_roots(vec![PathBuf::from("/tmp")]).unwrap_err();
        assert!(error.to_string().contains("already running"));
    }

    #[test]
    fn watch_health_tracks_counts_and_degraded_fallback() {
        let health = Arc::new(Mutex::new(WatcherHealth {
            state: "initializing".into(),
            ..WatcherHealth::default()
        }));
        let mut watched = HashSet::new();
        watched.insert(PathBuf::from("/a"));
        watched.insert(PathBuf::from("/b"));
        let mut unwatched = HashSet::new();
        publish_watch_health(&health, &watched, &unwatched);
        {
            let state = health.lock().unwrap();
            assert_eq!(state.state, "healthy");
            assert_eq!(state.watched_roots, 2);
            assert!(state.last_error.is_none());
        }
        watched.remove(&PathBuf::from("/a"));
        unwatched.insert(PathBuf::from("/c"));
        publish_watch_health(&health, &watched, &unwatched);
        {
            let state = health.lock().unwrap();
            assert_eq!(state.state, "degraded");
            assert_eq!(state.watched_roots, 1);
            assert!(state.last_error.as_deref().unwrap().contains("1 root"));
        }
        unwatched.clear();
        publish_watch_health(&health, &watched, &unwatched);
        let state = health.lock().unwrap();
        assert_eq!(state.state, "healthy");
        assert!(state.last_error.is_none());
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

    #[test]
    fn writer_remove_root_unwatches_and_cleans_state() {
        let base = watcher_test_root("writer-remove-root-test");
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("kept.txt"), "x").unwrap();
        let mut index = Index::open(base.join("index.sqlite3")).unwrap();
        index.index_root(&root).unwrap();
        assert!(index.indexed_roots().unwrap().contains(&root));

        let (handle, receiver) = writer_channel();
        let (reply_sender, reply_receiver) = mpsc::sync_channel(1);
        handle
            .sender
            .send(WriterCommand::RemoveRoot {
                path: root.clone(),
                reply: reply_sender,
            })
            .unwrap();
        let mut watcher = RecommendedWatcher::new(|_| {}, Config::default()).unwrap();
        watcher.watch(&root, RecursiveMode::Recursive).unwrap();
        let mut roots = vec![root.clone()];
        let mut watched = HashSet::from([root.clone()]);
        let mut unwatched = HashSet::new();
        assert!(process_writer_commands(
            &receiver,
            &mut index,
            &mut watcher,
            &mut roots,
            &mut watched,
            &mut unwatched
        ));
        assert!(reply_receiver.recv().unwrap().unwrap());
        assert!(roots.is_empty());
        assert!(watched.is_empty());
        assert!(unwatched.is_empty());
        assert!(index.indexed_roots().unwrap().is_empty());
        assert!(index.search("kept", 10).unwrap().is_empty());

        drop(index);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn concurrent_remove_root_requests_are_rejected_while_one_is_active() {
        let (handle, _receiver) = writer_channel();
        let _held = handle.index_gate.lock().unwrap();
        let error = handle.remove_root(PathBuf::from("/tmp")).unwrap_err();
        assert!(error.to_string().contains("already running"));
    }

    #[test]
    fn malformed_request_gets_an_error_response() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(endpoint).unwrap();
            stream.write_all(b"{not json\n").unwrap();
            stream.flush().unwrap();
            let mut line = String::new();
            BufReader::new(stream).read_line(&mut line).unwrap();
            line
        });
        let (stream, _) = listener.accept().unwrap();
        let index = Index::open(":memory:").unwrap();
        let health = Arc::new(Mutex::new(WatcherHealth::default()));
        let trash_root = watcher_test_root("malformed-request-trash");
        let trash = TrashBin::open(&trash_root).unwrap();
        let token = "a".repeat(64);
        let shutdown = handle_client(stream, &index, &token, &health, &trash, None).unwrap();
        assert!(!shutdown);
        let line = client.join().unwrap();
        match serde_json::from_str::<Response>(&line).unwrap() {
            Response::Error(error) => {
                assert_eq!(error.kind, ErrorKind::Other);
                assert_eq!(error.message, "malformed local request");
            }
            _ => panic!("expected an error response"),
        }
        let _ = std::fs::remove_dir_all(trash_root);
    }

    #[test]
    fn initial_scan_selects_unregistered_and_empty_available_roots() {
        let base = watcher_test_root("initial-scan-selection");
        let unregistered = base.join("unregistered");
        let empty = base.join("empty");
        let populated = base.join("populated");
        let missing = base.join("missing");
        let file = base.join("file.txt");
        for dir in [&unregistered, &empty, &populated] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(&file, "x").unwrap();
        let roots = vec![
            unregistered.clone(),
            empty.clone(),
            populated.clone(),
            missing,
            file,
        ];
        let summaries = vec![
            IndexedRoot {
                path: empty.clone(),
                entries: 0,
            },
            IndexedRoot {
                path: populated,
                entries: 3,
            },
        ];
        assert_eq!(
            roots_needing_initial_scan(&roots, &summaries),
            vec![unregistered, empty]
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn token_comparison_checks_lengths_and_all_bytes() {
        let token = "0123456789abcdef".repeat(4);
        assert!(tokens_match(&token, &token));
        let mut same_length = token.clone().into_bytes();
        same_length[31] = b'0';
        assert!(!tokens_match(
            std::str::from_utf8(&same_length).unwrap(),
            &token
        ));
        assert!(!tokens_match(&token[..63], &token));
        assert!(!tokens_match(&format!("{token}0"), &token));
        assert!(!tokens_match(&format!("{token}\0"), &token));
        assert!(!tokens_match("", &token));
        assert!(tokens_match("", ""));
    }
}
