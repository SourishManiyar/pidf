#!/usr/bin/env python3
"""Run a command in its own process group and kill the group if its memory passes a limit.

A fallback for sandboxed runs only. Outside a sandbox the real limit is the kernel's:

    systemd-run --user --scope -p MemoryMax=3G -- cargo test -j 2 -p <crate> -- --test-threads=2

which caps the whole cgroup, child processes included, without polling. Inside a sandbox there is
often no user systemd bus to ask for a scope, so this script polls instead: every --interval-ms
(default 50 ms) it adds up the VmRSS of every process in the command's process group, read from
/proc, and sends SIGKILL to the whole group once the sum reaches --limit-mib (default 2560 MiB,
leaving headroom under the machine's 3 GB rule). It is best effort: memory that rises and falls
faster than the interval is not seen, a process that leaves the group (setsid) is not counted,
and without /proc (not Linux) it measures nothing and says so.

It keeps to the build rules for this repository (AGENTS.md, and the 3 GB rule for this machine):
the child gets CARGO_BUILD_JOBS=2 (cargo's -j 2) and RUST_TEST_THREADS=2 (libtest's
--test-threads=2) unless they are already set. Give the command after `--`:

    scripts/memguard.py -- cargo test -p pidf-render
    scripts/memguard.py --limit-mib 2048 -- cargo clippy -p pidf-engine --all-targets

Exit status: the command's own; 128 + N when a signal N ended it; 137 when the limit did.
"""

from __future__ import annotations

import argparse
import os
import signal
import subprocess
import sys
import time

#: Environment defaults that keep cargo and libtest at the repository's parallelism.
ALIGNED_ENV = {"CARGO_BUILD_JOBS": "2", "RUST_TEST_THREADS": "2"}


def process_group_rss_kib(pgid: int) -> int:
    """Return the total VmRSS (KiB) of all live processes in process group `pgid`."""
    total_kib = 0
    try:
        entries = os.listdir("/proc")
    except OSError:
        return 0

    for entry in entries:
        if not entry.isdigit():
            continue
        pid = int(entry)
        try:
            with open(f"/proc/{pid}/stat", "r", encoding="utf-8", errors="ignore") as f:
                stat = f.read()
            # The command name may hold spaces and parentheses: fields start after the last ")".
            rparen = stat.rfind(")")
            if rparen == -1:
                continue
            fields = stat[rparen + 2 :].split()
            # fields[0] = state, fields[1] = ppid, fields[2] = pgrp
            if len(fields) < 3 or int(fields[2]) != pgid:
                continue
            with open(f"/proc/{pid}/status", "r", encoding="utf-8", errors="ignore") as f:
                for line in f:
                    if line.startswith("VmRSS:"):
                        total_kib += int(line.split()[1])
                        break
        except (OSError, ValueError, IndexError):
            # The process exited while it was being read.
            continue
    return total_kib


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Run a command with a cap on its process group's total VmRSS (sandbox fallback)."
    )
    parser.add_argument(
        "--limit-mib",
        type=float,
        default=2560.0,
        help="Kill the process group when its total VmRSS reaches this many MiB (default: 2560).",
    )
    parser.add_argument(
        "--interval-ms",
        type=int,
        default=50,
        help="Polling interval in milliseconds (default: 50).",
    )
    parser.add_argument(
        "--env",
        action="append",
        default=[],
        metavar="KEY=VAL",
        help="Extra environment variable for the command (repeatable).",
    )
    parser.add_argument(
        "cmd",
        nargs=argparse.REMAINDER,
        help="The command to run, after `--`.",
    )
    args = parser.parse_args()
    if args.cmd and args.cmd[0] == "--":
        args.cmd = args.cmd[1:]
    if not args.cmd:
        parser.error("missing command after `--`")
    if args.limit_mib <= 0:
        parser.error("--limit-mib must be positive")
    if args.interval_ms <= 0:
        parser.error("--interval-ms must be positive")
    return args


def main() -> int:
    args = parse_args()
    env = os.environ.copy()
    for key, val in ALIGNED_ENV.items():
        env.setdefault(key, val)
    for pair in args.env:
        if "=" not in pair:
            print(f"[memguard] invalid --env entry (expected KEY=VAL): {pair}", file=sys.stderr)
            return 2
        key, val = pair.split("=", 1)
        env[key] = val
    if not os.path.isdir("/proc"):
        print("[memguard] warning: no /proc here, so memory is not measured or limited", file=sys.stderr)

    limit_kib = int(args.limit_mib * 1024)
    interval_s = args.interval_ms / 1000.0
    peak_kib = 0
    aborted = False
    start = time.monotonic()

    try:
        # A new session makes the command the leader of its own process group (pgid = its pid),
        # so the whole tree it starts (cargo, rustc, test binaries) is measured and killed together.
        proc = subprocess.Popen(args.cmd, env=env, start_new_session=True)
    except OSError as exc:
        print(f"[memguard] failed to start command: {exc}", file=sys.stderr)
        return 127

    pgid = proc.pid

    def forward_signal(signum: int, _frame: object) -> None:
        # The command is in its own session, so a terminal's Ctrl-C reaches only this script.
        try:
            os.killpg(pgid, signum)
        except ProcessLookupError:
            pass

    prev_int = signal.signal(signal.SIGINT, forward_signal)
    prev_term = signal.signal(signal.SIGTERM, forward_signal)

    try:
        while True:
            rss_kib = process_group_rss_kib(pgid)
            peak_kib = max(peak_kib, rss_kib)
            if rss_kib >= limit_kib:
                aborted = True
                print(
                    f"[memguard] ABORT: group RSS {rss_kib / 1024:.1f} MiB "
                    f">= limit {args.limit_mib:.1f} MiB; sending SIGKILL to process group {pgid}",
                    file=sys.stderr,
                )
                try:
                    os.killpg(pgid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                break
            if proc.poll() is not None:
                break
            time.sleep(interval_s)
    finally:
        signal.signal(signal.SIGINT, prev_int)
        signal.signal(signal.SIGTERM, prev_term)

    rc = proc.wait()
    elapsed = time.monotonic() - start
    status = "ABORTED (memory limit)" if aborted else f"exit={rc}"
    print(
        f"[memguard] {status} | wall={elapsed:.2f}s | peak group RSS={peak_kib / 1024:.1f} MiB "
        f"| limit={args.limit_mib:.1f} MiB",
        file=sys.stderr,
    )
    if aborted:
        return 137
    # A negative status is the signal that ended the command.
    return rc if rc >= 0 else 128 - rc


if __name__ == "__main__":
    raise SystemExit(main())
