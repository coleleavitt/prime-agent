"""The background look prints nothing while the pull request is unchanged,
one line when a check turns red, and holds that line until the gap after
its last wake has passed."""

from __future__ import annotations

import unittest

from ship.poller import Poller, Snapshot


def snapshot(*, failing: int = 0, pending: int = 2, state: str = "OPEN", head: str = "a", messages: int = 0) -> Snapshot:
    return Snapshot(state=state, head=head, failing=failing, pending=pending, messages=messages)


class PollerTests(unittest.TestCase):
    def test_a_red_check_wakes_once_and_waits_out_the_gap(self) -> None:
        poller = Poller(12, gap_seconds=600, now=0)
        lines = [
            poller.observe(snapshot(), now=120),
            poller.observe(snapshot(), now=240),
            # Red at 360 s: held until 600 s after the start.
            poller.observe(snapshot(failing=1, pending=1), now=360),
            poller.observe(snapshot(failing=1, pending=1), now=480),
            poller.observe(snapshot(failing=1, pending=1), now=600),
            poller.observe(snapshot(failing=1, pending=1), now=720),
        ]
        self.assertEqual(
            lines,
            [
                None,
                None,
                None,
                None,
                "[ship] pull request #12: a check went red. "
                "Take a watch pass: run `print(await ship.tend(12))` in the Python REPL.",
                None,
            ],
        )

    def test_a_merge_wakes_at_once(self) -> None:
        poller = Poller(12, gap_seconds=600, now=0)
        self.assertIsNone(poller.observe(snapshot(), now=120))
        line = poller.observe(snapshot(state="MERGED"), now=240)
        self.assertIsNotNone(line)
        assert line is not None
        self.assertIn("it is merged", line)


if __name__ == "__main__":
    unittest.main()
