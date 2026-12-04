import unittest
from unittest.mock import patch
from subprocess import CompletedProcess

from mac_matrix import FULL, ROUTINE, select, verified_run


class Routing(unittest.TestCase):
    @patch("mac_matrix.subprocess.run")
    def test_change_routing(self, git):
        pr = {"pull_request": {"base": {"sha": "base"}, "head": {"sha": "head"}}}
        push = {"before": "old", "after": "new"}
        git.return_value = CompletedProcess([], 0, b"docs/guide.md\0src/output.rs\0")
        self.assertEqual(select("pull_request", pr), ROUTINE)
        self.assertEqual(git.call_args.args[0][-1], "base...head")
        for path in ["src/platform_fs.rs", "telex-watcher/src/process_macos.rs", "Cargo.lock", "install.sh",
                     "telex-watcher/tests/macos/conformance.rs", "telex-watcher/tests/cli_v2.rs"]:
            git.return_value = CompletedProcess([], 0, path.encode() + b"\0")
            self.assertEqual(select("push", push), FULL)
            self.assertEqual(git.call_args.args[0][-1], "old..new")
        git.return_value = CompletedProcess([], 128, b"")
        self.assertEqual(select("push", push), FULL)
        for event in ["workflow_dispatch", "schedule"]:
            self.assertEqual(select(event, {}), FULL)

    def test_only_completed_full_exact_main_ci_counts(self):
        def verify(event="schedule", sha="abc", status="success", labels=FULL, job_status="success"):
            def fetch(endpoint, key):
                if key == "workflow_runs":
                    self.assertIn("branch=main&head_sha=abc&status=success", endpoint)
                    return [{"id": 7, "event": event, "head_sha": sha, "conclusion": status, "html_url": "proof"}]
                prefix = "Full CI / " if event == "schedule" else ""
                return [{"name": f"{prefix}Watcher containment conformance ({label})", "conclusion": job_status} for label in labels]
            return verified_run("owner/repo", "abc", fetch)

        self.assertIsNone(verified_run("owner/repo", "abc", lambda *args: []))
        for event in ["schedule", "push", "workflow_dispatch"]:
            self.assertEqual(verify(event=event), "proof")
        for overrides in [{"sha": "old"}, {"event": "pull_request"}, {"status": "failure"},
                          {"status": "cancelled"}, {"labels": ROUTINE}, {"job_status": "skipped"}]:
            self.assertIsNone(verify(**overrides))


if __name__ == "__main__":
    unittest.main()
