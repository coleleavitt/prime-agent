import asyncio
import pathlib
import sys
import types
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "prime-agent-runtime" / "src"))
sys.path.insert(0, str(ROOT / "skills" / ".features" / "ctx" / "src"))

sent = []


async def _host_request(kind, payload):
    sent.append((kind, payload))
    return {"queued": [], "skipped": []}


import rlm  # noqa: E402

rlm.host_request = _host_request
sys.modules.setdefault("rlm", rlm)
import ctx  # noqa: E402

ctx.host_request = _host_request


class CtxReduceArgumentsTest(unittest.TestCase):
    def setUp(self):
        sent.clear()

    def test_reduce_accepts_several_positional_tags(self):
        asyncio.run(ctx.reduce("§2§", "§3§", 4, "§5§", "§6§", "§7§"))
        self.assertEqual(sent, [("ctx.reduce", {"tags": "2,3,4,5,6,7"})])

    def test_reduce_one_spec_unchanged(self):
        asyncio.run(ctx.reduce("3-5,9"))
        self.assertEqual(sent, [("ctx.reduce", {"tags": "3-5,9"})])


if __name__ == "__main__":
    unittest.main()
