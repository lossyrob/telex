"""Render GitHub release notes from the final, native-tested Windows ZIPs."""
import argparse
import io
import json
from pathlib import Path
import zipfile

import release_bundle
from release_candidate import digest, require


def verify_archive(name, archive, sidecar, proof):
    checksum = digest(archive)
    require(sidecar.decode("utf-8-sig").split() == [checksum, name],
            "checksum sidecar does not match archive bytes/name")
    candidate = proof["candidate"]
    require(candidate["sha256"] == checksum and candidate["sidecar_sha256"] == digest(sidecar)
            and candidate["served_alias"] == name, "archive/native proof mismatch")


def verify_install_receipt(receipt, target, source_sha, candidate, bundle):
    # On tagged Windows builds, bundled_install checks the ZIP against the signer receipt.
    installed = receipt["candidate"]
    require(receipt["status"] == "passed" and receipt["source_sha"] == source_sha
            and receipt["target"] == target and installed["sha256"] == candidate["sha256"]
            and installed["sidecar_sha256"] == candidate["sidecar_sha256"]
            and installed["bundle"] == bundle, "same-build bundle/native install receipt mismatch")


def windows_contents(archive, target):
    members = {*release_bundle.member_names(target), "bundle.json", "LICENSE"}
    with zipfile.ZipFile(io.BytesIO(archive)) as package:
        require(len(package.namelist()) == len(members) and set(package.namelist()) == members,
                "unexpected or duplicate archive members")
        return {name: package.read(name) for name in members}


def render(args, root):
    # Every tag, stable or prerelease, publishes its curated notes ahead of the hash table.
    curated = root / "docs/releases" / (args.tag + ".md")
    require(curated.is_file(), f"missing curated release notes {curated.name}")
    notes = curated.read_text(encoding="utf-8").rstrip()
    require(notes, "missing curated release notes")
    lines = [notes, ""]
    lines.extend([
        "## Windows executable SHA-256", "",
        f"Release `{args.tag}`. Build ID (source commit): `{args.source_sha}`.", "",
        "| Target | Executable | SHA-256 |", "| --- | --- | --- |",
    ])
    for target in release_bundle.TARGETS:
        if "windows" not in target:
            continue
        path = args.dist / f"telex-{args.tag}-{target}.zip"
        archive = path.read_bytes()
        directory = args.evidence / f"release-evidence-{target}"
        proof = json.loads((directory / "release-proof.json").read_text(encoding="utf-8-sig"))
        # bundle.json records the build but not the architecture.
        require(proof["status"] == "passed" and proof["target"] == target
                and proof["source_sha"] == args.source_sha and proof["candidate_tag"] == args.tag,
                "Windows native proof identity mismatch")
        verify_archive(path.name, archive, path.with_suffix(".zip.sha256").read_bytes(), proof)
        bundle = release_bundle.verify(windows_contents(archive, target), target, args.source_sha)
        installed = json.loads((directory / "bundled-install-proof.json").read_text(encoding="utf-8-sig"))
        verify_install_receipt(installed, target, args.source_sha, proof["candidate"], bundle)
        for member in bundle["members"]:
            lines.append(f"| `{target}` | `{member['name']}` | `{member['sha256']}` |")
    lines.extend([
        "", "These hashes identify files inside the ZIP, not the ZIP itself. A match does not prove safety. "
        "If Defender flags a file, keep it quarantined and follow the "
        "[response guide](https://github.com/lossyrob/telex/blob/main/SECURITY.md#windows-defender-alerts).",
    ])
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--source-sha", required=True)
    parser.add_argument("--dist", type=Path, default=Path("dist"))
    parser.add_argument("--evidence", type=Path, default=Path("native-evidence"))
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    args.output.write_text(render(args, Path(__file__).resolve().parent.parent), encoding="utf-8")
