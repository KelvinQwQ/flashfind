# Changelog

All notable changes to FlashFind are documented in this file.

## [Unreleased]

### Added

- Added `--json` machine-readable output to `daemon status`, `roots`, and `trash` list commands while keeping existing text output unchanged.
- Added TUI Search shortcuts: `Ctrl-U` clears the query (or rename buffer), `Ctrl-W` deletes the previous word on grapheme boundaries, and `Home`/`End` jump to the first/last loaded result and load more near the end.
- Added clear TUI states for empty query help, searching, loading more, no matches, and operation progress; result titles now show position/loaded count (`200+` when more pages exist) and the active sort.
- Added compact TUI key hints for 32–63 column terminals and explicit “没有可操作的结果” feedback when an action is pressed without a selection.
- Added an `F1` help overlay (search syntax, shortcuts, sort directions; compact form for short terminals) and width-aware footer hints that surface `F1 帮助` on compact layouts.
- Added a semantic TUI theme: terminal-default text, dimmed parent paths and metadata, bold filenames, yellow bold+underline matches, colored directory/symlink codes (`D`/`L`), reverse-video full-row selection with a `▌` gutter, rounded active-panel borders, and `✓`/`!`/`✗` status icons plus a spinner while work is in flight. `NO_COLOR` and `TERM=dumb` switch to a modifier-only monochrome theme.
- Added structured empty, no-match, searching, and query-error states in the result area; the initial screen now shows example queries and an `F1` hint instead of bare instructions.
- Added a compact single-line search/rename bar when terminal height is below 20 rows, saving two rows for results.

### Security

- TUI, CLI text output, and `daemon logs` now escape terminal control characters, ANSI escape sequences, and Unicode bidirectional controls from filenames, status/error messages, and log contents.
- Compare IPC tokens without returning early on the first mismatched byte.
- Reply with a typed protocol error to malformed IPC JSON instead of closing the connection silently.
- Restrict terminal panic/error cleanup so the TUI always restores raw mode, bracketed paste, alternate screen, and cursor visibility.
- Open coordination files with `O_NOFOLLOW | O_CLOEXEC`, verify regular-file ownership, reject symlinked/non-directory data paths, and cap small private-file reads; a symlinked token, lock, endpoint, PID, or log path is refused without touching its target.
- Use atomic `renameat2(RENAME_NOREPLACE)` on Linux for daemon renames and trash moves/restores, preventing destination overwrite races; cap trash journals at 16 MiB and read daemon logs from at most their final 5 MiB.
- Bound query nesting depth to 64 and expression terms to 128, cap IPC index requests at 64 roots / 4 KiB per root, shed excess IPC connections instead of blocking accept, and shorten pre-auth request reads to 2 seconds.
- Sanitize every human-readable CLI error chain so filenames and service errors cannot inject terminal control sequences; `trash restore` output is sanitized too.

### Performance

- Removed the daemon's 20 ms nonblocking accept polling loop; a blocking accept with a self-connect shutdown wakeup cuts per-request IPC latency.
- Increased the bounded IPC worker pool from 2 to 4 and enabled `TCP_NODELAY` on client/server sockets so a long index command cannot starve concurrent searches.
- Skip DDL and trigger setup when the SQLite `user_version` is already current, and skip rewriting `PRAGMA journal_mode=WAL` when the database is already in WAL mode.
- Added a single-term top-k relevance path using partial selection instead of sorting the full candidate window, switched compound AND/OR evaluation from `BTreeMap` to `HashMap`, and added a deterministic FTS `rowid` tie-breaker.
- Reuse cached prepared DELETE statements for batched file refreshes and avoid a database directory lookup for existing non-directory watcher events.
- TUI redraws only on state/terminal changes, builds list rows only for the visible viewport, and folds highlight literals once per frame instead of per row.
- Spinner animation redraws only while a search, load-more, or file operation is actually in flight; idle terminals remain redraw-free.
- Eliminated quadratic watcher event deduplication/subtree pruning with a position map and ancestor set; incremental refresh now stats each changed path once and reuses that metadata for exclusion checks.
- Root reconciliation now checks SQLite `PRAGMA data_version` every 2 seconds and only re-aggregates the full `files` table when roots change (or on a 30-second safety pass).
- Removed a duplicate `name_folded` column/allocation from every search candidate and reduced the idle writer poll interval from 100 ms to 25 ms for faster index/remove round trips.

### Changed

- File operations in the TUI (open, reveal, rename, delete, undo) run on a background worker with pending/busy feedback, so slow trash copies or IPC cannot freeze rendering or key handling.
- `roots remove` is executed by the daemon writer over IPC when a compatible daemon is running, stopping the watch immediately instead of waiting for the 2-second reconciliation loop.
- Rename now rejects identical source/destination paths and reports the destination on success; CLI/TUI feedback is command-appropriate (`flashfind trash restore` for CLI delete, `Ctrl-Z` hint for TUI delete).
- TUI delete confirmation shows the target path (middle-ellipsized to keep both path ends when very long), keeps operation feedback visible across the automatic refresh query, and always keeps the confirmation prompt visible on 24-row terminals. Both confirmation and help dialogs clear the full frame before rendering, eliminating background border/gutter fragments, and delete prompts use styled `[y/Enter] 确认`/`[Esc] 取消` hints.
- TUI file actions are disabled while the query is debouncing/loading so Enter/F2/Delete can never target stale rows from the previous query.
- TUI rename mode has a compact `重命名 · Esc 取消` title with the source path middle-ellipsized on the secondary status line, cancels empty/unchanged input without sending a request, and supports `Ctrl-U`.
- TUI status hints pick progressively wider key sets by measured display width; result titles show the active sort with a direction arrow (`名称 ↑`, `大小 ↓`); terminals smaller than 24×7 show a clear minimum-size message.
- Highlighting now strips parentheses from literals and lowercases each value/literal character once per row instead of per comparison.
- Daemon logs `--follow` handles transient missing files, rotation/truncation, and UTF-8 sequences split across reads without exiting or corrupting output.
- CLI file-operation path arguments (`open`, `reveal`, `rename`, `delete`, `roots remove`) resolve relative to the CLI caller's cwd, matching `index` root handling.
- CLI `search` prints `no matches` to stderr only when stdout is a terminal; human-readable CLI output escapes control characters (JSON remains exact).
- Extended the IPC client timeout for `delete`/`undo` to 10 minutes so large cross-filesystem trash copies do not time out while the daemon is still working.
- Empty `roots` list prints guidance to stderr while stdout stays empty for scripts; `--json` is rejected for non-list/restore/purge actions.
- Startup daemon roots now include relative `--root` arguments resolved before root selection.
- Managed daemon startup now fails immediately if the child process exits instead of waiting the full 30-second readiness deadline.

### Fixed

- First daemon start with the default home root or `--root` paths now scans and registers existing files instead of watching an empty index until the next filesystem event; `--root` roots persist across restarts.
- Unavailable startup roots are tracked for the 60-second degraded fallback instead of being skipped forever when they reappear.
- Relative CLI file operations could previously be resolved against the daemon's working directory rather than the caller's; all path operands are now absolutized before IPC.
- Fixed TUI operation success hints being immediately overwritten by the refresh query.
- Fixed TUI delete dialog clipping at 20-row/24-row terminal heights.
- Fixed TUI query syntax errors displaying “没有匹配结果” in the empty result area; errors now render in the result body with error styling.
- Fixed modal overlays leaving selected-row/border fragments visible beside the dialog, help columns misaligning for wide Chinese keys, and footer hints clipping near 64/115 columns.
- Bumped the IPC protocol to version 10 for the `RemoveRoot` request.
- Fixed rename and trash restore overwrite races, symlink-following coordination files, and stale-result actions during TUI search debounce.

## [0.1.17] - 2026-12-27

### Security

- Create the application data directory with `0700` permissions and create endpoint, token, PID, log, lock and trash-journal files with `0600` from the start, closing the world-readable window and protecting the index from other local users.
- Limit IPC request lines to 64 KiB and bound oversize handling before authentication.

### Fixed

- Refuse `rename` when the destination already exists instead of silently replacing it.
- Enforce a single daemon per data directory with an exclusive `daemon.lock`.
- Route `flashfind index` through the daemon writer when a daemon is running; new roots are watched before their scan starts, duplicate rebuilds are avoided for IPC-indexed roots, and concurrent index requests are rejected instead of occupying both IPC workers.
- Resolve relative `flashfind index` roots in the calling CLI's working directory before sending them over IPC.
- Restore relevance ordering: exact names rank above prefix matches above substrings, and AND queries sum per-term quality instead of discarding term scores.
- Make paged searches deterministic using a fixed candidate window, so TUI "load more" and `--offset` pages cannot shift or duplicate rows.
- Order FTS candidates by rank instead of unspecified row order.
- Sort `name` results by entry file name (case-folded) rather than full path.
- Normalize names to NFC in addition to lowercasing (schema v3 migration) so macOS NFD filenames match NFC queries; remove stale lossy U+FFFD aliases whose paths no longer exist while keeping real files.
- Preserve the user-chosen root spelling instead of storing OS-canonical paths, avoiding Windows `\\?\` prefixes and macOS `/private` path rewrites while still resolving overlaps physically.
- Run daemon reconciliation and degraded fallback timers after every event-loop pass so sustained filesystem activity cannot starve them.
- Track watched roots in a set so `watched_roots` diagnostics stay accurate after removing a root.
- Refuse `daemon run` while another endpoint is already listening, including lockless older daemons.
- Publish IPC tokens atomically through a synced `0600` temporary file and no-replace hard link; create private directories with `0700` from the start.
- Keep trash purge entries when metadata lookup or deletion fails for reasons other than `NotFound`.
- Skip non-UTF-8 paths instead of storing lossy aliases that could collide or target the wrong file; normalize index roots (preserving spelling) and reject physically overlapping/symlinked roots.
- Serialize trash journal changes across processes with a file lock, write journals through a unique synced temporary file, preserve symlinks during cross-filesystem copies, and keep entries whose purge deletion fails.
- Degrade gracefully when a native watch cannot be established: mark watcher `degraded`, retry the watch, and periodically rescan unwatched roots instead of stopping the index writer.

### Changed

- Raised the client IPC read timeout to 15 seconds (index commands may wait up to one hour) to accommodate slower searches and large rebuilds.
- Bumped the IPC protocol to version 9 for the `Index` request/`Indexed` response.
- Updated documentation for 110 ms TUI debounce, ranking, sorting window, watcher degradation, and privacy behavior.
- README terminal demos now render full casts as pixel-stable animated GIFs with a CJK-capable monospace font instead of SVG text snapshots, keeping alignment identical on GitHub.

## [0.1.16] - 2026-09-06

### Added

- Nightly latency benchmarks now emit and upload a persistent JSON report with raw samples, summary percentiles, and index-consistency counts.

### Fixed

- Build the release binary before nightly full integration and benchmark validation.

## [0.1.14] - 2026-09-06

### Security

- Upgraded the terminal stack to `ratatui 0.30.2` and `crossterm 0.29`, replacing transitive `lru 0.12.5` with `lru 0.18.4` and removing unmaintained `paste`.
- Expanded the checked license allowlist for existing CC0-1.0 and MPL-2.0 transitive dependencies.

### Fixed

- Build the release binary before CI runs the quick daemon integration suite.
- Grant the security workflow Check Run permission required by `rustsec/audit-check`.

## [0.1.13] - 2026-09-05

### Fixed

- Release SBOM collection now uses the actual `.json` filename emitted by cargo-cyclonedx.

## [0.1.12] - 2026-09-05

### Fixed

- Release SBOM collection now discovers cargo-cyclonedx output instead of assuming its output directory.

## [0.1.11] - 2026-09-05

### Fixed

- Release publishing now generates SBOMs through the maintained `cargo-cyclonedx` CLI rather than a nonexistent GitHub Action.

## [0.1.9] - 2026-09-05

### Fixed

- Release CI now builds the release binary before running daemon integration smoke tests, preventing a false-negative release gate.

### Added

- Added governance documents, issue/PR templates, CI/nightly/security workflows, benchmark baselines, SBOM/provenance release artifacts, and fixed toolchain configuration.

## [0.1.8] - 2026-09-05

### Fixed

- Replaced the global fixed IPC port with a random loopback endpoint stored per data directory. Independent `XDG_DATA_HOME` instances can now run and stop their daemons without port conflicts.
- Bumped the IPC protocol so clients reject daemons using the removed fixed-port transport.
- Coalesced notify rename `From`/`To`/`Both` companion events by tracker, avoiding redundant subtree rebuilds during directory renames.
- Apply ordinary file changes from one notify micro-batch in a single SQLite transaction, reducing commit overhead during rapid file bursts.
- Retry concurrent SQLite WAL initialization instead of failing CLI clients with a transient `database is locked` error.
- Delete directory subtrees with an index-friendly path range rather than a `substr()` predicate, while preserving sibling-prefix boundaries.
- Report failed filesystem-overflow recovery as `watcher: failed` instead of incorrectly returning watcher status to healthy.
- Make `daemon start` wait for native recursive watcher initialization, and expose initialization root plus elapsed watch setup time in `daemon status`.
- Bound the notify-to-writer event queue; user-space queue pressure triggers an observable rescan instead of unbounded memory growth or silent event loss.
- Make `daemon logs --follow` read only newly appended log bytes instead of rereading the whole log every polling interval.
- Drop non-mutating notify access events before the writer queue, reducing queue and batching overhead during high-frequency writes.
- Return from `daemon start` once IPC is available while recursive watches initialize in the background; use `daemon start --wait` when a fully ready watcher is required.

### Added

- Added a repeatable integration suite covering daemon endpoint isolation, lifecycle, stale-state recovery, burst consistency, 5,000-file renames, concurrent SQLite initialization, and SIGKILL recovery.

## [0.1.7] - 2026-09-05

### Added

- `flashfind daemon status` now reports watcher health, watched-root count, last event time, overflow recovery count, and writer failure details.

### Fixed

- A watcher writer failure is now surfaced as `watcher: failed` instead of leaving a daemon that appears healthy while serving stale results.

## [0.1.6] - 2026-09-04

### Added

- Added `flashfind daemon start`, `stop`, `restart`, `status`, and `logs` for managing the per-user background service without external PID or `pkill` commands.
- Added `flashfind daemon --verbose run` to print filesystem event batches while diagnosing watcher behavior in the foreground.

### Fixed

- Background startup now appends daemon output to the application data directory's `daemon.log` instead of discarding it.
- Added an authenticated IPC shutdown request and PID-file cleanup for graceful managed daemon restarts.
- Bumped the IPC protocol so a new CLI refuses to silently reuse an older daemon that lacks watcher fixes or managed shutdown.

## [0.1.5] - 2026-09-03

### Added

- `Shift+Enter` opens the selected entry's containing directory using the platform file manager.

### Fixed

- Bumped the local IPC protocol after adding the containing-directory request, so clients require a daemon restart rather than sending the new action to an older service.
- Ignored the daemon's own SQLite data directory in filesystem events, preventing WAL/SHM writes under a default home root from recursively re-triggering the watcher and silently stalling updates.
- Rebuild only an affected directory subtree for ordinary directory create, rename, and delete events instead of rescanning the whole root; coalesce short inotify bursts to remove redundant descendant updates and tail-latency spikes.
- Rebuild all roots when notify reports an event-overflow/rescan condition, rather than leaving a silently stale index.

### Added

- Added a repeatable end-to-end watcher benchmark covering file and directory subtree create, modify, rename, and delete operations at depths 1 through 6.

## [0.1.4] - 2026-09-03

### Fixed

- Rebuilt legacy `files.grams NOT NULL` tables during migration; this prevents every new entry from being silently skipped and makes existing indexes writable again.
- Escalated non-filesystem index errors instead of counting them as skipped paths.

## [0.1.3] - 2026-09-03

### Fixed

- Centered the TUI result viewport around the cursor while scrolling, with natural clamping at the first and last page.

## [0.1.2] - 2026-09-03

### Fixed

- Added IPC protocol negotiation so a new client refuses to silently use an old daemon that cannot migrate the FTS index; it now gives a direct restart instruction.

## [0.1.1] - 2026-09-03

### Fixed

- Removed the service-side 200-result ceiling: CLI queries are paginated up to 10,000 entries and TUI results load additional 200-entry pages on demand.
- Added root entry counts to `flashfind roots` and post-index output, making incomplete root registration visible.
- Made `flashfind index` default to the current user's home directory and allowed a running daemon to discover/watch roots added after startup.
- Kept new clients compatible with the pre-pagination daemon response until that daemon is restarted.
- Changed matching from whole-path matching to entry-name matching, so a matching directory no longer causes unrelated descendants to appear.
- Added responsive TUI result columns for `D/F`, full path, human-readable size, and local modification time.
- Migrated FTS to a name-only schema and repaired a transitional FTS schema that could make `*` return too few results.

## [0.1.0] - 2026-09-03

### Added

- Cross-platform low-privilege file index with SQLite FTS5 persistence.
- Background per-user daemon with filesystem notifications and protected local IPC.
- Interactive TUI with async live search, Unicode input, result highlighting, open, rename, and confirmed delete operations.
- Boolean `&` / `|` expressions, quoted terms, and Unicode `*` / `?` glob matching.
- Release automation for Linux x86_64/aarch64 and Windows x86_64/aarch64 binaries.
