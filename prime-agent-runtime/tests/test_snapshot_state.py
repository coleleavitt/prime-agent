import importlib
import json
import os
import pathlib
import sys
import tempfile
import textwrap
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "prime-agent-runtime" / "src"))

repl = importlib.import_module("rlm.repl")
closed_file = importlib.import_module("rlm.closed_file")


class SnapshotCase(unittest.TestCase):
    def setUp(self):
        self._dir = tempfile.TemporaryDirectory()
        self.dir = pathlib.Path(self._dir.name)
        self.path = str(self.dir / "kernel-state.dill")
        self.manifest = str(self.dir / "kernel-state.json")
        repl._snapshot_memory = None
        self._clock = repl._snapshot_clock
        self._dump = repl._dump_value

    def tearDown(self):
        repl._snapshot_memory = None
        repl._snapshot_clock = self._clock
        repl._dump_value = self._dump
        self._dir.cleanup()

    def snapshot(self, ns, budget_ms=None):
        result = repl._snapshot_state(
            ns,
            self.path,
            self.manifest,
            repl.DEFAULT_SNAPSHOT_MAX_BYTES,
            repl.DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES,
            False,
            budget_ms=budget_ms,
        )
        self.assertNotIn("error", result)
        return result

    def restore_fresh(self):
        """Restore into a new namespace as a new kernel process would (no in-memory state)."""
        repl._snapshot_memory = None
        ns = {}
        result = repl._restore_state(ns, self.path)
        self.assertNotIn("error", result)
        return ns, result

    def count_dumps(self):
        calls = []

        def counting(dill, value, writer, buffer):
            blob = self._dump(dill, value, writer, buffer)
            calls.append(value)
            return blob

        repl._dump_value = counting
        return calls


class UnderscoreNames(SnapshotCase):
    def test_underscore_alias_survives_round_trip(self):
        ns = {
            "_j": json,
            "_cache": {"k": [1, 2]},
            "_": "last result",
            "_prime_agent_os": os,
            "_PRIME_AGENT_SKILL_IMPORT_ERRORS": {},
            "__doc__": "module doc",
            "rlm": object(),
            1: "non-string key",
        }
        result = self.snapshot(ns)
        self.assertEqual(result["saved"], ["_cache", "_j"])
        restored, outcome = self.restore_fresh()
        self.assertEqual(outcome["failed"], [])
        self.assertIs(restored["_j"], json)
        self.assertEqual(restored["_cache"], {"k": [1, 2]})
        for excluded in ("_", "_prime_agent_os", "_PRIME_AGENT_SKILL_IMPORT_ERRORS", "__doc__", "rlm"):
            self.assertNotIn(excluded, restored)

    def test_list_names_shows_user_underscore_names(self):
        ns = {"_j": json, "x": 1, "_": 2, "_PrimeAgentMissingRlm": object, "__builtins__": {}, 3: 4}
        self.assertEqual(repl._list_names(ns), ["_j", "x"])

    def test_module_pickles_by_reference_without_dill(self):
        ns = {"j": json}
        calls = self.count_dumps()
        self.snapshot(ns)
        self.assertEqual(len(calls), 1)
        with open(self.path, "rb") as fh:
            records = repl._read_snapshot_records(
                fh, repl.DEFAULT_SNAPSHOT_MAX_BYTES, repl.DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES
            )
        self.assertLess(len(records["j"]), 100)


class FileHandles(SnapshotCase):
    def test_container_holding_an_open_file_revives_with_a_closed_stub(self):
        target = self.dir / "log.txt"
        target.write_text("keep me")
        handle = open(target, "a")
        try:
            ns = {"bundle": {"log": handle, "n": 3}}
            result = self.snapshot(ns)
            self.assertIn("bundle", result["saved"])
        finally:
            handle.close()
        restored, outcome = self.restore_fresh()
        self.assertEqual(outcome["failed"], [])
        stub = restored["bundle"]["log"]
        self.assertIsInstance(stub, closed_file.ClosedFile)
        self.assertEqual(stub.name, str(target))
        self.assertEqual(stub.mode, "a")
        self.assertTrue(stub.closed)
        with self.assertRaises(ValueError):
            stub.write("x")
        with self.assertRaises(ValueError):
            stub.read()
        self.assertEqual(restored["bundle"]["n"], 3)
        self.assertEqual(target.read_text(), "keep me")
        # The stub itself survives the next snapshot.
        self.snapshot(restored)
        again, _ = self.restore_fresh()
        self.assertIsInstance(again["bundle"]["log"], closed_file.ClosedFile)

    def test_write_mode_handle_never_truncates_on_restore(self):
        target = self.dir / "out.txt"
        handle = open(target, "w")
        handle.write("data")
        handle.flush()
        try:
            self.snapshot({"fh": handle})
        finally:
            handle.close()
        restored, outcome = self.restore_fresh()
        self.assertEqual(outcome["failed"], [])
        self.assertEqual(target.read_text(), "data")
        self.assertEqual(restored["fh"].mode, "w")


class Ordering(SnapshotCase):
    def cut_after(self, serializations):
        """A clock that runs out once `serializations` values have been dumped."""
        calls = self.count_dumps()
        repl._snapshot_clock = lambda: 0.0 if len(calls) < serializations else 1e9
        return calls

    def test_rebound_and_new_names_are_saved_before_unchanged_ones(self):
        ns = {f"old{i}": [i] for i in range(5)}
        self.snapshot(ns)
        ns["old0"] = ["rebound"]
        ns["fresh"] = ["new"]
        self.cut_after(2)
        result = self.snapshot(ns, budget_ms=1000)
        stale = {entry["name"]: entry["reason"] for entry in result["stale"]}
        self.assertNotIn("old0", stale)
        self.assertNotIn("fresh", stale)
        self.assertEqual(set(stale), {f"old{i}" for i in range(1, 5)})
        self.assertTrue(all(reason == repl._BUDGET_KEPT_REASON for reason in stale.values()))
        restored, _ = self.restore_fresh()
        self.assertEqual(restored["old0"], ["rebound"])
        self.assertEqual(restored["fresh"], ["new"])
        self.assertEqual(restored["old3"], [3])

    def test_budget_cut_names_rotate_to_the_front(self):
        ns = {f"v{i}": [i] for i in range(4)}
        self.snapshot(ns)
        refreshed = set()
        for _ in range(4):
            calls = self.cut_after(1)
            self.snapshot(ns, budget_ms=1000)
            refreshed.update(id(value) for value in calls)
        self.assertEqual(refreshed, {id(value) for value in ns.values()})

    def test_unchanged_immutables_are_carried_without_pickling(self):
        ns = {"s": "text" * 100, "n": 42, "t": (1, "a", None), "lst": [1]}
        self.snapshot(ns)
        calls = self.count_dumps()
        result = self.snapshot(ns)
        self.assertEqual([value for value in calls], [ns["lst"]])
        self.assertEqual(result["stale"], [])
        restored, _ = self.restore_fresh()
        self.assertEqual(restored, ns)

    def test_carry_after_a_restore_reuses_the_restored_records(self):
        self.snapshot({"s": "restored text", "n": 7})
        ns, _ = self.restore_fresh()
        calls = self.count_dumps()
        self.snapshot(ns)
        self.assertEqual(calls, [])
        again, _ = self.restore_fresh()
        self.assertEqual(again, {"s": "restored text", "n": 7})


class FailedRestoreCarry(SnapshotCase):
    def test_a_name_that_failed_to_restore_keeps_its_record_until_rebound(self):
        package = self.dir / "pkgs"
        package.mkdir()
        (package / "snapmod_restore_carry.py").write_text(
            textwrap.dedent(
                """
                class Thing:
                    def __init__(self, value):
                        self.value = value
                """
            )
        )
        sys.path.insert(0, str(package))
        try:
            module = importlib.import_module("snapmod_restore_carry")
            self.snapshot({"thing": module.Thing(5), "other": 1})
        finally:
            sys.path.remove(str(package))
            sys.modules.pop("snapmod_restore_carry", None)
        hidden = package / "hidden"
        hidden.mkdir()
        (package / "snapmod_restore_carry.py").rename(hidden / "snapmod_restore_carry.py")

        ns, outcome = self.restore_fresh()
        self.assertEqual([entry["name"] for entry in outcome["failed"]], ["thing"])
        self.assertIn("thing", repl._snapshot_memory.failed_records)
        result = self.snapshot(ns)
        self.assertIn("thing", result["saved"])
        stale = {entry["name"]: entry["reason"] for entry in result["stale"]}
        self.assertEqual(stale, {"thing": repl._RESTORE_FAILED_KEPT_REASON})

        sys.path.insert(0, str(hidden))
        try:
            again, outcome = self.restore_fresh()
            self.assertEqual(outcome["failed"], [])
            self.assertEqual(again["thing"].value, 5)
        finally:
            sys.path.remove(str(hidden))
            sys.modules.pop("snapmod_restore_carry", None)

        # Binding the name drops the carried record: the live value wins.
        ns["thing"] = "rebound"
        self.snapshot(ns)
        self.snapshot(ns)
        final, _ = self.restore_fresh()
        self.assertEqual(final["thing"], "rebound")


class EofFlush(SnapshotCase):
    def test_eof_flush_is_budgeted(self):
        seen = {}
        original = repl._snapshot_state

        def recording(*args, **kwargs):
            seen.update(kwargs)
            return {"saved": []}

        repl._snapshot_state = recording
        repl._last_snapshot_target = {
            "path": self.path,
            "manifest_path": self.manifest,
            "max_bytes": 1,
            "max_variable_bytes": 1,
        }
        try:
            repl._flush_final_snapshot({})
        finally:
            repl._snapshot_state = original
            repl._last_snapshot_target = None
        self.assertEqual(seen.get("budget_ms"), repl._EOF_FLUSH_BUDGET_MS)
        self.assertLess(repl._EOF_FLUSH_BUDGET_MS, 5_000)


if __name__ == "__main__":
    unittest.main()
