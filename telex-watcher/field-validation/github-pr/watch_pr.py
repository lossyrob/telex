"""Register or recheck a GitHub PR on an existing managed Windows Watcher."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

import github_pr_detector as detector


def registration(args):
    match = re.fullmatch(
        r"https://([^/]+)/([A-Za-z0-9][A-Za-z0-9_.-]*/[A-Za-z0-9][A-Za-z0-9_.-]*)/pull/([1-9][0-9]{0,9})/?",
        args.url,
    )
    if not match or len(match[2]) > 256 or int(match[3]) > 2147483647:
        raise ValueError("expected https://HOST/OWNER/REPO/pull/NUMBER")
    host, repo, number = match.groups()
    profile = args.profile
    if not profile:
        if not os.environ.get("APPDATA"):
            raise ValueError("APPDATA unavailable; specify --profile with the approved gh directory")
        profile = Path(os.environ["APPDATA"]) / "GitHub CLI"
    gh = args.gh or Path(os.environ["ProgramFiles"]) / "GitHub CLI" / "gh.exe"
    params = {
        "host": host.lower(), "repo": repo.lower(), "pullRequest": int(number),
        "account": args.account.lower(), "ghConfigDir": str(profile), "ghExecutable": str(gh),
    }
    detector.validate_profile(params)
    script = Path(detector.__file__).resolve()
    # Changing profile or interpreter must collide, not create a second subscription.
    key = detector.digest([params["host"], params["repo"], number, args.target])
    return {
        "schemaVersion": 2, "id": f"github-pr-{number}-{key[:20]}",
        "command": [sys.executable, "-I", "-B", str(script), "--profile-bound"],
        "workingDirectory": str(script.parent), "target": args.target,
        "timeoutSeconds": 30, "environmentAllowlist": [], "parameters": params,
    }


def watcher(args, *command):
    argv = [args.telex, "--json", "watcher"]
    if args.record:
        argv.extend(["--record", args.record])
    # Do not pass agent-side GitHub configuration even on managed startup.
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith(("GH_", "GITHUB_"))}
    proc = subprocess.run([*argv, *command], capture_output=True, env=env, timeout=120)
    reply = json.loads(proc.stdout)
    if proc.returncode or reply["ok"] is not True:
        raise ValueError(f"{command[0]}: {reply['error']['code']}; inspect before retrying the same ID")
    return reply["result"]["value"]


def verify(args, registered):
    """Only a new scheduled attempt can demonstrate current target access."""
    watch_id = registered["id"]
    deadline = time.monotonic() + args.wait_seconds
    while True:
        watch = watcher(args, "show", watch_id)
        if watch["registrationRevision"] != registered["registrationRevision"]:
            raise ValueError("registration changed; inspect the watch")
        if watch["lifecycle"] not in ("active", "terminal") or watch["blockedReason"]:
            raise ValueError("inactive or blocked; inspect the watch before resuming")
        attempt_id = watch["lastAttemptId"]
        if attempt_id and attempt_id != registered["lastAttemptId"] and not watch["runningAttemptId"]:
            attempts = watcher(args, "attempts", watch_id, "--limit", "1")
            if attempts and attempts[0]["id"] == attempt_id:
                attempt = attempts[0]
                if attempt["registrationRevision"] != watch["registrationRevision"]:
                    raise ValueError("attempt belongs to an older registration")
                if attempt["outcome"] in ("failed", "interrupted"):
                    raise ValueError("Scheduled read failed. Inspect watcher attempts ID --limit 1; "
                                     "check profile, account, SSO, PR permissions and network. "
                                     "If sign-in is missing, ask the user to run gh auth login "
                                     "--hostname HOST --web in the selected profile, then rerun "
                                     "this command. Never switch another account.")
                if (attempt["outcome"] in ("idle", "accepted", "terminal")
                        and attempt["stateCommitted"] is True
                        and watch["lastSuccessAt"] == attempt["startedAt"]
                        and not watch["pendingOperationId"]):
                    return {"attemptId": attempt_id, "readAt": attempt["startedAt"],
                            "lifecycle": watch["lifecycle"], "revision": watch["registrationRevision"]}
        if watch["lifecycle"] == "terminal" or time.monotonic() >= deadline:
            return None
        time.sleep(min(2, max(0, deadline - time.monotonic())))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("url", help="https://HOST/OWNER/REPO/pull/NUMBER")
    parser.add_argument("--account", required=True, help="expected login, never an account switch")
    parser.add_argument("--target", required=True, help="durable receiving Telex address")
    parser.add_argument("--profile", type=Path, help=r"absolute gh directory (default: %%APPDATA%%\GitHub CLI)")
    parser.add_argument("--gh", type=Path, help=r"absolute gh.exe (default: %%ProgramFiles%%\GitHub CLI\gh.exe)")
    parser.add_argument("--telex", default="telex", help="Telex executable")
    parser.add_argument("--record", type=Path, help="absolute installation record if not the default")
    parser.add_argument("--wait-seconds", type=int, default=60, help="local verification window (default: 60)")
    parser.add_argument("--print-registration", action="store_true", help="print only, e.g. for a paused update")
    args = parser.parse_args()
    if not 0 <= args.wait_seconds <= 86400:
        parser.error("--wait-seconds must be 0 through 86400")
    status = {"access": "unverified"}
    try:
        spec = registration(args)
        if args.print_registration:
            sys.stdout.buffer.write(detector.encode(spec) + b"\n")
            return 0
        status["id"] = spec["id"]
        status.update({key: spec["parameters"][key] for key in ("host", "account", "ghConfigDir")})
        installation = watcher(args, "inspect")
        if (installation["installation"]["management"] != "managed"
                or installation["installation"]["selectionMatches"] is not True
                or installation["state"] not in ("healthy", "unowned")
                or installation["buildMatches"] is False):
            raise ValueError("check the managed installation and owner; do not start a private copy")
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "watch.json"
            path.write_bytes(detector.encode(spec))
            result = watcher(args, "register", path)
        status["registration"] = result["audit"]["action"]
        proof = verify(args, result["watch"])
        if proof:
            print(json.dumps({**status, **proof, "access": "verified", "url": args.url}))
            return 0
        status["detail"] = "No new committed read; inspect lifecycle, attempts and cadence before rechecking."
    except (ValueError, detector.ProfileError) as error:
        status["detail"] = str(error)
    except (KeyError, OSError, subprocess.TimeoutExpired, TypeError):
        status["detail"] = "Check executable paths, installation and watcher show by ID before retrying."
    print(json.dumps(status))
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
