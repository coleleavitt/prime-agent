"""Root-delete guard for the kernel bash tool.

The rule itself (which `rm` targets count) is tested in pa-bash
(`guards::tests::root_and_system_folder_deletes_are_refused`); this suite
covers what the kernel adds around it: the exception, the bypasses and the
warn-once.
"""

from __future__ import annotations

import contextlib
import io
import os
import sys
import tempfile
import unittest
from unittest import mock

import bash_guard_check
import guard_safety
from rlm import bash

bash_module = sys.modules["rlm.bash"]

guard_safety.confine()

RootDeleteRefusalError = bash_module.RootDeleteRefusalError
BASH_ROOT_DELETE_BYPASS_ENV = bash_module.BASH_ROOT_DELETE_BYPASS_ENV


class RootDeleteGuardTest(guard_safety.RefusalSafe, unittest.TestCase):
    def setUp(self):
        self._cwd = os.getcwd()
        self._environ = dict(os.environ)
        os.environ.pop(BASH_ROOT_DELETE_BYPASS_ENV, None)
        os.environ.pop("PRIME_AGENT_BASH_COMMAND_PREFIX", None)
        for name, value in (
            ("_ROOT_DELETE_BYPASS_AT_KERNEL_START", False),
            ("_root_delete_late_bypass_warned", False),
        ):
            patch = mock.patch.object(bash_module, name, value)
            patch.start()
            self.addCleanup(patch.stop)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        os.chdir(tmp.name)
        self.addCleanup(self._restore)

    def _restore(self):
        os.chdir(self._cwd)
        os.environ.clear()
        os.environ.update(self._environ)

    def _mock_handle(self):
        patch = mock.patch.object(bash_module, "BashHandle")
        instance = patch.start()
        self.addCleanup(patch.stop)
        return instance

    def _refused(self, command, **kwargs):
        with self.assertRaises(RootDeleteRefusalError) as caught:
            bash(command, **kwargs)
        return str(caught.exception)

    def test_refusal_names_the_folder_and_the_bypasses(self):
        message = self._refused("rm -rf /usr")
        self.assertIn("the system folder /usr", message)
        self.assertIn("Nothing was removed", message)
        self.assertIn("allow_root_delete=True", message)
        self.assertIn(BASH_ROOT_DELETE_BYPASS_ENV, message)

    def test_refusal_happens_before_any_process_starts(self):
        spawn = mock.patch.object(bash_module, "BashHandle", side_effect=AssertionError("spawned"))
        spawn.start()
        self.addCleanup(spawn.stop)
        self._refused("rm -rf /")

    def test_paths_below_protected_folders_run(self):
        instance = self._mock_handle()
        for command in ("rm -f /usr/local/bin/tool", "rm -rf ./build", 'rm -rf "$OUT/sub"'):
            with self.subTest(command=command):
                bash(command)
        self.assertEqual(instance.call_count, 3)

    def test_detection_through_the_public_check(self):
        self.assertIsNotNone(bash_guard_check.refusal("root_delete", 'rm -rf "$DIR/"'))
        self.assertIsNone(bash_guard_check.refusal("root_delete", 'rm -rf "${DIR:?}/"'))

    def test_kwarg_bypass_passes_the_guard_and_does_not_leak(self):
        instance = self._mock_handle()
        bash("rm -rf /usr", allow_root_delete=True)
        instance.assert_called_once_with("rm -rf /usr", script="rm -rf /usr", _validated=True)
        self._refused("rm -rf /usr")

    def test_frozen_env_bypass_is_honored(self):
        instance = self._mock_handle()
        with mock.patch.object(bash_module, "_ROOT_DELETE_BYPASS_AT_KERNEL_START", True):
            bash("rm -rf /usr")
        instance.assert_called_once_with("rm -rf /usr", script="rm -rf /usr", _validated=True)

    def test_late_bypass_env_is_ignored_and_warned_once(self):
        os.environ[BASH_ROOT_DELETE_BYPASS_ENV] = "1"
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            self._refused("rm -rf /usr")
            self._refused("rm -rf /usr")
        self.assertIn("PI_BASH_ALLOW_ROOT_DELETE appeared after kernel start", stderr.getvalue())
        self.assertEqual(stderr.getvalue().count("appeared after kernel start"), 1)

    def test_direct_handle_construction_is_guarded(self):
        with self.assertRaises(RootDeleteRefusalError):
            bash_module.BashHandle("rm -rf /usr")


if __name__ == "__main__":
    unittest.main()
