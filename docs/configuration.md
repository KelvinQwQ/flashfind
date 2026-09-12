# Configuration

FlashFind reads an optional JSON configuration file from the platform
configuration directory (the same application identity used for the data
directory). On Linux this is:

```text
$XDG_CONFIG_HOME/flashfind/config.json
# default: ~/.config/flashfind/config.json
```

The file is optional. When it is missing, or a field is absent, the built-in
defaults apply. An unreadable or malformed file is reported as an error rather
than silently ignored.

## Fields

```json
{
  "roots": ["/home/user/Projects"],
  "exclude": ["node_modules", "target", "*.tmp", "**/cache"]
}
```

| Field | Type | Default | Meaning |
|---|---|---|---|
| `roots` | string[] | `[]` | Extra roots to index on a **first** daemon start that has no registered roots and no `--root` argument. Once roots are registered they persist in the index database, so this field only seeds the initial set. |
| `exclude` | string[] | `[]` | Glob patterns, resolved relative to each root, whose matches are never indexed. |

### Exclusion patterns

Patterns use gitignore-style globs:

- `node_modules` matches that directory name at any depth.
- `*.tmp` matches by file name at any depth.
- `**/cache` matches a `cache` directory anywhere.
- `/build` anchors to the root only.

Exclusions are applied consistently:

- during the initial parallel scan of a root,
- when a directory subtree is refreshed after a rename or recreate,
- for per-file create/modify events.

An empty list preserves the historical behaviour of indexing every readable
path.

## Applying a change

Exclusions take effect for new scans and new events immediately. Paths that
were already indexed before an exclusion was added are not removed
retroactively; rebuild the affected root to purge them:

```bash
flashfind index ~/Projects
```
