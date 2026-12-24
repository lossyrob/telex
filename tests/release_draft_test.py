"""Offline draft publication controls: no real GitHub or candidate binaries."""
import copy
import importlib.util
import io
import json
import os
from pathlib import Path
import tarfile
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch
import zipfile

import bundled_install

spec = importlib.util.spec_from_file_location("release_draft", Path(__file__).with_name("release_draft.py"))
draft = importlib.util.module_from_spec(spec)
spec.loader.exec_module(draft)


class FixtureGitHub:
    def __init__(self, args, assets, contents):
        self.args, self.contents = args, contents
        self.assets = [
            {"id": index, "name": name, "state": "uploaded", "size": row["bytes"],
             "digest": "sha256:" + row["sha256"]}
            for index, (name, row) in enumerate(assets.items(), 1)
        ]
        self.release = {"id": args.release_id, "tag_name": args.tag, "draft": True,
                        "prerelease": True, "body": draft.release_notes.render(args, draft.ROOT) + "\nGenerated notes",
                        "updated_at": "2026-11-30T00:00:00Z", "html_url": "https://example.invalid/release"}
        self.latest = {"id": 21, "tag_name": args.stable_tag, "draft": False, "prerelease": False}
        self.tag_sha = args.source_sha
        self.patches, self.downloads = [], []

    def request(self, path, *, binary=False, payload=None):
        if payload is not None:
            self.patches.append(payload)
            self.release.update(draft=payload["draft"], prerelease=payload["prerelease"])
            return copy.deepcopy(self.release)
        if path.startswith("git/ref/tags/"):
            return {"object": {"type": "commit", "sha": self.tag_sha}}
        if path == "releases/latest":
            return copy.deepcopy(self.latest)
        if path.endswith("/assets?per_page=100"):
            return copy.deepcopy(self.assets)
        if binary:
            identity = int(path.rsplit("/", 1)[1])
            self.downloads.append(identity)
            return self.contents[identity]
        return copy.deepcopy(self.release)


class DraftTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.args = SimpleNamespace(
            tag="v0.3.0-rc.3", source_sha="a" * 40, run_id=123, attempt=1, release_id=42,
            stable_tag="v0.2.1", dist=self.root / "dist", evidence=self.root / "native-evidence",
            report=self.root / "verification.json")
        self.args.dist.mkdir()
        self.patch = patch.object(draft, "ROOT", self.root)
        self.patch.start()
        self.addCleanup(self.patch.stop)
        self.write("docs/releases/v0.3.0+build-1.md", "Stable notes\n")
        self.write("telex-watcher/installation.ps1", "fixture bootstrap")
        for module in draft.MODULES:
            self.write("copilot/bridge/" + module, "source for " + module)
        self.binary = b"binary " + b" ".join((self.root / "copilot/bridge" / m).read_bytes() for m in draft.MODULES)
        self.prepare_release(draft.TARGETS)

    def prepare_release(self, targets, *, proof_only_linux=False):
        version = self.args.tag[1:]
        self.write("Cargo.toml", f'[package]\nversion="{version}"\n')
        self.json("copilot/plugin/plugin.json", {"version": version})
        self.json(".github/plugin/marketplace.json", {"metadata": {"version": version},
                  "plugins": [{"name": "telex", "version": version}]})
        self.write(f"docs/releases/{self.args.tag}.md", "Required cautions\n")
        for target in targets:
            self.native(target)
        linux = self.proof("x86_64-unknown-linux-gnu")
        for row in linux["proofs"]:
            if row["scenario"] in ("released-schema2-upgrade", "preexisting-schema3"):
                row["backend"] = "postgres"
        linux["coverage"] = {"postgres": "executed"}
        linux["cleanup"] = [{"postgres_schema_dropped": "one"}, {"postgres_schema_dropped": "two"},
                            {"fixture_root": "fixture", "removed": True}]
        self.json("native-evidence/release-evidence-postgres/postgres-release-proof.json", linux)
        if proof_only_linux:
            proof = self.args.evidence / "linux-proof"
            proof.mkdir()
            for path in self.args.dist.glob("*.tar.gz*"):
                path.rename(proof / path.name)
        self.assets, self.receipts = draft.local_manifest(self.args, "b" * 40)
        self.contents = {index: (self.args.dist / name).read_bytes()
                         for index, name in enumerate(self.assets, 1)}
        self.client = FixtureGitHub(self.args, self.assets, self.contents)

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def json(self, name, data):
        self.write(name, json.dumps(data))

    def proof(self, target):
        suffix = ".zip" if "windows" in target else ".tar.gz"
        name = f"telex-{self.args.tag}-{target}{suffix}"
        return {
            "status": "passed", "source_sha": self.args.source_sha, "candidate_tag": self.args.tag,
            "target": target,
            "baseline": {"source_sha": "636ecce360de80bbcbc0d18a61d6d6cdbbcf23f3", "release_id": 359082164},
            "cleanup": [{"pid": 1, "exit_code": 0}, {"fixture_root": "fixture", "removed": True}],
            "proofs": [{"scenario": value} for value in (
                "wrong-checksum", "missing-sidecar", "missing-target", "tag-binary-mismatch",
                "implicit-prerelease", "released-schema2-upgrade", "preexisting-schema3",
                "candidate-implicit-prerelease", "fresh-install-tamper", "fresh-install.ps1")],
            "candidate": {"sha256": draft.sha((self.args.dist / name).read_bytes()),
                          "sidecar_sha256": draft.sha((self.args.dist / (name + ".sha256")).read_bytes()),
                          "served_alias": name, "binary_sha256": draft.sha(self.binary)},
        }

    def native(self, target, watcher_signature=b""):
        name = f"telex-{self.args.tag}-{target}" + (".zip" if "windows" in target else ".tar.gz")
        archive = self.args.dist / name
        members = {"telex.exe" if "windows" in target else "telex": self.binary, "LICENSE": b"license"}
        watcher = b"watcher " + target.encode() + watcher_signature
        members["telex-watcher.exe" if "windows" in target else "telex-watcher"] = watcher
        if "windows" not in target:
            members["watcher_process_guard"] = b"guard"
        bundle = draft.release_bundle.manifest(members, target, self.args.source_sha)
        members["bundle.json"] = json.dumps(bundle).encode()
        if "windows" in target:
            with zipfile.ZipFile(archive, "w") as package:
                for path, data in members.items():
                    package.writestr(path, data)
        else:
            with tarfile.open(archive, "w:gz") as package:
                for path, data in members.items():
                    info = tarfile.TarInfo(path)
                    info.size = len(data)
                    package.addfile(info, io.BytesIO(data))
        archive.with_name(name + ".sha256").write_text(draft.sha(archive.read_bytes()) + "  " + name,
                                                     encoding="ascii")
        base = f"native-evidence/release-evidence-{target}/"
        self.json(base + "build.json", {
            "source_sha": self.args.source_sha, "checkout_sha": self.args.source_sha,
            "source_tree": "b" * 40, "target": target, "workflow_run": 123, "workflow_attempt": 1,
            "features": "default + entra",
            "binary": {"version": {"build_id": self.args.source_sha, "package_version": self.args.tag[1:]}},
        })
        self.json(base + "release-proof.json", self.proof(target))
        self.json(base + "bundled-install-proof.json", {
            "status": "passed", "source_sha": self.args.source_sha, "target": target,
            "candidate": {"sha256": draft.sha(archive.read_bytes()),
                          "sidecar_sha256": draft.sha((archive.with_name(name + ".sha256")).read_bytes()),
                          "bundle": bundle},
            "cleanup": [{"fixture_root": "fixture", "removed": True}],
            "proofs": [{"scenario": value} for value in (
                "fresh-bundle-install", "legacy-completion", "bundled-upgrade-pinned-runtime",
                "bundle-retention-and-rollback")],
            "v030": {
                "release_id": 485225426, "source_sha": "5a936921202d2f0cead0ec1510650c7b552d9cf7",
                "entrypoint_before": {"build_id": "5a936921202d2f0cead0ec1510650c7b552d9cf7",
                                      "current_tag": "v0.3.0", "current_watcher": "old-watcher"},
                "pinned_hashes": {"old-watcher": "24574205fd22ef6364d4294abd7a9cd8e347590621d200dd5ba5bbb45f6d9d22"},
                "upgrade": {"release": {"verified": True}, "drain": {"drained": True},
                            "switch": {"switched_to": self.args.tag}},
                "selected_successor": {"current_tag": self.args.tag, "build_id": self.args.source_sha,
                                       "current_watcher": "new-watcher"},
                "repeat": {"status": "already_current"},
                "forced_repeat": {"status": "already_bundled", "release": {"verified": True},
                                  "runtime_changed": False},
                "preserved_operation_and_receipts": {"receipts": [{"id": 1}]},
                "installation_record_cutover_required": True,
            },
            **{key: {"source_sha": source,
                    "first_hop": {"watcher_absent": True},
                    "forced_old_same_tag": {"status": "already_current"},
                    "completion": {"status": "bundle_completed"},
                    "entrypoint_selected_successor": True,
                    "completion_preserved_selected_files": True,
                    "fixture_bindings": {"TELEX_HOME": "fixture/home", "TELEX_INSTALL_ROOT": "fixture/install"},
                    "selected_successor": {"current_binary": "fixture/install/versions/candidate/telex.exe"},
                    "same_root_bootstrap": {
                        "verified": True, "preflight": True,
                        "companion_sha256": draft.sha(b"fixture bootstrap"),
                        "record": {"configRoot": "fixture/home", "installRoot": "fixture/install",
                                   "telexExecutable": "fixture/install/versions/candidate/telex.exe",
                                   "telexBuildId": self.args.source_sha,
                                   "watcherSha256": draft.sha(watcher),
                                   "verificationToolSha256": draft.sha(b"fixture bootstrap")}}}
               for key, source in (("rc3", "63caf6bb1339e4066886982554af2c2103f09854"),
                                   ("v021", "212b76a4c586101bdc2a53264e2a4c3e2326671a"))},
        })
        if "windows" in target:
            self.json(base + "native-file-observer.json", {"status": "passed", "tests_run": 4, "skipped": 0})
            self.json(base + "bridge-windows.json", {
                "status": "passed", "source_sha": self.args.source_sha, "binary_sha256": draft.sha(self.binary),
                "source_files_sha256": {"copilot/bridge/extension.mjs":
                    draft.sha((self.root / "copilot/bridge/extension.mjs").read_bytes())},
                "proofs": [{"scenario": value} for value in (
                    "inherited-profile-live-rc1-bundle", "binding-lock-owner-death",
                    "installer-unbound-refusal-preserved", "registry-oversized-refused", "registry-directory-refused")]
                    + [{"scenario": "simulated-app-idle-unload", "queued_push": True,
                        "attended_after_session_start": True, "drain": {"drain": True},
                        "killed_daemon_pid": 3, "predecessor_instance": "before", "successor_instance": "after"}],
                "daemons": [{"pid": 1, "instance_id": "first"}, {"pid": 3, "instance_id": "before"}],
                "cleanup": [{"owned_pid": 2, "joined": True}, {"pid": 3, "exit_code": 1},
                            {"pid": 1, "exit_code": 0}, {"fixture_root": "fixture", "removed": True}],
            })
        if "apple" in target:
            self.write(base + "process-exit-test.log",
                       "test session_watch::tests::exit_watch_reports_an_unreaped_exited_child_as_exited ... ok\n"
                       "1 passed; 0 failed;\n")
        if target == draft.TARGETS[0]:
            self.json(base + "watcher-archive-proof.json", {
                "ok": True, "candidate_source_sha": self.args.source_sha,
                "baseline_source_sha": "7036e7103aae4416cf0a0e2030175dc901ece893",
                "source_baseline": {"registry": {"version": 2}},
                "upgrade": {"registry_after_open": {"version": 3},
                            "preserved_operation_and_receipts": True, "backup_restore": True},
                "fresh_install": {"event": {"status": "accepted"}},
                "artifacts": {"archive_sha256": draft.sha(archive.read_bytes()),
                              "archive_telex_sha256": draft.sha(self.binary),
                              "archive_watcher_sha256": draft.sha(watcher)},
            })

    def verify(self):
        return draft.verify(self.client, self.args, "b" * 40, self.assets, self.receipts)

    def test_stable_and_prerelease_notes_identify_each_windows_executable(self):
        targets = ("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc")
        for tag in (self.args.tag, "v0.3.0+build-1"):
            with self.subTest(tag=tag):
                self.args.tag = tag
                for target in targets:
                    self.native(target)
                notes = draft.release_notes.render(self.args, self.root)
                self.assertTrue(notes.startswith(
                    "Required cautions\n\n" if "-rc." in tag else "Stable notes\n\n"))
                self.assertIn(f"`{tag}`", notes)
                self.assertIn(f"`{self.args.source_sha}`", notes)
                self.assertEqual([line for line in notes.splitlines() if line.startswith("| `")], [
                    f"| `{target}` | `{name}` | `{draft.sha(data)}` |"
                    for target in targets
                    for name, data in (("telex.exe", self.binary),
                                       ("telex-watcher.exe", b"watcher " + target.encode()))
                ])

    def test_stable_and_prerelease_notes_require_curated_notes(self):
        for tag in (self.args.tag, "v0.3.0+build-1"):
            with self.subTest(tag=tag):
                self.args.tag = tag
                for target in draft.TARGETS[:2]:
                    self.native(target)
                (self.root / "docs/releases" / (tag + ".md")).unlink()
                with self.assertRaisesRegex(RuntimeError, "missing curated release notes"):
                    draft.release_notes.render(self.args, self.root)

    def test_public_bundled_upgrade_requires_one_hop_repeats_and_pinned_watcher(self):
        path = self.args.evidence / f"release-evidence-{draft.TARGETS[0]}" / "bundled-install-proof.json"
        original = draft.load(path)
        for key, value in (("source_sha", "f" * 40), ("pinned_hashes", {}),
                           ("repeat", {"status": "bundle_completed"}),
                           ("forced_repeat", {"status": "already_current"}),
                           ("installation_record_cutover_required", False)):
            with self.subTest(key=key):
                self.json(path, {**original, "v030": {**original["v030"], key: value}})
                with self.assertRaisesRegex(RuntimeError, "public v0.3.0 bundled upgrade"):
                    draft.release_notes.render(self.args, self.root)
        del original["v030"]
        self.json(path, original)
        with self.assertRaisesRegex(RuntimeError, "public v0.3.0 bundled upgrade"):
            draft.local_manifest(self.args, "b" * 40)

    def test_notes_refuse_missing_or_mislabelled_windows_archives(self):
        target = draft.TARGETS[1]
        path = self.args.dist / f"telex-{self.args.tag}-{target}.zip"
        receipt = self.args.evidence / f"release-evidence-{target}" / "release-proof.json"
        self.json(receipt, {**self.proof(target), "target": draft.TARGETS[0]})
        with self.assertRaisesRegex(RuntimeError, "native proof identity"):
            draft.release_notes.render(self.args, self.root)
        self.json(receipt, self.proof(target))
        path.with_suffix(".zip.sha256").write_text("0" * 64 + "  " + path.name, encoding="ascii")
        with self.assertRaisesRegex(RuntimeError, "checksum sidecar"):
            draft.release_notes.render(self.args, self.root)
        path.unlink()
        with self.assertRaises(FileNotFoundError):
            draft.release_notes.render(self.args, self.root)

    def test_notes_use_only_post_signing_bytes_and_require_the_matching_install_proof(self):
        # Simulate signing by changing both payloads, without a key or a live provider.
        signature = b" fixture signature"
        unsigned_cli = self.binary
        self.binary += signature
        for target in draft.TARGETS[:2]:
            self.native(target, watcher_signature=signature)
            archive = self.args.dist / f"telex-{self.args.tag}-{target}.zip"
            receipt = self.args.evidence / f"release-evidence-{target}" / "bundled-install-proof.json"
            proof = draft.load(receipt)
            unsigned = {"telex.exe": unsigned_cli, "telex-watcher.exe": b"watcher " + target.encode()}
            signed = {name: draft.sha(data + signature) for name, data in unsigned.items()}
            with patch.dict(os.environ, SIGNED="true", SIGNED_HASHES=json.dumps({target: signed})):
                verified = bundled_install.unpack(archive, target, self.args.source_sha, self.root / target)
            self.assertEqual(verified, proof["candidate"]["bundle"])
            notes = draft.release_notes.render(self.args, self.root)
            for name, checksum in signed.items():
                self.assertIn(f"| `{target}` | `{name}` | `{checksum}` |", notes)
                self.assertNotIn(f"| `{target}` | `{name}` | `{draft.sha(unsigned[name])}` |", notes)

            proof["candidate"]["bundle"] = draft.release_bundle.manifest(unsigned, target, self.args.source_sha)
            self.json(receipt, proof)
            with self.assertRaisesRegex(RuntimeError, "native install receipt mismatch"):
                draft.release_notes.render(self.args, self.root)
            proof["candidate"]["bundle"] = verified
            self.json(receipt, proof)

    def test_matching_archive_receipts_cannot_hide_stale_bundle_or_duplicate_member(self):
        target = draft.TARGETS[0]
        path = self.args.dist / f"telex-{self.args.tag}-{target}.zip"
        original = draft.release_notes.windows_contents(path.read_bytes(), target)
        for change in ("hash", "build", "duplicate"):
            with self.subTest(change=change):
                members = original.copy()
                if change == "hash":
                    members["telex-watcher.exe"] = b"changed"
                elif change == "build":
                    members["bundle.json"] = json.dumps(
                        draft.release_bundle.manifest(members, target, "c" * 40)).encode()
                with zipfile.ZipFile(path, "w") as package:
                    for name, data in members.items():
                        package.writestr(name, data)
                    if change == "duplicate":
                        with self.assertWarns(UserWarning):
                            package.writestr("telex.exe", self.binary)
                path.with_suffix(".zip.sha256").write_text(
                    draft.sha(path.read_bytes()) + "  " + path.name, encoding="ascii")
                self.json(f"native-evidence/release-evidence-{target}/release-proof.json", self.proof(target))
                with self.assertRaisesRegex(RuntimeError, "bundle member|duplicate archive"):
                    draft.release_notes.render(self.args, self.root)

    def test_cautions_alone_or_a_wrong_executable_hash_cannot_pass_draft_verification(self):
        body = self.client.release["body"]
        wrong_hash = body.replace(draft.sha(self.binary), "0" * 64)
        for altered in ("Required cautions\n\nGenerated notes", wrong_hash, wrong_hash + "\n" + body):
            self.client.release["body"] = altered
            with self.assertRaisesRegex(RuntimeError, "Windows hashes"):
                self.verify()
            self.assertEqual(self.client.patches, [])

    def test_downloads_all_ten_then_finalizes_only_the_verified_draft(self):
        report = self.verify()
        self.assertEqual(len(self.client.downloads), 10)
        self.assertEqual(self.client.patches, [])
        self.args.report.write_text(json.dumps(report), encoding="utf-8")
        result = draft.finalize(self.client, self.args, "b" * 40)
        self.assertEqual(result["release_id"], 42)
        self.assertEqual(self.client.patches, [{"draft": False, "prerelease": True, "make_latest": "false"}])

    def test_windows_rc_publishes_only_the_verified_pair_and_requires_linux_proof(self):
        self.args.tag = "v0.4.0-rc.3"
        self.args.stable_tag = "v0.3.2"
        self.args.dist = self.root / "rc-dist"
        self.args.dist.mkdir()
        self.prepare_release(("x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu"), proof_only_linux=True)
        name = f"telex-{self.args.tag}-x86_64-pc-windows-msvc.zip"
        self.assertEqual(set(self.assets), {name, name + ".sha256"})
        self.assertNotIn("aarch64", self.client.release["body"])
        self.assertEqual(self.client.release["body"].count("| `x86_64-pc-windows-msvc`"), 2)
        linux = next((self.args.evidence / "linux-proof").glob("*.tar.gz"))
        self.client.assets.append({**self.client.assets[0], "name": linux.name})
        with self.assertRaisesRegex(RuntimeError, "extra"):
            self.verify()
        self.client.assets.pop()
        self.contents[1] += b"x"
        with self.assertRaisesRegex(RuntimeError, "draft bytes"):
            self.verify()
        self.assertEqual(self.client.patches, [])
        self.contents[1] = self.contents[1][:-1]
        self.client.downloads.clear()
        report = self.verify()
        self.assertEqual(len(self.client.downloads), 2)
        self.args.report.write_text(json.dumps(report), encoding="utf-8")
        draft.finalize(self.client, self.args, "b" * 40)
        self.assertEqual(self.client.patches, [{"draft": False, "prerelease": True, "make_latest": "false"}])

        leaked = self.args.dist / linux.name
        leaked.write_bytes(linux.read_bytes())
        with self.assertRaisesRegex(RuntimeError, "unexpected local"):
            draft.local_manifest(self.args, "b" * 40)
        leaked.unlink()
        pg = self.args.evidence / "release-evidence-postgres/postgres-release-proof.json"
        proof = draft.load(pg)
        for key in ("sha256", "sidecar_sha256", "binary_sha256", "served_alias"):
            self.json(pg, {**proof, "candidate": {**proof["candidate"], key: "wrong"}})
            with self.assertRaisesRegex(RuntimeError, "PostgreSQL proof"):
                draft.local_manifest(self.args, "b" * 40)
        self.json(pg, proof)
        linux.unlink()
        with self.assertRaises(FileNotFoundError):
            draft.local_manifest(self.args, "b" * 40)

    def test_public_first_hop_bootstrap_must_verify_the_same_root_build_payload_and_tool(self):
        path = self.args.evidence / f"release-evidence-{draft.TARGETS[0]}" / "bundled-install-proof.json"
        original = json.loads(path.read_text(encoding="utf-8"))
        for key, label in (("rc3", "RC3"), ("v021", "v0.2.1")):
            for field in ("verified", "configRoot", "telexBuildId", "watcherSha256", "verificationToolSha256"):
                with self.subTest(key=key, field=field):
                    proof = copy.deepcopy(original)
                    bootstrap = proof[key]["same_root_bootstrap"]
                    if field == "verified":
                        bootstrap[field] = False
                    else:
                        bootstrap["record"][field] = "different"
                    path.write_text(json.dumps(proof), encoding="utf-8")
                    with self.assertRaisesRegex(RuntimeError, f"{label} same-root"):
                        draft.local_manifest(self.args, "b" * 40)
            with self.subTest(key=key, field="missing"):
                proof = copy.deepcopy(original)
                del proof[key]
                path.write_text(json.dumps(proof), encoding="utf-8")
                with self.assertRaisesRegex(RuntimeError, f"public {label} installed-entrypoint"):
                    draft.local_manifest(self.args, "b" * 40)

    def test_missing_extra_duplicate_incomplete_and_tampered_assets_never_publish(self):
        original = copy.deepcopy(self.client.assets)
        for change in ("missing", "extra", "duplicate", "incomplete", "size", "digest", "download"):
            with self.subTest(change=change):
                self.client = FixtureGitHub(self.args, self.assets, dict(self.contents))
                if change == "missing":
                    self.client.assets.pop()
                elif change == "extra":
                    self.client.assets.append({**original[0], "id": 99, "name": "unexpected.txt"})
                elif change == "duplicate":
                    self.client.assets[-1] = original[0]
                elif change == "download":
                    self.client.contents[1] = b"x" * len(self.client.contents[1])
                else:
                    key, value = {"incomplete": ("state", "new"), "size": ("size", 0),
                                  "digest": ("digest", "sha256:" + "0" * 64)}[change]
                    self.client.assets[0][key] = value
                with self.assertRaises(RuntimeError):
                    self.verify()
                self.assertEqual(self.client.patches, [])

    def test_draft_tag_source_notes_and_latest_guards(self):
        for change in ("published", "stable", "tag", "source", "notes", "latest"):
            with self.subTest(change=change):
                self.client = FixtureGitHub(self.args, self.assets, dict(self.contents))
                if change == "source":
                    self.client.tag_sha = "c" * 40
                elif change == "latest":
                    self.client.latest["tag_name"] = self.args.tag
                else:
                    key, value = {"published": ("draft", False), "stable": ("prerelease", False),
                                  "tag": ("tag_name", "v0.3.0-rc.2"), "notes": ("body", "no cautions")}[change]
                    self.client.release[key] = value
                with self.assertRaises(RuntimeError):
                    self.verify()
                self.assertEqual(self.client.patches, [])

    def test_concurrent_draft_edit_and_artifact_change_block_finalization(self):
        report = self.verify()
        self.args.report.write_text(json.dumps(report), encoding="utf-8")
        self.client.release["body"] += "\nconcurrent edit"
        with self.assertRaisesRegex(RuntimeError, "changed after verification"):
            draft.finalize(self.client, self.args, "b" * 40)
        self.client.release["body"] = draft.release_notes.render(self.args, self.root) + "\nGenerated notes"
        (self.args.dist / next(iter(self.assets))).write_bytes(b"changed")
        with self.assertRaisesRegex(RuntimeError, "local artifact changed"):
            draft.finalize(self.client, self.args, "b" * 40)
        self.assertEqual(self.client.patches, [])

    def test_change_during_download_does_not_produce_a_verified_receipt(self):
        request = self.client.request

        def mutate(path, **kwargs):
            result = request(path, **kwargs)
            if kwargs.get("binary"):
                self.client.release["updated_at"] = "2026-11-30T01:00:00Z"
            return result

        with patch.object(self.client, "request", side_effect=mutate):
            with self.assertRaisesRegex(RuntimeError, "changed during"):
                self.verify()
        self.assertEqual(self.client.patches, [])

    def test_provider_publication_error_is_not_retried(self):
        report = self.verify()
        self.args.report.write_text(json.dumps(report), encoding="utf-8")
        request = self.client.request
        mutations = []

        def failed_patch(path, **kwargs):
            if kwargs.get("payload"):
                mutations.append(path)
                raise RuntimeError("provider outcome uncertain")
            return request(path, **kwargs)

        with patch.object(self.client, "request", side_effect=failed_patch):
            with self.assertRaisesRegex(RuntimeError, "provider outcome uncertain"):
                draft.finalize(self.client, self.args, "b" * 40)
        self.assertEqual(mutations, ["releases/42"])

    def test_wrong_native_identity_or_cleanup_cannot_reach_uploaded_draft(self):
        path = self.args.evidence / f"release-evidence-{draft.TARGETS[0]}" / "build.json"
        data = draft.load(path)
        data["workflow_run"] = 999
        path.write_text(json.dumps(data), encoding="utf-8")
        with self.assertRaisesRegex(RuntimeError, "build receipt"):
            draft.local_manifest(self.args, "b" * 40)
        data["workflow_run"] = 123
        path.write_text(json.dumps(data), encoding="utf-8")
        path = path.with_name("release-proof.json")
        data = draft.load(path)
        data["cleanup"][-1]["removed"] = False
        path.write_text(json.dumps(data), encoding="utf-8")
        with self.assertRaisesRegex(RuntimeError, "cleanup unproven"):
            draft.local_manifest(self.args, "b" * 40)

    def test_only_the_proven_unload_predecessor_may_exit_one(self):
        target = next(target for target in draft.TARGETS if "windows" in target)
        receipt = draft.load(self.args.evidence / f"release-evidence-{target}" / "bridge-windows.json")
        for label, corrupt in (
            ("normal daemon also failed", lambda r: r["cleanup"][2].update(exit_code=1)),
            ("forced exit not observed", lambda r: r["cleanup"][1].update(exit_code=0)),
            ("missing cleanup", lambda r: r["cleanup"].pop(1)),
            ("wrong predecessor", lambda r: r["proofs"][-1].update(predecessor_instance="first")),
            ("wrong pid", lambda r: r["proofs"][-1].update(killed_daemon_pid=1)),
            ("same successor", lambda r: r["proofs"][-1].update(successor_instance="before")),
            ("drain failed", lambda r: r["proofs"][-1].update(drain={"drain": False})),
            ("scenario absent", lambda r: r["proofs"].pop()),
        ):
            with self.subTest(label=label):
                bad = copy.deepcopy(receipt)
                corrupt(bad)
                with self.assertRaises(RuntimeError):
                    draft.verify_windows_bridge(bad)
        with self.assertRaisesRegex(RuntimeError, "owned daemon"):
            draft.clean_proof(receipt)

    def test_no_receipt_means_no_publication(self):
        self.args.report.write_text('{"status":"failed"}', encoding="utf-8")
        with self.assertRaises((RuntimeError, KeyError)):
            draft.finalize(self.client, self.args, "b" * 40)
        self.assertEqual(self.client.patches, [])


if __name__ == "__main__":
    unittest.main()
