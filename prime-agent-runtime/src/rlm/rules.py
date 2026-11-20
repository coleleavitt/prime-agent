"""The rule store: checks that refuse or flag code, commands and cells.

``rlm.rules.search(query)`` finds rules (why a pattern is banned, with bad
and good examples), ``rlm.rules.show(id)`` shows one in full,
``rlm.rules.add(yaml, scope="user")`` stores a new rule after its own
self-test (it must match every ``bad`` example and no ``good`` one) and a
dry run over the tree, and ``rlm.rules.stats()`` reports how often each
rule fired and was overridden.

A new rule starts as a ``draft``: it only reminds, until it proves itself
(promoted after clean hits) or ``rlm.rules.promote(id)``;
``rlm.rules.retire(id, reason)`` retires one that is wrong. Built-in rules
(the ``bash()`` guards, the cell checks) are listed and searchable too; only
the user changes their state. Rules live in
``<agent dir>/rules/*.yaml`` (``scope="user"``) and the project's
``.prime/rules/*.yaml`` (``scope="project"``). The calls are served by the
host's ``rules`` feature (``rules.*`` host requests); a build without it
raises the standard unregistered-request error.

A finding of a ``refuse`` rule is overridden only in code, with a reason:
``# pa: allow-rule <id> -- <why>`` (or ``//``) on the line or the line
above.
"""

from __future__ import annotations

from typing import Any


class RulesError(Exception):
    """A rules request the host refused.

    :attr:`code` is the host's stable code (``invalid_rule``,
    ``self_test_failed``, ``already_exists``, ``not_found``, ...).
    """

    def __init__(self, message: str, *, code: str = "error") -> None:
        super().__init__(message)
        self.code = code


async def _request(op: str, payload: dict[str, Any]) -> dict[str, Any]:
    from . import host_request

    reply = await host_request(f"rules.{op}", payload)
    if isinstance(reply, dict) and "error" in reply:
        raise RulesError(str(reply["error"]), code=str(reply.get("code", "error")))
    return reply if isinstance(reply, dict) else {}


class _RulesNamespace:
    """Namespace for ``rlm.rules`` functions."""

    async def search(self, query: str = "") -> list[dict[str, Any]]:
        """Rules whose id, message, description or review notes contain every
        word of ``query`` (case-insensitive; empty lists every rule, at most 20).
        """
        reply = await _request("search", {"query": str(query)})
        rules = reply.get("rules", [])
        return list(rules) if isinstance(rules, list) else []

    async def show(self, id: str) -> dict[str, Any]:  # noqa: A002 - the rule's own key
        """One rule in full: message, description, review notes, ``bad`` and
        ``good`` examples, its YAML, and its counters.
        """
        return await _request("show", {"id": str(id)})

    async def add(self, yaml: str, scope: str = "user") -> dict[str, Any]:
        """Validate ``yaml`` (one rule), run its self-test and a dry run over
        the tree, and store it as a draft under ``scope`` (``"user"`` or
        ``"project"``). Returns ``{id, path, state, action, dryRun: {findings,
        sample}, baseline}``; a project rule with existing findings gets a
        baseline so only new occurrences remind.
        """
        if scope not in ("user", "project"):
            raise ValueError('scope must be "user" or "project"')
        return await _request("add", {"yaml": str(yaml), "scope": scope})

    async def stats(self) -> dict[str, Any]:
        """Every rule's ``hits``, ``refusals`` and ``overrides``."""
        return await _request("stats", {})

    async def promote(self, id: str, reason: str | None = None) -> dict[str, Any]:  # noqa: A002 - the rule's own key
        """Enforce a draft rule now (its own action instead of a reminder).
        Returns ``{id, from, to, by, reason, counts, action}``; built-in
        rules are the user's to change (``code="builtin"``).
        """
        payload: dict[str, Any] = {"id": str(id)}
        if reason is not None:
            payload["reason"] = str(reason)
        return await _request("promote", payload)

    async def retire(self, id: str, reason: str) -> dict[str, Any]:  # noqa: A002 - the rule's own key
        """Retire a rule that is wrong: it stops acting and stays
        searchable. ``reason`` is required and recorded with the change.
        """
        if not str(reason).strip():
            raise ValueError("retire needs a reason")
        return await _request("retire", {"id": str(id), "reason": str(reason)})

    def __repr__(self) -> str:
        return "rlm.rules"


rules = _RulesNamespace()

__all__ = ["RulesError", "rules"]
