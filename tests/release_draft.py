"""Verify uploaded prerelease bytes before publishing the exact verified draft."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import tarfile
import tomllib
import zipfile
import release_bundle

ROOT = Path(__file__).resolve().parent.parent
TARGETS = release_bundle.TARGETS
MODULES = ("extension.mjs", "busy-state.mjs", "probe-protocol.mjs")


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def load(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


class GitHub:
    def __init__(self, repo):
        require(re.fullmatch(r"[\w.-]+/[\w.-]+", repo), "invalid repository")
        self.prefix = f"repos/{repo}/"

    def request(self, path, *, binary=False, payload=None):
        command = ["gh", "api", self.prefix + path]
        if binary:
            command += ["-H", "Accept: application/octet-stream"]
        if payload is not None:
            command += ["--method", "PATCH", "--input", "-"]
        result = subprocess.run(
            command, input=json.dumps(payload).encode() if payload is not None else None,
            capture_output=True, timeout=120, check=False,
        )
        require(result.returncode == 0,
                f"GitHub request failed for {path}; no automatic publication retry")
        return result.stdout if binary else json.loads(result.stdout)


def source_identity(head):
    actual = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    require(actual == head, "checkout/source mismatch")
    return subprocess.check_output(["git", "rev-parse", "HEAD^{tree}"], cwd=ROOT, text=True).strip()


def successful_proof(proof, head, tag):
    require(proof.get("status") == "passed" and proof.get("source_sha") == head,
            "native proof did not pass for this source")
    require(proof.get("candidate_tag") == tag, "native proof candidate tag mismatch")
    require(proof["baseline"]["source_sha"] == "636ecce360de80bbcbc0d18a61d6d6cdbbcf23f3"
            and proof["baseline"]["release_id"] == 359082164, "genuine baseline mismatch")
    clean_proof(proof)
    scenarios = {row["scenario"] for row in proof["proofs"]}
    require({
        "wrong-checksum", "missing-sidecar", "missing-target", "tag-binary-mismatch",
        "implicit-prerelease", "released-schema2-upgrade", "preexisting-schema3",
        "candidate-implicit-prerelease", "fresh-install-tamper",
    } <= scenarios and bool(scenarios & {"fresh-install.sh", "fresh-install.ps1"}),
        "native proof lacks required upgrade/install/negative controls")


def clean_proof(proof, *, killed_daemon_pid=None):
    require(not any(proof.get(key) for key in ("error", "cleanup_error", "owned_cleanup_errors")),
            "proof or cleanup failed")
    require(proof["cleanup"][-1].get("removed") is True, "fixture root cleanup unproven")
    require(all(row["exit_code"] == (1 if killed_daemon_pid is not None
                                     and row.get("pid") == killed_daemon_pid else 0)
                for row in proof["cleanup"] if "exit_code" in row),
            "owned daemon did not exit successfully")
    require(all(row.get("joined") is True for row in proof["cleanup"] if "owned_pid" in row),
            "owned process join unproven")


def verify_windows_bridge(proof):
    scenarios = [row["scenario"] for row in proof["proofs"]]
    required = {"inherited-profile-live-rc1-bundle", "binding-lock-owner-death",
                "installer-unbound-refusal-preserved", "registry-oversized-refused",
                "registry-directory-refused", "simulated-app-idle-unload"}
    require(set(scenarios) == required and len(scenarios) == len(required),
            "Windows bridge scenarios missing or duplicated")
    unload = proof["proofs"][scenarios.index("simulated-app-idle-unload")]
    pid = unload.get("killed_daemon_pid")
    predecessor, successor = unload.get("predecessor_instance"), unload.get("successor_instance")
    daemons = proof["daemons"]
    require(type(pid) is int and pid > 0 and predecessor and successor and predecessor != successor
            and daemons[-1]["pid"] == pid and daemons[-1]["instance_id"] == predecessor,
            "forced exit does not identify the owned unload predecessor")
    require(unload.get("queued_push") is True and unload.get("attended_after_session_start") is True
            and unload.get("drain", {}).get("drain") is True, "Windows bridge recovery unproven")
    require(sorted(row["pid"] for row in proof["cleanup"] if "exit_code" in row)
            == sorted(row["pid"] for row in daemons)
            and sum(row["pid"] == pid for row in daemons) == 1,
            "Windows bridge daemon cleanup receipts missing or ambiguous")
    clean_proof(proof, killed_daemon_pid=pid)


def local_manifest(args, tree):
    version = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
    require(args.tag == "v" + version and "-" in version.split("+", 1)[0],
            "only a matching SemVer prerelease may use this publisher")
    require(load(ROOT / "copilot/plugin/plugin.json")["version"] == version, "plugin version mismatch")
    marketplace = load(ROOT / ".github/plugin/marketplace.json")
    require(marketplace["metadata"]["version"] == version and
            next(row for row in marketplace["plugins"] if row["name"] == "telex")["version"] == version,
            "marketplace version mismatch")
    assets, receipts = {}, {}

    def evidence(path):
        receipts[str(path.relative_to(args.evidence))] = sha(path.read_bytes())
        return load(path)

    for target in TARGETS:
        directory = args.evidence / f"release-evidence-{target}"
        build = evidence(directory / "build.json")
        require(build["source_sha"] == build["checkout_sha"] == args.source_sha
                and build["source_tree"] == tree and build["target"] == target
                and str(build["workflow_run"]) == str(args.run_id)
                and str(build["workflow_attempt"]) == str(args.attempt)
                and build["features"] == "default + entra", "native build receipt mismatch")
        require(build["binary"]["version"]["build_id"] == args.source_sha and
                build["binary"]["version"]["package_version"] == version, "native binary metadata mismatch")
        proof = evidence(directory / "release-proof.json")
        successful_proof(proof, args.source_sha, args.tag)
        require(proof["target"] == target, "native proof target mismatch")
        extension = "zip" if "windows" in target else "tar.gz"
        name = f"telex-{args.tag}-{target}.{extension}"
        archive, sidecar = args.dist / name, args.dist / (name + ".sha256")
        archive_bytes, sidecar_bytes = archive.read_bytes(), sidecar.read_bytes()
        require(sidecar_bytes.decode("utf-8-sig").split() == [sha(archive_bytes), name],
                "checksum sidecar does not match archive bytes/name")
        require(proof["candidate"]["sha256"] == sha(archive_bytes) and
                proof["candidate"]["sidecar_sha256"] == sha(sidecar_bytes) and
                proof["candidate"]["served_alias"] == name, "archive/native proof mismatch")
        members = {*release_bundle.member_names(target), "bundle.json", "LICENSE"}
        if extension == "zip":
            with zipfile.ZipFile(archive) as package:
                require(len(package.namelist()) == len(members) and set(package.namelist()) == members,
                        "unexpected or duplicate archive members")
                contents = {name: package.read(name) for name in members}
        else:
            with tarfile.open(archive, "r:gz") as package:
                require(len(package.getmembers()) == len(members) and set(package.getnames()) == members
                        and all(row.isfile() for row in package.getmembers()), "unsafe archive members")
                contents = {name: package.extractfile(name).read() for name in members}
        bundle = release_bundle.verify(contents, target, args.source_sha)
        binary = contents["telex.exe" if extension == "zip" else "telex"]
        watcher_hash = sha(contents["telex-watcher.exe" if extension == "zip" else "telex-watcher"])
        bundled = evidence(directory / "bundled-install-proof.json")
        require(bundled["status"] == "passed" and bundled["source_sha"] == args.source_sha
                and bundled["target"] == target
                and bundled["candidate"]["sha256"] == sha(archive_bytes)
                and bundled["candidate"]["sidecar_sha256"] == sha(sidecar_bytes)
                and bundled["candidate"]["bundle"] == bundle,
                "same-build bundle/native install receipt mismatch")
        clean_proof(bundled)
        require({"fresh-bundle-install", "legacy-completion", "bundled-upgrade-pinned-runtime",
                 "bundle-retention-and-rollback"} <= {row["scenario"] for row in bundled["proofs"]},
                "native bundle proof lacks required scenarios")
        if target == TARGETS[0]:
            rc3 = bundled["rc3"]
            require(rc3["source_sha"] == "63caf6bb1339e4066886982554af2c2103f09854"
                    and rc3["first_hop"]["watcher_absent"]
                    and rc3["forced_old_same_tag"]["status"] == "already_current"
                    and rc3["completion"]["status"] == "bundle_completed"
                    and rc3["entrypoint_selected_successor"]
                    and rc3["completion_preserved_selected_files"],
                    "genuine public RC3 installed-entrypoint completion proof missing")
            bootstrap = rc3["same_root_bootstrap"]
            record = bootstrap["record"]
            require(bootstrap["verified"] and bootstrap["preflight"]
                    and record["telexBuildId"] == args.source_sha
                    and record["watcherSha256"] == watcher_hash
                    and record["configRoot"] == rc3["fixture_bindings"]["TELEX_HOME"]
                    and record["installRoot"] == rc3["fixture_bindings"]["TELEX_INSTALL_ROOT"]
                    and record["telexExecutable"] == rc3["selected_successor"]["current_binary"]
                    and record["verificationToolSha256"] == bootstrap["companion_sha256"]
                    == sha((ROOT / "telex-watcher/installation.ps1").read_bytes()),
                    "RC3 same-root documented bootstrap proof mismatch")
        require(sha(binary) == proof["candidate"]["binary_sha256"], "archive binary/native proof mismatch")
        require(all((ROOT / "copilot/bridge" / module).read_bytes() in binary for module in MODULES),
                "embedded bridge differs from tagged source")
        if "windows" in target:
            observer = evidence(directory / "native-file-observer.json")
            require(observer["status"] == "passed" and observer["tests_run"] == 4 and observer["skipped"] == 0,
                    "native Windows observer proof missing")
            bridge = evidence(directory / "bridge-windows.json")
            require(bridge["status"] == "passed" and bridge["source_sha"] == args.source_sha
                    and bridge["binary_sha256"] == sha(binary), "Windows bridge/source proof mismatch")
            verify_windows_bridge(bridge)
            for path, digest in bridge["source_files_sha256"].items():
                local = ROOT / Path(path.replace("\\", "/"))
                require(local.resolve().is_relative_to(ROOT.resolve()) and sha(local.read_bytes()) == digest,
                        "Windows bridge proof/source bytes mismatch")
        if "apple" in target:
            path = directory / "process-exit-test.log"
            contents = path.read_text(encoding="utf-8-sig")
            require("test session_watch::tests::exit_watch_reports_an_unreaped_exited_child_as_exited ... ok"
                    in contents and "1 passed; 0 failed;" in contents, "macOS exit-watch proof missing")
            receipts[str(path.relative_to(args.evidence))] = sha(path.read_bytes())
        if target == TARGETS[0]:
            watcher = evidence(directory / "watcher-archive-proof.json")
            require(watcher["ok"] and not watcher.get("error") and not watcher.get("cleanup_error")
                    and watcher["candidate_source_sha"] == args.source_sha
                    and watcher["baseline_source_sha"] == "7036e7103aae4416cf0a0e2030175dc901ece893"
                    and watcher["source_baseline"]["registry"]["version"] == 2
                    and watcher["upgrade"]["registry_after_open"]["version"] == 3
                    and watcher["upgrade"]["preserved_operation_and_receipts"]
                    and watcher["upgrade"]["backup_restore"]
                    and watcher["fresh_install"]["event"]["status"] == "accepted",
                    "Watcher upgrade/install/backup proof missing")
            require(watcher["artifacts"]["archive_sha256"] == sha(archive_bytes)
                    and watcher["artifacts"]["archive_telex_sha256"] == sha(binary)
                    and watcher["artifacts"]["archive_watcher_sha256"] == watcher_hash,
                    "Watcher archive/payload receipt mismatch")
        for path, contents in ((archive, archive_bytes), (sidecar, sidecar_bytes)):
            assets[path.name] = {"sha256": sha(contents), "bytes": len(contents)}
    require({path.name for path in args.dist.iterdir()} == set(assets), "unexpected local release files")
    pg = evidence(args.evidence / "release-evidence-postgres/postgres-release-proof.json")
    successful_proof(pg, args.source_sha, args.tag)
    linux = f"telex-{args.tag}-x86_64-unknown-linux-gnu.tar.gz"
    require(pg["candidate"]["sha256"] == assets[linux]["sha256"]
            and pg["coverage"]["postgres"] == "executed"
            and {row["scenario"] for row in pg["proofs"] if row.get("backend") == "postgres"} == {
                "released-schema2-upgrade", "preexisting-schema3"}
            and sum("postgres_schema_dropped" in row for row in pg["cleanup"]) == 2,
            "PostgreSQL proof/archive/cleanup mismatch")
    return assets, receipts


def tag_guard(client, args):
    obj = client.request("git/ref/tags/" + args.tag)["object"]
    for _ in range(4):
        if obj["type"] == "commit":
            require(obj["sha"] == args.source_sha, "tag source moved")
            return
        require(obj["type"] == "tag", "unsupported tag object")
        obj = client.request("git/tags/" + obj["sha"])["object"]
    raise RuntimeError("tag nesting exceeds supported bound")


def remote_state(client, args, assets, notes):
    release = client.request(f"releases/{args.release_id}")
    require(release["id"] == args.release_id and release["tag_name"] == args.tag
            and release["draft"] is True and release["prerelease"] is True,
            "release is not the expected unpublished prerelease draft")
    require(notes.strip() in release["body"], "release cautions absent from draft")
    rows = client.request(f"releases/{args.release_id}/assets?per_page=100")
    require(len(rows) == len(assets) and {row["name"] for row in rows} == set(assets),
            "uploaded draft has missing, extra or duplicate assets")
    result = {}
    for row in rows:
        expected = assets[row["name"]]
        require(row["state"] == "uploaded" and row["size"] == expected["bytes"],
                "draft asset incomplete or wrong size")
        require(row.get("digest") in (None, "sha256:" + expected["sha256"]), "provider asset digest mismatch")
        result[row["name"]] = {**expected, "id": row["id"], "state": row["state"],
                               "provider_digest": row.get("digest")}
    tag_guard(client, args)
    latest = client.request("releases/latest")
    require(latest["tag_name"] == args.stable_tag and not latest["draft"] and not latest["prerelease"],
            "stable Latest changed")
    return {"assets": result, "body_sha256": sha(release["body"].encode()),
            "updated_at": release["updated_at"], "latest_id": latest["id"], "latest_tag": latest["tag_name"]}


def verify(client, args, tree, assets, receipts):
    notes = (ROOT / "docs/releases" / (args.tag + ".md")).read_text(encoding="utf-8")
    state = remote_state(client, args, assets, notes)
    for name, row in state["assets"].items():
        downloaded = client.request(f"releases/assets/{row['id']}", binary=True)
        require(len(downloaded) == row["bytes"] and sha(downloaded) == row["sha256"],
                "uploaded draft bytes differ from verified native artifact: " + name)
    require(remote_state(client, args, assets, notes) == state, "draft changed during byte verification")
    return {"status": "verified", "tag": args.tag, "source_sha": args.source_sha, "tree": tree,
            "release_id": args.release_id, "run_id": args.run_id, "attempt": args.attempt,
            "state": state, "native_receipts_sha256": receipts,
            "verification": "All ten authenticated draft downloads equal native-proven archives/sidecars; source, payloads, notes and stable Latest checked before publication."}


def finalize(client, args, tree):
    report = load(args.report)
    require(report["status"] == "verified" and report["source_sha"] == args.source_sha
            and report["tree"] == tree and report["tag"] == args.tag
            and report["release_id"] == args.release_id and report["run_id"] == args.run_id
            and report["attempt"] == args.attempt, "no matching successful draft verification")
    assets = report["state"]["assets"]
    for name, row in assets.items():
        require(sha((args.dist / name).read_bytes()) == row["sha256"], "local artifact changed after verification")
    notes = (ROOT / "docs/releases" / (args.tag + ".md")).read_text(encoding="utf-8")
    require(remote_state(client, args, assets, notes) == report["state"],
            "draft/source/Latest changed after verification; refusing publication")
    published = client.request(f"releases/{args.release_id}", payload={
        "draft": False, "prerelease": True, "make_latest": "false"})
    require(published["id"] == args.release_id and published["tag_name"] == args.tag
            and published["draft"] is False and published["prerelease"] is True,
            "publication response mismatch; inspect before taking any further action")
    latest = client.request("releases/latest")
    require(latest["id"] == report["state"]["latest_id"] and latest["tag_name"] == args.stable_tag,
            "stable Latest changed during publication")
    return {"release_id": published["id"], "url": published["html_url"],
            "draft": published["draft"], "prerelease": published["prerelease"],
            "verified_receipt_sha256": sha(args.report.read_bytes())}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--source-sha", required=True)
    parser.add_argument("--run-id", required=True, type=int)
    parser.add_argument("--attempt", required=True, type=int)
    parser.add_argument("--release-id", required=True, type=int)
    parser.add_argument("--stable-tag", default="v0.2.1")
    parser.add_argument("--dist", type=Path, default=Path("dist"))
    parser.add_argument("--evidence", type=Path, default=Path("native-evidence"))
    parser.add_argument("--report", type=Path, default=Path("evidence/draft-verification.json"))
    parser.add_argument("--finalize", action="store_true")
    args = parser.parse_args()
    require(re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+-[0-9A-Za-z.+-]+", args.tag), "invalid prerelease tag")
    require(re.fullmatch(r"[a-f0-9]{40}|[a-f0-9]{64}", args.source_sha), "invalid source SHA")
    tree = source_identity(args.source_sha)
    client = GitHub(args.repo)
    if args.finalize:
        print(json.dumps(finalize(client, args, tree)))
        return
    try:
        assets, receipts = local_manifest(args, tree)
        report = verify(client, args, tree, assets, receipts)
    except (OSError, ValueError, KeyError, RuntimeError, subprocess.SubprocessError) as error:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps({"status": "failed", "error": str(error)}) + "\n", encoding="utf-8")
        raise
    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(f"Verified draft {args.release_id}: {len(assets)} actual asset downloads; not yet published")


if __name__ == "__main__":
    main()
