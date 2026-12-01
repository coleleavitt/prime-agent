"""Tiny rlm-compatible kernel shim for Prime Agent."""

from __future__ import annotations

import asyncio
import math
import sys
import time
import types
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from typing import Any, Literal

# First: a unittest run isolates its environment before anything resolves state.
from . import _state_guard as _state_guard
from . import lsp, toolforge, trace
from .bash import (
    BashHandle,
    BashResult,
    PersistentShellHandle,
    active_bash_commands,
    bash,
    persistent_shells,
)
from .factory import (
    FACTORY_HELP,
    graph_factory,
    resume_factory,
    run_factory,
    status_factory,
    stop_factory,
    watch_factory,
)
from .agents import RLMAgent, list_agents, send_message
from .harness import HarnessEntry, HarnessScope, HarnessState, RefinementEvent, get_harness_state
from .monitor import monitor, monitor_list, monitor_stop
from .skill_loader import load_skill
from .worktree import enter_worktree, exit_worktree
from .toolforge import ToolforgeRejected, ToolforgeSkill
from .schedule import cron, schedule_wakeup
from .memory import MemoryError, memory
from .models import ModelsError, models
from .rules import RulesError, rules
from .web import WebFetchResult, WebSearchHit, WebSearchResult, web_fetch, web_search

_NOT_CALLABLE_MESSAGE = "'rlm' is not callable; spawn a child with: handle = await rlm.spawn('sub-task', name='worker')"
_RENAMED_RUN_MESSAGE = "rlm.run was renamed; spawn a child with: handle = await rlm.spawn('sub-task', name='worker')"


@dataclass(frozen=True)
class RLMSpawnHandle:
    rlm_child_id: str
    name: str
    session_dir: Path
    model: str
    # The host's note on the spawn (another write-capable agent already runs
    # in the same working directory); `None` when there is nothing to note.
    warning: str | None = None


@dataclass(frozen=True)
class RLMCreateSessionHandle:
    active_session_id: str
    session_id: str
    name: str
    session_file: Path
    model: str


@dataclass(frozen=True)
class RLMModel:
    provider: str
    id: str
    name: str
    selector: str


@dataclass(frozen=True)
class RLMSubagentActivity:
    kind: str
    tool_name: str | None = None


@dataclass(frozen=True)
class RLMSubagent:
    """One direct child row: `status` is `running` | `completed` | `error` |
    `cancelled` (a cancelled child keeps its status verbatim in the
    registry row, the TS-era semantics)."""

    rlm_child_id: str
    active_session_id: str | None
    session_id: str | None
    session_name: str
    session_dir: Path
    status: str
    activity: RLMSubagentActivity | None = None
    tool_use_count: int | None = None
    duration_ms: int | None = None
    answer_preview: str | None = None
    replied_since_task: bool | None = None
    progress_note: str | None = None
    label: str | None = None
    last_activity_at: float | None = None
    activity_stale_ms: float | None = None


@dataclass(frozen=True)
class RLMInterruptResult:
    """What ``interrupt_subagent()`` did: the child row (``None`` only for ``not_found``) and the outcome."""

    subagent: RLMSubagent | None
    outcome: Literal["interrupted", "idle", "terminal", "not_found"]


@dataclass(frozen=True)
class RLMProgressNoteResult:
    accepted: bool
    retry_after_ms: int | None = None


@dataclass(frozen=True)
class RLMMessage:
    """One message of this session's transcript, from `rlm.session.messages()`.

    `index` is the message's position among the messages the same `role` filter
    keeps. `raw` is the stored message (tool calls, thinking, tool-result details).
    """

    index: int
    id: str
    role: str
    text: str
    timestamp: int | None
    raw: dict[str, Any]


@dataclass(frozen=True)
class RLMPathWatch:
    """One filesystem subscription owned by the current session."""

    watch_id: str
    path: str
    recursive: bool
    status: str
    created_at: str | None = None
    error: str | None = None


@dataclass(frozen=True)
class RLMChildResult:
    """Terminal or in-progress state of one direct child, from `collect()`.

    `answer_text` is the child's full final answer (the settle-binding
    lane, host-bounded); `answer_preview` is the compact roster preview.
    `subagent_tokens`, `tool_use_count` and `duration_ms` are Claude Code's
    `<usage>`: the child's final context size plus all its output, its tool
    calls, and its wall time.
    """

    rlm_child_id: str
    session_name: str | None
    session_dir: Path | None
    status: str
    settled: bool
    answer_preview: str | None
    answer_text: str | None = None
    error: str | None = None
    duration_ms: int | None = None
    tool_use_count: int | None = None
    replied_since_task: bool | None = None
    subagent_tokens: int | None = None

    @property
    def answer(self) -> str | None:
        """Alias for `answer_text`, the child's full final answer.

        `.answer` is the obvious name to reach for; keeping it pointed at
        `answer_text` avoids an AttributeError on the common guess.
        """
        return self.answer_text


def _spawn_handle_from_payload(payload: Any) -> RLMSpawnHandle:
    if not isinstance(payload, dict):
        raise RuntimeError("rlm.spawn returned an invalid spawn handle")
    child_id = payload.get("rlm_child_id")
    name = payload.get("name")
    session_dir = payload.get("session_dir")
    model = payload.get("model")
    if not all(isinstance(value, str) and value for value in (child_id, name, session_dir, model)):
        raise RuntimeError("rlm.spawn returned an invalid spawn handle")
    warning = payload.get("warning")
    handle = RLMSpawnHandle(
        rlm_child_id=child_id,
        name=name,
        session_dir=Path(session_dir),
        model=model,
        warning=warning if isinstance(warning, str) and warning else None,
    )
    if handle.warning is not None:
        # The cell's output is where the model reads it (Claude Code puts the
        # note in the Agent tool's result).
        print(handle.warning)
    return handle


def _create_session_handle_from_payload(payload: Any) -> RLMCreateSessionHandle:
    if not isinstance(payload, dict):
        raise RuntimeError("rlm.create_session returned an invalid payload")
    active_session_id = payload.get("active_session_id")
    session_id = payload.get("session_id")
    name = payload.get("name")
    session_file = payload.get("session_file")
    model = payload.get("model")
    if not all(isinstance(value, str) and value for value in (active_session_id, session_id, name, session_file, model)):
        raise RuntimeError("rlm.create_session returned an invalid payload structure")
    return RLMCreateSessionHandle(
        active_session_id=active_session_id,
        session_id=session_id,
        name=name,
        session_file=Path(session_file),
        model=model,
    )


def _parse_host_reply(request_type: str, reply: dict[str, Any]) -> dict[str, Any]:
    status = reply.get("status")
    if status == "ok":
        return reply["result"]
    if status == "error":
        raise RuntimeError(str(reply.get("error") or f"host request {request_type} failed"))
    raise RuntimeError(f"host request {request_type} returned unexpected status: {status!r}")


async def host_request(request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
    """Send a typed request to the Prime Agent host and await its reply.

    This is the kernel side of the generic host bridge: Python skills call
    ``await host_request("<type>", {...})`` and the TypeScript host dispatches
    on the type. Raises RuntimeError when the host reports an error or when no
    handler for the type is registered in this session.
    """
    if not isinstance(request_type, str) or not request_type:
        raise TypeError("request_type must be a non-empty str")
    if payload is not None and not isinstance(payload, dict):
        raise TypeError(f"payload must be a dict or None, got {type(payload).__name__}")
    from . import repl

    # request_type goes last so a payload "type" key cannot reroute the request.
    reply = await repl.host_request({**(payload or {}), "type": request_type})
    return _parse_host_reply(request_type, reply)


def emit(data: dict[str, Any]) -> None:
    """Ship one display event (dict of MIME type -> JSON payload) to the host."""
    from . import repl

    repl.emit(data)


async def end_turn() -> dict[str, Any]:
    """End the turn: the sanctioned terminal programmatic call.

    The host marks the cell executing when the request arrives (a detached
    task's call attributes to that cell, not the task), the cell's tool
    result confirms the turn ended, and no further assistant response is
    streamed for the run. Other tool calls in the same message still
    execute first; the turn ends when the batch's end-turn call finishes
    Ok (one is enough). The turn returns to the user while background work
    keeps running: the remaining jobs keep running and their completion
    notices collect the results. Raises where the host does not support
    the call (a foreign harness): it never silently no-ops.
    """
    return await host_request("rlm.end_turn", {})


FORK_AGENT = "fork"
"""The ``agent=`` value that forks the calling session (see ``spawn``)."""


async def spawn(
    prompt: str,
    *,
    name: str,
    model: str | None = None,
    thinking: str | None = None,
    cwd: str | None = None,
    target: str | None = None,
    agent: str | None = None,
    isolation: str | None = None,
) -> RLMSpawnHandle:
    """Spawn a recursive Prime Agent child and return once its task is admitted.

    ``name`` is required and must be unique among siblings.
    ``model`` selects a child with an exact ``provider/model`` selector.
    ``thinking`` sets the child reasoning level (e.g. 'off', 'low', 'medium', 'high');
    defaults to the parent level; levels invalid for the resolved model fail the spawn.
    ``cwd`` sets the child working directory (absolute, or relative to the parent cwd); it must be
    an existing directory.
    ``target`` sets the child placement: 'local' (the default when omitted)
    or 'cloud'. 'cloud' is not supported yet — no cloud child backend exists,
    and the spawn fails with an explicit error instead of running the child
    locally. The kwarg is forwarded only when passed, so an omitted ``target``
    sends the byte-identical wire payload.
    ``agent`` runs the child as a typed agent definition (``.prime/agents``
    or ``.claude/agents`` ``<name>.md``, project then user): its instructions
    join the child's system prompt, its model and effort fill ``model`` and
    ``thinking`` when they are omitted, and the harness refuses the tools its
    scope denies (``bash()``, spawning, agent messages). Without ``agent`` the
    child runs as ``general-purpose``; ``explore`` and ``plan`` are built in.
    ``agent="fork"`` (``FORK_AGENT``) forks this session instead: the child
    starts from a copy of this conversation with this session's system
    prompt, model and thinking level (``model`` and ``thinking`` are
    ignored), so its first request reuses this session's prompt cache;
    ``prompt`` is its directive, and its final message is its report. A
    fork cannot fork again, and takes no ``cwd`` or ``isolation``.
    ``isolation="worktree"`` runs the child in a fresh git worktree of the
    parent's repository (a definition can ask for it too); the worktree is
    removed with the child when it holds no changes.
    """
    if not isinstance(prompt, str):
        raise TypeError(f"prompt must be str, got {type(prompt).__name__}")
    if target is not None and not isinstance(target, str):
        raise TypeError(f"target must be str, got {type(target).__name__}")
    kwargs: dict[str, Any] = {"name": name}
    if model is not None:
        kwargs["model"] = model
    if thinking is not None:
        kwargs["thinking"] = thinking
    if cwd is not None:
        kwargs["cwd"] = cwd
    if target is not None:
        kwargs["target"] = target
    if agent is not None:
        if not isinstance(agent, str) or not agent.strip():
            raise TypeError("agent must be a non-empty str")
        kwargs["agent"] = agent.strip()
    if isolation is not None:
        if isolation != "worktree":
            raise ValueError('isolation must be "worktree"')
        kwargs["isolation"] = isolation
    # Wire type stays "rlm.run" so kernels and hosts of different versions stay compatible.
    payload = await host_request("rlm.run", {"prompt": prompt, "kwargs": kwargs})
    return _spawn_handle_from_payload(payload)


async def _spawn(
    prompt: str,
    *,
    name: str,
    model: str | None = None,
    thinking: str | None = None,
    cwd: str | None = None,
    target: str | None = None,
    agent: str | None = None,
    isolation: str | None = None,
    factory: dict[str, str] | None = None,
    child_id: str | None = None,
) -> RLMSpawnHandle:
    """``spawn`` plus the factory executor's run tag (``{runId, specId,
    stateId}``), which the host records on the child's ledger spawn edge,
    and a ``child_id`` the caller picked and recorded before the spawn: the
    host answers the child it already holds under that id instead of
    spawning another, and refuses with "admission unknown" when the child
    may have been admitted before a restart without a record."""
    if not isinstance(prompt, str):
        raise TypeError(f"prompt must be str, got {type(prompt).__name__}")
    if target is not None and not isinstance(target, str):
        raise TypeError(f"target must be str, got {type(target).__name__}")
    kwargs: dict[str, Any] = {"name": name}
    if model is not None:
        kwargs["model"] = model
    if thinking is not None:
        kwargs["thinking"] = thinking
    if cwd is not None:
        kwargs["cwd"] = cwd
    if target is not None:
        kwargs["target"] = target
    if agent is not None:
        if not isinstance(agent, str) or not agent.strip():
            raise TypeError("agent must be a non-empty str")
        kwargs["agent"] = agent.strip()
    if isolation is not None:
        if isolation != "worktree":
            raise ValueError('isolation must be "worktree"')
        kwargs["isolation"] = isolation
    if factory is not None:
        kwargs["factory"] = factory
    if child_id is not None:
        kwargs["child_id"] = child_id
    payload = await host_request("rlm.run", {"prompt": prompt, "kwargs": kwargs})
    return _spawn_handle_from_payload(payload)


def _model_from_payload(payload: Any) -> RLMModel:
    if not isinstance(payload, dict):
        raise RuntimeError("rlm.find_models returned an invalid model entry")
    provider = payload.get("provider")
    model_id = payload.get("id")
    name = payload.get("name")
    selector = payload.get("selector")
    if not all(isinstance(value, str) and value for value in (provider, model_id, name, selector)):
        raise RuntimeError("rlm.find_models returned an invalid model entry")
    return RLMModel(provider=provider, id=model_id, name=name, selector=selector)


async def create_session(
    prompt: str,
    name: str | None = None,
    model: str | None = None,
    thinking: str | None = None,
    cwd: str | None = None,
) -> RLMCreateSessionHandle:
    """Create and prompt a resident depth-0 daemon session.

    Only daemon-backed depth-0 sessions support this operation. The optional
    arguments set the session name, model, thinking level, and working directory.
    """
    if not isinstance(prompt, str):
        raise TypeError(f"prompt must be str, got {type(prompt).__name__}")
    kwargs: dict[str, Any] = {}
    if name is not None:
        kwargs["name"] = name
    if model is not None:
        kwargs["model"] = model
    if thinking is not None:
        kwargs["thinking"] = thinking
    if cwd is not None:
        kwargs["cwd"] = cwd
    payload = await host_request("rlm.create_session", {"prompt": prompt, "kwargs": kwargs})
    return _create_session_handle_from_payload(payload)


async def find_models(query: str = "", limit: int = 8) -> list[RLMModel]:
    """Search a bounded list of models backed by active user credentials."""
    if not isinstance(query, str):
        raise TypeError(f"query must be str, got {type(query).__name__}")
    if not isinstance(limit, int):
        raise TypeError(f"limit must be int, got {type(limit).__name__}")
    payload = await host_request("rlm.find_models", {"query": query, "limit": limit})
    models = payload.get("models")
    if not isinstance(models, list):
        raise RuntimeError("rlm.find_models returned an invalid models list")
    return [_model_from_payload(model) for model in models]


def _optional_str_field(payload: dict[str, Any], field: str, operation: str) -> str | None:
    value = payload.get(field)
    if value is None:
        return None
    if not isinstance(value, str):
        raise RuntimeError(f"{operation} entry has invalid {field}")
    return value


def _optional_int_field(payload: dict[str, Any], field: str, operation: str) -> int | None:
    value = payload.get(field)
    if value is None:
        return None
    if not isinstance(value, int) or isinstance(value, bool):
        raise RuntimeError(f"{operation} entry has invalid {field}")
    return value


def _optional_bool_field(payload: dict[str, Any], field: str, operation: str) -> bool | None:
    value = payload.get(field)
    if value is None:
        return None
    if not isinstance(value, bool):
        raise RuntimeError(f"{operation} entry has invalid {field}")
    return value


def _optional_activity_field(payload: dict[str, Any], operation: str) -> RLMSubagentActivity | None:
    value = payload.get("activity")
    if value is None:
        return None
    if not isinstance(value, dict):
        raise RuntimeError(f"{operation} entry has invalid activity")
    kind = value.get("kind")
    if kind not in {"waiting", "writing", "executing"}:
        raise RuntimeError(f"{operation} entry has invalid activity kind")
    tool_name = value.get("tool_name")
    if tool_name is not None and not isinstance(tool_name, str):
        raise RuntimeError(f"{operation} entry has invalid activity tool_name")
    return RLMSubagentActivity(kind=kind, tool_name=tool_name)


def _subagent_from_payload(payload: Any, operation: str = "rlm.list_subagents") -> RLMSubagent:
    if not isinstance(payload, dict):
        raise RuntimeError(f"{operation} returned an invalid subagent entry")
    child_id = payload.get("rlm_child_id")
    active_session_id = payload.get("active_session_id")
    session_id = payload.get("session_id")
    session_name = payload.get("session_name")
    session_dir = payload.get("session_dir")
    status = payload.get("status")
    if not isinstance(child_id, str) or not child_id:
        raise RuntimeError(f"{operation} entry is missing rlm_child_id")
    if active_session_id is not None and not isinstance(active_session_id, str):
        raise RuntimeError(f"{operation} entry has invalid active_session_id")
    if session_id is not None and not isinstance(session_id, str):
        raise RuntimeError(f"{operation} entry has invalid session_id")
    if not isinstance(session_name, str) or not session_name:
        raise RuntimeError(f"{operation} entry is missing session_name")
    if not isinstance(session_dir, str) or not session_dir:
        raise RuntimeError(f"{operation} entry is missing session_dir")
    if status not in {"running", "completed", "error", "cancelled"}:
        raise RuntimeError(f"{operation} entry has invalid status")
    return RLMSubagent(
        rlm_child_id=child_id,
        active_session_id=active_session_id,
        session_id=session_id,
        session_name=session_name,
        session_dir=Path(session_dir),
        status=status,
        activity=_optional_activity_field(payload, operation),
        tool_use_count=_optional_int_field(payload, "tool_use_count", operation),
        duration_ms=_optional_int_field(payload, "duration_ms", operation),
        answer_preview=_optional_str_field(payload, "answer_preview", operation),
        replied_since_task=_optional_bool_field(payload, "replied_since_task", operation),
        progress_note=_optional_str_field(payload, "progress_note", operation),
        label=_optional_str_field(payload, "label", operation),
        last_activity_at=_optional_int_field(payload, "last_activity_at", operation),
        activity_stale_ms=_optional_int_field(payload, "activity_stale_ms", operation),
    )


async def list_subagents() -> list[RLMSubagent]:
    """List direct RLM children retained by the current parent session."""
    payload = await host_request("rlm.list_subagents")
    entries = payload.get("subagents")
    if not isinstance(entries, list):
        raise RuntimeError("rlm.list_subagents returned an invalid subagents registry")
    return [_subagent_from_payload(entry) for entry in entries]


def _collect_target_selector(target: Any, what: str = "collect target") -> str:
    """Normalize a child selector: spawn handle, subagent row, or a name/id string."""
    if isinstance(target, RLMSpawnHandle):
        return target.rlm_child_id
    if isinstance(target, RLMSubagent):
        return target.rlm_child_id
    if isinstance(target, str) and target.strip():
        return target.strip()
    raise TypeError(
        f"{what} must be RLMSpawnHandle, RLMSubagent, or non-empty str, got {type(target).__name__}"
    )


def _child_result_from_payload(payload: Any) -> RLMChildResult:
    if not isinstance(payload, dict):
        raise RuntimeError("rlm.collect returned an invalid result entry")
    child_id = payload.get("rlm_child_id")
    if not isinstance(child_id, str) or not child_id:
        raise RuntimeError("rlm.collect entry is missing rlm_child_id")
    status = payload.get("status")
    if status not in {"queued", "running", "done", "error", "cancelled"}:
        raise RuntimeError("rlm.collect entry has invalid status")
    settled = payload.get("settled")
    if not isinstance(settled, bool):
        raise RuntimeError("rlm.collect entry has invalid settled flag")

    def _optional_str(field: str) -> str | None:
        value = payload.get(field)
        if value is None:
            return None
        if not isinstance(value, str):
            raise RuntimeError(f"rlm.collect entry has invalid {field}")
        return value

    def _optional_int(field: str) -> int | None:
        value = payload.get(field)
        if value is None:
            return None
        if not isinstance(value, int) or isinstance(value, bool):
            raise RuntimeError(f"rlm.collect entry has invalid {field}")
        return value

    session_dir = _optional_str("session_dir")
    replied = payload.get("replied_since_task")
    if replied is not None and not isinstance(replied, bool):
        raise RuntimeError("rlm.collect entry has invalid replied_since_task")
    return RLMChildResult(
        rlm_child_id=child_id,
        session_name=_optional_str("session_name"),
        session_dir=Path(session_dir) if session_dir else None,
        status=status,
        settled=settled,
        answer_preview=_optional_str("answer_preview"),
        answer_text=_optional_str("answer_text"),
        error=_optional_str("error"),
        duration_ms=_optional_int("duration_ms"),
        tool_use_count=_optional_int("tool_use_count"),
        subagent_tokens=_optional_int("subagent_tokens"),
        replied_since_task=replied,
    )


async def collect(
    targets: Any = None,
    *,
    timeout_ms: int = 0,
) -> list[RLMChildResult]:
    """Collect typed results from direct RLM children.

    ``targets`` selects children: spawn handles, subagent rows, name strings,
    or a list mixing all three. ``None`` (or an empty list) selects every
    direct child that is not being deleted.

    ``timeout_ms`` bounds the wait for the selected children to settle:
    0 returns a non-blocking snapshot immediately; a positive value blocks
    only this kernel call until the runs settle or the timeout elapses —
    a timeout returns current snapshots, never an error, and the parent
    session is never steered. Completed children keep their result until
    deleted, so a later ``collect`` re-reads them without waiting.
    """
    if not isinstance(timeout_ms, int) or isinstance(timeout_ms, bool) or timeout_ms < 0:
        raise TypeError("timeout_ms must be a non-negative int")
    if targets is None:
        selectors: list[str] = []
    elif isinstance(targets, (RLMSpawnHandle, RLMSubagent, str)):
        selectors = [_collect_target_selector(targets)]
    elif isinstance(targets, (list, tuple)):
        selectors = [_collect_target_selector(target) for target in targets]
    else:
        raise TypeError(
            f"targets must be None, a target, or a list of targets, got {type(targets).__name__}"
        )
    payload = await host_request("rlm.collect", {"targets": selectors, "timeout_ms": timeout_ms})
    results = payload.get("results")
    if not isinstance(results, list):
        raise RuntimeError("rlm.collect returned an invalid results list")
    return [_child_result_from_payload(entry) for entry in results]


RLM_PROGRESS_NOTE_MAX_LENGTH = 512


async def progress_note(message: str) -> RLMProgressNoteResult:
    """Report brief in-flight progress to the parent orchestrator.

    The note (at most 512 UTF-16 code units, about one per 10 seconds) reaches the
    parent's child snapshots and roster entries without steering the parent
    or requiring an explicit reply. A throttled note returns
    ``accepted=False`` with a ``retry_after_ms`` hint instead of raising.
    """
    if not isinstance(message, str):
        raise TypeError(f"message must be str, got {type(message).__name__}")
    stripped = message.strip()
    if not stripped:
        raise ValueError("message must not be empty")
    # The host measures message.length in UTF-16 code units, so 512 astral
    # characters are 1024 units there and would fail its check after Python
    # accepted them. Measure the stripped message the same way; surrogatepass
    # counts a lone surrogate as one unit, matching the host's length.
    if len(stripped.encode("utf-16-le", "surrogatepass")) // 2 > RLM_PROGRESS_NOTE_MAX_LENGTH:
        raise ValueError(f"message must be at most {RLM_PROGRESS_NOTE_MAX_LENGTH} characters")
    payload = await host_request("rlm.progress.note", {"message": stripped})
    accepted = payload.get("accepted")
    if not isinstance(accepted, bool):
        raise RuntimeError("rlm.progress.note returned an invalid accepted flag")
    retry_after_ms = payload.get("retry_after_ms")
    if retry_after_ms is not None and (not isinstance(retry_after_ms, int) or isinstance(retry_after_ms, bool)):
        raise RuntimeError("rlm.progress.note returned an invalid retry_after_ms")
    return RLMProgressNoteResult(accepted=accepted, retry_after_ms=retry_after_ms)


async def send_user_message(
    message: str,
    attachments: list[str] | None = None,
    *,
    status: str = "normal",
) -> dict[str, Any]:
    """Send a message the user reads (brief mode's visible output channel).

    ``message`` supports markdown. ``attachments`` are file paths (absolute or
    relative to the working directory) shown alongside it. ``status`` is
    ``"normal"`` when replying to the user and ``"proactive"`` when initiating.
    Raises outside brief mode (the user turns it on with ``/brief``).
    """
    if not isinstance(message, str):
        raise TypeError(f"message must be str, got {type(message).__name__}")
    if not message.strip():
        raise ValueError("message must not be empty")
    if attachments is not None:
        if isinstance(attachments, (str, bytes)) or not all(isinstance(path, str) for path in attachments):
            raise TypeError("attachments must be a list of path strings")
        attachments = [str(path) for path in attachments]
    if status not in ("normal", "proactive"):
        raise ValueError('status must be "normal" or "proactive"')
    payload: dict[str, Any] = {"message": message, "status": status}
    if attachments:
        payload["attachments"] = attachments
    return await host_request("user_message.send", payload)


async def ask_user(questions: list[dict[str, Any]]) -> dict[str, Any]:
    """Ask the user 1-4 questions: multiple-choice or free-text (schema-driven
    clarifying questions).

    ``questions`` is a list of 1-4 question dicts; each is
    ``{"question": str, "header": str, "options": [...], "multiSelect": bool}``.
    With ``options`` (2-4 ``{"label": str, "description": str, "preview": str}``
    choices; ``description`` and ``preview`` optional, ``preview`` multiline
    shown when focused) it is a choice question, and the user also gets a
    free-text "Other" row. With ``options`` omitted (or empty) it is a
    free-text question: the user types the answer directly. Returns
    ``{"status", "answers", "message"}`` (and
    ``"annotations"``/``"response"`` when the user added them): ``status`` is
    ``"answered"`` or ``"timed_out"``. ``answers`` maps each question's text to
    the chosen label or the typed text (multi-select labels comma-joined);
    ``message`` is the human-readable summary to act on.

    Raises when no interactive user can answer (print mode / no client), in a
    subagent, or when the user dismisses the questions. Use it only when the
    user has a genuine decision (at least two distinct choices, or a
    free-text question when only they can supply the answer); otherwise
    state your approach and continue.
    """
    if isinstance(questions, dict):
        raise TypeError("questions must be a list of question dicts, not a single dict")
    if not isinstance(questions, (list, tuple)) or not all(
        isinstance(question, dict) for question in questions
    ):
        raise TypeError("questions must be a list of question dicts")
    return await host_request("user.ask", {"questions": [dict(question) for question in questions]})


async def _propose(kind: str, name: str, content: str, description: str | None, reason: str | None) -> dict[str, Any]:
    for label, value in (("name", name), ("content", content)):
        if not isinstance(value, str):
            raise TypeError(f"{label} must be str, got {type(value).__name__}")
        if not value.strip():
            raise ValueError(f"{label} must not be empty")
    payload: dict[str, Any] = {"kind": kind, "name": name, "content": content}
    if description is not None:
        payload["description"] = str(description)
    if reason is not None:
        payload["reason"] = str(reason)
    return await host_request("definition.propose", payload)


async def propose_skill(
    name: str, content: str, description: str | None = None, reason: str | None = None
) -> dict[str, Any]:
    """Propose a new or changed skill; the user reviews the whole text before it is saved.

    ``content`` is the Markdown body (or a whole SKILL.md whose frontmatter names
    ``name``). An existing skill keeps its frontmatter and gets the new body (and
    ``description``, when given); a new one needs ``description`` (when to load it).
    The text is scanned first (secrets, invisible characters and instruction
    overrides refuse it). Returns ``{"status": "saved" | "declined" | "pending",
    "message": str}``; ``pending`` means no one could answer here and the change
    waits in ``prime-agent proposals``.
    """
    return await _propose("skill", name, content, description, reason)


async def propose_rule(rule: str, reason: str | None = None) -> dict[str, Any]:
    """Propose a standing rule: one line saying what you must not do or when to ask.

    The user approves it before it is added to the rules every session loads
    (``prime-agent user-rules``). A rule cannot let you pay, delete, sign or
    agree to anything without asking. Returns ``{"status": "saved" |
    "declined" | "pending", "message": str}``.
    """
    return await _propose("rule", "standing-rules", rule, None, reason)


async def propose_teammate(
    name: str, instructions: str, description: str | None = None, reason: str | None = None
) -> dict[str, Any]:
    """Propose a new or changed teammate (an agent ``rlm.spawn(agent=name)`` runs).

    ``instructions`` is the Markdown body (or a whole definition file whose
    frontmatter names ``name``); otherwise like :func:`propose_skill`.
    """
    return await _propose("teammate", name, instructions, description, reason)



async def enter_plan_mode() -> dict[str, Any]:
    """Ask the user to enter plan mode (Claude Code's plan mode).

    In plan mode you investigate and produce a plan; file edits and other
    mutating actions are blocked until the user approves a plan (via
    ``exit_plan_mode``) or turns plan mode off. Returns
    ``{"status": "entered" | "declined" | "already_on", "message": str}``.
    Raises in print mode (no one can approve) or in a subagent.
    """
    return await host_request("plan.enter", {})


async def exit_plan_mode(plan: str) -> dict[str, Any]:
    """Present a finished ``plan`` for the user to approve (Claude Code's ExitPlanMode).

    Call this only in plan mode, once the plan is ready. The plan (markdown)
    is written to the session's plan file and shown in an approval dialog with
    three choices: approve and auto-accept edits, approve and approve edits
    manually, or keep planning (with feedback). Returns
    ``{"status": "approved" | "keep_planning", "message": str}`` (and ``mode``
    on approval, ``feedback`` when the user asked to keep planning): on
    approval plan mode turns off and you carry out the plan; otherwise revise
    the plan with the feedback and do not start the work. Raises when not in
    plan mode, in print mode, or in a subagent.
    """
    if not isinstance(plan, str):
        raise TypeError(f"plan must be str, got {type(plan).__name__}")
    if not plan.strip():
        raise ValueError("plan must not be empty")
    return await host_request("plan.exit", {"plan": plan})


def _subagent_selector(target: Any) -> str:
    """Normalize a direct-child selector for interrupt/delete: spawn handle, subagent row, or id/name string."""
    if isinstance(target, (RLMSpawnHandle, RLMSubagent)):
        return target.rlm_child_id
    if isinstance(target, str):
        selector = target.strip()
        if not selector:
            raise ValueError("target must not be empty")
        return selector
    raise TypeError(f"target must be RLMSpawnHandle, RLMSubagent, or str, got {type(target).__name__}")


_INTERRUPT_OUTCOMES = frozenset({"interrupted", "idle", "terminal", "not_found"})


async def interrupt_subagent(target: str | RLMSubagent | RLMSpawnHandle) -> RLMInterruptResult:
    """Stop a direct child's current run while keeping the child.

    Only the run active at call time is aborted; the child's session, transcript,
    and descendants stay, and a later ``agent_message.send`` starts a new turn.
    The outcome is ``interrupted`` (a run was aborted), ``idle`` (nothing was
    running), ``terminal`` (the child already ended in error), or ``not_found``
    (no direct child matches; ``subagent`` is then ``None``). ``target`` selects
    the child like ``delete_subagent()``.
    """
    payload = await host_request("rlm.interrupt_subagent", {"target": _subagent_selector(target)})
    outcome = payload.get("outcome")
    if outcome not in _INTERRUPT_OUTCOMES:
        raise RuntimeError("rlm.interrupt_subagent returned an invalid outcome")
    raw_subagent = payload.get("subagent")
    subagent = None if raw_subagent is None else _subagent_from_payload(raw_subagent, "rlm.interrupt_subagent")
    if (outcome == "not_found") != (subagent is None):
        raise RuntimeError("rlm.interrupt_subagent returned an inconsistent subagent")
    return RLMInterruptResult(subagent=subagent, outcome=outcome)


async def delete_subagent(target: str | RLMSubagent | RLMSpawnHandle) -> RLMSubagent:
    """Delete one running or retained direct child from the current parent session.

    ``target`` selects the child: the spawn handle returned by ``rlm.spawn``, a
    subagent row from ``list_subagents()``, or a child id/session name string.
    """
    payload = await host_request("rlm.delete_subagent", {"target": _subagent_selector(target)})
    return _subagent_from_payload(payload.get("subagent"), "rlm.delete_subagent")


async def rename(new_name: str, *, session_id: str | RLMSpawnHandle | RLMSubagent | None = None) -> str:
    """Rename this session or one of its direct children.

    Omitting ``session_id`` renames the current session. A spawn handle, a
    ``list_subagents()`` row, or a session id string renames a direct child;
    child names are rejected. Names follow spawn rules, must be unique among
    siblings, and the renamed session sees a transcript notice.
    """
    if not isinstance(new_name, str):
        raise TypeError(f"new_name must be str, got {type(new_name).__name__}")
    payload: dict[str, Any] = {"name": new_name}
    if session_id is not None:
        payload["session_id"] = _collect_target_selector(session_id, "session_id")
    reply = await host_request("rlm.rename", payload)
    name = reply.get("name")
    if not isinstance(name, str):
        raise RuntimeError("rlm.rename returned an invalid name")
    return name


# ---------------------------------------------------------------------------
# Digest inbox (the swarm digest lane, default off)
# ---------------------------------------------------------------------------


async def messaging_stats() -> dict[str, Any]:
    """Read this session's swarm messaging counters.

    Instrumentation only: arrivals, agent-triggered model steps vs. all
    model steps, estimated agent-message context share, and send attempts.
    Never changes delivery behavior.
    """
    return await host_request("rlm.messaging_stats")


async def inbox_list() -> dict[str, Any]:
    """List this session's digest inbox entries (ids, senders, read state, previews).

    Entries appear only when the digest lane is enabled for this session; the
    default is push delivery, where agent messages arrive directly.
    """
    return await host_request("rlm.inbox.list")


async def inbox_read(ids: list[str] | None = None) -> dict[str, Any]:
    """Read digest inbox entries and mark them read.

    Reads every unread entry when ``ids`` is None; otherwise only the entries
    with the given ids (unknown ids are ignored). Returns the entries and the
    remaining unread count.
    """
    return await host_request("rlm.inbox.read", {} if ids is None else {"ids": ids})


async def inbox_configure(mode: str) -> dict[str, Any]:
    """Pin this session's agent-message delivery lane.

    mode:
      - "auto": the daemon-side controller decides (default).
      - "push": always deliver agent messages directly (never digest).
      - "digest": always store non-parent messages in the inbox.
    """
    if mode not in ("auto", "push", "digest"):
        raise ValueError('mode must be "auto", "push", or "digest"')
    return await host_request("rlm.inbox.configure", {"mode": mode})


class _RLMInbox:
    """The digest inbox for agent messages (digest lane, default off)."""

    async def list(self) -> dict[str, Any]:
        return await inbox_list()

    async def read(self, ids: list[str] | None = None) -> dict[str, Any]:
        return await inbox_read(ids)

    async def configure(self, mode: str) -> dict[str, Any]:
        return await inbox_configure(mode)


# ---------------------------------------------------------------------------
# Quiet watches (child activity as message-index ranges, job output as
# byte ranges; never content)
# ---------------------------------------------------------------------------


_JOB_WATCHES: dict[int, dict[str, Any]] = {}


async def _job_watch_loop(handle: Any, interval: float, baseline: int) -> None:
    pid = int(getattr(handle, "pid"))
    command = str(getattr(handle, "command", "") or "")
    try:
        # Byte offsets over the job's stream (not the rendered buffer — it
        # trims past the caps), read through the non-consuming accessors: a
        # watching agent must not mark the job's result consumed or suppress
        # its `bash.completed` notice. The baseline comes from the caller so
        # output produced between registration and the task's first run
        # still reports its range instead of silently becoming the baseline.
        last = baseline
        while pid in _JOB_WATCHES:
            await asyncio.sleep(interval)
            if pid not in _JOB_WATCHES:
                break
            current = handle.peek_output_bytes()
            if current > last:
                await host_request(
                    "bash.progress",
                    {"pid": pid, "command": command, "fromBytes": last, "toBytes": current},
                )
                last = current
            if not handle.running:
                # The stdout pump may still be copying the process's final
                # bytes (`running` flips at reap, before the pump drains), so
                # the watcher drains briefly: the job's final output range
                # still reports instead of vanishing with the loop's exit.
                stable = 0
                drain_deadline = time.monotonic() + 1.0
                while time.monotonic() < drain_deadline and stable < 2:
                    await asyncio.sleep(0.05)
                    current = handle.peek_output_bytes()
                    if current > last:
                        await host_request(
                            "bash.progress",
                            {
                                "pid": pid,
                                "command": command,
                                "fromBytes": last,
                                "toBytes": current,
                            },
                        )
                        last = current
                        stable = 0
                    else:
                        stable += 1
                break
    except asyncio.CancelledError:
        raise
    except Exception:
        # A dead bridge or a reaped job just ends the watch; the handle stays usable.
        pass
    finally:
        # The watch always ends with the job: the entry leaves the table
        # so `job_list` reports only live watches and a re-registration on
        # the same pid starts a fresh poller. The pop only fires when this
        # task still owns the entry — a cancelled task's finally must not
        # undo a replacement registration that reused the pid.
        entry = _JOB_WATCHES.get(pid)
        if entry is not None and entry["task"] is asyncio.current_task():
            _JOB_WATCHES.pop(pid, None)


async def watch_job(handle: Any, interval_seconds: float = 5.0) -> dict[str, Any]:
    """Watch an async bash job's output growth.

    Emits quiet byte-range progress notices (``[watch-job pid:N] output +K
    bytes (a..b)``) every ``interval_seconds`` while the job runs; the notice
    pipeline lands them in the digest inbox when that lane is on. Cancel with
    ``rlm.watch.job_cancel(pid)``.
    """
    pid = getattr(handle, "pid", None)
    if not isinstance(pid, int):
        raise TypeError("rlm.watch.job requires a bash handle returned by bash()")
    if interval_seconds <= 0 or not math.isfinite(interval_seconds):
        raise ValueError("interval_seconds must be a positive finite number")
    if pid in _JOB_WATCHES:
        return {"pid": pid, "watching": True, "already_watched": True}
    # The baseline is captured at registration (not inside the scheduled
    # task): bytes produced before the first poll still report their range.
    baseline = handle.peek_output_bytes()
    task = asyncio.get_running_loop().create_task(
        _job_watch_loop(handle, float(interval_seconds), baseline)
    )
    _JOB_WATCHES[pid] = {"task": task, "interval": float(interval_seconds)}
    return {"pid": pid, "watching": True}


def watch_job_list() -> list[dict[str, Any]]:
    return [{"pid": pid, "interval": entry["interval"]} for pid, entry in sorted(_JOB_WATCHES.items())]


def watch_job_cancel(pid: int) -> bool:
    entry = _JOB_WATCHES.pop(pid, None)
    if entry is None:
        return False
    entry["task"].cancel()
    return True


async def watch_agent(target: str) -> dict[str, Any]:
    """Watch a direct child's activity: quiet notices with message-index ranges.

    Registering again re-baselines; cancel with ``rlm.watch.agent_cancel(id)``.
    """
    if not isinstance(target, str) or not target.strip():
        raise ValueError("target must be a non-empty child name or id")
    return await host_request("rlm.watch.agent", {"target": target.strip()})


async def watch_agent_list() -> dict[str, Any]:
    return await host_request("rlm.watch.agent_list")


async def watch_agent_cancel(watch_id: str) -> dict[str, Any]:
    if not isinstance(watch_id, str) or not watch_id.strip():
        raise ValueError("watch_id must be a non-empty watch id")
    return await host_request("rlm.watch.agent_cancel", {"id": watch_id.strip()})


def _path_watch_from_payload(payload: Any, operation: str) -> RLMPathWatch:
    if not isinstance(payload, dict):
        raise RuntimeError(f"{operation} returned an invalid watch payload")
    watch_id = payload.get("watch_id")
    path = payload.get("path")
    recursive = payload.get("recursive")
    status = payload.get("status")
    if not isinstance(watch_id, str) or not watch_id:
        raise RuntimeError(f"{operation} payload is missing watch_id")
    if not isinstance(path, str) or not path:
        raise RuntimeError(f"{operation} payload is missing path")
    if not isinstance(recursive, bool):
        raise RuntimeError(f"{operation} payload has invalid recursive flag")
    if status not in {"active", "completed", "failed"}:
        raise RuntimeError(f"{operation} payload has invalid status")
    created_at = payload.get("created_at")
    if created_at is not None and not isinstance(created_at, str):
        raise RuntimeError(f"{operation} payload has invalid created_at")
    error = payload.get("error")
    if error is not None and not isinstance(error, str):
        raise RuntimeError(f"{operation} payload has invalid error")
    return RLMPathWatch(
        watch_id=watch_id,
        path=path,
        recursive=recursive,
        status=status,
        created_at=created_at,
        error=error,
    )


async def watch_path(path: str, *, recursive: bool = False) -> RLMPathWatch:
    """Subscribe to changes on an existing file or directory.

    The current session owns the subscription: it survives kernel restarts and
    is released when the session ends. Change batches are debounced by the
    host and delivered as quiet ``[watch-path ...]`` notices; removal or a
    watcher failure arrives as ``[watch-path-failed ...]`` and stops the
    watch. ``path`` resolves against the session working directory when
    relative.
    """
    if not isinstance(path, str):
        raise TypeError(f"path must be str, got {type(path).__name__}")
    if not isinstance(recursive, bool):
        raise TypeError(f"recursive must be bool, got {type(recursive).__name__}")
    payload = await host_request("rlm.watch.path", {"path": path, "recursive": recursive})
    return _path_watch_from_payload(payload.get("watch"), "rlm.watch.path")


async def watch_path_list() -> list[RLMPathWatch]:
    """List this session's path watches, finished ones included."""
    payload = await host_request("rlm.watch.path_list")
    watches = payload.get("watches")
    if not isinstance(watches, list):
        raise RuntimeError("rlm.watch.path_list returned an invalid watches list")
    return [_path_watch_from_payload(entry, "rlm.watch.path_list") for entry in watches]


async def watch_path_get(watch_id: str) -> RLMPathWatch:
    """Read one of this session's path watches by id."""
    if not isinstance(watch_id, str):
        raise TypeError(f"watch_id must be str, got {type(watch_id).__name__}")
    payload = await host_request("rlm.watch.path_get", {"watch_id": watch_id})
    return _path_watch_from_payload(payload.get("watch"), "rlm.watch.path_get")


async def watch_path_cancel(watch_id: str) -> RLMPathWatch:
    """Stop one of this session's path watches; published notices stay readable."""
    if not isinstance(watch_id, str):
        raise TypeError(f"watch_id must be str, got {type(watch_id).__name__}")
    payload = await host_request("rlm.watch.path_cancel", {"watch_id": watch_id})
    return _path_watch_from_payload(payload.get("watch"), "rlm.watch.path_cancel")


class _RLMWatch:
    """Quiet watches: child activity as message-index ranges, job output as byte ranges."""

    async def agent(self, target: str) -> dict[str, Any]:
        return await watch_agent(target)

    async def agent_list(self) -> dict[str, Any]:
        return await watch_agent_list()

    async def agent_cancel(self, watch_id: str) -> dict[str, Any]:
        return await watch_agent_cancel(watch_id)

    async def job(self, handle: Any, interval_seconds: float = 5.0) -> dict[str, Any]:
        return await watch_job(handle, interval_seconds)

    def job_list(self) -> list[dict[str, Any]]:
        return watch_job_list()

    def job_cancel(self, pid: int) -> bool:
        return watch_job_cancel(pid)

    async def path(self, path: str, *, recursive: bool = False) -> RLMPathWatch:
        return await watch_path(path, recursive=recursive)

    async def path_list(self) -> list[RLMPathWatch]:
        return await watch_path_list()

    async def path_get(self, watch_id: str) -> RLMPathWatch:
        return await watch_path_get(watch_id)

    async def path_cancel(self, watch_id: str) -> RLMPathWatch:
        return await watch_path_cancel(watch_id)


class _HarnessProxy:
    """Resolve the harness state against the current environment on every access.

    Session env vars may be applied after import, so a state bound at import
    time could freeze an env-less resolution. Resolution must never raise (a
    failure inside the kernel namespace would take down the kernel). When the
    local store is genuinely unconfigured (no session env, e.g. --no-session)
    reads see an empty view but local writes raise instructively instead of
    vanishing on kernel exit; any other resolution failure degrades to a shared
    in-memory store until local resolution starts succeeding.
    """

    _fallback: HarnessState | None = None
    _unpersisted: HarnessState | None = None

    def _resolve(self) -> HarnessState:
        try:
            return get_harness_state()
        except RuntimeError as exc:
            if "Local harness state requires" in str(exc):
                if _HarnessProxy._unpersisted is None:
                    _HarnessProxy._unpersisted = HarnessState(
                        in_memory=True,
                        local_write_error=(
                            f"{exc} This session has no persistent local harness store; "
                            "pass global_=True to persist across sessions."
                        ),
                    )
                return _HarnessProxy._unpersisted
            return self._degraded()
        except Exception:  # pragma: no cover - harness access must never raise
            return self._degraded()

    @staticmethod
    def _degraded() -> HarnessState:
        if _HarnessProxy._fallback is None:
            _HarnessProxy._fallback = HarnessState(in_memory=True)
        return _HarnessProxy._fallback

    def __getattr__(self, name: str) -> Any:
        return getattr(self._resolve(), name)

    def __dir__(self) -> list[str]:
        return sorted({*super().__dir__(), *(name for name in dir(self._resolve()) if not name.startswith("_"))})

    def __repr__(self) -> str:
        return repr(self._resolve())


_harness_state = _HarnessProxy()


class _RLMFactoryNamespace:
    """Run stored state-machine factories: rlm.factory.run/status/stop/resume,
    plus graph/watch for live monitoring.

    ``run('<spec_id>')`` validates a stored factory entry (machine form, or
    dag sugar that compiles to one), enters the entry states up to the
    spec's max_parallel, and returns immediately; the Prime Agent host's
    executor continues the run (nonblocking control loop). Runs live in
    the host with a durable record each: a kernel restart never touches a
    running workflow, and a host restart pauses an in-flight run as
    interrupted for ``resume``. Every call is async, so always await it:
    ``await rlm.factory.run('<id>')``.

    When no stored entry carries the id, ``run`` falls back to the machine
    library: the bundled seeds ship inside the runtime (the personal
    library lives under the agent dir), and the template runs directly
    without creating a harness entry:
    ``await rlm.factory.run('review-sweep')``.
    ``prime-agent factory list | import | export`` manages the library (a
    broken machine names its exact errors; a missing one lists what the
    library has).

    ``graph()`` returns the machine structure fused with live runtime state
    (``status()``'s data plus the static graph): pass a live run id for one
    run's snapshot, a stored spec id for the static structure, or nothing
    for every live run. ``watch('<run_id>', timeout)`` blocks until the
    run's state/instance shape changes or the timeout elapses (bounded),
    then returns the same snapshot with ``changed`` — an agent can stream
    progress and drive orchestration programmatically, and the emitted
    graph model renders as ASCII or genuine Mermaid from one shape.

    The factory is opt-in: while the ``factory.enabled`` setting is off (the
    default; the user turns it on with ``/factory on``), every call above
    refuses with one clean message and only ``help()`` answers, so the
    guide stays readable before opting in.

    ``help()`` returns the full embedded authoring reference and API guide
    (states, ports, guards, joins, foreach, budgets, the machine library,
    and the API with worked examples): ``rlm.factory.help()``.
    """

    async def run(self, spec_id: str, *, name: str | None = None) -> dict[str, Any]:
        return await run_factory(spec_id, name=name)

    async def status(self, run_id: str) -> dict[str, Any]:
        return await status_factory(run_id)

    async def stop(self, run_id: str) -> dict[str, Any]:
        return await stop_factory(run_id)

    async def resume(self, run_id: str) -> dict[str, Any]:
        return await resume_factory(run_id)

    async def graph(self, ref: str | None = None) -> dict[str, Any]:
        return graph_factory(ref)

    async def watch(self, run_id: str, timeout: float = 0.0) -> dict[str, Any]:
        return await watch_factory(run_id, timeout)

    def help(self) -> str:
        """Return the embedded factory authoring reference and API guide."""
        return FACTORY_HELP


# Display MIME the host collects into the cell card's transcript row: one per read.
_TRANSCRIPT_READ_MIME = "application/vnd.prime-agent.transcript-read+json"


def _message_text(message: dict[str, Any]) -> str:
    role = message["role"]
    if role in ("compactionSummary", "branchSummary"):
        return message.get("summary", "")
    if role == "bashExecution":
        return "\n".join(part for part in (message.get("command"), message.get("output")) if part)
    content = message.get("content")
    if isinstance(content, str):
        return content
    return "\n".join(block["text"] for block in content or [] if block.get("type") == "text")


def _message_timestamp(message: dict[str, Any]) -> int | None:
    value = message.get("timestamp")
    if isinstance(value, str):
        # Custom rows carry their row's ISO time; every other row carries epoch ms.
        return round(datetime.fromisoformat(value).timestamp() * 1000)
    return None if value is None else int(value)


def _roles(role: str | tuple[str, ...]) -> list[str]:
    return [role] if isinstance(role, str) else list(role)


class _RLMSessionNamespace:
    """A session's transcript as data: ``await rlm.session.messages()``."""

    async def messages(
        self,
        start: int = -10,
        limit: int = 10,
        *,
        role: str | tuple[str, ...] = "*",
        agent: str | RLMSpawnHandle | RLMSubagent | None = None,
    ) -> list[RLMMessage]:
        """Return ``rows[start:][:limit]`` of a session's transcript on the active branch.

        ``rows`` are the messages whose role matches ``role`` (an fnmatch glob or a
        tuple of globs), oldest first, including the messages compaction summarized
        away (each compaction appears in place as a ``compactionSummary`` message).
        ``start`` counts from the end when negative. Each message's ``index`` is its
        position in ``rows``. ``agent`` reads a nuclear-family member's transcript
        instead of this session's: a name, child id, session id, spawn handle, or
        ``list_subagents()`` row.
        """
        if limit < 0:
            raise ValueError("limit must not be negative")
        roles = _roles(role)
        reply = await _read_transcript(start, limit, roles, agent)
        messages = [
            RLMMessage(
                index=row["index"],
                id=row["id"],
                role=row["message"]["role"],
                text=_message_text(row["message"]),
                timestamp=_message_timestamp(row["message"]),
                raw=row["message"],
            )
            for row in reply["messages"]
        ]
        first = messages[0].index if messages else None
        read = {"returned": len(messages), "first": first, "total": reply["total"], "roles": roles}
        if agent is not None:
            read["agent"] = reply["agent"]
        emit({_TRANSCRIPT_READ_MIME: read})
        return messages

    async def count(
        self,
        role: str | tuple[str, ...] = "*",
        *,
        agent: str | RLMSpawnHandle | RLMSubagent | None = None,
    ) -> int:
        """Return how many messages of the transcript match ``role`` (``agent`` as in ``messages``)."""
        reply = await _read_transcript(0, 0, _roles(role), agent)
        return reply["total"]


async def _read_transcript(
    start: int, limit: int, roles: list[str], agent: str | RLMSpawnHandle | RLMSubagent | None
) -> dict[str, Any]:
    request = {"start": start, "limit": limit, "roles": roles}
    if agent is None:
        return await host_request("rlm.session.messages", request)
    target = _collect_target_selector(agent, "agent")
    return await host_request("agent_observe.session_messages", {**request, "target": target})


class _RLMNamespace:
    harness = _harness_state
    lsp = lsp
    toolforge = toolforge
    session = _RLMSessionNamespace()
    get_harness_state = staticmethod(get_harness_state)
    persistent_shells = staticmethod(persistent_shells)

    async def spawn(
        self,
        prompt: str,
        *,
        name: str,
        model: str | None = None,
        thinking: str | None = None,
        cwd: str | None = None,
        target: str | None = None,
        agent: str | None = None,
        isolation: str | None = None,
    ) -> RLMSpawnHandle:
        return await spawn(
            prompt,
            name=name,
            model=model,
            thinking=thinking,
            cwd=cwd,
            target=target,
            agent=agent,
            isolation=isolation,
        )

    async def create_session(
        self,
        prompt: str,
        name: str | None = None,
        model: str | None = None,
        thinking: str | None = None,
        cwd: str | None = None,
    ) -> RLMCreateSessionHandle:
        return await create_session(prompt, name=name, model=model, thinking=thinking, cwd=cwd)

    async def find_models(self, query: str = "", limit: int = 8) -> list[RLMModel]:
        return await find_models(query, limit)

    async def list_subagents(self) -> list[RLMSubagent]:
        return await list_subagents()

    async def list_agents(self) -> list[RLMAgent]:
        return await list_agents()

    async def send_message(self, to: Any, message: str) -> dict[str, Any]:
        return await send_message(to, message)

    async def progress_note(self, message: str) -> RLMProgressNoteResult:
        return await progress_note(message)

    async def send_user_message(
        self,
        message: str,
        attachments: list[str] | None = None,
        *,
        status: str = "normal",
    ) -> dict[str, Any]:
        return await send_user_message(message, attachments, status=status)

    async def ask_user(self, questions: list[dict[str, Any]]) -> dict[str, Any]:
        return await ask_user(questions)

    async def propose_skill(
        self, name: str, content: str, description: str | None = None, reason: str | None = None
    ) -> dict[str, Any]:
        return await propose_skill(name, content, description, reason)

    async def propose_teammate(
        self, name: str, instructions: str, description: str | None = None, reason: str | None = None
    ) -> dict[str, Any]:
        return await propose_teammate(name, instructions, description, reason)

    async def propose_rule(self, rule: str, reason: str | None = None) -> dict[str, Any]:
        return await propose_rule(rule, reason)

    async def enter_plan_mode(self) -> dict[str, Any]:
        return await enter_plan_mode()

    async def exit_plan_mode(self, plan: str) -> dict[str, Any]:
        return await exit_plan_mode(plan)

    async def interrupt_subagent(self, target: str | RLMSubagent | RLMSpawnHandle) -> RLMInterruptResult:
        return await interrupt_subagent(target)

    async def delete_subagent(self, target: str | RLMSubagent | RLMSpawnHandle) -> RLMSubagent:
        return await delete_subagent(target)

    async def rename(
        self,
        new_name: str,
        *,
        session_id: str | RLMSpawnHandle | RLMSubagent | None = None,
    ) -> str:
        return await rename(new_name, session_id=session_id)

    async def collect(self, targets: Any = None, *, timeout_ms: int = 0) -> list[RLMChildResult]:
        return await collect(targets, timeout_ms=timeout_ms)

    async def messaging_stats(self) -> dict[str, Any]:
        return await messaging_stats()

    @property
    def inbox(self) -> _RLMInbox:
        return _RLMInbox()

    @property
    def watch(self) -> _RLMWatch:
        return _RLMWatch()

    async def monitor(
        self,
        source: str | BashHandle | None = None,
        *,
        url: str | None = None,
        description: str | None = None,
        pattern: str | None = None,
        timeout_seconds: float = 300.0,
        persistent: bool = False,
    ) -> dict[str, Any]:
        return await monitor(
            source,
            url=url,
            description=description,
            pattern=pattern,
            timeout_seconds=timeout_seconds,
            persistent=persistent,
        )

    def monitor_list(self) -> list[dict[str, Any]]:
        return monitor_list()

    def monitor_stop(self, monitor_id: str) -> bool:
        return monitor_stop(monitor_id)

    async def web_search(
        self,
        query: str,
        allowed_domains: list[str] | None = None,
        blocked_domains: list[str] | None = None,
    ) -> WebSearchResult:
        return await web_search(query, allowed_domains, blocked_domains)

    async def web_fetch(self, url: str, prompt: str | None = None, *, offset: int = 0) -> WebFetchResult:
        return await web_fetch(url, prompt, offset=offset)

    async def load_skill(self, name: str, args: str = "") -> str:
        return await load_skill(name, args)

    async def enter_worktree(self, name: str | None = None, *, path: str | None = None) -> dict[str, Any]:
        return await enter_worktree(name, path=path)

    async def exit_worktree(self, action: str, *, discard_changes: bool = False) -> dict[str, Any]:
        return await exit_worktree(action, discard_changes=discard_changes)

    cron = cron
    memory = memory
    models = models
    rules = rules

    async def schedule_wakeup(
        self,
        delay_seconds: float | None = None,
        prompt: str | None = None,
        reason: str | None = None,
        *,
        noop: bool | None = None,
        stop: bool = False,
    ) -> dict[str, Any]:
        return await schedule_wakeup(delay_seconds, prompt, reason, noop=noop, stop=stop)

    async def end_turn(self) -> dict[str, Any]:
        return await end_turn()

    factory = _RLMFactoryNamespace()

    def __call__(self, *args: Any, **kwargs: Any) -> Any:
        raise TypeError(_NOT_CALLABLE_MESSAGE)

    # AttributeError keeps hasattr() semantics intact while still naming the replacement.
    def __getattr__(self, name: str) -> Any:
        if name == "run":
            raise AttributeError(_RENAMED_RUN_MESSAGE)
        raise AttributeError(f"'rlm' object has no attribute {name!r}")


rlm = _RLMNamespace()
harness = _harness_state
factory = rlm.factory


class _NotCallableModule(types.ModuleType):
    def __call__(self, *args: Any, **kwargs: Any) -> Any:
        raise TypeError(_NOT_CALLABLE_MESSAGE)


sys.modules[__name__].__class__ = _NotCallableModule

__all__ = [
    "FORK_AGENT",
    "BashHandle",
    "BashResult",
    "HarnessEntry",
    "HarnessScope",
    "HarnessState",
    "McpIntegration",
    "McpToolError",
    "MemoryError",
    "ModelsError",
    "NotEnabled",
    "PersistentShellHandle",
    "RLMAgent",
    "RLMCreateSessionHandle",
    "RLMInterruptResult",
    "RLMMessage",
    "RLMModel",
    "RLMPathWatch",
    "RLMProgressNoteResult",
    "RLMSpawnHandle",
    "RLMSubagent",
    "RLMSubagentActivity",
    "RulesError",
    "create_session",
    "cron",
    "RefinementEvent",
    "ToolforgeRejected",
    "ToolforgeSkill",
    "WebFetchResult",
    "WebSearchHit",
    "WebSearchResult",
    "active_bash_commands",
    "ask_user",
    "propose_rule",
    "propose_skill",
    "propose_teammate",
    "bash",
    "persistent_shells",
    "delete_subagent",
    "emit",
    "end_turn",
    "enter_plan_mode",
    "enter_worktree",
    "exit_plan_mode",
    "exit_worktree",
    "find_models",
    "get_harness_state",
    "harness",
    "host_request",
    "inbox_configure",
    "inbox_list",
    "inbox_read",
    "interrupt_subagent",
    "list_agents",
    "list_subagents",
    "load_skill",
    "lsp",
    "messaging_stats",
    "models",
    "monitor",
    "monitor_list",
    "monitor_stop",
    "progress_note",
    "rename",
    "rlm",
    "rules",
    "schedule_wakeup",
    "send_message",
    "send_user_message",
    "spawn",
    "toolforge",
    "trace",
    "watch_agent",
    "watch_agent_cancel",
    "watch_agent_list",
    "watch_job",
    "watch_job_cancel",
    "watch_job_list",
    "watch_path",
    "watch_path_cancel",
    "watch_path_get",
    "watch_path_list",
    "web_fetch",
    "web_search",
    "workflow",
]

# Lazily re-export the MCP base class. Kept lazy so `import rlm` never requires
# the optional `mcp` SDK — only integration packages that subclass it do.
_LAZY_MCP = {"McpIntegration", "McpToolError", "NotEnabled"}
_LAZY_MODULES = {"workflow"}


def __getattr__(name: str) -> Any:  # noqa: D401 - module-level lazy attr hook
    if name in _LAZY_MODULES:
        import importlib
        return importlib.import_module(f"{__name__}.{name}")
    if name in _LAZY_MCP:
        from . import mcp_base

        return getattr(mcp_base, name)
    return getattr(rlm, name)
