from __future__ import annotations

import asyncio
import importlib
import unittest
from unittest.mock import AsyncMock, patch

rlm_module = importlib.import_module("rlm")


class RlmRulesTest(unittest.TestCase):
    def test_every_operation_names_its_request(self) -> None:
        host_request = AsyncMock(return_value={"rules": [{"id": "a"}], "id": "a"})
        rules = rlm_module.rlm.rules
        self.assertIs(rules, rlm_module.rules)
        with patch.object(rlm_module, "host_request", host_request):
            found = asyncio.run(rules.search("timers"))
            asyncio.run(rules.show("a"))
            asyncio.run(rules.add("id: a\n", scope="project"))
            asyncio.run(rules.stats())
            asyncio.run(rules.promote("a"))
            asyncio.run(rules.retire("a", "too noisy here"))
        self.assertEqual(found, [{"id": "a"}])
        self.assertEqual(
            [call.args for call in host_request.await_args_list],
            [
                ("rules.search", {"query": "timers"}),
                ("rules.show", {"id": "a"}),
                ("rules.add", {"yaml": "id: a\n", "scope": "project"}),
                ("rules.stats", {}),
                ("rules.promote", {"id": "a"}),
                ("rules.retire", {"id": "a", "reason": "too noisy here"}),
            ],
        )

    def test_a_refused_request_raises_with_the_host_code(self) -> None:
        host_request = AsyncMock(return_value={"error": "bad[0] is not matched", "code": "self_test_failed"})
        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaises(rlm_module.RulesError) as raised:
                asyncio.run(rlm_module.rules.add("id: a\n"))
        self.assertEqual(raised.exception.code, "self_test_failed")
        self.assertIn("bad[0]", str(raised.exception))

    def test_add_refuses_an_unknown_scope_before_asking_the_host(self) -> None:
        host_request = AsyncMock()
        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaises(ValueError):
                asyncio.run(rlm_module.rules.add("id: a\n", scope="global"))
        host_request.assert_not_awaited()

    def test_retire_needs_a_reason_before_asking_the_host(self) -> None:
        host_request = AsyncMock()
        with patch.object(rlm_module, "host_request", host_request):
            with self.assertRaises(ValueError):
                asyncio.run(rlm_module.rules.retire("a", "  "))
        host_request.assert_not_awaited()


if __name__ == "__main__":
    unittest.main()
