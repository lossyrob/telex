import json
from pathlib import Path
import unittest

from ci_platforms import select, validate


def pr(*labels):
    return {"pull_request": {"labels": [{"name": name} for name in labels]}}


class Platforms(unittest.TestCase):
    def test_label_edits_cannot_publish_replacement_checks(self):
        workflows = Path(__file__).resolve().parents[1] / "workflows"
        for name in ("ci.yml", "watcher-archive.yml"):
            with self.subTest(workflow=name):
                triggers = (workflows / name).read_text(encoding="utf-8").split("\njobs:")[0]
                self.assertIn("\n  pull_request:", triggers)
                self.assertNotRegex(triggers, r"\b(?:un)?labeled\b")

    def test_only_explicit_requests_expand_windows(self):
        for event, payload in [
            ("pull_request", pr()), ("pull_request", pr("other", "ci:macos-extra")),
            ("push", {"forced": True, **pr("ci:full")}), ("schedule", {}),
            ("workflow_dispatch", {}), ("workflow_dispatch", {"inputs": {"coverage": "windows"}}),
        ]:
            self.assertEqual(select(event, payload), {"platforms": ["windows-latest"], "macs": []})

    def test_labels_and_manual_choices(self):
        for choice, linux, macs in [
            ("linux", True, []), ("macos", False, ["macos-26"]),
            ("full", True, ["macos-26", "macos-15", "macos-15-intel"]),
        ]:
            result = select("workflow_dispatch", {"inputs": {"coverage": choice}})
            for action in ("opened", "synchronize", "reopened"):
                self.assertEqual(result, select("pull_request", {"action": action, **pr("other", "CI:" + choice)}))
            self.assertEqual(result["platforms"], ["windows-latest"] + (["ubuntu-latest"] if linux else []))
            self.assertEqual(result["macs"], macs)
        both = select("pull_request", pr("ci:macos", "ci:linux"))
        self.assertEqual(both, {"platforms": ["windows-latest", "ubuntu-latest"], "macs": ["macos-26"]})
        with self.assertRaises(ValueError):
            select("workflow_dispatch", {"inputs": {"coverage": "typo"}})

    def test_aggregate_checks_each_proof_and_rejects_an_incorrect_plan(self):
        for labels in [(), ("ci:macos",), ("ci:full",)]:
            expected = select("pull_request", pr(*labels))
            result = "success" if labels else "skipped"
            needs = {job: {"result": result} for job in (
                "macos-short-proofs", "daemon-bootstrap-identity-macos", "watcher-containment-macos")}
            needs["coverage"] = {"result": "success", "outputs": {"plan": json.dumps(expected)}}
            outputs = dict.fromkeys(("fallback", "credential", "diagnostics", "station"), "success")
            needs["macos-short-proofs"]["outputs"] = outputs
            validate(needs, expected)
            for job, data in needs.items():
                for bad in {"success", "skipped", "failure", "cancelled"} - {data["result"]}:
                    with self.assertRaises(ValueError):
                        validate({**needs, job: {**data, "result": bad}}, expected)
            if labels:
                for proof in outputs:
                    outputs[proof] = "skipped"
                    with self.assertRaises(ValueError):
                        validate(needs, expected)
                    outputs[proof] = "success"
            needs["coverage"]["outputs"]["plan"] = "{}"
            with self.assertRaises(ValueError):
                validate(needs, expected)


if __name__ == "__main__":
    unittest.main()
