# V2 GitHub PR detector

This trusted-local Python example observes one PR and returns a Watcher v2
result. It never merges, approves, comments, changes labels, or launches
follow-up work. Provider logic stays in this example, outside the Watcher core.
Python 3.10 or later is required; there are no third-party Python dependencies.

## Register and verify a PR on Windows

Use an existing [managed Watcher](../../../docs/guide/src/guides/watcher-installation.md#use-an-existing-installation-from-telex)
under the Windows user who signs in to GitHub CLI. Check `telex --json watcher inspect`
and confirm the receiving address on that installation's backend. Keep
`watch_pr.py` and `github_pr_detector.py` together in a trusted, durable directory
outside a session worktree. These scripts come from the checkout, not the executable
bundle. Use a stable Python install, not a session virtual environment.

From that directory in PowerShell, replace the URL, expected GitHub login and
receiving address:

```powershell
$watch = @('https://github.com/OWNER/REPO/pull/123', '--account', 'LOGIN',
           '--target', 'project:example/reviews')
# For a nondefault installation or approved separate gh profile, add before running:
# $watch += @('--record', 'C:\private\watcher\installation.json')
# $watch += @('--profile', 'C:\private\gh-work')
python -B .\watch_pr.py @watch
```

Use the actual host in the PR URL, including for GitHub Enterprise. The helper
defaults to `%APPDATA%\GitHub CLI` and `%ProgramFiles%\GitHub CLI\gh.exe`.
For other locations pass `--profile` and/or `--gh` with absolute paths.
It ignores shell `GH_CONFIG_DIR`, `GH_HOST`, XDG profile selection and tokens.
It stores paths, host and expected login, **not credentials**. Scheduled reads
do not need `APPDATA` or any GitHub variable from the registering agent.
Use `--telex` to select the trusted Telex executable if it isn't on PATH.

The helper registers once or matches the exact existing watch, then checks
local Watcher evidence for up to 60 seconds (`--wait-seconds` adjusts this for
longer intervals or backoff). It never polls GitHub itself. Keep the ID and
arguments for subsequent sessions. Running the same command again waits for
a **new** scheduled attempt, not a previous success.

| Result | Meaning |
|---|---|
| `registration: register` or `register-match` | Enrolled or already present. **Not** proof of access. |
| `access: verified`, exit 0 | The detector read this PR as the expected account and Watcher committed the result. `readAt`, `revision`, `attemptId` identify the observation. `terminal` means monitoring ended. |
| `access: unverified`, nonzero exit | No fresh proof. Check the returned ID before retrying. A timeout does not cancel the watch. |

The first open read establishes a quiet baseline. A sender lease, a successful
agent-side `gh` command, or a historical `lastSuccessAt` alone proves nothing
about current access. `watcher show ID` must match `watcher attempts ID --limit 1`
on revision and last attempt ID, with `stateCommitted: true` and `startedAt`
equal to `lastSuccessAt`. A pending send is not a committed result.
Check `watcher events ID` and the recipient inbox separately for delivery.
Prefix these commands with `telex` and repeat `--record PATH` after `watcher`
if used. A long-lived owner does not keep a recipient bridge alive.

### If access is unverified

Read the latest attempt's `stderrExcerpt` locally. If the profile is missing,
check the path first. If the identity is unavailable, check network and host
before asking the user to sign in. For a wrong account, **do not switch it**:
use another approved profile or a new dedicated directory. For a failed PR
read, verify the URL, repository access, SSO authorization and API availability.

Only the user signs in, once per intended host/profile as needed. In a **new
interactive PowerShell window** under the Watcher user, set the exact directory
and hostname, confirm the intended account in the browser, then close the window:

```powershell
Remove-Item Env:GH_TOKEN, Env:GITHUB_TOKEN, Env:GH_ENTERPRISE_TOKEN, Env:GITHUB_ENTERPRISE_TOKEN, Env:GH_HOST -ErrorAction SilentlyContinue
$env:GH_CONFIG_DIR = "$env:APPDATA\GitHub CLI"  # or the approved --profile path
& "$env:ProgramFiles\GitHub CLI\gh.exe" auth login --hostname github.com --web
```

Use the selected `--gh` executable and host instead if different. Never request,
print or forward tokens. If the directory already has a different active login,
stop and choose a dedicated profile instead. Rerun `python -B .\watch_pr.py @watch`
to recheck the same registration. Do not restart the owner or create another watch.

Changing a profile, login or executable for the same PR and address intentionally
collides. Inspect the existing ID. For an authorized correction, adjust `$watch`,
run `python -B .\watch_pr.py @watch --print-registration > corrected.json`
in PowerShell 7.4+, and use `telex watcher pause ID`, `telex watcher update ID
corrected.json`, then `telex watcher resume ID` on the same record. Do not pass
`--state-file`. Recheck with the corrected command. Never resume a deliberately
paused watch or replace a removed ID. If the installation is missing, stopped or
unverified, follow the operator's recovery procedure, not a session-owned worker.

## Start with committed fixtures

From the repository root, run:

```powershell
Get-Content -Raw telex-watcher\field-validation\github-pr\request.json |
  python -B telex-watcher\field-validation\github-pr\github_pr_detector.py
python -B -m unittest discover -s telex-watcher\field-validation\github-pr -p "test_*.py"
cargo test -p telex-watcher --test protocol_v2
```

Use `py -3` instead of `python` if that is how Python is installed. Fixture mode
does not invoke `gh`, use credentials, or contact GitHub. Relative fixture paths
resolve beside the detector, not against the runtime's working directory.
The committed fixtures cover an open baseline, changed reviews/comments/checks/
merge status, closed PR, and merged PR.

The first open observation returns `idle` with a baseline `nextState`. Pass that
state into the next request's `state`, then change `fixture` to
`fixtures/pr-changed.json` to produce an event. Passing the returned state back
against the same fixture returns `idle` without `nextState`. Set
`emitInitialSnapshot: true` to emit an initial open-PR snapshot instead.
A closed or merged PR always produces a terminal event, including on the first
observation.

`registration.json` is a Windows-shaped, fixture-only registration example.
Replace the backend and fixed sender/target with your own values before
registering. Run registration from the repository root so its omitted
`workingDirectory` captures that directory, or use an explicit canonical
absolute directory and absolute script path. On other platforms, replace the
command's path separators or use an absolute native path. The command is argv,
not a shell expression.

## Live observation is opt-in

For manual registration omit `fixture` and supply all four live fields below.
Older live registrations without those fields degrade until updated. No
credential allowlist is needed. Each attempt checks the selected profile's
`gh config get user --host HOST`, then `gh api --hostname HOST user` to verify
the authenticated login before requesting PR data via
`gh api --hostname HOST graphql`. The same response must identify the expected
viewer, PR URL, number and head. All calls use direct argv, a shared deadline,
`GH_CONFIG_DIR` set only for the child and prompts disabled. Provider stderr
is not relayed. No live GitHub access is needed for the tests.

Parameters:

| Name | Contract |
|---|---|
| `repo` | Required `owner/name`; bounded, validated before command construction. |
| `pullRequest` | Required integer, 1 through 2147483647. |
| `host`, `account` | Live only: lowercase DNS hostname and expected GitHub login. |
| `ghConfigDir`, `ghExecutable` | Live only: absolute paths to the approved profile directory and CLI. |
| `fixture` | Optional trusted-local file path; presence disables live queries. |
| `emitInitialSnapshot` | Optional boolean; default `false`. |
| `ghTimeoutSeconds` | Optional integer, 1 through 20; default 15. |

Each live call has a 1 MiB stdout cap and a 64 KiB stderr cap.
Both streams are drained concurrently into bounded buffers. The example
registration gives the whole detector 30 seconds; keep the outer Watcher
timeout larger than the provider timeout. Watcher remains responsible for
containing the entire process tree, including any provider descendants.
The detector reads at most 768 KiB of request input and emits at most 256 KiB
of result output. Failure emits only `degraded`, no state or partial event, and
a fixed short diagnostic that does not echo provider stderr.

## What it observes, and what it does not

The cursor stores a compact snapshot of PR state, head, draft flag, title,
review decision/reviews, issue comments, check rollup, and mergeability/merge
status. Array ordering alone does not create an event. Edits and deletions
change the snapshot as well as additions. Provider bodies are hashed rather
than copied into the cursor or event body.

Each changed snapshot produces one summary event listing changed categories.
Closed and merged PRs produce `terminal`. The detector neither interprets a
green check as permission to merge nor acts on review instructions.

Live reads include review submissions, inline threads (resolution, outdated
state and comment IDs/update times), top-level comments and checks on the head
commit. There is no author filter. Inline activity appears under `reviews`.
The older flat fixtures do not model threads. This is a
polling snapshot detector, not a complete GitHub activity log: intermediate
changes that revert between polls may be missed, and a batch of changes is
summarized rather than replayed individually.

GraphQL uses bounded connections. Any reviews/threads/comments/checks collection
with 100 or more entries is treated as potentially truncated and degrades
without advancing the cursor. There is no hidden pagination or unbounded
history fetch. A PR needing larger collections needs a separate detector with
an explicit bounded pagination/cursor policy. Changes in `gh` response shape
may also require updating this example. An incompatible or foreign cursor
fails closed instead of silently resetting its baseline.

## Core protocol decisions

The authority is [the Watcher contract](../../../docs/design/watcher.md) and its
three v2 schemas. The `protocol_v2` module provides concrete strict envelopes,
while opaque parameters/state and object metadata remain provider-owned.

* Registration intervals are **1..86400 seconds** and timeouts are
  **1..3600 seconds**, inclusive. These are product bounds, not provider policy.
* Backend profile names are nonempty, control/whitespace-free strings of at
  most 256 UTF-8 bytes. Sender and target use the same lexical rule with a
  1024-byte cap. Existence of the configured backend is checked by integration,
  not by reading shared configuration during protocol validation.
* Omitted working directories are captured from the supplied absolute
  registration cwd and canonicalized. Explicit directories must already be
  canonical, absolute, existing directories. Windows ordinary and
  extended-length spellings are accepted for the same canonical path; the
  persisted `PathBuf` uses the filesystem's canonical spelling.
* Duplicate keys are rejected recursively before conversion into a JSON value,
  including duplicates spelled with equivalent Unicode escapes. Invalid
  Unicode, lone surrogates, Unicode noncharacters, number overflow, and nonzero
  numeric underflow are rejected. Integral JSON tokens must be within
  **-9007199254740991..9007199254740991**; encode larger IDs as strings.
  Finite floating-point JSON uses binary64 with correctly rounded parsing.
* Persistent hashes are `sha256:<lowercase hex>` over RFC 8785 bytes from
  `serde_json_canonicalizer` 0.3, including UTF-16 property ordering and
  ECMAScript number formatting. Strings are not Unicode-normalized.
* Request timestamps require calendar-valid UTC, uppercase `T`/`Z`, and
  zero through three fractional digits. Leap-second `:60`, offsets, and finer
  precision are rejected. The timestamp helper emits milliseconds.
* Explicit `nextState: null` is `Some(Value::Null)`; omitted `nextState` is
  `None`. Serialization preserves that distinction. Explicit `event: null`
  is invalid. Event metadata, when omitted, defaults to `{}`.
* Public byte parsers and `validate_*` functions enforce the full contract.
  Serde models reject unknown envelope fields; callers constructing models in
  Rust must validate before execution, send, or persistence. Error variants
  distinguish malformed envelopes, canonicalization failures, and output
  limits. Bounds use UTF-8 bytes, not character counts.

No live-provider or runtime-daemon behavior is asserted by the fixture suite.
The tests verify the versioned boundary and read-only detector behavior.

### Executable schema conformance

`test_schema_conformance.py` requires Python's `jsonschema` package. It registers
an explicit RFC 3339 lexical and standard-library calendar checker, so optional
`jsonschema` format dependencies are not required and formats cannot silently
become annotations. It checks all Watcher v2 schemas against the Draft
2020-12 metaschema and exercises the registration/request/result schemas with
calendar-format validation enabled:

```powershell
python -B telex-watcher\field-validation\github-pr\test_schema_conformance.py
cargo test -p telex-watcher --test protocol_v2
```

Both runners consume `protocol-schema-cases.json`. Each case applies documented
JSON Pointer replacements/removals to a concrete template; `schemaValid` records
the schema result and `protocolValid` records the concrete Rust model result.
These expectations differ where the contract explicitly adds runtime checks,
including absolute directories, byte/numeric limits, route syntax, and product
timing bounds. Schema validation alone cannot reject duplicate JSON members
after parsing; the Rust parser tests cover that boundary separately.

The Python runner also validates actual fixture-detector results and checks
that an invalid leap-day timestamp fails specifically on `format`.
`load_validator(schema_name)` is available for additional health/metadata
instance tests; it validates the schema and always enables date-time checking.
