#!/usr/bin/env python3
"""Record reproducible, privacy-safe terminal demonstrations for the README.

Every recording uses only generated files below /tmp/flashfind-demo.  It never
indexes the caller's home directory or reads any project/user files outside the
chosen fixture directory.

Requirements:
  * a release binary at target/release/flashfind (or --binary)
  * asciinema 2.x
  * Python packages pyte and Pillow (to render animated GIF previews)
  * a monospace font with CJK coverage (Maple Mono NF CN or Noto Sans Mono CJK
    SC are auto-detected through fontconfig; pass --font/--bold-font to choose)
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import textwrap
from pathlib import Path

try:
    import pyte
    from PIL import Image, ImageDraw, ImageFont
except ImportError as error:
    raise SystemExit(
        "pyte and Pillow are required to render animated GIF previews; install "
        "them in the same isolated Python environment as asciinema."
    ) from error


ROOT = Path(__file__).resolve().parents[1]
CASTS = ROOT / "docs" / "demos"
ASSETS = ROOT / "docs" / "assets"

PALETTE = {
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
BACKGROUND = "#1f242d"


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
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 28, 110, 0, 0))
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


def _fontconfig_match(pattern: str) -> tuple[Path, int] | None:
    fc_match = shutil.which("fc-match")
    if not fc_match:
        return None
    try:
        output = subprocess.check_output(
            [fc_match, "-f", "%{file}\\t%{index}", pattern],
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
    except (OSError, subprocess.CalledProcessError):
        return None
    file, _, index = output.partition("\t")
    path = Path(file)
    if not path.is_file():
        return None
    try:
        font_index = int(index)
    except ValueError:
        font_index = 0
    return path, font_index


def resolve_fonts(
    regular: Path | None, bold: Path | None
) -> tuple[tuple[Path, int], tuple[Path, int]]:
    families = ("Noto Sans Mono CJK SC", "Maple Mono NF CN", "Noto Sans CJK SC")
    regular_font = (regular, 0) if regular else None
    if regular_font is None:
        for family in families:
            regular_font = _fontconfig_match(f"{family}:style=Regular")
            if regular_font:
                break
    if regular_font is None:
        raise SystemExit(
            "Could not find a monospace CJK font through fontconfig; pass --font"
        )
    if bold:
        bold_font = (bold, 0)
    elif regular:
        bold_font = regular_font
    else:
        bold_font = None
        for family in families:
            bold_font = _fontconfig_match(f"{family}:style=Bold")
            if bold_font:
                break
        bold_font = bold_font or regular_font
    return regular_font, bold_font


def load_metrics(
    fonts: tuple[tuple[Path, int], tuple[Path, int]]
) -> dict[str, object]:
    (regular_path, regular_index), (bold_path, bold_index) = fonts
    font_size = 16
    regular = ImageFont.truetype(str(regular_path), font_size, index=regular_index)
    bold = ImageFont.truetype(str(bold_path), font_size, index=bold_index)
    return {
        "font_size": font_size,
        "font": regular,
        "bold": bold,
        "chrome": ImageFont.truetype(str(regular_path), 14, index=regular_index),
        "cell_w": max(8, int(round(regular.getlength("M")))),
        "cell_h": font_size + 4,
    }


def resolve_color(value: object, fallback: str) -> str:
    if isinstance(value, str):
        if value in PALETTE:
            return PALETTE[value]
        if value.startswith("#") and len(value) in (4, 7):
            return value
        if len(value) == 6 and all(character in "0123456789abcdefABCDEF" for character in value):
            return f"#{value}"
    return fallback


def screen_grid(screen: pyte.Screen, rows: int, cols: int) -> list[list[tuple]]:
    return [
        [
            (
                screen.buffer[row][column].data,
                screen.buffer[row][column].fg,
                screen.buffer[row][column].bg,
                bool(screen.buffer[row][column].bold),
                bool(screen.buffer[row][column].underscore),
                bool(getattr(screen.buffer[row][column], "reverse", False)),
            )
            for column in range(cols)
        ]
        for row in range(rows)
    ]


def screen_key(grid: list[list[tuple]]) -> str:
    return "".join(
        f"{data}\x1f{fg}\x1f{bg}\x1f{int(bold)}\x1f{int(underscore)}\x1f{int(reverse)}"
        for row in grid
        for (data, fg, bg, bold, underscore, reverse) in row
    )


def render_screen(
    grid: list[list[tuple]], cols: int, rows: int, metrics: dict[str, object]
) -> Image.Image:
    cell_w = int(metrics["cell_w"])  # type: ignore[arg-type]
    cell_h = int(metrics["cell_h"])  # type: ignore[arg-type]
    font = metrics["font"]
    bold = metrics["bold"]
    pad_x, top, bottom = 28, 56, 24
    width = pad_x * 2 + cols * cell_w
    height = top + rows * cell_h + bottom
    image = Image.new("RGB", (width, height), BACKGROUND)
    draw = ImageDraw.Draw(image)
    draw.rounded_rectangle((1, 1, width - 2, height - 2), radius=10, outline="#3a4352", width=2)
    for offset, color in enumerate(("#ff5f58", "#ffbd2e", "#18c132")):
        center_x = 22 + offset * 20
        draw.ellipse((center_x - 6, 18, center_x + 6, 30), fill=color)
    draw.text((88, 16), "FlashFind demo", font=metrics["chrome"], fill="#9ca7b8")

    # Draw every background first: a wide CJK glyph spans two cells, and a
    # later cell's background must not paint over its right half.
    for row in range(rows):
        for column in range(cols):
            _, fg, bg, _, _, reverse = grid[row][column]
            if reverse:
                fg, bg = bg, fg
            if bg not in ("default", None):
                x = pad_x + column * cell_w
                y = top + row * cell_h
                draw.rectangle(
                    (x, y, x + cell_w - 1, y + cell_h - 1),
                    fill=resolve_color(bg, PALETTE["black"]),
                )
    for row in range(rows):
        for column in range(cols):
            data, fg, bg, is_bold, is_underline, reverse = grid[row][column]
            if not data:
                continue
            if reverse:
                fg, bg = bg, fg
            x = pad_x + column * cell_w
            y = top + row * cell_h
            foreground = resolve_color(fg, PALETTE["default"])
            active_font = bold if is_bold else font
            draw.text((x, y + 1), data, font=active_font, fill=foreground)
            if is_underline:
                draw.line(
                    (x, y + cell_h - 3, x + cell_w - 1, y + cell_h - 3),
                    fill=foreground,
                    width=2,
                )
    return image


def render_gif(
    source: Path,
    destination: Path,
    metrics: dict[str, object],
    hold_seconds: float = 1.4,
) -> None:
    """Render a whole asciinema v2 cast into a fixed-size animated GIF."""
    lines = source.read_text().splitlines()
    header = json.loads(lines[0])
    cols, rows = header["width"], header["height"]
    events = [
        (entry[0], entry[2])
        for entry in (json.loads(line) for line in lines[1:])
        if entry[1] == "o"
    ]
    screen = pyte.Screen(cols, rows)
    stream = pyte.Stream(screen)

    leave_time: float | None = None
    for timestamp, data in events:
        if "\x1b[?1049l" in data:
            leave_time = timestamp
            break
    end_time = leave_time if leave_time is not None else (events[-1][0] if events else 0.0)

    def feed(data: str) -> None:
        nonlocal screen, stream
        if "\x1b[?1049h" in data:
            before, after = data.split("\x1b[?1049h", 1)
            stream.feed(before)
            # pyte does not emulate the alternate screen buffer; start a
            # fresh screen so old main-screen text cannot leak through redraws.
            screen = pyte.Screen(cols, rows)
            stream = pyte.Stream(screen)
            data = after
        if "\x1b[?1049l" in data:
            data = data.split("\x1b[?1049l", 1)[0]
        stream.feed(data)

    frames: list[tuple[float, list[list[tuple]]]] = []
    previous_key: str | None = None
    index = 0
    while index < len(events):
        timestamp = events[index][0]
        if leave_time is not None and timestamp >= leave_time - 1e-9:
            break
        while index < len(events) and events[index][0] <= timestamp + 1e-9:
            feed(events[index][1])
            index += 1
        grid = screen_grid(screen, rows, cols)
        key = screen_key(grid)
        if key != previous_key:
            frames.append((timestamp, grid))
            previous_key = key

    if not frames:
        frames.append((0.0, screen_grid(screen, rows, cols)))
    images = [render_screen(grid, cols, rows, metrics) for _, grid in frames]
    times = [timestamp for timestamp, _ in frames]
    durations = [
        max(
            20,
            int(
                round(
                    (
                        (times[position + 1] if position + 1 < len(times) else end_time + hold_seconds)
                        - times[position]
                    )
                    * 1000
                )
            ),
        )
        for position in range(len(times))
    ]

    palette_source = max(
        images, key=lambda image: len(image.getcolors(maxcolors=1_000_000) or [])
    )
    palette = palette_source.quantize(
        colors=64, method=Image.Quantize.MEDIANCUT, dither=Image.Dither.NONE
    )
    quantized = [
        image.quantize(palette=palette, dither=Image.Dither.NONE) for image in images
    ]
    quantized[0].save(
        destination,
        save_all=True,
        append_images=quantized[1:],
        duration=durations,
        loop=0,
        optimize=True,
        disposal=2,
    )
    print(f"rendered {destination} ({len(images)} frames, {destination.stat().st_size} bytes)")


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
    parser.add_argument("--font", type=Path, default=None, help="regular CJK mono font")
    parser.add_argument("--bold-font", type=Path, default=None, help="bold CJK mono font")
    parser.add_argument("--keep-fixture", action="store_true")
    args = parser.parse_args()

    binary = args.binary.resolve()
    if not binary.is_file():
        parser.error(f"release binary does not exist: {binary}")
    asciinema = shutil.which(args.asciinema) or args.asciinema
    if not shutil.which(asciinema) and not Path(asciinema).is_file():
        parser.error("asciinema is required; install it in an isolated environment or pass --asciinema")

    metrics = load_metrics(resolve_fonts(args.font, args.bold_font))
    CASTS.mkdir(parents=True, exist_ok=True)
    ASSETS.mkdir(parents=True, exist_ok=True)
    root = args.fixture_root.resolve()
    (root / "bin").mkdir(parents=True, exist_ok=True)
    link = root / "bin" / "flashfind"
    link.unlink(missing_ok=True)
    link.symlink_to(binary)

    outputs = {
        "search": "search-demo.gif",
        "daemon-status": "daemon-status.gif",
        "live-indexing": "live-indexing.gif",
    }
    for name, asset in outputs.items():
        workspace, environment = fixture(root, name, binary)
        script = root / name / "session.sh"
        write_tui_driver(root / name / "tui_driver.py")
        script.write_text(session_script(name, workspace))
        script.chmod(0o755)
        cast = CASTS / f"{name}.cast"
        run(
            [
                asciinema,
                "rec",
                "--quiet",
                "--overwrite",
                "--cols",
                "110",
                "--rows",
                "28",
                "--command",
                f"bash {script}",
                str(cast),
            ],
            env=environment,
        )
        render_gif(cast, ASSETS / asset, metrics)

    if not args.keep_fixture:
        # The casts/GIFs are already written. Do not retain fixture data or a
        # demo daemon after recording.
        for name in outputs:
            subprocess.run(
                [str(binary), "daemon", "stop"],
                env=os.environ
                | {
                    "XDG_DATA_HOME": str(root / name / "data-home"),
                    "XDG_CONFIG_HOME": str(root / name / "config-home"),
                    "PATH": f"{root / 'bin'}:{os.environ['PATH']}",
                },
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
        shutil.rmtree(root, ignore_errors=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
