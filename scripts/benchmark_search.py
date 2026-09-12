#!/usr/bin/env python3
"""End-to-end search-latency benchmark for FlashFind.

Builds a synthetic root where every file name carries two tokens drawn from a
small alphabet, so single-token, AND, OR, glob, and deep-pagination queries all
have predictable selectivity. Runs the release binary through the real CLI and
IPC path and reports per-case medians.

This is intentionally end-to-end: it includes CLI startup and the local IPC
round trip, because that is what a user experiences. Compare before/after runs
on the same machine and root.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

TOKENS = ("alpha", "beta", "gamma", "delta", "epsilon", "report", "quarterly", "invoice", "final", "draft")
DIRECTORIES = 300
FILES_PER_DIRECTORY = 100

# (label, query, limit, offset)
CASES = [
    ("hero", "needle", 50, 0),
    ("substring-all", "entry", 50, 0),
    ("one-token", "alpha", 50, 0),
    ("and", "alpha & beta", 50, 0),
    ("or", "alpha | beta", 50, 0),
    ("glob", "entry-000*", 50, 0),
    ("page-1000", "alpha", 50, 1000),
    ("page-3000", "alpha", 50, 3000),
    ("page-5000", "alpha", 50, 5000),
]


def make_tree(root: Path) -> int:
    """Build the deterministic corpus and return the expected entry count."""
    root.mkdir(parents=True, exist_ok=True)
    count = 1  # the root itself
    for directory_number in range(DIRECTORIES):
        directory = root / f"dir-{directory_number:03}"
        directory.mkdir()
        count += 1
        for file_number in range(FILES_PER_DIRECTORY):
            first = TOKENS[file_number % len(TOKENS)]
            second = TOKENS[(file_number + directory_number) % len(TOKENS)]
            index = directory_number * FILES_PER_DIRECTORY + file_number
            name = f"entry-{index:05}-{first}-{second}.dat"
            (directory / name).write_bytes(b"x")
            count += 1
    # A handful of uniquely named files for a highly selective query.
    for number in range(5):
        (root / f"needle-unique-{number}.txt").write_bytes(b"x")
        count += 1
    return count


def percentile(values: list[float], percent: float) -> float:
    ordered = sorted(values)
    index = min(len(ordered) - 1, round((len(ordered) - 1) * percent))
    return ordered[index]


def run_search(binary: Path, environment: dict[str, str], query: str, limit: int, offset: int) -> float:
    command = [str(binary), "search", query, "--limit", str(limit)]
    if offset:
        command += ["--offset", str(offset)]
    start = time.perf_counter_ns()
    subprocess.run(
        command,
        env=environment,
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    return (time.perf_counter_ns() - start) / 1_000_000


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, default=Path("target/release/flashfind"))
    parser.add_argument("--workdir", type=Path, default=None)
    parser.add_argument("--keep", action="store_true")
    parser.add_argument("--iterations", type=int, default=7)
    parser.add_argument("--json-output", type=Path, default=None)
    args = parser.parse_args()

    binary = args.binary.resolve()
    if not binary.is_file():
        parser.error(f"binary does not exist: {binary}")
    if args.iterations < 1:
        parser.error("--iterations must be at least 1")

    temporary = None
    if args.workdir is None:
        temporary = tempfile.TemporaryDirectory(prefix="flashfind-search-bench-")
        workdir = Path(temporary.name)
    else:
        workdir = args.workdir.resolve()
        shutil.rmtree(workdir, ignore_errors=True)
        workdir.mkdir(parents=True)

    root = workdir / "root"
    environment = os.environ | {
        "XDG_DATA_HOME": str(workdir / "data"),
        "XDG_CONFIG_HOME": str(workdir / "config"),
    }

    try:
        expected = make_tree(root)
        print(f"root={root}\ncorpus: {DIRECTORIES} dirs x {FILES_PER_DIRECTORY} files = {expected} entries")
        subprocess.run([binary, "index", root], env=environment, check=True, text=True, stdout=subprocess.DEVNULL)
        subprocess.run([binary, "daemon", "start", "--wait"], env=environment, check=True, text=True, stdout=subprocess.DEVNULL)

        # Warm up the process/socket path before measuring.
        run_search(binary, environment, "entry", 50, 0)

        samples: dict[str, list[float]] = {}
        for label, query, limit, offset in CASES:
            for _ in range(args.iterations):
                samples.setdefault(label, []).append(run_search(binary, environment, query, limit, offset))

        print(f"\ncase            query                 n    min  median    p95    max (ms)")
        print("-" * 78)
        summary_cases = []
        for label, query, limit, offset in CASES:
            values = samples[label]
            described = query + (f" @{offset}" if offset else "")
            print(
                f"{label:15} {described:20} {len(values):>3}  {min(values):>5.2f}  "
                f"{statistics.median(values):>6.2f}  {percentile(values, 0.95):>5.2f}  {max(values):>5.2f}"
            )
            summary_cases.append(
                {
                    "label": label,
                    "query": query,
                    "limit": limit,
                    "offset": offset,
                    "samples_ms": values,
                    "median_ms": statistics.median(values),
                }
            )

        summary = {
            "entries": expected,
            "iterations": args.iterations,
            "cases": summary_cases,
        }
        if args.json_output is not None:
            args.json_output.parent.mkdir(parents=True, exist_ok=True)
            args.json_output.write_text(json.dumps(summary, indent=2) + "\n")
            print(f"\nbenchmark JSON: {args.json_output}")
        return 0
    finally:
        subprocess.run(
            [str(binary), "daemon", "stop"],
            env=environment,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        if temporary is not None and not args.keep:
            temporary.cleanup()
        elif not args.keep:
            shutil.rmtree(workdir, ignore_errors=True)


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:
        print(f"benchmark failed: {error}", file=sys.stderr)
        raise
