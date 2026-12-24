"""Validate the signing inputs without executing them. Bind native proofs to signed bytes."""

import hashlib
import json
import os
from pathlib import Path
import shutil
import struct
import sys

from release_policy import is_windows_rc


def members(target):
    if target.endswith("-pc-windows-msvc"):
        return ("telex.exe", "telex-watcher.exe")
    return ("telex", "telex-watcher", "watcher_process_guard")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def check_architecture(path, target):
    """The release matrix produces thin Mach-O executables and PE32+ images."""
    arm = target.startswith("aarch64-")
    with path.open("rb") as stream:
        if target.endswith("-pc-windows-msvc"):
            require(stream.read(2) == b"MZ", f"invalid DOS header: {path}")
            stream.seek(60)
            stream.seek(int.from_bytes(stream.read(4), "little"))
            header = struct.pack("<4sH", b"PE\0\0", 0xaa64 if arm else 0x8664)
        else:
            header = struct.pack("<II", 0xfeedfacf, 0x100000c if arm else 0x1000007)
        require(stream.read(len(header)) == header, f"wrong architecture or format: {path}")


def payload(directory, target):
    names = members(target)
    require({file.name for file in directory.iterdir()} == set(names),
            f"unexpected or missing payload files for {target}")
    hashes = {}
    for name in names:
        file = directory / name
        require(file.is_file() and not file.is_symlink(), f"invalid payload path: {file}")
        if "linux" not in target:
            check_architecture(file, target)
        hashes[name] = hashlib.sha256(file.read_bytes()).hexdigest()
    return hashes


def inspect_inputs(root, platform, *, x64_only=False):
    suffix = {"windows": "pc-windows-msvc", "macos": "apple-darwin"}[platform]
    require(not x64_only or platform == "windows", "only Windows supports x64-only signing")
    arches = ("x86_64",) if x64_only else ("x86_64", "aarch64")
    targets = [f"{arch}-{suffix}" for arch in arches]
    require({p.name for p in root.iterdir()} == {f"unsigned-{t}" for t in targets},
            "expected exactly one input directory per architecture")
    return {t: payload(root / f"unsigned-{t}", t) for t in targets}


def stage(root, target, dest, signed, hashes, event):
    require(signed in ("true", "false"), "missing signing policy")
    if "linux" not in target and event != "workflow_dispatch":
        require(signed == "true", "unsigned production release")
    source = root / f"unsigned-{target}"
    actual = payload(source, target)
    if signed == "true":
        require(json.loads(hashes)[target] == actual, "signed payload hash mismatch")
    dest.mkdir(parents=True, exist_ok=True)
    for name in actual:
        shutil.copyfile(source / name, dest / name)
        (dest / name).chmod(0o755)


if __name__ == "__main__":
    operation, value = sys.argv[1:]
    if operation == "stage":
        stage(Path("inputs"), value, Path("target") / value / "release",
              os.environ["SIGNED"], os.environ.get("SIGNED_HASHES"), os.environ["GITHUB_EVENT_NAME"])
    elif operation in ("check", "record"):
        x64_only = os.environ.get("X64_ONLY") == "true"
        if x64_only:
            event, ref = os.environ["GITHUB_EVENT_NAME"], os.environ["GITHUB_REF"]
            require((event == "workflow_dispatch" and ref == "refs/heads/main") or
                    (event == "push" and ref.startswith("refs/tags/") and
                     is_windows_rc(ref.removeprefix("refs/tags/"))),
                    "expected a main dispatch or a limited Windows RC tag")
        root = Path("inputs").absolute()
        receipt = inspect_inputs(root, value, x64_only=x64_only)
        if operation == "check" and value == "windows":
            with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8", newline="\n") as output:
                print("files<<EOF", file=output)
                for target, programs in receipt.items():
                    for name in programs:
                        print(root / f"unsigned-{target}" / name, file=output)
                print("EOF", file=output)
        if operation == "record":
            with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
                print("hashes=" + json.dumps(receipt, sort_keys=True), file=output)
    else:
        raise ValueError("unknown operation")
