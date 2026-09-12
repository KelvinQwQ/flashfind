# Architecture

```text
TUI / CLI ── data-directory-private loopback endpoint + token ── daemon
                                                               │
                                             native watcher ──┼── SQLite WAL index
                                                               │
                                                       ignore parallel scan
```

The daemon is the sole index writer. Search clients use authenticated local IPC and independent SQLite reader connections in daemon workers.

## Code layout

The crate is split so that each concern has one home and can be tested on its
own. The library holds everything reusable; the binary holds the process-level
runtime, terminal UI, and command-line surface.

```text
src/lib.rs                  app data dir + default roots, re-exports
src/protocol.rs             versioned IPC types (Request/Response/WatcherHealth)
src/platform.rs             OS file operations (open, open parent, delete)
src/index.rs                Index struct: open, stats, roots
src/index/schema.rs         DDL + PRAGMA user_version migrations
src/index/scan.rs           bulk root indexing + incremental refresh
src/index/search.rs         FTS5 candidate lookup + exact verification
src/index/query.rs          expression AST parsing (`&`, `|`, quotes)
src/main.rs                 CLI dispatch
src/cli.rs                  clap command definition
src/client.rs               IPC client + daemon bootstrap
src/format.rs               shared CLI/TUI display formatting
src/daemon.rs               index writer, watcher, IPC accept loop
src/daemon/service.rs       request -> index/filesystem side effects
src/daemon/manage.rs        pid/endpoint files, log rotation, start/stop/status
src/tui.rs                  app state, event loop, query worker
src/tui/input.rs            key/paste handling and search-box editing
src/tui/draw.rs             result list rendering and column layout
```

A few invariants keep the split from decaying:

- The library never depends on the binary; the binary depends on the library.
- The wire protocol lives in the library, so additional clients (GUI, editor,
  MCP bridge) reuse it instead of copying it.
- `daemon::service` is the only place that turns a protocol request into file
  or index side effects, so behaviour is identical for every transport.
- `index::schema` owns the on-disk format. Schema changes bump
  `SCHEMA_VERSION`; an index written by a newer build is rejected, not misread.

## Search

- A term separates *candidate retrieval* (FTS5 trigram index, bounded `LIKE`, or a
  length predicate) from *exact verification* in Rust, so the index never
  changes the meaning of a query.
- A query is parsed into an `And`/`Or` AST and evaluated over per-term result
  sets ranked by how many terms matched.
- The ranked window is memoized per connection and invalidated by SQLite's
  `PRAGMA data_version` (a commit by the daemon writer) or by a local write.
  The first page computes only its window; the first page beyond it fills the
  whole allowed window once, so subsequent pages are a slice rather than a
  deepening recomputation.

## Consistency

- Ordinary file events are coalesced and written per root in one SQLite transaction.
- Directory events refresh only the affected subtree.
- Kernel overflow or user-space queue pressure causes a full root recovery, not silent event loss.
- The daemon data directory is excluded from watcher updates and default-root traversal.
- Large scans use bounded channels to avoid unbounded path accumulation.

## IPC isolation

Each application data directory has its own random loopback endpoint in `daemon.addr`, PID in `daemon.pid`, and random token in `ipc.token`. Independent `XDG_DATA_HOME` values therefore run independent daemons.
