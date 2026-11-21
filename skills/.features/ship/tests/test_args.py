"""The arguments typed after /ship or /steward."""

from __future__ import annotations

import unittest

from ship import _parse


class ArgumentTests(unittest.TestCase):
    def test_levels_targets_stop_terms_and_bots(self) -> None:
        self.assertEqual(
            _parse("high 12 +renovate"),
            {"effort": "high", "pr": 12, "repo": None, "stop": False, "terms": False, "bots": ["renovate"]},
        )
        parsed = _parse("https://github.com/octo/widgets/pull/7")
        self.assertEqual((parsed["repo"], parsed["pr"]), ("octo/widgets", 7))
        self.assertTrue(_parse("cancel")["stop"])
        self.assertTrue(_parse("local terms")["terms"])
        with self.assertRaises(ValueError):
            _parse("--force")


if __name__ == "__main__":
    unittest.main()
