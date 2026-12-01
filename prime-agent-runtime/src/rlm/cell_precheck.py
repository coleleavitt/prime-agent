"""Static checks of a cell before it runs, for the slips that recur across
sessions (mined 2026-12-01 from 577 prime-agent sessions): a missing stdlib
import (177 sessions), and calls to kernel APIs that do not exist.

Two kinds of result:

- **imports**: an unqualified name that is a stdlib module the cell uses but
  never binds, and the namespace does not hold either (`os`, `json`, `re`,
  ...). The kernel imports it before the cell runs and says so, instead of
  failing with a NameError the model then fixes in the next turn.
- **refusal**: a call that is certain to fail (an `agent_observe` function that
  does not exist). The cell does not run; the message names the right call.

Never raises: a check that breaks must not block a cell.
"""

from __future__ import annotations

import ast
import builtins
from dataclasses import dataclass, field
from typing import Any

# Stdlib modules the agent reaches for unqualified. Only these are imported
# on its behalf: a name that is also a common variable (`time` aside, which is
# nearly always the module) stays out.
AUTO_IMPORTS: dict[str, str] = {
    "os": "import os",
    "sys": "import sys",
    "json": "import json",
    "re": "import re",
    "time": "import time",
    "math": "import math",
    "shutil": "import shutil",
    "subprocess": "import subprocess",
    "itertools": "import itertools",
    "functools": "import functools",
    "collections": "import collections",
    "datetime": "import datetime",
    "tempfile": "import tempfile",
    "textwrap": "import textwrap",
    "difflib": "import difflib",
    "hashlib": "import hashlib",
    "base64": "import base64",
    "sqlite3": "import sqlite3",
    "Path": "from pathlib import Path",
    "Counter": "from collections import Counter",
    "defaultdict": "from collections import defaultdict",
}

# agent_observe's real functions; anything else on it is a slip (the
# `observe` / `observe_agent` spellings alone failed 379 times).
_AGENT_OBSERVE_FUNCTIONS = ("list_agents", "get_agent", "recent_messages")


@dataclass
class Precheck:
    """What the kernel does before running a cell."""

    imports: list[str] = field(default_factory=list)
    refusal: str | None = None


def _bound_names(tree: ast.AST) -> set[str]:
    """Every name the cell binds anywhere (assignment, import, def, loop, ...)."""
    bound: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Name) and isinstance(node.ctx, (ast.Store, ast.Del)):
            bound.add(node.id)
        elif isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            bound.add(node.name)
        elif isinstance(node, (ast.Import, ast.ImportFrom)):
            for alias in node.names:
                bound.add((alias.asname or alias.name).split(".")[0])
        elif isinstance(node, ast.arg):
            bound.add(node.arg)
        elif isinstance(node, ast.ExceptHandler) and node.name:
            bound.add(node.name)
        elif isinstance(node, (ast.MatchAs, ast.MatchStar)) and node.name:
            bound.add(node.name)
    return bound


def _loaded_names(tree: ast.AST) -> set[str]:
    return {
        node.id for node in ast.walk(tree) if isinstance(node, ast.Name) and isinstance(node.ctx, ast.Load)
    }


# Exception names whose handler already catches an AttributeError, so a
# cell that guards the call itself must run.
_CATCHES_ATTRIBUTE_ERROR = frozenset({"AttributeError", "Exception", "BaseException"})


def _handler_catches(handler: ast.ExceptHandler) -> bool:
    caught = handler.type
    if caught is None:
        return True
    names = caught.elts if isinstance(caught, ast.Tuple) else [caught]
    return any(isinstance(name, ast.Name) and name.id in _CATCHES_ATTRIBUTE_ERROR for name in names)


def _guarded_nodes(tree: ast.AST) -> set[int]:
    """Ids of every node inside a `try` body whose handlers catch an
    AttributeError: the cell handles that failure itself."""
    guarded: set[int] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Try) and any(_handler_catches(h) for h in node.handlers):
            for statement in node.body:
                guarded.update(id(inner) for inner in ast.walk(statement))
    return guarded


def _api_refusal(tree: ast.AST) -> str | None:
    guarded = _guarded_nodes(tree)
    for node in ast.walk(tree):
        if not isinstance(node, ast.Attribute) or id(node) in guarded:
            continue
        base = node.value
        if isinstance(base, ast.Name) and base.id == "agent_observe" and node.attr not in _AGENT_OBSERVE_FUNCTIONS:
            if node.attr.startswith("_") or node.attr in ("Any", "annotations", "host_request"):
                continue
            return (
                f"agent_observe.{node.attr} does not exist. agent_observe has "
                "list_agents(), get_agent(target) and recent_messages(target, limit=8, max_chars=800) "
                "(max_chars 80-2000, limit 1-50). The cell did not run."
            )
    return None


def check(tree: ast.AST, namespace: dict[str, Any]) -> Precheck:
    """The precheck of a parsed cell against the live namespace."""
    result = Precheck()
    try:
        result.refusal = _api_refusal(tree)
        if result.refusal is not None:
            return result
        missing = _loaded_names(tree) - _bound_names(tree)
        for name in sorted(missing):
            if name in AUTO_IMPORTS and name not in namespace and not hasattr(builtins, name):
                result.imports.append(AUTO_IMPORTS[name])
    except Exception:  # noqa: BLE001 - a broken check must never block a cell
        return Precheck()
    return result
