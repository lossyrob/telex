"""Select native CI coverage; only completed full CI is reusable nightly evidence."""

import json
import os
from itertools import count
from pathlib import Path
import subprocess
import sys


ROUTINE = ["macos-26"]
FULL = ROUTINE + ["macos-15", "macos-15-intel"]


def native_risk(path):
    p = Path(path)
    return (
        p.name in {"Cargo.toml", "Cargo.lock", "build.rs", "install.sh", "install.ps1"}
        or p.name.startswith("rust-toolchain")
        or path.startswith((".cargo/", ".github/actions/", ".github/scripts/", ".github/workflows/"))
        or path.startswith((
            "telex-watcher/src/process", "telex-watcher/src/bin/", "telex-watcher/src/transport",
            "telex-watcher/src/runtime", "telex-watcher/src/ownership", "telex-watcher/src/management",
            "telex-watcher/src/registry", "telex-watcher/src/staging", "telex-watcher/tests/process",
            "telex-watcher/tests/macos/", "telex-watcher/tests/cli_v2.rs",
            "telex-watcher/tests/installation", "telex-watcher/tests/runtime",
            "tests/bundled_install", "tests/daemon_", "tests/installed_current",
            "tests/stage_watcher", "tests/watcher_", "tests/release_", "tests/credential_command",
        ))
        or path.startswith((
            "src/daemon", "src/commands/daemon", "src/commands/upgrade", "src/commands/copilot",
            "src/platform_fs", "src/install", "src/bundle", "src/release", "src/credential",
            "src/profiles", "src/ipc", "src/session_watch", "src/station_intent", "src/registry",
            "src/identity", "src/watcher_protocol", "src/commands/attach", "src/commands/station",
        ))
    )


def select(event, payload):
    if event not in {"pull_request", "push"}:
        return FULL
    if event == "pull_request":
        pr = payload["pull_request"]
        span = f'{pr["base"]["sha"]}...{pr["head"]["sha"]}'
    else:
        span = f'{payload["before"]}..{payload["after"]}'
    # Include both sides of renames; no API changed-file truncation.
    diff = subprocess.run(["git", "diff", "--no-renames", "--name-only", "-z", span], stdout=subprocess.PIPE)
    if diff.returncode:
        print("Diff unavailable (new branch or missing base); requesting full coverage.")
        return FULL
    return FULL if any(native_risk(os.fsdecode(p)) for p in diff.stdout.split(b"\0") if p) else ROUTINE


def pages(endpoint, key):
    for page in count(1):
        sep = "&" if "?" in endpoint else "?"
        data = subprocess.check_output(["gh", "api", f"{endpoint}{sep}page={page}&per_page=100"])
        items = json.loads(data)[key]
        yield from items
        if len(items) < 100:
            return


def verified_run(repo, sha, fetch=pages):
    base = f"repos/{repo}/actions"
    for workflow, events, prefix in [
        ("ci.yml", {"push", "workflow_dispatch"}, ""),
        ("nightly.yml", {"schedule"}, "Full CI / "),
    ]:
        required = {f"{prefix}Watcher containment conformance ({label})" for label in FULL}
        runs = fetch(f"{base}/workflows/{workflow}/runs?branch=main&head_sha={sha}&status=success", "workflow_runs")
        for run in runs:
            if run["event"] not in events or run["head_sha"] != sha or run["conclusion"] != "success":
                continue
            jobs = fetch(f'{base}/runs/{run["id"]}/jobs', "jobs")
            if required <= {job["name"] for job in jobs if job["conclusion"] == "success"}:
                return run["html_url"]
    return None


if __name__ == "__main__":
    env = os.environ
    if sys.argv[1:] == ["nightly"]:
        proof = verified_run(env["GITHUB_REPOSITORY"], env["GITHUB_SHA"])
        output = "run=" + ("false" if proof else "true")
        summary = f"Not scheduled: full CI already passed at this SHA: {proof}" if proof else "Scheduling full CI: no successful full matrix found at this SHA."
    else:
        labels = select(env["GITHUB_EVENT_NAME"], json.loads(Path(env["GITHUB_EVENT_PATH"]).read_text()))
        output = "labels=" + json.dumps(labels)
        summary = "Scheduled native containment: " + ", ".join(labels)
        omitted = [label for label in FULL if label not in labels]
        if omitted:
            summary += ". Not scheduled (routine change): " + ", ".join(omitted)
    with open(env["GITHUB_OUTPUT"], "a") as out:
        print(output, file=out)
    with open(env["GITHUB_STEP_SUMMARY"], "a") as out:
        print(summary, file=out)
