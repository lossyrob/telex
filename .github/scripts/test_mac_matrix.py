from contextlib import chdir
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from mac_matrix import ALL, FULL, ROUTINE, STANDARD, plan, select, validate, verified_run


def request(*labels, base="base", head="head", action="synchronize"):
    return {"action": action, "pull_request": {
        "base": {"sha": base}, "head": {"sha": head}, "labels": [{"name": name} for name in labels],
    }}


class Routing(unittest.TestCase):
    @patch("mac_matrix.diff")
    def test_proof_selection(self, git):
        for paths, expected in [
            (["README.md", "docs/macOS.md", "telex-station/Cargo.toml"], plan()),
            (["src/profiles/password_command/windows.rs", "telex-watcher/src/transport/windows.rs",
              "tests/bridge_windows_smoke.py", "install.ps1"], plan()),
            (["src/output.rs", "src/cli.rs", "telex-watcher/src/presentation.rs"], plan()),
            (["src/commands/copilot.rs", "tests/watcher_macos_management.ps1"], plan(short=True)),
            (["src/daemon.rs", "tests/application_client_conformance.rs"], plan(bootstrap=True)),
            (["src/daemon.rs", "src/credential.rs"], plan(True, True)),
            (["src/backend/postgres.rs", "telex-watcher/tests/cli_v2.rs"], plan(labels=ROUTINE)),
            (["telex-watcher/src/registry_v2.rs"], plan(short=True, labels=ROUTINE)),
        ]:
            git.side_effect = ["".join(p + "\0" for p in paths).encode(), b"@@ -1 +1 @@ macos\n-old\n+new"]
            self.assertEqual(select("pull_request", request()), expected, paths)
        for path in ["Cargo.lock", "install.sh", "src/watcher_installation.rs", "src/platform_fs.rs",
                     "src/daemon_bootstrap.rs", "src/profiles/password_command/unix.rs",
                     "telex-watcher/src/process_macos.rs", "telex-watcher/src/runtime.rs",
                     "telex-watcher/tests/macos/conformance.rs", ".github/workflows/ci.yml", "unknown"]:
            git.side_effect = [path.encode() + b"\0"]
            self.assertEqual(select("pull_request", request("ci:macos")), ALL, path)

    @patch("mac_matrix.diff")
    def test_platform_guard_outside_patch(self, git):
        for path in ["telex-watcher/src/transport/darwin.rs", "telex-watcher/src/transport/new.rs",
                     "src/commands/copilot/new.rs", "telex-watcher/src/ownership.rs"]:
            git.side_effect = [path.encode() + b"\0", b"@@ -1 +1 @@\n-l_start: 0,\n+l_start: 1,"]
            self.assertEqual(select("pull_request", request()), ALL, path)
        git.side_effect = [b"telex-watcher/src/transport/windows.rs\0"]
        self.assertEqual(select("pull_request", request()), plan())

    @patch("mac_matrix.diff")
    def test_labels_only_expand(self, git):
        git.return_value = b"docs/file.md\0"
        for labels, expected in [(("other",), plan()), (("CI:macOS",), STANDARD),
                                 (("ci:macos", "ci:full"), ALL)]:
            self.assertEqual(select("pull_request", request(*labels, action="labeled")), expected)
        self.assertEqual(select("pull_request", request("ci:macos")), STANDARD)

    @patch("mac_matrix.diff")
    def test_uncertain_diff_and_changed_platform_hints(self, git):
        error = subprocess.CalledProcessError(128, "git")
        for output in [error, b"", b"\xff\0", b"src/output.rs"]:
            git.side_effect = [output]
            self.assertEqual(select("pull_request", request()), ALL)
        git.side_effect = [b"telex-watcher/src/registry_v2.rs\0", b"-attempt.containment = None;"]
        self.assertEqual(select("pull_request", request()), ALL)
        git.side_effect = [b"src/commands/copilot.rs\0", b"+std::fs::remove_dir_all(dir).unwrap();"]
        self.assertEqual(select("pull_request", request()), plan(short=True))
        for change in [error, b"", b"Binary files a and b differ", b"-#[cfg(unix)]",
                       b"+#[cfg(target_os = \"macos\")]", b"-darwin", b"+std::os::unix"]:
            git.side_effect = [b"src/output.rs\0", change]
            self.assertEqual(select("pull_request", request()), ALL)
        self.assertEqual(select("pull_request", {}), ALL)
        self.assertEqual(select("pull_request", request(base="")), ALL)

    def test_real_git_rename_and_mixed_docs(self):
        with tempfile.TemporaryDirectory() as directory, chdir(directory):
            def git(*args):
                subprocess.run(["git", "-c", "user.name=test", "-c", "user.email=test@example.org",
                                "-c", "commit.gpgsign=false", *args], check=True)

            git("init", "-q")
            root = Path(directory)
            (root / "src").mkdir()
            (root / "src/output.rs").write_text("old\n")
            (root / "install.sh").write_text("install\n")
            git("add", ".")
            git("commit", "-qm", "base")
            (root / "src/output.rs").write_text("new\n")
            (root / "README.md").write_text("macOS and Unix\n")
            git("add", ".")
            git("commit", "-qm", "mixed")
            pr = request(base="HEAD^", head="HEAD")
            self.assertEqual(select("pull_request", pr), plan())
            git("mv", "install.sh", "old.md")
            git("commit", "-qm", "rename")
            self.assertEqual(select("pull_request", pr), ALL)

    @patch("mac_matrix.diff")
    def test_non_pr_coverage(self, git):
        push = {"before": "old", "after": "new"}
        git.return_value = b"docs/guide.md\0src/output.rs\0"
        self.assertEqual(select("push", push), STANDARD)
        for path in ["src/platform_fs.rs", "telex-watcher/src/process_macos.rs", "Cargo.lock", "install.sh",
                     "src/watcher_installation.rs", "telex-watcher/installation.ps1",
                     "telex-watcher/tests/macos/conformance.rs", "telex-watcher/tests/cli_v2.rs"]:
            git.return_value = path.encode() + b"\0"
            self.assertEqual(select("push", push), ALL)
            self.assertEqual(git.call_args.args[0], "old..new")
        for event in ["workflow_dispatch", "schedule", "workflow_call"]:
            self.assertEqual(select(event, {}), ALL)

    def test_aggregate_requires_exact_plan_and_results(self):
        jobs = ["macos-short-proofs", "macos-proof-results", "daemon-bootstrap-identity-macos",
                "watcher-containment-macos"]
        for selected, count in [(plan(), 0), (plan(True), 2), (ALL, 4)]:
            needs = {job: {"result": "success" if i < count else "skipped"} for i, job in enumerate(jobs)}
            needs["macos-coverage"] = {"result": "success", "outputs": {"plan": json.dumps(selected)}}
            validate(needs)
            for job, data in needs.items():
                for bad in {"failure", "cancelled", "skipped", "success"} - {data["result"]}:
                    with self.assertRaises(ValueError):
                        validate({**needs, job: {**data, "result": bad}})
            for malformed in ["", "{}", '{"labels":[]}', json.dumps(plan(labels=FULL))]:
                needs["macos-coverage"]["outputs"]["plan"] = malformed
                with self.assertRaises(ValueError):
                    validate(needs)

    def test_only_completed_full_exact_main_ci_counts(self):
        def verify(event="schedule", sha="abc", status="success", labels=FULL, job_status="success"):
            def fetch(endpoint, key):
                if key == "workflow_runs":
                    self.assertIn("branch=main&head_sha=abc&status=success", endpoint)
                    return [{"id": 7, "event": event, "head_sha": sha, "conclusion": status, "html_url": "proof"}]
                prefix = "Full CI / " if event == "schedule" else ""
                names = [f"Watcher containment conformance ({label})" for label in labels]
                names += ["Native macOS short proofs", "Daemon bootstrap image identity (macOS)", "Native macOS coverage"]
                return [{"name": prefix + name, "conclusion": job_status} for name in names]
            return verified_run("owner/repo", "abc", fetch)

        self.assertIsNone(verified_run("owner/repo", "abc", lambda *args: []))
        for event in ["schedule", "push", "workflow_dispatch"]:
            self.assertEqual(verify(event=event), "proof")
        for overrides in [{"sha": "old"}, {"event": "pull_request"}, {"status": "failure"},
                          {"status": "cancelled"}, {"labels": ROUTINE}, {"job_status": "skipped"}]:
            self.assertIsNone(verify(**overrides))


if __name__ == "__main__":
    unittest.main()
