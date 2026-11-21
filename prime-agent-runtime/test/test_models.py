from __future__ import annotations

import asyncio
import importlib
import unittest
from unittest.mock import AsyncMock, patch

rlm_module = importlib.import_module("rlm")


class RlmModelsTest(unittest.TestCase):
    def test_every_operation_names_its_request_with_camel_case_keys(self) -> None:
        host_request = AsyncMock(return_value={"changes": [], "written": True})
        models = rlm_module.rlm.models
        self.assertIs(models, rlm_module.models)
        with patch.object(rlm_module, "host_request", host_request):
            asyncio.run(models.list())
            asyncio.run(models.set_provider("gw", base_url="http://h/v1", api="openai-completions", api_key="GW_KEY"))
            asyncio.run(models.add("gw", "m", context_window=8192, reasoning=True, dry_run=True))
            asyncio.run(models.remove("gw", "m"))
            asyncio.run(models.remove("gw"))
            asyncio.run(models.import_document({"providers": {}}))
            asyncio.run(models.discover("gw"))
            asyncio.run(models.split("gw", dry_run=True))
        self.assertEqual(
            [call.args for call in host_request.await_args_list],
            [
                ("models.list", {}),
                (
                    "models.set_provider",
                    {
                        "name": "gw",
                        "fields": {"baseUrl": "http://h/v1", "api": "openai-completions", "apiKey": "GW_KEY"},
                        "dryRun": False,
                    },
                ),
                (
                    "models.add",
                    {
                        "provider": "gw",
                        "model": {"id": "m", "contextWindow": 8192, "reasoning": True},
                        "dryRun": True,
                    },
                ),
                ("models.remove", {"provider": "gw", "dryRun": False, "id": "m"}),
                ("models.remove", {"provider": "gw", "dryRun": False}),
                ("models.import", {"document": {"providers": {}}, "dryRun": False}),
                ("models.discover", {"provider": "gw", "dryRun": False}),
                ("models.split", {"providers": ["gw"], "dryRun": True}),
            ],
        )

    def test_a_refused_change_raises_with_the_host_code(self) -> None:
        host_request = AsyncMock(return_value={"error": "no provider nope", "code": "invalid"})
        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaises(rlm_module.ModelsError) as raised:
                asyncio.run(rlm_module.models.add("nope", "x"))
        self.assertEqual(raised.exception.code, "invalid")


if __name__ == "__main__":
    unittest.main()
