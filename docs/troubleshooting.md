# Troubleshooting

## `watcher: initializing`

Large roots can take seconds while native recursive watches are registered. Check:

```bash
flashfind daemon status
flashfind daemon logs --follow
```

Use `flashfind daemon start --wait` if automation must wait for `healthy`.

## `watcher: failed`

Inspect the reported error and daemon log. Common causes include an unavailable root, inotify watch limits, or a failed overflow recovery. Restart after fixing the root/system issue:

```bash
flashfind daemon restart
```

## Search results are stale

Check watcher state and counters. A nonzero `overflows` or `queue rescans` means FlashFind performed an automatic consistency rebuild. If status remains failed, inspect logs and restart.

## Old daemon after upgrade

```bash
flashfind daemon restart
```

If an older daemon does not support managed shutdown, stop that one legacy process once, then rerun `daemon start`.

## `watcher: degraded`

Some roots could not be watched (usually Linux `fs.inotify.max_user_watches`). The daemon keeps serving searches and rescans unwatched roots every 60 seconds, retrying native watches periodically. Increase the system limit according to your distribution's documented administration procedure, then restart FlashFind to restore event-driven updates:

```bash
flashfind daemon restart
```

## Linux inotify limits

Very large homes may exceed `fs.inotify.max_user_watches`. Increase the system limit according to your distribution's documented administration procedure, then restart FlashFind.

## First search shows no results on a fresh start

The first daemon start scans the default home directory (or `--root` paths) on
its writer thread. Large roots can take a few seconds; wait for the scan to
commit, then query again or check `flashfind roots` for the entry count. If the
root was unavailable at startup, watcher status is `degraded` and the daemon
retries every 60 seconds.

## TUI shows `终端窗口过小（至少 24×7）`

Resize the terminal to at least 24 columns by 7 rows. The TUI redraws on the
next resize event without restarting or losing the query.

## Filenames show `\u{1b}` or `\n` in output

Paths containing terminal control characters, escape sequences, or Unicode
bidirectional controls are displayed with visible escapes so a filename cannot
inject terminal sequences or reorder the screen. The index and operations still
use the exact path; use `--json` when you need the raw path for scripting.

## `daemon exited during startup` or a symlinked coordination path

FlashFind refuses to open symlinked data directories or `ipc.token` / `daemon.lock` / `daemon.pid` / `daemon.addr` / `daemon.log` files, and managed startup now fails immediately when its child exits. Inspect the reported log path (`flashfind daemon logs`) and replace any unexpected symlink inside the application data directory with a regular file or remove it, then retry. The target of a rejected symlink is never read, truncated, or chmodded.

## Query is too complex

Expressions are limited to 128 terms and 64 nested parentheses to bound CPU/stack usage against hostile queries. Split a huge query into smaller terms or simplify nested grouping. The daemon remains healthy and returns a typed query error.

## JSON output flags

`flashfind daemon status --json`, `flashfind roots --json`, and
`flashfind trash --json` are supported for read-only list/status commands.
Mutating subcommands (`roots remove`, `trash restore`, `trash purge`) reject
`--json` and keep their human-readable output.

## Sensitive diagnostics

Do not publish `ipc.token`, `daemon.addr`, `daemon.pid`, SQLite files, or unredacted logs containing private paths.
