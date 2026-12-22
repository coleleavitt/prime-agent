import copy
import importlib
import os
import pathlib
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "prime-agent-runtime" / "src"))

# The module, not `rlm.harness` (the package binds that name to a state proxy).
harness = importlib.import_module("rlm.harness")


class FakeStore:
    """The host's store for the requests save() may send, over one document."""

    def __init__(self):
        self.document = {"schema": 1, "entries": {kind: {} for kind in harness._KINDS}, "refinements": []}
        self.requests = []

    def call(self, request_type, payload):
        self.requests.append(request_type)
        args = payload["args"]
        entries = self.document["entries"]
        result = None
        if request_type == "harness.upsert":
            entry = entries[args["kind"]].get(args["id"])
            if entry is None:
                entry = {"id": args["id"], "kind": args["kind"], "scope": "local", "version": 0, "path": "general"}
                entry.update(reference={}, arguments={}, metadata={}, created_at="t", updated_at="t")
                entries[args["kind"]][args["id"]] = entry
            for name in harness._UPSERT_FIELDS:
                if args.get(name) is not None:
                    entry[name] = args[name]
            entry["version"] += 1
            result = entry
        elif request_type == "harness.delete":
            result = entries[args["kind"]].pop(args["id"], None) is not None
        elif request_type == "harness.set_enabled":
            entries[args["kind"]][args["id"]]["enabled"] = args["enabled"]
            result = entries[args["kind"]][args["id"]]
        elif request_type == "harness.record_refinement":
            event = {key: args[key] for key in ("id", "trigger", "changes", "evidence", "outcome")}
            event["created_at"] = "t"
            self.document["refinements"].append(event)
            result = event
        elif request_type != "harness.load":
            raise AssertionError(f"save() sent {request_type}")
        return {"ok": True, "result": copy.deepcopy(result), "state": copy.deepcopy(self.document), "loadError": None}


class HarnessSaveTest(unittest.TestCase):
    def setUp(self):
        self.agent_dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.agent_dir.cleanup)
        os.environ["PRIME_AGENT_CODING_AGENT_DIR"] = self.agent_dir.name
        self.store = FakeStore()
        original = harness._host_call
        harness._host_call = self.store.call
        self.addCleanup(setattr, harness, "_host_call", original)

    def test_save_keeps_what_other_writers_stored_since_the_view_loaded(self):
        state = harness.HarnessState(pathlib.Path(self.agent_dir.name) / "harness_state.json")
        _ = state.upsert("memory", "kept", "old", id="kept")
        _ = state.upsert("memory", "dropped", "gone", id="dropped")
        # Another writer (the ledger, RAVO, a refine) lands after the view's last call.
        self.store.document["failures"] = {"failures": {"fp": {"count": 2}}}
        self.store.document["ravo"] = {"champion": "c1"}
        self.store.document["entries"]["prompt"]["theirs"] = {
            "id": "theirs",
            "kind": "prompt",
            "title": "t",
            "content": "c",
            "path": "general",
            "scope": "local",
            "reference": {},
            "arguments": {},
            "metadata": {},
            "source": "refine",
            "created_at": "t",
            "updated_at": "t",
            "version": 1,
        }
        self.store.requests.clear()

        state.entries["memory"]["kept"].content = "new"
        state.entries["memory"]["kept"].extra["enabled"] = False
        del state.entries["memory"]["dropped"]
        state.refinements.append(harness.RefinementEvent(id="r1", trigger="test", changes=["kept"]))
        _ = state.save()

        self.assertNotIn("harness.save", self.store.requests)
        document = self.store.document
        self.assertEqual(document["failures"], {"failures": {"fp": {"count": 2}}})
        self.assertEqual(document["ravo"], {"champion": "c1"})
        self.assertIn("theirs", document["entries"]["prompt"])
        self.assertNotIn("dropped", document["entries"]["memory"])
        self.assertEqual(document["entries"]["memory"]["kept"]["content"], "new")
        self.assertIs(document["entries"]["memory"]["kept"]["enabled"], False)
        self.assertEqual([event["id"] for event in document["refinements"]], ["r1"])
        self.assertIn("theirs", state.entries["prompt"])

    def test_save_of_an_unchanged_view_writes_nothing(self):
        state = harness.HarnessState(pathlib.Path(self.agent_dir.name) / "harness_state.json")
        _ = state.upsert("memory", "kept", "old", id="kept")
        self.store.requests.clear()
        _ = state.save()
        self.assertEqual(self.store.requests, ["harness.load"])


if __name__ == "__main__":
    unittest.main()
