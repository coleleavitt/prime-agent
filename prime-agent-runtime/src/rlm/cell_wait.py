"""The cell sleep guard: a cell that waits in the foreground is refused
before it runs.

Claude Code has no in-turn wait: a long job runs in the background and its
completion notice wakes the session, and a ``sleep N`` (N >= 25) Bash command
is refused (prime-agent's ``bash()`` guard adds polling loops). A Python cell
can wait the same way with ``asyncio.sleep`` / ``time.sleep``, which holds the
turn open until the cell is moved to the background and then reports twice.
This guard applies the ``bash()`` sleep rules to the cell's own code:

- a sleep of 25 s or more;
- any sleep inside ``while True`` (or another always-true test);
- a sleep of 10 s or more inside any other ``while`` or ``for`` loop, or a
  ``for`` over ``range(<literals>)`` whose iterations times the sleep reach
  60 s.

Only code the cell runs itself counts: a sleep inside a function, a lambda or
a class body (a background task's poller) passes. ``# pa: allow-sleep`` in
the cell, or ``PI_BASH_ALLOW_SLEEP=1`` when the kernel started, lets a
deliberate wait through.
"""

from __future__ import annotations

import ast

ALLOW_MARKER = "# pa: allow-sleep"

_LEADING_LIMIT = 25.0
_LOOP_STEP_LIMIT = 10.0
_LOOP_BUDGET = 60.0
_NOT_RUN_HERE = (ast.FunctionDef, ast.AsyncFunctionDef, ast.Lambda, ast.ClassDef)


def _sleep_seconds(node: ast.AST) -> float | None:
    """The literal seconds of a ``sleep(N)`` call (``asyncio.sleep``,
    ``time.sleep``, a bare ``sleep``); 0.0 for a sleep whose length is not a
    literal; None for anything else."""
    if not isinstance(node, ast.Call):
        return None
    func = node.func
    name = (
        func.attr
        if isinstance(func, ast.Attribute)
        else func.id
        if isinstance(func, ast.Name)
        else None
    )
    if name != "sleep":
        return None
    if (
        node.args
        and isinstance(node.args[0], ast.Constant)
        and isinstance(node.args[0].value, (int, float))
    ):
        if isinstance(node.args[0].value, bool):
            return 0.0
        return float(node.args[0].value)
    return 0.0


def _sleeps(statements: list[ast.stmt]) -> list[float]:
    """Every sleep the statements run themselves (functions, lambdas and
    classes they define are not run here)."""
    found: list[float] = []

    def visit(node: ast.AST) -> None:
        if isinstance(node, _NOT_RUN_HERE):
            return
        seconds = _sleep_seconds(node)
        if seconds is not None:
            found.append(seconds)
        for child in ast.iter_child_nodes(node):
            visit(child)

    for statement in statements:
        visit(statement)
    return found


def _always_true(test: ast.expr) -> bool:
    return isinstance(test, ast.Constant) and bool(test.value)


def _range_iterations(iterable: ast.expr) -> int | None:
    """The iterations of ``range(<int literals>)``, else None."""
    if not (
        isinstance(iterable, ast.Call)
        and isinstance(iterable.func, ast.Name)
        and iterable.func.id == "range"
    ):
        return None
    values = [
        arg.value
        for arg in iterable.args
        if isinstance(arg, ast.Constant) and isinstance(arg.value, int)
    ]
    if len(values) != len(iterable.args) or not 1 <= len(values) <= 3:
        return None
    return len(range(*values))


def _seconds(value: float) -> str:
    return f"{value:g}s"


def _loop_refusal(loop: ast.While | ast.For | ast.AsyncFor) -> str | None:
    sleeps = _sleeps(loop.body)
    if not sleeps:
        return None
    step = max(sleeps)
    if isinstance(loop, ast.While):
        if _always_true(loop.test):
            return "a `while True` loop that sleeps"
        if step >= _LOOP_STEP_LIMIT:
            return f"a polling loop that sleeps {_seconds(step)} per pass"
        return None
    iterations = _range_iterations(loop.iter)
    if iterations is not None:
        if iterations * step >= _LOOP_BUDGET:
            return f"a loop of {iterations} passes sleeping {_seconds(step)} each ({_seconds(iterations * step)})"
        return None
    if step >= _LOOP_STEP_LIMIT:
        return f"a loop that sleeps {_seconds(step)} per pass"
    return None


def refusal(tree: ast.Module, code: str, *, bypass: bool = False) -> str | None:
    """Why the cell is refused, or None when it runs."""
    if bypass or ALLOW_MARKER in code:
        return None
    reason: str | None = None

    def visit(node: ast.AST) -> None:
        nonlocal reason
        if reason is not None or isinstance(node, _NOT_RUN_HERE):
            return
        if isinstance(node, (ast.While, ast.For, ast.AsyncFor)):
            reason = _loop_refusal(node)
            if reason is not None:
                return
        else:
            seconds = _sleep_seconds(node)
            if seconds is not None and seconds >= _LEADING_LIMIT:
                reason = f"a {_seconds(seconds)} sleep"
                return
        for child in ast.iter_child_nodes(node):
            visit(child)

    for statement in tree.body:
        visit(statement)
    if reason is None:
        return None
    return (
        f"Refused: this cell waits in the foreground ({reason}), which holds the turn open. "
        "If the only work left is waiting for a background job, cell or monitor, end your turn now "
        "(reply, or `await rlm.end_turn()`): its completion notice wakes you. A job an earlier cell started "
        "is read with `await bash.wait(pid)` once it finished; `rlm.monitor` follows a command's output. "
        f"Add `{ALLOW_MARKER}` to the cell for a deliberate wait."
    )
