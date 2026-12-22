"""Select native CI coverage; only completed full CI is reusable nightly evidence."""

import json
import os
from itertools import count
from pathlib import Path
import re
import subprocess
import sys


ROUTINE = ["macos-26"]
FULL = ROUTINE + ["macos-15", "macos-15-intel"]


def push_risk(path):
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
            "src/identity", "src/watcher_protocol", "src/watcher_installation", "src/commands/attach",
            "src/commands/station", "telex-watcher/installation",
        ))
    )


def plan(short=False, bootstrap=False, labels=None):
    return {"short": short, "bootstrap": bootstrap, "labels": labels or []}


ALL = plan(True, True, FULL)
STANDARD = plan(True, True, ROUTINE)

WINDOWS = {
    "install.ps1", ".github/workflows/station-release.yml",
    ".github/scripts/station-payload.ps1", ".github/scripts/station-setup-payload.ps1",
    ".github/scripts/verify-station-windows.ps1", ".github/scripts/verify-windows.ps1",
    "src/profiles/password_command/windows.rs", "telex-watcher/src/transport/windows.rs",
    "tests/analyze_windows_crash_evidence.ps1", "tests/bridge_windows_smoke.py",
    "tests/capture_windows_crash_evidence.ps1", "tests/configure_windows_postmortem.ps1",
    "tests/fixtures/windows_crash_probe.rs", "tests/release_windows_publication_test.py",
    "tests/support/windows_daemon_lifecycle.rs",
}

# Only known portable code can skip native tests based on the patch. A new
# module (including an unrecognized Watcher or installer path) defaults to ALL.
PORTABLE = {
    "src/cli.rs", "src/output.rs", "src/model.rs", "src/handler_kinds.rs",
    "src/commands/mod.rs", "src/commands/disposition.rs", "src/commands/read.rs",
    "src/commands/inbox.rs", "src/commands/status.rs", "src/commands/skill.rs",
    "src/backend/observer_sql.rs", "src/application_client/observer.rs",
    "telex-watcher/src/presentation.rs", "telex-watcher/src/cli.rs",
    "tests/copilot_plugin.rs", "tests/application_client_observer.rs", "SKILL.md",
    "copilot/plugin/skills/telex/SKILL.md",
}
SHORT = {
    "src/commands/copilot.rs", "src/commands/attach.rs", "src/commands/station.rs",
    "src/station_intent.rs", "src/intent_test_support.rs", "src/credential.rs",
    "src/profiles.rs", "src/session_watch.rs", "src/commands/watcher.rs",
    "telex-watcher/src/diagnostics.rs", "telex-watcher/src/inspection.rs",
    "telex-watcher/src/management.rs", "telex-watcher/src/ownership.rs",
    "telex-watcher/src/registry_v2.rs", "telex-watcher/src/registry_tests.rs",
    "telex-watcher/src/transport.rs", "telex-watcher/tests/runtime_diagnostics.rs",
    "tests/watcher_macos_management.ps1", "tests/station_intent.rs",
}
BOOTSTRAP = {
    "src/daemon.rs", "src/daemon_ipc.rs", "src/daemon_lifecycle.rs",
    "src/daemon_reconcile.rs", "src/commands/daemon.rs", "src/ipc.rs",
    "src/application_client.rs", "tests/boot_identity.rs",
}
NATIVE = re.compile(
    rb"macos|darwin|apple|\bunix\b|libc|std::os::|target_(os|arch|family|vendor)|"
    rb"not\s*\(\s*windows|/private/|launchctl|kqueue|core_foundation|mach_o", re.I
)


def diff(span, *options, paths=()):
    return subprocess.check_output([
        "git", "diff", "--no-renames", "--no-ext-diff", "--no-textconv", "--no-color",
        *options, span, "--", *(f":(literal){path}" for path in paths),
    ])


def pr_plan(paths, span, labels):
    short = bootstrap = False
    inspect_paths = []
    for path in paths:
        if (path in WINDOWS or path.startswith(("docs/", ".streamliner/", "telex-station/"))
                or path in {"LICENSE", ".gitignore", ".github/workflows/docs.yml"}
                or (path.endswith(".md") and Path(path).name != "SKILL.md")):
            continue
        inspect_paths.append(path)
        if path in PORTABLE:
            continue
        if path.endswith(("/unix.rs", "/macos.rs", "_macos.rs")):
            return ALL
        if path in SHORT or path.startswith((
            "src/commands/copilot/", "src/profiles/password_command/", "copilot/bridge/",
            "telex-watcher/src/transport/", "tests/credential_command", "tests/copilot_",
            "tests/fixtures/station_intent/",
        )):
            short = True
        elif path in BOOTSTRAP or path.startswith(("tests/application_client_", "tests/daemon_")):
            bootstrap = True
        else:
            return ALL
    if inspect_paths:
        # Exclude documentation and Windows-only files even on mixed PRs.
        patch = diff(span, "--unified=0", paths=inspect_paths)
        if not patch or b"Binary files " in patch or b"Subproject commit " in patch:
            return ALL
        for line in patch.splitlines():
            if line.startswith((b"+", b"-")) and not line.startswith((b"+++ ", b"--- ")) and NATIVE.search(line):
                return ALL
    return STANDARD if "ci:macos" in labels else plan(short, bootstrap)


def select(event, payload):
    try:
        if event == "pull_request":
            pr = payload["pull_request"]
            labels = {label["name"].lower() for label in pr["labels"]}
            if "ci:full" in labels:
                return ALL
            base, head = pr["base"]["sha"], pr["head"]["sha"]
            separator = "..."
        elif event == "push" and not (payload.get("forced") or payload.get("created")):
            base, head = payload["before"], payload["after"]
            separator = ".."
        else:
            return ALL
        if not base or not head:
            return ALL
        span = f"{base}{separator}{head}"
        names = diff(span, "--name-only", "-z")
        if not names.endswith(b"\0") or not names[:-1]:
            return ALL
        paths = names[:-1].decode().split("\0")
        if event == "push":
            return ALL if any(push_risk(path) for path in paths) else STANDARD
        return pr_plan(paths, span, labels)
    except (KeyError, TypeError, AttributeError, UnicodeDecodeError, OSError, subprocess.CalledProcessError) as error:
        print(f"Cannot determine native risk ({error}); requesting full coverage.")
        return ALL


def validate(needs):
    planner = needs["macos-coverage"]
    if planner["result"] != "success":
        raise ValueError("Native coverage planning did not succeed")
    selected = json.loads(planner["outputs"]["plan"])
    if selected not in [plan(), plan(True), plan(False, True), plan(True, True), STANDARD, ALL]:
        raise ValueError(f"Invalid native coverage plan: {selected}")
    for job, required in {
        "macos-short-proofs": selected["short"],
        "macos-proof-results": selected["short"],
        "daemon-bootstrap-identity-macos": selected["bootstrap"],
        "watcher-containment-macos": selected["labels"],
    }.items():
        expected = "success" if required else "skipped"
        actual = needs[job]["result"]
        if actual != expected:
            raise ValueError(f"{job}: expected {expected}, got {actual}")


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
        required.update(f"{prefix}{name}" for name in (
            "Native macOS short proofs", "Daemon bootstrap image identity (macOS)", "Native macOS coverage",
        ))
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
    if sys.argv[1:] == ["validate"]:
        validate(json.loads(env["NEEDS"]))
        sys.exit(0)
    if sys.argv[1:] == ["nightly"]:
        proof = verified_run(env["GITHUB_REPOSITORY"], env["GITHUB_SHA"])
        output = "run=" + ("false" if proof else "true")
        summary = f"Not scheduled: full CI already passed at this SHA: {proof}" if proof else "Scheduling full CI: no successful full matrix found at this SHA."
    else:
        selected = select(env["GITHUB_EVENT_NAME"], json.loads(Path(env["GITHUB_EVENT_PATH"]).read_text()))
        output = "plan=" + json.dumps(selected)
        summary = (f"Native macOS: short proofs={selected['short']}, bootstrap={selected['bootstrap']}, "
                   f"containment={', '.join(selected['labels']) or 'none'}")
    with open(env["GITHUB_OUTPUT"], "a") as out:
        print(output, file=out)
    with open(env["GITHUB_STEP_SUMMARY"], "a") as out:
        print(summary, file=out)
