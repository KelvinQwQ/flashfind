#!/usr/bin/env python3
"""Repeatable FlashFind daemon integration suite.

Runs each case with an isolated root, XDG_DATA_HOME, and XDG_CONFIG_HOME. The default suite
covers daemon lifecycle/recovery, endpoint isolation, SQLite init races, file
burst consistency, and repeated large-directory renames. Use --quick to skip
the 5,000-file rename stress test.
"""
from __future__ import annotations

import argparse
import json
import os
import pathlib
import shutil
import signal
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
from dataclasses import dataclass


@dataclass
class Sandbox:
    binary: pathlib.Path
    work: pathlib.Path
    root: pathlib.Path
    data: pathlib.Path

    @classmethod
    def create(cls, binary: pathlib.Path, label: str) -> "Sandbox":
        work = pathlib.Path(tempfile.mkdtemp(prefix=f"flashfind-{label}-"))
        root = work / "root"
        root.mkdir()
        return cls(binary, work, root, work / "data")

    @property
    def env(self) -> dict[str, str]:
        return os.environ | {
            "XDG_DATA_HOME": str(self.data),
            "XDG_CONFIG_HOME": str(self.work / "config"),
        }

    def run(self, *args: object, capture: bool = False) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [self.binary, *map(str, args)],
            env=self.env,
            check=True,
            text=True,
            capture_output=capture,
        )

    def start(self) -> None:
        self.run("daemon", "--root", self.root, "start")

    def stop(self) -> None:
        subprocess.run(
            [self.binary, "daemon", "stop"],
            env=self.env,
            text=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

    def cleanup(self) -> None:
        self.stop()
        shutil.rmtree(self.work, ignore_errors=True)


def wait_for(predicate, label: str, timeout: float = 10.0) -> float:
    started = time.perf_counter_ns()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return (time.perf_counter_ns() - started) / 1_000_000
        time.sleep(0.0005)
    raise RuntimeError(f"timeout waiting for {label}")


def db(sandbox: Sandbox) -> sqlite3.Connection:
    path = sandbox.data / "flashfind" / "index.sqlite3"
    return sqlite3.connect(f"file:{path}?mode=ro", uri=True)


def indexed_count(connection: sqlite3.Connection, root: pathlib.Path, glob: str) -> int:
    return connection.execute(
        "SELECT COUNT(*) FROM files WHERE path LIKE ?", (str(root / glob),)
    ).fetchone()[0]


def test_endpoint_isolation(binary: pathlib.Path) -> str:
    a, b = Sandbox.create(binary, "endpoint-a"), Sandbox.create(binary, "endpoint-b")
    try:
        (a.root / "seed-a").write_text("a")
        (b.root / "seed-b").write_text("b")
        a.start(); b.start()
        endpoint_a = (a.data / "flashfind" / "daemon.addr").read_text().strip()
        endpoint_b = (b.data / "flashfind" / "daemon.addr").read_text().strip()
        assert endpoint_a != endpoint_b
        (a.root / "only-a.txt").write_text("a")
        (b.root / "only-b.txt").write_text("b")
        elapsed = wait_for(
            lambda: "only-a" in a.run("search", "only-a", "--limit", 5, capture=True).stdout
            and "only-b" in b.run("search", "only-b", "--limit", 5, capture=True).stdout,
            "both isolated file updates",
        )
        assert "only-b" not in a.run("search", "only-b", "--limit", 5, capture=True).stdout
        a.stop()
        assert "daemon: running" in b.run("daemon", "status", capture=True).stdout
        return f"endpoint isolation: {endpoint_a}, {endpoint_b}; updates {elapsed:.2f} ms"
    finally:
        a.cleanup(); b.cleanup()


def test_lifecycle(binary: pathlib.Path) -> str:
    s = Sandbox.create(binary, "lifecycle")
    try:
        (s.root / "seed.txt").write_text("seed")
        # Persist the root first: automatic daemon startup only attaches roots
        # registered in SQLite, not one-off --root arguments from a past run.
        s.run("index", s.root)
        s.start()
        pid_one = (s.data / "flashfind" / "daemon.pid").read_text().strip()
        assert "already running" in s.run("daemon", "start", capture=True).stdout
        s.run("daemon", "restart")
        pid_two = (s.data / "flashfind" / "daemon.pid").read_text().strip()
        assert pid_one != pid_two
        s.run("daemon", "stop")
        assert not (s.data / "flashfind" / "daemon.pid").exists()
        # Query an already indexed entry to start the daemon, then verify that
        # a subsequent filesystem event is watched and indexed.
        assert "seed" in s.run("search", "seed", "--limit", 5, capture=True).stdout
        (s.root / "auto.txt").write_text("x")
        elapsed = wait_for(
            lambda: "auto" in s.run("search", "auto", "--limit", 5, capture=True).stdout,
            "post-auto-start watch event",
        )
        return f"lifecycle: restart {pid_one}->{pid_two}; auto-start watcher {elapsed:.2f} ms"
    finally:
        s.cleanup()


def test_first_run_root_and_cli_paths(binary: pathlib.Path) -> str:
    s = Sandbox.create(binary, "first-run")
    try:
        (s.root / "preexisting-before-start.txt").write_text("seed")
        # Starting with --root must register and scan existing files even when
        # `flashfind index` was never run.
        s.start()
        wait_for(
            lambda: "preexisting-before-start"
            in s.run("search", "preexisting-before-start", "--limit", "5", capture=True).stdout,
            "first-run --root scan",
            timeout=10,
        )
        roots = json.loads(s.run("roots", "--json", capture=True).stdout)
        assert any(pathlib.Path(entry["path"]) == s.root for entry in roots), roots
        status = json.loads(s.run("daemon", "status", "--json", capture=True).stdout)
        assert status["running"] and status["listening"] and status["compatible"], status
        assert status["pid"] and status["protocol"] == 10, status
        assert status["watcher"]["state"] == "healthy", status

        # Registered roots survive a daemon restart without repeating --root.
        s.run("daemon", "restart")
        assert "preexisting-before-start" in s.run(
            "search", "preexisting-before-start", "--limit", "5", capture=True
        ).stdout

        # Relative file-operation operands resolve against the CLI caller's
        # cwd, not the daemon's working directory.
        caller = s.work / "caller"
        caller.mkdir()
        victim = caller / "relative-delete.txt"
        victim.write_text("payload")
        subprocess.run(
            [str(binary), "delete", "./relative-delete.txt"],
            cwd=caller,
            env=s.env,
            check=True,
            text=True,
            capture_output=True,
        )
        assert not victim.exists()
        trash_entries = json.loads(s.run("trash", "--json", capture=True).stdout)
        assert len(trash_entries) == 1, trash_entries
        assert pathlib.Path(trash_entries[0]["original"]) == victim, trash_entries
        restored = s.run("trash", "restore", capture=True)
        assert "restored" in restored.stdout
        assert victim.read_text() == "payload"

        old = caller / "relative-old.txt"
        new = caller / "relative-new.txt"
        old.write_text("rename-payload")
        renamed = subprocess.run(
            [str(binary), "rename", "./relative-old.txt", "./relative-new.txt"],
            cwd=caller,
            env=s.env,
            check=True,
            text=True,
            capture_output=True,
        )
        assert "renamed to" in renamed.stdout, renamed.stdout
        assert not old.exists() and new.read_text() == "rename-payload"

        # JSON output is limited to list/status forms with a clear failure.
        rejected = subprocess.run(
            [str(binary), "roots", "--json", "remove", str(s.root)],
            cwd=caller,
            env=s.env,
            text=True,
            capture_output=True,
        )
        assert rejected.returncode != 0, rejected
        assert "--json is only supported" in rejected.stderr, rejected.stderr

        # Malformed IPC JSON gets a typed error response and does not kill IPC.
        endpoint = (s.data / "flashfind" / "daemon.addr").read_text().strip()
        host, port = endpoint.rsplit(":", 1)
        with socket.create_connection((host, int(port)), timeout=5) as connection:
            connection.sendall(b"{not-json\n")
            connection.shutdown(socket.SHUT_WR)
            line = connection.makefile("rb").readline()
        response = json.loads(line)
        assert "Error" in response, response
        assert response["Error"]["kind"] == "other", response
        assert "malformed" in response["Error"]["message"], response
        assert "daemon: running" in s.run("daemon", "status", capture=True).stdout

        # Removing a root through the running daemon drops its entries and watch promptly.
        removed_started = time.monotonic()
        removed = s.run("roots", "remove", s.root, capture=True)
        assert "removed" in removed.stdout, removed.stdout
        wait_for(
            lambda: json.loads(s.run("roots", "--json", capture=True).stdout) == [],
            "root removal from database",
            timeout=5,
        )

        def rooted_watchers() -> int:
            for line in s.run("daemon", "status", capture=True).stdout.splitlines():
                if line.startswith("watcher:"):
                    return int(line.split("roots ", 1)[1].split(",", 1)[0])
            raise AssertionError("missing watcher status line")

        # Immediate unwatch through the writer thread; the old 2s reconciliation
        # fallback would exceed this tight deadline.
        wait_for(
            lambda: rooted_watchers() == 0,
            "root unwatch after remove",
            timeout=1.5,
        )
        removed_elapsed = time.monotonic() - removed_started
        assert removed_elapsed < 2.0, removed_elapsed
        return (
            "first-run --root scan/persistence, relative file ops, JSON CLI, "
            f"malformed IPC error, IPC root removal ({removed_elapsed * 1000:.0f} ms)"
        )
    finally:
        s.cleanup()


def test_index_and_ipc_hardening(binary: pathlib.Path) -> str:
    s = Sandbox.create(binary, "hardening")
    try:
        (s.root / "seed.txt").write_text("x")
        s.run("index", s.root)
        s.start()
        state = s.data / "flashfind"
        if os.name == "posix":
            assert (state.stat().st_mode & 0o777) == 0o700
            assert ((state / "ipc.token").stat().st_mode & 0o777) == 0o600

        # Relative roots must resolve against the CLI caller's cwd, not the daemon's.
        caller = s.work / "caller-cwd"
        relproj = caller / "relproj"
        relproj.mkdir(parents=True)
        (relproj / "relative-right-file.txt").write_text("x")
        subprocess.run(
            [str(binary), "index", "./relproj"],
            cwd=caller,
            env=s.env,
            check=True,
            text=True,
            capture_output=True,
        )
        relative_hits = s.run("search", "relative-right-file", "--limit", "5", capture=True).stdout
        assert str(relproj) in relative_hits, relative_hits

        # A root added through IPC must be watched before its scan starts.
        newroot = s.work / "new-root"
        newroot.mkdir()
        (newroot / "initial-new-root-file.txt").write_text("x")
        s.run("index", newroot)
        (newroot / "late-after-scan.txt").write_text("x")
        wait_for(
            lambda: "late-after-scan" in s.run("search", "late-after-scan", "--limit", "5", capture=True).stdout,
            "late file created right after IPC index",
            timeout=5,
        )

        def watched_count() -> int:
            line = next(
                line for line in s.run("daemon", "status", capture=True).stdout.splitlines()
                if line.startswith("watcher:")
            )
            return int(line.split("roots ", 1)[1].split(",", 1)[0])

        wait_for(lambda: watched_count() == 3, "three watched roots", timeout=5)
        s.run("roots", "remove", relproj)
        wait_for(lambda: watched_count() == 2, "watched root count after remove", timeout=8)

        # Oversized unauthenticated requests are rejected without killing the daemon.
        endpoint = (state / "daemon.addr").read_text().strip()
        host, port = endpoint.rsplit(":", 1)
        chunks = []
        try:
            with socket.create_connection((host, int(port)), timeout=5) as connection:
                connection.sendall(b"a" * (64 * 1024 + 1))
                connection.shutdown(socket.SHUT_WR)
                while True:
                    chunk = connection.recv(512)
                    if not chunk:
                        break
                    chunks.append(chunk)
                    if b"\n" in chunk:
                        break
        except ConnectionResetError:
            # Closing with unread oversized bytes may reset the connection;
            # rejection is still the expected behavior.
            pass
        response = b"".join(chunks)
        if response:
            assert b"Error" in response, response
        assert "daemon: running" in s.run("daemon", "status", capture=True).stdout

        # An already-listening endpoint (for example an older daemon) blocks `daemon run`.
        other = Sandbox.create(binary, "live-endpoint")
        listener = socket.socket()
        try:
            listener.bind(("127.0.0.1", 0))
            listener.listen(1)
            other_state = other.data / "flashfind"
            other_state.mkdir(parents=True)
            (other_state / "daemon.addr").write_text(f"127.0.0.1:{listener.getsockname()[1]}")
            refused = subprocess.run(
                [str(binary), "daemon", "run"],
                env=other.env,
                text=True,
                capture_output=True,
            )
            assert refused.returncode != 0
            assert "already listening" in refused.stderr, refused.stderr
        finally:
            listener.close()
            other.cleanup()
        return "relative root, watch-before-scan, root count, IPC size limit, live endpoint guard, private permissions"
    finally:
        s.cleanup()


def test_stale_state(binary: pathlib.Path) -> str:
    s = Sandbox.create(binary, "stale")
    try:
        state = s.data / "flashfind"
        state.mkdir(parents=True)
        (state / "daemon.pid").write_text("999999")
        (state / "daemon.addr").write_text("127.0.0.1:1")
        s.start()
        assert (state / "daemon.pid").read_text().strip() != "999999"
        assert (state / "daemon.addr").read_text().strip() != "127.0.0.1:1"
        return "stale PID/endpoint recovery"
    finally:
        s.cleanup()


def test_burst_consistency(binary: pathlib.Path) -> str:
    s = Sandbox.create(binary, "burst")
    try:
        s.run("index", s.root)
        s.start()
        connection = db(s)
        for number in range(100):
            (s.root / f"burst-{number:03}.txt").write_text("x")
        wait_for(lambda: indexed_count(connection, s.root, "burst-%") == 100, "100 creates")
        for number in range(100):
            (s.root / f"burst-{number:03}.txt").write_text("updated")
        wait_for(
            lambda: connection.execute(
                "SELECT COUNT(*) FROM files WHERE path LIKE ? AND size = 7", (str(s.root / "burst-%"),)
            ).fetchone()[0] == 100,
            "100 modifications",
        )
        for number in range(100):
            (s.root / f"burst-{number:03}.txt").rename(s.root / f"renamed-{number:03}.txt")
        wait_for(
            lambda: indexed_count(connection, s.root, "burst-%") == 0
            and indexed_count(connection, s.root, "renamed-%") == 100,
            "100 renames",
        )
        for number in range(100):
            (s.root / f"renamed-{number:03}.txt").unlink()
        wait_for(lambda: indexed_count(connection, s.root, "renamed-%") == 0, "100 deletes")
        return "100-file create/modify/rename/delete consistency"
    finally:
        s.cleanup()


def test_large_rename(binary: pathlib.Path, iterations: int) -> str:
    samples: list[float] = []
    for _ in range(iterations):
        s = Sandbox.create(binary, "large-rename")
        try:
            old = s.root / "old"
            old.mkdir()
            for number in range(5000):
                (old / f"f{number:05}.txt").write_text("x")
            s.run("index", s.root)
            s.start()
            connection = db(s)
            time.sleep(0.2)
            new = s.root / "new"
            started = time.perf_counter_ns()
            old.rename(new)
            wait_for(
                lambda: connection.execute(
                    "SELECT COUNT(*) FROM files WHERE path = ? OR path LIKE ?", (str(new), str(new) + "/%")
                ).fetchone()[0] == 5001
                and connection.execute(
                    "SELECT COUNT(*) FROM files WHERE path = ? OR path LIKE ?", (str(old), str(old) + "/%")
                ).fetchone()[0] == 0,
                "5,000-file directory rename",
            )
            samples.append((time.perf_counter_ns() - started) / 1_000_000)
        finally:
            s.cleanup()
    ordered = sorted(samples)
    return f"5,000-file rename x{iterations}: median {ordered[len(ordered)//2]:.2f} ms, max {max(samples):.2f} ms"


def test_security_hardening(binary: pathlib.Path) -> str:
    s = Sandbox.create(binary, "security")
    try:
        data = s.data / "flashfind"
        data.mkdir(parents=True, exist_ok=True)
        token_target = s.work / "token-target"
        token_target.write_text("do-not-touch")
        os.chmod(token_target, 0o640)
        (data / "ipc.token").symlink_to(token_target)
        rejected = subprocess.run(
            [str(binary), "search", "needle"],
            env=s.env,
            text=True,
            capture_output=True,
            timeout=5,
        )
        assert rejected.returncode != 0, rejected
        assert "exited during startup" in rejected.stderr, rejected.stderr
        assert token_target.read_text() == "do-not-touch"
        assert (os.stat(token_target).st_mode & 0o777) == 0o640
        assert (data / "ipc.token").is_symlink()
        (data / "ipc.token").unlink()

        s.start()
        evil = "/tmp/evil\x1b[2Jname"
        renamed = subprocess.run(
            [str(binary), "rename", evil, "/tmp/other\x1b[31m"],
            env=s.env,
            text=True,
            capture_output=True,
            timeout=10,
        )
        assert renamed.returncode != 0, renamed
        assert "\x1b" not in renamed.stderr, repr(renamed.stderr)
        assert "\\u{1b}[2Jname" in renamed.stderr, repr(renamed.stderr)

        deep = subprocess.run(
            [str(binary), "search", "(" * 500 + "needle" + ")" * 500],
            env=s.env,
            text=True,
            capture_output=True,
            timeout=10,
        )
        assert deep.returncode != 0 and "nesting is too deep" in deep.stderr, deep.stderr
        too_many = subprocess.run(
            [str(binary), "search", " ".join(f"term{index}" for index in range(200))],
            env=s.env,
            text=True,
            capture_output=True,
            timeout=10,
        )
        assert too_many.returncode != 0 and "too many terms" in too_many.stderr, too_many.stderr
        assert "daemon: running" in s.run("daemon", "status", capture=True).stdout
        return "symlinked token rejected, CLI errors escaped, query depth/term bounds enforced"
    finally:
        s.cleanup()


def test_concurrent_open(binary: pathlib.Path) -> str:
    s = Sandbox.create(binary, "concurrent-open")
    try:
        barrier = threading.Barrier(24)
        failures: list[str] = []
        def open_client() -> None:
            try:
                barrier.wait()
                s.run("roots")
            except Exception as error:
                failures.append(str(error))
        threads = [threading.Thread(target=open_client) for _ in range(24)]
        [thread.start() for thread in threads]
        [thread.join() for thread in threads]
        assert not failures, failures
        return "24 concurrent SQLite/schema opens"
    finally:
        s.cleanup()


def test_crash_recovery(binary: pathlib.Path) -> str:
    s = Sandbox.create(binary, "crash")
    try:
        s.run("index", s.root)
        s.start()
        (s.root / "before-kill.txt").write_text("x")
        wait_for(lambda: "before-kill" in s.run("search", "before-kill", "--limit", 5, capture=True).stdout, "pre-kill index")
        pid = int((s.data / "flashfind" / "daemon.pid").read_text())
        os.kill(pid, signal.SIGKILL)
        time.sleep(0.2)
        s.start()
        (s.root / "after-restart.txt").write_text("x")
        wait_for(lambda: "after-restart" in s.run("search", "after-restart", "--limit", 5, capture=True).stdout, "post-crash index")
        return "SIGKILL PID/endpoint/WAL recovery"
    finally:
        s.cleanup()


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=pathlib.Path, default=pathlib.Path("target/release/flashfind"))
    parser.add_argument("--quick", action="store_true", help="skip repeated 5,000-file rename stress")
    args = parser.parse_args()
    binary = args.binary.resolve()
    if not binary.is_file():
        parser.error(f"binary not found: {binary}")
    tests = [
        test_endpoint_isolation,
        test_lifecycle,
        test_first_run_root_and_cli_paths,
        test_index_and_ipc_hardening,
        test_stale_state,
        test_burst_consistency,
        test_security_hardening,
    ]
    if not args.quick:
        tests.append(lambda current: test_large_rename(current, 10))
    tests += [test_concurrent_open, test_crash_recovery]
    passed = []
    for number, test in enumerate(tests, 1):
        try:
            result = test(binary)
            print(f"PASS {number}: {result}")
            passed.append(result)
        except Exception as error:
            print(f"FAIL {number}: {error}")
            return 1
    print(f"integration suite passed: {len(passed)}/{len(tests)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
