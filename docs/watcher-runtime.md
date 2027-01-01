# Watcher v2 runtime and local administration

Watcher runs trusted local observational commands and sends their events to a
fixed Telex route. The detector owns provider policy and an opaque cursor.
Watcher owns scheduling, execution bounds, identities, and the transaction
between that cursor and durable Telex acceptance.

For an [operator-authorized managed installation](guide/src/guides/watcher-installation.md#reuse-or-start-a-managed-owner),
use [the Telex commands](guide/src/guides/watcher-installation.md#use-an-existing-installation-from-telex)
for ordinary watch management. `telex watcher register FILE` handles managed
startup. Alternatively run `telex-watcher ensure` from the recorded build. Use `ensure --record PATH`
for an explicit installation. The command reuses a healthy matching process
or starts one if authorized. Do not start a private copy per agent.

The Rust crate exposes `Runtime`, `RuntimeConfig`, and
`management::LocalManagement`. To start an externally managed per-user runtime:

```text
telex-watcher --registry <absolute-registry-path> --install-root <trusted-install-root> run
```

Omitting `run` preserves the original runtime-host invocation. In another
process, use the same `--registry` with the management commands below. Only
runtime startup requires `--install-root`; management never connects a sender.
Service installation and continuous supervision remain separate work.
For the Windows-first installation record, required authentication
features and launch/rollback procedure, start with
[Watcher installation and launch](guide/src/guides/watcher-installation.md).
The experimental v1 CLI adapter is retired; v1 example detectors and schemas
remain historical evidence and are not accepted by this runtime.

Windows x86_64 is the initial supported Watcher distribution. Linux is covered
by the automated SQLite/PostgreSQL tests described below, with the same-build
process guard; that evidence does not substitute for a clean-host production
soak. This runtime delivery requires process containment on every host that
runs detectors. Windows and Linux contain the whole detector process tree.
macOS contains the assigned process group of a trusted non-detaching detector
(see [macOS detector containment](#macos-detector-containment),
[#172](https://github.com/lossyrob/telex/issues/172)). Other hosts reject
detector execution. On macOS, the identity-verified `InstalledCurrent` Rust
client establishes send-only membership before detectors can launch. The same
SQLite/PostgreSQL lifecycle, recovery and health checks run on macOS, alongside
native containment conformance. Source builds require a matching
`watcher_process_guard` beside the runtime; the installation tool pins its
hash and verifies the pair. Release-archive packaging and distribution remain
separate from this source-build support.

Watcher checks exactly the required senders for each logical store through
`ApplicationClient::send_only_health`. This requires daemon IPC 1.8 with
`check_send_only_members_v1`. The authenticated check verifies the current
runtime, responsibility, process identity and live, attached leases without
reading unrelated backlog or retention counts. A missing capability or
failed proof leaves the group unready. If sender health reports
`unsupported-capability` with the IPC 1.8 requirement, use a matched daemon
and Watcher pair. Older status reports cannot prove the application
responsibility. Updating only the daemon leaves an older Watcher using
full status. The lease check at send time remains separate.

A sender-health `partial` error with empty membership means at least one
binding failed proof. It does not identify which address failed. No sender
in the group is ready, and Watcher automatically retries reconciliation
for the whole group. This is not a send outcome. Do not replay a send.

Use the daemon's default `TELEX_LIVENESS_WINDOW_SECS` of 15 seconds.
The daemon renews every 5 seconds. A window at or near 5 seconds leaves
little or no margin for a delayed renewal; zero makes even a just-renewed
lease stale. Watcher no longer requests store-wide counts, but another
caller's slow query can still hold the shared backend connection and delay
proof or renewal. Timeouts leave the entire sender group unready.

## Share a detector read across recipients

Use this only with a trusted detector that can read the same source for both
recipients without using either watch's identity or timestamps. Register
two files as usual, with different watch IDs and targets. Add this field to
each registration, omitting `eventKinds` on the one that wants every event:

```json
{
  "sharedObservation": {
    "sourceId": "project-42",
    "semantics": "change-feed-v1",
    "credentialScope": "project-reader",
    "visibilityScope": "project-members",
    "eventKinds": ["review"]
  }
}
```

These labels are assertions, **not credentials or access controls**. Use
different labels for different accounts, visibility or detector behavior.
Omit an uncertain scope to force separate reads. Omit `sharedObservation`
entirely for a detector that needs per-watch requests. Opted-in detectors
always receive the source ID, observation time as activation, and null
previous success. See the [compatibility and cursor rules](design/watcher.md#opt-in-shared-observations).

Compare `telex-watcher --json attempts ID` for both watches. The same
`observationId` with distinct attempt IDs identifies one read. A `review`
can produce two receipts. Other kinds advance the reviews-only cursor
without sending to it. Inspect `events ID` and `pending ID` separately for
each watch. Removing one watch does not stop the other's read.

## macOS detector containment

macOS has no ordinary-user primitive that contains a descendant after it
changes session or process group. Watcher therefore supports **trusted
non-detaching detectors** on macOS (ADR 0054, amended by ADR 0057): the
detector root and everything it starts must stay in the process group Watcher
assigns to the attempt. A detector that daemonizes, calls `setsid`, or moves
work to another group is nonconforming, and that work is outside the cleanup
guarantee.

Each detector process gets a private `watcher_process_guard` process, which must sit
beside the `telex-watcher` executable. The guard runs in its own session,
outside the detector group, and is controlled only through inherited private
handles. It also watches the runtime process itself through a kernel exit
notification, so runtime death ends the attempt even when another process
holds a copy of the runtime's control handle. It exits after writing the
attempt's receipt.

- **Admission.** Before launch, both the runtime and the guard require a
  native (not Rosetta-translated) arm64 or x86_64 process on a release kernel,
  and probe the nonreaping `waitid` and the process-group census on the actual
  waiting leader. A failed or indeterminate check refuses the attempt with the
  concrete reason. The OS version is never an admission input: there is no
  minimum, maximum or tested-version allowlist.
- **Launch gate.** The guard forks a trampoline that becomes the group leader
  and waits. The runtime durably records the identity (boot-session UUID,
  guard and leader PID and start time, PGID, nonce, receipt path) and only then
  sends the one-use release. If the guard or runtime is lost before release,
  the detector never runs.
- **Cleanup.** The guard never reaps the leader while it may still signal, so
  the PID and PGID cannot be reused under a signal. On exit, timeout,
  cancellation, an output limit or runtime death it kills the group and
  repeats until a fresh nonreaping wait plus a two-slot group census show only
  the leader. It then gives up signal authority, reaps the leader, and requires
  `kill(-PGID, 0)` to fail with `ESRCH` before it writes and syncs the receipt.
- **What Ended means.** The predicate above held. `proc_listpids` is a private
  Apple ABI, guarded by the launch probe and native conformance tests rather
  than a documented contract. ADR 0057 accepts one residual: a member caught
  in a brief fork, exec or exit transition could be invisible to both checks,
  leaving a stray copy of the trusted detector after Ended. No unrelated
  process can be signalled in that case.
- **Unproven.** Guard loss after release, a census or wait error, or a former
  group still visible after the reap leaves `orphan-containment-unproven`.
  Recovery clears it only from the exact identity-matched receipt or a changed
  boot-session UUID; a slow guard that finishes later is accepted on resume.
  Watcher never signals a recorded PID during recovery.
- **Escaped pipe holders.** If the assigned group has ended but something
  outside it still holds the detector's stdout or stderr, Watcher waits two
  seconds for end-of-file, then closes its end and fails the attempt as
  nonconforming. Containment for that attempt is still Ended; the escaped
  process is neither signalled nor claimed. Its later writes fail.
- **Known limitation: leaked pipe ends.** macOS has no atomic close-on-exec
  for pipes and sockets, so an unrelated program that the runtime starts at
  the same moment can inherit a copy of an attempt's pipe ends. If it holds
  the stdout or stderr write end, a conforming detector is reported as
  nonconforming after the two-second wait (containment is still Ended). If it
  holds the stdin write end, a detector that reads stdin to end-of-file waits
  until its timeout. Neither case changes which processes are signalled or
  what Ended means.

## Runtime failure diagnostics

If the host exits 1 with `runtime-failed`, inspect its stderr for the failing
stage and cause chain. This works even when startup fails before a runtime
record exists. Capture both streams when supervising the host: stdout retains
the ordinary human or JSON response; stderr carries the redacted diagnostic.
Its 4096-byte UTF-8 limit includes the final newline, and `[truncated]` marks an
omitted tail. Secret-named environment values are redacted at any length; other
environment values are redacted from 8 UTF-8 bytes onward. Fixed stage labels
are preserved. Credential-like text and connection strings are omitted; review
diagnostics before exporting them. See the
[exit-code reference](guide/src/reference/exit-codes.md#watcher-runtime-host).

## Detached user process

On Windows, a normal PowerShell launcher can start the ordinary runtime and
exit without supervising it:

```powershell
$binary = 'C:\path\to\telex-watcher.exe'
$registry = 'C:\private-watch\registry.sqlite'
$installRoot = 'C:\trusted-telex-install'
$runtime = Start-Process -FilePath $binary -PassThru -ArgumentList `
    "--registry `"$registry`" --install-root `"$installRoot`" run" `
    -RedirectStandardOutput 'C:\private-watch\runtime.stdout.log' `
    -RedirectStandardError 'C:\private-watch\runtime.stderr.log'
& $binary --registry $registry --json status
```

Create the private parent directory first and use an absolute trusted binary.
An initial endpoint race can report `runtime-not-running`; do not register
until a later status result reports the expected runtime ID and readiness.
Keep the returned PID and registry identity with the run record. Stop the
exact owner through `& $binary --registry $registry --json shutdown`; wait for
that PID to exit, then confirm status reports `runtime-not-running`.

This is not an installer, service, or restart supervisor. A field test must
also use unique absolute `TELEX_HOME`, `TELEX_DB`, and `TELEX_INSTALL_ROOT`
values, an isolated trusted installation, and absolute branch binaries. Do
not stop an existing operator daemon or alter real directory permissions.

## Local ownership and administration

`Runtime::open` acquires a process-lifetime OS lock on the physical registry file
before initializing the registry or connecting a sender. Path aliases and hard
links contend for the same lock. A second owner receives
`registry-already-owned`; it cannot mutate registrations or membership. Kernel
lock release does not depend on a reusable PID file.

On macOS 14 and later, ownership uses a nonblocking open-file-description (OFD)
write lock on one byte at offset `i64::MAX - 1` of that same registry file.
Darwin shares the advisory-lock namespace used by `flock` and SQLite's POSIX
record locks: a whole-file ownership `flock` would block SQLite through its
separate descriptor. The OFD byte is outside SQLite's lock range and does not
extend the file. Separate opens, aliases and hard links still contend; closing
unrelated metadata or SQLite descriptors does not release ownership. The last
close of the owning description, including process death, releases the lock.
Legacy whole-file `flock` owners and OFD owners exclude each other.

Only macOS lock conflicts (`EAGAIN`/`EACCES`) report `registry-already-owned`.
Other native lock errors, including `EINVAL`/`ENOTSUP` on an OS or filesystem
that rejects OFD locking, fail startup with the OS error preserved and no
fallback. macOS 13 and earlier are not claimed for this mechanism. Linux and
other Unix targets keep `flock`; Windows keeps its existing `LockFileEx` byte
lock. Registry startup support is separate from macOS detector containment.

The returned `LocalManagement` handle sends bounded in-process requests to that
owner. The host exposes those same typed operations over a versioned same-user
local endpoint, created after ownership acquisition. Unix uses an owner-only
Unix domain socket in a user-private directory. Windows uses a named pipe with
an owner-only current-token-user DACL and rejects remote clients. Physical file
identity makes canonical path aliases and hard links reach the same owner.

Ordinary management never opens SQLite, acquires registry ownership, or falls
back to offline mutation. `inspect` can briefly probe for a conflicting owner
lock as described below. Explicit `restore` is the sole offline maintenance
exception described below. Ordinary commands return `runtime-not-running` for
a missing registry, absent listener, or stale endpoint. This can also mean a
connection deadline expired; it does not authorize starting a replacement.
If an already-connected peer disappears during verification, the transport
reports `io`, not a missing listener. A lock conflict while probing an existing
registry is not an authorization failure, even on macOS where the lock call
can return `EACCES`.
Shutdown removes or invalidates the endpoint before
releasing the registry lock. Hosts embedding the library must retain the opaque
`Runtime::retain_registry_ownership()` guard until endpoint teardown completes.

The Unix socket is `~/.telex-watcher/<physical-identity-sha256>`, with a
validated owner-only `0700` directory and `0600` socket. Existing directory
permissions are validated, never repaired. Windows uses
`\\.\pipe\telex-watcher-v1-<user-sid-sha256>-<physical-identity-sha256>`.
Identity lookup is metadata-only: Unix device/inode or Windows volume/file ID
queried with `FILE_READ_ATTRIBUTES`, never registry data or an ownership lock.
Both peers are checked as the same OS user. Windows also protects the first
pipe instance against an already-bound endpoint.

Frames are a four-byte big-endian length and one JSON object. The wire version
is 1, with one request per connection. Requests contain `version`, the existing
serde-tagged management `command`, optional `expected_installation` and
optional presentation-only `filters`. Managed Telex requests carry the
verified record fingerprint. A different or external owner rejects the
request before admission, even if it acquired the registry after inspection.
This precondition is not a credential or a substitute for peer verification.
Filters use the CLI selector names in camelCase with boolean values; omitted
selectors default to false. They are accepted only for `show` and compatible
`list` commands: removed/unsupported selectors cannot broaden the typed list
command's inclusion flags. Unknown fields, nonboolean selectors, duplicate
members, and selectors on mutations are rejected before admission.

Responses contain `version` and `result`, an externally tagged `Ok`/`Err`.
`Ok` contains the versioned safe output envelope described below, including any
typed management refusal; `Err` contains a transport `code` and safe `message`.
The owner executes the unchanged `Command` through `LocalManagement`, then
applies the shared allowlist and accepted filters to its unchanged in-process
`Response` before serialization and the response cap. Raw state, parameter
values and argument values do not cross the response wire. Human and JSON
output consume that same projected envelope. For example, a paused-only list
with no matches exchanges these objects:

```json
{"version":1,"command":{"type":"list","value":{"includeRemoved":false,"includeUnsupported":false}},"filters":{"paused":true}}
{"version":1,"result":{"Ok":{"schemaVersion":1,"command":"list","ok":true,"result":{"type":"watches","value":[]}}}}
```

Managed Telex registration validates the supplied strict JSON before filling
omitted route defaults and issuing `registerOrMatch`. An exact effective
registration match returns the current watch and an audited `register-match`
without changing revision, lifecycle, state or scheduling. A different
registration or a tombstone retains `id-already-allocated`. Direct
`telex-watcher register` keeps its original create-only semantics.

Registration is an exact byte vector so the owner's strict parser, not the
transport, decides registration admission. Explicit-null state replacement
stays distinct from omission. Wire, output-envelope, and v2
detector/registration schema versions are independent.

Requests and responses are capped at 16 MiB; at most 16 clients are admitted
concurrently. Connect, read, write, owner-execution, and client-response
deadlines are respectively 2, 5, 5, 30, and 41 seconds. Oversize and slow
requests fail before admission. Accepted deep state and excluded raw values
cannot exhaust a response that fits after projection and filtering. A genuinely
oversize projected result reports `response-too-large`: inspect a fixed ID
with `show`/`status`, use list filters, or reduce the history `--limit`.
Matching results are never silently truncated. Inspect before retrying a
mutation. Once writing a command may have admitted it, missing or invalid
replies report `outcome-unknown`, never a safe-to-resend assertion.

`Command` covers owner inspection, registration, filtered list/show, pause/resume, update
with optional state replacement, reconciliation, finite query/send grants,
permanent-rejection closure, removal, and health/attempt/event/pending inspection.
This is local same-user administration, not remote administration. A host must
not expose it through Telex messages or accept remote executable registrations.

Every admitted mutation runs in the same SQLite transactions as scheduler and
recovery work. Refusals have a typed `Refusal`; results contain the current
registration revision, lifecycle, eligibility, and health. Updates cannot
change ID, backend profile, sender, or target. Pending operations refuse update,
pause, and resume, except an individual restore-review resume may re-enable
exact pending-operation reconciliation. `None` state replacement preserves the cursor;
`Some(Value::Null)` replaces it with JSON null.

The registry records successful and refused management operations. An update
during an attempt invalidates that attempt's captured revision; its result
cannot commit or stage an event. Removal cancels execution, retains pending
operations, and permanently reserves the ID.
Reconciliation audit rows retain the same prior/resulting revisions and
old/new committed-state hashes returned to the caller, including whether the
state changed.

## Commands and output

Commands accept `--registry PATH` or `TELEX_WATCHER_REGISTRY` and `--json`.
`ensure` takes its registry and install root from the record and rejects
conflicting overrides.
Human output and JSON use the same safe typed projection. Management commands
require a running owner; `run` (or no command) starts that owner.

| Command | Purpose |
| --- | --- |
| `ensure [--record PATH]` | Reuse or start the authorized managed owner. On success `result.value` contains `started`, `registry` and the ready `owner` snapshot. |
| `inspect [--install-root ROOT]` | Check owner identity, readiness and active watch IDs without refreshing persisted health. Optionally compare the selected bundle. |
| `register FILE` | Validate one v2 registration and capture the current absolute directory when omitted. |
| `list [FILTERS]`, `show ID [FILTERS]` | Inspect effective policy, revision, lifecycle, sequence high-water marks, pending identity, recurrence, and attempt summary. |
| `pause ID`, `resume ID` | Pause execution or explicitly resume a corrected watch. Pending operations refuse both except an individual restore-review resume. |
| `update ID FILE [--state-file FILE]` | Replace mutable registration policy; preserve committed state unless a state file is supplied. |
| `reconcile-now ID` | Record the result of an exact receipt query, including on a removed tombstone. This can commit state and resume an eligible watch; it is not a preview. |
| `grant-reconciliation ID --attempts N --seconds N` | Grant finite query-only recovery for `receipt-outcome-unresolved`. |
| `grant-send-retry ID --attempts N --seconds N` | Grant finite exact-send retry only after the required authoritative proof. |
| `close-not-accepted ID` | Close a definitively permanent pre-acceptance rejection without advancing state. |
| `remove ID` | Stop future execution and retain the ID, tombstone, and unresolved evidence. |
| `status [ID]`, `health [ID]` | Inspect runtime readiness/heartbeat/staleness or per-watch health. |
| `detect-failures ID` | Run the [opt-in alert detector](#opt-in-to-failure-alerts-for-one-watch) on v2 stdin, not a management command. |
| `attempts ID [--limit N]`, `events ID [--limit N]` | Inspect retained attempts and operation/receipt evidence. |
| `pending ID` | Inspect the exact staged operation and its independent query/send budgets. |
| `receipt-evidence OPERATION_ID [--limit N]` | Inspect typed receipt observations. |
| `removed-evidence ID [--limit N]` | Inspect retained operation evidence for a removed watch. |
| `compact` | Run one audited, bounded version-1 diagnostic-history batch through the owner. |
| `backup FILE` | Publish an owner-only, marked, consistent snapshot at a new absolute path. |
| `restore FILE` | Offline only: preserve the original, restore in place, fence each non-terminal watch. |
| `shutdown` (alias `stop`) | Gracefully stop the owner and detach its known senders. |

### Managed admission

Only an explicit `create -Managed` at operator bootstrap prepares a v2
installation. Clients hold shared Telex selector admission and serialize on
an owner-private `startup.lock` beside the record. The lock file stays in
place; never delete a lock to recover a failed client. Each client verifies
the installation again under admission before inspecting the owner. An
existing owner must match the installation fingerprint, executable, build,
registry ID, fresh heartbeat and reconciled revision. External processes
are never adopted or shut down.

Only `unowned` permits launch. The child receives the recorded environment
names plus OS launch variables, not the full invoking session environment.
It verifies the record again, retries a transient inspection lock for up to
500 ms, then checks file and registry identity and schema under exclusive
ownership without SQLite create permission. A client starts at most one
child. Its 60-second admission/readiness deadline does not cancel or replace
an owner. If startup is uncertain, inspect the original installation.

### Upgrade admission

`telex watcher preflight --version TAG` checks an installed candidate against
the original installation and the required profiles of active, paused and
undelivered watches. `telex-watcher handoff-info` reports the build's protocol
and schema contract without accessing a registry. `handoff-status` reports
identity, revision, counts and required profile names, not detector state,
credentials or message bodies. Unlike ordinary inspection, offline handoff
status requires exclusive ownership; it never creates or migrates a file.

Compatibility alone does not authorize a Windows `rollback --offline-from`
with `--watcher-record`. The switching CLI requires a stopped owner, zero
pending sends (including removed watches) and zero in-flight attempts
before writing the handoff marker and rechecks before changing the selector.
Check these counts manually in both directions. RC9 is the first guarded
Windows RC. RC8 and earlier CLIs, including RC4, lack this protection.
For a switch across the IPC 1.7/1.8
boundary, use the verified, fixed versioned CLI directly in both directions:
as the target on entry and the source on backout. Selecting a fixed bundle
with an older CLI does not apply the guard.

After the first shared registration, even an updated or removed watch leaves
retained revisions. Managed preflight refuses a bundle without shared-read
support before stopping the owner. Choose a compatible build; do not remove
history or replace the registry to force a downgrade.

The internal handoff stop request is conditional on the exact managed
installation, registry ID and revision, runtime ID, build and current
readiness. With attempts in flight it reports `draining` instead of stopping.
New attempts pause for at most two seconds per request; the normal completion
path still persists state, receipts and recovery evidence. If the controller
disappears, scheduling resumes. Only an exact repeat with no in-flight
attempts can stop the owner. A lost reply is never a confirmed stop.

An existing owner reconciling sender membership gets a short retry window,
then `owner-reconciling` rather than a new launch. Check `health` before
retrying. This is distinct from a newly launched child that has not yet
confirmed readiness.

An unpinned managed bundle follows compatible Telex selector changes.
Watcher preflight and stop hold the per-record writer and **shared** selector
admission: the sender's Application Client also needs shared admission for
reconciliation and detach. An owner with temporary sender diagnostics gets
one 35-second window to report healthy under the same identity.
Telex reacquires exclusive admission and rechecks the predecessor selection
token, target file and manifest, record, and stopped registry before daemon
drain and selector publication. It releases that admission before starting a successor. A single private
handoff marker permits [explicit recovery](guide/src/guides/watcher-installation.md#interrupted-switch)
without a database copy. An unconfirmed stop aborts the switch. Do not
retry a stop by PID or bypass a schema refusal.

### Inspect before starting a process

```powershell
& $watcher --registry $registry --install-root $installRoot inspect
& $watcher --registry $registry --install-root $installRoot --json inspect
```

`inspect` never starts a process, opens SQLite, or writes a
health row. The same-user owner takes one snapshot under its registry lock.
`result.value.owner` includes the durable registry ID, runtime ID, PID, Watcher
package version and build, heartbeat, reconciliation revisions, diagnostics
and active watch IDs. Active is a lifecycle, not a delivery guarantee. Check
`health ID` for an individual watch. Manually launched owners are `external`:
use the existing endpoint and leave process control to the operator.

Check `result.value.state`, **not just the exit code**. Exit zero means the
inspection succeeded, even for `absent`, `unowned`, `degraded`, or `stale`.

| State | Evidence and next step |
| --- | --- |
| `healthy` | The owner is ready at the current revision. Use its management endpoint. |
| `degraded`, `stale` | The owner is not ready, or the status/heartbeat is not current. Check `health`, the clock and owner logs. |
| `absent` | The path was missing. Check the record before initializing anything. |
| `unowned` | There was no listener and the physical file had no conflicting owner lock at the instant of inspection. Verify the installation and follow its approved startup procedure. |
| `busy` | The management endpoint is busy. Retry shortly. |
| `incompatible` | The peer rejected `inspect` or sent an unsupported reply. Use its matching client. |
| `unreachable` | Ownership could not be determined, the lock was held without a listener, or the reply was lost. Retry inspection; do not start a replacement. |

Only after a missing listener does `inspect` open the existing file read-only,
verify its physical identity against the endpoint lookup, and try a nonblocking
shared lock in the owner's lock range. The handle closes immediately. The probe
neither reads registry contents nor validates the file as a registry. It does
not run after a timeout or lost reply. No observation reserves the file or
authorizes a start; a subsequent owner still needs exclusive admission.

`selected.state` describes the caller's `--install-root` or `TELEX_INSTALL_ROOT`:
`not-requested`, `unselected`, `telex-only`, `invalid`, or `verified`. Only a
verified bundle supplies a selected Watcher build for comparison. `buildMatches`
is null without both known builds. Matching build labels do not prove binary
identity or grant management authority. An invalid selection or transport
failure exits nonzero but preserves the other available evidence in `result`.

### Filters and bounds

Filters are `--active`, `--paused`, `--terminal`, `--removed`,
`--unsupported-v1`, and `--unresolved-tombstones`. Selectors form a union within
the explicitly included record kinds. Removed and unsupported kinds are
independently opt-in: combine `--removed --unsupported-v1` or use `--all` to
include removed v1 records.
`--include-removed` and `--include-unsupported` include those records without
restricting the other lifecycle states; `--all` includes everything. A fixed-ID
`show ID` with no filters discovers removed and unsupported records. An
unresolved tombstone is removed with a retained pending operation.

Grant attempts are 1 through 100 and grant duration is 1 through 86400 seconds.
History limits are 1 through 1000, default 20. Runtime concurrency is 1 through
16, default 4. Grants do not replace operation identity or implicitly resume
through a receipt, store, payload, or containment fence.

The update file is a complete v2 registration, not a partial patch. Immutable
ID, backend, sender, and target changes are refused by the owner. Omitted
`--state-file` preserves committed state even if `initialState` appears in the
registration file. A state file containing the JSON document `null` explicitly
commits null; duplicate members, invalid interoperable numbers/Unicode, and
oversize state are rejected.

For example, with an already-running owner:

```powershell
$watcher = 'C:\trusted-build\telex-watcher.exe'
$registry = 'C:\watcher-data\registry.sqlite'
& $watcher --registry $registry register .\registration.json
& $watcher --registry $registry --json show github-pr
& $watcher --registry $registry pause github-pr
Set-Content -Encoding ascii -NoNewline .\new-state.json 'null'
& $watcher --registry $registry update github-pr .\registration.json --state-file .\new-state.json
& $watcher --registry $registry resume github-pr
& $watcher --registry $registry status github-pr
& $watcher --registry $registry remove github-pr
& $watcher --registry $registry --json list --removed
& $watcher --registry $registry removed-evidence github-pr
```

JSON envelopes use `schemaVersion: 1`, `command`, `ok`, and, on a typed response,
`result: { "type": ..., "value": ... }`. A refusal/error adds `error.code` and
`error.message` and exits nonzero. For example, status without an owner returns:

```json
{"schemaVersion":1,"command":"status","ok":false,"error":{"code":"runtime-not-running","message":"no owning runtime is listening; start telex-watcher run first"}}
```

Mutation results contain the safe watch projection, typed refusal/recovery
evidence, and `audit` with action and prior/resulting registration revision.
For an admitted unsupported-v1 removal, `result.value.audit` is exactly this
shape (the retained revision may differ):

```json
{"action":"remove","priorRevision":1,"resultingRevision":1,"stateChanged":false,"stateHashStatus":"not-applicable","stateHashReason":"unsupported-registration-version"}
```

Neither hash key is present. The registry's existing audit payload additionally
retains its `revision` field; prior/resulting revision metadata is additive.

Default output omits opaque state and parameters, arbitrary command argument
values, arbitrary detector diagnostic text, event bodies/metadata, and credential-bearing
client details. Effective policy still shows the executable, argument count,
directory, cadence, timeout, attention/disposition, inherited environment
**names**, backend, and fixed sender/target. Receipt identity, axes, hashes,
budgets, and typed diagnostic categories remain inspectable. A timeout or lost
reply is not proof that an admitted mutation failed; inspect the watch and
pending/evidence commands before retrying.

### Detector failure causes

`attempts ID` exposes `stderrExcerpt` for each completed attempt whose stderr
was captured, including degraded, malformed-output, nonzero-exit and successful
results. It retains the last 4 KiB of redacted UTF-8, with a leading
`[truncated]` marker when cut. The 4096-byte bound includes that marker.
Redaction happens before tail selection, using values inherited through
token/PAT/key/secret/password/credential-like allowlist names. The 64 KiB
process-capture limit is unchanged. Review diagnostics before sharing them:
unconfigured credentials and arbitrary provider text cannot be reliably
identified.

`show ID` and `status ID` (also `health ID`) expose `latestFailure` with
`attemptId`, `diagnosticCategory`, and `stderrExcerpt`. For example:

```json
{"attemptId":"attempt-example","diagnosticCategory":"detector-degraded","stderrExcerpt":"member address or reason is invalid or exceeds 256 bytes"}
```

The summary remains associated with that failure after a newer attempt starts
or succeeds; current health and `diagnosticCategory` remain independent.
`latestFailure` is null until a failure summary is recorded. An unavailable
stderr capture is null; captured empty stderr is an empty string. Registry
startup atomically adds missing nullable JSON fields to existing v2 records.
This build also upgrades registry metadata from version 2 to **version 3**
without changing detector schema v2, identities, outcomes or opaque state.
The migration is forward-only: older Watcher binaries refuse the version-3
registry, including marked snapshots and restored fenced registries.
Historical attempts have null excerpts; the migration cannot recover discarded
stderr or reconstruct historical failure summaries.

### Opt in to failure alerts for one watch

A fresh owner heartbeat does not prove that a detector commits scans. To
notify an operator, register a **separate** v2 watch running the bundled
`telex-watcher --registry PATH detect-failures ID` detector. It asks the
same owner for `health ID`, not the source detector for an event. Only the
alert watch sends messages and records its own episode state. No watch is
enrolled by default.

For a [managed installation](guide/src/guides/watcher-installation.md), verify
`telex --json watcher inspect` reports the expected, selected owner. Check
`telex watcher show source-watch` and `telex watcher list` first. Adapt this
example: use the verified record's absolute `watcherExecutable` and
`watcherRegistry`, the existing source ID, a new permanent alert ID, and a
**different, attended** target on the record's backend. Check that the
recorded executable supports `detect-failures --help`. The target receives
the source ID, so use only non-sensitive IDs. Do not monitor the alert watch
itself, chain alert watches, or enable shared observation.

```json
{
  "schemaVersion": 2,
  "id": "source-watch-alerts",
  "command": [
    "C:\\trusted-bundle\\watcher\\telex-watcher.exe",
    "--registry", "C:\\watcher-data\\registry.sqlite",
    "detect-failures", "source-watch"
  ],
  "target": "project:example/operations",
  "attention": "interrupt",
  "intervalSeconds": 30,
  "timeoutSeconds": 15
}
```

Save as `alerts.json` in a stable, private working directory. From there run
`telex watcher register alerts.json`, then check `telex watcher health
source-watch-alerts` for a committed first scan. For an explicit record,
insert `--record PATH` after `watcher` on **every** Telex command. Managed
registration fills the sender and backend. To stop coverage, pause or remove
**only** `source-watch-alerts`.

Keep the full registration: switching bundles updates the installation
record, **not** `command[0]`. Follow the [command inventory and update
procedure](guide/src/guides/watcher-installation.md#maintain-versioned-detector-commands)
before and after each upgrade, rollback or RC leg. Inspect the selection,
check `detect-failures --help` on the new verified executable, then pause,
update and resume the authorized alert watch without replacing its state.
Require a fresh successful attempt on the new revision. If the destination
lacks the command (including RC7), retain the last supporting bundle; do
not blindly repoint the watch. Before `gc --remove-bundle TAG`, verify no
inventoried command or working directory references `versions/<tag>`.
Include paused and terminal watches. Exclude only historical removed
watches confirmed to have no pending work.

- The first sample with an active, eligible, degraded v2 source and **at
  least three consecutive failed attempts** emits `watcher.detector.failing`
  if the current category is `process-failure`, `detector-degraded`,
  `malformed-output`, `canonicalization-failed`, `output-limit` or `timeout`.
  The owner counter includes mixed failures; it is not a count of identical
  errors or elapsed intervals. Backoff and sampling delay notification.
  No age threshold applies; a streak that ends between samples may be missed.
- Repeated samples stay quiet, even if the count or category changes. A new
  `lastSuccessAt` with ready health and zero failures in the same activation
  sends one `watcher.detector.recovered` after an alert. A committed idle
  result counts even without an event. A retained `latestFailure`, absent
  events, pending delivery or a resume alone cannot trigger recovery.
  An operator pause clears the episode silently; removal or terminal completion
  ends observation silently. A later activation starts a separate episode.
  A runtime-blocked source (`paused` with `health: blocked`) degrades the
  alert watch without clearing its state or sending a detector-failure alert.
  Inspect the source's `blockedReason` before attempting recovery.
- Missing, invalid or unavailable health (including a five-second query
  timeout) degrades the **alert watch** without committing state or sending.
  No detector stderr, parameters, payload or credentials go into alerts.
  Inspect `telex watcher attempts source-watch --limit 3` locally for causes.

This covers detector failures, **not** an unavailable owner, stalled
scheduling, or a broken shared sender/backend. Both watches need the owner
and the managed route. The alert uses ordinary receipt-gated delivery: check
`telex watcher events source-watch-alerts` for durable acceptance and the
operator's inbox separately for receipt. Messages reflect the sampled state;
pausing the source does not recall an already staged alert.

## Persistent event transaction

The registry uses separate v2 watch, revision, attempt, operation, audit, and
runtime tables. Existing v1 watch IDs are isolated as
`unsupported-registration-version`; their state and historical tables remain
intact. A new v2 registration requires a new ID.

An admitted `remove` of an unsupported-v1 row retains its opaque state and
permanent identity/evidence without applying v2 state hashing. Its mutation
audit includes `stateChanged: false`, `stateHashStatus: "not-applicable"`, and
`stateHashReason: "unsupported-registration-version"`; `oldStateHash` and
`newStateHash` are absent, not null. No legacy digest or migration is implied.
Other unsupported-v1 mutations remain refused. V2 state hashing and removal
semantics are unchanged.

An event first becomes one atomic staged operation containing:

- permanent watch ID, monotonic sequence, event ID, and operation ID;
- captured registration, route, backend profile, and logical-store identity;
- the complete public-client send request and recovery handle;
- prior and proposed opaque state, canonical hashes, and recurrence hash;
- independent finite receipt-query and send budgets.

Watcher writes detector requests to stdin as ordinary valid JSON. The wire
bytes need not be RFC 8785/JCS-canonical: canonical formatting can turn an
admitted floating-point token into an out-of-range integral token. Strict
request validation, I-JSON/canonicalizability checks, schema and byte limits,
and the admitted numeric model still apply. RFC 8785 canonical bytes remain
authoritative for hashes and durable evidence; they are not the detector
request transport encoding.

The sequence is allocated only when staging commits. A send intent is persisted
before polling the client. Restart therefore queries an interrupted operation;
it never assumes that a staged event was unsent. Exact retry preserves the
request, operation ID, event ID, sequence, state, and client recovery handle.

Both automatic budgets start their five-minute windows at event preparation.
If `pending ID` shows `staged`, zero `sendBudget.used` and zero
`reconciliationBudget.used`, the deadline can expire before the first intent.
`send-retry-exhausted` in that case does not mean a send failed or a push was
lost. By contrast, `query-required` can mean a send was admitted but its outcome
is unknown. Check `health ID` and `inspect` for sender and owner readiness.
Zero attempts alone never authorize a retry grant. See
[recovery decisions](#recovery-decisions) before taking action.

Matching durable acceptance commits state, sequence, receipt evidence, and the
attempt together. Occupancy, push, consumption, and disposition remain separate
diagnostic axes. A local commit failure retains the pending operation for
receipt lookup after restart.

Authoritative `NotRecorded` and explicitly transient pre-acceptance rejection
permit bounded exact retry. Unknown history and `RetentionBoundaryCrossed`
permit queries only. Exhaustion, permanent rejection, identity conflict, and
store mismatch retain evidence and expose a typed blocked reason. A query-only
grant cannot authorize a send: late absence proof first changes the blocked
reason to `send-retry-exhausted`, after which a separate finite send grant is
required. Permanent rejection requires audited `CloseNotAccepted`; its sequence
is never reused.

Removed operations can still be reconciled. Closure updates the retained
tombstone and never resurrects the watch. Identical later events after a
successful commit receive new identities; recurrence metrics observe exact
rendered-content equality without suppressing events.

## Telex integration

Production uses the public Rust Application Client with explicit
`InstalledCurrent` authority. `ExactExecutable` is available through
`RuntimeConfig` for isolated development and tests. There is no PATH search,
CLI-output parser, raw daemon connection, or private fallback for Telex.

The registry persists one stable application responsibility. Each logical store
gets a fresh application runtime/session, shared by all of that store's sender
addresses and profile aliases. A separate Watcher process-incarnation ID binds
attempts and normalized message provenance. Store identity remains explicit in
membership, staged operations, receipts, and health.

Senders attach with `SendOnly`, process-bound liveness, explicit sender
selection, and bounded lifecycle calls. Partial attachment retains typed
cancellation and compensation evidence and keeps affected senders non-ready.
Startup, registry changes, periodic reconciliation, and membership loss drive
repair without force takeover. Graceful shutdown detaches known senders.

Use `senderReady` from `health ID` for the watch's sender. It requires a ready
profile, a matching bound logical store and a ready member for that sender.
In runtime `health`, `senders[].membership[].senderReady` is only the member
observation. It can remain true while the profile's `ready` is false.
Use `productionReady` for the runtime and `inspect` for the owner state.
The membership `degraded` flag is diagnostic, not a readiness check. Older
builds, including v0.4.0-rc.2, can set it after a successful reconciliation
even when the sender is ready.

### Daemon and backend outages

A Telex daemon exit, daemon replacement or backend connection termination does
not stop Watcher. The same runtime retains registry ownership, serves management
requests and advances its heartbeat. After observing the failure, `health`
reports the affected profile non-ready with client error or lifecycle evidence
and `productionReady` is false. Watches using that sender launch no new attempts
or sends while it is non-ready.

Membership reconciliation runs on the normal cycle (currently every 30 seconds),
on registration changes and after typed membership loss. Send-side bootstrap,
transport and capability failures also invalidate cached readiness immediately
and request reconciliation, preventing retries from spending the send budget
against a sender that is no longer ready. It retries the
supported Application Client, which reconnects to the backend and reattaches to
the daemon, starting the authorized installed daemon if needed. When that
sender becomes ready, eligible watches resume automatically. No Watcher restart,
resume command or replacement registration is required for a transient outage.

An already-running detector may finish during the outage. Event-producing state
still commits only after durable Telex acceptance. A send with an unknown
outcome retains its frozen operation identity for receipt reconciliation;
recovery does not duplicate delivery or commit unaccepted state. Independent
receipt, store, containment and exhausted-budget blockers remain in effect.

Membership checks, event preparation, sends and receipt lookups run outside
the registry owner's management loop. During routine refresh, inspection keeps
the last verified readiness for up to one client timeout (15 seconds). Startup,
a revision change or a sender failure has no grace period. New detector launches
and automatic recovery wait for the check across all stores. When a check for
the current revision finishes, Watcher runs one recovery pass before the next
periodic refresh, even if the next scheduler tick runs late. The pass respects
backoff and admits due operations only while recovery slots are free. Sends
also require a ready profile and sender. A pass does not guarantee every
operation a slot, extend deadlines or let an older revision certify a newer one.
Management and already-running detector completions can still proceed.
Local registry I/O, including lock contention, can still delay management.

Preparation counts against detector concurrency. Recovery has a separate pool
of the same size and allows one request per watch. `reconcile-now` can return
`recovery-unavailable` if that watch is busy, the pool is full or the owner
is draining work. A concurrent
grant or closure for a busy watch also returns `recovery-unavailable`. Inspect
`pending` and `events` before retrying. Removal stops new sends but cannot
recall an admitted one. Pause and update can return `pending-operation` while a
send runs. Shutdown cancels preparation and collects admitted receipts before
detach. Managed handoff drains checks and staged sends before stopping.

Registry, ownership, management-transport, heartbeat and attempt-task failures
can end the runtime; daemon and backend availability errors cannot. An
unplanned `runtime-failed` exit retains the
[stderr stage and cause chain](#runtime-failure-diagnostics).

Watcher never receives, acknowledges, or dispositions inbound messages. An
actionable backlog on a sender address degrades runtime health and sets
`productionReady` to false.

Readiness requires membership reconciliation for the current registry revision
and verified bindings for every required sender. Health exposes
`reconciledRegistryRevision` and each profile's `requiredSenders`; startup and a
new registration remain non-ready until their membership is checked. An empty
sender snapshot is not evidence that a newly registered watch is ready.

The watch retains its original logical store and the last observed store
separately. A mismatched observation cannot demote a terminal watch or erase a
containment or pending-receipt blocker. After the original store is verified, a
non-pending store-mismatch block becomes eligible for explicit resume; it does
not resume automatically. Every remaining fence must still be cleared. If a
profile was corrected, restart the runtime to select its corrected client.

## Execution and evidence

Global detector concurrency is configurable from 1 to 16. Each watch is
single-flight. Deterministic jitter, capped exponential failure backoff, and
coalesced due ticks bound execution; restart schedules at most one due attempt
instead of replaying missed intervals. Runtime heartbeat advances independently
of detector execution.

Detector argv executes directly with its captured absolute working directory.
Only the documented platform baseline and explicitly allowlisted inherited
environment variables are available. Environment values are not stored in
registration or detector requests. These are accident bounds for trusted
same-user code, not a sandbox.

Stdout is one v2 JSON result, capped at 256 KiB; stderr is capped at 64 KiB.
Opaque state and parameters are each capped at 256 KiB. UTF-8 byte caps and
recursive I-JSON validation supplement JSON Schema string constraints. Hashes
use RFC 8785 canonical JSON and `sha256:<lowercase-hex>`.

The versioned machine projections are
[event metadata v2](design/schemas/watcher-event-metadata-v2.schema.json) and
[runtime/watch health v2](design/schemas/watcher-health-v2.schema.json).
Detailed local evidence retains typed public-client results, not private daemon
frames. Opaque detector state never appears in normalized Telex metadata.

### Capacity and compaction

The documented operating target is **100 registered watches at concurrency 4**,
not an unlimited or real-time scheduling promise. Global concurrency remains
1-16; watches are single-flight. Slow detectors coalesce due ticks rather than
queueing one execution per missed interval. Heartbeat and local management
remain observable while detectors run.

Automatic version-1 compaction checks once per minute, draining a full batch
again after one second while backlog remains. It keeps the newest
100 completed attempts per watch, plus pinned last/running/latest-failure
attempts and every attempt referenced by an unresolved operation. Historical
runtime records keep the newest 10 eligible non-running records; a retained
attempt's containment reference pins its runtime. Running runtime records are
never pruned. These exceptions can exceed the nominal history counts.

One transaction deletes at most **256 total attempt/runtime rows**. SQLite's
progress handler checks a two-second work deadline every 1000 VM instructions;
interruption rolls back the batch. Automatic maintenance exposes
`maintenance-deferred` in runtime health and backs off for one minute without
stopping heartbeat, management or scheduling; manual `compact` reports
`compaction-budget-exceeded`. Other registry errors remain fatal. Selection uses
per-watch indexed seeks and rotates between watches instead of rescanning all
completed history. This is a cooperative SQL-work bound, not a
hard wall-clock latency guarantee: filesystem synchronization, contention and
the registry's five-second SQLite busy timeout can add time while the owner
holds its registry mutex. No unbounded drain holds the lock. `compact` runs
one batch and audits even a no-op; automatic no-ops do not grow the audit spine.

Each deleted attempt contributes transactionally to per-watch outcome/category
and byte counters. Runtime counters are global. `health`/`status` expose
`retention.compaction` with policy version, bounds and cumulative counters.
`events` marks retained operation references with `attemptCompacted: true`
when their diagnostic attempt was deliberately removed, not missing or failed.
Compaction does not change registration revision, lifecycle, eligibility,
health, detector state, sequence marks, or receipt binding.

All watches/tombstones, registration revisions, operations in every status,
receipt observations and management audits remain permanent. Their hashes,
dedupe identities, recurrence summary and unresolved payloads are retained.
Consequently the proof spine grows with accepted events and management activity.
This policy bounds disposable history, **not total registry size indefinitely**.

In `telex --json watcher health` or `status` without a watch ID, check
`result.value.retention.warning`, not `diagnostics` or the `inspect` state.
It becomes true when `rows` reaches `warningRows` (default **100,000**) or
`bytes` reaches `warningBytes` (default **256 MiB**). This is a capacity
advisory, not an admission limit or a reason to set `productionReady` false.
Older runtimes can also report `retention-warning` in `diagnostics`.
`maintenance-deferred` still blocks readiness even during a capacity warning.

`retention.bytes` counts live serialized JSON, not disk usage. It excludes
SQLite page overhead, indexes, free pages and sidecars.
Only scheduler ticks can reuse non-runtime row and byte totals, and only
while SQLite reports no changes other than the owner's single-row runtime
saves. Each tick still counts runtime JSON before saving health and reads
current compaction statistics. Requests and heartbeats always scan afresh.

`compact` deletes only eligible history. It cannot remove permanent evidence
or guarantee a smaller file or a cleared warning. An operator-approved
offline SQLite `VACUUM` can reclaim free pages, but it does not reduce the
retained rows or JSON bytes. Stop the owner, retain a verified backup and
allow enough spare disk before that separate maintenance.

For sizing, a local **Windows x86_64 / SQLite** hardening run of implementation
`db56467f` with this change's review corrections measured the following
workload-qualified deltas. These are serialized logical JSON bytes, not disk
allocation or a stable per-watch/event tariff:

| Workload | Retained rows | Retained bytes | Measured delta |
| --- | --- | --- | --- |
| 100 registrations, 101 detector executions, concurrency four, including one coalesced follow-up | 1 -> 502 | 609 -> 355873 | 355264 / 100 = **3552.64 bytes/new watch**, including completed detector history |
| One staged event recovered after runtime death | 6 -> 16 | 5639 -> 14426 | **8787 bytes/committed event**, including this restart's runtime, audit and receipt evidence |

Paths, backend routes, payloads, detector history and restart frequency change
these costs. Permanent proof growth remains unbounded by this measurement.
The CI step **Record Watcher capacity and recovery sizing evidence** emits the
same measurements on Windows and Linux with its checkout identity. Reproduce
after building the branch binaries with
`cargo test -p telex-watcher --all-features --lib sqlite_watcher_runtime_hardening -- --test-threads=1 --nocapture`.
Credentialed PostgreSQL runs exercise the same battery; the table is not a
PostgreSQL storage or clean-host-soak measurement.

### Backup and restore

With the owner running, publish to a **new absolute path in a private directory**:

```powershell
& $watcher --registry $registry --json backup 'C:\private-watch\snapshot.sqlite'
```

The owner serializes the native SQLite snapshot with registry work and audits
the request, including refusals. Copy, private-image vacuum, integrity checks
and filesystem synchronization hold the registry mutex: "live" means the owner
need not stop, not uninterrupted heartbeat or scheduling latency during a large
backup. An execution timeout is outcome-unknown; inspect the destination before
retrying. Its metadata records source physical identity, responsibility,
host, schema/revision, per-watch sequence/pending marks and backend/store
bindings. The temporary file is owner-only before any bytes are written.
Publication is no-replace (Windows `MoveFileExW` with write-through and without
replace; Unix hard link with no overwrite fallback). Unsupported publication
fails closed with `backup-publication-failed`. Existing destinations and
sidecars are refused. The destination is closed in DELETE journal mode with
no journal/WAL/SHM, synced, and integrity-checked at its published path.
Backups contain sensitive state, routes, parameters and frozen payloads even
though ordinary management output omits them.

A snapshot is marked **backup**, distinct from a live registry. Startup refuses
it with `backup-restore-required`, so a copied snapshot cannot become a second
owner. Do not copy/rename it into place or run two physical registry copies.
The physical ownership lock remains the one-live-copy authority.

For an approved recovery, stop the original runtime, wait for its exact process
to exit and retain logs/containment evidence. Keep the original file at its
original path. Then:

```powershell
& $watcher --registry $registry --json restore 'C:\private-watch\snapshot.sqlite'
```

Restore locks both original and snapshot. Schema, source physical identity,
responsibility, host, backend/store route or SQLite page-size mismatch fails
closed with a typed `restore-*-mismatch` code. Before any original write, it
durably publishes an owner-only, marked, integrity-checked
`registry.sqlite.pre-restore-<uuid>` snapshot. This evidence preserves the
original's **logical content**, not its free pages. Do not delete it to make a
failed restore appear successful.

The fenced image replaces the original's logical contents in **one SQLite
destination write transaction**, under both locks through commit. The original
physical file/lock never moves; there is no missing-path window or displaced
WAL/SHM. A process death before commit leaves the original unchanged, and the
command can be rerun. A death after commit leaves the complete fenced image.
A crash can leave an owner-only `.watcher-restore-<uuid>.tmp` image beside the
original. After confirming the restore process has exited, remove that restore's
temporary image and any of its SQLite sidecars; retain the
`.pre-restore-<uuid>` evidence. **Never start a runtime against a temporary
image.** Preparation can already have marked it restored, so startup may accept
it with its watches fenced. Only the original path is the designated live copy.

The startup-refusing backup mark is converted to **restored** in that same
transaction. Separately, every active/paused watch becomes paused/blocked with
`restoreReviewRequired: true` and `restored-backup-review` (or its existing
stronger blocker). The runtime can start, but no restored watch resumes
automatically. Pending operations become query-required. Inspect each watch,
resolve stronger receipt/store/containment blockers, then explicitly
`resume ID` individually. That command alone clears its review fence; granting
budgets, reconciling receipts, updating policy or restarting does not.

`sourceMatchesSnapshot: true` means the stopped original's conservative
logical-content digest matches the captured snapshot. Only **unchanged** is
evidence of currency; audit/diagnostic changes can report changed even when
event state did not. No-loss/no-duplicate continuation is claimed only for a
provably current snapshot and exact pending-operation reconciliation. A stale
snapshot can roll back detector state and sequence high-water after later sends,
causing repeated emissions or recipient `(watchId,eventSequence)` dedupe loss.
Before resuming a stale restore, review post-backup sends and receiver history;
automatic sequence advancement or inferred lossless rollback is not provided.
Registrations and removals also rewind: post-snapshot watches disappear, while
watches removed after the snapshot can return paused. Original evidence retains
those later records. Captured finite recovery budgets/deadlines are not renewed;
expired budgets still need the ordinary proof-gated management grants.

### Recovery decisions

Start with read-only `show ID`, `attempts ID`, `pending ID` and
`receipt-evidence OPERATION_ID`. Retain the exact runtime, watch and operation
IDs. Use the latest evidence for that operation; do not repeat a conclusive
query. After `outcome-unknown` or `recovery-unavailable`, inspect `pending`,
`events` and receipt evidence again before deciding whether to act.

For `send-retry-exhausted`, first check whether the latest retained evidence
already proves authoritative absence or transient pre-acceptance rejection.
If so, a finite send grant needs no new query. Without retry proof,
`grant-send-retry` is refused with `wrong-recovery-proof`;
`close-not-accepted` requires permanent rejection.

If the operation is still `staged` with no proof, only an authorized
`reconcile-now ID` can establish the outcome before a send grant.
**This is a mutation.** Matching acceptance can commit the frozen state and
resume the watch. An authoritative `not-recorded` result leaves it paused at
`send-retry-exhausted` and permits a separate finite send grant.

| Observation | Supported response |
| --- | --- |
| Runtime died idle or mid-detector | Restart the same registry. In-flight work becomes interrupted; containment must be proven ended before another launch. No missed-cadence replay. |
| Staged send or local acceptance commit interrupted | Inspect the exact operation and let automatic receipt recovery proceed if active. Never re-register or invent an operation ID. |
| `receipt-outcome-unresolved` | Inspect retained evidence; grant finite query-only attempts if appropriate. Unknown/expired client history is not absence. |
| `send-retry-exhausted` | Require authoritative retry proof before a finite `grant-send-retry`; never grant around identity/store uncertainty. |
| Permanent rejection | Correct the external cause, audit `close-not-accepted`, then resume. The allocated sequence stays reserved. |
| `orphan-containment-unproven` or store mismatch | Verify exact containment identity or restore the original logical store; do not kill a reused PID or switch backend identities. |
| Restored review fence | Review snapshot currency, post-backup sends and every remaining blocker; individually resume. No automatic lossless stale rollback claim. |
| Degraded/malformed/nonzero/timeout/output cap | Inspect bounded `stderrExcerpt` and `latestFailure`; correct the trusted detector/environment without resetting cursor or history. |

Replacing an executable is **not** registry rollback after forward-only
migration. Preserve old binaries and a compatible pre-upgrade registry backup
together; any restoration of older state has the stale-snapshot hazards above.
Do not make an older binary read schema 3 by editing its version number.

## Validation boundary

The hardening hazard map supplements, rather than replaces, existing coverage:

| Hazard | Evidence surface |
| --- | --- |
| Real process death idle, mid-attempt, staged send; interrupted closure and exact-op replay | `runtime_hardening_tests`, on SQLite and PostgreSQL routes |
| Malformed/nonzero/hanging/oversize detector; single-flight and 100 watches/concurrency 4 | `runtime_hardening_tests` and existing `process_v2` containment/cap tests |
| Compaction bounds, aggregate counters, pinned failure/pending/running records and compacted references | `registry_v2::tests::maintenance_*` |
| Marked snapshot refusal, stale/current fences, preserved logical evidence and process death at every restore boundary including mid-copy | `registry_v2::tests::maintenance_*` |
| Current snapshot with accepted-but-uncommitted and authoritative-not-recorded operations, exact receipt identity after restore | Existing SQLite/PostgreSQL runtime matrices, `backup_restore_battery` |
| CI Windows x86_64 archive contents, genuine #222 source-built forward upgrade, and old binary refusal of marked/fenced schema-3 files | `watcher-archive.yml`, `tests/watcher_release_archive.py` |

The archive proof is a CI artifact check, not a published release or a 24-hour
clean-host soak. That release gate remains separate.

`registry_v2::tests` injects acceptance, commit failure, restart, authoritative
absence, transient/permanent rejection, retention uncertainty, identity/store
conflict, late outcomes, grants, removal, and containment uncertainty.
`sqlite_watcher_runtime_matrix` and `postgres_watcher_runtime_matrix` exercise
the same transactions through the public client against isolated real stores.
`TELEX_PG_REQUIRE=1` makes missing PostgreSQL configuration a failure.

`runtime_resilience_tests` runs the real runtime actor with isolated daemon
processes. Its `*_sender_outage` cases finish an in-flight detector after the
sender becomes non-ready; the `*_backend_resilience` cases finish before that
observation to exercise a send interrupted by the outage. A barrier-controlled
detector produces accepted events before and after each fault.

The interrupted-daemon case also holds the real send after readiness admission
until the daemon fault is installed. It requires a staged operation with exactly
one spent send, a typed bootstrap admission failure and same-handle `NotRecorded`
evidence. Recovery must accept that exact operation and deliver it once. This
send barrier is compiled only into platform unit tests; production scheduling
and membership timing are unchanged.

The tests withhold only the disposable installation's selector to hold a daemon
outage, and use a private loopback TCP boundary to terminate and withhold only
the PostgreSQL connections belonging to that test. They assert non-ready/error
then ready health, unchanged runtime identity, advancing heartbeat, paused
launches across multiple cadences, unchanged unaccepted state, automatic
recovery and one durable message per accepted operation. A ten-second non-ready
window exceeds the ordinary three-attempt send backoff window and must not spend
any send-retry attempts. The PostgreSQL cases run in both Windows and Linux live
CI jobs; missing required backend configuration fails closed.

The same SQLite and credentialed-Postgres runtime matrices also invoke the
actual CLI against the live owner's local endpoint. They cover immutable
updates, pending pause/update/resume refusals, finite query/send grants,
retention uncertainty, permanent-rejection closure, removed reconciliation,
tombstone reuse, unsupported-v1 removal, and exact safe JSON audit output.
`tests/cli_v2.rs` covers parsing, ordinary process-host lifecycle, explicit-null
replacement, filtering, safe projections, and typed failures.

Transport tests cover same-user success, physical path aliases/hard links,
stale/missing endpoints, first-instance collision, malformed/oversize/slow
clients, concurrency, dropped-caller admission, bounded replies, and cleanup.
Windows tests inspect the protected DACL and verify it grants only the exact
current token-user SID. For an additional alternate-user local check, use an
already-existing different OS account to run the same absolute binary with
the owner's absolute `--registry` and `--json status`; it must refuse access
and must not expose registration or health data. Do not create users, grant
access, or alter existing directory permissions for this check. The automated
suite does not claim an actual second-user logon when no such account is
available.

Before running a library-only runtime matrix, build the branch's Telex,
detector fixture, and guardian binaries with
`cargo build -p telex -p telex-watcher --all-features --bins`. `cargo test --lib`
does not build those executable targets itself.

The first practical detector is under
`telex-watcher/field-validation/github-pr`. It is an observe-only, fixture-first
GitHub PR detector, separate from the optional example pack. Its README states
the exact review/comment/check coverage and exclusions.

Daemon and destructive process proofs use unique absolute `TELEX_HOME`,
`TELEX_DB`, and `TELEX_INSTALL_ROOT`, plus absolute branch binaries. No proof
targets an installed user daemon or changes permissions on existing user
directories.
