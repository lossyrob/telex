"""Windows x64 release candidates. No dispatch input selects public assets."""
import json
import os
from pathlib import Path
import re


WINDOWS_X64 = "x86_64-pc-windows-msvc"
LINUX_X64 = "x86_64-unknown-linux-gnu"


def is_windows_rc(tag):
    return tag is not None and re.fullmatch(r"v0\.4\.0-rc\.[1-9][0-9]*", tag) is not None


def public_targets(tag, targets):
    return (WINDOWS_X64,) if is_windows_rc(tag) else targets


def proof_targets(tag, targets):
    return (WINDOWS_X64, LINUX_X64) if is_windows_rc(tag) else targets


def select(event, ref, request):
    if event == "push" and ref.startswith("refs/tags/v"):
        tag = ref.removeprefix("refs/tags/")
        mode = "windows-x64" if is_windows_rc(tag) else "both"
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
        "limited_rc": is_windows_rc(tag),
        "targets": targets,
    }


if __name__ == "__main__":
    policy = select(os.environ["GITHUB_EVENT_NAME"], os.environ["GITHUB_REF"], os.environ.get("REQUEST"))
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8", newline="\n") as output:
        for key, value in policy.items():
            print(f"{key}={json.dumps(value)}", file=output)
