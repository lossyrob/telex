"""Build and validate the exact same-build payload record used by release archives."""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile

from release_candidate import clean_environment, require

TARGETS = (
    "x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc",
    "x86_64-unknown-linux-gnu", "aarch64-apple-darwin", "x86_64-apple-darwin",
)


def member_names(target):
    require(target in TARGETS, f"unsupported bundle target: {target}")
    if "windows" in target:
        return ("telex.exe", "telex-watcher.exe")
    return ("telex", "telex-watcher", "watcher_process_guard")


def digest(contents):
    return hashlib.sha256(contents).hexdigest()


def manifest(contents, target, source_sha):
    return {
        "schema_version": 1,
        "build_id": source_sha,
        "members": [
            {"name": name, "sha256": digest(contents[name]), "build_id": source_sha}
            for name in member_names(target)
        ],
    }


def verify(contents, target, source_sha):
    names = member_names(target)
    require(set(contents) == {*names, "bundle.json", "LICENSE"},
            "unexpected, missing or partial release bundle members")
    require(all(contents.values()), "empty release bundle member")
    record = json.loads(contents["bundle.json"])
    require(record == manifest(contents, target, source_sha),
            "bundle member hash/build identity or schema mismatch")
    return record


def create(binary_directory, target, source_sha):
    contents = {name: (binary_directory / name).read_bytes() for name in member_names(target)}
    with tempfile.TemporaryDirectory(prefix="telex-bundle-metadata-") as directory:
        env = clean_environment(Path(directory))
        for index, name in enumerate(member_names(target)):
            binary = (binary_directory / name).resolve()
            arguments = ["--json", "version"] if index == 0 else ["--version"]
            result = subprocess.run([binary, *arguments], env=env, capture_output=True,
                                    text=True, encoding="utf-8", timeout=15, check=True)
            if index == 0:
                require(json.loads(result.stdout)["version"]["build_id"] == source_sha,
                        "Telex build identity mismatch")
            else:
                require(f"build {source_sha}" in result.stdout.splitlines(),
                        f"{name} build identity mismatch")
    record = manifest(contents, target, source_sha)
    (binary_directory / "bundle.json").write_text(json.dumps(record, indent=2) + "\n",
                                                  encoding="utf-8")
    return record


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary-directory", type=Path, required=True)
    parser.add_argument("--target", choices=TARGETS, required=True)
    parser.add_argument("--source-sha", required=True)
    args = parser.parse_args()
    print(json.dumps(create(args.binary_directory.resolve(), args.target, args.source_sha)))


if __name__ == "__main__":
    main()
