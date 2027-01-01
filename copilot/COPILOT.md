# Telex for Copilot CLI and Copilot App: delivery

This is the Copilot-specific Telex workflow, printed by `telex copilot skill` so it
always matches the installed binary. The plugin skill is only a bootstrap; **this
document (from your installed `telex`) is the source of truth** for the Copilot path.
For exact flags, run the `--help` commands listed at the end rather than trusting any
static copy of the syntax.

**Choose one plugin.** `telex@telex` keeps the prompt, start, end, guard
and drain hooks. Windows `TELEX_COPILOT_HOOKS=off` still suppresses those
adapters. `telex-skill-only@telex` is the hook-free alternative for matching
new push clients, not v0.3.2 or RC2. Without hooks, check each
binding with `copilot push-status`, use `copilot resume` only for a
still-authorized missing binding, and keep the independent `watch-bridge`
running. Re-arm pull waits manually and detach explicitly when leaving.
For mixed sessions, verify coverage separately for each pull address.
Hook instructions below apply only to `telex@telex`. Update the
marketplace plugin separately from the binary, restart the host to clear
cached hooks and refresh the session bridge with the matching binary.

## Choose delivery by host capability

Check the current session's capabilities before provisioning a bridge:

- **Already-loaded, live bridge:** keep push, including in Copilot App. App hosting
  alone is not a reason to downgrade to pull.
- **Supported live bridge loader available:** use the bridge path below. On
  Copilot CLI, enable **Copilot Extensions** under `/experimental` if needed to
  expose `extensions_reload`. That CLI setting is not an App prerequisite.
- **App `install_extension` available:** use the [session installer](#app-session-installer)
  before the first `copilot attach --copilot-bridge`. It installs and reloads the
  bridge without a session restart, but refuses an existing extension name.
- **App startup discovery without a live loader:** when a restart is acceptable,
  provision with `copilot attach --copilot-bridge`, restart the App session, then
  run `copilot resume` and verify liveness as described below. Hosts with startup
  extension discovery can load the session-scoped bridge this way.
- **Restart is unacceptable or liveness does not verify:** use the supported pull
  fallback below, starting with `copilot fallback prepare`. Do not require an
  absent `extensions_reload` tool or CLI-only `/experimental`.

Bridge files and push registration do not prove the bridge loaded. A restart is
not proof by itself. Check bridge liveness and actual delivery separately; a
plain conversation clear is not an established first-time App loader.

With a live bridge, messages arrive as **turns** without a waiter to re-arm. With
pull fallback, you launch one prepared wait, process its completion artifacts, and
explicitly re-arm when needed. Neither path acks for you; record consumption and
workflow disposition by message id.

**Windows Desktop:** setting up a push station includes starting its `watch-bridge`
task. Complete the watch step below before reporting the station ready; the
operator does not need to request a background task separately.

## Recover your bridge on the first turn after an App restart

If you previously attended a push station, check it on your **first available
turn** after reopening. On Windows with hooks enabled, `userPromptSubmitted`
adds a recovery instruction to that turn if a provisioned bridge's pipe is
absent and this session has recoverable push intent. Follow it before waiting
for more messages. The turn-stop guard can also report a stale bridge.
A queued Telex message cannot initiate this check while the bridge is down.

`session_ended` is a recoverable lifecycle outcome, not a deliberate detach.
It means the daemon fenced the old attendance and withdrew its durable push intent
so daemon restart or a generic send/reply/wait cannot resurrect it. If the current
session is still the same owner, a live bridge has been verified, and the binding
is still desired and authorized, explicitly run `copilot resume` for its original
backend, address, and options. Resume clears the lifecycle fence and re-seeds the
durable intent. Never use this to undo an explicit detach, stop, or handoff.

1. Check `telex --backend <backend> --address <addr> --json status` using the
   original backend (omit `--backend` for implicit SQLite). Confirm from the
   session's prior attachment that this is **your** still-desired push binding;
   never undo a detach, stop, or handoff. A live lease or `push_registered: true`
   alongside an exited bridge PID does not mean the bridge is live.
2. If the bridge is already live, leave it loaded. If the provisioned bridge
   is stale, **search this recipient session's available and deferred tools for
   `extensions_reload`**. If available, call it once, with `{}`, in **this
   session**. It is a host tool, not a shell command; it reloads all extensions
   in the session. If you already ran `copilot resume`, don't repeat it in place
   of the reload.
3. Check for a fresh bridge-ready event or call `telex_bridge_info` if available
   and confirm the new producer belongs to this session. Recheck daemon and
   address status as described below. If the bridge is live but your authorized
   attendance is still missing, run `copilot resume` with the original backend,
   address and options, then recheck. Confirm delivery from a **separate pushed
   turn** and acknowledge on that backend; do not fetch or ack a queued message
   just because you know its ID.

If the reload tool is absent, refused, or produces no live bridge, say which
occurred. `install_extension` cannot reload an existing name. Do not detach to
force installation, start the module with Node, or loop on resume/restart.
The hook offers reload once for the missing producer, not on every prompt.
The stop guard records the stale binding without asking again. It still checks
other stations for uncovered work.
If the loader becomes available later, explicitly request a retry in the recipient.
If push must be preserved, report the blocker and leave the queue alone. When
pull is acceptable, follow the [fallback instructions](#fallback-no-bridge-pull-mode) instead.

## App session installer

When the App exposes `install_extension`, discover its schema and install the
version-matched bridge **before provisioning** with `copilot attach` or
`copilot resume`. Use the pinned tool arguments below when available:

<!-- APP_BRIDGE_INSTALLER -->

Use `scope: "session"` and `name: "telex-bridge"` exactly. The default scope is
user-wide; a different name can load a second bridge for the same socket.
The installer downloads files and reloads extensions; it is not a reload-only
API. Pin the source commit matching the installed binary, never floating `main`
or a guessed release tag. The build identifier is diagnostic, not provenance:
verify that the commit is published and matches the bridge embedded in your
binary, including any local source changes. If that cannot be established, use
supported live reload or startup discovery instead.

After installation, bind with `copilot attach --copilot-bridge` as below, then
verify `--json status` reports `station_health: attended_push` and
`push_registered: true`. Where available, call `telex_bridge_info` and check its
session id. Confirm an actual pushed message and acknowledgment separately;
an installer success response is not end-to-end delivery proof.

**If `telex-bridge` already exists:** keep an already-loaded, live bridge. The
installer refuses an existing name; do not retry under another name. For an
unloaded bridge, prefer supported reload or startup discovery. Only when
intentionally stopping all affected bindings, use `copilot detach` for each
address in this session, then install and reattach those addresses with their
original backend and options (including `--wake-on-cc`). Detach removes the files
only after the last binding. Do not delete shared files or disrupt another
binding to force installation. The same restriction applies to upgrades and
recovery; reinstalling is not a drop-in replacement for reload.

## The bridge path

1. **Bind your address and provision the bridge (one command).**

   If using the App session installer, complete it above **before this bind**.

   ```sh
   telex --address <addr> copilot attach --copilot-bridge --description "<what this session is doing>"
   ```

   **Choose a loading path:** an already-loaded, live bridge, a supported live
   bridge loader, or startup discovery after provisioning and an acceptable App
   session restart. Telex can provision files and register push without loading
   the bridge; successful attach alone is not evidence of live delivery.

   This registers your session/address with the per-user local exchange and writes the
   telex bridge extension into this session's extension dir. The plugin adapter maps
   `$COPILOT_AGENT_SESSION_ID` for you; in bridge mode the extension heartbeat, not
   `$COPILOT_LOADER_PID`, is the push liveness signal.
   If this station is a deliberative-table observer/relay and should receive live CC
   traffic as turns, add `--wake-on-cc` to the bind:

   ```sh
   telex --address <addr> copilot attach --copilot-bridge --wake-on-cc --description "<what this session is doing>"
   ```

   CC push is opt-in, live-only, and notification-only: historical CC backlog is not
   replayed, and CC messages still do not require a terminal disposition from the observer.

   For finalized push bindings the daemon learns the bridge host from an
   authenticated probe. Completing a turn does not end attendance. Host exit
   releases anchored attendance without revoking resume intent. Use explicit
   detach for a deliberate stop, including before closing an unverified setup.

2. **Load or verify the bridge.**

   Keep an already-loaded, live bridge. If the host exposes a supported live
   loader, use it after provisioning (`extensions_reload` where available);
   Telex cannot invoke it for you.

   For **first-time App setup without an advertised `extensions_reload`**, use
   the App session installer before provisioning when available. Otherwise use
   startup discovery when a restart is acceptable: after provisioning above,
   restart the App session, then run the following for the binding you just
   provisioned, adding its original options (including `--wake-on-cc` if set):

   ```sh
   telex --backend <backend> --address <addr> copilot resume --description "<what this session is doing>"
   telex --backend <backend> --address <addr> --json status
   ```

   Use the original named profile for `<backend>` throughout; for implicit
   SQLite, omit `--backend` and keep any original `--db` or `TELEX_DB` selection.

   `copilot resume` re-provisions the same push bridge registration that `copilot
   attach --copilot-bridge` creates, re-arms daemon attendance and re-scans queued
   unacked backlog. It does not load the extension itself. Normal close/resume
   can also discover preserved bridge files on hosts with startup extension discovery.

   After loading, verify `--json status` reports
   `station_health: attended_push` and `push_registered: true` for the address.
   Where available, call `telex_bridge_info` for supporting bridge evidence;
   do not require that tool when it is absent. Restart, provisioning, registration
   and tool availability alone are not end-to-end delivery proof.
   [Issue #230](https://github.com/lossyrob/telex/issues/230) records this startup
   path and a pushed message on one Windows App build, not every App build or a
   plain conversation clear. Liveness verification, not an App version, is the gate.

   If a bridge needs loading, use the supported live loader or the
   attach/restart/resume path above for a binding you own and intend to keep.
   If a restart is unacceptable or liveness does not verify, use the supported
   pull fallback below, or detach with `telex --address <addr> copilot detach`.
   The App installer has the existing-name restriction above; do not call it
   after provisioning and assume it reloads an existing bridge.
   Do not repeat unavailable-tool calls or claim push is live.

   On Windows a newly loaded bridge can refresh an armed binding on cold
   resume before the first prompt. It does not start a daemon or a watch.
   If the session log says "Telex could not verify push recovery", check the original
   binding as described below. Do not reinstall or reload a live bridge.

   **If an already-loaded bridge stops receiving turns:** `telex_bridge_info`
   shows that the bridge responds, not that the daemon is reachable or push is
   attended. Check both without starting a daemon:

   ```sh
   telex --backend <backend> --json daemon status
   telex --backend <backend> --address <addr> --json status
   ```

   A successful daemon status response with an `instance_id` identifies the
   authenticated daemon that answered. `running: false` means no authenticated
   status was obtained; it can also mean the capability file was missing.
   Only a check that confirms no endpoint is present establishes absence at
   that moment, not a process exit or its cause. Authentication, identity,
   timeout, transport, or protocol errors leave daemon status unverified.
   For the binding, check for a `daemon_members` entry for your session and
   verify `station_health: attended_push` and `push_registered: true` on that
   member. `durable_lease_live` is a separate observation: a lease can outlast
   the daemon. Without a daemon snapshot, address `status --text` reports
   membership as unknown; an empty JSON `daemon_members` list alone does not
   distinguish unavailable status from a verified empty snapshot. Neither
   outcome establishes whether a binding was intentionally stopped.

   Membership and push-health observations are local to the queried daemon and
   selected store (`daemon_observation_scope: local-daemon-selected-store`).
   Another daemon, machine, or connection profile can attend the same PostgreSQL
   address. A live durable lease without a matching local member means remote
   attendance and push health are unknown, not that no session can receive push.
   Ask the recipient owner to verify its own status if needed; do not infer a
   need to nudge or reattach it from this sender-side view.

   Send/reply `occupied` is sampled before commit from the shared backend: a
   live lease whose current owner has a non-idle, inbound-capable member, seen
   locally or published by the owning daemon for that owner and epoch. Send-only
   and idle members do not count. `delivered` means accepted while that
   attendance was observed, not proof of push delivery, reading, or
   acknowledgment. `queued-unoccupied` means attendance could not be confirmed
   (no live lease, a send-only or idle owner, or an owner on an older telex that
   does not publish attendance); the recipient may already have re-attended by
   the time you inspect status. Neither receipt alone justifies nudging or
   recovering another session.

   If push attendance needs restoring, first confirm that the original push
   binding is still desired and authorized for this session. Only then run
   `telex --backend <backend> --address <addr> copilot resume` with the same
   backend, address, and original options (including `--wake-on-cc` if set).
   Keep a bridge that is already loaded. Repeat both status checks after
   resuming. Do not resume a stopped or detached binding, a binding owned by
   another session, or one whose ownership or intent you cannot verify. Report
   what is unknown and ask the binding owner to verify it.

   On CLI hosts supporting `/clear` and `extensions_reload`, after `/clear`
   (which clears the conversation), **re-provision first** --
   re-run `telex --address <addr> copilot attach --copilot-bridge` and then `extensions_reload` --
   so the daemon re-delivers any message that was queued but not yet acked when you cleared. A
   re-attach (or a new session taking over the address) is what re-delivers unacked messages; while
   the same session stays continuously attached, an already-accepted message is **not** re-pushed on
   the fast cadence -- a long backstop may re-check it only every few minutes if it stays unacked.

   Troubleshooting CC observer turns: if CC traffic is visible in `telex inbox` but is not arriving
   as Copilot turns, the bridge was probably bound without CC wake or the extension was not reloaded.
   On a loader-capable host, re-run the bind with the CC flag, then load the bridge:

   ```sh
   telex --address <addr> copilot attach --copilot-bridge --wake-on-cc --description "<what this session is doing>"
   ```

   Do not start `telex wait --wake-on-cc` alongside push; the bridge registration
   above enables live CC turns. In pull fallback, use `prepare --wake-on-cc` instead.

   **Complete Windows Desktop push setup:** once you have verified the live
   binding, launch exactly one bridge watch using **this recipient's PowerShell
   tool**, `mode: "async"`, `detach: true`, subject to normal host approval.
   Use the same binary, backend, `TELEX_HOME`, `TELEX_CONFIG`, `TELEX_LIVENESS_WINDOW_SECS`, and any run
   directory or database overrides as attach (omit `--backend` for implicit
   SQLite). If this binding already has a running watch, keep its
   shell handle; do not repeat attach or launch another.

   ```powershell
   telex --backend <backend> --address <addr> copilot watch-bridge
   ```

   When restoring an operator-approved Windows RC cutover or backout, use
   the absolute selected executable verified for that outcome in place of
   `telex` for this long-lived watch only. This keeps the launcher free
   for maintenance. Never start a new watch from a superseded executable.

   Check for `Watching authenticated push bridge PID ...` before claiming the
   watch is armed. Startup verifies the original push lease and finalizes the
   authenticated bridge's restart recovery record to `Live` if needed, without
   waiting for a turn hook. `attended_push` alone does not prove recovery. If
   startup fails, report the error and verify the original binding and environment;
   do not automatically reattach. For a warm producer replacement only,
   see the exception under `producer_exited` below. The running watch monitors this binding.
   It does not read the inbox, inject turns or consume messages.
   Keep its shell ID and continue the original task. Do not start a copy on
   each turn, run it from another session, or loop on completion. The default
   watch follows the binding with **no 24-hour expiry or renewal turn**. Use
   `--for-secs` only if a limited window was explicitly requested.
   If the host replaces the bridge, **keep the original shell**. The unlimited
   watch waits up to 30 seconds for a new registration, authenticates it and
   refreshes the `Live` producer record only for the same host, session, daemon
   and live lease epoch. Same-binding address edits are preserved. A stale
   heartbeat ends rotation; match the daemon's liveness window (default 15 seconds).
   `Continuing authenticated push bridge watch from PID ... to PID ...`
   confirms the handoff. No new task, approval, reload or turn is needed.
   A timed watch ends on producer exit; never extend it.
   If the binding changes or the task is denied, stopped or fails to arm,
   report that watch coverage ended or was not established.
   Task completion alone never authorizes a relaunch.

   **Planned Windows daemon switch (capable builds only):** keep the
   original unlimited managed watch. `Bridge watch suspended` is **not**
   proof of attendance. Do not reload, reattach or launch a second guard.
   `Bridge watch resumed ... on successor daemon` means this guard verified
   the exact planned child and next lease epoch. `on original daemon` means
   the switch aborted before drain and the original binding was rechecked.
   Wait for every guard before a separate compatible rollback. An unanswered
   check or a retrying bridge is not readiness and cannot extend the plan.
   `Managed switch ineligible` applies for the rest of this watch: it can
   only verify the unchanged daemon. Report it before another switch.
   Readiness is not a continuous task check. Loss of the supervisor alone,
   unavailable readiness publication or temporary task inspection failure
   can cause this. Respect any explicit stop or disable. On
   `attendance_unverified` or any error, report the gap and verify the
   original binding below. Check the outcome: exit code 1 alone does not
   distinguish this from `producer_exited` or permit a replacement.

   **Daemon missing or replaced on Windows:** a different session can lose
   the shared daemon while your bridge stays alive. For **each** original
   binding, run `telex --backend <backend> --address <addr> --json copilot push-status`
   with the same environment and overrides. Check `bridge_reachable`,
   `daemon_present`, `daemon_instance_id`, `attended_push` and `detail`.
   A sibling's success is not proof for this binding. Report any false or
   unknown attendance and its backend-specific reason. Respect stops, drains,
   withdrawal and handoff. On Windows, `telex --json daemon status` reports
   the ownership mode. In managed mode Windows owns the process outside
   Copilot. Signing in does not start it. Inspect `telex --json service status`.
   If the task is verified, enabled and `managed.desired` is `running`,
   use `telex service start --expect-generation N` on `activation_due`,
   with `N` from `managed.generation`. For `restart_exhausted`, fix the cause
   first and request one guarded start only if `managed.agent_reset_used`
   is false. The allowance is shared by all agents. Report `agent_recovery_exhausted`,
   `activation_host_ineligible`, `activation_profile_unavailable`,
   `task_inspection_failed` or `task_disabled` to the operator. For
   `activation_unconfirmed`, inspect status again. Never loop on start
   or drop the guard if stopped or superseded.
   Windows x64 trials starting with RC2 can supervise a separately enrolled Watcher on that
   same task. On `watcher_owner_required`, use guarded recovery only if
   due. Check `managed.watcher.desired`, `verified`, `startup_confirmed`
   and `runtime_id` separately, then the original registry and receipts.
   Never start a private replacement, reverse `watcher_stopped` or reset
   an exhausted Watcher. Leave enrollment, `service watcher-start` and
   offline migration to the operator. RC4 and older have no managed handoff.
   Signed Windows x64 0.4 trials from RC5 require `allow_upgrades: true`
   in `service status`; demand-only enrollment cannot switch. Leave healthy
   bindings in place. Before RC4 backout, have the operator return to
   and verify RC5 under enrollment. Use the pinned RC5 entry for service
   cleanup, never to switch directly from RC6 to RC4.
   On `switch_pending` with no supervisor, use the same guarded start once
   for an interrupted handoff only if still enabled and desired running.
   Do not loop on attach or repeat the upgrade.
   If stopped or disabled, keep it offline. An authorized maintainer can
   run `telex service settle` after both roles exit, without starting either.
   For `selection_unverified` or `repair_required`, do not attach or start.
   Report the failure. A separate `managed.watcher.reason` of
   `watcher_unverified` means monitoring is degraded. Report it, avoid
   Watcher startup and do not rely on wakes. It does not prevent normal
   verified attach or guarded daemon recovery. Service status exit 0 is
   not a monitoring check. Missing `managed.watcher.verified` during a
   switch means unknown. Consult `managed.watcher.detail` read-only. If
   `managed.pending_switch.offline_rescue` is true, only an authorized
   maintainer may retry `rollback --version TAG` for the recorded
   `target` from the intact pinned entry while stopped. Record or verification
   tool damage requires manual repair. Never force a takeover.
   Verify `authenticated: true` and `managed.supervisor_pid`, then check
   `copilot push-status` on each original binding. After a Windows reboot,
   the original conversation must load its own bridge. The bridge and
   daemon can return in either order within 15 minutes of the last verified
   bridge and lease proof. The daemon can then deliver buffered work without
   a prompt. Neither login nor `bridge_reachable: true` proves attendance.
   A missing proof or `SessionEnd` needs explicit recovery. Resume only a missing,
   still-owned binding with its original backend, address and options.
   Never undo a stop, disable, detach, transfer or Watcher withdrawal.
   Verify a distinct pushed turn and ACK. No guard survives reboot; check
   for an existing guard before starting one approved replacement.
   For authorized managed upgrades use `telex upgrade --version TAG` for
   a new compatible public trial or `telex rollback --version TAG` for an
   approved staged target. Pull waits, recipients without eligible unlimited
   guards and unresolved Watcher sends block a switch. Do not force a retry.
   Check `managed_handoff`, then repeat the readiness and attendance checks.
   A failed first launch ends guard continuity even after rollback. Never
   escalate a refused `daemon stop --drain` to `service stop` during session
   cleanup. Stop only your station, or use `copilot detach` for deliberate
   push withdrawal. In portable mode a matching enabled turn-stop hook can recover
   previously armed bindings even after a completed daemon drain, which
   does not withdraw them. A session mismatch skips recovery and turn-end
   drain. Report it; do not change identities. A running daemon can retry
   busy deliveries after 30 seconds. Outside a verified planned switch,
   never carry a watch across daemon instances. Verify fresh
   ownership and approval separately before starting a new watch.

   **`producer_exited` while the App stays open:** the watch could not continue.
   A replacement can receive push without inheriting the Windows retention task.
   If no successor is live, report the gap; do not poll or restart anything.
   A fresh ready event is a cue to check, not PID evidence. Compare
   `telex_bridge_info` with the old watch result: require the same session
   (`sessionId` matches `session_id`) and a different `pid`. If you cannot
   verify both, report the gap and stop. Recheck both statuses above on the
   original backend. Verify the same daemon instance, live lease owner and
   epoch. Require `attended_push` and `push_registered: true` on the member
   matching this address and session.
   A changed producer and **new epoch on the same daemon** after an unloaded
   binding was reclaimed is neither rotation nor planned succession. The old
   watch must end. Do not automatically resume or relaunch. Only the original
   recipient may set up a fresh watch with explicit current authorization,
   after verifying this binding and confirming no other guard is running.
   Only for the original, still-authorized and wanted unlimited watch, with
   no other watch running, use the recipient's PowerShell step above **once**
   without reload, attach or resume. Check readiness names the new PID and
   keep the new shell ID. Never override a stop, refusal, detach, handoff,
   superseded binding or time limit. If uncertain or startup fails, report
   the gap and stop, except for this **warm replacement** case: the new
   extension is already loaded, the old producer is gone and guard startup
   refuses the replaced producer before the authenticated banner. Only the
   original recipient, with all checks above still satisfied, no other guard,
   no withdrawal and explicit authority, may `copilot resume` once with all
   original options. Recheck live push and start one guard. Do not reload
   again. Stop on failure; this does not apply to cold refusals or timeouts
   after the banner. Confirm delivery separately after idle from a new
   pushed turn, then acknowledge it on the original backend.

   Stop the shell if coverage is no longer wanted, and use `copilot detach` when
   leaving the station. Respect denied shell permissions; do not start a detached
   process through a different tool. The watch cannot wake an already unloaded
   session or keep an exited App running. After an App restart, manually resume
   the **same** session, reverify ownership and live push on the original backend,
   and start a fresh watch only if continued attendance is still wanted.

3. **Receive messages as turns.** A delivered telex message arrives as a new turn
   labelled `[telex] from <addr> (<attention>)`. An `interrupt` message is delivered as
   soon as possible (Copilot `immediate`, ahead of enqueued messages). Every other
   attention level is **deferred** while a turn is running and delivered **after your turn
   stops** — it is not queued behind the current turn, so a message you read and
   disposition manually mid-turn is not re-injected as a stale turn later. Neither
   preempts a turn already running. Read it, then record disposition
   **by id**. For CC observer pushes, the prompt says `delivery_role: cc` and
   `requires_disposition: false`; ack it for transport consumption/dedupe, but do not
   treat the primary recipient's required-disposition flag as your own obligation.
   On Windows the joined bridge requests a retry at root `assistant.idle`
   or `session.idle` only after deferring work. If an attached shell keeps
   the session busy, one message can wake the idle assistant directly.
   Without the installed launcher or with `TELEX_COPILOT_DRAIN=off`, allow
   for the daemon's 30-second retry cooldown. On Linux and macOS this
   applies even with hooks: `agentStop` can run before root idle.

   ```sh
   telex ack --address <addr> --id <message-id> --session "$COPILOT_AGENT_SESSION_ID"
   # Example: work complete, no response required.
   telex handle --address <addr> --id <message-id> --session "$COPILOT_AGENT_SESSION_ID" --note "completed"
   ```

   The pushed turn includes these commands with your address, id, and session
   filled in. **If a response is requested or you promised to report back, do
   not run the suggested `handle` yet.** Follow "Required replies" below.
   Generic `telex ack`/`handle` do not read Copilot env
   vars, so they need the session via `--session` (your session id is in
   `COPILOT_AGENT_SESSION_ID`; on PowerShell use `$env:COPILOT_AGENT_SESSION_ID`).

   `ack` is transport consumption for `(message_id, recipient-address)`. Terminal
   workflow disposition is still `handle`, `reject`, or `close`; `defer` and `escalate`
   are non-terminal. **Dedupe by id**: push is at-least-once, so a message may
   occasionally be delivered more than once (e.g. after a reconnect).

   In push mode, do **not** proactively drain unseen messages from `telex inbox` while the bridge is
   live just because status reports unacked backlog: enqueue-mode turns may already be queued behind
   the current turn, and acking them before the visible turn arrives creates duplicate work when that
   queued turn is later delivered. Use `inbox` for diagnostics/recovery (stale bridge, reload,
   backstop/degraded state), not as the normal receive path.

4. **Tear down when done.**

   ```sh
   telex --address <addr> copilot detach
   ```

   This detaches the address and, when it was the last binding, removes the bridge files so
   it will not reload on a later resume. The already-loaded bridge stays live until the next
   supported reload or session end; if `extensions_reload` is available, run it
   once after detach to unload immediately. Ordinary session end is resumable: it
   marks daemon membership idle and clears transient turn-guard state, but preserves
   the session bridge files for startup discovery on hosts that support it.

   To inspect or clean orphaned bridge files from sessions that closed without detach:

   ```sh
   telex copilot gc --dry-run
   telex copilot gc --force
   ```

   GC is conservative: a live bridge heartbeat is kept, and bindings are kept unless you
   force cleanup after verifying the session is gone.

## Sending and replying

Whether receiving through push or pull, **sending is explicit**. To start or
continue a conversation, `telex send` and `telex reply` need your session id --
exactly like `ack`/`handle`, they do **not** read Copilot env vars, and fail closed
with `no session id available` without it.

For every agent-authored operational `send` or new conversation, include a concise,
non-empty `--subject`. The subject is the human/operator scan surface in timelines,
operator views, and message lists, so make it communicate the outcome, requested action,
or topic at a glance rather than repeating an opaque kind or the body's first line. Good
subjects include `PR #123 ready for review`, `CI failure needs repair`,
`Issue #45 blocked on scope decision`, and `PR #123 merged; stand down`.

```sh
telex --address <addr> send --to <peer> --subject "PR #123 ready for review" --body "..." --session "$COPILOT_AGENT_SESSION_ID"
```

On PowerShell use `$env:COPILOT_AGENT_SESSION_ID`. `telex reply` takes the same `--session`
(run `telex reply --help` for its exact flags). Only `telex copilot attach`/`detach` map the
Copilot session id for you; the generic verbs do not.

Replies inherit `Re: <parent subject>` when `--subject` is omitted. That is sufficient when
the parent subject is already useful. If the parent subject is blank, vague, or misleading,
provide a meaningful replacement instead of perpetuating an unhelpful thread title:

```sh
telex --address <addr> reply --to-message <id> --subject "CI failure needs repair" --body "..." --session "$COPILOT_AGENT_SESSION_ID"
```

### Required replies

For push and pull, when a response is requested or you promised to report back,
ack and dedupe by id first. Keep the bridge live or re-arm pull before longer
work. Reply in the original thread before any terminal disposition:

```sh
telex reply --json --address <addr> --session "$COPILOT_AGENT_SESSION_ID" --to-message <request-id> --body "..."
```

Verify exit 0 and the JSON receipt: a new reply `id`, `parent_id` equal to the
request id, the original `thread_id`, `from` your address, `to` the requester,
and `receipt` of `delivered` or `queued-unoccupied`. Both mean durable acceptance.
They report occupancy at send time, not whether the requester was reachable,
woke up or consumed the reply. Only then record the actual reply id and receipt
in the terminal note, for example `--note "reply id=42 receipt=queued-unoccupied"`.

If submission fails or acceptance is uncertain (including a missing or
mismatched receipt), keep the request non-terminal. Use `defer` or `escalate`
with the error, any candidate reply id and the next recovery step. Inspect
`telex read --json --id <request-id> --full` before retrying to avoid duplicates.

## Fallback: no bridge (pull mode)

When a live bridge is unavailable and a restart is unacceptable or liveness does
not verify, use this path for first-time setup or recovery. **Surface that push
is unavailable** rather than pretending the bridge is live. Telex can prepare one
cross-platform, single-shot pull fallback without requiring an agent-authored script:

```sh
telex --address <addr> copilot fallback prepare --description "<what this session is doing>"
```

`prepare` maps `$COPILOT_AGENT_SESSION_ID`, creates a unique owner-private run
directory, and prints JSON containing:

- `run_dir` -- the exact artifact directory for this run;
- `launcher.program` and `launcher.args` -- structured launch data;
- `launcher.command` -- the platform-appropriate command to pass to the task runner;
- the exact `exit.code`, `status.json`, `delivery.json`, `message.json`, and
  `wait.pid` paths.

Preparation does **not** change delivery mode. If the launcher never starts, existing
push remains registered. Repeating `prepare` before `exit.code` exists returns the
same run and launcher instead of creating a competing waiter. Unix launchers invoke
the current telex binary directly. Windows launchers use a Telex-generated
PowerShell file, so the prompt no longer embeds a handwritten platform wrapper.

Run `launcher.command` as one **fully detached** task (`detach: true`). The Copilot
task runner supplies detachment; Telex does not spawn a background process, and you
must not append shell backgrounding or wrap the command in a loop. When the task
actually starts, it:

1. verifies that this is still the station's current run and that the daemon
   supports the atomic fallback transition;
2. refuses to leave a live push bridge unless `prepare --force` explicitly recorded
   an intentional downgrade;
3. clears and verifies push registration, removes this address's bridge binding,
   then enters exactly one `telex wait` using `run_dir`.

Use `--timeout-ms`, `--min-attention`, and `--wake-on-cc` on `prepare` to configure
that wait. `--force` is not a recovery default; use it only when deliberately
leaving a bridge whose heartbeat is still live.

Preparation is not evidence that the waiter started or that a completion wakes
this host. If detached launch is unavailable or refused, report that limitation;
do not substitute a custom polling loop. If wait setup or backend access fails,
report the failure and inspect the terminal artifacts below. Documentation and
source-contract tests prove neither real App wakeup nor bridge loading.

### Process a fallback completion

The task completion notification is only a wakeup. Read `run_dir/exit.code` first;
it is written last and is the durable completion marker. Do not trust the detached
task's reported process exit code.

- **`0` (message):** read `delivery.json` (or flat `message.json`), dedupe by
  message id, then ack the primary delivery:

  ```sh
  telex ack --address <addr> --id <message-id> --session "$COPILOT_AGENT_SESSION_ID"
  ```

  PowerShell uses `$env:COPILOT_AGENT_SESSION_ID`. After processing the terminal
  artifacts, call `fallback prepare` again and launch the next wait before longer
  work. Follow "Required replies" above before recording terminal disposition.
  For `delivery_role: "cc"`, follow the recipient-specific metadata: the observer
  copy is notification-only and does not require the primary recipient's ack or
  terminal disposition.

- **`1` (setup/error):** read `status.json.detail` and stderr. Only
  `already owned at epoch` identifies a lease conflict. After abrupt loss,
  check `telex --backend <backend> --address <addr> --json status` on the
  original store (omit `--backend` for implicit SQLite). Match
  `lease.owner_instance_id` and `lease.lease_epoch` to the known predecessor.
  With `daemon_status_available: true`, `daemon_member_present: false` and
  `durable_lease_live: true`, attendance is suspended. Recheck status within
  a bounded deadline. Stop and report a foreign or ambiguous owner, epoch
  change or timeout. Never force takeover, change identities or rely on sleep.
  Only after verified expiry or handoff, if still authorized for pull,
  reattach the original station, inspect its inbox, prepare a new fallback
  wait and ACK its matching delivery. Do not revive a withdrawn station or
  run a pull waiter alongside push. Diagnose other exit 1 errors separately.
- **`2` (idle timeout):** prepare the next run if the station should remain reachable.
- **`3` / `4` (daemon gone/hung):** repair the daemon, then prepare the next run.
- **`5` (presence ended):** inspect `telex --address <addr> status`. If
  `delivery_mode` is `push`, do not re-arm pull. If it is `pull`, re-attach/prepare
  only if the station should still be attended. If no active member/mode is
  reported, the station is stopped; leave it stopped unless the workflow still
  requires attendance.
- **`6` (delivery-quarantined):** read and preserve `status.json.quarantine`,
  not `message.json`/`delivery.json`. The historical delivery could not fit the
  frame limit; do not ack the undelivered message. If `may_continue` is true and
  attendance is still required, explicitly call `fallback prepare` for the next
  single-shot run so later deliveries can progress. Otherwise report the
  quarantine condition before continuing.
- **`7` (backend-unavailable):** inspect and report `status.json.detail`; backend
  recovery was exhausted. This is not delivery, idle timeout or daemon death.
  Re-arm only after recovery, using `fallback prepare`. Older peers may report
  the backend failure as exit `1`; inspect the error detail rather than treating
  it as success. See the [exit-code reference](https://lossyrob.github.io/telex/reference/exit-codes.html)
  for recovery-capability compatibility.

If a task completion arrives but `exit.code` is absent, inspect status before
launching anything: a live waiter means the original run is still active. Otherwise
run `fallback prepare` again; it returns the same unfinished run so its generated
launcher can be retried. Duplicate launcher starts are rejected without overwriting
the active run's artifacts.

### Switch modes and stop

Status separates configured delivery from health:

- `delivery_mode: push` -- on-deliver push is registered;
- `delivery_mode: pull` -- Copilot is in pull-fallback mode (a live waiter is shown
  separately by `live_waiters_count` / `station_health`);
- `delivery_mode: conflict` -- version-skew/race tripwire; stop one mechanism before
  continuing.

The daemon rejects a waiter while push is registered and rejects push registration
while a waiter is live. To return from fallback to push, first choose a loading
path: an already-loaded, live bridge, a supported live loader, or startup discovery
with an acceptable App session restart. Then stop pull before provisioning:

```sh
telex --address <addr> station stop --session "$COPILOT_AGENT_SESSION_ID"
telex --address <addr> copilot attach --copilot-bridge --description "<work>"
```

For the App installer path, install before the attach command above; if the
name already exists, follow the session installer's recovery restrictions.
Use the supported live loader if needed, or restart the App session and run
`copilot resume` for startup discovery. Then verify bridge liveness with
`--json status` as above. If liveness does not verify, return to the prepared
pull fallback; do not claim push is attended. Do not leave working pull for an
unavailable live loader or an unacceptable restart.
To end fallback without returning to push, run
`station stop` and do not prepare another run. Never wrap fallback launchers or
`telex wait` in an infinite shell loop.

## Monitor a PR or other durable condition

Start with `telex --json watcher inspect`, not a new runtime. For an explicit
installation put `--record PATH` after `watcher` on every command. Check
`result.value.installation.management` and `result.value.state`. On a managed
installation, `telex watcher register FILE` handles authorized startup and
reuse. After reboot an enrolled Watcher cannot wake agents until daemon
demand and Watcher readiness. Use the guarded service recovery above for
an eligible scope. Report a stopped or exhausted role; do not replace it.
An externally managed installation needs its existing operator-run
owner. If verification fails, report it rather than starting another copy.

For Windows GitHub PRs, check `telex watcher list` first. Keep legacy watches
on their original command through completion. For new watches use `watch_pr.py`
and `github_pr_detector.py` from `telex-watcher/field-validation/github-pr` in
a trusted persistent directory outside the session. The scripts are not bundled;
see `telex skill` for discovery and the command. Pin the URL host,
expected login and approved gh profile. Never forward tokens or switch accounts.
Only `access: verified` proves a fresh scheduled target read. If unverified,
check the attempt, guide the user through the README's interactive sign-in
steps if needed, then rerun the identical command. Do not infer access from
registration, sender health, a previous success or your own shell's login.

Use one stable watch ID per subscription and your own Telex address as
`target`. See `telex skill` for registration fields. For a PR include CI
failures, submitted reviews, top-level comments, inline threads and merge;
do not filter out attributed reviews posted through the author's account.
Keep credentials out of registrations. Check `telex watcher show ID`,
`health ID`, `attempts ID`, `events ID` and actual inbox delivery. A durable
watch does not replace the bridge or pull delivery path for the recipient.

After an uncertain registration, inspect by ID and retry the identical
managed registration, not a new watch. Use `telex watcher pause ID`,
`update ID FILE` and `resume ID` for changes. Keep monitoring through merge,
then `telex watcher remove ID` for your watch only. Never shut down the shared
owner as part of session cleanup.

## Watch a local session group for stalls

Use one ordinary Watcher v2 watch to wake a group's root when its active members
have stopped progressing. This is opt-in, same-machine and same-user only.
`telex copilot stall-detect` is the detector: Watcher supplies its v2 request on
stdin and receives one v2 result. Do not write a log parser, detector script or
session-owned polling loop.

### Create and maintain membership

The root creates an absolute, private group directory and one
`<local-session-id>.json` file per member:

```json
{
  "schemaVersion": 1,
  "sessionId": "local-session-id",
  "address": "project:example/worker:one",
  "state": "active",
  "reason": "Working on the assigned item"
}
```

Use the **local Copilot CLI id**, available to that member as
`COPILOT_AGENT_SESSION_ID`, not the App session/project id. The filename must match
`sessionId`. Keep the local-id-to-App-id mapping in the root's coordination
context, outside these strict records. The root owns file creation/removal,
session identity and distinct Telex addresses; members change only their own
`state` and optional `reason`, preserving the other fields.

| Member state | When to use it |
| --- | --- |
| `active` | The member is expected to make progress; only active members count. |
| `parked` | A planned wait has a known wakeup, including a Watcher watch, App automation, or background shell/agent. Record what will wake it. |
| `operator-held` | Progress requires an operator decision or gate. Record the question/gate. |
| `done` | The member's assigned work is complete; the root can remove its file when it leaves. |

Before ending a turn to wait on a background shell or agent, set your own state
to `parked` with a reason. Return to `active` when woken to resume work. If rung
while legitimately waiting, reply with what you are waiting for and stay parked.
Background work is **unobserved** by this detector; both event kinds explicitly
carry `backgroundWork: "unobserved"`. The App can also show idle while background
work runs, so confirmation alone does not replace the member's parked state.

Write a temporary non-`.json` file in the same directory, then atomically replace
the member file. Never truncate it in place. Records are strict JSON: no extra or
duplicate fields. Limits are 32 members, 4096 bytes per record, 64 total directory
entries (including temporary files), and 256 UTF-8 bytes each for address/reason.
Addresses must be distinct and contain no whitespace/control characters.
Membership ids are 1-128 ASCII letters, digits, hyphens or underscores.

### Register the watch

Start from the root's **existing running Watcher installation**. Obtain the
trusted absolute `telex` and `telex-watcher` executable paths from its installation
record, along with registry, backend profile, send-only sender and cadence.
The supported [Watcher installation and launch bootstrap](https://lossyrob.github.io/telex/guides/watcher-installation.html)
creates that record and documents its runtime environment, shutdown and rollback.
Read an explicit operator-supplied absolute record path, otherwise exactly
`<config root>/watcher/installation.json`: config root is `TELEX_HOME` when set,
otherwise `~/.telex`. Verify using `installation.ps1` beside the record; bootstrap
installs that owner-only, hash-recorded copy, so no checkout path is needed.
Discovery does not require credential values in the root's shell. If missing, unreadable,
invalid or unsupported, stop and point to the bootstrap; do not search elsewhere.
Bootstrap inputs go to the operator through `ask_user`; never guess a path,
credential or default profile. Use the backend holding members' addresses and
absolute paths in profile configuration. Watcher attaches the distinct sender
send-only on registration; empty-runtime readiness does not prove that attachment.

The root's address receives Telex turns through either a live **Copilot bridge
push** path or the documented **pull fallback** (`telex copilot fallback prepare`)
when the host cannot load the bridge. Keep these modes distinct: push has no
waiter; a pull wait completes once and needs explicit re-arm. Fallback preparation
alone is not root-delivery proof. Follow the corresponding delivery procedure
above before relying on the watch.

The per-group choices are group directory, root address and grace period. The
template below copies the installation values into the exact shipped v2 fields;
backend, registry and cadence each have one source. Choose a new permanent
lowercase watch id; removed ids cannot be reused. The record supplies cadence; this example uses a 30-second timeout, allowing the detector's 15-second observation
budget plus startup. Set `pollIntervalSeconds` to the registration's interval
(the detector default is 30); grace is required and ranges from 1 to 86400 seconds.

Run this inline template in **PowerShell 7.4+**, replacing the angle-bracket values:

```powershell
$ErrorActionPreference = 'Stop'
$configRoot = if (Test-Path Env:TELEX_HOME) { $env:TELEX_HOME } else { Join-Path $HOME '.telex' }
$recordPath = Join-Path $configRoot 'watcher/installation.json'
# Replace recordPath only when the operator supplies an explicit absolute path.
$installationTool = Join-Path (Split-Path -Parent $recordPath) 'installation.ps1'
if (-not (Test-Path -LiteralPath $recordPath -PathType Leaf) -or
    -not (Test-Path -LiteralPath $installationTool -PathType Leaf)) {
    throw 'Watcher installation is missing; follow the Watcher installation bootstrap guide.'
}
$installation = (& $installationTool -Action verify -RecordPath $recordPath) | ConvertFrom-Json -AsHashtable
$groupDirectory = '<absolute group directory>'
$rootAddress = '<root Telex address>'
$graceSeconds = 300
$telex = $installation.telexExecutable
$watcher = $installation.watcherExecutable
$registry = $installation.watcherRegistry
$backendProfile = $installation.backendProfile
$sender = $installation.sender
$watchId = '<new permanent watch id>'
$pollSeconds = $installation.pollIntervalSeconds
$registrationFile = Join-Path $groupDirectory 'stall-watch-registration.txt'
$registration = @{
    schemaVersion = 2
    id = $watchId
    command = @($telex, 'copilot', 'stall-detect')
    intervalSeconds = $pollSeconds
    timeoutSeconds = 30
    backendProfile = $backendProfile
    sender = $sender
    target = $rootAddress
    environmentAllowlist = @($installation.environmentNames)
    parameters = @{
        groupDirectory = $groupDirectory
        backendProfile = $backendProfile
        watcherExecutable = $watcher
        watcherRegistry = $registry
        graceSeconds = $graceSeconds
        pollIntervalSeconds = $pollSeconds
    }
}
$registration | ConvertTo-Json -Depth 4 |
    Set-Content -LiteralPath $registrationFile -Encoding utf8NoBOM
& $watcher --registry $registry --json register $registrationFile
if ($LASTEXITCODE -ne 0) { throw 'Watch registration failed; inspect the error before retrying.' }
& $watcher --registry $registry --json show $watchId
```

This writes registration data, not a detector/wrapper script. Its `.txt` suffix
keeps it out of the membership scan. `workingDirectory` is captured from the
registration command's current directory. Allowlist `TELEX_CONFIG` and credential
environment names too if that installation uses them; values come from the
runtime's launch environment, not this registration shell. Do not put secrets in
parameters. The detector uses its explicit backend profile, ignoring `TELEX_DB`
and global database overrides.

Inspect `status $watchId` and `attempts $watchId` through the same Watcher binary
and registry to confirm that attempts are running. Registration alone does not
prove monitoring is healthy. The detector excludes exactly its own watch from
wake sources; every other active watch targeting a member counts, even if it
depends on another idle member. An empty/no-active-member group is not stalled.

### On a stall or attention advisory

1. Ack the delivered Telex message and dedupe by message id before handling it.
   Verify its registered sender/store and watch id; read the snapshot's membership,
   classifier reasons, activity timestamps, message counts, watch ids and background
   uncertainty. Events are once per unchanged episode, not repeated reminders.
2. **Before acting, call the App's `get_sessions_status`.** Map the snapshot's
   local ids to the App ids in the root's context. Recheck busy members, open
   questions, planned waits and already-completed work. Never assume these two
   kinds of session id are interchangeable.
3. For `copilot.group.stalled`, diagnose the confirmed lack of progress, then ring
   the affected members with a concrete next action or a request for their wait
   reason. Use the App's `send_session_message` for a not-loaded session that needs
   resuming; an unattended Telex address can retain a message without waking it.
   For an attended member, Telex `send` is also suitable: include a meaningful
   `--subject` and the root's explicit `--session`.
4. For `copilot.group.attention-needed`, the snapshot is **degraded, not a stall**.
   After App confirmation, inspect the named unknown members and their reasons;
   ask them what stopped progress or what they are waiting for. Do not declare
   them idle or restart their work based on this advisory. Quiet unknown evidence
   older than grace can trigger it; missing evidence may remain degraded silently.
5. A legitimately waiting member replies with its wait reason and stays parked;
   a member resuming work returns itself to active. The root changes membership
   identity/removal only. Record the diagnosis and terminally disposition the
   event with `handle`, `reject` or `close` as appropriate.

Known idle/not-loaded members with no observed wake source must remain unchanged
for strictly longer than grace before a stall event. Busy and operator-waiting
members prevent a stall; unknown is never idle. Membership changes or new activity
(other than usage accounting) start a new episode. Duplicate transport delivery
still needs message-id deduplication.

### Degraded does not mean healthy silence

A failed observation emits no stall event and does not advance detector state.
Use the same Watcher registry's `health $watchId` and `attempts $watchId`:
`diagnosticCategory: "detector-degraded"` needs inspection, not an assumption that
someone is busy. Inspect `attempts` and `latestFailure` for the bounded,
redacted stderr tail: at most 4096 UTF-8 bytes including `[truncated]`.
Unavailable or historical capture is `null`; captured empty stderr is `""`.
Redaction covers configured sensitive environment values, not arbitrary
provider text or unconfigured credentials. Review excerpts before sharing.

Check membership limits/format, local session ids, backend/environment access
and the running Watcher management endpoint. Inspect the member's inbox using
the same backend, including consumed history (`inbox --all`, newest 50 by default); use
`export --address <addr>` to review older disposition history.

While observations are unavailable, show monitoring coverage as incomplete and
use App inspection. Keep the existing routing identity and message history.
Do not mark active work parked/done merely to suppress degradation.

The [group stall guide](https://github.com/lossyrob/telex/blob/main/docs/guide/src/guides/copilot-stalls.md)
has a member-update example and the root's status-view checklist.

## Version and compatibility

The header printed above this document reports the installed `telex` version and
source build identifier, the Copilot **bridge protocol** version, and the **minimum
compatible plugin** version. `telex --version` also includes the build identifier,
and `telex --json version` exposes it as `version.build_id`. Official release builds
are gated so this value equals the release commit; source builds without Git metadata
may report `unknown`. Git fallback is used only for a standalone Telex checkout whose
Git top-level is the manifest directory, never from an unrelated ancestor repository.
The identifier is diagnostic, not cryptographic provenance.

If the drain hook reports plugin/binary skew, use `telex --json version` to inspect
`version.current_exe`, plus `Get-Command telex` on Windows or `command -v telex` on
POSIX, and confirm the versioned launcher wins PATH precedence over stale shims such
as a Cargo-installed copy. Reinstall the plugin and binary from the same release,
then restart Copilot. If intentionally rolling back the binary, roll back the plugin
to the same release first. `TELEX_COPILOT_DRAIN=off` is a temporary escape hatch,
not a completed repair.

If your plugin is older than the minimum, `telex copilot skill` prints a compatibility
warning: update the plugin (or the binary) rather than trusting stale instructions.
You can force the check explicitly:

```sh
telex copilot skill --plugin-version <your-plugin-version>
```

## Syntax is owned by the binary -- run help before using details

This document describes the workflow; the **exact** flags come from the installed
binary. Before relying on specific syntax, run:

```sh
telex --version
telex --json version
telex copilot skill
telex copilot --help
telex copilot attach --help
telex copilot resume --help
telex copilot detach --help
telex copilot fallback --help
telex copilot fallback prepare --help
telex copilot gc --help
telex copilot session-state --help
telex copilot stall-detect --help
telex ack --help
telex handle --help
```

Use `telex <core-command> --help` (e.g. `telex send`, `telex status`, `telex wait`) for
the generic pull/send/status commands.
