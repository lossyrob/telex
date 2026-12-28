"""Run the Windows guard fixtures alongside the other installation tests."""

from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


WATCHER = Path(__file__).resolve().parents[2] / "telex-watcher"


def installation_binary(messages):
    matches = [
        Path(m["executable"]).resolve(strict=True)
        for m in messages
        if m.get("reason") == "compiler-artifact"
        and m["target"]["kind"] == ["test"]
        and m["target"]["name"] == "installation"
        and Path(m["manifest_path"]).resolve() == WATCHER / "Cargo.toml"
        and m["profile"]["test"]
        and m.get("executable")
    ]
    if len(matches) != 1 or not matches[0].is_file():
        raise ValueError(f"expected one prebuilt Watcher installation test, found {matches}")
    return matches[0]


def prebuild(record):
    result = subprocess.run(
        ["cargo", "test", "--workspace", "--no-run", "--verbose",
         "--message-format=json-render-diagnostics"],
        stdout=subprocess.PIPE, check=True,
    )
    binary = installation_binary(json.loads(line) for line in result.stdout.splitlines())
    record.write_text(str(binary), encoding="utf-8")
    print(f"Prebuilt Watcher installation tests: {binary}")


def split_commands(binary):
    listing = subprocess.check_output([binary, "--list", "--format", "terse"], text=True)
    names = [line.removesuffix(": test") for line in listing.splitlines() if line.endswith(": test")]
    guards = [name for name in names if name.startswith("guards::")]
    if not guards or len(guards) == len(names) or len(set(names)) != len(names):
        raise ValueError("missing or ambiguous installation test groups")
    # Only this executable gets filters. --exact also applies to --skip, so
    # nested names such as another::guards::... stay in the normal run.
    skip = [arg for name in guards for arg in ("--skip", name)]
    return {
        "guards": [binary, "--test-threads=1", "--exact", *guards],
        "installation": [binary, "--exact", *skip],
    }


def stream_result(child):
    passed = 0
    for line in child.stdout:
        sys.stdout.buffer.write(line)
        sys.stdout.buffer.flush()
        match = re.match(rb"test result: (?:ok|FAILED)\. (\d+) passed;", line)
        if match:
            passed = int(match[1])
    return child.wait(), passed


def run_groups(commands):
    children = {}
    with ThreadPoolExecutor(max_workers=2) as readers:
        try:
            # Keep both children in Cargo's working directory, environment
            # and process group so runner cancellation reaches both.
            for group, command in commands.items():
                child = subprocess.Popen(command, stdout=subprocess.PIPE)
                children[group] = (child, readers.submit(stream_result, child))
            results = {group: reader.result() for group, (_, reader) in children.items()}
        finally:
            for child, _ in children.values():
                if child.poll() is None:
                    child.kill()
                child.wait()
                child.stdout.close()
    for group, (code, passed) in results.items():
        print(f"{group}: exit={code}, passed={passed}", flush=True)
    return next((code for code, _ in results.values() if code),
                int(any(not passed for _, passed in results.values())))


def runner(binary, receipt, command):
    if Path(command[0]).resolve() != binary:
        return subprocess.call(command)
    if Path.cwd() != WATCHER or len(command) != 1:
        raise ValueError("unexpected installation test directory or arguments")
    # Exclusive creation catches duplicate dispatch; the parent also requires
    # the receipt so a missing or differently rebuilt target cannot go green.
    receipt.touch(exist_ok=False)
    return run_groups(split_commands(binary))


def workspace(binary):
    with tempfile.TemporaryDirectory() as temp:
        receipt = Path(temp) / "installation"
        args = [sys.executable, "-B", str(Path(__file__).resolve()), "--runner", str(binary), str(receipt)]
        config = 'target."cfg(windows)".runner=' + json.dumps(args)
        code = subprocess.call(["cargo", "test", "--workspace", "--verbose", "--config", config])
        if not code and not receipt.is_file():
            raise RuntimeError("Cargo did not invoke the prebuilt Watcher installation test")
        return code


if __name__ == "__main__":
    if sys.argv[1:2] == ["--runner"]:
        sys.exit(runner(Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4:]))
    record = Path(os.environ["RUNNER_TEMP"]) / "telex-installation-test.txt"
    if sys.argv[1:] == ["--prebuild"]:
        prebuild(record)
    else:
        sys.exit(workspace(Path(record.read_text(encoding="utf-8")).resolve(strict=True)))
