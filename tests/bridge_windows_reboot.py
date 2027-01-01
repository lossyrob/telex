"""Windows reboot simulation: real daemon, CLI and bridge; SDK stub and disposable stores."""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
import uuid

from release_candidate import clean_environment, create_fixture_root, read_identity_text, require
from windows_pull_continuity import postgres


def wait_for(condition, message):
    deadline = time.monotonic() + 45
    while not condition():
        require(time.monotonic() < deadline, message)
        time.sleep(0.2)


def previous_boot(path):
    # Change only the synthetic machine boot and its binding fingerprint, never the
    # daemon-issued store, lease, arming, process, or proof time.
    row = json.loads(path.read_bytes())
    row["producer"]["boot_id"] = "fixture-previous-boot"
    binding = [row[key] for key in ("generation", "singleton_hash", "store_key", "session_id",
                                    "address", "created_at_ms", "armed", "handler", "producer")]
    data = json.dumps(binding, separators=(",", ":"), ensure_ascii=False).encode()
    row["evidence"]["reboot"]["binding"] = hashlib.sha256(data).hexdigest()
    path.write_text(json.dumps(row), encoding="utf-8")
    return row


def exercise(source, root, bridge_first, pg_bin, stack):
    session = str(uuid.uuid4())
    env = dict(clean_environment(root), COPILOT_AGENT_SESSION_ID=session,
               TELEX_COPILOT_HOOKS="off", TELEX_SESSION_ID=session)
    for key in ("LOCALAPPDATA", "APPDATA", "TELEX_HOME"):
        Path(env[key]).mkdir(parents=True, exist_ok=True)
    binary = Path(env["TELEX_INSTALL_ROOT"]) / "bin" / "telex.exe"
    binary.parent.mkdir(parents=True)
    shutil.copyfile(source, binary)
    home = Path(env["USERPROFILE"]) / ".copilot"
    extension = home / "session-state" / session / "extensions" / "telex-bridge"
    shutil.copytree(Path(__file__).resolve().parents[1] / "copilot" / "bridge", extension)
    sdk = root / "node_modules" / "@github" / "copilot-sdk"
    sdk.mkdir(parents=True)
    (sdk / "package.json").write_text(
        '{"type":"module","exports":{"./extension":"./extension.mjs"}}')
    (sdk / "extension.mjs").write_text("""
        export async function joinSession() {
          return {sessionId: process.env.COPILOT_AGENT_SESSION_ID, on() {},
                  async log(x) { console.log(x) },
                  async send(x) { console.log("TURN " + JSON.stringify(x.prompt)); return "fixture" }};
        }""")
    registry = home / "telex-bridge" / (session + ".json")
    log = root / "bridge.log"

    def cli(*args):
        return json.loads(subprocess.check_output(
            [binary, "--json", *args], cwd=root, env=env, timeout=20, stdin=subprocess.DEVNULL))

    if pg_bin:
        url, password = stack.enter_context(postgres(root, pg_bin, env))
        del env["TELEX_DB"]
        env["FIXTURE_PASSWORD"] = password
        cli("backend", "add", "fixture-pg", "--postgres", url, "--password-env", "FIXTURE_PASSWORD")
        env["TELEX_BACKEND"] = "fixture-pg"

    def send():
        body = str(uuid.uuid4())
        row = cli("send", "--session", "sender", "--from", "fixture:sender",
                  "--to", "fixture:receiver", "--body", body, "--attention", "interrupt")
        return body, row["id"]

    def acknowledge(body, message_id):
        wait_for(lambda: any(line.startswith("TURN ") and body in line
                             for line in log.read_text().splitlines()), "missing SDK send: " + body)
        receipt = cli("--address", "fixture:receiver", "ack", "--id", str(message_id))
        require(receipt["message_id"] == message_id and receipt["delivery_outcome"] == "marked",
                "wrong fixture receipt")

    def launch():
        with log.open("ab") as output:
            return subprocess.Popen([sys.executable, __file__, "--host", str(extension / "extension.mjs")],
                                    cwd=root, env=env, stdin=subprocess.PIPE, stdout=output, stderr=output)

    def stop(host):
        host.communicate(timeout=10)
        require(host.returncode == 0, "fixture bridge host failed: " + log.read_text())

    host = launch()
    try:
        wait_for(registry.exists, "missing original bridge")
        cli("--address", "fixture:receiver", "copilot", "attach", "--copilot-bridge", "--wake-on-cc")
        manifest, = Path(env["TELEX_RUN_DIR"]).rglob("*.intent.json")

        def read():
            return json.loads(read_identity_text(manifest))

        wait_for(lambda: read()["evidence"].get("reboot"), "missing daemon ownership proof")
        cli("--address", "fixture:transferred", "copilot", "attach", "--copilot-bridge")
        transferred = next(path for path in manifest.parent.glob("*.intent.json") if path != manifest)
        wait_for(lambda: json.loads(read_identity_text(transferred))["evidence"].get("reboot"),
                 "missing transfer fixture proof")
        for name, action in (("stopped", ("station", "stop")), ("detached", ("copilot", "detach"))):
            cli("--address", name, "copilot", "attach", "--copilot-bridge")
            cli("--address", name, *action, "--session", session)
        cli("--address", "fixture:sender", "attach", "--session", "sender")
        stop(host)
        host = None
        wait_for(lambda: not cli("--address", "fixture:receiver", "status")["daemon_member_present"],
                 "unload did not release original attendance")
        queued = send()
        # Another session claims the sibling; the daemon drain releases that higher epoch.
        wait_for(lambda: not cli("--address", "fixture:transferred", "status")["daemon_member_present"],
                 "sibling attendance did not end")
        cli("--address", "fixture:transferred", "attach", "--session", "successor")
        cli("daemon", "stop", "--drain")
        old = previous_boot(manifest)
        previous_boot(transferred)
        if not bridge_first:
            cli("daemon", "reconcile")
            require(not cli("--address", "fixture:receiver", "status")["daemon_member_present"],
                    "old boot descriptor restored without a live bridge")
        host = launch()
        if bridge_first:
            wait_for(lambda: read()["evidence"]["reboot"]["candidate"], "candidate not staged")
            require("instance_id" not in cli("daemon", "status"), "bridge bootstrapped daemon")
            cli("daemon", "reconcile")
        acknowledge(*queued)
        current = read()
        require(current["producer"]["pid"] == json.loads(registry.read_bytes())["pid"]
                and current["producer"]["boot_id"] != old["producer"]["boot_id"], "wrong producer")
        for key in ("address", "session_id", "store_key", "armed", "wake_on_cc", "cc_watermark_ms"):
            require(current[key] == old[key], "changed " + key)
        for name in ("stopped", "detached", "fixture:transferred"):
            require(not cli("--address", name, "status")["daemon_member_present"], "revived " + name)
        wait_for(lambda: json.loads(read_identity_text(transferred))["evidence"].get("failure_code")
                 == "predecessor_changed", "higher lease epoch was not fenced")
        require("withdrawn" in cli("--address", "detached", "copilot", "push-status")["detail"],
                "missing withdrawal diagnosis")
        cli("--address", "fixture:sender", "attach", "--session", "sender")
        acknowledge(*send())
        require(cli("copilot", "session-end", "--session", session)["session_end"], "failed session end")
        cli("daemon", "reconcile")
        ended = cli("--address", "fixture:receiver", "copilot", "push-status")
        require("session ended" in ended["detail"] and not ended["attended_push"], "revived session end")
        print("PostgreSQL" if pg_bin else "SQLite", "bridge-first" if bridge_first else "daemon-first",
              "queued and fresh SDK sends + ACKs")
    finally:
        if host is not None:
            stop(host)
        if "instance_id" in cli("daemon", "status"):
            cli("daemon", "stop", "--drain")


if __name__ == "__main__":
    require(os.name == "nt", "Windows required")
    if sys.argv[1:2] == ["--host"]:
        with subprocess.Popen([shutil.which("node"), sys.argv[2]], stdin=subprocess.DEVNULL) as bridge:
            sys.stdin.buffer.read()
            bridge.terminate()
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("binary", type=Path)
        parser.add_argument("--pg-bin", type=Path, help="Use a new password-protected loopback cluster")
        args = parser.parse_args()
        for order in (False, True):
            fixture = create_fixture_root()
            try:
                with ExitStack() as stack:
                    exercise(args.binary.resolve(), fixture, order, args.pg_bin, stack)
            finally:
                if not (fixture / "data" / "postmaster.pid").exists():
                    shutil.rmtree(fixture)
