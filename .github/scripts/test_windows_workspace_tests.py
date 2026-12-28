from contextlib import redirect_stdout
import io
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import windows_workspace_tests as ci


class WindowsWorkspaceTests(unittest.TestCase):
    def test_only_one_watcher_test_executable_from_prebuild(self):
        artifact = {
            "reason": "compiler-artifact", "profile": {"test": True},
            "manifest_path": str(ci.WATCHER / "Cargo.toml"), "executable": sys.executable,
            "target": {"name": "installation", "kind": ["test"]},
        }
        other = {**artifact, "manifest_path": str(ci.WATCHER.parent / "Cargo.toml")}
        self.assertEqual(ci.installation_binary([other, artifact]), Path(sys.executable).resolve())
        for messages in ([other], [artifact, artifact]):
            with self.assertRaises(ValueError):
                ci.installation_binary(messages)

    def test_exact_split_includes_new_guards_but_not_similar_names(self):
        listing = "guards::current: test\nguards::controller::future: test\nother::guards::current: test\n"
        with patch.object(subprocess, "check_output", return_value=listing):
            commands = ci.split_commands("fixture.exe")
        self.assertEqual(commands["guards"], [
            "fixture.exe", "--test-threads=1", "--exact", "guards::current", "guards::controller::future",
        ])
        self.assertEqual(commands["installation"], [
            "fixture.exe", "--exact", "--skip", "guards::current", "--skip", "guards::controller::future",
        ])
        for listing in ("", "ordinary: test\n", "guards::only: test\n"):
            with patch.object(subprocess, "check_output", return_value=listing), self.assertRaises(ValueError):
                ci.split_commands("fixture.exe")

    def test_other_targets_keep_arguments_and_missing_dispatch_fails(self):
        with tempfile.TemporaryDirectory() as root:
            binary = Path(root) / "installation.exe"
            other = [sys.executable, "-c", "raise SystemExit(19)", "guards::current"]
            self.assertEqual(ci.runner(binary, Path(root) / "receipt", other), 19)
            with patch.object(subprocess, "call", return_value=0), self.assertRaises(RuntimeError):
                ci.workspace(binary)

    def test_duplicate_installation_dispatch_fails_before_relaunch(self):
        with tempfile.TemporaryDirectory() as root:
            receipt = Path(root) / "receipt"
            receipt.touch()
            binary = Path(sys.executable).resolve()
            with patch.object(ci, "WATCHER", Path.cwd()), self.assertRaises(FileExistsError):
                ci.runner(binary, receipt, [binary])

    def test_both_statuses_and_zero_execution_are_checked(self):
        def command(code, count=1):
            return [sys.executable, "-c", f"print('test result: ok. {count} passed;'); raise SystemExit({code})"]

        with io.TextIOWrapper(io.BytesIO()) as log, redirect_stdout(log):
            for left, right, expected in [(0, 0, 0), (7, 0, 7), (0, 9, 9), (7, 9, 7)]:
                self.assertEqual(ci.run_groups({"guards": command(left), "rest": command(right)}), expected)
            self.assertIn(b"guards: exit=7", log.buffer.getvalue())
            self.assertIn(b"rest: exit=9", log.buffer.getvalue())
            self.assertNotEqual(ci.run_groups({"guards": command(0, 0), "rest": command(0)}), 0)

    def test_cancellation_reaps_both_started_children(self):
        command = [sys.executable, "-c", "import time; time.sleep(60)"]
        with subprocess.Popen(command, stdout=subprocess.PIPE) as guards, \
                subprocess.Popen(command, stdout=subprocess.PIPE) as rest, \
                patch.object(subprocess, "Popen", side_effect=[guards, rest]), \
                patch("concurrent.futures.Future.result", side_effect=KeyboardInterrupt), \
                self.assertRaises(KeyboardInterrupt):
            ci.run_groups({"guards": command, "rest": command})
        self.assertNotEqual(guards.returncode, 0)
        self.assertNotEqual(rest.returncode, 0)


if __name__ == "__main__":
    unittest.main()
