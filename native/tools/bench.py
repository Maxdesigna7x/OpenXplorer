#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Run OpenXplorer's isolated GTK4 + core performance benchmarks.

Builds the `ox-app` test binary in `--release` mode so timings reflect real
optimized performance, executes `window::tests::benchmarks::` inside the
isolated Xvfb + D-Bus harness from `check.py`, prints a Markdown summary table,
and optionally saves or compares JSON baselines.

Usage:
    python3 native/tools/bench.py
    python3 native/tools/bench.py --filter sidebar
    python3 native/tools/bench.py --save baseline.json
    python3 native/tools/bench.py --compare baseline.json
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

TOOLS_DIR = Path(__file__).resolve().parent
NATIVE_DIR = TOOLS_DIR.parent
REPO_DIR = NATIVE_DIR.parent
sys.path.insert(0, str(TOOLS_DIR))

from check import run_isolated  # noqa: E402

BENCH_RE = re.compile(
    r"^BENCH\s*\|\s*(?P<name>[^|]+?)\s*\|\s*"
    r"p50=(?P<p50>[0-9.]+)ms\s*\|\s*"
    r"p95=(?P<p95>[0-9.]+)ms\s*\|\s*"
    r"min=(?P<min>[0-9.]+)ms\s*\|\s*"
    r"max=(?P<max>[0-9.]+)ms\s*\|\s*"
    r"n=(?P<n>\d+)\s*\|\s*(?P<note>.*)$"
)


def build_release_test_binary() -> Path:
    cmd = [
        "cargo",
        "test",
        "--release",
        "--locked",
        "--manifest-path",
        str(NATIVE_DIR / "Cargo.toml"),
        "-p",
        "ox-app",
        "--lib",
        "--no-run",
        "--message-format=json",
    ]
    proc = subprocess.run(cmd, cwd=REPO_DIR, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        sys.stderr.write(proc.stderr)
        raise SystemExit(f"cargo test --release --no-run failed ({proc.returncode})")
    for line in proc.stdout.splitlines():
        try:
            entry = json.loads(line)
        except json.JSONDecodeError:
            continue
        if entry.get("executable") and entry.get("profile", {}).get("test"):
            return Path(entry["executable"])
    raise SystemExit("Could not locate compiled ox-app release test binary")


def git_head_sha() -> str:
    proc = subprocess.run(
        ["git", "rev-parse", "--short", "HEAD"],
        cwd=REPO_DIR,
        capture_output=True,
        text=True,
        check=False,
    )
    return proc.stdout.strip() or "unknown"


def main() -> int:
    parser = argparse.ArgumentParser(description="Run OpenXplorer benchmarks")
    parser.add_argument("--filter", default="", help="Optional substring filter within window::tests::benchmarks::")
    parser.add_argument("--save", type=Path, help="Save parsed results to a JSON baseline file")
    parser.add_argument("--compare", type=Path, help="Compare p50 against a saved JSON baseline file")
    args = parser.parse_args()

    exe = build_release_test_binary()
    pattern = f"window::tests::benchmarks::{args.filter}" if args.filter else "window::tests::benchmarks::"

    # Capture stdout from the isolated test run while still streaming progress.
    cmd = [
        str(exe),
        pattern,
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ]
    import io
    import contextlib

    # Run via check.py's isolated Xvfb/D-Bus runner by invoking a child python process
    # so we can cleanly capture every BENCH | line.
    runner = (
        "import sys; sys.path.insert(0, %r); from check import run_isolated; "
        "run_isolated(%r, 600)"
    ) % (str(TOOLS_DIR), cmd)
    env = os.environ.copy()
    env.setdefault("LC_ALL", "C")
    env.setdefault("LANG", "C")
    proc = subprocess.run(
        [sys.executable, "-c", runner],
        cwd=REPO_DIR,
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        sys.stdout.write(proc.stdout)
        sys.stderr.write(proc.stderr)
        return proc.returncode

    results: dict[str, dict[str, object]] = {}
    for line in proc.stdout.splitlines():
        m = BENCH_RE.match(line.strip())
        if m:
            results[m.group("name")] = {
                "p50_ms": float(m.group("p50")),
                "p95_ms": float(m.group("p95")),
                "min_ms": float(m.group("min")),
                "max_ms": float(m.group("max")),
                "n": int(m.group("n")),
                "note": m.group("note").strip(),
            }

    baseline: dict[str, dict[str, object]] = {}
    if args.compare and args.compare.exists():
        baseline = json.loads(args.compare.read_text()).get("metrics", {})

    sha = git_head_sha()
    print(f"\n### OpenXplorer Benchmarks (`{sha}` — release profile, isolated Xvfb)\n")
    if baseline:
        print("| Benchmark | p50 (ms) | p95 (ms) | Delta p50 | Samples | Notes |")
        print("| --- | ---: | ---: | ---: | ---: | --- |")
    else:
        print("| Benchmark | p50 (ms) | p95 (ms) | min (ms) | max (ms) | n | Notes |")
        print("| --- | ---: | ---: | ---: | ---: | ---: | --- |")

    for name, data in results.items():
        if baseline:
            prev = baseline.get(name, {}).get("p50_ms")
            if isinstance(prev, (int, float)) and prev > 0:
                delta = ((data["p50_ms"] - prev) / prev) * 100.0
                delta_str = f"{delta:+.1f}%"
            else:
                delta_str = "new"
            print(
                f"| `{name}` | {data['p50_ms']:.2f} | {data['p95_ms']:.2f} | {delta_str} | {data['n']} | {data['note']} |"
            )
        else:
            print(
                f"| `{name}` | {data['p50_ms']:.2f} | {data['p95_ms']:.2f} | {data['min_ms']:.2f} | {data['max_ms']:.2f} | {data['n']} | {data['note']} |"
            )

    if args.save:
        payload = {
            "commit": sha,
            "timestamp": datetime.now(timezone.utc).isoformat(),
            "metrics": results,
        }
        args.save.write_text(json.dumps(payload, indent=2) + "\n")
        print(f"\nSaved baseline to {args.save}")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
