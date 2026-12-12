"""Print a per-thread LaunchAgent plist. Does not install or load the job."""

import argparse
import os
from pathlib import Path
import plistlib
import re
import sys
from uuid import UUID


def executable(value):
    path = Path(value)
    if not (path.is_absolute() and path.is_file() and os.access(path, os.X_OK)):
        raise argparse.ArgumentTypeError("expected an absolute executable path")
    return str(path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--telex", type=executable, required=True)
    parser.add_argument("--codex-bin", type=executable, required=True)
    parser.add_argument("--binding", required=True)
    parser.add_argument("--remote", help="local unix:///path app-server")
    args = parser.parse_args()
    try:
        thread = str(UUID(os.environ["CODEX_THREAD_ID"]))
    except (KeyError, ValueError):
        parser.error("set CODEX_THREAD_ID to the enrolled chat UUID")
    if not re.fullmatch("[a-f0-9]{32}", args.binding):
        parser.error("invalid binding")
    command = [args.telex, "codex", "watch", "--binding", args.binding,
               "--codex-bin", args.codex_bin]
    if args.remote:
        if not args.remote.startswith("unix:///") or len(args.remote) <= 8:
            parser.error("use a local unix:///path app-server")
        command.extend(["--remote", args.remote])
    # Preserve explicit paths only. Never copy credentials into a plist.
    env = {"CODEX_THREAD_ID": thread}
    for key in ("TELEX_HOME", "TELEX_RUN_DIR", "TELEX_CONFIG", "TELEX_INSTALL_ROOT",
                "XDG_STATE_HOME", "CODEX_HOME"):
        if key in os.environ:
            if not Path(os.environ[key]).is_absolute():
                parser.error(f"{key} must be an absolute path")
            env[key] = os.environ[key]
    plistlib.dump({
        "Label": f"io.telex.codex.{thread}",
        "ProgramArguments": command,
        "EnvironmentVariables": env,
        "RunAtLoad": True,
        "KeepAlive": {"SuccessfulExit": False},
        "ThrottleInterval": 10,
    }, sys.stdout.buffer)


if __name__ == "__main__":
    main()
