"""Exact partial public releases. No dispatch input selects public assets."""
import json
import os
from pathlib import Path


WINDOWS_RCS = ("v0.4.0-rc.1", "v0.4.0-rc.2")
WINDOWS_X64 = "x86_64-pc-windows-msvc"
LINUX_X64 = "x86_64-unknown-linux-gnu"


def public_targets(tag, targets):
    return (WINDOWS_X64,) if tag in WINDOWS_RCS else targets


def proof_targets(tag, targets):
    return (WINDOWS_X64, LINUX_X64) if tag in WINDOWS_RCS else targets


def select(event, ref, request):
    if event == "push" and ref.startswith("refs/tags/v"):
        tag = ref.removeprefix("refs/tags/")
        mode = "windows-x64" if tag in WINDOWS_RCS else "both"
    elif event == "workflow_dispatch" and (request == "none" or ref == "refs/heads/main"):
        tag, mode = None, request
        if mode == "windows-x64":
            import tomllib

            with open("Cargo.toml", "rb") as manifest:
                tag = "v" + tomllib.load(manifest)["package"]["version"]
    else:
        raise ValueError("expected a version tag push or authorized dispatch")
    if mode not in ("none", "windows", "windows-x64", "macos", "both"):
        raise ValueError("unknown signing mode")
    targets = json.loads(Path(__file__).with_name("release-targets.json").read_text())
    if mode == "windows-x64":
        selected = proof_targets(tag, (WINDOWS_X64,))
        targets = [row for row in targets if row["target"] in selected]
        if sorted(row["target"] for row in targets) != sorted(selected):
            raise ValueError("missing or duplicate limited release target")
    return {
        "windows": mode in ("windows", "windows-x64", "both"),
        "macos": mode in ("macos", "both"),
        "x64_only": mode == "windows-x64",
        "limited_rc": tag in WINDOWS_RCS,
        "targets": targets,
    }


if __name__ == "__main__":
    policy = select(os.environ["GITHUB_EVENT_NAME"], os.environ["GITHUB_REF"], os.environ.get("REQUEST"))
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8", newline="\n") as output:
        for key, value in policy.items():
            print(f"{key}={json.dumps(value)}", file=output)
