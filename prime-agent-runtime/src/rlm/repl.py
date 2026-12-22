"""Minimal CPython REPL runtime speaking newline-delimited JSON over stdio.

Entry point: ``python -m rlm.repl``. The protocol is documented in repl.md
next to this file. Cells execute with top-level await in one persistent
``__main__`` namespace on a single asyncio event loop.
"""

from __future__ import annotations

import ast
import asyncio
import codecs
import contextlib
import contextvars
import ctypes
import difflib
import errno
import functools
import importlib
import inspect
import io
import json
import linecache
import os
import pickle
import re
import platform
import select
import signal
import stat
import sys
import tempfile
import threading
import time
import traceback
import types
import uuid
from collections.abc import Awaitable, Callable, Iterator, Mapping
from typing import Any

from . import cell_precheck, file_access, plan_guard, trace
from .bash import _kill_live_handles

PROTOCOL_VERSION = 6

DEFAULT_SNAPSHOT_MAX_BYTES = 256 * 1024 * 1024
DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES = 16 * 1024 * 1024

# Plain ASCII, never a pickle start: _restore_state sniffs it to tell v2 framed
# payloads from legacy (single dill-pickled dict) ones.
_SNAPSHOT_MAGIC = b"PRIME-AGENT-KERNEL-SNAPSHOT-V2\n"

# Stream writes must fit one protocol frame: the host buffers whole lines
# before its per-execution truncation, and raw fd writes already arrive as
# 64 KiB pump chunks.
_STREAM_FRAME_TEXT_CAP = 64 * 1024
# The host truncates results at a smaller per-execution maxChars, so this only
# bounds a pathological repr or exception text in transit.
_RESULT_TEXT_CAP = 1_048_576
_RESULT_TRUNCATION_MARKER = f"\n[... result truncated at {_RESULT_TEXT_CAP} characters ...]"
# Oversized display and host_request payloads fail the cell instead of wedging host memory.
_PAYLOAD_CAP = 16 * 1024 * 1024

# Names the session bootstrap re-creates on every start; never snapshotted.
_ALWAYS_SKIP = {"rlm", "mcp", "bash", "asyncio", "In", "Out", "get_ipython", "exit", "quit", "open"}
# The bootstrap's own helpers in the user namespace (`_prime_agent_os`, `_PRIME_AGENT_SKILL_IMPORT_ERRORS`,
# `_PrimeAgentCallableSkillModule`, ...; pa-core `kernel/bootstrap/runtime_code.rs`). With `_`, the
# last cell result this runtime binds, they are the only `_`-prefixed names that are not user state.
_RUNTIME_PRIVATE_PREFIXES = ("_prime_agent_", "_PRIME_AGENT_", "_PrimeAgent")


def _is_snapshot_excluded(name: Any) -> bool:
    """Whether a top-level name stays out of snapshots, restore backfill and `list_names`:
    non-string keys, dunders, the names the bootstrap re-creates, and the runtime's own private
    names. Any other `_`-prefixed name (`import json as _j`) is user state and persists."""
    if not isinstance(name, str):
        return True
    return (
        (len(name) > 4 and name.startswith("__") and name.endswith("__"))
        or name == "_"
        or name in _ALWAYS_SKIP
        or name.startswith(_RUNTIME_PRIVATE_PREFIXES)
    )
# A snapshot is a file that outlives the session (upstream #2174): it never
# persists a secret-looking name, a value carrying a credential, or a copy of
# the environment. Names are split into lowercase words (snake_case and
# camelCase) so `n_tokens` or `authors` stay while `access_token` does not.
_SECRET_NAME_WORDS = frozenset(
    {
        "secret", "secrets", "token", "password", "passwd", "pwd", "passphrase",
        "credential", "credentials", "apikey", "auth", "bearer", "cookie", "cookies",
    }
)
_SECRET_NAME_PAIRS = frozenset({("api", "key"), ("private", "key"), ("access", "key"), ("secret", "key")})
# Well-known credential shapes, matched on the serialized bytes (dill stores
# strings as UTF-8, so nested values are covered too).
_SECRET_VALUE_RE = re.compile(
    rb"sk-[A-Za-z0-9_-]{16,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}"
    rb"|xox[abprs]-[A-Za-z0-9-]{10,}|AKIA[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{35}|hf_[A-Za-z0-9]{30,}"
    rb"|-----BEGIN [A-Z ]*PRIVATE KEY-----|eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\."
)
# Values shorter than this in secret-named env vars are not scanned for (too
# likely to collide with ordinary data).
_MIN_ENV_SECRET_LEN = 8


def _name_words(name: str) -> list[str]:
    spaced = re.sub(r"([a-z0-9])([A-Z])", r"\1_\2", name)
    return [word for word in re.split(r"[^A-Za-z0-9]+", spaced.lower()) if word]


def _is_secret_name(name: str) -> bool:
    words = _name_words(name)
    return any(word in _SECRET_NAME_WORDS for word in words) or any(
        pair in _SECRET_NAME_PAIRS for pair in zip(words, words[1:])
    )


def _live_env_secrets() -> list[bytes]:
    """Values of secret-named environment variables, as they would appear serialized.

    A value that is an existing absolute path is a location, not a credential: `PWD` (its name
    holds the word `pwd`) and `SSH_AUTH_SOCK` would otherwise make every variable holding a path
    under the home directory look like a leak, and a restart would lose all of them.
    """
    return [
        value.encode("utf-8", "surrogateescape")
        for key, value in os.environ.items()
        if len(value) >= _MIN_ENV_SECRET_LEN
        and _is_secret_name(key)
        and not (os.path.isabs(value) and os.path.exists(value))
    ]


def _is_environment_copy(value: Any) -> bool:
    """`os.environ` itself, or a mapping holding most of the live environment."""
    if isinstance(value, os._Environ):
        return True
    if not isinstance(value, dict) or len(os.environ) < 5:
        return False
    try:
        shared = sum(1 for key, item in os.environ.items() if value.get(key, None) == item)
    except Exception:  # noqa: BLE001 - an exotic dict subclass is simply not an env copy
        return False
    return shared * 2 >= len(os.environ)


def _secret_skip_reason(name: str, value: Any, blob: bytes | None, env_secrets: list[bytes]) -> str | None:
    """Why `name` must not be persisted, or None. `blob` None checks the name and value shape only."""
    if _is_secret_name(name):
        return "secret-looking name; not persisted"
    if blob is None:
        return "environment copy; not persisted" if _is_environment_copy(value) else None
    if _SECRET_VALUE_RE.search(blob) or any(secret in blob for secret in env_secrets):
        return "contains a secret-looking value; not persisted"
    return None


# IPython-injected names that may appear in a snapshot payload; never restored.
_RESTORE_SKIP = {"In", "Out", "get_ipython"}
# The target of the last successful snapshot, remembered so an EOF shutdown
# (the host process died without a graceful dispose) can flush the final
# namespace before exit. `None` until this process has committed a snapshot:
# an EOF before that must not overwrite the on-disk payload with a namespace
# the host never considered durable.
_last_snapshot_target: dict[str, Any] | None = None

_protocol_fd: int = -1
# The host's stderr before _setup_fds captures fd 2: the only channel that can
# report a dropped protocol frame without feeding it back into the protocol.
_host_stderr_fd: int = -1
_write_lock = threading.Lock()
_loop: asyncio.AbstractEventLoop | None = None
_serve_task: asyncio.Task[Any] | None = None


_CELL_BASH_COMMAND_LIMIT = 32


class _CellExecution:
    def __init__(self) -> None:
        self.finished = asyncio.Event()
        self.owner: asyncio.Task[Any] | None = None
        # bash() finalizes on watcher threads; None once the cell body has ended.
        self._bash_lock = threading.Lock()
        self._bash_commands: list[dict[str, Any]] | None = []

    def record_bash_command(self, record: dict[str, Any]) -> None:
        """Keep a command that finished while the cell body still ran; later ones are dropped."""
        with self._bash_lock:
            if self._bash_commands is None:
                return
            self._bash_commands.append(record)
            if len(self._bash_commands) > _CELL_BASH_COMMAND_LIMIT:
                del self._bash_commands[0]

    def close_bash_commands(self) -> list[dict[str, Any]]:
        with self._bash_lock:
            records, self._bash_commands = self._bash_commands or [], None
        return records


# Asyncio tasks copy cell context at creation, so detached tasks retain their
# output attribution and completion barrier. Threads start with a fresh context.
_current_cell: contextvars.ContextVar[str | None] = contextvars.ContextVar("_current_cell", default=None)
# The request (execute/snapshot/restore) whose handling emitted a trace span;
# rides task context like _current_cell so late spans from a cell's background
# tasks still name the cell that started them.
_trace_request: contextvars.ContextVar[str | None] = contextvars.ContextVar("_trace_request", default=None)
_TRACED_REQUESTS = ("execute", "snapshot", "restore")
_current_cell_execution: contextvars.ContextVar[_CellExecution | None] = contextvars.ContextVar(
    "_current_cell_execution", default=None
)
# "state": the active request is a snapshot/restore, whose interrupt never leaves its own task.
_active: dict[str, Any] = {"task": None, "rid": None, "interrupted": False, "state": False, "detach": None}
# A detach frame older than this is stale (the loop was blocked past it): the
# host has already fallen back to an interrupt, so it must not move the cell.
_DETACH_FRESH_SECONDS = 2.0
# Cells moved to the background, by id: their later output is held for the
# completion notice (bounded to the last characters) instead of streaming.
_DETACHED_OUTPUT_CHARS = 4000
# The display that tells the host a piece of background work started or ended
# (`{id, pid, active}`); background commands send it too.
_BACKGROUND_ACTIVITY_MIME = "application/vnd.prime-agent.bash-activity+json"
_detached_output: dict[str, list[str]] = {}
_detached_tasks: dict[str, "asyncio.Task[None]"] = {}
# The body tasks of cells moved to the background, by id: code running in one
# still belongs to its own cell (bash() attribution, result reads).
_detached_bodies: dict[str, "asyncio.Task[Any]"] = {}
_cell_counter = 0
_pending_host: dict[str, "asyncio.Future[dict[str, Any]]"] = {}
# host_request_blocking waiters: resolved on the reader thread itself, since
# the waiting thread may be the loop thread (a synchronous call in a cell).
_blocking_host_lock = threading.Lock()
_pending_blocking_host: dict[str, "_BlockingHostReply"] = {}
# Set on the loop thread once stdin hits EOF or a shutdown request arrives; no
# host reply can arrive after that, so waiting (and future) host_request calls fail.
_host_closed = False

# In-flight dedicated-lane MCP status requests (the eager settle and the
# connections view ride this lane): the serve loop hands them off instead of
# awaiting them inline, so a hanging server bounds its own request while the
# execution queue stays free for the user's cells. Shutdown cancels the set
# before closing the MCP registry.
_mcp_status_tasks: "set[asyncio.Task[None]]" = set()

# Interrupt bookkeeping shared between the reader thread and the loop thread.
_interrupt_lock = threading.Lock()
_inflight: set[str] = set()
_pending_interrupts: dict[str, Any] = {"ids": set(), "any": False}
_sigint_target: str | None = None
_finishing_rid: str | None = None
_handoff_interrupted = False


def _send(event: dict[str, Any]) -> None:
    """Write one protocol frame; the locked single write keeps frames atomic."""
    data = (json.dumps(event, separators=(",", ":")) + "\n").encode()
    with _write_lock:
        view = memoryview(data)
        try:
            while view:
                view = view[os.write(_protocol_fd, view) :]
        except OSError as err:
            try:
                os.write(_host_stderr_fd, f"rlm.repl: dropped protocol frame: {err}\n".encode())
            except OSError:
                pass


def _check_payload(event: str, data: dict[str, Any]) -> None:
    """Fail the calling cell when a `data` payload would not fit one protocol frame.

    Strict-dumps validation: default allow_nan=True would let NaN/Infinity
    serialize as non-JSON text and tear the host's protocol framing (a
    non-serializable value raises TypeError here before any bytes are
    written, so NaN is the only corruption vector). The encoded length
    enforces the frame cap; _send re-serializes.
    """
    if len(json.dumps(data, allow_nan=False)) > _PAYLOAD_CAP:
        raise ValueError(f"{event} payload exceeds the {_PAYLOAD_CAP}-character frame cap")


def emit(data: dict[str, Any]) -> None:
    """Ship one display event carrying a dict of MIME type -> JSON payload.

    Thread-safe; the event is tagged with the cell running at call time.
    """
    if not isinstance(data, dict) or not data or not all(isinstance(k, str) for k in data):
        raise TypeError("emit() requires a non-empty dict keyed by MIME type strings")
    _check_payload("display", data)
    _send({"event": "display", "id": _current_cell.get(), "data": data})


def is_active() -> bool:
    """True when this process serves the repl protocol (not merely imported)."""
    return _protocol_fd >= 0


def _emit_span(event: dict[str, Any]) -> None:
    """Ship one span_end trace event; ``id`` names the request it belongs to (or null)."""
    _send({"event": "trace", "id": _trace_request.get(), **event})


def current_cell_completion_context() -> tuple[asyncio.Event, asyncio.Task[Any] | None] | None:
    """Return the calling cell's completion barrier and owning execution task."""
    execution = _current_cell_execution.get()
    if execution is None:
        return None
    return execution.finished, execution.owner


def current_cell_bash_recorder() -> Callable[[dict[str, Any]], None] | None:
    """Where bash() reports a command that finishes inside the calling cell, or None outside a cell."""
    execution = _current_cell_execution.get()
    return None if execution is None else execution.record_bash_command


def is_detached_body(task: asyncio.Task[Any] | None) -> bool:
    """Whether ``task`` is the body of a cell moved to the background (any
    thread: a snapshot of the registry)."""
    return task is not None and any(body is task for body in list(_detached_bodies.values()))


def active_cell_task() -> asyncio.Task[Any] | None:
    """The cell body task executing right now, or None between cells (global
    state, not the cell contextvar — detached tasks keep stale context copies)."""
    cell = _current_cell.get()
    detached = _detached_bodies.get(cell) if cell is not None else None
    if detached is not None and not detached.done():
        # Code of a cell moved to the background: that cell is its owner.
        return detached
    with _interrupt_lock:
        task = _active["task"]
    return task if isinstance(task, asyncio.Task) and not task.done() else None


class HostRequestUnavailable(RuntimeError):
    """The host rejected a request before provider dispatch (missing capability)."""


# The host's error for a request type it registers no handler for.
UNSERVED_HOST_REQUEST = "is not available in this session"


def host_skew_message(surface: str) -> str:
    """The error for a kernel whose host does not serve `surface` that every
    current host serves: the host binary is older than this runtime."""
    return (
        f"this kernel's Prime Agent host does not serve {surface}: the prime-agent binary is older "
        "than this prime-agent-runtime (host/runtime version skew). Reinstall prime-agent so the "
        "binary and its runtime match (`cargo install --path crates/pa-cli` from the checkout, or "
        "rerun the installer)"
    )


class HostConnectionLost(RuntimeError):
    """The authenticated host channel closed after a request may have dispatched."""


class HostDrainTimeout(RuntimeError):
    """A cancelled request did not produce a terminal reply inside its drain bound."""


async def host_request(
    data: dict[str, Any], *, cancel_on_cancel: bool = False, drain_timeout_ms: int | None = None
) -> dict[str, Any]:
    """Send one typed request and await its raw reply.

    Cancellation-aware callers retain one settlement future. Their first task
    cancellation emits one exact-ID ``host_cancel`` and then keeps awaiting that
    same future. Further task cancellations are consumed while draining.
    """
    if _loop is None:
        raise HostRequestUnavailable("repl runtime is not serving")
    if _host_closed:
        raise HostRequestUnavailable("host connection closed before request admission")
    if cancel_on_cancel and (
        isinstance(drain_timeout_ms, bool)
        or not isinstance(drain_timeout_ms, int)
        or not 1 <= drain_timeout_ms <= 30_000
    ):
        raise ValueError("drain_timeout_ms must be an integer in [1, 30000]")
    _check_payload("host_request", data)
    rid = uuid.uuid4().hex
    future: asyncio.Future[dict[str, Any]] = _loop.create_future()
    _pending_host[rid] = future
    attrs: dict[str, Any] = {"host_request.rid": rid}
    request_type = data.get("type") or data.get("kind")
    if isinstance(request_type, str):
        attrs["host_request.type"] = request_type
    cancel_sent = False
    deadline: float | None = None
    try:
        with trace.start_span("kernel.host_request", **attrs) as span:
            frame: dict[str, Any] = {"event": "host_request", "id": rid, "data": data}
            # The frame carries this client span so the host's server span becomes its child.
            frame["traceparent"] = trace.format_traceparent(span.ctx)
            _send(frame)
            while True:
                try:
                    if deadline is None:
                        return await asyncio.shield(future)
                    remaining = deadline - _loop.time()
                    if remaining <= 0:
                        raise HostDrainTimeout("host request drain timed out")
                    done, _ = await asyncio.wait({future}, timeout=remaining)
                    if future in done:
                        return future.result()
                    raise HostDrainTimeout("host request drain timed out")
                except asyncio.CancelledError:
                    if not cancel_on_cancel:
                        raise
                    # The host terminal may already have linearized even though
                    # this task's shield wake-up has not run yet. Terminal wins
                    # without emitting a late, spurious cancellation frame.
                    if future.done():
                        return future.result()
                    # asyncio cancellation belongs to this waiter, never to the
                    # settlement future protected above. Consume repeat cancels.
                    task = asyncio.current_task()
                    if task is not None:
                        task.uncancel()
                    if not cancel_sent:
                        cancel_sent = True
                        deadline = _loop.time() + drain_timeout_ms / 1000
                        _send({"event": "host_cancel", "id": rid})
    finally:
        _pending_host.pop(rid, None)


class _BlockingHostReply:
    """One synchronous host request's settlement slot."""

    def __init__(self) -> None:
        self.done: threading.Event = threading.Event()
        self.data: dict[str, object] | None = None
        self.error: BaseException | None = None


def host_request_blocking(
    request: Mapping[str, object],
    *,
    timeout_s: float | None = None,
    cancel_on_interrupt: bool = False,
    drain_timeout_s: float = 10.0,
) -> dict[str, object]:
    """Send one typed request and block the calling thread until its reply.

    For synchronous runtime APIs called from a cell (``rlm.harness``, the
    factory spec validator and executor client): the reply is delivered on
    the reader thread, so the wait needs no event loop turn. An interrupt
    (``KeyboardInterrupt``) ends the wait; the host's late reply is then
    dropped like any reply for an unknown id. ``timeout_s`` bounds the wait
    for callers whose host work is always quick (``HostDrainTimeout``).

    With ``cancel_on_interrupt`` the interrupt instead sends one exact-ID
    ``host_cancel``, waits (up to ``drain_timeout_s``, consuming repeat
    interrupts) for the handler's terminal reply, and re-raises with that
    reply (or None) as the exception's ``host_reply``.
    """
    if _loop is None:
        raise HostRequestUnavailable("repl runtime is not serving")
    if _host_closed:
        raise HostRequestUnavailable("host connection closed before request admission")
    data = dict(request)
    _check_payload("host_request", data)
    rid = uuid.uuid4().hex
    slot = _BlockingHostReply()
    with _blocking_host_lock:
        _pending_blocking_host[rid] = slot
    if _host_closed:
        # Teardown raced the registration above: its fail pass may have
        # missed this waiter, and no reply can arrive.
        with _blocking_host_lock:
            _ = _pending_blocking_host.pop(rid, None)
        raise HostRequestUnavailable("host connection closed before request admission")
    attrs: dict[str, str] = {"host_request.rid": rid}
    request_type = data.get("type") or data.get("kind")
    if isinstance(request_type, str):
        attrs["host_request.type"] = request_type
    try:
        with trace.start_span("kernel.host_request", **attrs) as span:
            frame: dict[str, object] = {"event": "host_request", "id": rid, "data": data}
            frame["traceparent"] = trace.format_traceparent(span.ctx)
            _send(frame)
            try:
                answered = slot.done.wait(timeout_s)
            except KeyboardInterrupt as interrupt:
                if not cancel_on_interrupt:
                    raise
                _send({"event": "host_cancel", "id": rid})
                deadline = time.monotonic() + drain_timeout_s
                while not slot.done.is_set() and (remaining := deadline - time.monotonic()) > 0:
                    try:
                        _ = slot.done.wait(remaining)
                    except KeyboardInterrupt:
                        continue
                interrupt.host_reply = slot.data  # pyright: ignore[reportAttributeAccessIssue]
                raise
            if not answered:
                raise HostDrainTimeout(f"blocking host request did not answer within {timeout_s:g}s")
            if slot.error is not None:
                raise slot.error
            if slot.data is None:
                raise HostConnectionLost("host connection closed; host_request cannot be answered")
            return slot.data
    finally:
        with _blocking_host_lock:
            _ = _pending_blocking_host.pop(rid, None)


def _fail_blocking_host_requests() -> None:
    """Reader-thread half of teardown for synchronous waiters: the waiting
    thread may be the loop thread, which cannot run the loop-side teardown."""
    with _blocking_host_lock:
        waiters = list(_pending_blocking_host.values())
    for slot in waiters:
        if not slot.done.is_set():
            slot.error = HostConnectionLost("host connection closed; host_request cannot be answered")
            slot.done.set()


def _fail_pending_host_requests() -> None:
    """Loop-thread half of teardown: no host reply can arrive anymore, so every
    awaiting cell must unblock or the queued shutdown would never be served."""
    global _host_closed
    _host_closed = True
    _fail_blocking_host_requests()
    for future in _pending_host.values():
        if not future.done():
            future.set_exception(HostConnectionLost("host connection closed; host_request cannot be answered"))


def _resolve_host_reply(rid: str, data: dict[str, Any]) -> None:
    """Reader-thread half of the host bridge; late/unknown replies are dropped."""
    assert _loop is not None
    with _blocking_host_lock:
        slot = _pending_blocking_host.get(rid)
    if slot is not None:
        slot.data = data
        slot.done.set()
        return

    def deliver() -> None:
        future = _pending_host.get(rid)
        if future is not None and not future.done():
            future.set_result(data)

    _loop.call_soon_threadsafe(deliver)


_DRAIN_HEAD = b"\xff<drain:"
_DRAIN_TOKEN_LEN = len(_DRAIN_HEAD) + 32 + 2
_HEX_DIGITS = frozenset(b"0123456789abcdef")


def _drain_token_prefix(segment: bytes) -> bool:
    """True when ``segment`` (shorter than a token) could be the start of one."""
    head = min(len(segment), len(_DRAIN_HEAD))
    if segment[:head] != _DRAIN_HEAD[:head]:
        return False
    body = segment[len(_DRAIN_HEAD) :]
    return all(c in _HEX_DIGITS for c in body[:32]) and body[32:] in (b"", b">")


def _is_drain_token(segment: bytes) -> bool:
    return len(segment) == _DRAIN_TOKEN_LEN and _drain_token_prefix(segment[:-1]) and segment[-2:] == b">\xff"


def _strip_drain_tokens(data: bytes) -> tuple[bytes, bytes]:
    """Split ``data`` into (bytes free of drain tokens, tail held back as a possible token start)."""
    out = bytearray()
    i = 0
    while True:
        j = data.find(b"\xff", i)
        if j == -1:
            out += data[i:]
            return bytes(out), b""
        out += data[i:j]
        segment = data[j : j + _DRAIN_TOKEN_LEN]
        if _is_drain_token(segment):
            i = j + _DRAIN_TOKEN_LEN
            continue
        if len(segment) < _DRAIN_TOKEN_LEN and _drain_token_prefix(segment):
            return bytes(out), segment
        out.append(0xFF)
        i = j + 1


def _write_best_effort(fd: int, data: bytes) -> None:
    """Write to a non-blocking host pipe; a full or closed pipe drops the rest rather than stall."""
    view = memoryview(data)
    try:
        while view:
            view = view[os.write(fd, view) :]
    except OSError:
        pass


def _stderr_tee_loop(src_fd: int, host_fd: int, pump_fd: int, parent_pid: int) -> None:
    """Body of the forked stderr tee: copy fd-2 bytes to the pump and, token-free, to the host.

    Runs in its own process so the copy needs no GIL: bytes native code writes
    to fd 2 right before exit()/abort() still reach the host after the kernel
    is gone. Exits on source EOF, or shortly after the parent dies when a
    surviving grandchild keeps the write end open.
    """
    held = b""
    parent_alive = True
    # Once the parent is gone only its last words matter: copy what is already
    # in flight, bounded in bytes and idle time, so a chatty grandchild that
    # inherited fd 2 cannot keep this process alive.
    post_mortem_budget = 1 << 20
    while True:
        if parent_alive and os.getppid() != parent_pid:
            parent_alive = False
        readable, _, _ = select.select([src_fd], [], [], 1.0 if parent_alive else 0.05)
        if not readable:
            if parent_alive:
                continue
            break
        try:
            chunk = os.read(src_fd, 65536)
        except OSError:
            break
        if not chunk:
            break
        clean, held = _strip_drain_tokens(held + chunk)
        _write_best_effort(host_fd, clean)
        if pump_fd >= 0:
            try:
                view = memoryview(chunk)
                while view:
                    view = view[os.write(pump_fd, view) :]
            except OSError:
                pump_fd = -1
        if not parent_alive:
            post_mortem_budget -= len(chunk)
            if post_mortem_budget <= 0:
                break
    _write_best_effort(host_fd, held)


def _start_stderr_tee(src_r: int, src_w: int, host_fd: int) -> tuple[int, int]:
    """Fork the stderr tee between the fd-2 pipe and the pump.

    Returns ``(pump_read_fd, pump_tee_fd)``. Without fork (Windows) or when
    fork fails, the pump reads the fd-2 pipe directly and tees to ``host_fd``
    in-process (best effort only: the pump thread needs the GIL, which an
    exiting native caller never releases).
    """
    if not hasattr(os, "fork"):
        return src_r, host_fd
    pump_r, pump_w = os.pipe()
    parent_pid = os.getpid()
    try:
        pid = os.fork()
    except OSError:
        os.close(pump_r)
        os.close(pump_w)
        return src_r, host_fd
    if pid == 0:
        try:
            signal.signal(signal.SIGINT, signal.SIG_IGN)
            for fd in (0, 1, 2, src_w, pump_r, _protocol_fd):
                with contextlib.suppress(OSError):
                    os.close(fd)
            _stderr_tee_loop(src_r, host_fd, pump_w, parent_pid)
        finally:
            os._exit(0)
    os.close(src_r)
    os.close(pump_w)
    os.close(host_fd)
    return pump_r, -1


class _Pump:
    """Reads one captured-output pipe and ships its bytes as stream events."""

    def __init__(self, read_fd: int, write_fd: int, stream: str, tee_fd: int = -1) -> None:
        self._read_fd = read_fd
        # Private write end: a cell closing/reclaiming fd 1/2 cannot hijack drain tokens.
        self._token_fd = os.dup(write_fd)
        self._tee_fd = tee_fd
        self._stream = stream
        self._decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self._lock = threading.Lock()
        self._watch: tuple[bytes, threading.Event] | None = None
        self._buf = b""
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def drain(self) -> None:
        """Block until every byte written to the fd so far has been shipped."""
        token = b"\xff<drain:" + uuid.uuid4().hex.encode() + b">\xff"
        seen = threading.Event()
        with self._lock:
            self._watch = (token, seen)
        try:
            os.write(self._token_fd, token)
            # Backstop only: a dead pump (read end closed under it) can never set seen.
            while not seen.wait(0.1):
                if not self._thread.is_alive():
                    return
        except OSError:
            return
        finally:
            with self._lock:
                self._watch = None

    def _run(self) -> None:
        while True:
            try:
                chunk = os.read(self._read_fd, 65536)
            except OSError:
                break
            if not chunk:
                break
            self._feed(chunk)

    def _feed(self, chunk: bytes) -> None:
        data = self._buf + chunk
        self._buf = b""
        with self._lock:
            watch = self._watch
        if watch is None:
            self._emit(data)
            return
        token, seen = watch
        while True:
            i = data.find(token)
            if i == -1:
                break
            self._emit(data[:i])
            self._finish_decode()
            seen.set()
            data = data[i + len(token) :]
        # Hold back a tail that could be the start of a token split across reads.
        hold = 0
        for k in range(min(len(data), len(token) - 1), 0, -1):
            if data.endswith(token[:k]):
                hold = k
                break
        if hold:
            self._buf = data[len(data) - hold :]
            data = data[: len(data) - hold]
        self._emit(data)

    def _emit(self, data: bytes) -> None:
        if not data:
            return
        if self._tee_fd >= 0:
            _write_best_effort(self._tee_fd, data)
        text = self._decoder.decode(data)
        if text:
            # Raw fd bytes have no provable owner (os.write, C extensions,
            # subprocesses, threads from earlier cells): never credit a cell.
            _send({"event": self._stream, "id": None, "text": text})

    def _finish_decode(self) -> None:
        text = self._decoder.decode(b"", final=True)
        self._decoder = codecs.getincrementaldecoder("utf-8")("replace")
        if text:
            _send({"event": self._stream, "id": None, "text": text})


class _TaggedBuffer(io.RawIOBase):
    """Binary proxy for _TaggedWriter.buffer: bytes go to the raw fd channel.

    Byte ownership cannot be proven at this layer, so buffer writes ride the
    captured pipe and surface as id:null stream events (drained before done
    like any other raw fd write).
    """

    def __init__(self, fallback_fd: int) -> None:
        self._fallback_fd = fallback_fd

    def write(self, data: Any) -> int:
        # memoryview (unlike bytes()) rejects int, matching a real buffer's TypeError.
        view = memoryview(data).cast("B")
        total = len(view)
        # Pipe writes can be short for payloads above the pipe capacity.
        while view:
            view = view[os.write(self._fallback_fd, view) :]
        return total

    def flush(self) -> None:
        pass

    def fileno(self) -> int:
        return self._fallback_fd

    def writable(self) -> bool:
        return True


class _TaggedWriter(io.TextIOBase):
    """sys.stdout/sys.stderr replacement tagging writes with the writer's cell id.

    Python-level writes carry write-time provenance from the _current_cell
    contextvar (asyncio tasks inherit the spawning cell's id; user threads see
    None) and ship straight to the protocol, bypassing the fd pipe. fileno()
    and .buffer expose the captured pipe so subprocesses, C-level writers, and
    sys.stdout.buffer.write() keep working through the raw channel
    (null-attributed).
    """

    def __init__(self, stream: str, fallback_fd: int) -> None:
        self._stream = stream
        self._fallback_fd = fallback_fd
        # Keeps one write()'s frames contiguous under concurrent writers.
        self._frame_lock = threading.Lock()
        self._buffer = _TaggedBuffer(fallback_fd)

    def write(self, text: str) -> int:
        if not isinstance(text, str):
            raise TypeError(f"write() argument must be str, not {type(text).__name__}")
        if text:
            cell_id = _current_cell.get()
            held = _detached_output.get(cell_id) if cell_id is not None else None
            if held is not None:
                # A cell moved to the background: its output rides its notice.
                held.append(text)
                if sum(map(len, held)) > 2 * _DETACHED_OUTPUT_CHARS:
                    joined = "".join(held)[-_DETACHED_OUTPUT_CHARS:]
                    held[:] = [joined]
                return len(text)
            with self._frame_lock:
                for start in range(0, len(text), _STREAM_FRAME_TEXT_CAP):
                    _send(
                        {
                            "event": self._stream,
                            "id": cell_id,
                            "text": text[start : start + _STREAM_FRAME_TEXT_CAP],
                        }
                    )
        return len(text)

    def flush(self) -> None:
        pass

    def fileno(self) -> int:
        return self._fallback_fd

    def writable(self) -> bool:
        return True

    @property
    def buffer(self) -> _TaggedBuffer:
        return self._buffer

    @property
    def encoding(self) -> str:
        return "utf-8"

    @property
    def errors(self) -> str:
        return "replace"


def _consume_task_exception(task: asyncio.Task[Any]) -> None:
    """Retrieve a killed task's exception so no never-retrieved noise is logged."""
    if not task.cancelled():
        task.exception()


def _sigint_handler(signum: int, frame: types.FrameType | None) -> None:
    global _handoff_interrupted
    task = _active["task"]
    # No lock (the main thread may hold it): the rid equality revalidates the
    # target so a SIGINT delayed past its request's finish cannot hit a later cell.
    if task is None or task.done() or _active["rid"] != _sigint_target:
        if _sigint_target is not None and _sigint_target == _active["rid"]:
            # Handoff: the task is done but _run_guarded's finally has not run
            # yet, so the main thread may be inside loop internals where raising
            # would kill the serve loop. Record it; the finishing phase consumes it.
            _handoff_interrupted = True
            return
        # Post-run repr/drain is synchronous main-thread work: raise into it.
        # The equality revalidation drops a SIGINT delayed past the done send.
        if _sigint_target is not None and _sigint_target == _finishing_rid:
            raise KeyboardInterrupt
        return
    _active["interrupted"] = True
    # Handler runs in the main (loop) thread: current_task is whose step the signal interrupted.
    running = asyncio.current_task(_loop) if _loop is not None else None
    if running is task:
        # The active request's own step (sync bytecode or an EINTR-woken syscall): raise into it.
        raise KeyboardInterrupt
    # Loop idle in select() or another task mid-step: cancel the active task (same thread, safe).
    task.cancel()
    if running is not None and running is not _serve_task and not _active["state"]:
        # A background task blocked in sync code occupies the only thread and would keep the
        # cancel from ever running: raise into it to unwind its step; it dies with the KI.
        # Not for a snapshot/restore: that interrupt is the host abandoning its own bookkeeping,
        # and the cancel lands once the user's work yields the loop.
        running.add_done_callback(_consume_task_exception)
        raise KeyboardInterrupt


def _request_interrupt(target: str | None) -> None:
    """Deliver an interrupt now, or park it for the request it targets.

    Runs on the reader thread. Without a target id the interrupt applies to
    the running request, else to the next queued one; with a target id it
    applies to that request only. A request finishing its post-run repr/drain
    is still interrupted (never parked: parking would hit the NEXT request).
    Interrupts for finished or unknown requests are dropped.
    """
    global _sigint_target
    with _interrupt_lock:
        task = _active["task"]
        rid = _active["rid"]
        if rid is not None and (target is None or target == rid):
            # Active, or in the done-task handoff before _run_guarded's finally:
            # either way the rid still owns the interrupt (parking here would
            # leak it onto the next request); the handler decides delivery.
            _sigint_target = rid
        elif _finishing_rid is not None and (target is None or target == _finishing_rid):
            _sigint_target = _finishing_rid
        elif target is not None:
            if target in _inflight:
                _pending_interrupts["ids"].add(target)
            return
        elif _inflight:
            _pending_interrupts["any"] = True
            return
        else:
            return
    # SIGINT must land on the main thread, where cells execute. Windows has no
    # signal.pthread_kill: fall back to cancelling the active task on the loop
    # (sync-blocked cells and the finishing repr/drain cannot be broken there;
    # best-effort parity).
    if hasattr(signal, "pthread_kill"):
        signal.pthread_kill(threading.main_thread().ident, signal.SIGINT)
        if _loop is not None:
            # Wake the selector so a cancel scheduled by the handler runs promptly.
            _loop.call_soon_threadsafe(lambda: None)
        return
    if _loop is not None:

        def cancel_active() -> None:
            current = _active["task"]
            if current is task and current is not None and not current.done():
                _active["interrupted"] = True
                current.cancel()

        _loop.call_soon_threadsafe(cancel_active)


def _consume_pending_interrupt(rid: str) -> bool:
    """Check-and-clear any interrupt parked for this request."""
    pending = _pending_interrupts["any"] or rid in _pending_interrupts["ids"]
    _pending_interrupts["any"] = False
    _pending_interrupts["ids"].discard(rid)
    return pending


def _consume_handoff_interrupt() -> bool:
    """Check-and-clear an interrupt that landed in the done-task handoff."""
    global _handoff_interrupted
    with _interrupt_lock:
        pending = _handoff_interrupted
        _handoff_interrupted = False
        return pending


def _finish_locked(rid: str) -> None:
    """Drop a finished request; a parked untargeted interrupt survives while others are inflight."""
    global _finishing_rid, _handoff_interrupted, _sigint_target
    if _finishing_rid == rid:
        # An unconsumed handoff interrupt dies with its request (state requests
        # have no cancellable post-run work); it must never hit the next request.
        _finishing_rid = None
        _handoff_interrupted = False
    if _sigint_target == rid:
        # The target dies with its request: a later request reusing this id must
        # not match a stale target when a delayed/external SIGINT arrives.
        _sigint_target = None
    _inflight.discard(rid)
    _pending_interrupts["ids"].discard(rid)
    if not _inflight:
        _pending_interrupts["any"] = False


def _finish_request(rid: str) -> None:
    with _interrupt_lock:
        _finish_locked(rid)


_RUNTIME_FILE = __file__


def _cell_stack(stack: traceback.StackSummary) -> traceback.StackSummary | None:
    """Frames from the first cell frame on, minus runtime-internal frames.

    Returns None when no cell frame exists (e.g. a compile-time SyntaxError).
    """
    start = next((i for i, f in enumerate(stack) if f.filename.startswith("<cell-")), None)
    if start is None:
        return None
    return traceback.StackSummary.from_list([f for f in stack[start:] if f.filename != _RUNTIME_FILE])


def _safe_str(exc: BaseException) -> str:
    try:
        return str(exc)
    except BaseException:  # noqa: BLE001 - a broken __str__ must not kill the runtime
        return "<exception str() failed>"


def _cap_text(text: str) -> str:
    if len(text) > _RESULT_TEXT_CAP:
        return text[:_RESULT_TEXT_CAP] + _RESULT_TRUNCATION_MARKER
    return text


def _cap_traceback_lines(lines: list[str]) -> list[str]:
    """Bound the aggregate, not just each entry: an exception chain can carry
    thousands of entries, and per-entry caps alone would still let one error
    event exceed the host's protocol line limit. Keep the newest entries — the
    outermost exception carries the actionable failure — and lead with a
    truncation marker."""
    total = sum(len(line) for line in lines)
    if total <= _RESULT_TEXT_CAP:
        return lines
    kept: list[str] = []
    remaining = _RESULT_TEXT_CAP
    for line in reversed(lines):
        if len(line) > remaining:
            if not kept:
                # Never drop the newest entry: it names the raised exception.
                kept.append(line)
            break
        kept.append(line)
        remaining -= len(line)
    kept.reverse()
    kept.insert(
        0,
        f"[... traceback truncated: kept the newest {len(kept)} of {len(lines)} entries "
        f"to fit {_RESULT_TEXT_CAP} characters ...]\n",
    )
    return kept


_SUGGESTION_MAX_CHARS = 160
# Module names the agent reaches for most often but doesn't always import
# first; included in NameError suggestions so an unqualified `os`/`json`
# miss points at the obvious fix.
_COMMON_IMPORT_NAMES = frozenset({
    "os", "sys", "json", "re", "pathlib", "subprocess", "asyncio",
    "math", "time", "datetime", "collections", "itertools", "functools",
    "typing", "traceback", "shutil", "tempfile", "io", "difflib",
    "pandas", "numpy", "httpx", "requests", "pydantic", "tyro",
    "bs4", "yaml",
})


def _suggestion_line(exc: BaseException) -> str | None:
    """A short 'did you mean ...' hint for the common recurring errors.

    Appended to the traceback as the last line, so the model can self-correct
    on the next step. Never raises: a broken suggestion must not mask a real
    error, and a mishandled edge case is a silent skip.
    """
    try:
        if isinstance(exc, NameError):
            name = getattr(exc, "name", None)
            if not name:
                return None
            # The cell's own frame holds the namespace the model was writing
            # into; walk to the deepest frame to find it.
            tb = exc.__traceback__
            while tb and tb.tb_next:
                tb = tb.tb_next
            if tb is None:
                return None
            candidates = set(tb.tb_frame.f_globals) | set(tb.tb_frame.f_locals)
            candidates |= _COMMON_IMPORT_NAMES
            matches = difflib.get_close_matches(name, candidates, n=3, cutoff=0.6)
            if matches:
                return (
                    f"Hint: nearest names in scope — {', '.join(matches)}."
                )
            return None
        if isinstance(exc, ModuleNotFoundError):
            name = getattr(exc, "name", None) or ""
            if not name:
                return None
            # The suggestion stays passive: a hint, not an auto-install.
            return (
                f"Hint: install with `await bash(\"uv pip install {name}\")` "
                "or use a shipped alternative."
            )
        if isinstance(exc, FileNotFoundError):
            path = getattr(exc, "filename", None)
            if not isinstance(path, str) or not path:
                return None
            try:
                parent = os.path.dirname(path) or "."
                base = os.path.basename(path)
                if not os.path.isdir(parent):
                    return None
                siblings = os.listdir(parent)[:200]
            except (OSError, PermissionError):
                return None
            matches = difflib.get_close_matches(base, siblings, n=3, cutoff=0.5)
            if matches:
                return (
                    f"Hint: nearest existing in {parent} — {', '.join(matches)}."
                )
            return None
        if isinstance(exc, AttributeError):
            attr = getattr(exc, "name", None)
            obj = getattr(exc, "obj", None)
            if obj is None:
                return None
            type_name = type(obj).__name__
            attrs = [a for a in dir(obj) if not a.startswith("_")][:12]
            if attr and attrs:
                matches = difflib.get_close_matches(attr, attrs, n=3, cutoff=0.6)
                if matches:
                    return (
                        f"Hint: {type_name} has — {', '.join(matches)}."
                    )
            if attrs:
                return f"Hint: {type_name}.{{{', '.join(attrs)}}}."
            return None
    except BaseException:  # noqa: BLE001 - the error formatter must never fail
        return None
    return None


def _error_event(cell_id: str, exc: BaseException) -> dict[str, Any]:
    # No cell frame (e.g. SyntaxError): exception-only keeps filename, source, and caret.
    te = traceback.TracebackException.from_exception(exc)
    stack = _cell_stack(te.stack)
    if stack is None:
        lines = traceback.format_exception_only(type(exc), exc)
    else:
        te.stack = stack
        lines = list(te.format())
    suggestion = _suggestion_line(exc)
    if suggestion:
        # Clamp to one line, bounded, with a trailing newline so the host's
        # line-oriented traceback cap counts it correctly.
        if len(suggestion) > _SUGGESTION_MAX_CHARS:
            suggestion = suggestion[: _SUGGESTION_MAX_CHARS - 1] + "…"
        lines.append(suggestion + "\n")
    return {
        "event": "error",
        "id": cell_id,
        "ename": type(exc).__name__,
        "evalue": _cap_text(_safe_str(exc)),
        "traceback": _cap_traceback_lines([_cap_text(line) for line in lines]),
    }


def _interrupt_event(cell_id: str, exc: BaseException) -> dict[str, Any]:
    """Report a cancelled await-suspended cell as a KeyboardInterrupt."""
    stack = _cell_stack(traceback.extract_tb(exc.__traceback__))
    lines = []
    if stack:
        lines = ["Traceback (most recent call last):\n"]
        lines.extend(stack.format())
    lines.append("KeyboardInterrupt\n")
    return {"event": "error", "id": cell_id, "ename": "KeyboardInterrupt", "evalue": "", "traceback": lines}


def _sleep_refusal(tree: ast.Module, code: str) -> str | None:
    """The cell sleep guard's refusal (`cell_wait`), honoring the kernel's
    `PI_BASH_ALLOW_SLEEP` bypass."""
    import importlib

    from . import cell_wait

    bash_module = importlib.import_module(".bash", __package__)
    return cell_wait.refusal(tree, code, bypass=bool(getattr(bash_module, "_SLEEP_BYPASS_AT_KERNEL_START", False)))


def _compile_cell(
    code: str, filename: str, ns: dict[str, Any] | None = None
) -> tuple[list[types.CodeType], bool]:
    """Compile a cell; a trailing expression compiles separately in eval mode.

    With the namespace given, the cell is prechecked first (`cell_precheck`):
    a stdlib module it uses unqualified but never imports is imported into the
    namespace (and the cell says so), and a call to a kernel API that does not
    exist refuses the cell before it runs.
    """
    linecache.cache[filename] = (len(code), None, code.splitlines(keepends=True), filename)
    tree = ast.parse(code, filename)
    refused = _sleep_refusal(tree, code)
    if refused is not None:
        # Raised by the cell itself, so it reports like any cell error.
        raising = f"from rlm.bash import SleepRefusalError as _PaSleepRefusal\nraise _PaSleepRefusal({refused!r})"
        return [compile(raising, filename, "exec", dont_inherit=True)], False
    if ns is not None:
        precheck = cell_precheck.check(tree, ns)
        if precheck.refusal is not None:
            raising = f"raise AttributeError({precheck.refusal!r})"
            return [compile(raising, filename, "exec", dont_inherit=True)], False
        if precheck.imports:
            for statement in precheck.imports:
                exec(statement, ns)  # noqa: S102 - fixed stdlib import statements from cell_precheck
            print(f"[kernel] imported for this cell: {'; '.join(precheck.imports)}", file=sys.stderr)
    trailing: ast.Expression | None = None
    if tree.body and isinstance(tree.body[-1], ast.Expr):
        trailing = ast.Expression(tree.body.pop().value)
    flags = ast.PyCF_ALLOW_TOP_LEVEL_AWAIT
    codes: list[types.CodeType] = []
    if tree.body:
        codes.append(compile(tree, filename, "exec", flags=flags, dont_inherit=True))
    if trailing is not None:
        codes.append(compile(trailing, filename, "eval", flags=flags, dont_inherit=True))
    return codes, trailing is not None


async def _run_codes(codes: list[types.CodeType], ns: dict[str, Any]) -> Any:
    value: Any = None
    for code_obj in codes:
        value = eval(code_obj, ns)  # noqa: S307 - executing the model's cell is the runtime's job
        if code_obj.co_flags & inspect.CO_COROUTINE:
            value = await value
    return value


async def _run_guarded(
    task: asyncio.Task[Any], rid: str, *, state: bool = False
) -> tuple[str, Any, dict[str, Any] | None]:
    """Await a request task; returns (status, value, error event or None). `state` marks a
    snapshot/restore request (see `_sigint_handler`)."""
    detach: asyncio.Future[None] | None = None if state else asyncio.get_running_loop().create_future()
    with _interrupt_lock:
        _active["interrupted"] = False
        _active["rid"] = rid
        _active["task"] = task
        _active["state"] = state
        _active["detach"] = detach
        if _consume_pending_interrupt(rid):
            # Interrupt parked before activation: cancel before the first step.
            _active["interrupted"] = True
            task.cancel()
    try:
        if detach is not None:
            await asyncio.wait({task, detach}, return_when=asyncio.FIRST_COMPLETED)
            if not task.done():
                # Moved to the background: the cell keeps running, unawaited here.
                return "detached", task, None
        value = await task
        return "ok", value, None
    except asyncio.CancelledError as exc:
        if _active["interrupted"]:
            return "error", None, _interrupt_event(rid, exc)
        return "error", None, _error_event(rid, exc)
    except BaseException as exc:  # noqa: BLE001 - every cell failure becomes an error event
        return "error", None, _error_event(rid, exc)
    finally:
        with _interrupt_lock:
            global _finishing_rid
            # The rid stays inflight and interrupt-targetable through the
            # post-run repr/drain; the handler closes the window via _finish_request.
            # Set before clearing _active: the lock-free handler must always see
            # the rid in one of the two slots, never a torn in-between state.
            _finishing_rid = rid
            _active["task"] = None
            _active["rid"] = None
            _active["state"] = False
            _active["detach"] = None
        if detach is not None and not detach.done():
            detach.cancel()


async def _handle_execute(req: dict[str, Any], ns: dict[str, Any]) -> None:
    global _cell_counter
    cell_id = req["id"]
    cell_started = time.monotonic()
    _cell_counter += 1
    filename = f"<cell-{_cell_counter}>"
    execution = _CellExecution()
    cell_token = _current_cell.set(cell_id)
    execution_token = _current_cell_execution.set(execution)
    # Set before the body task is created, so the body and the tasks it spawns record into it.
    files, files_token = file_access.begin_cell()
    try:
        # The span ends (and its trace event ships) before this request's
        # result/error/done frames, keeping done the last event of the id.
        with trace.start_span("kernel.cell", **_span_attrs(req)) as span:
            codes, has_trailing = _compile_cell(req["code"], filename, ns)
            assert _loop is not None
            # Created inside the span: the cell (and tasks it spawns) sees it as current.
            task = _loop.create_task(_run_codes(codes, ns))
            execution.owner = task
            status, value, error = await _run_guarded(task, cell_id)
            bash_commands = execution.close_bash_commands()
            opened_files = files.close()
            result_text: str | None = None
            if status == "detached":
                status, value = "ok", None
                result_text = _DETACHED_RESULT.format(cell_id=cell_id)
                _detached_output[cell_id] = []
                _detached_bodies[cell_id] = task
                # A cell moved to the background is live background work, as a
                # background command is: the host's busy and settle checks (a
                # parent waiting on its child, idle passivation) count it until
                # its notice is in. Published before the cell's done event.
                activity = {"id": uuid.uuid4().hex, "pid": os.getpid(), "active": True}
                emit({_BACKGROUND_ACTIVITY_MIME: activity})
                _detached_tasks[cell_id] = _loop.create_task(
                    _finish_detached(cell_id, task, has_trailing, cell_started, _first_code_line(req["code"]), activity)
                )
            try:
                if _consume_handoff_interrupt() and status == "ok":
                    # SIGINT landed between the task's completion and the finishing
                    # phase: it targeted this request, so cancel its remaining work.
                    status, error = "error", _error_event(cell_id, KeyboardInterrupt())
                if status == "ok" and has_trailing and value is not None:
                    try:
                        ns["_"] = value
                        result_text = repr(value)
                    except BaseException as exc:  # noqa: BLE001 - a broken __repr__ is a cell error
                        status, error = "error", _error_event(cell_id, exc)
                if result_text is not None:
                    result_text = _cap_text(result_text)
                _drain_output()
            finally:
                # Close the interrupt window before the protocol sends so a
                # handler-raised KeyboardInterrupt can never tear a frame mid-_send.
                _finish_request(cell_id)
            if error is not None:
                span.status = "error"
                span.error = f"{error.get('ename')}: {error.get('evalue')}"
        if result_text is not None:
            _send({"event": "result", "id": cell_id, "text": result_text})
        if error is not None:
            _send(error)
        done: dict[str, Any] = {"event": "done", "id": cell_id, "status": status}
        if bash_commands:
            # Optional: hosts that predate the field ignore it.
            done["bashCommands"] = bash_commands
        if opened_files:
            # Optional, like bashCommands: the files the cell opened (paths only).
            done["fileAccess"] = opened_files
        _send(done)
    finally:
        files.close()
        file_access.reset_cell(files_token)
        execution.close_bash_commands()
        # A cell moved to the background keeps its body as the owner: the
        # commands it starts from now on belong to that background cell.
        if _detached_bodies.get(cell_id) is not execution.owner:
            execution.owner = None
        execution.finished.set()
        _current_cell_execution.reset(execution_token)
        _current_cell.reset(cell_token)


_DETACHED_RESULT = (
    "[Still running. This cell was moved to the background (cell {cell_id}) so that a message "
    "that arrived while it ran can reach you; it was not interrupted. Its result, and the output "
    "it prints from now on, will be delivered to you as a [cell-done {cell_id}] notice when it "
    "finishes. Do not repeat it, and do not wait, sleep or poll for it: if nothing else is left, "
    "end your turn and the notice wakes you.]"
)


def _first_code_line(code: str) -> str:
    """The cell's first meaningful line (comments and blanks skipped), capped,
    for the transcript row of a background cell."""
    for line in code.splitlines():
        stripped = line.strip()
        if stripped and not stripped.startswith("#"):
            return stripped[:200]
    return ""


async def _finish_detached(
    cell_id: str, task: asyncio.Task[Any], has_trailing: bool, since: float, code: str, activity: dict[str, Any]
) -> None:
    """Await a cell moved to the background and hand its outcome to the host
    (``since`` is the cell's start, so the duration is its whole run); the
    cell's background activity ends once the host has its notice."""
    status, result_text, error_text = "ok", None, None
    try:
        value = await task
        if has_trailing and value is not None:
            try:
                result_text = _cap_text(repr(value))
            except BaseException as exc:  # noqa: BLE001 - a broken __repr__ is the cell's error
                status, error_text = "error", f"{type(exc).__name__}: {_safe_str(exc)}"
    except asyncio.CancelledError:
        status, error_text = "error", "cancelled"
    except BaseException as exc:  # noqa: BLE001 - every cell failure is reported
        event = _error_event(cell_id, exc)
        status = "error"
        error_text = _cap_text("".join(event.get("traceback") or []) or f"{event.get('ename')}: {event.get('evalue')}")
    finally:
        held = _detached_output.pop(cell_id, [])
        _detached_tasks.pop(cell_id, None)
        _detached_bodies.pop(cell_id, None)
    payload: dict[str, Any] = {
        "type": "cell.completed",
        "cellId": cell_id,
        "status": status,
        "durationMs": int((time.monotonic() - since) * 1000),
        "output": "".join(held)[-_DETACHED_OUTPUT_CHARS:],
    }
    if code:
        payload["code"] = code
    if result_text is not None:
        payload["result"] = result_text
    if error_text is not None:
        payload["error"] = error_text
    try:
        await host_request(payload)
    except Exception:  # noqa: BLE001 - a host without the handler (or gone) has no one to tell
        pass
    finally:
        emit({_BACKGROUND_ACTIVITY_MIME: {**activity, "active": False}})


def _request_detach(target: str | None, sent_at: float) -> None:
    """Move the running cell to the background (loop thread; see the `detach` frame)."""
    if time.monotonic() - sent_at > _DETACH_FRESH_SECONDS:
        return
    with _interrupt_lock:
        detach = _active["detach"]
        rid = _active["rid"]
        if detach is None or detach.done() or rid is None or (target is not None and target != rid):
            return
        if _active["interrupted"]:
            return
        detach.set_result(None)


def _drain_output() -> None:
    # Per-stream, and ValueError too: a cell may close sys.stdout/sys.stderr, and
    # flushing a closed file raises ValueError, or rebind them to a flush-less
    # object (AttributeError); neither may kill the serve loop nor skip flushing
    # the other stream.
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.flush()
        except (OSError, ValueError, AttributeError):
            pass
    _pump_out.drain()
    _pump_err.drain()


class _SnapshotSizeLimitExceeded(Exception):
    pass


class _SnapshotBudgetExhausted(Exception):
    pass


# The snapshot's time-budget clock; tests substitute a fake one.
_snapshot_clock = time.monotonic

_BUDGET_KEPT_REASON = "snapshot time budget ran out; kept the previous snapshot's value"
_BUDGET_LOST_REASON = "snapshot time budget ran out; not persisted"
_RESTORE_FAILED_KEPT_REASON = "could not be restored into this kernel; kept the saved record"


class _CappedWriter:
    def __init__(self, sink: Any, limit: int, deadline: float | None = None) -> None:
        self._sink = sink
        self._limit = limit
        self._deadline = deadline
        self.written = 0

    def write(self, chunk: Any) -> int:
        size = len(chunk)
        if self.written + size > self._limit:
            raise _SnapshotSizeLimitExceeded()
        # Checked per pickler frame: one slow value alone cannot outlast the budget.
        if self._deadline is not None and _snapshot_clock() >= self._deadline:
            raise _SnapshotBudgetExhausted()
        self._sink.write(chunk)
        self.written += size
        return size


class _NeedsDill(Exception):
    """The value reaches a class or function defined in a cell: only dill persists those."""


class _PlainPickler(pickle.Pickler):
    """The C pickler, for values made of importable types (dicts, lists, strings, numpy, pandas).

    dill's pickler is pure Python: on plain data it is 10-40x slower than this one, which kept
    large namespaces past the host's snapshot window. Cell-defined classes and functions are
    left to dill, which persists them by value; this pickler would store a `__main__.Name`
    reference that a fresh kernel cannot resolve before that name is restored.
    """

    # typeshed declares the hook as a one-argument callable attribute; the method form is the documented one.
    def reducer_override(self, obj: Any) -> Any:  # pyright: ignore[reportIncompatibleMethodOverride]
        if isinstance(obj, (type, types.FunctionType)) and getattr(obj, "__module__", None) == "__main__":
            raise _NeedsDill
        if isinstance(obj, types.ModuleType):
            reference = _module_reference(obj)
            if reference is not None:
                return (importlib.import_module, (reference,))
        return NotImplemented


def _module_reference(value: Any) -> str | None:
    """The import name a module pickles by (re-imported on restore), or None when it is not the
    module `sys.modules` holds under its name (dill then decides). `__main__` stays dill's."""
    name = getattr(value, "__name__", None)
    if isinstance(name, str) and name != "__main__" and sys.modules.get(name) is value:
        return name
    return None


def _dump_value(dill: Any, value: Any, writer: _CappedWriter, buffer: io.BytesIO) -> bytes:
    """Serialize one namespace value: the C pickler first, dill when it cannot.

    dill dumps without `recurse`, so a cell function's globals pickle as a reference to the
    live namespace instead of a by-value copy of every global it reads (`_restore_state`
    rebinds restored functions onto the live namespace either way).
    """
    try:
        _PlainPickler(writer, protocol=dill.settings["protocol"]).dump(value)
        return buffer.getvalue()
    except (_SnapshotSizeLimitExceeded, _SnapshotBudgetExhausted):
        raise
    except Exception:  # noqa: BLE001 - anything the C pickler refuses is dill's to try
        buffer.seek(0)
        buffer.truncate()
        writer.written = 0
    dill.dump(value, writer, recurse=False)
    return buffer.getvalue()


_FileId = tuple[int, int, int, int]


def _file_id(stat_result: os.stat_result) -> _FileId:
    return (stat_result.st_dev, stat_result.st_ino, stat_result.st_size, stat_result.st_mtime_ns)


class _SnapshotMemory:
    """What this process knows about the payload it last committed or restored at `path`.

    `offsets` locate each record in that file (`file_id` says which file), so a later snapshot
    copies a record forward by offset instead of loading the payload. `ids` is each name's value
    identity when its record was written, which orders the next snapshot: rebound and new names
    go first. `immutables` holds the values whose record can be copied forward unchanged while the
    name still holds the same object (strong references, replaced at every commit). `refreshed`
    is the commit sequence that last serialized a name, so names a budget keeps cutting rotate to
    the front. `failed_records` are the records a restore could not revive here; each is carried
    into every snapshot until its name is bound again.
    """

    def __init__(self, path: str) -> None:
        self.path = path
        self.file_id: _FileId | None = None
        self.offsets: dict[str, tuple[int, int]] = {}
        self.ids: dict[str, int] = {}
        self.immutables: dict[str, Any] = {}
        self.refreshed: dict[str, int] = {}
        self.sequence = 0
        self.partial = False
        self.failed_records: dict[str, bytes] = {}


_snapshot_memory: _SnapshotMemory | None = None

# A snapshot that follows a budget-cut one spends at most this share of its budget re-serializing
# names whose value is the same object as last time (they may have changed in place): rebound and
# new names get the rest, and every commit still refreshes the least recently saved names.
_PARTIAL_REFRESH_SHARE = 0.25

_IMMUTABLE_ATOMS = frozenset({str, bytes, int, float, complex, bool, type(None), range})
_IMMUTABLE_SCAN_LIMIT = 256


def _is_immutable_value(value: Any) -> bool:
    """Exact immutable built-ins (and small tuples/frozensets of them): the same object always
    pickles to the same record, so an unchanged binding keeps its record without re-pickling."""
    stack = [value]
    seen = 0
    while stack:
        item = stack.pop()
        kind = type(item)
        if kind in _IMMUTABLE_ATOMS:
            continue
        if kind is tuple or kind is frozenset:
            seen += len(item)
            if seen > _IMMUTABLE_SCAN_LIMIT:
                return False
            stack.extend(item)
            continue
        return False
    return True


class _RecordSource:
    """Reads single records of the committed payload by offset; empty when the file at `path` is
    not the one `offsets` describe."""

    def __init__(self, path: str, offsets: dict[str, tuple[int, int]], file_id: _FileId | None) -> None:
        self.offsets: dict[str, tuple[int, int]] = {}
        self._fh: Any = None
        if file_id is None or not offsets:
            return
        try:
            fh = open(path, "rb")
        except OSError:
            return
        try:
            same = _file_id(os.fstat(fh.fileno())) == file_id
        except OSError:
            same = False
        if not same:
            fh.close()
            return
        self._fh = fh
        self.offsets = offsets

    def read(self, name: str) -> bytes | None:
        location = self.offsets.get(name)
        if location is None or self._fh is None:
            return None
        offset, length = location
        try:
            self._fh.seek(offset)
            blob = self._fh.read(length)
        except OSError:
            return None
        return blob if len(blob) == length else None

    def close(self) -> None:
        if self._fh is not None:
            self._fh.close()
            self._fh = None


def _committed_index(
    memory: _SnapshotMemory, path: str, max_bytes: int, max_variable_bytes: int
) -> tuple[dict[str, tuple[int, int]], _FileId | None, bool]:
    """The committed payload's record offsets, its file identity, and whether `memory` describes
    that very file (only then may a value's identity vouch for its record). A file this process
    did not write is indexed by its headers alone; a legacy, damaged or missing one has no records."""
    try:
        file_id = _file_id(os.stat(path))
    except OSError:
        return {}, None, False
    if memory.file_id == file_id:
        return memory.offsets, file_id, True
    try:
        with open(path, "rb") as fh:
            if fh.read(len(_SNAPSHOT_MAGIC)) != _SNAPSHOT_MAGIC:
                return {}, None, False
            offsets = _index_snapshot_records(fh, max_bytes, max_variable_bytes)
            if _file_id(os.fstat(fh.fileno())) != file_id:
                return {}, None, False
    except (OSError, ValueError, UnicodeDecodeError):
        return {}, None, False
    return offsets, file_id, False


def _read_snapshot_records(fh: Any, max_bytes: int, max_variable_bytes: int) -> dict[str, bytes]:
    """Every record of a v2 payload (see `_index_snapshot_records` for the framing checks)."""
    return _read_indexed_records(fh, _index_snapshot_records(fh, max_bytes, max_variable_bytes))


def _read_indexed_records(fh: Any, offsets: dict[str, tuple[int, int]]) -> dict[str, bytes]:
    records: dict[str, bytes] = {}
    for name, (offset, length) in offsets.items():
        fh.seek(offset)
        blob = fh.read(length)
        if len(blob) < length:
            raise ValueError("truncated snapshot record")
        records[name] = blob
    return records


def _index_snapshot_records(fh: Any, max_bytes: int, max_variable_bytes: int) -> dict[str, tuple[int, int]]:
    """Each record's blob offset and length, read from the headers alone.

    Framing damage is a corrupt snapshot: a restore error, never a partial namespace.
    Length fields are bounds-checked before their reads, so a corrupt header cannot force a huge
    allocation; the writer's own per-record and aggregate caps bound every blob read, so a
    sparse multi-gigabyte file cannot OOM the process either."""
    fh.seek(0, os.SEEK_END)
    size = fh.tell()
    fh.seek(len(_SNAPSHOT_MAGIC))
    records: dict[str, tuple[int, int]] = {}
    total = 0
    while fh.tell() < size:
        header = fh.read(4)
        if len(header) < 4:
            raise ValueError("truncated snapshot record")
        name_len = int.from_bytes(header, "little")
        if fh.tell() + name_len + 8 > size:
            raise ValueError("truncated snapshot record")
        # The name is bounded by the same aggregate cap as the blobs: a
        # corrupt or sparse snapshot declaring a multi-gigabyte name must
        # fail the cap BEFORE the read allocates it (the same OOM class
        # the blob caps close).
        if name_len > max_bytes:
            raise ValueError("snapshot record name exceeds the aggregate byte cap")
        name = fh.read(name_len)
        raw_len = fh.read(8)
        blob_len = int.from_bytes(raw_len, "little")
        if len(raw_len) < 8 or fh.tell() + blob_len > size:
            raise ValueError("truncated snapshot record")
        if blob_len > max_variable_bytes:
            raise ValueError("snapshot record exceeds the per-variable byte cap")
        total += blob_len
        if total > max_bytes:
            raise ValueError("snapshot payload exceeds the aggregate byte cap")
        records[name.decode("utf-8")] = (fh.tell(), blob_len)
        fh.seek(blob_len, os.SEEK_CUR)
    return records


def _snapshot_state(
    ns: dict[str, Any],
    path: str,
    manifest_path: str,
    max_bytes: int,
    max_variable_bytes: int,
    prune_oversized: bool,
    committed: list[dict[str, Any]] | None = None,
    *,
    budget_ms: int | None = None,
) -> dict[str, Any]:
    """Persist the namespace, one record per name.

    Names are serialized in the order that protects recent work: modules (a by-reference record,
    never cut by the budget), then names bound to a new object since the last commit (newest
    first), then names still bound to the same object (they may have changed in place), least
    recently saved first. A name still bound to the same immutable value keeps its committed
    record without re-pickling, read by offset from the committed payload.

    With `budget_ms`, serialization stops once the budget is spent instead of running until the
    host aborts it: every name not serialized by then keeps the previous snapshot's record (or,
    without one, is not persisted), and the result's and manifest's `stale` list names each of
    them with its reason. After a budget-cut commit, same-object names get only a share of the
    budget. The commit itself is not budgeted. Records a restore could not revive are carried
    forward (listed in `stale`) until their name is bound again.
    """
    global _snapshot_memory
    import datetime

    try:
        import dill
    except Exception as err:  # noqa: BLE001 - dill is provisioned by the host, not a hard dep
        return {"error": f"dill unavailable: {err}"}
    dill.settings["recurse"] = True

    deadline = None if budget_ms is None else _snapshot_clock() + budget_ms / 1000
    saved: list[str] = []
    skipped: list[dict[str, str]] = []
    stale: list[dict[str, str]] = []
    oversized: list[str] = []
    missing = object()
    memory = _snapshot_memory if _snapshot_memory is not None and _snapshot_memory.path == path else None
    if memory is None:
        memory = _SnapshotMemory(path)
    offsets: dict[str, tuple[int, int]] = {}
    new_ids: dict[str, int] = {}
    new_immutables: dict[str, Any] = {}
    refreshed_now: list[str] = []

    os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
    temps: list[str] = []

    def stage_temp(target: str, mode: str):
        # Unique same-directory temps: a fixed '.tmp' name could alias the other
        # final path (clobbering it) or collide with a concurrent snapshot.
        fd, name = tempfile.mkstemp(
            dir=os.path.dirname(target) or ".", prefix=os.path.basename(target) + ".", suffix=".tmp"
        )
        temps.append(name)
        try:
            return os.fdopen(fd, mode), name
        except BaseException:
            os.close(fd)  # fdopen never took ownership: the raw fd would leak
            raise

    def discard_temps() -> None:
        for stale in temps:
            try:
                os.remove(stale)
            except OSError:
                pass

    # Stage both temps before replacing anything: any failure up to the first
    # replace leaves the previous payload+manifest pair fully intact.
    stage = "write"
    parked: list[int] = []
    handler_installed = False
    previous = None
    try:
        try:
            if max_bytes < len(_SNAPSHOT_MAGIC):
                # Even the header alone busts the cap: keep the committed-payload <= cap invariant.
                return {"error": "write failed: snapshot exceeds aggregate snapshot size cap"}
            index, file_id, trusted = _committed_index(memory, path, max_bytes, max_variable_bytes)
            source = _RecordSource(path, index, file_id)
            try:
                fh, tmp = stage_temp(path, "wb")
                with fh:
                    # Single pass: each variable is serialized at most once, streamed into the
                    # staged temp. The record header is charged against the aggregate cap up
                    # front, so a completed record can never overflow it (no prefix re-dump).
                    total = fh.write(_SNAPSHOT_MAGIC)
                    env_secrets = _live_env_secrets()

                    def write_record(name: str, encoded: bytes, blob: bytes) -> None:
                        nonlocal total
                        fh.write(len(encoded).to_bytes(4, "little"))
                        fh.write(encoded)
                        fh.write(len(blob).to_bytes(8, "little"))
                        offsets[name] = (total + 12 + len(encoded), len(blob))
                        fh.write(blob)
                        total += 12 + len(encoded) + len(blob)
                        saved.append(name)

                    def keep_committed(name: str, encoded: bytes, value: Any, kept: str | None) -> bool:
                        # Copy the committed record forward (`kept`: the stale reason to report);
                        # False when there is none or it no longer fits the aggregate cap.
                        blob = source.read(name)
                        if blob is None or total + 12 + len(encoded) + len(blob) > max_bytes:
                            return False
                        # The live environment may hold a secret the earlier scan did not know.
                        reason = _secret_skip_reason(name, value, blob, env_secrets)
                        if reason is not None:
                            skipped.append({"name": name, "reason": reason})
                            return True
                        write_record(name, encoded, blob)
                        if kept is not None:
                            stale.append({"name": name, "reason": kept})
                        return True

                    def serialize(name: str, encoded: bytes, value: Any, until: float | None) -> bool:
                        # False when `until` passed first: the caller keeps the committed record.
                        if until is not None and _snapshot_clock() >= until:
                            return False
                        # Record header: 4-byte name length + 8-byte blob length, plus the name.
                        budget = max_bytes - total - 12 - len(encoded)
                        # Prune mode measures at the full per-variable cap: only that cap decides
                        # pruned-ness, and the write always re-measures — in-place mutation
                        # defeats any name-based size tracking from an earlier dump.
                        limit = max_variable_bytes if prune_oversized else min(max_variable_bytes, budget)
                        buffer = io.BytesIO()
                        try:
                            blob = _dump_value(dill, value, _CappedWriter(buffer, limit, until), buffer)
                        except _SnapshotBudgetExhausted:
                            return False
                        except _SnapshotSizeLimitExceeded:
                            if not prune_oversized and budget < max_variable_bytes:
                                skipped.append({"name": name, "reason": "exceeds aggregate snapshot size cap"})
                            else:
                                skipped.append({"name": name, "reason": "exceeds per-variable snapshot size cap"})
                                oversized.append(name)
                            new_ids[name] = id(value)
                            return True
                        except Exception as err:  # noqa: BLE001 - one unpicklable name must not abort the snapshot
                            skipped.append(
                                {"name": name, "reason": f"{type(err).__name__}: {_safe_str(err)[:200]}"}
                            )
                            new_ids[name] = id(value)
                            return True
                        new_ids[name] = id(value)
                        reason = _secret_skip_reason(name, value, blob, env_secrets)
                        if reason is not None:
                            skipped.append({"name": name, "reason": reason})
                            return True
                        if total + 12 + len(encoded) + len(blob) > max_bytes:
                            # Only reachable in prune mode, where the measurement cap ignores the budget.
                            skipped.append({"name": name, "reason": "exceeds aggregate snapshot size cap"})
                            return True
                        write_record(name, encoded, blob)
                        refreshed_now.append(name)
                        if _is_immutable_value(value):
                            new_immutables[name] = value
                        return True

                    entries: list[tuple[str, bytes, Any]] = []
                    for name in list(ns.keys()):
                        if _is_snapshot_excluded(name):
                            continue
                        value = ns.get(name, missing)
                        if value is missing:
                            # A background thread deleted the name after the key listing.
                            skipped.append({"name": name, "reason": "deleted during snapshot"})
                            continue
                        reason = _secret_skip_reason(name, value, None, env_secrets)
                        if reason is not None:
                            skipped.append({"name": name, "reason": reason})
                            continue
                        try:
                            encoded = name.encode("utf-8")
                        except UnicodeEncodeError as err:
                            # A lone-surrogate name (e.g. "\ud800") cannot ride the
                            # v2 record header; skip it like any other unserializable
                            # name instead of failing the whole snapshot.
                            skipped.append({"name": name, "reason": f"{type(err).__name__}: {_safe_str(err)[:200]}"})
                            continue
                        entries.append((name, encoded, value))

                    modules: list[tuple[str, bytes, Any]] = []
                    unchanged: list[tuple[str, bytes, Any]] = []
                    rebound: list[tuple[str, bytes, Any]] = []
                    same_object: list[tuple[str, bytes, Any]] = []
                    for entry in reversed(entries):
                        name, _encoded, value = entry
                        if isinstance(value, types.ModuleType) and _module_reference(value) is not None:
                            modules.append(entry)
                        elif trusted and name in index and memory.immutables.get(name, missing) is value:
                            unchanged.append(entry)
                        elif memory.ids.get(name) != id(value):
                            rebound.append(entry)
                        else:
                            same_object.append(entry)
                    same_object.sort(key=lambda entry: memory.refreshed.get(entry[0], -1))

                    cut: list[tuple[str, bytes, Any]] = []
                    for name, encoded, value in modules:
                        serialize(name, encoded, value, None)
                    for entry in rebound:
                        if not serialize(*entry, deadline):
                            cut.append(entry)
                    refresh_until = deadline
                    if deadline is not None and memory.partial:
                        share = (budget_ms or 0) / 1000 * _PARTIAL_REFRESH_SHARE
                        refresh_until = min(deadline, _snapshot_clock() + share)
                    for entry in same_object:
                        if not serialize(*entry, refresh_until):
                            cut.append(entry)
                    for entry in unchanged:
                        name, encoded, value = entry
                        if keep_committed(name, encoded, value, None):
                            new_ids[name] = id(value)
                            new_immutables[name] = value
                        elif not serialize(*entry, deadline):
                            cut.append(entry)
                    # Reported in namespace order (oldest binding first), as before the reordering.
                    position = {entry[0]: order for order, entry in enumerate(entries)}
                    cut.sort(key=lambda entry: position[entry[0]])
                    for name, encoded, value in cut:
                        # The budget ran out before this name: keep the committed record, if any.
                        if not keep_committed(name, encoded, value, _BUDGET_KEPT_REASON):
                            skipped.append({"name": name, "reason": _BUDGET_LOST_REASON})
                            stale.append({"name": name, "reason": _BUDGET_LOST_REASON})
                        if name in memory.ids:
                            # Still ordered as it was: a rebound name stays first in line.
                            new_ids[name] = memory.ids[name]
                    for name, blob in memory.failed_records.items():
                        if name in ns or name in offsets:
                            continue
                        encoded = name.encode("utf-8")
                        if total + 12 + len(encoded) + len(blob) > max_bytes:
                            skipped.append({"name": name, "reason": "exceeds aggregate snapshot size cap"})
                            continue
                        reason = _secret_skip_reason(name, None, blob, env_secrets)
                        if reason is not None:
                            skipped.append({"name": name, "reason": reason})
                            continue
                        write_record(name, encoded, blob)
                        stale.append({"name": name, "reason": _RESTORE_FAILED_KEPT_REASON})
            finally:
                # Closed before the commit replaces the file it reads (Windows refuses otherwise).
                source.close()
            saved.sort()
            pruned = sorted(name for name in oversized if name in ns) if prune_oversized else []
            manifest = {
                "version": 1,
                "savedNames": saved,
                "skipped": skipped,
                "pruned": pruned,
                "stale": stale,
                "bytes": total,
                "pythonVersion": sys.version.split()[0],
                "timestamp": datetime.datetime.now(datetime.timezone.utc).isoformat(),
            }
            stage = "manifest write"
            fh, manifest_tmp = stage_temp(manifest_path, "w")
            with fh:
                json.dump(manifest, fh)
        except BaseException as err:  # noqa: BLE001 - Exception -> error dict, rest propagates
            if not isinstance(err, Exception):
                raise  # e.g. KeyboardInterrupt: clean up (outer finally), then propagate
            return {"error": f"{stage} failed: {err}"}

        # A SIGINT-raised KeyboardInterrupt anywhere from the first commit through the
        # last cleanup removal would desync payload/manifest/namespace or misreport a
        # committed snapshot: park SIGINT until the end; it is consumed, see below.
        previous = signal.signal(signal.SIGINT, lambda signum, frame: parked.append(signum))
        handler_installed = True
        try:
            os.replace(tmp, path)
        except OSError as err:
            return {"error": f"write failed: {err}"}
        try:
            os.replace(manifest_tmp, manifest_path)
        except OSError as err:
            # Fail before the prune deletions so a bad manifest path never destroys state.
            return {"error": f"manifest write failed: {err}"}
        for name in pruned:
            ns.pop(name, None)
        try:
            memory.file_id = _file_id(os.stat(path))
        except OSError:
            memory.file_id = None
        memory.offsets = offsets
        memory.ids = new_ids
        memory.immutables = new_immutables
        memory.sequence += 1
        memory.refreshed = {name: sequence for name, sequence in memory.refreshed.items() if name in new_ids}
        for name in refreshed_now:
            memory.refreshed[name] = memory.sequence
        memory.partial = any(entry["reason"] in (_BUDGET_KEPT_REASON, _BUDGET_LOST_REASON) for entry in stale)
        memory.failed_records = {name: blob for name, blob in memory.failed_records.items() if name not in ns}
        _snapshot_memory = memory
        result = {"saved": saved, "skipped": skipped, "pruned": pruned, "stale": stale, "bytes": total}
        # Publish while still parked: a later KeyboardInterrupt into this task finds the committed result (see _handle_state).
        if committed is not None:
            committed.append(result)
    finally:
        # The one guaranteed cleanup point (unique owned names: after a successful
        # commit the renamed temps no longer exist, so this is a no-op). It runs with
        # SIGINT still parked; the nested finally makes the restore the guaranteed
        # last action even when cleanup itself fails.
        try:
            discard_temps()
        finally:
            if handler_installed:
                signal.signal(signal.SIGINT, previous)
                # The parked SIGINT is consumed, not re-raised: with the manifest committed and
                # the namespace pruned, the destructive snapshot has succeeded, and re-raising
                # would misreport it as failed and risk the host discarding the only copy of
                # the pruned variables. The interrupt targeted this now-complete request.
    return result


def _revive_with_live_globals(
    value: Any,
    ns: dict[str, Any],
    backfill: list[tuple[str, Any]] | None = None,
    memo: dict[int, Any] | None = None,
) -> Any:
    """Rebind restored __main__ callables onto the live namespace, collecting
    names their saved globals carry but ns lacks as backfill for the caller
    to apply at commit (live ns values always win)."""
    import functools

    if memo is None:
        memo = {}
    if id(value) in memo:
        return memo[id(value)]

    def revive(dep: Any) -> Any:
        return _revive_with_live_globals(dep, ns, backfill, memo)

    if isinstance(value, functools.partial):
        # No placeholder memo entry: a partial is immutable, so it could never be patched;
        # every cycle passes through a function, which is memoized before recursing.
        rebuilt = revive(value.func)
        changed = rebuilt is not value.func
        args = []
        keywords = {}
        for arg in value.args:
            revived = revive(arg)
            changed = changed or revived is not arg
            args.append(revived)
        for key, arg in value.keywords.items():
            revived = revive(arg)
            changed = changed or revived is not arg
            keywords[key] = revived
        if not changed:
            # An unchanged partial still carries its original attributes:
            # __main__ callables there would keep frozen snapshot globals, so
            # revive them in place. Memoize first — an attribute can cycle
            # back to this partial.
            memo[id(value)] = value
            value.__dict__.update({key: revive(attr) for key, attr in value.__dict__.items()})
            return value
        rebuilt_partial = functools.partial(rebuilt, *args, **keywords)
        # Memoize before the attribute walk: attributes can hold the partial
        # itself (a self-cycle or mutual partials), and unlike the function
        # branch below there is no outer memo entry yet. Once set, the
        # not-changed fast path also returns the rebuilt one.
        memo[id(value)] = rebuilt_partial
        rebuilt_partial.__dict__.update({key: revive(attr) for key, attr in value.__dict__.items()})
        return rebuilt_partial
    atoms = (int, float, str, bytes, bool, type(None))
    # dill loads __main__.__dict__ by reference, so a saved globals() IS the live ns: never walk it.
    if value is ns:
        return value
    if isinstance(value, (list, dict, set)):
        # Memoized before recursing and revived in place: cycles and identity come for free.
        # Skipping atoms keeps the walk over million-element containers near dill.loads cost.
        memo[id(value)] = value
        if isinstance(value, set):
            # Iterate a snapshot: discard+add during iteration would skip members.
            for item in list(value):
                revived = item if type(item) in atoms else revive(item)
                if revived is not item:
                    value.discard(item)
                    value.add(revived)
        elif isinstance(value, list):
            for key, item in enumerate(value):
                revived = item if type(item) in atoms else revive(item)
                if revived is not item:
                    value[key] = revived
        else:
            # Keys can be __main__ callables too: revive them, or lookups
            # through the dict keep observing frozen globals. The snapshot
            # tolerates the delete+reinsert a rebuilt key needs.
            for key, item in list(value.items()):
                revived = item if type(item) in atoms else revive(item)
                revived_key = key if type(key) in atoms else revive(key)
                if revived_key is not key:
                    del value[key]
                    value[revived_key] = revived
                elif revived is not item:
                    value[key] = revived
        return value
    if type(value) is tuple:
        items = tuple(item if type(item) in atoms else revive(item) for item in value)
        if all(new is old for new, old in zip(items, value)):
            items = value
        return memo.setdefault(id(value), items)
    if type(value) is frozenset:
        # Immutable: rebuild when any member revived (identity equality makes
        # the comparison exact — a rebuilt function never equals the original).
        items = frozenset(item if type(item) in atoms else revive(item) for item in value)
        if items == value:
            items = value
        return memo.setdefault(id(value), items)
    if not isinstance(value, types.FunctionType) or value.__module__ != "__main__":
        return value
    # Defaults and cell contents are revived only after the rebound function is memoized, so a
    # function reachable from its own defaults or closure resolves to it. Cells are revived in
    # place: holders this walk never sees (attribute-held siblings) must keep sharing them.
    rebound = types.FunctionType(value.__code__, ns, value.__name__, None, value.__closure__)
    memo[id(value)] = rebound
    if backfill is not None:
        for name, dep in value.__globals__.items():
            # Backfill never smuggles a name past the snapshot's exclusions.
            if name in ns or _is_snapshot_excluded(name) or name in _RESTORE_SKIP:
                continue
            backfill.append((name, revive(dep)))
    if value.__defaults__:
        rebound.__defaults__ = tuple(revive(dep) for dep in value.__defaults__)
    if value.__kwdefaults__:
        rebound.__kwdefaults__ = {key: revive(dep) for key, dep in value.__kwdefaults__.items()}
    for cell in value.__closure__ or ():
        if id(cell) in memo:
            continue
        memo[id(cell)] = cell
        try:
            contents = cell.cell_contents
        except ValueError:
            continue
        cell.cell_contents = revive(contents)
    rebound.__doc__ = value.__doc__
    rebound.__dict__.update({key: revive(attr) for key, attr in value.__dict__.items()})
    rebound.__annotations__ = value.__annotations__
    rebound.__qualname__ = value.__qualname__
    rebound.__module__ = value.__module__
    # PEP 695 generics carry their type params here on 3.12+; plain 3.11
    # functions lack the attribute entirely, hence the getattr guard.
    params = getattr(value, "__type_params__", None)
    if params is not None:
        rebound.__type_params__ = params
    return rebound


def _snapshot_unpickler(dill: Any) -> type:
    """Unpickler that never reopens a pickled file handle in this kernel.

    dill serializes a file object as its name (a path, or the fd NUMBER for a
    pipe/socket-backed file) plus its mode, and restore reopens it. A path
    saved with a 'w' mode reopens with O_TRUNC and zeroes the user's file on
    every restart (#3082); a saved closed fd number reopens and closes that
    number here, killing whatever owns the fd now (e.g. the event loop's
    self-pipe). Only the process-wide std streams are handed back; any other
    handle revives as a `ClosedFile` keeping its `name` and `mode`, so the
    value holding it (a dict of handles, an object with a log file) still
    restores.
    """
    from .closed_file import ClosedFile

    create_filehandle = dill._dill._create_filehandle
    std_streams = {"<stdin>", "<stdout>", "<stderr>"}

    def revive_filehandle(name: Any, mode: Any = "r", *args: Any) -> Any:
        if isinstance(name, str) and name in std_streams:
            return create_filehandle(name, mode, *args)
        return ClosedFile(name, mode)

    class GuardedUnpickler(dill.Unpickler):
        def find_class(self, module: str, name: str) -> Any:
            target = super().find_class(module, name)
            return revive_filehandle if target is create_filehandle else target

    return GuardedUnpickler


def _restore_state(
    ns: dict[str, Any],
    path: str,
    committed: list[dict[str, Any]] | None = None,
    max_bytes: int | None = None,
    max_variable_bytes: int | None = None,
) -> dict[str, Any]:
    global _snapshot_memory
    if not os.path.exists(path):
        return {"restored": [], "failed": [], "reason": "snapshot not found"}
    try:
        import dill
    except Exception as err:  # noqa: BLE001
        return {"error": f"dill unavailable: {err}"}
    unpickler = _snapshot_unpickler(dill)
    offsets: dict[str, tuple[int, int]] | None = None
    file_id: _FileId | None = None
    try:
        with open(path, "rb") as fh:
            if fh.read(len(_SNAPSHOT_MAGIC)) == _SNAPSHOT_MAGIC:
                offsets = _index_snapshot_records(
                    fh,
                    max_bytes if max_bytes is not None else DEFAULT_SNAPSHOT_MAX_BYTES,
                    (
                        max_variable_bytes
                        if max_variable_bytes is not None
                        else DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES
                    ),
                )
                payload = _read_indexed_records(fh, offsets)
                file_id = _file_id(os.fstat(fh.fileno()))
            else:
                # Legacy: one dill-pickled dict; old snapshot files must keep restoring.
                fh.seek(0)
                payload = unpickler(fh).load()
    except Exception as err:  # noqa: BLE001 - a corrupt snapshot yields an empty restore
        return {"error": f"load failed: {_safe_str(err)}"}
    if not isinstance(payload, dict):
        return {"error": "corrupt snapshot: not a dict"}

    staged: dict[str, Any] = {}
    failed: list[dict[str, str]] = []
    for name, blob in payload.items():
        if name in _RESTORE_SKIP:
            continue
        try:
            staged[name] = unpickler(io.BytesIO(blob)).load()
        except Exception as err:  # noqa: BLE001 - revive every other name regardless
            failed.append({"name": name, "reason": f"{type(err).__name__}: {_safe_str(err)[:200]}"})
    # Revive every staged name before parking: a failure must never abort the
    # apply halfway and leave the namespace half old, half new.
    prepared: dict[str, Any] = {}
    backfill: list[tuple[str, Any]] = []
    revive_failed: list[dict[str, str]] = []
    for name, value in staged.items():
        # The backfill entries a name's revival produced merge only if THAT
        # name revives: a failed revival adds nothing (its saved globals
        # would partially restore state the failure report says failed).
        name_backfill: list[tuple[str, Any]] = []
        try:
            prepared[name] = _revive_with_live_globals(value, ns, name_backfill)
        except Exception as err:  # noqa: BLE001 - one broken revival must not abort the restore
            revive_failed.append({"name": name, "reason": f"{type(err).__name__}: {_safe_str(err)[:200]}"})
            continue
        backfill.extend(name_backfill)
    result = {"restored": sorted(prepared), "failed": failed + revive_failed}
    # The snapshots after this restore start from the restored payload: its records, the restored
    # values' identities, and the records that did not revive here (kept until rebound).
    memory = _SnapshotMemory(path)
    if offsets is not None:
        memory.file_id = file_id
        memory.offsets = offsets
    for entry in result["failed"]:
        blob = payload.get(entry["name"])
        if isinstance(blob, (bytes, bytearray)):
            memory.failed_records[entry["name"]] = bytes(blob)
    # Park SIGINT across the whole apply so it is all-or-nothing; the parked interrupt is consumed by the commit (as in snapshot).
    previous = signal.signal(signal.SIGINT, lambda signum, frame: None)
    try:
        for name, value in prepared.items():
            ns[name] = value
            if offsets is not None:
                memory.ids[name] = id(value)
                memory.refreshed[name] = 0
                if _is_immutable_value(value):
                    memory.immutables[name] = value
        for name, value in backfill:
            # prepared names already sit in ns here: a restored value always beats backfill.
            if name not in ns:
                ns[name] = value
        _snapshot_memory = memory
        # Publish while still parked: a later KeyboardInterrupt into this task finds the committed result (see _handle_state).
        if committed is not None:
            committed.append(result)
    finally:
        signal.signal(signal.SIGINT, previous)
    return result


async def _handle_state(req: dict[str, Any], ns: dict[str, Any]) -> None:
    """Run snapshot/restore as an interruptible task and reply in the done event."""
    rid = req["id"]
    committed: list[dict[str, Any]] = []

    async def run() -> dict[str, Any]:
        if req["type"] == "snapshot":
            prune = req.get("prune_oversized", False)
            if not isinstance(prune, bool):
                return {"error": "prune_oversized must be a boolean"}
            for field in ("max_bytes", "max_variable_bytes", "budget_ms"):
                # Any present value must be a non-negative int; a JSON null is not a valid way to ask
                # for the default, and a negative cap would prune every user variable from ns.
                if field in req and (
                    isinstance(req[field], bool) or not isinstance(req[field], int) or req[field] < 0
                ):
                    return {"error": f"{field} must be a non-negative integer"}
            # realpath resolves symlinks, so aliased paths cannot silently clobber the payload.
            if os.path.realpath(req["path"]) == os.path.realpath(req["manifest_path"]):
                return {"error": "path and manifest_path must differ"}
            return _snapshot_state(
                ns,
                req["path"],
                req["manifest_path"],
                req.get("max_bytes", DEFAULT_SNAPSHOT_MAX_BYTES),
                req.get("max_variable_bytes", DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES),
                prune,
                committed,
                budget_ms=req.get("budget_ms"),
            )
        return _restore_state(
            ns,
            req["path"],
            committed,
            req.get("max_bytes", DEFAULT_SNAPSHOT_MAX_BYTES),
            req.get("max_variable_bytes", DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES),
        )

    assert _loop is not None
    # The span ends before the done frame; a failed outcome marks it "error".
    with trace.start_span("kernel.cell", **_span_attrs(req)) as span:
        task = _loop.create_task(run())
        outcome: tuple[str, Any, dict[str, Any] | None] | None = None
        try:
            outcome = await _run_guarded(task, rid, state=True)
            _finish_request(rid)  # no post-run repr/drain: close the interrupt window now
        except KeyboardInterrupt:
            # A finishing-targeted SIGINT can raise anywhere between _run_guarded's
            # finally publishing _finishing_rid and _finish_request clearing it; the
            # handler only raises once _finishing_rid is set, so the task is already
            # complete (destructively so for a pruning snapshot). Consume the
            # interrupt and report the task's real outcome; escaping to the backstop
            # would misreport a committed snapshot as failed.
            _finish_request(rid)
            if outcome is None:
                # The KeyboardInterrupt pre-empted _run_guarded's return: recover
                # the completed task's outcome with _run_guarded's failure mapping.
                try:
                    outcome = ("ok", task.result(), None)
                except asyncio.CancelledError as exc:
                    event = _interrupt_event(rid, exc) if _active["interrupted"] else _error_event(rid, exc)
                    outcome = ("error", None, event)
                except BaseException as exc:  # noqa: BLE001 - every request failure becomes an error event
                    outcome = ("error", None, _error_event(rid, exc))
        status, result, error = outcome
        if (
            committed
            and _active["interrupted"]
            and error is not None
            and error.get("ename") == "KeyboardInterrupt"
        ):
            # Recover only a protocol interrupt that landed after the commit; a user KeyboardInterrupt keeps interrupted reporting.
            status, result, error = "ok", committed[0], None
        reason: str | None = None
        if status != "ok":
            reason = "interrupted" if error and error.get("ename") == "KeyboardInterrupt" else (
                f"{error.get('ename')}: {error.get('evalue')}" if error else "failed"
            )
        elif "error" in result:
            reason = result["error"]
        if reason is not None:
            span.status, span.error = "error", reason
    if reason is not None:
        _send({"event": "done", "id": rid, "status": "error", "reason": reason})
        return
    if req["type"] == "snapshot":
        global _last_snapshot_target
        _last_snapshot_target = {
            "path": req["path"],
            "manifest_path": req["manifest_path"],
            "max_bytes": req.get("max_bytes", DEFAULT_SNAPSHOT_MAX_BYTES),
            "max_variable_bytes": req.get("max_variable_bytes", DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES),
        }
    _send({"event": "done", "id": rid, "status": "ok", **result})


# The EOF flush's serialization budget: three fifths of the host's 5 s graceful-shutdown deadline
# (pa-core `KERNEL_SHUTDOWN_TIMEOUT_MS`, after which the host kills this process), the same share
# the host gives its own debounced snapshots, so the commit and the exit still fit inside it.
_EOF_FLUSH_BUDGET_MS = 3_000


def _flush_final_snapshot(ns: dict[str, Any]) -> None:
    """EOF-only best-effort final snapshot before exit.

    The host died without a graceful dispose (crash, SIGKILL, worker exit
    path that skipped `shutdown`), so its debounced snapshots stop at the
    last one. Flush the current namespace to the last-known target so a
    resume revives state up to the EOF instead of up to the debounce.
    Atomic staging (temp + rename) means an interrupted flush leaves the
    previous payload intact, never a torn one.
    """
    target = _last_snapshot_target
    if target is None:
        return
    try:
        _snapshot_state(
            ns,
            target["path"],
            target["manifest_path"],
            target["max_bytes"],
            target["max_variable_bytes"],
            False,
            None,
            budget_ms=_EOF_FLUSH_BUDGET_MS,
        )
    except BaseException:  # noqa: BLE001 - never block or crash the shutdown path
        pass


def _list_names(ns: dict[str, Any]) -> list[str]:
    """User-defined top-level names, filtered like the snapshot (non-string keys included)."""
    return sorted(name for name in ns if not _is_snapshot_excluded(name))


async def _handle_list_names(req: dict[str, Any], ns: dict[str, Any]) -> None:
    _send({"event": "done", "id": req["id"], "status": "ok", "names": _list_names(ns)})


def _span_attrs(req: dict[str, Any]) -> dict[str, Any]:
    attrs: dict[str, Any] = {"kernel.request_id": req["id"]}
    if isinstance(req.get("type"), str):
        attrs["kernel.request_type"] = req["type"]
    return attrs


@contextlib.contextmanager
def _request_trace_scope(req: dict[str, Any]) -> Iterator[None]:
    """Adopt the request's ``traceparent`` (when valid) while it is handled.

    Only execute/snapshot/restore are traced. A missing or malformed value is
    ignored, never a protocol error: hosts predating trace propagation keep
    working, and the request then becomes a child of whatever context the
    kernel inherited (``TRACEPARENT`` at startup) or a fresh trace.
    """
    if req.get("type") not in _TRACED_REQUESTS:
        yield
        return
    request_token = _trace_request.set(req["id"])
    parent = trace.parse_traceparent(req.get("traceparent"))
    trace_token = trace.set_current(parent) if parent is not None else None
    try:
        yield
    finally:
        if trace_token is not None:
            trace.reset(trace_token)
        _trace_request.reset(request_token)


async def _handle_mcp_status(req: dict[str, Any], ns: dict[str, Any]) -> None:
    from . import mcp as mcp_mod

    servers = req.get("servers")
    if not isinstance(servers, list) or not all(isinstance(name, str) for name in servers):
        raise ValueError("mcp_status requires a list of server names")
    timeout_ms = req.get("timeout_ms", 10_000)
    if isinstance(timeout_ms, bool) or not isinstance(timeout_ms, (int, float)) or timeout_ms <= 0:
        raise ValueError("mcp_status timeout_ms must be a positive number")
    connections = await mcp_mod.status(servers, float(timeout_ms))
    _send({"event": "done", "id": req["id"], "status": "ok", "connections": connections})


async def _handle_request(
    handler: Callable[[dict[str, Any], dict[str, Any]], Awaitable[None]],
    req: dict[str, Any],
    ns: dict[str, Any],
) -> None:
    # Backstop: one broken request (e.g. RecursionError in compile) fails alone, never the serve loop.
    try:
        with _request_trace_scope(req):
            await handler(req, ns)
    except BaseException as exc:  # noqa: BLE001 - any per-request failure becomes error+done
        rid = req["id"]
        with _interrupt_lock:
            # Only a still-inflight request (never reached _run_guarded, e.g. compile
            # failure) owns a parked interrupt; after _run_guarded finished it, a parked
            # "any" belongs to the next request and must survive.
            if rid in _inflight:
                _consume_pending_interrupt(rid)
            _finish_locked(rid)
        _send(_error_event(rid, exc))
        _send({"event": "done", "id": rid, "status": "error"})


async def _mcp_status_lane(req: dict[str, Any], ns: dict[str, Any]) -> None:
    """One dedicated-lane `mcp_status` request.

    The failure shape mirrors `_handle_request`'s backstop (one broken
    request fails alone, never the lane, never the serve loop); a
    shutdown cancellation is silent by design — the host is already
    tearing the kernel down and owns the deadline.
    """
    try:
        await _handle_mcp_status(req, ns)
    except asyncio.CancelledError:
        raise
    except BaseException as exc:  # noqa: BLE001 - one broken lane request fails alone
        rid = req["id"]
        try:
            _send(_error_event(rid, exc))
            _send({"event": "done", "id": rid, "status": "error"})
        except BaseException:
            pass


def _spawn_mcp_status_lane(req: dict[str, Any], ns: dict[str, Any]) -> None:
    """Hand one `mcp_status` request to the dedicated lane.

    `mcp_status` opens and lists the configured generic servers (the eager
    background settle and the connections view both ride it), and a slow or
    unreachable server can hold it for the whole per-server timeout. Awaiting
    it inline on the execution queue would park the user's first python cell
    behind a server handshake that no cell asked for (finding: the eager
    settle must never contend with the user's first-turn path; the join point
    stays at first use through the registry's per-server locks). The lane task
    runs on the same loop (the registry dispatch joins concurrent listings
    and an early user call onto the same in-flight open), so ordering between
    cells is untouched — only status work stops occupying the cell queue.
    """
    task = asyncio.get_running_loop().create_task(_mcp_status_lane(req, ns))
    _mcp_status_tasks.add(task)
    task.add_done_callback(_mcp_status_tasks.discard)


async def _serve(queue: asyncio.Queue[dict[str, Any]], ns: dict[str, Any]) -> None:
    while True:
        req = await queue.get()
        # A cell (or a snapshot-restored prior handler) may have rebound SIGINT; the
        # protocol handler must own it before each request. Mid-cell rebinds remain
        # that cell's own problem for that cell only.
        signal.signal(signal.SIGINT, _sigint_handler)
        rtype = req.get("type")
        if rtype == "shutdown":
            rid = req.get("id")
            if req.get("eof"):
                # Host stdin closed without a shutdown request: the host
                # process is gone, so this is the last chance to persist.
                _flush_final_snapshot(ns)
            # The dedicated MCP status lane goes first: a still-listing
            # status request is cancelled (bounded, silent) so no lane task
            # outlives the loop under the host's 5s shutdown deadline.
            if _mcp_status_tasks:
                for task in list(_mcp_status_tasks):
                    task.cancel()
                await asyncio.wait(set(_mcp_status_tasks), timeout=1.0)
                _mcp_status_tasks.clear()
            # MCP connections are host-owned and outlive this kernel: nothing to close here.
            # Kill live bash children now; atexit would wait on parked executor threads.
            _kill_live_handles()
            if isinstance(rid, str):
                _send({"event": "done", "id": rid, "status": "ok"})
            return
        if rtype == "execute":
            await _handle_request(_handle_execute, req, ns)
        elif rtype in ("snapshot", "restore"):
            await _handle_request(_handle_state, req, ns)
        elif rtype == "list_names":
            await _handle_request(_handle_list_names, req, ns)
        elif rtype == "mcp_status":
            # The dedicated lane (see `_spawn_mcp_status_lane`): status/open
            # work never occupies the execution queue.
            _spawn_mcp_status_lane(req, ns)


def _handle_bash_activity(req: dict[str, Any]) -> None:
    """Out-of-band: a running cell must not block inspection or cancellation."""
    from .bash import activity_request

    rid = req["id"]
    try:
        response = activity_request(req["action"], req.get("activityId"), req.get("lines", 50))
        frame = {"event": "done", "id": rid, "status": "ok", **response}
        _cap_bash_activity_frame(frame)
        _send(frame)
    except (KeyError, ValueError) as exc:
        _send({"event": "done", "id": rid, "status": "error", "reason": str(exc)})


def _cap_bash_activity_frame(frame: dict[str, Any]) -> None:
    """Keep the serialized response under the 16 KiB wire cap.

    json escaping can expand one character to six bytes (uXXXX-style), so
    the byte slices in `activity_request` cannot bound the frame alone. Trim
    from the oldest end: a tail keeps its newest lines, a list keeps its
    newest rows.
    """
    tail = frame.get("tail")
    if isinstance(tail, str):
        while len(json.dumps(frame)) > 16_384:
            excess = len(json.dumps(frame)) - 16_384
            keep = max(0, len(tail) - excess // 6 - 1)
            if keep >= len(tail):
                # The frame cannot fit no matter how the payload shrinks
                # (oversized request metadata): emit the smallest frame
                # instead of looping forever on the reader thread.
                frame["tail"] = ""
                break
            tail = tail[-keep:] if keep else ""
            frame["tail"] = tail
        return
    rows = frame.get("activities")
    while len(json.dumps(frame)) > 16_384 and isinstance(rows, list) and len(rows) > 1:
        victim = next(
            (index for index, row in enumerate(rows) if row.get("status") != "running"),
            0,
        )
        rows.pop(victim)



_REQUIRED_FIELDS = {
    "execute": ("id", "code"),
    "snapshot": ("id", "path", "manifest_path"),
    "restore": ("id", "path"),
    "list_names": ("id",),
    # mcp_status's server list is a JSON array, so only its id is a
    # string-required field; the handler validates the list itself.
    "mcp_status": ("id",),
    "bash_activity": ("id", "action"),
    "plan_guard": ("id", "token"),
    "shutdown": (),
}


PlanGuardController = Callable[[str, bool, list[str], list[str]], bool]


def _handle_plan_guard(req: dict[str, Any], controller: PlanGuardController | None) -> None:
    """Out-of-band: plan mode must apply even while a cell runs."""
    rid = req["id"]
    enabled = req.get("enabled")
    roots = req.get("writable_roots", [])
    protected = req.get("protected_roots", [])
    if not isinstance(enabled, bool):
        _send({"event": "done", "id": rid, "status": "error", "reason": "plan_guard enabled must be a boolean"})
        return
    for field, value in (("writable_roots", roots), ("protected_roots", protected)):
        if not isinstance(value, list) or not all(isinstance(root, str) for root in value):
            _send({"event": "done", "id": rid, "status": "error", "reason": f"plan_guard {field} must be strings"})
            return
    if controller is None:
        _send({"event": "done", "id": rid, "status": "error", "reason": "plan guard is unavailable"})
        return
    try:
        now = controller(req["token"], enabled, roots, protected)
    except Exception as exc:  # noqa: BLE001 - every failure answers the host
        _send({"event": "done", "id": rid, "status": "error", "reason": f"{type(exc).__name__}: {_safe_str(exc)}"})
        return
    _send({"event": "done", "id": rid, "status": "ok", "enabled": now})


def _protocol_error(message: str) -> None:
    _send({"event": "error", "id": None, "ename": "ProtocolError", "evalue": message, "traceback": []})


def _handle_request_line(
    raw: bytes,
    queue: asyncio.Queue[dict[str, Any]],
    plan_guard_controller: PlanGuardController | None = None,
) -> None:
    assert _loop is not None
    req = json.loads(raw)
    if not isinstance(req, dict):
        raise ValueError("request is not a JSON object")
    rtype = req.get("type")
    if rtype == "interrupt":
        if "id" in req and not isinstance(req["id"], str):
            _protocol_error("interrupt request id must be a string")
            return
        _request_interrupt(req.get("id"))
        return
    if rtype == "detach":
        if "id" in req and not isinstance(req["id"], str):
            _protocol_error("detach request id must be a string")
            return
        # Like interrupt, outside the cell FIFO; applied on the loop thread, so
        # a cell that blocks the loop cannot be moved (the frame goes stale).
        _loop.call_soon_threadsafe(_request_detach, req.get("id"), time.monotonic())
        return
    if rtype == "host_reply":
        # Bypass the FIFO queue: the awaiting cell IS the in-flight
        # execute, so a queued reply would deadlock behind it.
        rid = req.get("id")
        data = req.get("data")
        if isinstance(rid, str) and isinstance(data, dict):
            _resolve_host_reply(rid, data)
        else:
            _protocol_error("host_reply request needs string id and dict data")
        return
    if not isinstance(rtype, str) or rtype not in _REQUIRED_FIELDS:
        _protocol_error(f"unknown request type: {rtype!r}")
        return
    missing = [f for f in _REQUIRED_FIELDS[rtype] if not isinstance(req.get(f), str)]
    if missing:
        _protocol_error(f"{rtype} request needs string fields: {', '.join(missing)}")
        return
    if rtype == "bash_activity":
        if req["action"] not in ("list", "tail", "kill"):
            _protocol_error("unknown bash activity action")
            return
        if req["action"] != "list" and not isinstance(req.get("activityId"), str):
            _protocol_error("bash activity tail/kill requires string activityId")
            return
        if len(req["id"]) > 256 or len(req.get("activityId") or "") > 256:
            # Frame metadata rides every response: an unbounded id would
            # leave no room for the capped payload.
            _protocol_error("bash activity ids must stay under 256 characters")
            return
        # Like host_reply, this bypasses the cell FIFO. Handles remain owned
        # by the runtime, not by an arbitrary PID supplied by the client.
        _handle_bash_activity(req)
        return
    if rtype == "plan_guard":
        if len(req["id"]) > 256:
            _protocol_error("plan_guard ids must stay under 256 characters")
            return
        # The token reaches only the controller the runtime claimed at
        # startup; the frame never enters the cell queue or any namespace.
        _handle_plan_guard(req, plan_guard_controller)
        return
    if rtype in ("execute", "snapshot", "restore"):
        with _interrupt_lock:
            # A reused in-flight id would corrupt interrupt/finish bookkeeping.
            duplicate = req["id"] in _inflight
            if not duplicate:
                _inflight.add(req["id"])
        # The protocol write can block on backpressure: never send under the lock.
        if duplicate:
            _protocol_error(f"duplicate in-flight request id: {req['id']!r}")
            return
    if rtype == "shutdown":
        # No host reply follows a shutdown; a cell awaiting host_request
        # must fail now or it would block _serve from ever consuming this.
        _fail_blocking_host_requests()
        _loop.call_soon_threadsafe(_fail_pending_host_requests)
    _loop.call_soon_threadsafe(queue.put_nowait, req)


def _read_requests(
    stdin_fd: int,
    queue: asyncio.Queue[dict[str, Any]],
    plan_guard_controller: PlanGuardController | None = None,
) -> None:
    assert _loop is not None
    with os.fdopen(stdin_fd, "rb") as stream:
        for raw in stream:
            raw = raw.strip()
            if not raw:
                continue
            try:
                # The whole per-line handling sits inside the backstop: hostile
                # input (RecursionError from pathological nesting, unhashable
                # field types, ...) must never kill the reader thread.
                _handle_request_line(raw, queue, plan_guard_controller)
            except BaseException as err:  # noqa: BLE001
                _protocol_error(f"{type(err).__name__}: {_safe_str(err)}")
    # Host closed stdin: shut the runtime down. The marker distinguishes
    # this from the host's explicit shutdown request (which runs after the
    # host flushed its own final snapshot, so no runtime-side flush runs).
    _fail_blocking_host_requests()
    _loop.call_soon_threadsafe(_fail_pending_host_requests)
    _loop.call_soon_threadsafe(queue.put_nowait, {"type": "shutdown", "eof": True})


def _resolve_owner_pid() -> int:
    raw = os.environ.get("PRIME_AGENT_KERNEL_OWNER_PID", "")
    try:
        owner = int(raw)
    except ValueError:
        owner = 0
    return owner if owner > 0 else os.getppid()


def _owner_alive_posix(owner: int, initial_ppid: int) -> bool:
    # Reparenting is the race-free parent-death signal when the owner is the
    # parent; the kill-0 probe covers an env-designated non-parent owner.
    if initial_ppid == owner and os.getppid() != initial_ppid:
        return False
    try:
        os.kill(owner, 0)
    except ProcessLookupError:
        return False
    except OSError:
        pass  # EPERM etc.: alive but unprobeable
    return True


# pidfd_open(2) is 434 on every Linux architecture that uses the generic
# syscall table (x86_64, aarch64, riscv64, ...); alpha differs and simply
# takes the polling fallback.
_SYS_PIDFD_OPEN = 434


def _pidfd_open(pid: int) -> int:
    """os.pidfd_open, or the raw syscall when this CPython build lacks it.

    Some CPython builds (e.g. the standalone 3.11 interpreters uv installs)
    omit os.pidfd_open even on kernels that support it; without this the
    watchdog would poll every 30 s and outlive a dead owner by that long.
    """
    if hasattr(os, "pidfd_open"):
        return os.pidfd_open(pid)
    if not sys.platform.startswith("linux") or platform.machine() == "alpha":
        raise AttributeError("pidfd_open is unavailable")
    libc = ctypes.CDLL(None, use_errno=True)
    fd = libc.syscall(_SYS_PIDFD_OPEN, ctypes.c_int(pid), ctypes.c_uint(0))
    if fd < 0:
        err = ctypes.get_errno()
        if err == errno.ESRCH:
            raise ProcessLookupError(err, os.strerror(err))
        raise OSError(err, os.strerror(err))
    return fd


def _wait_owner_posix(owner: int, initial_ppid: int) -> None:
    # Blocks until the owner exits: the OS exit notification (kqueue NOTE_EXIT
    # on macOS/BSD, a pidfd on Linux) wakes this thread once, with no polling.
    # Registration binds whichever process holds the pid right now, so the
    # liveness check after it catches a parent owner that died (and whose pid
    # may be reused) before the watch existed.
    try:
        if hasattr(select, "kqueue"):
            kq = select.kqueue()
            # max_events=0 makes a registration error raise (ESRCH for a gone
            # owner) instead of arriving as an EV_ERROR event.
            kq.control(
                [select.kevent(owner, select.KQ_FILTER_PROC, select.KQ_EV_ADD, select.KQ_NOTE_EXIT)],
                0,
                0,
            )
            wait_for_exit = functools.partial(kq.control, None, 1)
        else:
            poller = select.poll()
            poller.register(_pidfd_open(owner), select.POLLIN)
            wait_for_exit = poller.poll
    except ProcessLookupError:
        return  # already gone
    except (AttributeError, OSError):
        # Slow fallback, only where exit notification is unavailable: Linux
        # before 5.3, a seccomp filter denying pidfd_open, a CPython built
        # without os.pidfd_open.
        while _owner_alive_posix(owner, initial_ppid):
            time.sleep(30.0)
        return
    if _owner_alive_posix(owner, initial_ppid):
        wait_for_exit()


def _wait_owner_windows(owner: int) -> None:
    # Blocks until the owner exits. os.kill(pid, 0) on Windows TERMINATES the
    # target, so a SYNCHRONIZE handle wait is the only sound probe.
    from ctypes import wintypes

    SYNCHRONIZE = 0x00100000
    INFINITE = 0xFFFFFFFF
    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    k32.OpenProcess.restype = wintypes.HANDLE
    k32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
    k32.WaitForSingleObject.restype = wintypes.DWORD
    k32.CloseHandle.argtypes = [wintypes.HANDLE]
    k32.CloseHandle.restype = wintypes.BOOL
    handle = k32.OpenProcess(SYNCHRONIZE, False, owner)
    if not handle:
        return  # already gone (or unprobeable): exit rather than run ownerless
    try:
        k32.WaitForSingleObject(handle, INFINITE)
    finally:
        k32.CloseHandle(handle)


def _owner_watchdog(owner: int, initial_ppid: int) -> None:
    if os.name == "nt":
        _wait_owner_windows(owner)
    else:
        _wait_owner_posix(owner, initial_ppid)
    # Event-loop-independent by design: a synchronous cell monopolizes the
    # loop, so the queued EOF shutdown can never run; hard-exit from here.
    try:
        _kill_live_handles()
    except BaseException:  # noqa: BLE001
        pass
    os._exit(1)


def _start_owner_watchdog() -> None:
    threading.Thread(
        target=_owner_watchdog, args=(_resolve_owner_pid(), os.getppid()), daemon=True
    ).start()


_pump_out: _Pump
_pump_err: _Pump


def _setup_fds() -> int:
    """Reserve stdout for the protocol; route fds 1/2 through captured pipes.

    The host's stderr pipe survives as a tee target: every raw byte that lands
    on fd 2 is also copied there (drain tokens excluded), so a native crash's
    last words reach the host's kernel stderr log even when the kernel dies
    before its pump ships them as protocol events. No threads may exist yet:
    the tee is a forked process.
    """
    global _protocol_fd, _pump_out, _pump_err, _host_stderr_fd
    _protocol_fd = os.dup(1)
    os.set_inheritable(_protocol_fd, False)
    # The protocol writer's own diagnostic channel to the host's stderr (the
    # tee below takes ownership of its separate copy).
    _host_stderr_fd = os.dup(2)
    os.set_inheritable(_host_stderr_fd, False)
    host_err = os.dup(2)
    os.set_inheritable(host_err, False)
    # Only a pipe/socket can fill up and stall the tee; a tty shares its open
    # file description with the shell, so its blocking mode must not change.
    with contextlib.suppress(OSError, ValueError):
        mode = os.fstat(host_err).st_mode
        if stat.S_ISFIFO(mode) or stat.S_ISSOCK(mode):
            os.set_blocking(host_err, False)
    err_r, err_w = os.pipe()
    err_r, err_tee = _start_stderr_tee(err_r, err_w, host_err)
    out_r, out_w = os.pipe()
    os.dup2(out_w, 1)
    os.dup2(err_w, 2)
    os.close(out_w)
    os.close(err_w)
    sys.stdout = _TaggedWriter("stdout", fallback_fd=os.dup(1))
    sys.stderr = _TaggedWriter("stderr", fallback_fd=os.dup(2))
    stdin_fd = os.dup(0)
    devnull = os.open(os.devnull, os.O_RDONLY)
    os.dup2(devnull, 0)
    os.close(devnull)
    sys.stdin = open(os.devnull, "r")  # user input() sees EOF, never protocol frames
    _pump_out = _Pump(out_r, 1, "stdout")
    _pump_err = _Pump(err_r, 2, "stderr", tee_fd=err_tee)
    return stdin_fd


def main() -> None:
    global _loop, _serve_task
    stdin_fd = _setup_fds()
    _start_owner_watchdog()

    # The host launches `python -P -m rlm.repl`, so the project cwd is not
    # sys.path[0] and a repo-local `rlm/`, `dill.py` or stdlib-named module
    # cannot shadow the runtime. Project modules stay importable from cells,
    # at the lowest priority (after the stdlib and site-packages).
    project_dir = os.getcwd()
    if project_dir not in sys.path:
        sys.path.append(project_dir)

    # Alias the executing module so an in-cell `from rlm.repl import emit`
    # binds the live module, not a second copy.
    sys.modules.setdefault("rlm.repl", sys.modules[__name__])
    # A real __main__ module makes dill pickle user functions/classes by value.
    user_module = types.ModuleType("__main__")
    user_module.__dict__["__builtins__"] = __builtins__
    sys.modules["__main__"] = user_module
    # After the runtime's own imports: cells' file opens feed the host's
    # changed-file reminders (`fileAccess` on the done frame).
    file_access.install()

    # Trace context: an external TRACEPARENT seeds the root the serve task
    # copies at creation; finished spans ship as trace events on the stream.
    inherited = trace.from_env()
    if inherited is not None:
        trace.set_current(inherited)
    trace.set_span_emitter(_emit_span)

    _loop = asyncio.new_event_loop()
    asyncio.set_event_loop(_loop)
    queue: asyncio.Queue[dict[str, Any]] = asyncio.Queue()
    signal.signal(signal.SIGINT, _sigint_handler)
    # Claimed before any cell can run: the one plan-mode controller lives only
    # in the reader thread, which answers the host's `plan_guard` frames.
    plan_guard_controller = plan_guard.claim_host_controller()
    threading.Thread(
        target=_read_requests, args=(stdin_fd, queue, plan_guard_controller), daemon=True
    ).start()

    _send({"event": "ready", "protocol": PROTOCOL_VERSION, "python": platform.python_version()})

    _serve_task = _loop.create_task(_serve(queue, user_module.__dict__))
    # A KeyboardInterrupt escaping a cell or background task stops
    # run_until_complete; the interrupt is already recorded, so resume serving.
    while not _serve_task.done():
        try:
            _loop.run_until_complete(_serve_task)
        except KeyboardInterrupt:
            continue
    _loop.close()


if __name__ == "__main__":
    main()
