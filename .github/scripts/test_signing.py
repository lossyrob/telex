"""Offline signing tests. Do not need GitHub, signing keys, or native signing tools."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import unittest

import signing


WORKFLOW = Path(__file__).resolve().parents[1] / "workflows" / "release.yml"


def script(name):
    block = WORKFLOW.read_text().split(f"name: {name}\n", 1)[1]
    lines = block.split("        run: |\n", 1)[1].splitlines()
    end = next(i for i, line in enumerate(lines) if line.strip() and not line.startswith("          "))
    return textwrap.dedent("\n".join(lines[:end]))


def fixture(root, platform):
    windows = platform == "windows"
    for arch in ("x86_64", "aarch64"):
        target = arch + ("-pc-windows-msvc" if windows else "-apple-darwin")
        directory = root / f"unsigned-{target}"
        directory.mkdir(parents=True)
        if windows:
            header = b"MZ" + bytes(58) + struct.pack("<I", 64) + b"PE\0\0"
            header += b"\x64\x86" if arch == "x86_64" else b"\x64\xaa"
        else:
            header = b"\xcf\xfa\xed\xfe" + (b"\x07" if arch == "x86_64" else b"\x0c") + b"\0\0\x01"
        for name in signing.members(target):
            (directory / name).write_bytes(header + name.encode())


class SigningTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.inputs = self.root / "inputs"
        self.dest = self.root / "stage"

    def test_signing_receipts_bind_both_architectures_and_every_program(self):
        for platform, count in (("windows", 2), ("macos", 3)):
            root = self.inputs / platform
            fixture(root, platform)
            receipt = signing.inspect_inputs(root, platform)
            self.assertEqual(len(receipt), 2)
            for target, expected in receipt.items():
                self.assertEqual(len(expected), count)
                dest = self.dest / target
                signing.stage(root, target, dest, "true", json.dumps(receipt), "push")
                self.assertEqual(signing.payload(dest, target), expected)

    def test_missing_extra_and_mislabelled_inputs(self):
        fixture(self.inputs, "windows")
        x64 = self.inputs / "unsigned-x86_64-pc-windows-msvc"
        guard = x64 / "watcher_process_guard.exe"
        guard.write_bytes(b"not for distribution")
        with self.assertRaisesRegex(ValueError, "unexpected"):
            signing.inspect_inputs(self.inputs, "windows")
        guard.unlink()
        exe = x64 / "telex.exe"
        exe.unlink()
        with self.assertRaisesRegex(ValueError, "missing"):
            signing.inspect_inputs(self.inputs, "windows")
        exe.write_bytes((self.inputs / "unsigned-aarch64-pc-windows-msvc" / "telex.exe").read_bytes())
        with self.assertRaisesRegex(ValueError, "architecture"):
            signing.inspect_inputs(self.inputs, "windows")

    def test_windows_signing_scope_is_explicit_and_receipts_cover_the_companion(self):
        fixture(self.inputs, "windows")
        target = "x86_64-pc-windows-msvc"
        output = self.root / "out"
        env = dict(os.environ, GITHUB_OUTPUT=str(output), GITHUB_EVENT_NAME="workflow_dispatch",
                   GITHUB_REF="refs/heads/main", X64_ONLY="false")

        def run(operation, success=True):
            output.unlink(missing_ok=True)
            result = subprocess.run([sys.executable, signing.__file__, operation, "windows"],
                                    cwd=self.root, env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode == 0, success, result.stderr)
            if not success:
                self.assertFalse(output.exists())
                return
            return output.read_text(encoding="utf-8").splitlines()

        self.assertEqual(len(run("check")[1:-1]), 4)
        env["X64_ONLY"] = "true"
        run("check", success=False)  # ARM input is unexpected, not silently ignored.
        shutil.rmtree(self.inputs / "unsigned-aarch64-pc-windows-msvc")
        files = [str(self.inputs / f"unsigned-{target}" / name) for name in signing.members(target)]
        self.assertEqual(run("check"), ["files<<EOF", *files, "EOF"])
        self.assertNotIn(b"\r", output.read_bytes())
        hashes = run("record")[0].removeprefix("hashes=")
        self.assertEqual(json.loads(hashes), {target: signing.payload(Path(files[0]).parent, target)})
        Path(files[1]).write_bytes(Path(files[1]).read_bytes() + b"changed")
        with self.assertRaisesRegex(ValueError, "hash mismatch"):
            signing.stage(self.inputs, target, self.dest, "true", hashes, "workflow_dispatch")
        env["GITHUB_EVENT_NAME"] = "push"
        run("check", success=False)
        for tag in ("v0.4.0-rc.1", "v0.4.0-rc.2", "v0.4.0-rc.3", "v0.4.0-rc.10"):
            env["GITHUB_REF"] = "refs/tags/" + tag
            self.assertEqual(run("check"), ["files<<EOF", *files, "EOF"])
            self.assertIn(target, json.loads(run("record")[0].removeprefix("hashes=")))
        for tag in ("v0.4.0", "v0.4.1-rc.3", "v0.4.0-beta.3", "v0.4.0-rc.0", "v0.4.0-rc.03",
                    "v0.4.0-rc.3+build", "v0.4.0-rc.3.extra", "v0.4.0-rc.3\u0661"):
            env["GITHUB_REF"] = "refs/tags/" + tag
            run("check", success=False)
        for ref in ("v0.4.0-rc.3", "refs/heads/v0.4.0-rc.3"):
            env["GITHUB_REF"] = ref
            run("check", success=False)
        env["X64_ONLY"] = "false"
        run("check", success=False)  # A full build still requires ARM.

    def test_tampering_after_signing_does_not_stage_any_files(self):
        fixture(self.inputs, "macos")
        receipt = signing.inspect_inputs(self.inputs, "macos")
        target = "aarch64-apple-darwin"
        file = self.inputs / f"unsigned-{target}" / "watcher_process_guard"
        file.write_bytes(file.read_bytes() + b"tampered")
        with self.assertRaisesRegex(ValueError, "hash mismatch"):
            signing.stage(self.inputs, target, self.dest, "true", json.dumps(receipt), "push")
        self.assertFalse(self.dest.exists())

    def test_only_dispatch_can_stage_unsigned_windows_or_mac(self):
        fixture(self.inputs, "windows")
        target = "x86_64-pc-windows-msvc"
        with self.assertRaisesRegex(ValueError, "unsigned production"):
            signing.stage(self.inputs, target, self.dest, "false", None, "push")
        with self.assertRaisesRegex(ValueError, "missing signing policy"):
            signing.stage(self.inputs, target, self.dest, "", None, "push")
        signing.stage(self.inputs, target, self.dest, "false", None, "workflow_dispatch")

    @unittest.skipUnless(shutil.which("sha256sum") and os.name != "nt", "Linux publication gate")
    def test_attestation_inventory(self):
        check = script("Check the exact archive and checksum inventory")
        publish = script("Require the exact bytes used for attestation")
        dist = self.root / "dist"
        dist.mkdir()
        output = self.root / "out"
        env = dict(os.environ, GITHUB_OUTPUT=str(output), GITHUB_REF_NAME="v0.5.0-rc.1",
                   LIMITED_RC="false", PRERELEASE="true")

        def run(command):
            return subprocess.run(["bash", "-c", command], cwd=dist, env=env,
                                  capture_output=True, text=True).returncode

        for suffix in ("x86_64-pc-windows-msvc.zip", "aarch64-pc-windows-msvc.zip",
                       "x86_64-apple-darwin.tar.gz", "aarch64-apple-darwin.tar.gz",
                       "x86_64-unknown-linux-gnu.tar.gz"):
            archive = dist / f"telex-{env['GITHUB_REF_NAME']}-{suffix}"
            archive.write_bytes(suffix.encode())
            sha = hashlib.sha256(archive.read_bytes()).hexdigest()
            checksum = dist / (archive.name + ".sha256")
            checksum.write_text(f"{sha}  {archive.name}")
        self.assertEqual(run(check), 0)
        env["INVENTORY"] = output.read_text().strip().split("=")[1]
        self.assertEqual(run(publish), 0)
        archive.write_bytes(b"different")
        self.assertNotEqual(run(check), 0)
        checksum.write_text(f"{hashlib.sha256(b'different').hexdigest()}  {archive.name}")
        self.assertNotEqual(run(publish), 0)
        archive.unlink()
        self.assertNotEqual(run(check), 0)

        dist = self.root / "limited"
        dist.mkdir()
        env["GITHUB_REF_NAME"] = "v0.4.0-rc.3"
        archive = dist / "telex-v0.4.0-rc.3-x86_64-pc-windows-msvc.zip"
        archive.write_bytes(b"windows")
        checksum = archive.with_suffix(".zip.sha256")
        checksum.write_text(f"{hashlib.sha256(b'windows').hexdigest()}  {archive.name}")
        self.assertNotEqual(run(check), 0)  # Not acceptable as a full inventory.
        env["LIMITED_RC"] = "true"
        output.unlink()
        self.assertEqual(run(check), 0)
        env["INVENTORY"] = output.read_text().strip().split("=")[1]
        self.assertEqual(run(publish), 0)
        env["PRERELEASE"] = "false"
        self.assertNotEqual(run(check), 0)
        env["PRERELEASE"] = "true"
        extra = dist / "telex-v0.4.0-rc.3-x86_64-unknown-linux-gnu.tar.gz"
        extra.write_bytes(b"proof only")
        self.assertNotEqual(run(check), 0)
        self.assertNotEqual(run(publish), 0)
        extra.unlink()
        checksum.write_text("corrupt")
        self.assertNotEqual(run(check), 0)
        self.assertNotEqual(run(publish), 0)

    @unittest.skipIf(os.name == "nt", "Unix packaging")
    def test_unix_archive_has_only_the_five_release_members(self):
        target = "aarch64-apple-darwin"
        release = self.root / "target" / target / "release"
        release.mkdir(parents=True)
        names = [*signing.members(target), "bundle.json", "LICENSE"]
        for name in names:
            path = (self.root if name == "LICENSE" else release) / name
            path.write_bytes(name.encode())
            if sys.platform == "darwin":
                subprocess.run(["xattr", "-w", "com.telex.test", "metadata", path], check=True)
        package = script("Package Unix binary").replace("${{ matrix.target }}", target)
        package = package.replace("${{ steps.ver.outputs.v }}", "v1")
        env = os.environ.copy()
        env.pop("COPYFILE_DISABLE", None)
        subprocess.run(["bash", "-c", package], cwd=self.root, env=env, check=True)
        with tarfile.open(self.root / "dist" / f"telex-v1-{target}.tar.gz") as archive:
            self.assertCountEqual(archive.getnames(), names)
            for name in names:
                self.assertEqual(archive.extractfile(name).read(), name.encode())

    def test_dispatch_policy_and_source_gate(self):
        bash = "bash"
        if os.name == "nt":
            # System32's bash.exe can be the WSL launcher. Use Git for Windows
            # so the shell receives the same environment as the Python test.
            git = shutil.which("git")
            self.assertIsNotNone(git)
            bash = Path(git).resolve().parents[1] / "bin" / "bash.exe"
            self.assertTrue(bash.is_file(), bash)
        policy = script("Require reviewed source for production identities")
        scripts = self.root / ".github/scripts"
        scripts.mkdir(parents=True)
        for name in ("release_policy.py", "release-targets.json"):
            shutil.copyfile(Path(__file__).with_name(name), scripts / name)
        output = self.root / "out"
        for event, ref, mode, ancestor, expected, *versions in (
            ("push", "tags/v1", "none", "0", ("true", "true")),
            ("push", "tags/v1", "windows-x64", "0", ("true", "true")),
            ("push", "tags/v1", "both", "1", None),
            ("push", "tags/v0.4.0-rc.1", "none", "0", ("true", "false")),
            ("push", "tags/v0.4.0-rc.1", "none", "1", None),
            ("push", "tags/v0.4.0-rc.2", "none", "0", ("true", "false")),
            ("push", "tags/v0.4.0-rc.2", "none", "1", None),
            ("push", "tags/v0.4.0-rc.2+build", "windows-x64", "0", ("true", "true")),
            ("push", "tags/v0.4.0-rc.3", "both", "0", ("true", "false")),
            ("push", "tags/v0.4.0-rc.3", "none", "1", None),
            ("push", "tags/v0.4.0-rc.10", "none", "0", ("true", "false")),
            ("push", "tags/v0.4.0-rc.03", "windows-x64", "0", ("true", "true")),
            ("push", "tags/v0.5.0-rc.3", "windows-x64", "0", ("true", "true")),
            ("push", "tags/v0.4.0-rc.1+build", "windows-x64", "0", ("true", "true")),
            ("push", "tags/v0.4.0", "windows-x64", "0", ("true", "true")),
            ("workflow_dispatch", "tags/v0.4.0-rc.1", "windows-x64", "0", None),
            ("workflow_dispatch", "tags/v0.4.0-rc.1", "none", "0", ("false", "false")),
            ("workflow_dispatch", "heads/feature", "none", "0", ("false", "false")),
            ("workflow_dispatch", "heads/feature", "both", "0", None),
            ("workflow_dispatch", "tags/v1", "windows", "0", None),
            ("workflow_dispatch", "heads/main", "both", "0", ("true", "true")),
            ("workflow_dispatch", "heads/main", "windows", "0", ("true", "false")),
            ("workflow_dispatch", "heads/main", "windows-x64", "0", ("true", "false")),
            ("workflow_dispatch", "heads/main", "windows-x64", "0", ("true", "false"), "0.4.0-rc.1"),
            ("workflow_dispatch", "heads/main", "windows-x64", "0", ("true", "false"), "0.4.0-rc.2"),
            ("workflow_dispatch", "heads/main", "windows-x64", "0", ("true", "false"), "0.4.0-rc.3"),
            ("workflow_dispatch", "heads/main", "windows-x64", "0", ("true", "false"), "0.4.0-rc.10"),
            ("workflow_dispatch", "heads/main", "windows-x64", "0", ("true", "false"), "0.4.0-rc.1+build"),
            ("workflow_dispatch", "heads/main", "both", "0", ("true", "true"), "0.4.0-rc.1"),
            ("workflow_dispatch", "heads/main", "macos", "0", ("false", "true"), "0.4.0-rc.3"),
            ("workflow_dispatch", "heads/feature", "windows-x64", "0", None, "0.4.0-rc.1"),
            ("workflow_dispatch", "heads/feature", "windows-x64", "0", None),
            ("workflow_dispatch", "tags/v1", "windows-x64", "0", None),
            ("workflow_dispatch", "heads/main", "macos", "0", ("false", "true")),
            ("workflow_dispatch", "heads/main", "other", "0", None),
        ):
            version = versions[0] if versions else "0.3.2"
            with self.subTest(event=event, ref=ref, mode=mode, ancestor=ancestor, version=version):
                (self.root / "Cargo.toml").write_text(
                    f'[workspace.package]\nversion="0.4.0-rc.1"\n[package]\nversion="{version}"\n')
                output.unlink(missing_ok=True)
                env = dict(os.environ, GITHUB_EVENT_NAME=event, GITHUB_REF=f"refs/{ref}",
                           GITHUB_SHA="deadbeef", REQUEST=mode, ANCESTOR=ancestor,
                           GITHUB_OUTPUT=str(output), TEST_PYTHON=Path(sys.executable).as_posix())
                result = subprocess.run([bash, "-s"], cwd=self.root, env=env,
                                        input=('git() { return "$ANCESTOR"; }\n'
                                               'python3() { "$TEST_PYTHON" "$@"; }\n' + policy).encode(),
                                        capture_output=True)
                if expected is None:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse(output.exists())
                else:
                    self.assertEqual(result.returncode, 0, (result.stdout, result.stderr))
                    rehearsal = event == "workflow_dispatch" and mode == "windows-x64"
                    limited = (event == "push" and expected == ("true", "false")) or (
                        rehearsal and version in ("0.4.0-rc.1", "0.4.0-rc.2", "0.4.0-rc.3", "0.4.0-rc.10"))
                    only = limited or rehearsal
                    flags = dict(line.split("=", 1) for line in output.read_text().splitlines())
                    targets = json.loads(flags.pop("targets"))
                    self.assertEqual(flags, dict(windows=expected[0], macos=expected[1],
                                                 x64_only=str(only).lower(), limited_rc=str(limited).lower()))
                    if only:
                        selected = [dict(target="x86_64-pc-windows-msvc", os="windows-latest", archive="zip")]
                        if limited:
                            selected.append(dict(target="x86_64-unknown-linux-gnu",
                                                 os="ubuntu-latest", archive="tar.gz"))
                        self.assertCountEqual(targets, selected)
                    else:
                        self.assertCountEqual([t["target"] for t in targets], [
                            "x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc",
                            "x86_64-unknown-linux-gnu", "aarch64-apple-darwin", "x86_64-apple-darwin",
                        ])


if __name__ == "__main__":
    unittest.main()
