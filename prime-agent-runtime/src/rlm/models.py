"""Custom model configuration: ``<agent dir>/models.json`` and its
discovered model lists, changed only through the host's one writer.

``rlm.models.set_provider(name, base_url=..., api=..., api_key=...)`` sets up
or changes a provider, ``rlm.models.add(provider, id, ...)`` adds or replaces
a model, ``rlm.models.remove(provider, id=None)`` removes one (or the whole
provider), ``rlm.models.import_document(doc)`` merges a whole document, and
``rlm.models.discover(provider)`` lists the provider's models from its
server into ``models/discovered/<provider>.json`` (kept apart from the
hand-written file, refreshed by discovering again). ``rlm.models.split()``
moves model lists already in ``models.json`` into the discovered files.
``rlm.models.list()`` reports the providers (never their keys).

Every change is validated the way the registry loads the file and written
atomically with one backup (``models.json.bak``); a change the registry
would reject raises :class:`ModelsError` and writes nothing. Pass
``dry_run=True`` to see the change first. ``api_key`` takes a literal, an
environment variable name, or ``!command``. Do not write ``models.json``
directly: a cell that does is refused.
"""

from __future__ import annotations

from typing import Any


class ModelsError(Exception):
    """A model configuration change the host refused.

    :attr:`code` is the host's stable code (``invalid``, ``has_comments``,
    ``io``).
    """

    def __init__(self, message: str, *, code: str = "error") -> None:
        super().__init__(message)
        self.code = code


#: Python keyword arguments to the camelCase keys of ``models.json``.
_KEYS = {
    "base_url": "baseUrl",
    "api_key": "apiKey",
    "auth_header": "authHeader",
    "model_overrides": "modelOverrides",
    "context_window": "contextWindow",
    "max_tokens": "maxTokens",
    "thinking_level_map": "thinkingLevelMap",
}


def _camel(fields: dict[str, Any]) -> dict[str, Any]:
    return {_KEYS.get(key, key): value for key, value in fields.items()}


async def _request(op: str, payload: dict[str, Any]) -> dict[str, Any]:
    from . import host_request

    reply = await host_request(f"models.{op}", payload)
    if isinstance(reply, dict) and "error" in reply:
        raise ModelsError(str(reply["error"]), code=str(reply.get("code", "error")))
    return reply if isinstance(reply, dict) else {}


class _ModelsNamespace:
    """Namespace for ``rlm.models`` functions."""

    async def list(self) -> dict[str, Any]:
        """``{path, providers: [{name, baseUrl, api, apiKeySet, models,
        discovered, discoveredAt}], loadError}``: the configured providers
        with their authored and discovered model counts, and why the file
        does not load when it does not.
        """
        return await _request("list", {})

    async def set_provider(self, name: str, *, dry_run: bool = False, **fields: Any) -> dict[str, Any]:
        """Set ``name``'s keys (``base_url``, ``api``, ``api_key``,
        ``headers``, ``compat``, ``auth_header``, ``model_overrides``),
        creating the provider; ``None`` removes a key. Returns ``{changes,
        written, backup}``.
        """
        return await _request(
            "set_provider",
            {"name": str(name), "fields": _camel(fields), "dryRun": bool(dry_run)},
        )

    async def add(self, provider: str, id: str, *, dry_run: bool = False, **fields: Any) -> dict[str, Any]:  # noqa: A002 - the model's own key
        """Add model ``id`` to ``provider`` (replacing one with the same
        id): ``name``, ``context_window``, ``max_tokens``, ``reasoning``,
        ``input`` (``["text", "image"]``), ``cost``, ``api``, ``headers``,
        ``compat``.
        """
        model = {"id": str(id), **_camel(fields)}
        return await _request("add", {"provider": str(provider), "model": model, "dryRun": bool(dry_run)})

    async def remove(self, provider: str, id: str | None = None, *, dry_run: bool = False) -> dict[str, Any]:  # noqa: A002 - the model's own key
        """Remove model ``id`` of ``provider``, or the provider with all its
        models when ``id`` is ``None``.
        """
        payload: dict[str, Any] = {"provider": str(provider), "dryRun": bool(dry_run)}
        if id is not None:
            payload["id"] = str(id)
        return await _request("remove", payload)

    async def import_document(self, document: dict[str, Any], *, dry_run: bool = False) -> dict[str, Any]:
        """Merge a ``{"providers": {...}}`` document: each provider's keys
        are set and its models added by id.
        """
        return await _request("import", {"document": document, "dryRun": bool(dry_run)})

    async def discover(self, provider: str, *, dry_run: bool = False) -> dict[str, Any]:
        """List ``provider``'s models from its server (``GET <baseUrl>/models``)
        into its discovered file. Returns ``{provider, source, added,
        removed, total, written}``.
        """
        return await _request("discover", {"provider": str(provider), "dryRun": bool(dry_run)})

    async def split(self, *providers: str, dry_run: bool = False) -> dict[str, Any]:
        """Move the model lists of ``providers`` (every provider with models
        when none is named) out of ``models.json`` into their discovered
        files; the registry loads the same models after.
        """
        return await _request("split", {"providers": [str(p) for p in providers], "dryRun": bool(dry_run)})

    def __repr__(self) -> str:
        return "rlm.models"


models = _ModelsNamespace()

__all__ = ["ModelsError", "models"]
