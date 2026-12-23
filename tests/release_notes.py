"""Render GitHub release notes from the final, native-tested Windows ZIPs."""
import argparse
import io
import json
from pathlib import Path
import sys
import zipfile

import release_bundle
from release_candidate import digest, require

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / ".github/scripts"))
import release_policy


def verify_archive(name, archive, sidecar, proof):
    checksum = digest(archive)
    require(sidecar.decode("utf-8-sig").split() == [checksum, name],
            "checksum sidecar does not match archive bytes/name")
    candidate = proof["candidate"]
    require(candidate["sha256"] == checksum and candidate["sidecar_sha256"] == digest(sidecar)
            and candidate["served_alias"] == name, "archive/native proof mismatch")


def verify_install_receipt(receipt, target, source_sha, tag, candidate, bundle):
    # On tagged Windows builds, bundled_install checks the ZIP against the signer receipt.
    installed = receipt["candidate"]
    require(receipt["status"] == "passed" and receipt["source_sha"] == source_sha
            and receipt["target"] == target and installed["sha256"] == candidate["sha256"]
            and installed["sidecar_sha256"] == candidate["sidecar_sha256"]
            and installed["bundle"] == bundle, "same-build bundle/native install receipt mismatch")
    if target == release_bundle.TARGETS[0]:
        hop = receipt.get("v030")
        require(hop and hop["release_id"] == 485225426
                and hop["source_sha"] == hop["entrypoint_before"]["build_id"]
                == "5a936921202d2f0cead0ec1510650c7b552d9cf7"
                and hop["entrypoint_before"]["current_tag"] == "v0.3.0"
                and hop["pinned_hashes"].get(hop["entrypoint_before"]["current_watcher"])
                == "24574205fd22ef6364d4294abd7a9cd8e347590621d200dd5ba5bbb45f6d9d22"
                and hop["upgrade"]["release"]["verified"] and hop["upgrade"]["drain"]["drained"]
                and hop["upgrade"]["switch"]["switched_to"] == hop["selected_successor"]["current_tag"] == tag
                and hop["selected_successor"]["build_id"] == source_sha
                and hop["selected_successor"]["current_watcher"]
                and hop["repeat"]["status"] == "already_current"
                and hop["forced_repeat"]["status"] == "already_bundled"
                and hop["forced_repeat"]["release"]["verified"] and not hop["forced_repeat"]["runtime_changed"]
                and hop["preserved_operation_and_receipts"]["receipts"]
                and hop["installation_record_cutover_required"],
                "missing or inconsistent public v0.3.0 bundled upgrade proof")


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
    for target in release_policy.public_targets(args.tag, release_bundle.TARGETS):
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
        verify_install_receipt(installed, target, args.source_sha, args.tag, proof["candidate"], bundle)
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
