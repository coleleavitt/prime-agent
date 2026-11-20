from __future__ import annotations

import ast
import unittest

from rlm import cell_wait


def refused(code: str, *, bypass: bool = False) -> str | None:
    return cell_wait.refusal(ast.parse(code), code, bypass=bypass)


class CellWaitTest(unittest.TestCase):
    def test_foreground_waits_are_refused(self):
        for code in (
            "import asyncio\nawait asyncio.sleep(150)",
            "import time\ntime.sleep(30)",
            "while True:\n    print(1)\n    time.sleep(1)",
            "while not done():\n    await asyncio.sleep(10)",
            "for _ in range(30):\n    await asyncio.sleep(2)",
            "for job in jobs:\n    await asyncio.sleep(15)",
            "if ready:\n    await asyncio.sleep(25)",
        ):
            with self.subTest(code=code):
                reason = refused(code)
                self.assertIsNotNone(reason)
                self.assertIn("end your turn now", reason)

    def test_short_waits_and_background_pollers_pass(self):
        for code in (
            "await asyncio.sleep(2)",
            "while not done():\n    await asyncio.sleep(0.5)",
            "for _ in range(5):\n    await asyncio.sleep(1)",
            # A poller defined for a background task does not hold the cell.
            "async def poll():\n    while True:\n        await asyncio.sleep(60)\nasyncio.create_task(poll())",
            "x = lambda: time.sleep(100)",
            "await bash.wait(1234)",
        ):
            with self.subTest(code=code):
                self.assertIsNone(refused(code))

    def test_the_marker_and_the_bypass_let_a_deliberate_wait_through(self):
        self.assertIsNone(refused("await asyncio.sleep(60)  # pa: allow-sleep"))
        self.assertIsNone(refused("await asyncio.sleep(60)", bypass=True))


if __name__ == "__main__":
    unittest.main()
