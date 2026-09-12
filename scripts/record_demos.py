#!/usr/bin/env python3
"""Record reproducible, privacy-safe terminal demonstrations for the README.

Every recording uses only generated files below /tmp/flashfind-demo.  It never
indexes the caller's home directory or reads any project/user files outside the
chosen fixture directory.

Requirements:
  * a release binary at target/release/flashfind (or --binary)
  * asciinema 2.x
  * Python package pyte (to render fixed-size SVG previews)
"""

from __future__ import annotations

import argparse
import html
import json
import os
import shutil
import subprocess
import sys
import textwrap
from pathlib import Path

try:
    import pyte
except ImportError as error:
    raise SystemExit(
        "pyte is required to render fixed-size SVG previews; install it in the same "
        "isolated Python environment as asciinema."
    ) from error


ROOT = Path(__file__).resolve().parents[1]
CASTS = ROOT / "docs" / "demos"
ASSETS = ROOT / "docs" / "assets"


def run(command: list[str], **kwargs) -> None:
    print("+", " ".join(command))
    subprocess.run(command, check=True, **kwargs)


def fixture(root: Path, name: str, binary: Path) -> tuple[Path, dict[str, str]]:
    """Create an isolated fixture and a demo-only PATH entry."""
    session = root / name
    data_home = session / "data-home"
    workspace = session / "workspace"
    environment = os.environ | {
        "XDG_DATA_HOME": str(data_home),
        "XDG_CONFIG_HOME": str(session / "config-home"),
        "PATH": f"{root / 'bin'}:{os.environ['PATH']}",
    }

    # Stop only a daemon associated with this generated data home before
    # deleting it.  This command cannot affect the user's normal daemon.
    subprocess.run(
        [str(binary), "daemon", "stop"],
        env=environment,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    shutil.rmtree(session, ignore_errors=True)
    (workspace / "docs").mkdir(parents=True)
    (workspace / "src").mkdir()
    (workspace / "项目").mkdir()
    (workspace / "docs" / "architecture.md").write_text("# Architecture\n")
    (workspace / "docs" / "release-checklist.md").write_text("# Release checklist\n")
    (workspace / "src" / "main.rs").write_text("fn main() {}\n")
    (workspace / "src" / "watcher.rs").write_text("// watcher notes\n")
    (workspace / "项目" / "会议纪要-2026-09.md").write_text("演示会议纪要\n")
    (workspace / "performance-report.json").write_text('{"demo": true}\n')
    # Keep visible TUI metadata stable across regenerated recordings.
    timestamp = 1_725_000_000
    for path in workspace.rglob("*"):
        os.utime(path, (timestamp, timestamp), follow_symlinks=False)
    return workspace, environment


def write_tui_driver(path: Path) -> None:
    """Write a pty driver that types a Unicode query into the real TUI."""
    path.write_text(
        '''#!/usr/bin/env python3
import fcntl
import os
import pty
import select
import signal
import struct
import subprocess
import sys
import termios
import time

master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 28, 100, 0, 0))
child = subprocess.Popen(
    ["flashfind"], stdin=slave, stdout=slave, stderr=slave,
    preexec_fn=os.setsid, env=os.environ | {"TERM": "xterm-256color"},
)
os.close(slave)
started = time.monotonic()
typed = exited = False
while child.poll() is None and time.monotonic() - started < 8:
    now = time.monotonic() - started
    if not typed and now >= 1.5:
        os.write(master, "会议".encode())
        typed = True
    if not exited and now >= 5.5:
        os.write(master, b"\\x03")
        exited = True
    readable, _, _ = select.select([master], [], [], 0.05)
    if readable:
        try:
            data = os.read(master, 65536)
        except OSError:
            break
        if data:
            sys.stdout.buffer.write(data)
            sys.stdout.buffer.flush()
if child.poll() is None:
    os.killpg(child.pid, signal.SIGTERM)
child.wait(timeout=2)
os.close(master)
'''
    )
    path.chmod(0o755)


def render_snapshot(source: Path, destination: Path, timestamp: float) -> None:
    """Render one stable 100×28 terminal frame from an asciinema v2 cast."""
    lines = source.read_text().splitlines()
    header = json.loads(lines[0])
    columns, rows = header["width"], header["height"]
    screen = pyte.Screen(columns, rows)
    stream = pyte.Stream(screen)
    for line in lines[1:]:
        elapsed, kind, content = json.loads(line)
        if elapsed > timestamp:
            break
        if kind == "o":
            stream.feed(content)

    palette = {
        "black": "#101318",
        "red": "#ff7b72",
        "green": "#7ee787",
        "yellow": "#e3b341",
        "blue": "#79c0ff",
        "magenta": "#d2a8ff",
        "cyan": "#76e3ea",
        "white": "#d7dee9",
        "default": "#d7dee9",
    }
    cell_width, cell_height = 10, 20
    left, top = 32, 72
    width = left * 2 + columns * cell_width
    height = top + rows * cell_height + 28
    text = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}">',
        '<rect width="100%" height="100%" rx="10" fill="#1f242d"/>',
        '<rect x="1" y="1" width="calc(100% - 2px)" height="calc(100% - 2px)" rx="9" fill="none" stroke="#3a4352"/>',
        '<circle cx="22" cy="24" r="6" fill="#ff5f58"/><circle cx="42" cy="24" r="6" fill="#ffbd2e"/><circle cx="62" cy="24" r="6" fill="#18c132"/>',
        '<text x="88" y="29" fill="#9ca7b8" font-family="ui-monospace,Consolas,monospace" font-size="14">FlashFind demo</text>',
        '<g font-family="ui-monospace,Consolas,Menlo,monospace" font-size="15" xml:space="preserve">',
    ]
    for row in range(rows):
        cells = [screen.buffer[row][column] for column in range(columns)]
        end = columns
        while end and cells[end - 1].data == " ":
            end -= 1
        column = 0
        while column < end:
            cell = cells[column]
            style = (cell.fg, cell.bg, cell.bold, cell.underscore)
            start = column
            data = []
            while column < end:
                current = cells[column]
                if (current.fg, current.bg, current.bold, current.underscore) != style:
                    break
                data.append(current.data)
                column += 1
            def resolve_color(color: object, fallback: str) -> str:
                value = palette.get(color, color)
                if not isinstance(value, str):
                    return fallback
                return value if value.startswith("#") else f"#{value}"

            foreground = resolve_color(style[0], palette["default"])
            attributes = [f'fill="{foreground}"']
            if style[2]:
                attributes.append('font-weight="700"')
            if style[3]:
                attributes.append('text-decoration="underline"')
            if style[1] not in ("default", "black"):
                background = resolve_color(style[1], palette["black"])
                text.append(f'<rect x="{left + start * cell_width}" y="{top + row * cell_height - 15}" width="{(column - start) * cell_width}" height="{cell_height}" fill="{background}"/>')
            text.append(f'<text x="{left + start * cell_width}" y="{top + row * cell_height}" {" ".join(attributes)}>{html.escape("".join(data))}</text>')
    text.append("</g></svg>\n")
    destination.write_text("".join(text))


def session_script(name: str, workspace: Path) -> str:
    driver = workspace.parent / "tui_driver.py"
    common = f'''\
        #!/usr/bin/env bash
        set -euo pipefail
        workspace={workspace}
        driver={driver}

        command() {{
          printf '\\n$ '
          printf '%q ' "$@"
          printf '\\n'
          "$@"
          sleep 2.2
        }}

        cleanup() {{ flashfind daemon stop >/dev/null 2>&1 || true; }}
        trap cleanup EXIT
    '''
    if name == "search":
        body = '''\
            command flashfind index "$workspace"
            command flashfind daemon start --wait
            printf '\\033[2J\\033[H# FlashFind TUI: automated input “会议”, then Ctrl-C to exit.\\n'
            python3 "$driver"
        '''
    elif name == "daemon-status":
        body = '''\
            command flashfind index "$workspace"
            command flashfind daemon start --wait
            printf '\\033[2J\\033[H# FlashFind daemon health and observability\\n'
            command flashfind daemon status
            command flashfind roots
            command flashfind daemon logs --lines 8
        '''
    elif name == "live-indexing":
        body = '''\
            command flashfind index "$workspace"
            command flashfind daemon start --wait
            printf '\\033[2J\\033[H# Live index updates: create, rename, delete\\n'

            printf '\\n$ touch %q\\n' "$workspace/incoming-report.md"
            touch "$workspace/incoming-report.md"
            sleep 1.5
            command flashfind search incoming-report --limit 10

            printf '\\n$ mv %q %q\\n' "$workspace/incoming-report.md" "$workspace/renamed-report.md"
            mv "$workspace/incoming-report.md" "$workspace/renamed-report.md"
            sleep 1.5
            command flashfind search renamed-report --limit 10

            printf '\\n$ rm %q\\n' "$workspace/renamed-report.md"
            rm "$workspace/renamed-report.md"
            sleep 1.5
            printf '\\n$ flashfind search renamed-report --limit 10  # no matches after delete\\n'
            flashfind search renamed-report --limit 10
            printf '  (no matches; deleted path removed from index)\\n'
            sleep 2.2
        '''
    else:
        raise ValueError(f"unknown demo {name}")
    return textwrap.dedent(common + "\n" + body)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--binary",
        type=Path,
        default=ROOT / "target" / "release" / "flashfind",
        help="release binary to demonstrate",
    )
    parser.add_argument(
        "--fixture-root",
        type=Path,
        default=Path("/tmp/flashfind-demo"),
        help="only location used for generated demo files",
    )
    parser.add_argument("--asciinema", default="asciinema", help="asciinema executable")
    parser.add_argument("--keep-fixture", action="store_true")
    args = parser.parse_args()

    binary = args.binary.resolve()
    if not binary.is_file():
        parser.error(f"release binary does not exist: {binary}")
    asciinema = shutil.which(args.asciinema) or args.asciinema
    if not shutil.which(asciinema) and not Path(asciinema).is_file():
        parser.error("asciinema is required; install it in an isolated environment or pass --asciinema")

    CASTS.mkdir(parents=True, exist_ok=True)
    ASSETS.mkdir(parents=True, exist_ok=True)
    root = args.fixture_root.resolve()
    (root / "bin").mkdir(parents=True, exist_ok=True)
    link = root / "bin" / "flashfind"
    link.unlink(missing_ok=True)
    link.symlink_to(binary)

    outputs = {
        "search": ("search-demo.svg", 8.5),
        "daemon-status": ("daemon-status.svg", 6.5),
        "live-indexing": ("live-indexing.svg", 14.5),
    }
    for name, (asset, snapshot_at) in outputs.items():
        workspace, environment = fixture(root, name, binary)
        script = root / name / "session.sh"
        write_tui_driver(root / name / "tui_driver.py")
        script.write_text(session_script(name, workspace))
        script.chmod(0o755)
        cast = CASTS / f"{name}.cast"
        run([asciinema, "rec", "--quiet", "--overwrite", "--cols", "100", "--rows", "28", "--command", f"bash {script}", str(cast)], env=environment)
        render_snapshot(cast, ASSETS / asset, snapshot_at)

    if not args.keep_fixture:
        # The casts/SVGs are already written.  Do not retain fixture data or a
        # demo daemon after recording.
        for name in outputs:
            workspace, environment = root / name / "workspace", os.environ | {
                "XDG_DATA_HOME": str(root / name / "data-home"),
                "XDG_CONFIG_HOME": str(root / name / "config-home"),
                "PATH": f"{root / 'bin'}:{os.environ['PATH']}",
            }
            del workspace
            subprocess.run(
                [str(binary), "daemon", "stop"],
                env=environment,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
        shutil.rmtree(root, ignore_errors=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
