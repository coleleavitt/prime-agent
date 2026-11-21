"""The watch's background look: every interval, read the pull request with
``gh`` and print one line when something a pass must handle changed (a
check went red, a round of checks ended, somebody wrote, the head moved, it
was merged or closed). A line is held back until ``gap`` seconds after the
last one this poller printed (and after its start), so a busy pull request
does not wake the session more often than that. Run under
``rlm.monitor(..., persistent=True)``: each printed line is a monitor
notice that wakes the idle session.

With ``--looks-file``, each comparison (a read compared with the one
before) bumps the count in that file: the host ends the watch when eight
passes in a row find it unchanged (Claude Code's ``no_looks``).

A Python loop, not a shell loop: the polling-sleep guard reads shell
scripts, and this one is the watch's own clock.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import time
from dataclasses import dataclass
from typing import Any


@dataclass(frozen=True)
class Snapshot:
    """What one look saw."""

    state: str
    head: str
    failing: int
    pending: int
    messages: int


def describe(before: Snapshot, after: Snapshot) -> list[str]:
    """What changed between two looks, in the order a pass cares about."""
    changes: list[str] = []
    if after.state != before.state:
        changes.append(f"it is {after.state.lower()}")
    if after.head != before.head:
        changes.append("its head moved")
    if after.failing > before.failing and before.failing == 0:
        changes.append("a check went red")
    if before.pending > 0 and after.pending == 0:
        changes.append("a round of checks ended")
    if after.messages > before.messages:
        changes.append("somebody wrote")
    return changes


class Poller:
    """The change detector over injected snapshots and clock."""

    def __init__(self, pr: int, gap_seconds: float, now: float) -> None:
        self.pr = pr
        self.gap_seconds = gap_seconds
        self.last_wake = now
        self.reported: Snapshot | None = None
        self.held: list[str] = []
        self.compared = 0

    def observe(self, snapshot: Snapshot, now: float) -> str | None:
        """The line to print for ``snapshot`` at ``now``, or ``None``."""
        if self.reported is None:
            self.reported = snapshot
            return None
        self.compared += 1
        changes = describe(self.reported, snapshot)
        self.reported = snapshot
        for change in changes:
            if change not in self.held:
                self.held.append(change)
        final = snapshot.state in ("MERGED", "CLOSED")
        if not self.held or (not final and now - self.last_wake < self.gap_seconds):
            return None
        line = (
            f"[ship] pull request #{self.pr}: {', '.join(self.held)}. "
            f"Take a watch pass: run `print(await ship.tend({self.pr}))` in the Python REPL."
        )
        self.held = []
        self.last_wake = now
        return line


def _gh(args: list[str]) -> Any:
    output = subprocess.run(["gh", *args], capture_output=True, text=True, timeout=60, check=False)
    if output.returncode != 0:
        return None
    try:
        return json.loads(output.stdout or "null")
    except ValueError:
        return None


def read(pr: int, repo: str | None) -> Snapshot | None:
    """One look through ``gh``; ``None`` when it could not be read."""
    scope = ["-R", repo] if repo else []
    view = _gh(["pr", "view", str(pr), *scope, "--json", "state,headRefOid,comments,reviews"])
    if not isinstance(view, dict):
        return None
    checks = _gh(["pr", "checks", str(pr), *scope, "--json", "bucket"]) or []
    buckets = [check.get("bucket") for check in checks if isinstance(check, dict)]
    return Snapshot(
        state=str(view.get("state") or ""),
        head=str(view.get("headRefOid") or ""),
        failing=sum(1 for bucket in buckets if bucket in ("fail", "cancel")),
        pending=sum(1 for bucket in buckets if bucket == "pending"),
        messages=len(view.get("comments") or []) + len(view.get("reviews") or []),
    )


def read_looks(path: str) -> int:
    """The count a looks file holds; 0 when it holds none."""
    try:
        with open(path, encoding="utf-8") as handle:
            return int(handle.read().strip() or 0)
    except (OSError, ValueError):
        return 0


def write_looks(path: str, count: int) -> None:
    """Replace the looks file's count (a reader never sees half of it)."""
    partial = f"{path}.{os.getpid()}.tmp"
    try:
        with open(partial, "w", encoding="utf-8") as handle:
            handle.write(f"{count}\n")
        os.replace(partial, path)
    except OSError:
        return


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pr", type=int, required=True)
    parser.add_argument("--repo")
    parser.add_argument("--interval", type=float, default=120.0)
    parser.add_argument("--gap", type=float, default=600.0)
    parser.add_argument("--looks-file")
    args = parser.parse_args(argv)
    poller = Poller(args.pr, args.gap, time.monotonic())
    base = read_looks(args.looks_file) if args.looks_file else 0
    while True:
        snapshot = read(args.pr, args.repo)
        if snapshot is not None:
            compared = poller.compared
            line = poller.observe(snapshot, time.monotonic())
            if args.looks_file and poller.compared != compared:
                write_looks(args.looks_file, base + poller.compared)
            if line is not None:
                print(line, flush=True)
            if snapshot.state in ("MERGED", "CLOSED"):
                return 0
        time.sleep(args.interval)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
