"""The background look prints nothing while the pull request is unchanged,
one line when a check turns red, and holds that line until the gap after
its last wake has passed."""

from __future__ import annotations

import os
import tempfile
import unittest
from unittest import mock

from ship import poller as poller_module
from ship.poller import Poller, Snapshot, main, read_looks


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

    def test_each_comparison_bumps_the_looks_file(self) -> None:
        # Three reads: the first is the baseline, the unreadable one is no
        # comparison, the other two compare. The loop ends on the merge.
        reads = iter([snapshot(), None, snapshot(), snapshot(state="MERGED")])
        with tempfile.TemporaryDirectory() as folder:
            path = os.path.join(folder, "looks")
            with open(path, "w", encoding="utf-8") as handle:
                handle.write("5\n")
            with (
                mock.patch.object(poller_module, "read", lambda pr, repo: next(reads)),
                mock.patch.object(poller_module.time, "sleep", lambda seconds: None),
                mock.patch("builtins.print"),
            ):
                self.assertEqual(main(["--pr", "12", "--looks-file", path]), 0)
            self.assertEqual(read_looks(path), 7)
            self.assertEqual(os.listdir(folder), ["looks"])


if __name__ == "__main__":
    unittest.main()
