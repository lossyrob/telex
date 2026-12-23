"""Windows by default. Other CI runners require an explicit request."""

import json
import os
from pathlib import Path
import sys


def select(event, payload):
    requests = set()
    if event == "pull_request":
        requests = {item["name"].lower() for item in payload["pull_request"]["labels"]}
    elif event == "workflow_dispatch":
        choice = payload.get("inputs", {}).get("coverage", "windows")
        if choice not in {"windows", "linux", "macos", "full"}:
            raise ValueError(f"Unknown CI coverage: {choice}")
        requests.add(f"ci:{choice}")
    full = "ci:full" in requests
    platforms = ["windows-latest"]
    if full or "ci:linux" in requests:
        platforms.append("ubuntu-latest")
    macs = []
    if full or "ci:macos" in requests:
        macs.append("macos-26")
    if full:
        macs.extend(["macos-15", "macos-15-intel"])
    return {"platforms": platforms, "macs": macs}


def validate(needs, expected):
    planner = needs["coverage"]
    if planner["result"] != "success" or json.loads(planner["outputs"]["plan"]) != expected:
        raise ValueError("CI planning failed or did not match the requested platforms")
    for job in ("macos-short-proofs", "daemon-bootstrap-identity-macos", "watcher-containment-macos"):
        required = "success" if expected["macs"] else "skipped"
        actual = needs[job]["result"]
        if actual != required:
            raise ValueError(f"{job}: expected {required}, got {actual}")
    if expected["macs"]:
        outputs = needs["macos-short-proofs"]["outputs"]
        for proof in ("station", "fallback", "diagnostics", "credential"):
            if outputs.get(proof) != "success":
                raise ValueError(f"Native proof {proof}: {outputs.get(proof, 'missing')}")


if __name__ == "__main__":
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text(encoding="utf-8"))
    plan = select(os.environ["GITHUB_EVENT_NAME"], event)
    if sys.argv[1:] == ["validate"]:
        validate(json.loads(os.environ["NEEDS"]), plan)
    else:
        with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as out:
            print("plan=" + json.dumps(plan), file=out)
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as out:
            print("Requested CI runners:", ", ".join(plan["platforms"] + plan["macs"]), file=out)
