# Copilot push delivery

GitHub Copilot CLI and Copilot App can receive messages as **turns** through a live
Telex bridge, without running or re-arming a waiter. App's `install_extension`
can install and load a session bridge before first bind, without restarting.
On hosts with startup extension discovery, first-time App setup can load the
bridge after provisioning and a session restart, even without a live reload tool.
Verify liveness before
treating push as attended; the existing Telex-owned pull fallback remains available.
The full, version-matched Copilot workflow is printed by the installed binary:

```sh
telex copilot skill
```

That command is the source of truth for the Copilot path. This guide is the
operator's overview.

For a root coordinating local sessions, [group stall detection](copilot-stalls.md)
adds an opt-in Watcher watch, planned-wait membership and a confirm-then-ring
response when progress stops.

## Choose delivery by host capability

- **Already-loaded, live bridge:** keep push, including in Copilot App.
- **Supported live bridge loader available:** provision and load the bridge below.
  On Copilot CLI only, enable Copilot Extensions under `/experimental` if needed
  to expose `extensions_reload`.
- **App `install_extension` available:** use the [session installer](#app-session-installer)
  before provisioning. It downloads the bridge and reloads extensions, but refuses
  an existing extension name.
- **App startup discovery without a live loader:** provision the bridge, restart
  the App session, then run `copilot resume` and verify liveness as described below.
- **Restart is unacceptable or liveness does not verify:** use
  [pull fallback](#fallback). Neither an absent `extensions_reload` tool nor
  CLI-only `/experimental` is an App requirement.

Bridge files and push registration do not prove the bridge loaded. A restart is
not proof by itself. Check bridge liveness and actual delivery separately; a
plain conversation clear is not an established first-time App loader.

## Install the plugin

Pin the marketplace to your installed release (for example, stable
v0.3.2). Without a pin, `main` may supply a prerelease plugin.

```sh
copilot plugin marketplace add lossyrob/telex#v0.3.2
copilot plugin install telex@telex
```

**Existing installations:** `telex@telex` keeps its prompt recovery, session
start/end, turn guard and drain hooks, even on unpinned marketplace updates.
The [RC2 Windows opt-out](operating.md#windows-trial-hook-opt-out) still works.
Stay on this plugin with v0.3.2 or RC2. A binary upgrade alone changes
neither cached hooks nor a provisioned bridge.

**Hook-free push:** only after upgrading the binary, daemon and session
bridge to a release with authenticated host anchoring and idle retry, select
that release's marketplace (`lossyrob/telex#v0.4.0-rc.5`
for Windows x64) and switch explicitly. Refresh authorized bridges
using the matching binary and reload the extension. Check for the new entry
before removing the old one. Never enable both: they provide the same skill.

```sh
copilot plugin marketplace update telex
copilot plugin marketplace browse telex
copilot plugin uninstall telex@telex
copilot plugin install telex-skill-only@telex
copilot plugin list
```

Fully restart Copilot to clear cached hooks. Verify each original address
and keep the Windows `watch-bridge` running. To restore hooks, reverse the
plugin switch and restart. On Desktop or CLI with pull or mixed bindings,
keep `telex@telex` for automatic guard prompts; otherwise re-arm each pull
waiter manually before ending a turn. Push never covers a second address.
Hook behavior below assumes `telex@telex` with hooks enabled.

**Push:** the authenticated bridge reports its host to the daemon during
reconciliation of finalized bindings. Host exit releases anchored attendance;
turn completion and extension reload do not end the session. Detach explicitly
to withdraw intent. Verify setup before leaving it unattended: a pending intent
or an older bridge without a host anchor cannot guarantee exit cleanup.
After deferring a non-interrupt push, the Windows bridge uses the installed
launcher at root `assistant.idle` (or full `session.idle`) to request a fresh
daemon sweep, not at `assistant.turn_end` which may precede continuation.
When attached background work prevents full idle, one push can wake the
idle foreground directly. Concurrent messages wait for the next idle boundary.
This never starts a daemon. Missing launchers, failed verification or
`TELEX_COPILOT_DRAIN=off` leave the 30-second daemon retry as the backstop.
Linux and macOS may also wait for that retry even with hooks enabled:
`agentStop` can run before root idle, and the bridge's idle notification
is Windows-only.

On Windows, bridge startup can finalize an armed first attach or record a
warm successor after proving the old process exited and the original daemon
and lease still match. An active watch owns its own rotations. On POSIX,
check `telex --backend <name> --address <addr> --json status` for `station_intents`
after loading or replacing a bridge. If pending or stale and still authorized,
repeat `telex --backend <name> --address <addr> copilot attach --copilot-bridge`
with the original options and verify again. Do not reattach after a handoff or stop.

## App session installer

When `install_extension` is available, install **before** the first
`copilot attach --copilot-bridge` or `copilot resume`. `telex copilot skill`
prints pinned tool arguments for a full Git build id:

```json
{
  "url": "https://github.com/lossyrob/telex/tree/<version.build_id>/copilot/bridge",
  "scope": "session",
  "name": "telex-bridge"
}
```

Replace `<version.build_id>` with the full commit from `telex --json version`.
Verify that this published commit matches the bridge embedded in the binary,
including any local source changes; the build identifier is diagnostic, not
provenance. Never use floating `main` or a guessed tag. If matching source is
unavailable or the build id is unknown, use supported reload or startup discovery.
Discover the tool schema before calling it. Use `scope: "session"` explicitly
(the default is user-wide) and `name: "telex-bridge"` exactly.

The installer downloads files and reloads extensions. After it succeeds, run
`copilot attach --copilot-bridge`, then the liveness checks below. A macOS App
1.1.35 experiment verified installer-first loading in a fresh child session and
an acknowledged pushed-message round trip over local SQLite with no pull waiters.
That observation does not establish support in every App build or on every OS;
an installer success response alone is not delivery proof.

**Existing extension:** installation refuses an existing `telex-bridge` name,
including files just provisioned by attach. Keep an already-loaded, live bridge;
otherwise prefer supported reload or startup discovery. Do not install a second
bridge under another name: both would target the same session socket.

If intentionally stopping all affected bindings, use `copilot detach` for each
address in this session, then install and reattach with the original backend and
options (including `--wake-on-cc`). Only the last detach removes bridge files.
Do not delete shared files or disrupt another binding to force installation.
These restrictions also apply to upgrades and recovery; this is not a
reload-only API.

### Refresh an existing session bridge

A CLI upgrade and `sessionStart` do not replace the bridge files. For an
authorized upgrade, first verify that the original session still owns the
binding and that refresh is wanted for all addresses sharing this bridge.
Stop if ownership is uncertain or the binding was stopped, detached or
transferred. Do not detach, reclaim the address or install another extension.

In the original session, run `telex --backend <name> --address <addr> copilot resume`
with the original description, scope, tags, occupant and `--wake-on-cc` if set.
For implicit SQLite omit `--backend`; preserve the original database overrides.
This writes the embedded modules, re-registers push and rescans unacknowledged
messages. It does **not** load the new code. Use a supported extension reload
or an agreed restart of the same session with startup discovery. Verify a new
bridge process, the live push member and lease on each store, and real delivery.
On rollback, pair the restored CLI with its matching plugin and repeat the
authorized bridge refresh with that version before relying on push.

**Test cold resume separately.** Check that the session's `extension.mjs`
matches the [installed build](#app-session-installer) before testing. After
setup, queue a distinct message while the recipient is unloaded, then let the
host resume the same session from disk. Require a separate pushed turn before
the first prompt, without another `copilot resume`, manual reload or reattach.
Delivery during setup is not evidence of [cold recovery](#compatibility).

#### Warm replacement before guard startup

Only if the new extension has already loaded in the **same running
recipient** and the old producer is gone: if guard startup refuses the
replaced producer before the authenticated banner, verify `copilot push-status`,
the same daemon, session, store, address, live lease and epoch, and unchanged
authorized intent. Confirm no other guard, withdrawal or transfer. With
authority to resume, that recipient may run `copilot resume` **once** with
all original options as above. Recheck live push, start one authorized
`watch-bridge` and verify the banner and delivery. **Do not reload again.**

Stop on missing proof or another refusal. A [cold startup refusal](#compatibility)
or a timeout **after** `Watching authenticated push bridge PID ...` is not
this case. For a timeout check daemon and member health; do not loop on resume.

### Keeping a Windows desktop push station attended

The desktop can retire an idle session while the Telex daemon and its queue
remain healthy. For a session expected to receive unattended push, first verify
`attended_push`, then start **one asynchronous task using the recipient session's
own PowerShell tool** (`mode: "async"`, `detach: true`, subject to host approval):

```powershell
telex --backend <profile> --address <station> copilot watch-bridge
```

During an [approved Windows RC cutover](operating.md#restore-desktop-attendance),
use the verified selected executable directly for this long-lived command
instead of holding its launcher open. Recheck the selected version on
every switch. Keep the ordinary launcher first on PATH for hooks.

The installed Copilot skill makes this part of ordinary Windows Desktop push
setup; users do not need to request it separately. Use the same binary and
profile/configuration as attach, including `TELEX_HOME`, `TELEX_CONFIG`,
`TELEX_RUN_DIR`, `TELEX_LIVENESS_WINDOW_SECS` and any database override.
The default has no time limit or renewal:
the original process watches the same authorized binding until it changes,
the watch cannot verify a replacement, or the watch is stopped. Only an explicitly
limited window uses `--for-secs` (1 to 86400 seconds). Wait for `Watching authenticated push bridge
PID ...`. This is a monitor for the existing producer, not a second receiver:
the App tracks the detached task while showing the conversation as idle. An
attached task (`detach: false`) also retains the session, but can show it as
busy. Both modes use the same command.

`attended_push` alone does not guarantee restart recovery. Before announcing
readiness, the watch authenticates the pipe, pins the producer and confirms the
original daemon member. It checks the backend's lease owner and epoch after
the probe and again after any recovery write, so a handoff cannot hide behind
the old daemon's next heartbeat. Missing or unavailable proof fails startup.
If another writer holds the recovery record lock, startup refuses to wait
and use an ownership check that may have gone stale.
It finalizes an armed `Pending` intent left by
cold attach even if no turn hook runs. If setup reloaded an already-running
bridge after attach, startup can refresh the producer only when the old process
is provably gone and the same daemon still owns the binding. Startup verifies
the matching `Live` record on disk. If it cannot, report the error and check
the original session, binding and configuration; do not automatically reattach.

While the producer runs, the watch checks the pinned
member and lease epoch in daemon memory every five seconds. Outside a
[verified planned switch](#planned-windows-daemon-switch-gated-preview), if the daemon demotes the receiver,
answers that the member is no longer current, has stopped (its pipe or capability
file is gone), or returns an unexpected response, the watch ends immediately. If
the daemon cannot confirm the member (a check times out after three seconds, the
pipe is busy or broken, or the daemon returns an error response), the watch keeps
retrying and ends with an error after 30 seconds without confirmation. It does not poll the remote mailbox
or reclaim the lease. This watch requires daemon IPC 1.6 or later with
`check_push_member_v1`; older daemons can still serve existing operations.
The initial attendance, durable lease and withdrawal checks reach the backend, so
each has a 30-second timeout to accommodate a remote PostgreSQL store. Set
`TELEX_WATCH_BRIDGE_PROOF_TIMEOUT_SECS` (1 to 600) for a slower backend; a slow
answer is waited out, but a missing member or anything other than registered,
`attended_push` coverage still refuses to arm. If
the local intent disappears, the watch checks the existing backend read-only
for the matching detach record, still ending on producer exit or the `--for-secs`
deadline while it waits. On PostgreSQL it uses one read-only transaction
against the selected schema; it never creates the schema or retries against
`public`. Missing or timed-out proof ends the task with
an error, not a successful detach. Explicit detach is authoritative. Never
automatically reattach or restart it after a stop. A daemon started elsewhere,
or a service started outside the recipient's host tool, does not provide this
attendance. Do not use a hidden shell launcher to bypass host approval. This
does not wake an already unloaded session. After an App restart, manually
resume the original conversation, verify its binding and live push, and re-arm
only if you still want it attended.

#### Planned Windows daemon switch (gated preview)

An unlimited guard started on a capable managed installation can keep its
original process and exclusive lock across one verified switch at a time.
This does **not** enable managed upgrades in a release or retrofit a running
older guard. Portable and `--for-secs` watches do not follow daemon changes.

The guard publishes a Windows readiness event only after it verifies its
binding. The controller can check that event across logon sessions of the
same user, using a private locator in the existing runtime directory. The
locator alone proves nothing: the guard, host and bridge must still be live
and the daemon instance, lease epoch and intent must match. An unanswered
check, suspension or bridge replacement withdraws readiness until verified
again. For the final drain check only, the same guard can prove continuity
while suspended for that exact unexpired plan. This does not count as
attendance or qualify a new switch. An unanswered poll alone proves
neither. Inaccessible evidence means ineligible; do not relax permissions.

`Managed switch ineligible` means this watch can verify only the same
daemon for the rest of its lifetime. The guard checks the recovery task at
startup and when revalidating a changed producer or supervisor, not on
every poll. The controller must check the task independently before a switch.
If inspection finds an externally disabled task or a temporary scheduler
outage, the supervisor exits or is replaced, or readiness publication fails,
the watch can continue only with the same verified child, host, live producer,
binding and lease. An explicit Telex stop or disable, conflicting registration
or changed image is not an eligibility-only failure. Report the refusal;
do not replace a running watch to regain eligibility without authorization.

`Bridge watch suspended` means the guard is still running but **attendance
is unverified**. Do not start another watch. The guard waits within the
original 90-second operation window for the same supervisor's first admitted
child, not just a daemon running the selected version. It rechecks the host,
live bridge, unchanged push intent, attended member, fresh next lease epoch
and absence of withdrawal before reporting `Bridge watch resumed ... on
successor daemon`. A retryable reconciliation, failed first delivery or
unanswered proof keeps the guard suspended, without extending the deadline.
An explicit rejection or identity mismatch ends it. The guard never
starts the daemon, reattaches, rewrites the intent or claims a lease to
complete the switch. If maintenance aborts before drain, only the original
daemon with its unchanged epoch can resume the watch (`on original daemon`).

Wait for every guard to confirm attendance before a compatible rollback:
the reverse switch needs its own proof. Stop, withdrawal, an unrelated
restart, an ambiguous handoff or expired proof ends continuity. On
`attendance_unverified`, `binding_changed` or any error, report the
gap and verify `copilot push-status` from the original recipient before
considering a newly authorized watch. A running guard alone does not prove
that Desktop retained the conversation or delivered a turn. Check the
outcome, not just exit code 1: `attendance_unverified` is not
`producer_exited` and does not authorize warm replacement.

#### A new bridge PID without an App restart

Keep the original task. When the pinned process exits, an unlimited watch
keeps its exclusive lock and waits up to 30 seconds for the host to publish
a replacement. The wait itself does not prove push is available. The watch
never loads an extension, starts another shell, or attaches or resumes a station.
A `--for-secs` watch ends on producer exit instead of following a replacement.

The watch authenticates the new pipe peer and requires a later process with
the same executable, machine, boot, session and still-running bridge host.
It checks registered `attended_push` coverage, the original daemon and epoch,
a fresh durable lease and no withdrawal. It checks ownership before and after
refreshing just the producer identity on the same authorized `Live` intent.
An unanswered member check during discovery uses the same 30-second grace
since the last confirmation, but neither a write nor continuation is allowed
without positive proof. The watch reads `TELEX_LIVENESS_WINDOW_SECS` from its
own environment. Match the daemon's setting (default 15 seconds). A heartbeat
at or beyond that age ends the rotation even if the owner and epoch still match.

If a turn hook records the same successor first, the watch still authenticates
it independently. Brief lock contention allows a bounded retry within the
original discovery deadline, with fresh ownership and registry checks, not
another authentication. Same-binding edits to occupant, description, scope,
tags or CC preferences survive the refresh. A changed producer descriptor
before the original process exits ends the watch with `binding_changed`;
the diagnostic names the reason. A fresh watch started after daemon recovery pins the daemon
and epoch verified at startup, not the historical daemon in the arming record.
Backend proofs have the separate timeouts above. A changed binding, missing
proof or failed authentication ends the watch. On success, the original shell
prints `Continuing authenticated push bridge watch from PID ... to PID ...`.
The same checks apply on every rotation; no agent turn or new approval is
needed.

If a replacement producer reclaims an unloaded binding at a **new epoch on
the same daemon**, the old guard ends. This is neither a same-epoch rotation
nor planned succession. Do not automatically resume or relaunch. Fresh setup
requires explicit current authorization, verification of this binding by the
original recipient and confirmation that no other guard is running.

**Upgrading from v0.3.0 or v0.3.1:** a running guard keeps the old code.
An unlimited v0.3.1 guard can follow a verified bridge replacement on the
same daemon and lease epoch; a v0.3.0 guard cannot. An ordinary
upgrade drains the daemon; this is not a bridge rotation. Even if push
recovers, the old task does not transfer. The [cold-resume check](#compatibility)
requires the [matching v0.3.2 bridge](#refresh-an-existing-session-bridge) to load. In the
original session, confirm the old task has ended, verify the current bridge
and the restored daemon's live member and lease as at startup, then start
one fresh v0.3.2 watch if still authorized and wanted. Check the authenticated
readiness line and test delivery after idle. If proof is missing, report the
gap. Do not loop or extend a timed watch. The same-daemon recovery steps
below are not for a daemon replacement.

**If another session loses the shared Windows daemon**, your bridge may
stay up without a session-start event. Without verified planned succession,
a missing endpoint or a different daemon ends the old watch. In the
receiving session, check each original backend separately, even for the same
address, using the same overrides and liveness window as at attach:

```powershell
telex --backend <backend> --address <addr> --json copilot push-status
```

This does not start a daemon, refresh a lease, reload a bridge or read a
message. `bridge_reachable` reports a successful authenticated probe, not
delivery. `daemon_present` reports the local daemon connection; check
`daemon_instance_id` against the prior instance. `attended_push: true` also
requires this session's push member and a fresh, matching, non-withdrawn
lease on that store. `null` means unverified, not success. Exit code 0
means the diagnostic ran, even if attendance is false or unknown. The
detailed status and lease checks each use the watch's backend timeout
(`TELEX_WATCH_BRIDGE_PROOF_TIMEOUT_SECS`, default 30 seconds). A slow
backend can delay status even after the daemon connects. A minimal status
retry can identify the daemon but cannot establish membership. Check `detail`,
`intent_state` and `next_attempt_ms` before intervening. For example,
`backend_unavailable` on PostgreSQL calls for checking the daemon's access
and credentials, even if SQLite is attended. A deferred lease may belong
to another owner; do not force takeover. Confirm actual delivery with a
new pushed turn and acknowledge on that same backend.

Check `telex --json daemon status` on Windows. In `managed` mode, the service
owns the process outside the agent's job. There is no automatic login start.
For an enabled service still requesting `running`, `copilot resume` can
request the task. On `activation_due`, use `telex service start --expect-generation N`
with `N` from `managed.generation` in the service status, verify
`telex --json service status`, then resume and verify the original binding.
`daemon stop --drain` is refused, including while offline.
Do not substitute `service stop` in session cleanup: that operator command
withdraws restart permission for every station sharing the scope. A hook
cannot override that stop or wake an unloaded conversation.

In `portable` mode, `daemon stop --drain` ends that instance; it does not withdraw bindings
or set a persistent stop flag. As before, a matching Windows `sessionStart`
or enabled `agentStop` hook can start a replacement for a verified armed
binding. The hook cannot tell a completed stop from a crash. Detach a binding
to withdraw it. The daemon reconciles each store independently. The drain hook log
includes missing members by address and store label (kind and opaque ID,
also shown by `push-status`). If the hook's `sessionId` disagrees with
`COPILOT_AGENT_SESSION_ID`, Windows skips recovery, pending producer
finalization, reconciliation and turn-end drain. A running daemon can retry
busy deliveries on a subsequent sweep after the 30-second cooldown. This
does not start a missing daemon or finalize a pending binding.

With drain and guard nudges enabled, the turn guard reports the mismatch
once when either ID has a bridge registry, then allows subsequent turns
until the IDs agree. The notice does not identify either session's stations.
Check the host's session routing; do not substitute IDs. With no matching hook, the
watch alone cannot restart anything. Use an authorized `telex daemon reconcile`
in the original environment if needed; it does not bypass retry or ownership
checks. Do not resume a stopped, withdrawn or transferred binding.

`producer_exited` (exit 1) ends the watch, not necessarily push delivery.
A successor can register even after the old watch exits. Neither a live pipe
nor `attended_push` means the App is tracking a retention task. The prompt
hook checks for a missing pipe, not a missing watch. Do not relaunch on exit,
poll for a successor or change the binding. Report the gap if none is live.

1. A fresh ready event shows the session and endpoint, not the PID. Compare
   `telex_bridge_info` with the old watch result. Require the same recipient
   session (`sessionId` matches `session_id`) and a different `pid`. If either
   is unverified, report the gap and stop. Then check
   `telex --backend <profile> --json daemon status` and
   `telex --backend <profile> --address <station> --json status`.
   Compare `instance_id`, live lease owner and epoch with the original watch.
   Confirm `attended_push` and `push_registered: true` on **that session's**
   `daemon_members` entry, not just the address summary.
2. Only if the original unlimited watch is still wanted and authorized, the
   binding is unchanged and no watch is running, start **one** new watch as
   above without reload, attach or resume. Never override a stop, denial,
   detach, handoff, superseded binding or time limit. If any check is uncertain
   or startup refuses, report the gap and stop. The only exception is a
   verified [warm replacement before guard startup](#warm-replacement-before-guard-startup).
3. Check the authenticated readiness line names the successor PID and retain
   the new shell handle. Verify delivery separately: after idle, send a new
   message from another station and acknowledge it on the original backend
   only after it arrives as its own pushed turn.

### Windows inherited permissions and RC1 upgrades

RC2 uses the existing three-module Node bridge without a persistent helper.
Windows bridge directories, registry credentials and binding metadata inherit
the host profile's access policy. Telex no longer rejects these producer paths
based on owner or ACL entries, nor rewrites their permissions. Unix producer
checks and Telex-owned daemon capabilities/intents remain strict.

**Known limitation:** anyone able to read a Windows registry file learns the
bridge secret. With write access to that session's named pipe, they can submit
prompts as turns. Foreign-readable roots therefore do not provide credential
confidentiality or sandbox isolation. Foreign-writable producer files permit
disruption and, with control of a same-user server at the derived endpoint,
producer impersonation. Rust retains bounded regular/non-reparse file reads,
daemon-side containment, derived endpoint names and same-user/PID/start-time/
executable verification before sending credentials; none restores secrecy of a
readable file or protects against an already-compromised same-user process.

An already-loaded RC1 bridge needs no module rewrite or extension reload for
this correction. Upgrade/restart its owning daemon using the normal coordinated
upgrade procedure, then `copilot resume` with the original backend/options and
verify attended-push health and real delivery. An RC1 daemon retains the old
permission rejection; a CLI-only swap does not update that process.

Failed attach now removes only this attempt's binding and intent generation.
It never removes modules or the producer registry. An existing empty binding
file is retained; an attempt-created file can remain as `[]`, discoverable by
normal GC. Retained modules may later load an unbound producer; this does not
establish attended push. Do not use absent-binding detach as a cleanup shortcut.
Deliberate last detach/GC retain their separate teardown semantics.

Binding attach/finalize/rollback is serialized under one OS-released lock, so a
failed attempt cannot remove a later same-address adoption. Contenders wait at
most five seconds before an explicit retryable error. A rollback write failure
is reported and can leave this attempt's address recorded; inspect state before
deliberately detaching that address. The empty lock file remains between operations. On Windows a
live RC1 lock holder is excluded, and RC1 cannot delete a lock held by RC2.
RC1 may refuse updates because the retained file exists; use the matching CLI
for all writes instead of running mixed-version attach/detach commands. No
simultaneous mixed-version Unix writer interoperability is promised.
A legacy lock being deleted can cause an immediate access-denied refusal; retry
with the matching CLI after that operation ends.

## Bind and provision the bridge

Choose an already-loaded, live bridge, a supported live loader, or startup
discovery with an acceptable App session restart. For App's session installer,
complete the installation above **before** this bind. Provision with:

```sh
telex --address <addr> copilot attach --copilot-bridge --description "<work>"
```

Keep an already-loaded, live bridge. If the host exposes a supported live loader,
use it after provisioning (`extensions_reload` where available; Telex cannot
invoke it).

For **first-time App setup without an advertised `extensions_reload`**, use
the session installer before provisioning when available. Otherwise use
startup discovery when a restart is acceptable: after provisioning, restart the
App session, then run:

```sh
telex --address <addr> copilot resume --description "<work>"
telex --address <addr> --json status
```

`copilot resume` re-provisions the push registration, re-arms daemon attendance
and rescans unacked backlog; it does not load the extension itself. Telex
preserves session-scoped bridge files across normal close/resume, so hosts with
startup extension discovery can also load those files on resume.

After loading, verify `--json status` reports
`station_health: attended_push` and `push_registered: true` for the address.
Where available, call `telex_bridge_info` for supporting bridge evidence; do not
require that tool when it is absent. Restart, provisioning, registration and tool
availability alone are not end-to-end delivery proof. Delivered messages arrive
as turns labelled `[telex] from <addr> (<attention>)`.

[Issue #230](https://github.com/lossyrob/telex/issues/230) records startup loading
and a pushed message on one Windows App build. It does not establish support in
every App build or loading after a plain conversation clear. Liveness
verification, not an App version, is the gate.

For recovery on a loader-capable host, re-provision with
`telex --address <addr> copilot resume --description "<work>"` and use its supported
live loader, or use the attach/restart/resume path above. If a restart is
unacceptable or liveness does not verify, use [pull fallback](#fallback) or detach
with `telex --address <addr> copilot detach`. Do not repeat unavailable-tool calls.
For installer recovery, follow the existing-extension restrictions above rather
than calling `install_extension` after provisioning.

## Receive and disposition

A pushed turn includes the `ack` and, when required, `handle` commands with the
store, address, id, and session filled in. Keep the printed `--sqlite-store`
absolute path or `--backend` profile on both commands. Do not substitute `--db`:
it overrides a SQLite path but does not select SQLite over a PostgreSQL default.
For manual commands on the default store, supply the session explicitly:

```sh
telex ack --address <addr> --id <message-id> --session "$COPILOT_AGENT_SESSION_ID"
# Example: work complete, no response required.
telex handle --address <addr> --id <message-id> --session "$COPILOT_AGENT_SESSION_ID" --note "completed"
```

Sending is not push: `telex send` and `telex reply` also need `--session`.
For push and pull, ack and dedupe first. Keep push live or re-arm pull before
longer work. If asked to respond or you promised to report back, do not run
the suggested `handle` until you [reply and verify the receipt](multi-session.md#session-a-reply-before-handling).
Record the reply id and exact receipt in the note. On failure or uncertainty,
[defer or escalate](../concepts/disposition.md#ordering) with recovery evidence.

## CC observers

A session that should receive CC (observer) copies as turns opts in at bind time
with `--wake-on-cc`:

```sh
telex --address <addr> copilot attach --copilot-bridge --wake-on-cc --description "<work>"
```

Use the loading path and liveness check above if needed. Without `--wake-on-cc`,
CC copies are still buffered and visible in `telex inbox --all`, but are not delivered as turns.
(In Copilot pull fallback use `prepare --wake-on-cc`; do not start a waiter
alongside push.)

## Tear down

```sh
telex --address <addr> copilot detach
```

This detaches the address and, when it was the last binding, removes the bridge
files so nothing reloads on a later resume. Ordinary session end preserves them
for startup extension discovery on resume.

Inspect stale bridge files left by other sessions with `telex copilot gc --dry-run`.

## Fallback

When a live bridge is unavailable and a restart is unacceptable or liveness does
not verify, use this path for first-time setup or recovery. Surface that push is
unavailable and prepare one Telex-owned pull fallback run:

```sh
telex --address <addr> copilot fallback prepare --description "<work>"
```

The JSON result contains a unique `run_dir` plus `launcher.program`,
`launcher.args`, and a ready-to-run `launcher.command`. Run that launcher as one
fully detached Copilot task (`detach: true`). Unix uses the current telex binary directly; Windows
uses a generated PowerShell file for the detached-task compatibility path. Telex
does not detach the task itself and does not run an internal delivery loop. If
detached launch is unavailable or refused, report that limitation; do not write
a polling loop or wrapper.

Preparation is idempotent until the run writes `exit.code`, and it leaves push
unchanged if the launcher never starts. The running launcher atomically clears
push before entering exactly one [pull-mode wait](agent-pull.md). On completion,
read `exit.code` first, then the exact run's `delivery.json`/`message.json`; ack
and dedupe primary deliveries by message id before preparing the next run.
The launcher refuses to leave a live bridge unless `prepare --force` records an
intentional downgrade; `--force` is not a recovery default.

The task completion notification is only a wakeup, not the result. `exit.code` is
written last: `0` means [follow the receive procedure](#receive-and-disposition);
`1` means inspect `status.json.detail` for setup/error; `2` is idle timeout;
`3`/`4` mean daemon gone/hung; `5` means presence ended. Repair errors before
preparing another run. For `5`, inspect status: do not re-arm pull if mode is
`push`, and leave a stopped station stopped unless attendance is still required.
If `exit.code` is absent, inspect for a live waiter before retrying the same
unfinished run. Re-arm explicitly, one run at a time.

`6` (`delivery-quarantined`) means read and preserve `status.json.quarantine`,
not `message.json`/`delivery.json`; do not ack the undelivered message. If
`may_continue` is true and attendance is still required, explicitly call
`fallback prepare` for the next single-shot run so later deliveries can progress.
Otherwise report the quarantine condition before continuing.

`7` (`backend-unavailable`) means inspect and report `status.json.detail` for
exhausted backend recovery, not delivery, idle timeout or daemon death.
Re-arm only after recovery, using `fallback prepare`. Older peers may report
this failure as exit `1`; the [exit-code reference](../reference/exit-codes.md)
describes recovery-capability compatibility.

Preparation is not evidence of a running wait or a real App completion wake.
Backend or wait-setup errors remain failures; guidance and source-contract tests
prove neither fallback wakeup nor bridge loading.

`telex --address <addr> status` reports `delivery_mode` separately from
`station_health`: `push` is bridge delivery, `pull` is the Copilot fallback, and
`conflict` is a version-skew/race tripwire. The daemon rejects simultaneous push
and pull coverage. A busy App turn can also report `push_delivery: deferred`;
this means the bridge is reachable and will retry at turn-idle, not that the
station is unattended.

To return to push, first choose an already-loaded, live bridge, a supported live
loader, or startup discovery with an acceptable App session restart. Stop the
waiter before binding:

```sh
telex --address <addr> station stop --session "$COPILOT_AGENT_SESSION_ID"
telex --address <addr> copilot attach --copilot-bridge --description "<work>"
```

For the App installer path, install before the attach command above; respect
the existing-extension restrictions. Use the supported live loader if needed,
or restart the App session and run
`copilot resume` for startup discovery. Then verify bridge liveness with
`--json status` as above. If liveness does not verify, return to the prepared
pull fallback; do not claim push is attended. To end fallback, run `station stop`
and do not prepare another run. The version-matched `telex copilot skill` contains
the full artifact, timeout, recovery, and re-arm procedure.

## Compatibility

On Windows, the App can resume a session from disk and load its bridge **before
the first prompt**. The native runtime can defer `sessionStart` until that
prompt. To recover buffered messages without waiting for a turn, the updated
bridge notifies the installed CLI once after publishing its pipe. It uses
`bin\telex.exe` under `TELEX_INSTALL_ROOT` or `%LOCALAPPDATA%\telex`, never
searching the workspace or PATH. Older, already-loaded bridges keep working;
the check needs the updated module on the next load.

The bridge uses the session ID from `joinSession()` for both the CLI argument
and the CLI child's environment. Desktop can omit the shell's session ID or
inherit one from a different launcher. The CLI still requires those two
inputs to agree, a live armed intent, an exited producer, a newer host
process and an authenticated successor on the same machine and executable
path. A runtime upgrade that changes that path requires explicit recovery.
On the same boot the CLI can refresh the producer directly.

**After a Windows reboot**, the original conversation must load its own
bridge. The bridge and daemon may return in either order. Within 15 minutes
of the last successful pre-reboot bridge and lease proof, the CLI can submit
the new producer for daemon verification. A matching daemon must have
recorded that proof **before** shutdown. The daemon checks the live bridge
and host, the original store and lease generation, and withdrawal before
restoring push. Its normal backlog delivery can then start the first turn
without another prompt. A fresh lease can delay recovery. An unloaded
conversation cannot receive a turn. This does not start a service, enable
hooks or recreate `watch-bridge`.

Check `bridgeReady` in the hook log and run `copilot push-status` in the
original session for each backend and address. A reachable bridge without
`attended_push: true` is not coverage. An expired or missing proof, a changed
executable or a recorded `SessionEnd` needs explicit `copilot resume` with
the original options, **only after** confirming continued ownership and
authorization. Never undo a stop, disable, detach or transfer. Verify a
new pushed turn and its ACK. Check separately for an existing guard before
starting one approved replacement. A bridge cannot grant that approval.

On Windows, the optional `sessionStart` hook checks this session's existing live
or previously armed push intents. It verifies the current bridge, refreshes its
process identity, and connects to the daemon (starting it normally if missing).
If startup runs before bridge discovery, the enabled turn-stop drain retries.
Neither hook creates a binding from bridge files alone or overrides a detach
or a recorded session end. A binding withdrawn at shutdown needs an explicit,
authorized `copilot resume` with its original backend and options.
When the daemon binds attendance to a Windows bridge host, loss of
that process releases the station lease without withdrawing its push intent.
While the App session is unloaded it cannot accept pushed turns; after resume,
check `--address <addr> --json status` for this session's `attended_push` member.
A loaded bridge alone is not attendance. Check `session_recovery` events in
the Copilot hook log if it stays unattended.

On Windows, distinguish an App restart from a **cold resume of the recipient
session**. In the observed App 1.5.0 / native runtime 1.0.115-7 incident, the
App resumed the session, but its bridge registry still named the exited process.
Retrying Telex `copilot resume` can restore a lease; it cannot start an SDK
extension. Check for a **new** bridge-ready event and producer identity before
troubleshooting delivery or credentials. Do not copy the registry, detach and
reinstall, or fetch the queued message as proof of push.

**What the recipient can do:** on Windows the plugin checks at prompt submission
for a missing pipe for an existing, recoverable session binding. If it adds
recovery context to the turn, follow it. On the first turn after reopening, check
the original backend and address. If the session still owns and wants the binding
and its provisioned bridge is stale, search the recipient's available **and
deferred** tools for `extensions_reload`. Call it once with `{}` if offered;
this is a host tool, not a Telex command. It reloads all extensions in that
session. Check for a fresh producer for the same session, then check attendance.
If the bridge is now live but attendance is missing, resume with the original
backend, address and options. Verify a separate pushed turn before acknowledging
on that backend. A dormant session cannot perform these steps on its own. If
reload is unavailable or fails, preserve the binding and report the blocker, or
use [pull fallback](#fallback) if a change of delivery mode is acceptable.

Host integration: on a policy-admitted cold resume, register the supported
extension launch provider on the new runtime connection and enable extensions
on the resumed session. Passing the extension SDK path alone does not configure
the native runtime's extension service. Discover the recipient's session-scoped
extension, launch it inside normal host containment, and run recovery for
previously armed bindings. An absent provider, denied policy, or failed launch
must not be treated as attended push. If the recipient is never reopened, no
session-scoped bridge is running; app-start wake of dormant sessions requires
an explicit host lifecycle feature.

To exercise the cold-resume boundary on Windows, run from the Telex checkout:

```powershell
node .\tests\copilot_sdk_cold_resume.mjs $sdkDirectory $nativeRuntimeExe $versionedTelexExe
```

Use the App's bundled JavaScript SDK directory, matching `copilot-runtime.exe`
with its adjacent `preloads` directory, and the actual versioned Telex binary
(not the launcher). This opt-in test uses fresh SDK processes, a disposable
named SQLite backend and a loopback model. The default test loads the original
lifecycle plugin. It compares a cold resume without
an extension controller to a session that missed the module at startup but
offers the native reload tool. The first ordinary user prompt must cause the
fixture model to request that tool in response to the hook; the test acknowledges
only after a separate pushed `user.message`. It does not restart the desktop UI
or prove a model will obey the instruction when the tool is refused or absent.

For a separate simulated reboot, run
`python -B .\tests\bridge_windows_reboot.py $versionedTelexExe` with Node on PATH.
It uses a disposable SQLite store by default. Add `--pg-bin <directory>`
with `initdb.exe` and `pg_ctl.exe` to use a fresh password-protected loopback
PostgreSQL cluster instead. The fixture changes the prior boot identity and
checks queued and fresh pushes in both startup orders using an SDK stub.
It does not reboot Windows or demonstrate Desktop startup discovery.

`--busy-background` holds an attached shell across a blocked stop and checks
that two deferred messages and a later notification each become a distinct
user turn before full idle. `--busy-rejection` repeats this with the first
foreground send rejected in the disposable extension to exercise the daemon
retry and delivery of the waiting peer. `--bridge-ready` tests
armed first attach and warm rotation without a watch, then replaces the daemon.

Pass `--cold-same-daemon` or `--cold-new-daemon` to exercise startup discovery
without manual resume. Both load only the skill plugin, hold a turn open,
verify deferred delivery before the daemon backstop, check the automatic host anchor,
stop the SDK runtime, queue a peer message while unattended, and resume the
same session from disk. The second drains and replaces the disposable daemon
before resume. The first omits `COPILOT_AGENT_SESSION_ID` from the runtime;
the second supplies an unrelated launcher value. Both require distinct
pushed turns and acknowledgments for the
buffered and post-startup messages, unchanged binding options and no return
of stopped or detached stations. `--cold-refusals` withholds the launcher and
checks the warning and rejection of unrelated session, producer and host IDs.

Pass `--watch-bridge` as the final argument to exercise the Windows attendance
command instead: startup finalizes recovery without a hook, an explicitly timed
watch expires, and the ordinary watch continues past that interval.
It must reject a concurrent watch, release its lock on a stalled withdrawal
read, and stop on explicit detach or lease loss without rearming. This short
SDK check does not exercise desktop idle retirement.

`--watch-after-reload` exercises a warm attach followed by a host reload on a
`telex://` address. It withholds the module until the original watch is waiting,
loads a successor, rotates again and races another reload with `copilot drain`.
It checks the same watch PID, exclusive
lock, daemon and epoch, then a separate pushed turn and acknowledgment after
six idle seconds. SQLite exercises detach during the next gap. With
`TELEX_PG_URL` and `TELEX_PG_PASSWORD` for a disposable PostgreSQL database,
it checks periodic evidence refresh and transfers the lease to a second
isolated daemon during the gap. The original watch must stop without reclaiming it.
`--watch-after-restore` first drains and replaces the daemon. The old watch
must end; a fresh watch on the restored member then runs the rotation cases.
`--cross-session` requires `TELEX_PG_URL` and `TELEX_PG_PASSWORD` for a
disposable loopback PostgreSQL server requiring password authentication.
It hard-stops a fixture daemon with a different session ID while one native
SDK recipient keeps its original bridge on named SQLite and PostgreSQL.
It checks mismatched and matching turn stops, a deliberately credential-limited
replacement, new pushed turns and ACKs after configured replacement, detach
and takeover. It does not unload a real Desktop session or establish why a
daemon exited.
`--watch-rotation-refusals` checks a descriptor change before process exit, a
timed watch, no successor, a foreign session, stale lease, supersession and
session end on SQLite or the configured disposable PostgreSQL database.
The SDK runs are manual, not CI jobs. CI exercises the Windows rotation helpers
and the read-only lease and withdrawal proofs on both backends. The SDK tests keep
the SDK open; they do not measure Desktop idle retirement or explain why the
host reloaded an extension.

`daemon_host_contained: true` in authenticated status means Windows reports
that the daemon itself is in a kill-on-close job. When the host unloads, other
sessions using the same daemon can lose push too. Missing or null means unknown,
not independent. For a daemon independent of the App, use the installed `telex`
in your own ordinary Windows terminal **outside the App**, and run `telex daemon
reconcile` there when no daemon is running. It uses normal bootstrap and does
not move an existing daemon out of a job. No scheduled task or service is installed.
In Windows lifecycle history, `previous_without_recorded_exit` identifies the
last observed predecessor and timestamp, not its time or cause of death.

`telex copilot skill` prints the installed version and source build identifier, the
bridge protocol version, and the minimum compatible plugin version, and warns if the
plugin is older than the binary supports. `telex --version` includes the same build
identifier, while `telex --json version` exposes it as `version.build_id`. Published
release binaries are gated to report the release commit; source builds without Git
metadata may report `unknown`. Git fallback is accepted only for a standalone Telex
checkout, not an unrelated ancestor repository, and the value is diagnostic rather
than an attestation.

If the drain hook reports skew, inspect `version.current_exe` plus `Get-Command telex`
or `command -v telex`, reinstall the plugin and binary from the same release, and make
the versioned launcher precede stale shims on PATH before restarting Copilot. A binary
rollback must be paired with the plugin from the same release.

Release install scripts pin the plugin and binary to the same tag. The plugin shape is
validated against a specific Copilot CLI version; see the
[acceptance matrix](https://github.com/lossyrob/telex/blob/main/docs/design/copilot-plugin-validation.md).
