# Install and launch Watcher

Watcher is a separate per-user process. Telex release bundles install it on
Windows x64/ARM64, Linux x64 and macOS Apple Silicon/Intel; Unix bundles include
the matching adjacent process guard. Native SQLite/PostgreSQL runtime coverage is not a clean-host field-soak
or universal App acceptance claim. This procedure
creates a discoverable installation record. For a new installation the operator
can authorize shared startup once; otherwise the operator runs the process.
It requires **PowerShell 7.4 or newer**. It does not install a service or restart
supervisor. On Windows x64 RC5, [separately enroll the stopped bundled
Watcher](operating.md#rc4-to-rc5-and-watcher-opt-in) to run under the
daemon's demand-only task. A v2 record alone does not grant supervision.

An agent reads an operator-supplied absolute record path, or otherwise exactly
`<config root>/watcher/installation.json`. The config root is `TELEX_HOME` when
set, otherwise `~/.telex`, following Telex's own home rule. There is one default
record per config root; additional installations use explicit paths. Do not
search PATH or other directories for a substitute. If the record is missing,
unreadable, invalid or unsupported, stop and report that bootstrap is needed.

Use the [installation tool](https://github.com/lossyrob/telex/blob/main/telex-watcher/installation.ps1)
from a trusted checkout matching the Watcher build for initial `create`. It writes
a new record and an owner-only `installation.ps1` copy beside it, both exclusively,
and records the copy's SHA-256. Agents use that companion tool, not a checkout
path supplied by the operator. Its trust basis is the same private Telex config
root that already holds profile configuration and credential commands.
`verify` checks authority, tool hash, paths, selected Telex build, Watcher hash,
backend and authentication features without requiring credential-variable values.
`preflight` additionally checks the launch environment. Only `create -Managed`
initializes a new registry. No tool action starts the runtime, connects to
the backend, changes a profile or upgrades a binary.
The tool prints the record path on stderr and the JSON record on stdout.

## Use an existing installation from Telex

```text
telex --json watcher inspect
telex watcher register watch.json
telex watcher list --active
telex watcher show my-watch
telex watcher health my-watch
telex watcher attempts my-watch --limit 5
telex watcher events my-watch --limit 5
```

To use an explicit record, put `--record <absolute-path>` after `watcher`
on **every** invocation. The default is the single record under Telex home.
Telex verifies the record, companion tool and program pins before invoking
the recorded Watcher. It does not select a substitute from PATH.
`inspect` does not start anything. `result.value.installation.management`
is the record policy; `result.value.management` describes the answering
process, if any. A false `installation.selectionMatches` means the recorded
Telex no longer matches the verified selection. Resolve that before changing
watches. A missing or invalid record is not permission to create a new one.

For `managed` installations, `register` starts the shared owner on demand
and fills omitted `backendProfile`, `sender` and `intervalSeconds` from the
record. A minimal registration for a trusted detector looks like this:

```json
{
  "schemaVersion": 2,
  "id": "my-watch",
  "command": ["python", "my_detector.py"],
  "timeoutSeconds": 20,
  "target": "agent:project/recipient"
}
```

Register from the detector's directory or specify its canonical absolute
`workingDirectory`. Set `environmentAllowlist` explicitly if the detector
needs launch variables. `--address`, `--db` and `--backend` do not redirect
the record or the registration. For `external` installations supply a full
v2 registration and use the operator's existing owner. Older clients without
`inspect` may support `telex watcher status` instead.

For a service-enrolled record only the supervisor may launch the owner.
Check `telex --json service status` and use [guarded recovery](operating.md#windows-x64-rc-trial)
if activation is due. `service watcher-stop` leaves the daemon running;
`service watcher-start` is an explicit operator restart, not an agent retry.
For portable records use `telex watcher ensure` to request readiness separately. On an uncertain
launch a detached child may still become ready: inspect the runtime ID,
executable and registry before retrying, and never replace an owner by PID.
An accepted registration is not proof of delivery: verify the route, sender
health, committed event receipt and the target's Telex inbox.

To flag repeated failures even while the owner is healthy, see
[opt-in failure alerts](https://github.com/lossyrob/telex/blob/main/docs/watcher-runtime.md#opt-in-to-failure-alerts-for-one-watch).
Check the verified Watcher executable's `detect-failures --help` first;
older bundles, including RC7, lack this command. Retain the complete private
registration file for [switches and cleanup](#maintain-versioned-detector-commands).

For a Windows GitHub PR, use the [registration and verification helper](https://github.com/lossyrob/telex/tree/main/telex-watcher/field-validation/github-pr#register-and-verify-a-pr-on-windows)
from a trusted source tag or approved commit. The scripts are not bundled.
Copy them once to a persistent directory, select a separate approved profile
for each login, and verify a fresh scheduled read of the intended PR.
Keep existing live watches on their original command until completion;
do not enroll the same PR twice.

If registration loses its reply, use `telex watcher show my-watch`. An
identical managed retry returns `audit.action: register-match` without
resetting state or resuming a paused or terminal watch. Reusing an ID with
a different registration fails. To change a watch, use `telex watcher pause
my-watch`, `telex watcher update my-watch watch.json`, then `telex watcher
resume my-watch`. `update` preserves committed detector state unless you
explicitly pass `--state-file`. `telex watcher remove my-watch` retires
only that subscription and permanently reserves its ID. Do not stop the
shared process when a client or session ends.

## Prepare binaries and the backend

Choose and record the exact trusted binaries before running bootstrap:

- Install or upgrade **Telex** through the existing [release installation and
  upgrade surface](../getting-started/install.md). Record the install root and
  the exact selected versioned executable from `telex --json version --root
  <root>` (`version.install.current_binary`), not the mutable `bin` launcher.
  `copilot stall-detect --help` must succeed for session-group monitoring.
- Read **Watcher** from `version.install.current_watcher` in that same JSON
  response. It names the verified selected bundle's immutable
  `versions/<tag>/watcher/telex-watcher(.exe)` path. A null value means no complete
  bundle, even if a leftover directory exists. Never search PATH or pin an
  unpublished directory. From v0.2.1 follow the [version-specific upgrade
  instructions](../getting-started/install.md#upgrade-from-v021); do not
  repeat the same stable upgrade. Published v0.3.0-rc.3 installs only Telex on its
  first hop; use the successor through the launcher to complete the bundle.
  Require a non-null `current_watcher` and a successful client attach.
- Alternatively build Watcher from a trusted pinned checkout and retain it
  outside `target` and outside the Telex versions tree, so later builds cannot
  replace a running binary. Record the source/archive commit and build command
  with your operational evidence.
- On **Linux and macOS**, also retain the executable `watcher_process_guard` from that
  same build in the **same directory** as the retained Watcher. This existing
  containment helper is required to execute detectors. Bootstrap refuses a
  missing/non-executable helper and pins its hash. Do not copy only `telex-watcher`.
- Choose an **existing named backend profile** holding the members' addresses.
  Use absolute paths in profile configuration. Bootstrap does not invent a
  default profile or initialize/migrate a backend.
- Choose a new, distinct **sender address** for Watcher's send-only responsibility,
  never a member's receive address. Watcher attaches it as send-only when a watch
  is registered; an empty runtime does not establish sender/backend readiness.

A standalone copy of Watcher cannot run detectors on Linux or macOS.

For the existing Entra authentication path, **both packages need `entra`**:

```sh
cargo build --locked --release -p telex -p telex-watcher --features telex/entra,telex-watcher/entra
```

For SQLite or ordinary password/credential-command Postgres profiles, the
default package features suffice. `telex-watcher --version` reports its compiled
backends and Entra support. Bootstrap refuses an older Watcher without this
feature report or either binary missing the profile's required feature.
Installing a local Telex build still uses `telex upgrade --from <binary>`;
building alone does not populate the installed-current layout.

Keep the existing authentication method: password environment reference,
one-shot credential command, or Entra (`cli`, `auto`, or `managed`). See
[Postgres authentication](postgres.md). An Entra CLI profile needs the existing
Azure CLI login and credential environment in the runtime's user context.
Bootstrap grants no access and creates no credentials.

## Create the installation record

The operator approves these values. Paths below are placeholders, not defaults
to infer. Prepare an existing owner-controlled config root and a new private
runtime directory for the registry and logs. Keep the registry distinct from
any existing registry. The installation tool creates only the final record
directory if absent, with owner-only permissions; it never repairs permissions
on an existing directory. On Windows, private authority allows the current user,
SYSTEM and local Administrators; on Linux it requires the current uid and no
group/other access. Symlinks/reparse points and foreign-mutable authority
ancestors are rejected; existing permissions are never repaired. Linux sticky
temporary ancestors are allowed, as in the existing install-authority policy.

In PowerShell 7 on Windows or Linux, use native absolute paths:

```powershell
$ErrorActionPreference = 'Stop'
$tool = '<absolute trusted checkout>/telex-watcher/installation.ps1'
$env:TELEX_HOME = '<absolute existing config root>'
# If this profile uses an explicit configuration file, retain that existing value:
# $env:TELEX_CONFIG = '<absolute existing config.toml>'
$telex = '<absolute selected versioned telex executable>'
$watcher = '<absolute retained telex-watcher executable>'
$installRoot = '<absolute trusted Telex install root>'
$registry = '<absolute NEW runtime directory>/registry.sqlite'
$backendProfile = '<existing named backend profile>'
$sender = '<new distinct Watcher send-only address>'
$environmentNames = @('TELEX_HOME')
if (Test-Path Env:TELEX_CONFIG) { $environmentNames += 'TELEX_CONFIG' }
if ($IsWindows) { $environmentNames += 'LOCALAPPDATA' }
# Add the profile's password variable and any existing credential configuration
# names needed by its command/Entra provider. Never put credential VALUES here.
# For example, add AZURE_CONFIG_DIR if the existing Azure CLI setup uses it.
& $tool -Action create -TelexExecutable $telex -WatcherExecutable $watcher `
    -WatcherRegistry $registry -InstallRoot $installRoot `
    -BackendProfile $backendProfile -Sender $sender `
    -EnvironmentNames $environmentNames
```

By default this writes `$env:TELEX_HOME/watcher/installation.json`. To use another
location, pass `-RecordPath '<absolute record path>'` and give that exact path to
the root agent. Its parent must exist; the final record directory may be new.
A pre-existing record, companion tool or registry is a refusal, not permission to
overwrite. Each record needs its own private directory. If a late record-write
failure leaves the newly copied tool, retain it as evidence and resolve the
reported failure explicitly; bootstrap will not overwrite that copy on retry.
There is no `--force` path. If preparation fails, repair its reported condition;
do not start the runtime or quietly substitute paths.

### Opt in to shared startup for a new installation

For a **new** installation, add `-Managed` to the `-Action create` command
above. This is an operator decision, not something an agent should infer from
an idle endpoint. Use a build with `telex-watcher ensure --help` and a new
registry in a private local directory. The registry directory may be new if
its parent exists. Existing records and registries are never adopted.

Managed bootstrap initializes the empty registry **before** publishing a
schema v2 record. It adds `managed.registryId`, `managed.fileIdentity`,
`managed.configPath` and `managed.runDir` to the fields below. These bind
startup to this database, physical file, profile configuration path and daemon
rendezvous. A failure can leave a new registry or companion without a record.
Preserve those files and investigate; do not retry by deleting or replacing
the registry. A managed Watcher from the selected bundle follows compatible
Telex upgrades by default. Add `-PinWatcher` with `-Managed` to prevent
automatic replacement. A separately retained Watcher is already pinned.
Neither option installs a supervisor.

Without `-Managed`, `create` produces the existing schema v1 record, leaves
the registry untouched and grants **no** startup authority.

### Installation record fields

The record contains only these fields:

| Field | Meaning |
| --- | --- |
| `schemaVersion` | `1` for external management, `2` for a managed installation with the binding above. Other versions are refused. |
| `configRoot` | Effective absolute Telex home. |
| `telexExecutable` | Exact trusted selected versioned Telex path. |
| `watcherExecutable` | Trusted retained Watcher path. |
| `watcherRegistry` | Absolute registry for this installation. |
| `installRoot` | Trusted installed-current Telex root used by the Application Client. |
| `backendProfile` | Explicit existing profile name. |
| `sender` | Distinct send-only address, not a secret. |
| `pollIntervalSeconds` | Default watch cadence, 1-86400; default 30. |
| `environmentNames` | Required launch/detector environment **names**, never values. |
| `telexBuildId` | Selected Telex's reported build identity. |
| `watcherSha256` | Hash of the retained Watcher binary. |
| `verificationToolSha256` | SHA-256 of the owner-only `installation.ps1` beside this record. |
| `processGuardSha256` | Linux/macOS: SHA-256 of the adjacent `watcher_process_guard` executable; Windows: `null` (uses native Job Objects). |

The record is configuration, not a live-process claim or credential store.
It does not contain tokens, connection strings, password commands or environment
values. Restore any required environment from the existing approved profile and
credential setup; do not save secrets in a launch log. Verify refuses an altered
Watcher, companion tool, Linux process guard or changed Telex selector instead of
silently adopting it.

## Discover and verify

Use the current Telex config root and existing profile configuration. If used,
`TELEX_HOME`, `TELEX_CONFIG` and `LOCALAPPDATA` must resolve consistently with
that installation. Verification checks environment-name syntax and profile
references but does not require credential values in the discovery shell.

Read the installation through `verify`, never just `Get-Content` followed by
execution of unverified record paths. The default needs no operator-supplied
location; only replace `$recordPath` for an explicit operator path:

```powershell
$ErrorActionPreference = 'Stop'
$configRoot = if (Test-Path Env:TELEX_HOME) { $env:TELEX_HOME } else { Join-Path $HOME '.telex' }
$recordPath = Join-Path $configRoot 'watcher/installation.json'
$tool = Join-Path (Split-Path -Parent $recordPath) 'installation.ps1'
if (-not (Test-Path -LiteralPath $recordPath -PathType Leaf) -or
    -not (Test-Path -LiteralPath $tool -PathType Leaf)) {
    throw 'Watcher installation is missing; follow this bootstrap guide.'
}
$installation = (& $tool -Action verify -RecordPath $recordPath) |
    ConvertFrom-Json -AsHashtable
$telex = $installation.telexExecutable
$watcher = $installation.watcherExecutable
$registry = $installation.watcherRegistry
$env:TELEX_HOME = $installation.configRoot
$env:TELEX_INSTALL_ROOT = $installation.installRoot
$backendProfile = $installation.backendProfile
$sender = $installation.sender
$pollSeconds = $installation.pollIntervalSeconds
```

## Reuse or start a managed owner

The Windows service preview is a separate opt-in, not a consequence of
installing a managed registry. After reboot, Watcher delivery needs an
eligible daemon demand or [opted-in sign-in recovery](operating.md#verified-windows-enrollment).
`ensure` alone does not issue a demand.
Use [guarded service recovery](operating.md#the-daemon-lifecycle) and verify
Watcher readiness before relying on wakes. For a registry explicitly selected with
`service install --experimental-windows --watcher-record PATH`, `ensure` and `register` can reuse
a ready owner but cannot start one. `watcher_owner_required`, `watcher_stopped`
and `watcher_exhausted` are not instructions to spawn another runtime.
Inspect `service status` and the
`managed.watcher` fields. Exit 0 alone does not prove monitoring. If
`verified` is absent during a switch, treat it as unknown. Use the
read-only `managed.watcher.detail` check, not `service watcher-start`, to
identify the unverified component. `verified: false` with `reason: watcher_unverified`
means monitoring is degraded even if the daemon is authenticated. Do not
run the suspect program. Keep using the verified daemon for messaging and
report the role for [manual repair](operating.md#managed-upgrade-and-recovery-gated-windows-preview).
Only the operator's `service watcher-start` resets
an exhausted Watcher role. Daemon start and signing in do not do so.
`service watcher-stop` withdraws the role without retiring any route. A
verified handoff restores only roles still requested on the original registry.

For a verified v2 installation, each session runs the same command. Use the
record's launch environment and the exact verified binary from discovery:

```powershell
$ready = & $watcher --json ensure --record $recordPath | ConvertFrom-Json
if ($LASTEXITCODE -ne 0) { throw $ready.error.message }
$ready.result.value.owner.runtimeId
```

Omit `--record` for the default installation. `started: false` means a healthy
matching owner was reused. Both outcomes leave the owner running independently
of the client. Use the same registry for management. **Do not run `run` or
`shutdown` when a session starts or ends.** Retire only your own watch.
An empty ready owner does not yet prove that a registered sender can deliver.

If the owner is different, stale, unreachable, or the result is uncertain,
use `inspect` and `health` and check the installation with the operator.
Never replace an owner to recover a lost reply. For an invalid or changed
record, verify the selected build, executable and guard pins, configuration
and original registry. A missing registry or even a byte-identical copy with
different file identity requires operator recovery. `ensure` will not invent
an empty replacement. Hosts must permit independent processes; this is not
a system service and cannot escape an enclosing host's termination policy.

## Preflight and start an externally managed owner

In the runtime's launch shell, restore all `environmentNames` from the existing
approved profile and credential setup. Do not copy secret values into an agent
discovery shell, the record or a log. Do not carry a temporary test `TELEX_DB`
into a real install; Watcher and the stall detector use the explicit profile,
not ambient database overrides. Use the same discovered tool and record:

```powershell
& $tool -Action preflight -RecordPath $recordPath | Out-Null
```

Preflight repeats verification and rejects missing launch variables. It does not
connect to the backend or start a process; it must succeed in the environment
actually inherited by the detached launch.

On builds with `inspect`, run
`& $watcher --registry $registry --install-root $installation.installRoot --json inspect`.
Check `result.value.state` even on exit zero. Expect `absent` only for an
approved new registry. After a clean stop, expect `unowned` for the existing
registry. This is a momentary lock observation, not proof the file is valid
or permission to start. Reuse a healthy owner. If the owner is busy, retry;
if unreachable or incompatible, investigate rather than replacing it. On
older builds, `status` reporting `runtime-not-running` alone cannot distinguish
a stopped owner from a lost connection. Confirm shutdown independently.

Launch the ordinary process **outside the agent's lifetime** with the host's
detached-process facility. For a Copilot task runner, launch this command once
with `detach: true`, preserving the environment above and recording the returned
task handle and separate stdout/stderr paths in the launch evidence:

```powershell
& $watcher --registry $registry --install-root $installation.installRoot --json run
```

Telex does not detach this process for you. If the host refuses detached launch,
stop and report that limitation rather than leaving an attached shell that dies
with the agent. An operator can use `Start-Process` on Windows as described in
[runtime administration](https://github.com/lossyrob/telex/blob/main/docs/watcher-runtime.md#detached-user-process),
or a persistent user terminal on Linux:

```sh
/absolute/telex-watcher --registry /absolute/registry.sqlite --install-root /absolute/telex-install --json run
```

For an unattended Linux shell launch, use the existing OS `nohup` facility, with
the same environment and explicit paths, and capture its PID and logs:

```sh
nohup /absolute/telex-watcher --registry /absolute/registry.sqlite --install-root /absolute/telex-install --json run \
  </dev/null >/absolute/runtime.stdout.log 2>/absolute/runtime.stderr.log &
watcher_pid=$!
```

Neither launch is a restart supervisor. Keep the record, source/build identity,
launch timestamp, task handle/PID, log paths and returned runtime ID together in
your operational notes. A PID alone is not durable identity.

### Establish readiness

Use the record's same binary and registry:

```powershell
& $watcher --registry $registry --json status
if ($LASTEXITCODE -ne 0) { throw 'Runtime is not ready; inspect its retained startup logs.' }
& $watcher --registry $registry --json list --active
if ($LASTEXITCODE -ne 0) { throw 'Runtime administration failed.' }
```

An initial endpoint race may report `runtime-not-running`; retry a bounded
read-only status check, inspecting the launched task for exit. Require the
expected runtime ID, current heartbeat and `productionReady: true`. Do not
register on a failed startup or claim that process creation proves readiness.
`runtime-failed` requires inspection of the retained stderr/logs; older builds
can omit the underlying cause. Preserve that failure instead of guessing.

Then register an ordinary v2 watch, for example the
[session-group stall watch](copilot-stalls.md). Copy `environmentNames` into its
`environmentAllowlist`; these variables must exist in the **runtime's** launch
environment, not just the registration shell. On Windows, `LOCALAPPDATA` is
needed by detectors that use Telex's local daemon rendezvous; custom
`TELEX_CONFIG` and credential configuration must also be allowlisted when used.
Inspect the registered watch's status, sender readiness, last successful attempt
and any pending operation. Empty-runtime readiness proves none of these.

Root delivery is independent: use either a live Copilot bridge for push, or the
documented `copilot fallback prepare` single-shot pull path when the host cannot
load a bridge. Preparing fallback is not delivery proof; a completed wait needs
inspection, processing and explicit re-arm. Keep the modes and their evidence
distinct. See [Copilot delivery](copilot-push.md).

## Preflight a staged version

For a managed installation, use `telex watcher preflight --version <tag>`
after staging a complete bundle with `telex upgrade --no-switch`. Use the
same `--record` as for normal watch management. The check needs the approved
launch environment but never executes a credential command, starts or stops
the owner, updates the record, or selects the candidate.

Telex verifies the installed pair, build IDs, handoff and detector protocols,
registry schema and backend/authentication support. With a running owner it
requires a healthy matching runtime. With a stopped owner it takes the
physical file lock, opens the original registry read-only and checks the
bound identity, tables and pending-operation evidence. A missing or altered
file, unknown peer or incompatible schema is a refusal, not permission to
reinitialize. A successful preflight is a snapshot, not a reservation or
proof that an upgrade has happened. In particular, a staged version can be
compatible even when operator policy pins the current Watcher.

## Upgrade or roll back a managed bundle

**RC9 changes daemon IPC to 1.8.** Do not use either routine procedure
below to cross the 1.7/1.8 boundary. On a 1.7 daemon, RC9 sender health
reports `unsupported-capability` and detectors cannot launch. An old
Watcher still uses full status on 1.8. See the
[offline maintenance limits](operating.md#rc9-offline-maintenance).

If the Windows **service** also owns this registry, demand-only enrollments
require [disable, removal and offline selection](operating.md#windows-x64-rc-trial).
For signed Windows x64 RC5 or later 0.4 trials enrolled with `--allow-upgrades`, use the
[managed upgrade procedure](operating.md#managed-upgrade-and-recovery-gated-windows-preview).
Its result is `managed_handoff`, not `watcher_handoff`. Do not run a separate
`watcher recover` or launch a replacement. The procedure below covers the
ordinary on-demand Watcher installation.

Use the installed launcher and the approved launch environment. Run
`telex upgrade` normally, or `telex rollback --version TAG` to select an
already installed complete version. **For an explicit installation, pass
`--watcher-record PATH` on every switch.** With no flag, Telex checks only
the default record; it cannot discover unrelated explicit records. Use
separate install roots for independent managed installations.

Telex stages the candidate under exclusive selector admission. Watcher
preflight and graceful stop use shared admission so the owner can reconcile
senders, finish in-flight sends and detach. A verified owner with temporary
sender diagnostics has up to 35 seconds to regain readiness. An unhealthy
owner is never accepted. Telex then reacquires exclusive admission and
rechecks the original selection, candidate, stopped registry and revision
before daemon drain and publication. If preflight leaves a complete version
staged, correct the reported condition and use `rollback --version TAG` to
select it rather than installing over it.

During a routine membership refresh, inspection reports the last verified
readiness for up to 15 seconds. A registry change or known sender failure
invalidates readiness immediately. Handoff waits for the check to finish and
drains staged sends before stopping, even if inspection reported `healthy`.
New attempts pause for two seconds per drain request. The stop
request loop uses `--drain-timeout-ms` (default 10 seconds); the entire
Watcher drain and ownership-release wait is capped at 60 seconds. A stale
target, lost stop reply or busy registry cannot authorize a switch.

Telex selects the candidate, atomically replaces the record's executable
pins and verifies the successor on the **same registry**. A switch does not
start an initially stopped installation, but another client may start it
with `ensure` or `register` once selector admission is released. Check
`watcher_handoff.verified` in
the JSON result and `telex watcher inspect`. Compare watch IDs, paused
state, event sequence and receipts; check actual delivery after a trigger.
Rollback follows the same admission checks. It does not restore a database
snapshot or undo schema changes.
Handoff updates **record pins only**, not registration commands. Follow
[the detector inventory procedure](#maintain-versioned-detector-commands)
before and after each selector change.

`--no-switch` stages files only. `--skip-drain` cannot bypass a managed
handoff. Explicitly pinned or standalone managed installations refuse a
selector change before stopping anything. External v1 records and processes
are not managed or rewritten. Older owners without a compatible handoff
contract and incompatible registry schemas require explicit operator
reconfiguration; keep the original files and evidence. There is no automatic
legacy database conversion.

### Maintain versioned detector commands

Before each upgrade, rollback or RC leg, inventory **every** affected
registry, including explicit records. While its authorized owner is running,
use `telex --json watcher list --all` and `telex --json watcher show ID`.
Save IDs, lifecycle, `registration.executable`, `registration.workingDirectory`,
revision, state hash and pending operations privately. The projection omits
arguments: check the original registration files for every `command` element
that references `versions/<tag>`. Include paused and terminal watches.
Exclude a historical removed watch from the path inventory only after
`telex --json watcher show ID` and `telex --json watcher pending ID`
confirm no running attempt or pending operation. Removal alone is not proof.
For a stopped owner use the saved inventory, not a new launch. Keep all
referenced bundles if the inventory is incomplete. Do not switch with unresolved sends or in-flight
attempts in a Windows RC leg.

After each successful selector change, run `telex --json watcher inspect`
and verify the record, selection and expected registry. Use `--record PATH`
after `watcher` on every command for an explicit installation. For an
authorized active alert watch with no pending send or blocker:

1. Check the newly recorded `watcherExecutable` with `detect-failures --help`.
   If supported, copy the saved **full** registration to `alerts-next.json`.
   Replace only `command[0]` with that verified absolute executable. Keep the
   registry argument, source ID, route and working directory unchanged.
2. Run these commands one at a time from the original directory. Stop on
   refusal or uncertain output; inspect the ID and pending send before retrying.
   Omit `--state-file` to preserve the alert episode.

   ```text
   telex watcher pause source-watch-alerts
   telex watcher update source-watch-alerts alerts-next.json
   telex watcher show source-watch-alerts
   ```

3. Before resuming, verify the new executable, revision and unchanged state
   hash. Resume starts a new **observer activation**, not a new source
   activation. Preserve an intentional pause or withdrawal; never resume the
   source as part of this procedure.

   ```text
   telex watcher resume source-watch-alerts
   telex watcher health source-watch-alerts
   telex watcher attempts source-watch-alerts --limit 3
   ```

   Require a fresh `stateCommitted: true` attempt at that revision
   matching `lastSuccessAt`. At the next event verify the receipt and inbox.

**If the destination lacks the command**, do not repoint the watch or
remove its last supporting bundle. Before switching, confirm that retaining
the approved executable with that owner is supported, or defer the switch.
If a monitoring gap is authorized instead, pause the observer before the
switch and record the gap. After rollback, recheck compatibility and fresh
commits before claiming coverage. Do not start a stopped owner for this
check. Before [named GC](operating.md#retain-and-remove-a-bundled-version),
repeat the inventory and confirm no inventoried command or working directory
still depends on the named version.

### Interrupted switch

Keep the private `.handoff` file beside the record. It records the two
versions, fingerprints, original registry identity, revision and prior
runtime ID, not credentials or detector state. Do not remove the lock or
marker to force a retry. With the original configuration and launch
environment, run the following before retrying, including after a drain
timeout or refusal that left a marker:

```text
telex watcher inspect
telex watcher recover
```

For a non-default installation use `telex watcher --record PATH recover`.
Recovery follows the existing selector. Before publication it verifies or
restarts the original owner if needed; after publication it completes the
verified record update and checks the successor. It never issues another
stop or switches versions. If another client started a previously idle
owner, recovery verifies it against the selected record, build, registry
and revision instead of stopping it. Only verified recovery clears the marker. If
recovery fails, retain both bundles, the original registry and any SQLite
journal, WAL and SHM files together. Offline verification may be blocked
by a concurrent owner or a database needing journal recovery. Resolve those
conditions with the operator rather than deleting evidence or substituting
an empty registry.

## Shutdown, rollback and existing installations

Stop exactly this registry owner with its recorded binary:

```powershell
& $watcher --registry $registry --json shutdown
if ($LASTEXITCODE -ne 0) { throw 'Shutdown unconfirmed; inspect the owner before retrying.' }
```

Wait for the recorded task/process to exit, then confirm `status` returns
`runtime-not-running`. Never kill a process by name or reuse an old PID without
checking identity. Shutdown detaches known senders; it does not retire watches,
erase pending receipts, stop the user's Telex daemon or tear down root attendance.
The root owns watch retirement; each receiving participant owns its attendance.

For a failed **new** installation, stop its exact owner, retain registry,
receipts and logs, and keep or remove only the new record and its companion tool
once no root uses them.
Do not delete history or reset detector state to obtain a green result.

For an **existing or older** installation, first inventory its selected/previous
Telex version, Watcher path/hash, registry, profile, senders, pending operations,
runtime identity and launch environment. If no record exists, those are operator
inputs; do not adopt the installation by guessing. Preserve its records and
registry. Initial bootstrap deliberately refuses an existing registry.

For a Windows x64 RC5 cutover with active external watches, follow
[Replace an active external Watcher](watcher-replacement.md). The procedure
keeps the old registry paused and uses a new managed installation.

For an independently provisioned candidate, create an explicit new record path, a retained candidate
Watcher (and its same-build Linux guard) and a new registry. Stop the old owner
only with explicit operator approval. Decide how permanent watch IDs and opaque
state move before registering on the candidate; never copy a live registry or discard unresolved sends. This
procedure does not infer a registry/state migration. A new empty registry does
not preserve an old watch's recurrence history.

At upgrade or rollback, retain Watcher and its Unix guard as one same-build set.
Bundled versions already provide separate immutable directories; source copies
must preserve that adjacency themselves. Never mix a new Watcher with an old
guard or replace a running member. Telex rollback selects an existing complete
bundle, or a valid legacy Telex-only version without inventing a Watcher.
Ordinary bundle-aware `gc` retains both old and new bundles even with `--force`.
For explicit named cleanup and the **pre-bundle/v0.3.0-rc.3 gc hazard**, follow the
[operating guide](operating.md#retain-and-remove-a-bundled-version).

For a **manual** cutover that preserves the existing registry, stop its exact owner
and preserve an owner-only compatible registry snapshot, the old executable(s),
installation record and logs before first candidate startup. Start the new binary
against that same registry only after the approved cutover; verify the retained
watch IDs, state/sequence marks, receipts and pending operation identities.
This build migrates Watcher registry metadata from 2 to **3**, independently of
Telex backend schema and detector schema v2. Earlier binaries refuse schema 3,
including marked backups and restored fenced registries. A binary swap alone is
not rollback. Restoring any older registry may lose post-snapshot detector state
and reuse event sequences: inspect post-backup sends and receiver dedupe history
before individually resuming watches. Use the
[backup/restore and recovery runbook](https://github.com/lossyrob/telex/blob/main/docs/watcher-runtime.md#backup-and-restore);
never remove version checks, copy a live SQLite main file without its journal
state, or silently start an empty replacement registry.

Telex upgrade/rollback stays on the existing binary surface, with approval and
backend backup where required. An older CLI may be the required invoker for a
legacy installation's upgrade; inspect its output and verify the final selected
binary afterwards. Never bypass manifest admission or ordered daemon replacement.
Rollback does **not** downgrade the backend schema: notably v0.1.2 cannot read a
schema-3 store. Retaining an old executable does not make its rollback safe.
The [operating guide](operating.md) documents those compatibility limits.

For an **external** installation after an approved selector change, retain the old record as evidence and create
a reviewed candidate record for the new exact executable; verification of the
old record must fail while its selector differs. Only after explicit cutover,
with the old owner stopped and its evidence preserved, may the operator move the
old default record and companion tool aside and create a new default. Bootstrap
never overwrites either file.

## Isolated validation

Any test or field proof uses unique absolute `TELEX_HOME`, `TELEX_DB`,
`TELEX_INSTALL_ROOT` and a temporary `LOCALAPPDATA`, and absolute branch binaries.
On Linux, also use the private short test-home setup in `CONTRIBUTING.md` for
management endpoint tests. Use a dedicated profile with an absolute fixture
database path. Do not touch the operator's installed binaries, daemon or real
directory permissions. Teardown stops only the owners created by the test and
removes only its named disposable paths. Local evidence supports, but does not
replace, Windows/Linux CI or real root-turn delivery evidence.
