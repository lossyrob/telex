"""Copied as 'config' and 'api' beside the disposable detector in the Windows owner test."""

import json
import os
from pathlib import Path
import sys

assert os.environ["GH_HOST"] == "github.com"
assert os.environ["GH_PROMPT_DISABLED"] == "1"
assert not {"GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"} & os.environ.keys()
profile = Path(os.environ["GH_CONFIG_DIR"])
assert profile.samefile(Path.cwd() / "GitHub CLI")
login = (profile / "hosts.yml").read_text()
if Path(sys.argv[0]).name == "config":
    assert sys.argv[1:] == ["get", "user", "--host", "github.com"]
    print(login)
    sys.exit(0)
assert sys.argv[1:3] == ["--hostname", "github.com"]
if sys.argv[3] == "user":
    print(json.dumps({"login": login}))
else:
    assert login == "expected"
    assert sys.argv[3] == "graphql"
    assert sys.argv[-6:] == ["-f", "owner=example", "-f", "repo=project", "-F", "number=162"]
    pr = json.loads(Path("pr.json").read_text())
    commit = {"oid": pr["headRefOid"], "statusCheckRollup": {"contexts": {"nodes": pr.pop("statusCheckRollup")}}}
    pr["commits"] = {"nodes": [{"commit": commit}]}
    for name in ("comments", "reviews", "reviewThreads"):
        pr[name] = {"nodes": pr.get(name, [])}
    print(json.dumps({"data": {"viewer": {"login": login}, "repository": {"pullRequest": pr}}}))
