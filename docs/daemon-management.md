# Daemon management

```bash
flashfind daemon start
flashfind daemon start --wait
flashfind daemon status
flashfind daemon status --json
flashfind daemon logs --lines 100
flashfind daemon logs --follow
flashfind daemon restart
flashfind daemon stop
```

`start` returns once IPC is available, so existing SQLite results can be searched immediately. Native recursive filesystem watches can still be initializing for a large root, and the first scan of a newly registered root runs in the background on the writer thread. Use `start --wait` in scripts that must wait until watcher status is `healthy`. If the background child exits during startup (for example because of a symlinked lock/token/log path), the command fails immediately with the child status and log location instead of waiting for the 30-second readiness deadline.

On first start with no registered roots, the daemon uses the default home directory (or explicit `--root` arguments) and scans existing files automatically. Roots registered this way are persisted, so later starts and restarts do not need to repeat `--root`.

`status` reports the local endpoint, watcher state, watched roots, queue rescans, kernel overflow recoveries, initialization/recovery duration, and the latest writer error. The daemon detects external root-table changes through SQLite `data_version` and only re-aggregates root entry counts when roots change (plus a 30-second safety pass).

`status --json` emits the same information as a stable JSON object with fields
`running`, `listening`, `compatible`, `pid`, `protocol`, `version`, `watcher`,
`endpoint`, `error`, and `log`. `roots --json` and `trash --json` emit JSON
arrays for scripting; JSON output is rejected for mutating subcommands.

Roots can be removed without stopping the daemon:

```bash
flashfind roots remove ~/Projects
```

When a compatible daemon is running, the removal is handed to its writer thread
over IPC: the native watch is dropped and indexed entries are deleted before
the command returns. With no daemon, the SQLite rows are removed directly and a
future daemon start ignores the root.

Watcher states:

| State | Meaning |
|---|---|
| `starting` | Writer thread has not initialized yet. |
| `initializing` | Native recursive watches are being created. |
| `healthy` | Filesystem events are being applied. |
| `recovering` | An overflow/queue-pressure rescan is rebuilding indexed roots. |
| `degraded` | One or more roots could not be watched (for example inotify limits or an unavailable root); periodic rescan fallback is active. |
| `failed` | Watcher setup or recovery failed; inspect logs. |

Logs are stored in the application data directory as `daemon.log`, rotate at 5 MiB to `daemon.log.1`, and can be followed with `daemon logs --follow`. Following survives a restart/rotation or a transiently missing log file and buffers incomplete UTF-8 sequences across reads. Initial log reads are capped to the final 5 MiB even for oversized legacy logs, and displayed log lines escape terminal control sequences. Coordination files (endpoint, token, PID, lock, log) are opened with `O_NOFOLLOW`; symlinked files or data directories are refused without modifying their targets.
