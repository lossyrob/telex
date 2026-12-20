"""Native same-build bundle installation and genuine public upgrade evidence."""

import argparse
from contextlib import closing
import json
import os
from pathlib import Path
import platform
import shutil
import tarfile
import tempfile
import urllib.request
import zipfile

import release_bundle
import release_notes
from release_candidate import (
    CandidateServer, ROOT, create_fixture_root, digest, read_fixture_identity, require, unpack_binary,
)
from watcher_release_archive import OwnedDaemon, WatcherArchiveProof, EVENT_WATCH

RC3_TAG = "v0.3.0-rc.3"
RC3_SHA = "63caf6bb1339e4066886982554af2c2103f09854"
RC3_RELEASE_ID = 463923890
# Published Telex-only updaters. Each first hop installs the successor without Watcher;
# only RC3 refuses old-image force reinstalls, so v0.2.1 omits those controls.
PUBLIC_BASELINES = (
    {"key": "rc3", "label": "RC3", "tag": RC3_TAG, "sha": RC3_SHA, "release_id": RC3_RELEASE_ID,
     "prerelease": True, "force_controls": True},
    {"key": "v021", "label": "v0.2.1", "tag": "v0.2.1", "sha": "212b76a4c586101bdc2a53264e2a4c3e2326671a",
     "release_id": 400301560, "prerelease": False, "force_controls": False},
)
V030 = {"key": "v030", "label": "v0.3.0", "tag": "v0.3.0",
        "sha": "5a936921202d2f0cead0ec1510650c7b552d9cf7", "release_id": 485225426,
        "prerelease": False}


def unpack(archive, target, source_sha, directory):
    if "windows" in target:
        with zipfile.ZipFile(archive) as package:
            names = package.namelist()
            require(len(names) == len(set(names)), "duplicate archive members")
            contents = {name: package.read(name) for name in names}
    else:
        with tarfile.open(archive, "r:gz") as package:
            names = package.getnames()
            require(len(names) == len(set(names)) and all(row.isfile() for row in package),
                    "duplicate or non-regular archive members")
            contents = {name: package.extractfile(name).read() for name in names}
    record = release_bundle.verify(contents, target, source_sha)
    if os.environ.get("SIGNED") == "true":
        signed = json.loads(os.environ["SIGNED_HASHES"])[target]
        require({row["name"]: row["sha256"] for row in record["members"]} == signed,
                "packaged bytes differ from verified signing receipt")
    directory.mkdir()
    for name, data in contents.items():
        path = directory / name
        path.write_bytes(data)
        path.chmod(0o700 if name in release_bundle.member_names(target) else 0o600)
    return record


def selected(fixture, entrypoint, env):
    result = json.loads(fixture.telex(entrypoint, env, "version").stdout)
    version = result["version"]
    return {
        "entrypoint": str(entrypoint), "entrypoint_sha256": digest(entrypoint.read_bytes()),
        "current_exe": version["current_exe"], "build_id": version["build_id"],
        "current_exe_sha256": digest(Path(version["current_exe"]).read_bytes()),
        "current_tag": version["install"]["current_tag"],
        "current_binary": version["install"]["current_binary"],
        "selected_sha256": digest(Path(version["install"]["current_binary"]).read_bytes()),
        "current_watcher": version["install"].get("current_watcher"),
    }


def snapshot(root):
    names = ("current", "previous", "bin/telex.exe" if os.name == "nt" else "bin/telex")
    current = (root / "current").read_text().strip()
    binary = "telex.exe" if os.name == "nt" else "telex"
    return {name: digest((root / name).read_bytes()) if (root / name).exists() else None
            for name in (*names, f"versions/{current}/{binary}")}


def verify_installed(fixture, binary, env, bundle):
    metadata = json.loads(fixture.telex(binary, env, "version").stdout)["version"]["install"]
    current = Path(metadata["current_binary"])
    manifest = json.loads((current.parent / "manifest.json").read_text(encoding="utf-8"))
    require(manifest["bundle"] == bundle, "installed version lacks complete bundle metadata")
    watcher = Path(metadata["current_watcher"])
    require(watcher.is_file(), "installed Watcher is absent")
    for member in bundle["members"]:
        path = current if member["name"] == current.name else current.parent / "watcher" / member["name"]
        require(digest(path.read_bytes()) == member["sha256"], "installed bundle member differs")
    return current, watcher


def start_pinned(fixture, installed, watcher, env, report, admitted):
    fixture.telex(installed, env, "init")
    require(read_fixture_identity(Path(env["TELEX_RUN_DIR"])) is None,
            "isolated bundle fixture already has a daemon publication")
    admitted.append((installed, env))
    fixture.telex(installed, env, "daemon", "reconcile")
    identity = read_fixture_identity(Path(env["TELEX_RUN_DIR"]))
    require(identity is not None and identity["bootstrap_admission_version"] == 1,
            "ordinary CLI failed to bootstrap the selected admitted daemon")
    status = json.loads(fixture.telex(installed, env, "daemon", "status").stdout)
    require(status["instance_id"] == identity["instance_id"], "admitted daemon identity mismatch")
    report["daemons"].append(identity)
    fixture.bootstrap(ROOT / "telex-watcher" / "installation.ps1", installed, watcher, env)
    host = fixture.start(watcher, env)
    fixture.register(watcher, env, EVENT_WATCH, "event")
    fixture.until(lambda: fixture.committed_event(watcher, env), "bundled runtime receipt")
    fixture.watcher(watcher, env, "pause", EVENT_WATCH)
    evidence = fixture.evidence(watcher, env)
    record = Path(env["TELEX_HOME"]) / "watcher" / "installation.json"
    companion = record.with_name("installation.ps1")
    pinned = {str(path): digest(path.read_bytes()) for path in (installed, watcher, record, companion)}
    if os.name != "nt":
        guard = watcher.with_name("watcher_process_guard")
        pinned[str(guard)] = digest(guard.read_bytes())
    return host, pinned, evidence, identity


def verify_pinned(fixture, host, watcher, env, pinned, evidence):
    require(host.poll() is None, "file installation stopped the pinned Watcher")
    require(all(digest(Path(path).read_bytes()) == value for path, value in pinned.items()),
            "file installation changed a pinned file or record")
    require(fixture.evidence(watcher, env) == evidence, "installation changed operation/receipt evidence")
    companion = Path(env["TELEX_HOME"]) / "watcher" / "installation.ps1"
    stale = fixture.cli.run(
        [fixture.pwsh, "-NoProfile", "-NonInteractive", "-File", companion, "-Action", "verify"],
        env, expected=1)
    require("exact selected versioned binary" in stale.stderr,
            "changed selector did not produce the explicit record cutover signal")


def fresh_and_pinned(fixture, args, candidate, bundle, server, report, admitted):
    env = fixture.environment("fresh-bundle")
    if os.name != "nt":
        # Management rejects writable ancestors and needs room for its 64-byte socket key.
        env["HOME"] = env["USERPROFILE"] = str(fixture.root)
    env.update(TELEX_VERSION=args.tag, TELEX_UPGRADE_API_BASE=server.url,
               TELEX_UPGRADE_DOWNLOAD_BASE=server.url)
    command = ([fixture.pwsh, "-NoProfile", "-NonInteractive", "-File", ROOT / "install.ps1"]
               if os.name == "nt" else ["sh", ROOT / "install.sh"])
    fixture.cli.run(command, env)
    root = Path(env["TELEX_INSTALL_ROOT"])
    entrypoint = root / "bin" / candidate.name
    installed, watcher = verify_installed(fixture, entrypoint, env, bundle)
    require(digest(entrypoint.read_bytes()) == digest(installed.read_bytes()),
            "fresh launcher differs from verified installed CLI")
    report["proofs"].append({"scenario": "fresh-bundle-install",
                             "selected": selected(fixture, entrypoint, env)})
    host, pinned, evidence, _ = start_pinned(fixture, installed, watcher, env, report, admitted)
    # Different local labels exercise immutable promotion without publishing a tag.
    for tag in ("bundle-next", "bundle-current"):
        fixture.telex(candidate, env, "upgrade", "--from", candidate.parent,
                      "--version", tag, "--skip-drain")
    verify_pinned(fixture, host, watcher, env, pinned, evidence)
    report["proofs"].append({
        "scenario": "bundled-upgrade-pinned-runtime", "watcher_pid": host.pid,
        "pinned_hashes": pinned, "preserved_operation_and_receipts": evidence,
        "installation_record_cutover_required": True, "daemon_drain": "explicitly skipped",
    })
    gc = json.loads(fixture.telex(candidate, env, "gc", "--force").stdout)
    require(any(row["tag"] == args.tag and row["action"] == "keep"
                and "pinned" in row["reason"] for row in gc["entries"]),
            "gc failed to report retention of the stale pinned bundle")
    require(host.poll() is None and watcher.is_file(), "gc removed a running bundled Watcher")
    fixture.telex(candidate, env, "rollback", "--version", args.tag, "--skip-drain")
    verify_installed(fixture, entrypoint, env, bundle)
    require(fixture.evidence(watcher, env) == evidence, "rollback changed receipt evidence")
    report["proofs"].append({"scenario": "bundle-retention-and-rollback", "gc": gc})
    fixture.stop(host, watcher, env)


def legacy_completion(fixture, args, candidate, bundle, server, report):
    env = fixture.environment("legacy")
    env.update(TELEX_UPGRADE_API_BASE=server.url, TELEX_UPGRADE_DOWNLOAD_BASE=server.url)
    fixture.telex(candidate, env, "upgrade", "--from", candidate, "--version", args.tag, "--skip-drain")
    root = Path(env["TELEX_INSTALL_ROOT"])
    entrypoint = root / "bin" / candidate.name
    before = snapshot(root)
    result = json.loads(fixture.telex(entrypoint, env, *server.upgrade_args).stdout)
    require(result["status"] == "bundle_completed", "ordinary upgrade did not complete legacy version")
    require(snapshot(root) == before, "completion changed selector, launcher or selected Telex")
    verify_installed(fixture, entrypoint, env, bundle)
    manifest = root / "versions" / args.tag / "manifest.json"
    completed = manifest.read_bytes()
    again = json.loads(fixture.telex(entrypoint, env, *server.upgrade_args).stdout)
    require(again["status"] == "already_current" and manifest.read_bytes() == completed,
            "repeated completion was not unchanged")
    report["proofs"].append({"scenario": "legacy-completion", "result": result,
                             "selected_files": before, "repeat": again})


def public_download(url, metadata=False):
    request = urllib.request.Request(url, headers={"User-Agent": "telex-bundle-proof"})
    if metadata and os.environ.get("TELEX_PROOF_GITHUB_TOKEN"):
        request.add_unredirected_header("Authorization", "Bearer " + os.environ["TELEX_PROOF_GITHUB_TOKEN"])
    with urllib.request.urlopen(request, timeout=90) as response:
        return response.read()


def public_archive(fixture, args, baseline):
    label, tag, sha = baseline["label"], baseline["tag"], baseline["sha"]
    require(args.tag != tag, f"{label} first-hop proof needs a successor package version")
    release = json.loads(public_download(
        f"https://api.github.com/repos/lossyrob/telex/releases/tags/{tag}", metadata=True))
    reference = json.loads(public_download(
        f"https://api.github.com/repos/lossyrob/telex/git/ref/tags/{tag}", metadata=True))
    obj, tag_objects = reference["object"], []
    for _ in range(4):
        if obj["type"] == "commit":
            break
        require(obj["type"] == "tag" and len(obj["sha"]) == 40
                and all(char in "0123456789abcdef" for char in obj["sha"]),
                f"unsupported public {label} tag object")
        tag_objects.append(obj["sha"])
        obj = json.loads(public_download(
            f"https://api.github.com/repos/lossyrob/telex/git/tags/{obj['sha']}",
            metadata=True))["object"]
    require(obj["type"] == "commit" and obj["sha"] == sha, f"public {label} source identity changed")
    require(release["id"] == baseline["release_id"] and release["tag_name"] == tag
            and release["prerelease"] is baseline["prerelease"]
            and not release["draft"], f"public {label} release identity changed")
    name = f"telex-{tag}-{args.target}.zip"
    assets = {asset["name"]: asset for asset in release["assets"]}
    archive = public_download(assets[name]["browser_download_url"])
    sidecar = public_download(assets[name + ".sha256"]["browser_download_url"])
    require(sidecar.decode("utf-8-sig").split() == [digest(archive), name], f"{label} checksum mismatch")
    require(assets[name]["digest"] == "sha256:" + digest(archive)
            and assets[name + ".sha256"]["digest"] == "sha256:" + digest(sidecar),
            f"GitHub {label} payload digest mismatch")
    downloaded = fixture.root / name
    downloaded.write_bytes(archive)
    return downloaded, {
        "release_url": release["html_url"], "release_id": baseline["release_id"], "source_sha": sha,
        "annotated_tag_objects": tag_objects,
        "archive_sha256": digest(archive), "sidecar_sha256": digest(sidecar),
    }


def public_first_hop(fixture, args, candidate, bundle, server, report, baseline):
    key, label, tag, sha = baseline["key"], baseline["label"], baseline["tag"], baseline["sha"]
    downloaded, provenance = public_archive(fixture, args, baseline)
    old = unpack_binary(downloaded, fixture.root / f"public-{key}", True)
    env = fixture.environment(f"{key}-first-hop")
    fixture.telex(old, env, "upgrade", "--from", old, "--version", tag, "--skip-drain")
    root = Path(env["TELEX_INSTALL_ROOT"])
    entrypoint = root / "bin" / "telex.exe"
    launcher_env = {key: value for key, value in env.items() if key != "TELEX_LAUNCHER_ACTIVE"}
    before = selected(fixture, entrypoint, launcher_env)
    require(before["build_id"] == sha, f"installed entrypoint did not select public {label}")
    launcher_env.update(TELEX_UPGRADE_API_BASE=server.url, TELEX_UPGRADE_DOWNLOAD_BASE=server.url)
    first = json.loads(fixture.telex(entrypoint, launcher_env, *server.upgrade_args).stdout)
    require(first["release"]["verified"] and first["switch"]["switched_to"] == args.tag,
            f"public {label} did not perform the genuine verified first hop")
    destination = root / "versions" / args.tag
    require(not (destination / "watcher").exists()
            and not (destination / "telex-watcher.exe").exists(),
            f"{label} unexpectedly installed Watcher")
    control_env = {**launcher_env, "TELEX_LAUNCHER_ACTIVE": "1"}
    old_repeat = json.loads(fixture.telex(old, control_env, *server.upgrade_args).stdout)
    require(old_repeat["status"] == "already_current", f"old {label} control did not remain a no-op")
    force_controls = {}
    if baseline["force_controls"]:
        old_force = fixture.cli.telex(old, control_env, *server.upgrade_args, "--force", expected=1)
        require("caller does not match" in old_force.stderr,
                f"old {label} ordinary force control did not refuse selected-image admission")
        old_immutable = fixture.cli.telex(
            old, control_env, *server.upgrade_args, "--force", "--skip-drain", expected=1)
        require("immutable" in old_immutable.stderr,
                f"old {label} skip-drain force control bypassed immutability")
        force_controls = {"forced_old_force_stderr": old_force.stderr,
                          "forced_old_skip_drain_immutable_stderr": old_immutable.stderr}
    successor = selected(fixture, entrypoint, launcher_env)
    require(successor["build_id"] == args.source_sha
            and os.path.samefile(successor["current_exe"], destination / "telex.exe"),
            "ordinary installed entrypoint did not select the successor")
    unchanged = snapshot(root)
    completion = json.loads(fixture.telex(entrypoint, launcher_env, *server.upgrade_args).stdout)
    require(completion["status"] == "bundle_completed", "successor did not complete through the installed entrypoint")
    require(snapshot(root) == unchanged, "completion changed selected files")
    installed, watcher = verify_installed(fixture, entrypoint, launcher_env, bundle)
    # The actual old reader, not a copied struct, must accept additive bundle metadata.
    fixture.telex(old, control_env, "version", "--root", root)
    repeat = json.loads(fixture.telex(entrypoint, launcher_env, *server.upgrade_args).stdout)
    require(repeat["status"] == "already_current", "completed public-first-hop repeat changed version")
    fixture.bootstrap(ROOT / "telex-watcher" / "installation.ps1", installed, watcher, launcher_env)
    record = Path(launcher_env["TELEX_HOME"]) / "watcher" / "installation.json"
    bootstrap = {"record": json.loads(record.read_text(encoding="utf-8")),
                 "record_sha256": digest(record.read_bytes()),
                 "companion_sha256": digest(record.with_name("installation.ps1").read_bytes()),
                 "verified": True, "preflight": True}
    report[key] = {
        **provenance,
        "fixture_bindings": {key: env[key] for key in ("TELEX_HOME", "TELEX_DB", "TELEX_INSTALL_ROOT", "LOCALAPPDATA")},
        "mirror": server.url, "entrypoint_before": before, "selected_successor": successor,
        "first_hop": {"result": first, "watcher_absent": True},
        "forced_old_same_tag": old_repeat, **force_controls,
        "completion": completion, "repeat": repeat, "selected_files": unchanged,
        "entrypoint_selected_successor": True, "completion_preserved_selected_files": True,
        "same_root_bootstrap": bootstrap,
        "qualification": f"Genuine public {label}; exact-source release-packaged candidate served on loopback. "
                         "Two invocations, not one-command or real-agent uptake proof.",
    }


def public_bundled_upgrade(fixture, args, bundle, server, report, admitted):
    archive, provenance = public_archive(fixture, args, V030)
    require(provenance["archive_sha256"] == "8840fdd775a2704e97ebc08817094d5f0161863ada2c4f86e1c83501d4184ce0",
            "published v0.3.0 Windows x64 archive changed")
    contents = release_notes.windows_contents(archive.read_bytes(), args.target)
    previous = release_bundle.verify(contents, args.target, V030["sha"])
    old = unpack_binary(archive, fixture.root / "public-v030", True)
    env = fixture.environment("v030-bundled")
    # Install both published members with the published updater, not the candidate installer.
    with CandidateServer(archive, V030["tag"], args.target) as baseline:
        env.update(TELEX_UPGRADE_API_BASE=baseline.url, TELEX_UPGRADE_DOWNLOAD_BASE=baseline.url)
        fixture.telex(old, env, "upgrade", "--skip-drain")
    del env["TELEX_LAUNCHER_ACTIVE"]
    env.update(TELEX_UPGRADE_API_BASE=server.url, TELEX_UPGRADE_DOWNLOAD_BASE=server.url)
    root = Path(env["TELEX_INSTALL_ROOT"])
    entrypoint = root / "bin" / "telex.exe"
    installed, watcher = verify_installed(fixture, entrypoint, env, previous)
    before = selected(fixture, entrypoint, env)
    require(before["current_tag"] == V030["tag"] and before["build_id"] == V030["sha"]
            and os.path.samefile(before["current_exe"], installed), "wrong published v0.3.0 launcher")
    host, pinned, evidence, identity = start_pinned(fixture, installed, watcher, env, report, admitted)
    # A drained daemon can leave its capability file behind. Prove exit against
    # the original process handle instead of trying to drain that stale PID again.
    with closing(OwnedDaemon(identity, installed)) as daemon:
        upgrade = json.loads(fixture.telex(entrypoint, env, *server.upgrade_args).stdout)
        require(upgrade["release"]["verified"] and upgrade["switch"]["switched_to"] == args.tag
                and upgrade["drain"]["drained"] and daemon.wait(timeout=15) == 0,
                "v0.3.0 did not verify, drain and switch in one invocation")
        report["cleanup"].append({"daemon_pid": daemon.pid, "exit_code": 0, "joined": True})
    successor, _ = verify_installed(fixture, entrypoint, env, bundle)
    after = selected(fixture, entrypoint, env)
    require(after["current_tag"] == args.tag and after["build_id"] == args.source_sha
            and os.path.samefile(after["current_exe"], successor), "wrong bundled successor")
    unchanged = snapshot(root)
    manifest = successor.with_name("manifest.json")
    completed = manifest.read_bytes()
    repeat = json.loads(fixture.telex(entrypoint, env, *server.upgrade_args).stdout)
    require(repeat["status"] == "already_current" and snapshot(root) == unchanged
            and manifest.read_bytes() == completed, "ordinary repeat changed the selected bundle")
    forced = json.loads(fixture.telex(entrypoint, env, *server.upgrade_args, "--force").stdout)
    require(forced["status"] == "already_bundled" and forced["release"]["verified"] and not forced["runtime_changed"]
            and snapshot(root) == unchanged and manifest.read_bytes() == completed,
            "forced repeat changed the selected bundle")
    verify_installed(fixture, entrypoint, env, bundle)
    verify_pinned(fixture, host, watcher, env, pinned, evidence)
    fixture.stop(host, watcher, env)
    require(read_fixture_identity(Path(env["TELEX_RUN_DIR"])) in (None, identity),
            "unexpected successor daemon in the paused Watcher fixture")
    admitted.remove((installed, env))
    report["v030"] = {
        **provenance, "entrypoint_before": before, "selected_successor": after,
        "upgrade": upgrade, "repeat": repeat, "forced_repeat": forced,
        "selected_files": unchanged, "watcher_pid": host.pid, "pinned_hashes": pinned,
        "preserved_operation_and_receipts": evidence, "installation_record_cutover_required": True,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", required=True, type=Path)
    parser.add_argument("--target", required=True, choices=release_bundle.TARGETS)
    parser.add_argument("--source-sha", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--report", required=True, type=Path)
    args = parser.parse_args()
    args.archive, args.report = args.archive.resolve(), args.report.resolve()
    report = {"status": "failed", "source_sha": args.source_sha, "target": args.target,
              "host": platform.platform(), "commands": [], "daemons": [], "cleanup": [], "proofs": []}
    root = (create_fixture_root() if os.name == "nt" else
            Path(tempfile.mkdtemp(prefix="t", dir=Path.home().resolve())))
    fixture, admitted = None, []
    try:
        fixture = WatcherArchiveProof(root, report)
        archive, sidecar = args.archive.read_bytes(), Path(str(args.archive) + ".sha256").read_bytes()
        require(sidecar.decode("utf-8-sig").split() == [digest(archive), args.archive.name],
                "candidate archive checksum/name mismatch")
        bundle = unpack(args.archive, args.target, args.source_sha, root / "candidate")
        report["candidate"] = {"archive": str(args.archive), "sha256": digest(archive),
                               "sidecar_sha256": digest(sidecar), "bundle": bundle}
        candidate = root / "candidate" / release_bundle.member_names(args.target)[0]
        with CandidateServer(args.archive, args.tag, args.target) as server:
            report["candidate"]["served_alias"] = server.asset
            report["candidate"]["served_sidecar_sha256"] = digest(next(
                contents for path, contents in server.routes.items() if path.endswith(".sha256")))
            legacy_completion(fixture, args, candidate, bundle, server, report)
            fresh_and_pinned(fixture, args, candidate, bundle, server, report, admitted)
            if args.target == release_bundle.TARGETS[0]:
                for baseline in PUBLIC_BASELINES:
                    public_first_hop(fixture, args, candidate, bundle, server, report, baseline)
                public_bundled_upgrade(fixture, args, bundle, server, report, admitted)
            report["requests"] = server.requests
        report["status"] = "passed"
    except Exception as error:
        report["error"] = f"{type(error).__name__}: {error}"
        if fixture is not None:
            for child, binary, env, log in fixture.hosts:
                report.setdefault("runtime_logs", []).append(
                    {"path": log.name, "text": Path(log.name).read_text(encoding="utf-8")[-16384:]})
                if child.poll() is None:
                    try:
                        fixture.watcher(binary, env, "status")
                    except Exception as diagnostic:
                        report.setdefault("diagnostic_errors", []).append(str(diagnostic))
    finally:
        if fixture is not None:
            try:
                fixture.cleanup()
            except Exception as error:
                report["status"], report["cleanup_error"] = "failed", str(error)
            for binary, env in admitted:
                try:
                    identity = read_fixture_identity(Path(env["TELEX_RUN_DIR"]))
                    if identity is not None:
                        result = json.loads(fixture.telex(binary, env, "daemon", "stop", "--drain").stdout)
                        require(result["exited"] and result["server_pid"] == identity["server_pid"],
                                "authenticated drain did not confirm the exact admitted daemon exit")
                        report["cleanup"].append({"daemon_pid": identity["server_pid"],
                                                  "authenticated_exit": result, "exit_code": 0})
                except Exception as error:
                    report["status"], report["cleanup_error"] = "failed", str(error)
        processes = [] if fixture is None else [
            row[0] for row in (*fixture.hosts, *fixture.cli.daemons)]
        report["cleanup"].extend(
            {"owned_pid": process.pid, "joined": process.poll() is not None,
             "exit_code": process.poll()} for process in processes)
        if not report.get("cleanup_error") and all(process.poll() is not None for process in processes):
            try:
                shutil.rmtree(root)
                report["cleanup"].append({"fixture_root": str(root), "removed": True})
            except OSError as error:
                report["status"], report["cleanup_error"] = "failed", str(error)
        else:
            report["status"] = "failed"
            report.setdefault("cleanup_error", "owned process exit unproven; fixture retained")
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    require(report["status"] == "passed", report.get("error", report.get("cleanup_error", "native proof failed")))
    print(f"Bundled installation proof passed: {args.report}")


if __name__ == "__main__":
    main()
