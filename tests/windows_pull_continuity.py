"""Windows and macOS pull attendance qualification for #338 and #344.

    python3 -B tests/windows_pull_continuity.py --binary target/debug/telex --managed-test PATH

    python -B tests\\windows_pull_continuity.py --binary target\\debug\\telex.exe
    python -B tests\\windows_pull_continuity.py --binary target\\debug\\telex.exe --pg-bin PATH

Add --managed-test PATH to the matching debug managed_runtime test executable
to use the real foreground supervisor with fixture enrollment. It never
registers a task. With --owner-loss the fixture supplies a second explicit
activation after both processes exit; otherwise the initial owner recovers.
Use a private SQLite file or create a fresh, password-protected loopback cluster
from initdb.exe and pg_ctl.exe. No existing server or profile is accepted.
Both modes test suspension and explicit re-arm, not seamless continuity,
native job independence, a real reboot or push attendance.
"""

import argparse
from contextlib import contextmanager, ExitStack
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess
import sys
import time
from types import SimpleNamespace

from release_candidate import (
    CANDIDATE_PROTOCOL_MINOR, Proof, clean_environment, create_fixture_root, read_fixture_identity, require,
)
from watcher_release_archive import OwnedDaemon


def executable(name):
    return name + ".exe" if os.name == "nt" else name


@contextmanager
def postgres(root, tools, env):
    data = root / "data"
    password = secrets.token_hex(24)
    pwfile = root / "password"
    pwfile.write_text(password, encoding="ascii")
    try:
        subprocess.run([tools / executable("initdb"), "-D", data, "-A", "scram-sha-256",
                        "-U", "fixture", "--pwfile", pwfile, "--no-locale", "-E", "UTF8"],
                       cwd=root, env=env, stdout=subprocess.DEVNULL, check=True, timeout=45)
    finally:
        pwfile.unlink()
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    ctl = [tools / executable("pg_ctl"), "-D", data, "-w", "-t", "30"]
    options = f"-h 127.0.0.1 -p {port}"
    if sys.platform == "darwin":
        options += f" -k {root}"
    try:
        subprocess.run([*ctl, "start", "-l", root / "postgres.log",
                        "-o", options], cwd=root, env=env,
                       stdout=subprocess.DEVNULL, check=True, timeout=40)
        yield f"postgresql://fixture@127.0.0.1:{port}/postgres", password
    finally:
        if (data / "postmaster.pid").exists():
            subprocess.run([*ctl, "stop", "-m", "fast"], cwd=root, env=env,
                           stdout=subprocess.DEVNULL, check=True, timeout=40)


def stop_waiter(child):
    if child.poll() is None:
        child.kill()
    child.communicate(timeout=10)


def qualify(binary, root, pg_bin, stack, managed_test, owner_loss):
    report = {"commands": [], "daemons": [], "cleanup": []}
    proof = Proof(SimpleNamespace(postgres_url=None), root, report)
    local = clean_environment(root)
    foreign = clean_environment(root / "peer")
    for env in (local, foreign):
        Path(env["LOCALAPPDATA"]).mkdir()
        if sys.platform == "darwin":
            Path(env["HOME"]).mkdir(mode=0o700)
    foreign["TELEX_DB"] = local["TELEX_DB"]
    if pg_bin:
        url, password = stack.enter_context(postgres(root, pg_bin, local))
        for env in (local, foreign):
            del env["TELEX_DB"]
            env["FIXTURE_PASSWORD"] = password
            proof.telex(binary, env, "backend", "add", "private-pg", "--postgres", url,
                        "--password-env", "FIXTURE_PASSWORD")
            env["TELEX_BACKEND"] = "private-pg"
    stack.callback(proof.cleanup)

    if managed_test:
        proof.telex(binary, local, "upgrade", "--from", binary, "--version", "fixture")
        binary = root / "install" / "versions" / "fixture" / executable("telex")
        proof.run([managed_test, "--ignored", "--exact", "enroll_pull_continuity_fixture"],
                  dict(local, TELEX_TEST_PULL_SETUP="1"))
        require((root / "home" / "managed-runtime").is_dir(), "missing fixture enrollment")

    def start(env):
        return proof.start_daemon(binary, env, CANDIDATE_PROTOCOL_MINOR)

    def status(env):
        return json.loads(proof.telex(binary, env, "daemon", "status").stdout)

    def activate(generation):
        return subprocess.Popen(
            [binary, "daemon", "supervise", "--generation", str(generation)], env=local, cwd=root,
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)

    observations = []

    def managed_child(previous=None):
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            require(supervisor.poll() is None, "supervisor exited")
            identity = read_fixture_identity(Path(local["TELEX_RUN_DIR"]))
            if identity and identity["instance_id"] != previous:
                current = status(local)
                if (current.get("instance_id") == identity["instance_id"]
                        and current["managed"]["supervisor_pid"] == supervisor.pid):
                    if sys.platform == "darwin":
                        observations.append({key: identity[key] for key in
                                             ("instance_id", "server_pid", "server_start_time")})
                        return identity["instance_id"]
                    daemon = OwnedDaemon(identity, binary)
                    stack.callback(daemon.close)
                    return daemon
            time.sleep(0.05)
        raise RuntimeError("supervisor did not authenticate a new daemon")

    def stop_managed():
        try:
            proof.telex(binary, local, "service", "stop")
            require(supervisor.wait(timeout=15) == 0, "supervisor did not stop")
            require(status(local)["managed"]["desired"] == "stopped", "withdrawal lost")
        finally:
            if supervisor.poll() is None:
                supervisor.kill()
                supervisor.wait(timeout=10)

    def session(address):
        return "fixture-" + address.split(":")[1]

    def run(env, address, *args):
        return json.loads(proof.telex(binary, env, "--address", address, *args,
                                      "--session", session(address)).stdout)

    def route(address):
        return json.loads(proof.telex(binary, local, "--address", address, "status").stdout)

    def wait(env, address):
        child = subprocess.Popen(
            [binary, "--json", "--address", address, "wait", "--session", session(address),
             "--timeout-ms", "60000"],
            env=env, cwd=root, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, encoding="utf-8")
        stack.callback(stop_waiter, child)
        return child

    def armed(env, waiters):
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            state = status(env)
            if all(any(w["alive"] and w["pid"] == child.pid and
                       w["address"] == address and w["session_id"] == session(address)
                       for w in state["live_waiters"]) for address, child in waiters.items()):
                return state
            for child in waiters.values():
                if child.poll() is not None:
                    raise RuntimeError(f"wait exited before arming: {child.communicate()}")
            time.sleep(0.05)
        raise RuntimeError("daemon did not confirm the original live waiters")

    def epochs(state):
        return {e["address"]: e["lease_epoch"] for e in state["epoch_by_address"]
                if not e["idle"] and e["owner_instance_id"] == state["instance_id"]}

    def refused(child, address, state):
        out, err = child.communicate(timeout=12)
        conflict = f"{address} is already owned at epoch {epochs(state)[address]} by {state['instance_id']}"
        require(child.returncode == 1 and conflict in err,
                f"expected fresh lease refusal for {address}: {out} {err}")

    def send(env, sender, recipient):
        body = secrets.token_hex(16)
        sent = run(env, sender, "send", "--from", sender, "--to", recipient,
                   "--body", body, "--requires-disposition")
        return sent["id"], body

    def receive(sender, recipient, receiver_env, child, epoch, sent):
        message_id, body = sent
        out, err = child.communicate(timeout=12)
        require(child.returncode == 0, f"wait failed for {recipient}: {out} {err}")
        message = json.loads(out)
        require(message["id"] == message_id and message["body"] == body
                and message["from"] == sender and message["delivered_to"] == recipient
                and message["lease_epoch"] == epoch,
                f"wrong message on {recipient}")
        ack = run(receiver_env, recipient, "ack", "--id", str(message_id), "--recipient", recipient)
        require(ack["message_id"] == message_id and ack["recipient"] == recipient
                and ack["delivery_outcome"] == "marked" and ack["lease_epoch"] == epoch,
                f"wrong ACK: {ack}")
        return message_id

    a, b, other = "route:a", "route:b", "route:peer"
    if managed_test:
        require(status(local)["mode"] == "managed", "unexpected portable scope")
        supervisor = activate(1)
        stack.callback(stop_managed)
        predecessor = managed_child()
    else:
        predecessor = start(local)
    start(foreign)
    run(foreign, other, "attach")
    peer_waiter = wait(foreign, other)
    peer = armed(foreign, {other: peer_waiter})
    for address in (a, b):
        run(local, address, "attach")
    original = {address: wait(local, address) for address in (a, b)}
    before = armed(local, original)
    require(set(epochs(before)) == {a, b}, "missing original leases")

    if owner_loss:
        supervisor.kill()
        supervisor.wait(timeout=10)
        require(status(local)["instance_id"] == before["instance_id"], "lost surviving child")
    if managed_test and sys.platform == "darwin":
        require(predecessor == before["instance_id"], "macOS predecessor changed")
        proof.run([managed_test, "--ignored", "--exact", "lose_pull_fixture_daemon"],
                  dict(local, TELEX_TEST_PULL_LOSS=predecessor))
    else:
        predecessor.kill()
        predecessor.wait(timeout=10)
    lost = time.monotonic()
    if managed_test:
        if owner_loss:
            offline = status(local)
            scope = offline["managed"]
            require(offline["running"] is False and not scope["supervisor_pid"]
                    and scope["enabled"] and scope["desired"] == "running"
                    and not scope["restart_exhausted"]
                    and scope["generation"] == before["managed"]["generation"],
                    "unexpected state before explicit fixture activation")
            supervisor = activate(scope["generation"])
        managed_child(before["instance_id"])
    else:
        start(local)
    ready = status(local)
    ready_ms = round((time.monotonic() - lost) * 1000)
    require(ready["instance_id"] != before["instance_id"], "no new daemon identity")
    for address, child in original.items():
        refused(child, address, before)
        snapshot = route(address)
        require(snapshot["daemon_status_available"] and not snapshot["daemon_member_present"]
                and snapshot["durable_lease_live"]
                and snapshot["lease"]["owner_instance_id"] == before["instance_id"]
                and snapshot["lease"]["lease_epoch"] == epochs(before)[address],
                f"expected an unserved predecessor lease for {address}")
    buffered = send(foreign, other, b)

    # Keep the production 15-second freshness window. Only the dead owner's
    # leases should age out; the independent peer keeps heartbeating.
    while any(route(address)["durable_lease_live"] for address in original):
        require(time.monotonic() - lost < 30, "predecessor leases did not expire")
        time.sleep(0.5)
    refused(wait(local, other), other, peer)
    require(epochs(armed(foreign, {other: peer_waiter})) == epochs(peer),
            "foreign lease changed during recovery")
    for address in original:
        run(local, address, "attach")
    expected = {key: value + 1 for key, value in epochs(before).items()}
    buffered_id = receive(other, b, local, wait(local, b), expected[b], buffered)
    rearmed = {address: wait(local, address) for address in original}
    after = armed(local, rearmed)
    rearmed_ms = round((time.monotonic() - lost) * 1000)
    require(after["instance_id"] == ready["instance_id"] and
            epochs(after) == expected,
            "wrong successor or lease generation after explicit re-arm")
    receipts = {"buffered": buffered_id}
    for sender, recipient in ((a, b), (b, a)):
        receipts[recipient] = receive(sender, recipient, local, rearmed[recipient],
                                      expected[recipient], send(local, sender, recipient))
    receipts[other] = receive(a, other, foreign, peer_waiter, epochs(peer)[other],
                              send(local, a, other))
    require(len(set(receipts.values())) == 4, "expected distinct message receipts")
    evidence = {"instances": observations, "original_epochs": epochs(before)} if observations else {}
    return {**evidence, "backend": "postgres" if pg_bin else "sqlite", "ready_ms": ready_ms,
            "activation": ("fixture_reactivation" if owner_loss else
                           "fixture_supervisor" if managed_test else "portable_control"),
            "attendance": "suspended_until_explicit_rearm", "rearmed_ms": rearmed_ms,
            "epochs": epochs(after), "preserved_foreign_epoch": epochs(peer)[other],
            "acknowledged": receipts}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--managed-test", type=Path)
    parser.add_argument("--owner-loss", action="store_true")
    parser.add_argument("--pg-bin", type=Path)
    args = parser.parse_args()
    require(os.name == "nt" or sys.platform == "darwin", "native Windows or macOS required")
    require(not args.owner_loss or args.managed_test, "--owner-loss needs --managed-test")
    root = create_fixture_root()
    try:
        with ExitStack() as stack:
            result = qualify(args.binary.resolve(strict=True), root,
                             args.pg_bin.resolve(strict=True) if args.pg_bin else None, stack,
                             args.managed_test.resolve(strict=True) if args.managed_test else None,
                             args.owner_loss)
    finally:
        if not (root / "data" / "postmaster.pid").exists():
            shutil.rmtree(root)
    print(json.dumps(result))


if __name__ == "__main__":
    main()
