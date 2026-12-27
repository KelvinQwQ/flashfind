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
src/lib.rs                  app data dir, default roots, shared path normalization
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
src/format.rs               shared display formatting + terminal escaping
src/daemon.rs               index writer, watcher, blocking IPC accept loop
src/daemon/service.rs       request -> index/filesystem side effects
src/daemon/manage.rs        pid/endpoint files, log rotation, start/stop/status
src/tui.rs                  event-driven app state, query + operation workers
src/tui/input.rs            key/paste handling and search-box editing
src/tui/draw.rs             viewport rendering, dialogs, responsive columns
```

A few invariants keep the split from decaying:

- The library never depends on the binary; the binary depends on the library.
- The wire protocol lives in the library, so additional clients (GUI, editor,
  MCP bridge) reuse it instead of copying it.
- `daemon::service` is the only place that turns a protocol request into file
  or index side effects, so behaviour is identical for every transport.
- `index::schema` owns the on-disk format. Schema changes bump
  `SCHEMA_VERSION`; an index written by a newer build is rejected, not misread.
- Terminal-facing rendering escapes control, ANSI, and bidi characters; JSON
  and the wire protocol keep paths exact.

## Search

- A term separates *candidate retrieval* (FTS5 trigram index, bounded `LIKE`, or a
  length predicate) from *exact verification* in Rust, so the index never
  changes the meaning of a query.
- A query is parsed into an `And`/`Or` AST and evaluated over per-term result
  sets ranked by match quality (exact name > prefix > substring; `And` sums the
  quality of matched terms, `Or` keeps the best).
- Single-term relevance queries select only the requested top-k with partial
  selection instead of sorting the whole candidate window; compound `And`/`Or`
  sets use `HashMap` with a deterministic final sort by quality and path.
- FTS candidate queries tie-break equal ranks by `rowid` so candidate windows
  stay stable within a fixed ranking.
- The ranked window is memoized per connection and invalidated by SQLite's
  `PRAGMA data_version` (a commit by the daemon writer) or by a local write.
  Candidate retrieval uses a fixed window independent of the requested page,
  so the first page and every later page are slices of the same ordering.

## Consistency

- Ordinary file events are coalesced and written per root in one SQLite transaction.
- Directory events refresh only the affected subtree.
- Kernel overflow or user-space queue pressure causes a full root recovery, not silent event loss.
- If a native watch cannot be established (for example inotify watch exhaustion), or a root is temporarily unavailable, the daemon enters `degraded`, retries the watch, and rescans that root every 60 seconds instead of failing.
- Startup also scans and registers roots that are watched but not yet in the `roots` table (the default home directory or explicit `--root` arguments), watching them before scanning so no change falls through the gap.
- `flashfind index` and `flashfind roots remove` run on the daemon's single writer thread when a compatible daemon is active. A new root gets its native watch before the scan starts, closing the scan/watch gap; only one writer command runs at a time, and a concurrent request is rejected instead of blocking another IPC worker. Root removal unwatches immediately.
- The daemon holds an exclusive lock on `daemon.lock` and refuses to start while any endpoint is already listening, so concurrent or pre-upgrade daemons cannot share one data directory.
- Reconciliation and degraded-watch fallback timers are checked after every event-loop pass, so a busy event stream cannot starve them. Root reconciliation checks SQLite `data_version` every 2 seconds and only re-aggregates `files` when roots change or every 30 seconds as a safety pass.
- Batch watcher events are deduplicated with a position map and pruned against an ancestor subtree set instead of quadratic scans; incremental refresh stats each path once and reuses that metadata for exclusion checks.
- The daemon data directory (`0700`, non-symlink, current-user owned) and its endpoint/token/PID/log/lock files (`0600`, opened with `O_NOFOLLOW | O_CLOEXEC`) are private to the current user. Requests larger than 64 KiB are rejected.
- The accept loop blocks instead of polling; an authenticated shutdown wakes it through a loopback connection. Four bounded IPC workers serve requests with `TCP_NODELAY`, and excess connections are shed rather than blocking accept. Pre-auth request reads have a 2-second timeout; index requests are capped at 64 roots and 4 KiB per root path.
- IPC tokens are compared without early exit. Malformed JSON receives a typed protocol error, and every request line is bounded before parsing. Query expressions are limited to 128 terms and 64 nesting levels.
- Opening an up-to-date index skips DDL/trigger setup, and WAL mode is only rewritten when the database is not already in WAL. Batched file refreshes reuse cached prepared DELETE statements and search queries fetch `name_folded` once per candidate.
- Non-UTF-8 paths are skipped during indexing rather than stored as lossy aliases.
- Schema v3 stores NFC-normalized, lowercased names so macOS NFD filenames match NFC queries, and removes stale lossy U+FFFD aliases whose paths no longer exist.
- Stored root paths keep the user-chosen spelling (no Windows `\\?\` prefix or macOS `/private` rewrite); physical canonical paths are used only for overlap detection. Relative path operands are normalized lexically against the calling process's current directory before crossing IPC.
- Search results rank exact names over prefix matches over inner substrings; AND queries sum term quality. Ranking uses a fixed candidate window so pagination slices one deterministic order.
- Trash journal updates take an advisory file lock (CLI and daemon safe), use a unique temporary file with `sync_all`, and preserve symlinks when moving across filesystems. Journals are capped at 16 MiB; moves and restore use `renameat2(RENAME_NOREPLACE)` on Linux to avoid overwrite races.
- The daemon data directory is excluded from watcher updates and default-root traversal.
- Large scans use bounded channels to avoid unbounded path accumulation.

## TUI runtime

- The event loop polls for terminal input and worker results but only redraws when visible state changes; list rows are built only for the visible viewport. While a query, load-more request, or file operation is in flight it polls at 70 ms to animate a spinner, then returns to redraw-free idle polling.
- Query edits are debounced (110 ms) and executed on a query worker; obsolete generations are discarded. File operations run on a separate operation worker with one in-flight op, keeping rendering and typing responsive during slow trash copies or IPC.
- Input is sanitized against control characters. File actions are blocked while a query is debouncing/loading so stale rows cannot be opened, renamed, or deleted; actions without a selection report why. Delete confirmation displays a middle-ellipsized target path (always keeping the prompt visible), and operation feedback remains visible across the automatic post-operation refresh query. Modals (`确认删除`, `F1` help) clear the full frame before rendering so no background fragments peek around the dialog.
- The semantic theme follows the terminal palette (Reset/DIM/BOLD/UNDERLINED/REVERSED) and disables color under `NO_COLOR` or `TERM=dumb`; selected rows use full-width reverse video with a `▌` gutter, parent paths are dimmed, filenames bold, and matched text yellow bold+underline. Status feedback adds `✓/!/✗` icons and severity styles.
- Highlight literals are folded once per frame; footer hints are chosen by measured display width (full/medium/compact/minimal), and when terminal height is below 20 rows the search/rename box collapses to a single input line. Help has a compact form for short terminals.
- A panic hook and explicit cleanup restore raw mode, bracketed paste, alternate screen, and cursor visibility on every exit path.

## IPC isolation

Each application data directory has its own random loopback endpoint in `daemon.addr`, PID in `daemon.pid`, and random token in `ipc.token`. Independent `XDG_DATA_HOME` values therefore run independent daemons. Oversized requests, malformed JSON, and bad tokens are rejected without terminating workers; `RemoveRoot` is serialized with other writer operations. Symlinked coordination files or data directories are refused without touching their targets. Managed startup fails immediately if the child daemon exits.
