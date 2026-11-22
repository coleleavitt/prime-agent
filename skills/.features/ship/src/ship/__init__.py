"""Prime Agent ship and watch: ``/ship`` and ``/steward``.

``/ship`` commits and pushes the work and opens a pull request when the
branch has none, reviews it, then watches the pull request (CI failures,
conflicts, review comments) until it is merged or closed; ``/steward`` only
watches. The watch state and the fence over unattended turns live in the
host (``ship.*`` host requests); this module gathers what ``gh`` and ``git``
say, puts the pull request up, and keeps the background look running.

Never merge the pull request. Python run directly in the kernel is not
checked by the watch's command limits: reach GitHub and git through
``bash()`` with the listed commands only.
"""

from __future__ import annotations

import json
import re
import shlex
import sys
from pathlib import Path
from typing import Any

from rlm import host_request

_LEVELS = ("low", "medium", "high", "xhigh", "max")
_STOP_WORDS = ("stop", "cancel", "abort")
_POLLER = Path(__file__).with_name("poller.py")
_PR_URL = re.compile(r"^https://github\.com/([^/]+/[^/]+)/pull/(\d+)")

# The background look's monitor id, while one runs.
_poller_id: str | None = None


def _parse(args: str) -> dict[str, Any]:
    words = args.split()
    parsed: dict[str, Any] = {"effort": None, "pr": None, "repo": None, "stop": False, "terms": False, "bots": []}
    for word in words:
        lowered = word.lower()
        if lowered in _LEVELS:
            parsed["effort"] = lowered
        elif lowered in _STOP_WORDS:
            parsed["stop"] = True
        elif lowered == "terms":
            parsed["terms"] = True
        elif lowered == "local":
            continue
        elif word.startswith("+") and len(word) > 1:
            parsed["bots"].append(word[1:])
        elif word.lstrip("#").isdigit():
            parsed["pr"] = int(word.lstrip("#"))
        elif match := _PR_URL.match(word):
            parsed["repo"], parsed["pr"] = match.group(1), int(match.group(2))
        else:
            raise ValueError(
                f"unknown argument {word!r}: expected [low|medium|high|xhigh|max] [<pr#>|<pr url>|stop|terms] [+bot ...]"
            )
    return parsed


async def _run(command: str) -> tuple[int | None, str]:
    from rlm.bash import bash

    result = await bash(command)
    return result.exit_code, result.output


async def _json(command: str) -> Any:
    code, output = await _run(command)
    if code != 0:
        return None
    try:
        return json.loads(output or "null")
    except ValueError:
        return None


async def _text(command: str) -> str:
    code, output = await _run(command)
    return output.strip() if code == 0 else ""


async def prepare(args: str = "") -> dict[str, Any]:
    """Read the arguments the user typed after ``/ship`` or ``/steward`` and
    what ``gh`` and ``git`` say about this branch's pull request.

    Returns ``action``: ``stop`` (the watch was stopped; ``result`` says
    how), ``terms`` (``text`` holds the running watch's terms), ``put_up``
    (no open pull request: write a commit message, title and body from the
    conversation and call ``put_up``), ``watch`` (``binding`` is ready for
    ``start``) or ``refused`` (``message`` tells the user why). ``effort``
    and ``bots`` carry the parsed level and named bots.
    """
    parsed = _parse(args)
    if parsed["stop"]:
        return {"action": "stop", "result": await stop()}
    if parsed["terms"]:
        current = await status()
        return {"action": "terms", "text": current.get("terms") or "No watch is on in this session."}
    base = {"effort": parsed["effort"], "bots": parsed["bots"]}
    if not await _text("git rev-parse --show-toplevel"):
        return {**base, "action": "refused", "message": "This folder is not a git repository."}
    code, _ = await _run("gh auth status")
    if code != 0:
        return {**base, "action": "refused", "message": "gh is not installed or not signed in (`gh auth login`)."}
    branch = await _text("git branch --show-current")
    login = await _text("gh api user --jq .login")
    target = str(parsed["pr"]) if parsed["pr"] is not None else ""
    scope = f" -R {shlex.quote(parsed['repo'])}" if parsed["repo"] else ""
    view = await _json(
        f"gh pr view {target}{scope} --json number,state,url,headRefName,baseRefName,author,isCrossRepository"
    )
    if not isinstance(view, dict):
        if parsed["pr"] is not None:
            return {**base, "action": "refused", "message": f"Pull request #{parsed['pr']} could not be read."}
        return {**base, "action": "put_up", "classification": "no_pr", "branch": branch}
    url = str(view.get("url") or "")
    match = _PR_URL.match(url)
    if match is None:
        return {
            **base,
            "action": "refused",
            "classification": "elsewhere",
            "message": "/ship only works with pull requests on github.com for now.",
        }
    repo, number = match.group(1), int(match.group(2))
    if view.get("state") != "OPEN":
        if parsed["pr"] is None:
            return {**base, "action": "put_up", "classification": "closed", "branch": branch}
        return {**base, "action": "refused", "classification": "closed", "message": f"Pull request #{number} is not open."}
    head = str(view.get("headRefName") or "")
    author = str((view.get("author") or {}).get("login") or "")
    if author != login or head != branch or view.get("isCrossRepository"):
        return {
            **base,
            "action": "refused",
            "classification": "not_yours",
            "message": (
                f"Pull request #{number} is not one this checkout can watch: it must be yours "
                f"({author or 'unknown'} opened it), from this repository, and its branch `{head}` checked out here."
            ),
        }
    remote = await _text(f"git config branch.{shlex.quote(head)}.remote") or "origin"
    base_remote = remote
    remotes = await _text("git remote -v")
    for line in remotes.splitlines():
        parts = line.split()
        if len(parts) >= 2 and re.search(rf"github\.com[:/]{re.escape(repo)}(\.git)?$", parts[1]):
            base_remote = parts[0]
            break
    binding = {
        "pr": number,
        "repo": repo,
        "host": "github.com",
        "login": login,
        "head": head,
        "base": str(view.get("baseRefName") or ""),
        "remote": remote,
        "baseRemote": base_remote,
    }
    return {**base, "action": "watch", "classification": "yours", "binding": binding}


async def put_up(commit_message: str, title: str, body: str) -> dict[str, Any]:
    """Commit every change, push the branch and open its pull request.

    On the default branch a new branch named from ``title`` is made first;
    the default branch is never pushed. A public repository is refused: put
    it up yourself. Returns ``committed``, ``pushed``, ``opened`` and
    ``message``.
    """
    outcome: dict[str, Any] = {"committed": False, "pushed": False, "opened": False}
    repo = await _json("gh repo view --json defaultBranchRef,visibility")
    if not isinstance(repo, dict):
        return {**outcome, "message": "The repository could not be read with gh."}
    if str(repo.get("visibility") or "").upper() == "PUBLIC":
        return {**outcome, "message": "This repository is public, so /ship does not commit or push for you: put the pull request up yourself, then type /steward."}
    default = str((repo.get("defaultBranchRef") or {}).get("name") or "main")
    branch = await _text("git branch --show-current")
    if not branch or branch == default:
        slug = re.sub(r"[^a-z0-9]+", "-", title.lower()).strip("-")[:48] or "ship"
        branch = f"ship/{slug}"
        code, output = await _run(f"git checkout -b {shlex.quote(branch)}")
        if code != 0:
            return {**outcome, "message": f"The branch could not be made: {output.strip()}"}
    if await _text("git status --porcelain"):
        code, output = await _run(f"git add -A && git commit -q -m {shlex.quote(commit_message)}")
        if code != 0:
            return {**outcome, "message": f"The commit failed: {output.strip()}"}
        outcome["committed"] = True
    code, output = await _run(f"git push -u origin {shlex.quote(branch)}")
    if code != 0:
        return {**outcome, "message": f"The push failed: {output.strip()}"}
    outcome["pushed"] = True
    code, output = await _run(
        f"gh pr create --base {shlex.quote(default)} --head {shlex.quote(branch)} "
        f"--title {shlex.quote(title)} --body {shlex.quote(body)}"
    )
    if code != 0:
        return {**outcome, "message": f"Opening the pull request failed: {output.strip()}"}
    outcome["opened"] = True
    outcome["message"] = output.strip()
    return outcome


async def start(
    prepared: dict[str, Any], *, reviews: bool, put_up_outcome: dict[str, Any] | None = None
) -> dict[str, Any]:
    """Start the watch ``prepare`` bound (``action == "watch"``).

    ``reviews`` is true for ``/ship`` (it reviews before the first pass).
    Returns ``started``; when started, ``terms`` (show them to the user
    verbatim) and ``prompt`` (the first pass's instructions), and the
    background look is running. When not, ``message`` tells the user why.
    """
    global _poller_id
    payload = {
        "binding": prepared["binding"],
        "reviews": reviews,
        "effortLevel": prepared.get("effort"),
        "bots": prepared.get("bots") or [],
        "putUp": {key: bool((put_up_outcome or {}).get(key)) for key in ("committed", "pushed", "opened")},
    }
    reply: dict[str, Any] = await host_request("ship.start", payload)
    if not reply.get("started"):
        return reply
    from rlm.monitor import monitor, monitor_stop

    if _poller_id is not None:
        monitor_stop(_poller_id)
    binding = prepared["binding"]
    command = " ".join(
        shlex.quote(part)
        for part in (
            sys.executable,
            str(_POLLER),
            "--pr",
            str(binding["pr"]),
            "--repo",
            binding["repo"],
            "--interval",
            str(reply.get("pollSeconds", 120)),
            "--gap",
            str(reply.get("minWakeGapSeconds", 600)),
            *(("--looks-file", str(reply["looksFile"])) if reply.get("looksFile") else ()),
        )
    )
    started = await monitor(command, description=f"ship: watching #{binding['pr']}", persistent=True)
    _poller_id = started.get("id")
    return reply


async def tend(pr: int) -> str:
    """One watch pass: read the pull request and return the pass's
    instructions (or, when the watch has ended, what to tell the user)."""
    view = await _json(f"gh pr view {int(pr)} --json state,headRefOid,baseRefName")
    branch = await _text("git branch --show-current")
    report = {
        "pr": int(pr),
        "state": view.get("state") if isinstance(view, dict) else None,
        "headSha": view.get("headRefOid") if isinstance(view, dict) else None,
        "base": view.get("baseRefName") if isinstance(view, dict) else None,
        "branch": branch or None,
    }
    reply: dict[str, Any] = await host_request("ship.pass", report)
    if not reply.get("active"):
        _stop_poller()
    return str(reply.get("prompt", ""))


async def wait(pr: int, delay_seconds: float, reason: str, *, noop: bool = False) -> dict[str, Any]:
    """End a pass: arm the wake-up ``/steward --tend <pr>`` after
    ``delay_seconds`` (120 after a push, 1800 while checks run, 3000 when
    nothing runs). ``noop=True`` marks a pass that changed nothing."""
    from rlm.schedule import schedule_wakeup

    current = await status()
    if not current.get("watching") or current.get("pr") != int(pr):
        raise RuntimeError(f"no watch of pull request #{int(pr)} is on in this session")
    return await schedule_wakeup(delay_seconds, str(current["wakePrompt"]), reason, noop=noop)


async def stop() -> dict[str, Any]:
    """End the watch (a typed ``/steward stop`` or a pass that decides to)."""
    reply: dict[str, Any] = await host_request("ship.stop", {})
    _stop_poller()
    return reply


async def status() -> dict[str, Any]:
    """The session's watch: ``watching``, ``pr``, ``looks``, ``terms``."""
    reply: dict[str, Any] = await host_request("ship.status", {})
    return reply


def _stop_poller() -> None:
    global _poller_id
    if _poller_id is None:
        return
    from rlm.monitor import monitor_stop

    monitor_stop(_poller_id)
    _poller_id = None
