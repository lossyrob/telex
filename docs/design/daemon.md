# Telex Daemon — Normative Contract (the local exchange)

## Status

**Normative design specification.** This document is the contract that `daemon-core`
and the downstream local-daemon nodes implement against. It is the authority for the
local-daemon architecture: the IPC/membership protocol, the authorization model, the
server-side lease-epoch fence, the lifecycle contract and Status surface, session
identity and explicit membership, the liveness model, and the minimal upgrade floor. Where this
document and prose in [DESIGN.md](DESIGN.md) differ on a mechanism, **this document
governs the mechanism** and DESIGN.md governs the framing.

The decisions behind this contract are recorded in [DECISIONS.md](DECISIONS.md) as ADRs.
Design assumptions and the conditions under which a decision should be revisited are in the
[Design assumptions and revisit conditions](#design-assumptions-and-revisit-conditions)
section.

This is a **design** document. It specifies contracts and invariants; it does not ship
code. Concrete struct/SQL/wire shapes below are normative *shapes* (names, fields,
types, ordering invariants), not final source.

## 1. The local exchange

The **local exchange** is one auto-spawned, single-instance, per-user supervised daemon that
owns presence and transport for a user's telex addresses. In the telex metaphor it is the
switching center that connects **stations** to **telex numbers (addresses)**: it owns the
backend connection(s), the poll/LISTEN-NOTIFY loop, the durable delivery buffer, the attendance
registry, the lease heartbeat (the single writer of liveness), the IPC endpoint, and pid-watch.
It keeps two distinct jobs — *presence/liveness* ("address A is attended by a live agent") and
*delivery transport* (poll/buffer/push one message to a waiter) — in one supervised place rather
than bound to an ephemeral per-session process.

Sessions do **not** run a resident process; they perform **one-shot** verbs against the
exchange. A **station** is **a registration in the local exchange**: the durable lease row plus
the in-exchange attendance record that says "this session attends this address." `attach`
creates the registration; `wait` blocks for one delivery against the exchange; `detach` removes
the registration. (See [Verbs](#15-verbs-cli-mapping-and-the-single-source-skill).)

```text
  session A (one-shot verbs)        session B (one-shot verbs)
        |  attach / wait / detach          |
        +-------------------+--------------+
                            |  local IPC (daemon-scoped endpoint)
                   ┌────────▼─────────┐
                   │  local exchange   │  one per (user SID, config root, protocol-major)
                   │   (telex daemon)  │  presence + transport, single lease writer
                   └────────┬─────────┘
                            │ backend driver (single writer of liveness)
                   ┌────────▼─────────┐
                   │ SQLite / Postgres │  durable leases + deliveries
                   └──────────────────┘
```

Presence — "is address A *actually* attended by a live agent?" — is the one question the
exchange cannot answer for free; it concentrates the answer in one place and makes it
recoverable (the authoritative sessionEnd hook + a negative-only loader-pid watch + an
idle-TTL backstop). Crucially, liveness in this model is a **non-destructive UX dial** (release
waiters + mark a station idle), never a correctness gate: a station's membership and durable
message buffer persist regardless, so a wrong liveness call costs at most one waiter re-arm,
never data loss.

## 2. Daemon singleton identity and auto-spawn

### 2.1 Singleton identity

The exchange is a singleton keyed by **`(user SID, config root, protocol-major)`**:

- **user SID** — the OS security principal (Windows SID; uid on Unix). Per-user, never
  globally user-wide-across-accounts.
- **config root** — the effective `TELEX_HOME` / config directory in force. Distinct
  config roots (e.g. test vs real) get distinct exchanges.
- **protocol-major** — the major version of this IPC protocol. A protocol-major bump
  runs a *separate* singleton so an old client and a new daemon never share an endpoint
  with incompatible framing.

Backend/store identity is **not** part of the singleton key. One exchange serves
**multiple stores** (multiple SQLite files and/or Postgres backends); clients pass store
identity explicitly on every request (`store_key`, see [§6](#6-ipc-protocol)). This is
why the endpoint is daemon-scoped, not address-keyed (superseding the address-keyed
`ipc.rs` endpoint).

The endpoint name embeds a hash of the singleton key:

- Windows: `\\.\pipe\telex-daemon-<H>` where `H = short_hash(user_SID, config_root, protocol_major)`.
- Unix: `<run_dir>/telex-daemon-<H>.sock`.

On Windows the endpoint is a named-pipe kernel object, not a path under `run_dir`; `run_dir`
stores authority artifacts such as `daemon-<H>.cap` but does not define the rendezvous. On Unix
the socket is under `run_dir`, so the Unix default is load-bearing for singleton rendezvous
compatibility and is intentionally not "aligned" with the Windows local-app-data default.

### 2.2 Auto-spawn (connect-or-spawn) and the spawn-lock

Launch authority depends on the operation, not on whether it uses IPC.
This matrix describes the **portable** client. In a managed scope, operations
that could start a private daemon may instead request the verified Windows
task on a missing peer. They must never start a private daemon, enable the
task, undo withdrawal or replenish a spent budget. Existing-peer-only
operations and inspection do not request activation.

| Operation | Portable behavior |
|---|---|
| `attach`, `station takeover`, `daemon reconcile` | Connect or start. Takeover still needs transfer evidence; reconcile does not create an intent. |
| Copilot attach/resume, push handler fencing, fallback registration | Can start through attach, fencing or registration. Status, detach and a deferred-push drain alone do not start. |
| Windows session recovery at an enabled hook boundary | Can start only after a previously armed binding passes the recovery checks. A hook that also drains can therefore indirectly start a portable daemon. |
| Application Client attach and authorized reconciliation | Application registration can start the selected daemon. Ordinary status, detach, send, reply and receive requests do not. `reconcile_and_send` can reach registration through reconciliation. |
| `wait` and `ack` | Connect to an existing peer. After a disruption they can reconnect within grace and try a recovery registration against a replacement. The production connector does **not** spawn. |
| `send`, `reply` | Existing peer only. An eligible `NeedsAttach` can cause a recovery registration and a retry, not a private launch. |
| `detach`, `station stop`, daemon and station status, offline intent inventory | Do not start a daemon. A station stop only releases the addressed session's membership. |

The portable attach path is:

0. **Authenticate the server first.** On the connected endpoint handle, verify the server's
   process identity (client-side server-auth, [§7.2](#72-os-level-trust-boundary-mr5):
   `GetNamedPipeServerProcessId` + PID/start-time/SID/canonical-exe on Windows, connected-socket
   `SO_PEERCRED` + the same checks on Unix) **before sending `Hello` or any metadata**. A
   server that fails this check is rejected without disclosing `store_key`/`session_id`.
1. Try to connect to the singleton endpoint and complete the [Hello handshake](#6-ipc-protocol).
2. On success → use it.
3. On an eligible failure (not a rejected identity or incompatible peer), try
   to start the daemon and **retry connect-and-Hello** until `HelloAck`
   completes within the readiness window ([§2.3](#23-readiness-ack)) — this `HelloAck`
   **is** the readiness ACK; no out-of-band readiness signal exists. (The client-side
   server-auth of step 0 re-runs on each connect attempt, including against the
   just-spawned daemon.)

The **spawn-lock** is an OS-level mutual exclusion that prevents a thundering herd (N
sessions first-using the exchange at once spawning N daemons): the canonical mechanism is
**bind-the-endpoint-as-the-lock** — exactly one process can create/bind the named pipe /
unix socket; the winner becomes the daemon, losers fail the bind and **retry connect**.
A lockfile (`<config_root>/daemon.lock`, advisory + pid + start-time) MAY supplement it
for spawn bookkeeping, but the endpoint bind is the authority. A stale endpoint (bind
succeeds because the prior daemon died) is the normal respawn path.

### 2.3 Readiness ACK

The spawning client must not race the daemon's startup. A successful authenticated
`HelloAck` proves exchange connectivity, **not** backend reachability, completed
reconciliation, attendance or delivery (see [§14.3](#143-crash-recovery-and-re-attach)).
A connecting client treats "endpoint exists but Hello does not
complete within the readiness window" as not-ready and retries within backoff.

### 2.4 Managed ownership

The auto-spawn path above is the **portable** default. The Windows implementation
of ADRs 0058 and 0059 supports [verified Windows x64 enrollment](../guide/src/guides/operating.md#verified-windows-enrollment)
from 0.4.0 RC10 and for exactly 0.4.0 stable. Isolated paths are the default. The ordinary
account layout additionally requires `--existing-user`. For migration,
`rollback --offline-from TAG --version TARGET` holds exclusive selector
admission and the endpoint through publication without draining or launching
a peer. Enrollment reacquires the endpoint; a late owner blocks registration.
Starting with RC2 the same Windows x64 RC gate also permits explicit Watcher
enrollment. RC4 and older require offline migration. After
removal, offline selection with `--watcher-record` uses the existing
portable handoff journal with an absent owner required on both sides.
Upgrading Telex does not enroll a user, register a
task or adopt a running daemon. Either the private scope directory or its
matching install-root index prevents portable startup. The selected daemon
image determines which index to check, even for a separate application client.
Moving the directory aside is not an uninstall. A different home may still
use the installation portably. The private record lives under
`managed-runtime/<singleton hash>`; the hash includes SID, canonical home
and protocol major. The install index is also compared against the major.
The same installation root permits only one native enrollment.

`daemon status` reports `mode` (`portable`, `managed` or `unknown`) on Windows. Managed
refusals in JSON mode include `ok: false`, the mode and a stable `reason`:
`managed_owner_required`, `managed_restarting`, `desired_stopped`, `restart_exhausted`,
`conflicting_enrollment`, `peer_mismatch`, `managed_stop_required`, `switch_pending`,
`repair_required`, `superseded` or `unverified_index`. An unverifiable index reports `mode: unknown`,
not confirmed managed or portable ownership. `service status` can report
`activation_due` when an enabled, desired-running task has no verified
supervisor. This calls for agent action, not a scheduled retry. A portable
`registration: records_absent` with `task: Unverified` does not rule out an
orphaned native task.
An unreadable enrollment is not permission to switch to portable mode.
Attach-capable clients retry an existing peer within the readiness budget.
`managed_restarting` follows bounded peer retries. `switch_pending` returns
immediately; the caller may retry within its own deadline. A scheduler Run
failure reports retryable `activation_unconfirmed`. An ineligible host
(`activation_host_ineligible`) or unavailable background profile
(`activation_profile_unavailable`) requires intervention. None of these
reasons authorizes repeating an upgrade. Application Client registration
reports a `RejectedBeforeAcceptance` with the same code and retryability.
An eligible registration can request the verified task, never a private
launch. For a permanent refusal, inspect the service before requesting
recovery. A pre-acceptance refusal does not resolve an earlier uncertain send.
With no existing daemon, an initial pull wait ordinarily exits 3. During a
handoff it may reconnect within its own grace. Permanent managed refusals
such as `desired_stopped` and `restart_exhausted` return exit 1 with a reason
for wait and ACK. Neither operation starts a daemon or resolves an ambiguous ACK.

**Scope-wide stop requires explicit intent.** Legacy `daemon stop --drain`
and the generic admin-authenticated `Drain` cannot change managed intent, even
if no daemon is running. The latter returns `ManagedStopRequired`. The service
operator first persists withdrawal, revokes launch permission and advances
the generation. For a live child, `ManagedDrain` requires the admin capability,
that withdrawn generation and the admitted child instance. A new verb, not
an optional `Drain` field, avoids an old peer silently treating this as a
portable stop. There is no downgrade retry. This separates session cleanup
from deliberate downtime, not mutually untrusted agents under the same SID.
A selector handoff must preserve desired state and cannot borrow this stop.

The portable contract for future native adapters is:

- **Enrollment is not liveness.** Bind a private record to the host, singleton,
  config file, runtime directory and strict installed-current selection. A
  missing record inside an enrollment directory, changed target or unverifiable
  owner is a refusal. Clients may connect to a proven peer but never start a
  private daemon as fallback. `daemon status` projects desired state, generation,
  selected pin, observed supervisor PID and exhaustion separately from the
  authenticated daemon response. No admin capability or launch permit is shown.
- **Serialize and fence.** Elect a single supervisor with a process-held lock.
  Under a separate transition lock, check generation and desired state, charge
  an attempt and issue a single-use permit. The selected child independently
  checks bootstrap admission and consumes that permit under the same transition
  lock through endpoint publication. The existing endpoint and store locks
  remain authoritative. Stop advances the generation and revokes pending launch
  before drain, even if the drain fails. A failed drain requires inspection.
- **Monitor the exact process.** On activation verify the selected image, OS
  peer, HelloAck, instance and authenticated status before recording supervision.
  Keep a PID/start-time-bound exit watch, not a selector lock. Loss of the
  supervisor does not prove child death. Never replace an unresponsive live
  owner or launch on ambiguous discovery.
- **Bound recovery.** On proven exit, check withdrawal, wait 100 ms and recheck
  under the lock. Three unsuccessful launches or observed early exits latch
  exhaustion. After ten seconds from authenticated readiness, the
  supervisor must observe the same process handle still unsignaled before it
  clears the durable charge count (`charged_starts`). A delayed exit observation
  or time spent offline never restores credit. The last failure distinguishes
  `observed_exit`, `startup_timeout` and `startup_unconfirmed`. A timeout
  does not prove a crash or authorize replacing a live process. After fixing
  the cause, an explicit `service start` clears the exhausted budget of an
  enabled registration. Client retries, login and owner replacement never
  reset the budget. A surviving child is adopted without a refund.
  Native activation has a five-second readiness deadline. This does not
  extend client reconnect or Watcher budgets.

**Windows validation.** In a disposable non-elevated user account, use
the selected versioned CLI and the same home, configuration and runtime paths
for every command. `service preview` shows the action without registering it.
Stop any portable owner before `service install`. Installation reserves the
scope, then creates a disabled `Telex-<random ID>` task. `service enable`
enables demand start and requests immediate startup. `service start` only
starts an enabled registration. Both wait for authenticated readiness and a
live supervisor of the requested generation. While the old task exits,
`IgnoreNew` can discard a demand start. The CLI retries at one-second
intervals within its 15-second startup window; a request is not proof of launch.
Agents use `service start --expect-generation N` with the generation from
`service status`. This rejects stopped, disabled or superseded intent before
recovery and checks again after pending handoff reconciliation. An explicit
unguarded start remains the intentional way to reverse a service stop.
All agents share one guarded budget reset per unresolved crash loop.
The same transition that advances the generation persists `agent_reset_used`.
Another exhaustion refuses guarded start with `agent_recovery_exhausted`,
even for a fresh observation. A verified stable run or explicit operator
reset clears it. Contract v3 requires `journal: direct-succession-v3` on
enrollment, candidate metadata and managed receipts. Enrollment requires
`succession` even when null. The v2 `offline-rescue-v2` record and its strict
readers are not upgraded in place. Disable, settle if applicable, and remove
using the original CLI before offline replacement and fresh enrollment.
Use the same offline procedure to return to a v2 entry. A reader from the
other contract can report `conflicting_enrollment` / `unverified_record`;
check the reader version before concluding the record is damaged. An inaccessible task
(`task_inspection_failed`), a scheduler
outage (`activation_unconfirmed`) and an externally disabled task
(`task_disabled`) are not proof of a corrupt enrollment.

The action executes the fixed versioned CLI directly with an enrollment ID,
not a shell command. It restores the private scope rather than a terminal's
environment. Task Scheduler uses the user's interactive token without stored
credentials, at least privilege, **on demand by default**. Creation and
inspection require no scheduler restart policy and no triggers except for
the separately enrolled `--recover-on-login` choice: one enabled, same-SID
logon trigger without repetition, delay, expiry or catch-up. Its action
shares demand's generation check, owner election and existing retry limits.
The task ignores overlapping activations, requests priority 5 (normal),
runs on battery, has no execution
time limit and does not wake the computer. After a reboot or loss of the
supervisor, an agent can request startup. There is no pre-login,
post-logout or sleep guarantee.

The owner rechecks the generation at least once per 500 ms wait interval, even
after stability. If withdrawal is interrupted before drain, the old owner
relinquishes its election and a new generation can adopt the surviving child.

`service status` distinguishes the native task, registration phase, entry
identity, desired state, exhaustion and peer authentication. A 500 ms peer
probe timeout returns nonzero with the registration details and `timeout`,
not a claim of absence. `service stop` withdraws restart
permission across later client requests. `service disable` also disables the task.
`service remove --restore-portable` requires a disabled, quiescent registration
and preserves the installation and user data. A failed registration stays
inert; inspect it and explicitly remove it before retrying. A missing or
changed task is not automatically repaired. If ownership cannot be verified,
inspect the discrepancy rather than deleting a same-named task. If the entry
image is missing or changed, do not run the suspect launcher. From a trusted
standalone CLI outside a versioned layout, set `TELEX_INSTALL_ROOT` to the
original root and use the original private scope. Disable and removal still
check the root identity, scope, task owner, permissions and definition; they
do not require the lost image to run. While enrolled,
the preview refuses GC, unverified sources and incompatible selector changes.
Only the authenticated managed handoff may upgrade or roll back.

**Fixed enrollment.** RC10 and subsequent 0.4.0 candidates and exactly
0.4.0 stable require a public release matching the running tag and release
channel, hosted workflow attestation, both signatures and a matching
installed bundle before registration. The owner-private index records
`fixed_anchor` (archive digest and login choice), not the legacy upgrade
grant. Activation requires the original manifest digest and CLI hash;
the 24-hour proof is for enrollment only. These entries refuse managed
upgrades. Disable and remove using their own versioned entry before an
offline transition. The enrollment journal is unchanged.

**Legacy RC selector handoff.** The enrollment version remains the fixed recovery
entry, separate from the selected daemon. Retain that entry and its launcher.
Only legacy signed Windows x64 RC5 through RC9 builds can opt in.
Before maintenance, run `service verify-anchor` from the independently
verified, extracted release. It checks the public tag, archive checksum,
workflow attestation and both signed programs without contacting the service.
Its proof is valid for 24 hours in that scope. Per ADR 0025, the home
identifies the user scope but keeps its inherited permissions. Evidence
lives under `run/verified-anchors` on local storage. Both directories
require protected owner-private ACLs, and the runtime path's ancestors
must not allow another user to replace the directory. Use `--existing-user`
consistently for the default layout. `service preview --allow-upgrades` and
`service install --experimental-windows --allow-upgrades` check the installed
bundle offline. Watcher enrollment is separate. Without `--allow-upgrades`
the task serves only its original selection, even if a proof appears later.
`service status` reports the recorded `allow_upgrades` choice.

Changes to
the enrollment record, launcher, managed IPC or Watcher grant contract
require a new `managedRuntime.version`; a candidate must advertise the
entry's exact contract and support both explicit drain and Watcher grants.
The updater verifies the archive's GitHub release workflow, ref and digest
before extraction, checks Windows trust on each held program, and binds
the immutable installed manifest to its private receipt before switching.
Managed staging holds shared selector admission so existing guards can poll.
The switch requires IPC 1.7 with `managed_handoff_v3`. Ordinary clients need
neither the new minor nor the optional capability.

Before publishing a plan, the requester verifies the enrolled Watcher and
refuses pending sends (including removed watches), active attempts, pull waits
and unsupported recipients. The daemon checks each active recipient's exact
push handler, live lease and unlimited guard. Send-only members need no guard.
`ManagedHandoffPreflight` returns a digest bound to the operation, daemon
instance, ordered bindings and guard identities. The requester rechecks it
under selector exclusion. At drain the daemon checks the same digest again
and closes admission before releasing leases. A guard suspended for that
operation proves continuity only, not delivery.

The requester durably publishes `pending_switch` before draining either role,
under a single writer lock. `ManagedHandoffV3` is authenticated and addressed
to that operation and child, not a withdrawal. `current` is the commit point.
On requester death the OS releases the writer lock. The foreground owner
or the next explicit `service start` reconciles either the original selection
or the approved target, including the original Watcher registry and pins.
It does not switch a second time. `last_switch.committed` reports that
decision, not readiness. An explicit stop supersedes activation on either
side. `service settle` can finish a pending handoff offline even after
withdrawal. An explicitly named compatible rollback can also take a vacant
election and endpoint when both roles are proven offline. Neither command
changes desired state, task enablement or crash accounting, or starts a role.

A confirmed maintenance drain retires only the current launch charge for
each exact owner, never previous failures. The Watcher has its own budget.
The supervisor checks the runtime identity and process start time before
reporting `startup_confirmed`; this is not evidence of current delivery.
An unconfirmed exit earns no credit.

**Direct daemon succession (not guard activation).** The private enrollment
tracks one operation for at most 90 seconds from acceptance, measured by
Windows uptime under the same live supervisor. `planned` allows suspension
only. Only the requester can record `drained`, after the authenticated
maintenance ACK and exact process exit. Expiry alone retires the link, not
the switch. A competing service start must win the owner election before
settling an abandoned operation. If the requester disappears, settlement of the
old selector drops the link; settlement of the approved target can advance
only a confirmed drain. Settlement, first launch permit and admitted child
each update the link in the same atomic write as the corresponding enrollment
change. A failed first launch, owner loss, withdrawal, repair or later restart
cannot renew that authority. Online rollback needs a new operation.

Independent readers must already have pinned the predecessor. They check
scope, generation, both selection identities and manifest digests, operation,
permit and the exact admitted instance, PID and start time. They wait for
supervisor confirmation, authenticate the selected peer without launching,
then recheck authority after asynchronous work. A pre-drain abort can return
the same authenticated peer. Pending and transient retry results provide no
coverage and do not extend the deadline. Use `Pin::probe` on every poll,
including after a cancelled poll. Only a fresh `Current` observation clears
a prior retry clock. Supplemental `connect` and `recheck` calls do not.
An old pin can retry during a verified switch even after settlement clears
`pending`; only `probe` returns a successor. This proves neither
recipient attendance nor Watcher delivery.

If recovery cannot verify the selected bundle, it persists `repair_required`
instead of retrying indefinitely. Only explicit `rollback --version TAG`
to the journal's exact predecessor can repair the selector. The pinned
entry must verify the original approval, manifest digest, Watcher record,
native registration and quiescence. The repair runs no target code and
does not change desired state, enable the task or start either role.
If the original evidence is missing, preserve the journal for manual repair.

After settlement, keep the selected manifest digest with its pin. If the
manifest later becomes unreadable, `service repair-manifest --from PATH`
requires a stopped scope, no pending switch, independent index or release
receipt, an exact private backup and unchanged image and bundle evidence.
It restores that one file atomically without executing the damaged selection.
This is separate from reversing a damaged pending handoff.

If the settled bundle itself cannot be verified, explicit offline rollback
can leave it without a manifest backup. Require a stopped scope, the original
entry and independently approved target, and an exclusive handle to the
same physical registry. Do not execute the damaged Watcher to inspect it.
Record the exact target and replacement record digest before changing
`current`. Interrupted rescue requires the same named rollback even when
the selector has moved. Never substitute another target or restore startup.
Stop and disable from the pinned entry authenticate the **selected** child,
not a same-image peer of the entry. They still require the admitted instance,
generation, OS process identity, mapped image and administrator capability.

`tests/managed_runtime.rs` exercises the ownership contract with real processes
and a private versioned installation. Native definition tests use in-memory
Task Scheduler XML; automated tests do not register a task. Standard-user
registration, demand start, lock, requester job closure, no-client delivery,
clean stop and agent restart still require interactive qualification. Confirm
that signing in starts nothing by default. With the opt-in, test repeated
logons and simultaneous demand, identity drift, survival of the old child,
withdrawal of each role and exhaustion across reboot. Check both backends,
independent Watcher receipts and actual pushed turns and ACKs after recovery.
Also verify that the foreground action
does not leave a visible console and that an orphaned task can be diagnosed
and removed with independent ownership evidence after loss of the home.
There is no force-delete path. Application readiness, delivery and restored
attendance require their own evidence.

**Optional Watcher role.** RC2 `service install --experimental-windows
--watcher-record <absolute-path>` verifies both Windows signatures before
probing the bundled Watcher and additionally binds one stopped v2 registry
that follows the selected bundle. A pre-existing managed Watcher record alone
does not opt in. The native supervisor uses the verified `ensure` path only
after the daemon authenticates. A single-use launch ticket is checked before
spawn and consumed at runtime admission. A client may reuse an existing healthy
owner, but may not launch an enrolled Watcher. `service watcher-stop` and
`service watcher-start` change only that role. Direct Watcher shutdown also
withdraws its restart permission. Service stop suspends both roles and leaves
the per-role choice intact. A Watcher receipt proves durable acceptance, not
an attended bridge, a delivered turn or a recipient ACK.

For legacy RC1-9 testing only, an unsigned source build can use package metadata
`+local.<full Git revision>` matching both the checkout and compiled build ID.
Verify both executable hashes independently. The local version occupies a
different directory and is not a public artifact. Public RC binaries cannot
select this exception via flags or environment. Use the same offline removal
and cutover before installing the signed release.

After enrollment, an unavailable optional Watcher is a role fault, not
a daemon refusal. `service status` reports `managed.watcher.verified` and
`managed.watcher.reason` separately. An unverified role cannot claim
startup or spend a Watcher launch charge. The daemon still requires the
approved manifest, exact selected image, generation and native authority.
Do not relax full-bundle verification at enrollment or for a switch.

**Disabled-task readback.** From a non-elevated interactive Windows
account, `cargo test --lib native_disabled_task_round_trip -- --ignored
--nocapture` creates one unique disabled, triggerless task pointing to
a nonexistent program. It reads the actual owner, permissions and definition
through COM and removes the task without activation. The normal in-memory
definition test alone cannot observe Task Scheduler's persisted ACL.

**Pull recovery qualification.** In a Windows development checkout, build
the matching debug CLI and enrollment fixture, then run:

```powershell
$fixture = cargo test --locked --test managed_runtime --no-run --message-format=json |
    ConvertFrom-Json | Where-Object { $_.target.name -eq 'managed_runtime' -and $_.executable } |
    Select-Object -ExpandProperty executable
if ($LASTEXITCODE -ne 0 -or !$fixture) { throw 'Missing managed runtime test executable' }
python -B tests\windows_pull_continuity.py --binary target\debug\telex.exe --managed-test $fixture
python -B tests\windows_pull_continuity.py --binary target\debug\telex.exe --managed-test $fixture --owner-loss
```

Use PowerShell 7.4+ and Python 3. The test needs a new private directory
at the drive root. Run each case again with `--pg-bin PATH` pointing to
matching `initdb.exe`, `pg_ctl.exe` and `postgres.exe` for a new loopback
cluster. Omit both managed options for the portable control. The fixture
supplies the first activation and, only for `--owner-loss`, the returning
agent's activation. It does not register a task. The PostgreSQL fixture
supplies its own ephemeral credentials, not a scheduled profile.

Both original pull waits must refuse the dead predecessor's fresh leases.
The test sends work during that suspension and waits for backend-confirmed
expiry before explicitly reattaching both addresses. It checks incremented
epochs, an unchanged foreign lease, and matching ACKs for buffered and fresh
messages. Do not call this seamless recovery: the original waiters exited.
This does not exercise a bridge, a reboot, or an interactive desktop.

### 2.5 Native owner qualification and macOS handoff

Run the following only in a disposable, signed-in standard-user account.
Use separate private install, home, configuration, runtime and database
paths. Record the exact build and backend, original station and lease
identities, owner process start times and outcomes. Never record secrets,
launch permits or administrative capabilities. A skipped case is not a pass.

| Boundary | Required observation |
|---|---|
| Enrollment and authority | Installation alone leaves the scope portable. Explicit enrollment creates a disabled user registration, demand-only by default. Verify the effective principal, action, ACL, triggers, priority and limits. Refuse a changed action, wrong account, unsupported host and partial registration without starting a private replacement. |
| Caller lifetime | From a kill-on-close job, request startup concurrently with a second agent. Confirm one supervisor and one authenticated instance. Close the job, then the terminal and Desktop; another client must still exchange a fresh message. Check console visibility, battery operation and behavior while locked. |
| No connected clients | Opt in a stopped bundled Watcher separately. Gate two detectors until both creators exit. Require two accepted receipts and exact inbox rows, not turns or ACKs. Withdraw one route, switch, then verify only the other delivers. Stop the role; daemon demand must not restart it. |
| Loss and withdrawal | Kill the exact child, then separately lose the owner with the child surviving. Check bounded retries and same-child adoption. Repeat after exhaustion, stop and disable, including stale agent commands. Inspection must not change native last-run evidence. |
| Returning agent | Reboot without a scheduled startup. Confirm no activation on sign-in. From a newly prompted agent, inspect, demand the verified task, check the supervisor and authenticated daemon, and re-arm only authorized stations. Check buffered work, a fresh exchange and recipient-specific ACKs independently on SQLite and PostgreSQL. |
| Opted-in login | With a verified fixed release, test sign-in before enable, while running, after stop, after disable, with Watcher withdrawn and after retry exhaustion. Compare generation, role intent and charged starts. Repeat sign-in and race demand: require one verified owner and no budget renewal. |
| Attendance | Lose the daemon during two waits. Distinguish original-waiter delivery from explicit re-arm. Include a live foreign lease, detach, transfer and expired authorization. For push require an actual unprompted turn on the loaded original bridge and the matching ACK; a probe or inbox row is insufficient. |
| Maintenance and removal | Use two distinct compatible signed releases. Interrupt the requester on both sides of selector commit, then repeat with owner loss and withdrawal. Stop and disable from the original entry after switching. Refuse a foreign peer. Damage the settled manifest and separately the Watcher executable, then verify offline recovery, including a crash before pin publication. Remove only the exact disabled registration and check that data and portable operation survive. |

**Legacy supervisor upgrades.** A normal switch retains the enrollment entry.
Test an older entry against a newer compatible target and reject a different
`managedRuntime.version` before drain. To replace the entry itself, use the
original trusted CLI to disable, settle and remove the old registration,
then install the verified new version and explicitly enroll again. Never
overwrite the task action, rewrite the contract number or issue a receipt
manually to make a test pass.

**Legacy Windows exercise.** `tests\windows_native_demand.ps1` uses a
standalone CLI and cannot verify or enroll a fixed RC10 or stable bundle.
For fixed entries use the [verified enrollment procedure](../guide/src/guides/operating.md#verified-windows-enrollment)
on the approved host and apply the matrix above. The script has no
registration by default. `-JobControl` uses only an isolated requester and
job object. Use `-Native` only in a disposable Windows VM with a supported
private desktop route, a signed-in non-elevated test account, Windows
PowerShell 5.1 or PowerShell 7, the matching runtime and permission to
create an owner-private directory on the local volume. Do not run it on a
shared workstation or in Session 0. Stage the trusted standalone test CLI
and script first. Supply the expected machine name, user SID and SHA-256
from the approved test plan, not by trusting a file found on PATH.

```powershell
powershell.exe -NoProfile -File .\tests\windows_native_demand.ps1 -Native `
  -Computer <test-host> -UserSid <test-user-sid> -Binary <absolute-path-to-telex.exe> -Sha256 <approved-digest>
```

If the machine lacks the x64 runtime, supply `-RuntimeDll` and
`-RuntimeSha256` together for a previously authenticated Microsoft
`VCRUNTIME140.dll`. The script checks the approved digest at the source
and beside the staging CLI, launcher and selected executable. It does
not install a system runtime or qualify the Watcher.

Observe the desktop during launch and answer the single console question.
The script takes no screenshots and does not inspect other windows.
Before registration it uses a separate portable home and run directory to
verify that the portable daemon is inside the requester's kill-on-close job
and exits with it. A failed control is inconclusive, not proof of a field cause.
It verifies process images, start times and identities in the private
scope before inducing owner loss and checking guarded adoption. It then
removes the fixture owner and child, checks `activation_due` and releases
two gated attach callers inside one kill-on-close job. Both must observe
one authenticated daemon and supervisor outside that job. This checks
convergence, not simultaneous native calls. Record contention as inconclusive
unless independent evidence shows overlapping demand calls. Before job closure,
the script checks a live, independent receiver PID outside that job. After
closure, the same wait must receive a new message and ACK at the original
lease epoch on the same daemon. This is SQLite pull, not a Copilot turn.
It verifies withdrawal and stale guarded refusal before an intentional
operator restart, then disables and removes the task. If teardown cannot
verify removal, retain the printed
private root and task identity for operator inspection. This exercise does
not establish reboot, lock, bridge or cross-version behavior.

Use release-mode builds to compare build IDs, member hashes and contract
metadata. A signed rehearsal can establish offline artifact identity but
cannot produce the tag-only release attestation. Before publication test
refusal, not a bypass. Exercise native enrollment on the published signed
RC before stable and verify the actual stable tag again after publication.

For a future **macOS** adapter, evaluate a per-user LaunchAgent in the
signed-in user's GUI domain with fixed `ProgramArguments`, no shell, no
`RunAtLoad` or unconditional `KeepAlive`, and demand without killing an
existing instance. Check launchd's effective job identity, throttling,
environment and log paths; do not depend on a terminal's PATH or secrets.
Use native process handles and endpoint exclusion to prove identity. A
launchd job state is no more proof of readiness or attendance than a Windows
task state. Repeat the matrix with native caller termination, concurrent
sessions, login/logout and APFS path aliases. Do not install a system daemon
or route ordinary clients around the elected owner. This describes the
handoff, not an implemented adapter.

## 3. Lifecycle contract

A normative state machine for the daemon process:

```text
  SPAWNING ──readiness ACK──▶ SERVING ──drain/stop──▶ DRAINING ──▶ EXIT
     │                          │  ▲                      │
     │ bind/backend fail        │  │ recover               │ flush pending mark_delivered,
     ▼                          ▼  │                       │ release epochs cleanly
  EXIT(spawn-fail)          RECOVERING (on backend reconnect)
```

- **SPAWNING** — acquire endpoint bind (spawn-lock), open backend(s), run the recovery
  pass, then emit readiness. Bind contention → exit cleanly (a peer won; the client
  reconnects). Backend-unreachable → bounded retry, then exit `spawn-fail`.
- **SERVING** — accept connections, serve the protocol, write lease heartbeats (single
  writer), run delivery drains, watch pids.
- **RECOVERING** — a transient backend disconnect; the daemon pauses delivery/heartbeat,
  reconnects with backoff, re-validates owned epochs, and returns to SERVING. It does
  **not** exit on a transient blip.
- **DRAINING** — on a portable drain, an explicit managed service stop or an upgrade handoff: quiesce new work,
  flush in-flight EMIT→ACK→MARK, hand off owned epochs in order (**Postgres**: live owner-directed
  transfer; **SQLite**: release + next-call respawn — [§11.4](#114-ordered-handoff--owner-directed-atomic-transfer-sf3)), then exit.

On Windows, a separate per-singleton lifecycle history records best-effort
self-reports of endpoint publication, an authenticated drain request, and the
serve loop's exit intent. PID and process start identity reuse capability
publication values; a compiled source revision is included when available.
This is not the reconciliation log, readiness proof, or a termination
receipt. The daemon only tries to enqueue observations; a
detached OS thread does filesystem work without a join, a retry, or a drain
deadline change. Windows ACL repair can block on child-file oplocks, so the
writer uses a private directory next to, not inside, the daemon run directory.
A private advisory lock (at most 4 KiB) serializes a fixed 64 KiB history and a
single `CREATE_NEW` stage (at most 64 KiB). Replacement does not unlink the
previous history first. A suspect history or existing stage is preserved and
recording stops. A stalled or terminated writer can leave records missing;
the existing authenticated acknowledgment and identity-pinned stop observer
still determine the outcome of an intentional drain.

### 3.1 Retry / backoff / crashloop

A client's connect-or-spawn uses bounded exponential backoff (jittered) and a
**crashloop guard**: if spawn→readiness fails more than `crashloop_max` times within
`crashloop_window`, the client stops respawning and surfaces a daemon-down error
(below) rather than fork-bombing. The window/threshold are configurable; defaults frozen
in `daemon-core` acceptance.

Active waits recover from structurally identified transient PostgreSQL connection
failures without unregistering the station. Candidate fetch and the epoch
heartbeat immediately before delivery share a bounded attempt. A stalled initial
acquisition/query is bounded too. Recovery has a fixed 3,000 ms budget, with
exponential delays starting at 50 ms and capped at 500 ms; failed attempts do not
restart that budget. A successful attempt resets it for a later independent
failure. The original finite wait deadline bounds every attempt and retry delay.
If that deadline expires before or at the recovery deadline, the outcome is
`Timeout`; otherwise exhausted recovery returns `BackendUnavailable`.

PostgreSQL candidate fetches use one additional connection per backend, separate
from the transactional command/status client. It is opened eagerly with the
backend's already-resolved connection configuration, without another credential
invocation. Every backend instance incurs this extra connection and setup cost,
even if it never fetches candidates; this is not a per-wait connection pool.
Waiters and push candidate readers clone its shared handle and pipeline their
autocommit materialization and reads without holding the client mutex. This
removes command/status mutex queueing from candidate materialization and reads,
not from the entire timed attempt. Optional durable-clock and delivery-ownership
proof still use the ordinary client inside that attempt and can queue behind
command/status work. Readers can also queue SQL on the shared candidate
connection.

The unchanged recovery and idle deadlines bound the caller's await, not
server-side SQL execution or lock waits. Dropping the timed fetch does not itself
cancel already-submitted SQL or close the shared retained driver. Submitted work
may continue after the caller times out and delay later work on that connection.

Only replacement of a closed candidate connection is serialized. Replacement
resolves the profile's credentials afresh within the existing wait budget; a
waiter queued behind that replacement reports `acquisition`, while its owner
reports `credential` or `connect`. No credential retry policy or budget changes.
Each attempt retains its current phase across cancellation: `acquisition`,
`credential`, `connect` (including connection/session setup), `materialization`,
`primary-read`, or `cc-read`. The surrounding optional clock and delivery-fence
operations report `durable-clock` and `ownership-proof`; backends without finer
instrumentation report `candidate-read`. Exhaustion detail includes the phase
and the 3,000 ms recovery budget, both in the error and the existing status
`last_waiter_detail`. It identifies where the budget expired, not an auth/PIM
diagnosis or proof that that phase consumed the entire budget. Exit 7 still
leaves the station registered and explicitly unattended with no live waiter.

Authentication, configuration, schema, and other permanent errors retain their
ordinary error path. Recovery never bypasses membership, liveness, or epoch
checks, and does not consume a message. The independent PostgreSQL `LISTEN` loop
reconnects with backoff; polling remains the delivery correctness path while the
listener is unavailable. Listener loss alone does not end an otherwise working
wait or disrupt a registered push station.

This backend budget is independent of the CLI's `--reconnect-grace-ms`, which
controls reconnecting to an existing daemon after IPC loss.

#### Credential-command ownership during recovery

`--password-command` is a one-shot invocation. Its normal completion, error, and
cancellation paths clean up Telex-owned helpers within the supported invocation
scope. Intentionally persistent, escaped, or broker-launched background work is
outside that contract. Querying an already-running external credential agent
does not make it Telex-owned and does not authorize its termination. A Windows
job or Unix process group is not a universal all-descendant containment claim.

One credential-specific registry in the owning process spans calls and Tokio
runtimes. Its aggregate occupied capacity is two. A configured command source
cannot overlap itself; its reservation remains held during setup, execution,
collection, cancellation, completed-but-unjoined work, and `FAILED_HELD`.
Admission waiting creates no process, native worker, or reader, and spends the
caller's existing budget without classifying capacity pressure as bad credentials.
The registry is not a service, a general process manager, or a second retry layer.

A native owner retains the scope, pipes, cancellation state, output, and thread
obligation independently of Tokio. stdout and stderr are drained by that owner,
without detached readers or an output truncation policy. Successful shell exit
while inherited writers remain is still collection. Normal-success cleanup
requires successful status and complete output/EOF; it must not kill a finite
helper still producing the credential and publish truncated valid UTF-8.
Cancellation, timeout, command error, and read failure may stop collection, but
cannot publish partial or post-cancellation credentials. The environment source
still takes precedence over the command; shell syntax, inherited environment and
working directory, full UTF-8 output, and trimming remain the command contract.

Cleanup has an internal three-second observation target, not a universal OS
termination guarantee. A receipt requires supported-scope completion, exact
owned-child reap or process wait, completed or closed owned I/O, and native
owner completion and join. Own-resource finalization has an explicit checked
result; returning from a destructor is not a success-shaped close receipt.
Finalization runs under native ownership, outside registry locks, before
worker completion. The collector joins that worker before atomically selecting
an eligible result and releasing its source/slot. An established failure hold
is not erased by a later cleaned result. Partial release retains only still-valid
ownership and its named failure; closed raw handles/descriptors are never
reconstructed or blindly retried. A kill request, elapsed time, shell exit,
EOF, or helper PID probe alone is not receipt.

Windows uses documented suspended creation with actual process and primary
thread handles. A private noninheritable kill-on-close job is assigned before
resume; no breakaway or uncontained fallback is permitted. Each job is single-use
with no later assignment by Telex. The Windows **job-terminal** receipt requires
checked termination of the exact job, checked zero active job processes, the
exact launched leader's process handle signaled, completed or closed owned I/O,
checked release of Telex's own handles, and native owner completion/join before
eligible publication or admission release. Setup failures retain and clean up
their exact resources; a created but unassigned suspended leader is not an
empty-job success.

This is a job-scoped operational receipt, not an all-descendant-kernel-completion
fence. A former descendant's independently retained process handle may remain
unsignaled while Windows completes kernel/driver rundown. Telex does not promise
that all former process handles are signaled, all kernel objects have disappeared,
or previously issued external I/O has finished at its receipt. Capacity two
bounds Telex's occupied invocation owners and retained resources, not all residual
Windows kernel objects across invocations. The earlier stronger-signaling
counterexamples remain valid evidence of that distinction. Termination/query
errors, positive active counts, missing leader wait, I/O/finalization failures,
and missing native join still prohibit receipt. No elapsed-time grace or debugger
substitutes for the conjunction.

Unix establishes a dedicated group before exec. Its exclusive owner retains the
waitable unreaped leader through every nonzero group signal, then irreversibly
seals signal authority before exact leader reap. The former PGID is subsequently
only a read-only observation key: no normal, error, cancellation, Drop, retry, or
recheck path may send a nonzero signal after reap. Linux uses
`getpriority(PRIO_PGRP, P)` with cleared thread-local errno; only `-1/ESRCH`
establishes absence, while `-1/errno 0` is valid presence. macOS uses the actual
supported libc POSIX/UNIX03 `kill(-P, 0)` binding: zero is presence, ESRCH is
absence, and EPERM is presence or inconclusive. Unknown, denied, or ambiguous
observations retain the obligation. There is no Linux null-signal substitute,
macOS raw/legacy binding, competing child reaper, or grandchild-reap claim.

On macOS, the final anchored nonzero termination attempt can return EPERM for
a zombie-only group. That failed attempt is retained as evidence, not called a
successful kill or absence. After sealing signal authority, exact leader reap
and independent read-only absence may still establish the remaining receipt
conditions. This exception does not turn ownership, ECHILD, setup, reap, or
query failures into success, and post-reap null-query EPERM still prevents receipt.

Missing receipt becomes visible `FAILED_HELD`. The owning host retains the
invocation ID, source reservation, slot, phase-appropriate resources and native
thread obligation. After Unix reap it retains read-only observation data, never
restored signal authority. It cannot discard ownership, restart automatically,
release capacity on a timer, or claim clean exit. Diagnostics identify the
obligation, lifecycle stage, and sanitized status; they must not disclose command
text, credentials, environment, DSNs, or helper stderr.

Only a host that owns credential work drains it before orderly exit. Logical
command/Wait results retain their deadlines; normal host exit may add up to
three seconds for concurrent cancellation, receipt, and join under one absolute
current budget, not a renewed budget per worker. The root CLI and the existing
in-process console use the same owning-host seam. Embedders call
`profiles::drain_password_commands_before_exit` before orderly process exit.
Dropping a Tokio runtime while its process lives does not discard native owners.
On a missing shutdown receipt, the host reports and retains a named failure hold
for operator intervention, potentially beyond three seconds. This is not an
unconditional process-exit bound, and a remote client does not drain daemon-owned
credential work.

### 3.2 Exit codes (client-observable)

`telex wait` keeps its existing contract (grounded in `src/commands/wait.rs`), extended
for the daemon:

| Code | Meaning |
|---|---|
| `0` | message delivered (printed as JSON on stdout) |
| `2` | idle timeout (no message within `--timeout-ms`) |
| `3` | daemon gone (connect/read failed or EOF) **after** the reconnect-on-EOF grace expired |
| `4` | daemon hung (no frame within the hang window, or heartbeat observed stale) |
| `5` | **presence ended** — the exchange **reaped** this blocked `wait` (a `PresenceEnded` frame: sessionEnd hook, loader-pid death, **or the idle-TTL backstop** — [§9](#9-liveness-model)/[§10](#10-reaping-and-the-idle-ttl-backstop)). **Non-destructive**: the station persists; a still-live agent **re-attaches + re-waits** (handled like reconnect-on-EOF), and a new message still wakes it. |
| `7` | backend unavailable after transient recovery exhausted its budget; requires the recovery-aware CLI and the daemon's `wait-backend-recovery` offer; the station remains registered |

These are actual CLI process/out-dir codes. An older CLI still receives the
decodable `Error { code: "BackendUnavailable", message, ... }`, but uses its
existing generic error path: process and out-dir exit `1`, with the error detail.
The daemon's recorded terminal classification `7` is not evidence that a legacy
client process exited `7`. See the compatibility matrix in section 6.1.

One-shot verbs (`attach`/`detach`/`send`/`reply`/`status`) return `0` on success and a
documented non-zero on a daemon-down or protocol error; the exact non-zero set is frozen
in `daemon-core` acceptance.

#### 3.2.1 `--out-dir` outcome artifacts (detached delivery)

`telex wait --out-dir <DIR>` additionally persists the outcome to files in `<DIR>`, so a
**detached, variable-free** invocation can deliver both the message and the terminal outcome
to an agent that cannot capture the detached process's stdout or real exit code (e.g. Copilot
CLI on Windows, where the detached shell wrapper string-interpolates the command — stripping
`$variables` — and reports only the launcher/wrapper exit code). stdout/stderr behaviour is
unchanged; the files are purely additive:

| File | When | Contents |
|---|---|---|
| `message.json` | exit `0` only | the delivered message (same object printed to stdout) |
| `delivery.json` | exit `0` only | envelope `{ message, delivery, status }` |
| `status.json` | always | `{ outcome, exit_code, detail, address, written_at_ms }` |
| `exit.code` | always | the integer exit code, written **last** as the completion marker |
| `wait.pid` | startup | the waiter process id, written before blocking |

`exit.code` is written after the other files (each via a sibling temp-file + rename), so a
reader that observes `exit.code` can treat all artifacts as fully written. On reuse of a `<DIR>`
across re-arms, a non-delivery outcome removes any prior `message.json`/`delivery.json` so a stale
payload cannot linger. Because `message.json`/`delivery.json` may contain the message body, artifacts are owner-only on Unix
(directory `0700`, files `0600`); Windows local app data / `%TEMP%` are already per-user. The
agent waits for
the detached completion notification, reads `exit.code` (then `message.json` on `0`), and
re-arms a fresh wait — it never trusts the runtime's reported detached exit code. This keeps
the stdout flush as pure transport: the file artifacts are likewise transport-only and are
**not** the consumed mark, which still fires only on the explicit agent `ack`
([§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving)). See `SKILL.md`
("Copilot CLI detached waiter pattern") and ADR 0026.

`message.json` intentionally stays flat for back-compat. `delivery.json` is the envelope shape for
new consumers that want message, delivery-role context, and status in one document; `read --id`
continues to return its own envelope with message/dispositions.

The `--out-dir` files are still waiter-authored transport artifacts. The daemon also records
queryable terminal waiter state on the relevant `MemberStatus`, so supervisors can distinguish a
killed/pruned waiter (`abnormal-exit`) from an armed waiter even when the waiter process never gets
to write `status.json` or `exit.code`.

#### 3.2.2 `--min-attention` threshold waits (two-phase attention loop)

`telex wait --min-attention <LEVEL>` delivers only messages whose attention is at least that
priority. Priority order is `interrupt` > `next-checkpoint` > `background` > `fyi`; the threshold is
inclusive (`next-checkpoint` wakes for `interrupt` and `next-checkpoint`). Bare `telex wait` remains
back-compatible and wakes on any pending message. Filtering changes eligibility only: among eligible
messages, delivery remains oldest-first by message id, and skipped lower-priority messages stay
durably buffered until a later checkpoint drain or a lower-threshold/bare wait.

The intended focused-work pattern is two-phase: arm a single detached wait with
`--min-attention interrupt` while doing foreground work, then at a safe checkpoint inspect and
ack/disposition the buffered lower-priority messages via `inbox`/`read`. Because only one live waiter
is accepted per station, an agent switches modes by letting the current waiter complete or using
`station stop` + `attach`, then arming either another interrupt-only waiter or a bare wait if idle.

#### 3.2.3 `--wake-on-cc` live observer waits

CC remains visibility-only by default: a bare `telex wait` does not wake for CC traffic. A station that
is deliberately participating as an observer/relay MAY arm a per-wait opt-in with `telex wait
--wake-on-cc`. This widens only that wait to live CC notification candidates for the current address.
It does not create a durable stream subscription, does not make all CC traffic wake by default, and does
not make CC ack-required.

`--wake-on-cc` is a live wake, not CC backlog replay. When the daemon registers the wait, it captures a
durable CC lower-bound timestamp for the backend. The wait may emit only CC candidates whose delivery
timestamp is strictly after that lower bound (or an equivalent backend ordering proof). This preserves
the auto-seen CC baseline: old observer traffic stays visible through `inbox --all` / `read`, but cannot
be redelivered repeatedly by re-arming `--wake-on-cc`.

This guarantee is scoped to the in-memory daemon waiter registration. If the logical client wait has to
reconnect/re-register after the original daemon request is lost, CC traffic that arrived in the gap is
still durable and visible through `inbox --all` / `read`, but remains pull-only; primary `--to`
deliveries keep their normal durable buffered reconnect behavior.

`--min-attention` composes with `--wake-on-cc` but never implies it. For example, `telex wait
--wake-on-cc --min-attention interrupt` wakes for primary interrupt messages and live CC interrupt
messages, while lower-attention CC traffic remains visible for checkpoint inspection. CC wake frames
carry `delivery_role: "cc"` and
`requires_disposition_for_current_recipient: false`; clients MAY call `ack`, but the delivery row is
already consumed and the ack is idempotent/no-op for transport. The primary `--to` path remains
ack-required and the unacked-primary re-arm guard must not classify consumed CC notifications as pending
primary deliveries.

### 3.3 `wait` reconnect-on-EOF grace

A reachable replacement is necessary but not sufficient for transparent handoff.
When `wait` is blocked and the connection drops (EOF / broken pipe), `wait` MUST, within a short
**reconnect grace window**, (a) connect to an **existing** daemon (it does not spawn), (b) re-issue
its `Wait`; if the exchange has no in-memory membership for the session/address (a restart cleared
it), the `Wait` returns **`NeedsAttach`** and `wait` **requests re-attachment** (`Register`) for the
address it was waiting on from inherited env (see [§14.4](#144-wait-and-re-attach-on-needsattach)),
then (c) resumes blocking only if registration succeeds. If no daemon is running, `wait` returns exit `3`; the agent runs
`attach` (the spawning verb) and then re-arms `wait`. Any message that arrived while the daemon was
down was durably buffered and is delivered at-least-once once the session re-attaches and waits.
Graceful release or verified handoff can allow this to complete within grace.
After abrupt loss, the predecessor's lease may still be fresh. Exit `1`
with `already owned at epoch` is a lease refusal, not automatic recovery.
The original wait has exited. See [pull recovery qualification](#24-managed-ownership)
for explicit re-arm after backend-confirmed expiry. Other exit `1` errors
do not establish a lease conflict.

### 3.4 Per-store isolation and schema-version (sf5)

One exchange serves multiple stores, so a fault in one store must not stall healthy ones,
and a multi-store, populated-Postgres deployment needs a schema contract:

- **Per-store loop isolation.** The `RECOVERING`/heartbeat/delivery loops are **per
  store**: a backend that is unreachable, slow, or in `RECOVERING` pauses **only its own**
  store's heartbeat/delivery; other stores keep serving. The daemon admits up to eight
  heartbeat passes at once, one per store, each including that store's attendance updates.
  New ticks skip busy stores rather than duplicating their writes. Waiting stores keep their
  FIFO position and start as slots open, without waiting for the slowest pass. If all eight
  slots stall, further stores must wait. A pass still running after a full interval reports
  once in the daemon-wide recent errors list (not in store-scoped status).
  Periodic backlog reads are single-flight per member and run
  separately, but SQLite still serializes operations on the same store connection.
  (`SPAWNING` still requires the *requested* store to be reachable for the
  triggering client; other stores attach lazily.)
- **Store schema-version — an *executable* barrier, not just a policy (M10).** Each store
  records a `telex_schema_version`. A daemon-aware binary, on open, gates closed a store
  whose schema is newer than it understands, and applies additive migrations for
  older-but-compatible schemas (`CREATE TABLE IF NOT EXISTS` + additive column adds,
  consistent with ADR 0013). The hard part is a **binary too old to read
  `telex_schema_version`** — a pure policy ("too-old fails closed") is not
  self-enforcing, since such a binary would open the store and run its older lease write
  paths, writing incompatible (non-epoch) rows and corrupting the fence. The barrier is
  therefore made enforceable by an **external gate an incompatible binary cannot bypass**:
  - **Mandatory (R3-S2): a store-level schema change that makes incompatible write paths
    hard-fail before they touch lease rows.** Because a launcher/shim is bypassable by
    invoking an older binary **directly**, and an additive-only migration (`CREATE TABLE IF NOT
    EXISTS` + additive columns) leaves an older binary's lease write
    paths usable, only a **store-level hard-fail** is non-bypassable. The migration therefore
    **renames/constrains** the lease columns an older binary writes (or adds a
    `CHECK`/`NOT NULL` those writes violate) so a directly-invoked incompatible binary **errors out**
    instead of silently writing a non-epoch row. This is **required** in v1, not optional.
  - **Additional defense: a launcher/store lock** (the versioned shim refuses to exec a
    binary older than the store's `telex_schema_version` before the binary ever opens the
    store). It hardens the common path but does **not** replace the mandatory store-level
    hard-fail, since direct invocation bypasses the shim.

  The migration that advances `telex_schema_version` is performed by the **first
  daemon-aware claimant** under a **per-store exclusive lock/transaction**, **before** any
  epoch-column writes, and is **crash-safe** (re-runnable; a partial migration is detected
  and completed/rolled back on the next open). A **downgrade/migration gate test on both
  backends** is acceptance, and it MUST exercise an incompatible (older-schema) binary invoked **directly**
  (not only via the shim) against a migrated store, asserting it cannot write a non-epoch
  row. The full migration/downgrade *framework* for a populated
  multi-store Postgres deployment stays `seamless-upgrade` scope; v1 freezes the version
  field, the executable barrier, and the migration's exclusivity/crash-safety.

## 4. Status surface (the frozen contract shape)

`telex daemon status` (and a per-store `telex status` projection) exposes a **bounded,
actionable** surface. **`design-foundation` freezes the field set and meaning** (below);
`daemon-core` acceptance owns the exact rendering/format, verbosity, and any extra
diagnostics. This is the **Status freeze line**: *frozen = the
fields + their meaning + the gating tests' per-test observable assertions; not frozen =
wire format, ordering, additional diagnostics.*

Frozen Status fields:

- **`protocol_version`**, **`daemon_version`**, **`instance_id`** (the
  `owner_instance_id` this daemon uses), **`singleton_key`** (user/config-root/proto-major,
  redacted as needed).
- **`epoch_by_address`** — for each owned address: `lease_epoch`, `owner_instance_id`,
  `idle` (bool — no waiter currently attended/blocked).
- **`members`** — for each in-memory membership record: `address`, `session_id` (opaque),
  `occupant`, `waiters` (count of blocked waiters), `live_waiters` (pid/start-time/alive,
  attention, timeout), `pending_unconsumed_count`, `inbound_actionable_count` (messages requiring
  THIS station's disposition — primary recipient + `requires_disposition`, non-terminal, unconsumed
  — distinct from `pending_unconsumed_count`, which also counts no-disposition notes and, on a
  shared address, traffic this station is not responsible for dispositioning), `station_health`
  (`armed` / `recently_delivered` / `unattended` / `unattended_with_backlog` / `attended_push` /
  `idle`), `push_delivery` (push-delivery health for a registered on-deliver station, derived from
  the daemon's own push-attempt outcomes: `not_registered` / `no_backlog` / `delivering` /
  `probing` / `deferred` / `stale_accepted` / `failing`), `push_suppressed_count` (on-deliver messages whose
  re-push is suppressed — dead-lettered as unpushable, or past the `ON_DELIVER_MAX_REPUSH` attempt
  cap — still durably queued and readable),
  thresholded deaf-station fields (`unattended_since_ms`, `unattended_for_ms`, `deaf_since_ms`,
  `deaf_for_ms`, `deaf_warn`),
  daemon-authored terminal waiter fields (`last_waiter_exit_at_ms`, `last_waiter_outcome`,
  `last_waiter_exit_code`, `last_waiter_detail`, `last_waiter_pid`) whose outcome vocabulary is
  `message` / `delivery-quarantined` / `idle-timeout` / `presence-ended` /
  `backend-unavailable` / `abnormal-exit`, and
  `watch_pids` (pid + role + **alive**) so a live-but-quiet station is distinguishable from an
  unattended one with queued work,
  `backend`/`store_key`, `host`. (Membership is in-memory and explicit-only — see
  [§14.1](#141-identity-and-in-memory-membership) — so this set is empty for sessions that
  have not (re-)attached since the last daemon start.)
  `presence-ended` detail tokens are `session-end`, `station-stop`, `idle-ttl-reap`, `reset`,
  and `watch-pid-death`.
- **Push-bridge station health.** A registered on-deliver (push-bridge) station has **no** `telex
  wait` waiter by design, so its health is **not** decided by waiter presence — a live push station
  must never be reported `unattended`/`unattended_with_backlog` merely for lacking a waiter. Instead
  the daemon derives `push_delivery` from its own push-attempt outcomes (harness-neutral: it never
  reads the Copilot bridge registry): a recent **accepted** push -> `delivering` (station_health
  `attended_push`). "Accepted" here means the harness **accepted/queued** the push request (the
  bridge returned ok, including its `pending` enqueue-ack), **not** that the agent has confirmed
  seeing the turn — `delivering` therefore attests bridge transport, not confirmed agent enqueue.
  An **accepted** push whose 300s backstop has elapsed with no fresh accept ->
  `stale_accepted` (an earlier-than-deaf hint that a previously-live bridge may have gone away, e.g.
  a suspended session — still `attended_push`); a bridge that explicitly defers while its root turn
  is busy -> `deferred` (reachable and still `attended_push`); backlog with no attempt yet (e.g. just after a
  daemon restart, since the attempt map is an in-memory lifecycle fast-path) -> `probing` (still
  `attended_push`, not confidently attended and not deaf, resolved on the next sweep); **failing**
  pushes (bridge unreachable) -> `failing`, which sets the backlog timer and drives
  `unattended_with_backlog`/`deaf`. Attempts for messages that need no further delivery (accepted CC
  notifications and no-disposition notes) are excluded from this classification, so purely
  informational backlog does not make a station look `stale_accepted`. **A successful push is
  answerback**: it clears a stale failing/deaf state. So a push station is deaf **only** when pushes
  are actually failing, not while the bridge is delivering; a suspended-after-accepted bridge is
  detected after roughly backstop + sweep + deaf-threshold when its backstop re-push fails.
- **`live_waiters`** — the top-level live waiter registry, keyed by daemon-assigned
  `waiter_id`, including waiters that are in the small teardown interval between
  membership release and process exit. At most one live waiter is accepted for a
  `(store_key, session_id, address)` station; a concurrent second waiter returns
  `PresenceEnded` so it cannot receive a duplicate copy of the same unacked message.
- **`backoff`** — current backend reconnect/backoff/crashloop state.
- **`recent_errors`** — a bounded ring of recent actionable errors (e.g. `NeedsAttach`
  responses, operator-reset audit events with prior occupant, `NotOwner` self-demotions,
  idle-TTL reaps, backend disconnects), each with a timestamp.
- **`retention`** — per store, the durable **message/ack buffer row count**, with a
  **warn flag** when it crosses the frozen v1 budget.
- **`deaf_stations`** — daemon-wide summary of stations currently past the configured
  `unattended_with_backlog` warning threshold (`count`, `warn`, `warn_threshold_ms`). The default
  threshold is 120000 ms and local operators/tests can override it with `TELEX_DEAF_WARN_MS`. This
  count includes both pull stations with an un-drained backlog and push stations whose delivery is
  `failing`; the per-member `push_delivery` field distinguishes the two (transport-broken vs
  agent-absent).
- **`stores`** — the set of stores this exchange currently serves.

`telex station status` remains session-scoped by default. `telex station status --all-sessions`
uses the same admin-cap-backed Status path to intentionally project all stations in the selected
store (optionally narrowed by `--address`) and marks rows owned by another session as foreign.
When no current session id is available, all rows in the widened view are treated as foreign.
Address-scoped `status` / `address show` / `address list` expose the same deaf/foreign state in
JSON; their text output is a human operator aid, while JSON is the stable machine contract.

The daemon always retains the full `backend-unavailable` terminal outcome,
classification `7`, detail, timestamp, and PID. For a Status requester whose
authenticated `Hello` lacks `wait-backend-recovery`, it omits only
`last_waiter_outcome` when that value is `backend-unavailable`. The field is absent
on the wire; a legacy CLI may render it as `null` after decoding. All other
outcomes, code/detail/time/PID, membership, and health fields remain unchanged.
This projection does not mutate stored state and uses the current Status
requester's offer, not the earlier waiter's offer. Detail/proof checks remain
unchanged, and minimal Status remains minimal.

## 5. Membership model and record shapes

The exchange maintains one **in-memory membership record** (a *station*) per address a
session attends. Membership is **explicit-only** (established by `Register`/`attach`) and
**in-memory** — it is **not** rebuilt from durable history on respawn (see
[§14.1](#141-identity-and-in-memory-membership)). The **durable** layer holds only two
things: the per-address **lease-ownership row** (the epoch fence, [§11](#11-lease-epoch-fence-the-spine))
and the **message/ack buffer** ([§13](#13-delivery-and-seen-dedup)).

```text
MemberRecord {                  // in-memory only; lost on daemon restart, rebuilt by explicit re-attach
  address:                      String,        // the telex number
  store_key:                    StoreKey,       // effective store identity (profiles::store_key); part of the membership key
  session_id:                   String,         // opaque, unique, stable; the attending session (the identity — see §14.1)
  occupant:                     String,         // human/host label of the occupant
  waiters:                      Vec<Waiter>,   // detached blocked waiters for this address
  watch_pids:                   Vec<WatchPid>,  // negative-only liveness backstop (see §9)
  host:                         String,
}

WatchPid { pid: u32, start_time: u64, role: Anchor | Required }
```

`owner_instance_id IS NULL` marks a **released-but-epoch-retained** row (delivery ownership
is `owner_instance_id IS NOT NULL` and not stale, never row existence — see
[§11.2](#112-epoch-guarded-heartbeat-non-deleting-releaseownership-and-self-demotion-mr2-mr3)).
The `MemberRecord` is **never persisted**: it lives only in the serving daemon's memory and
is recreated solely by an explicit `Register` ([§14.1](#141-identity-and-in-memory-membership)).

### 5.1 Durable lease-row columns (new)

The durable layer holds **lease-ownership (the epoch fence) and the message/ack buffer
only** — never membership. The backend `leases` table is keyed by `address` and carries the
ownership/fence columns:

- **`lease_epoch INTEGER`** — the monotonic, never-reused fence token (retained across
  release; see [§11.2](#112-epoch-guarded-heartbeat-non-deleting-releaseownership-and-self-demotion-mr2-mr3)).
  It arbitrates **delivery ownership** and is the active fence on the multi-writer Postgres
  backend ([§11](#11-lease-epoch-fence-the-spine)).
- **`owner_instance_id TEXT`** — the owning daemon instance, `NULL` when released.
- **`last_heartbeat INTEGER`** — backend-clock ms lease-liveness proof (heartbeat-only).
- **`occupant`/`session_id`** — retained as the **lease-holder label** (which session, plus its
  human/host label, the lease is currently held for), written at `Register`. It is **only** a
  label: the exchange **never** uses it to rebuild the in-memory membership map after a restart
  (see below).

The durable **message/ack buffer** ([§13](#13-delivery-and-seen-dedup))
is the `deliveries(message_id, recipient, …)` table of ADRs 0011/0013, and **gains durable
per-message consumed state keyed by `(message_id, recipient)`** so the agent ack is
**idempotent**: an `Ack{address, message_id}` **updates the existing** `(message_id, recipient = address)` delivery row to consumed; a **missing** row returns a typed **`AckNoOp`** and **inserts nothing** (never fabricates a consumed row); a
replayed or duplicate ack is a no-op; an unacked message redelivers (at-least-once, dedup by
`message_id` — [§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving)).
**Retention (S5, M1-r4):** the `deliveries(message_id, recipient)` rows are the **durable consumed
authority** and are **NOT pruned in v1** (consistent with ADR 0013's never-pruned `seen`): an
unacked row stays for redelivery, and an **acked (consumed) row is retained** — deleting it would
re-admit the message to the `fetch_undelivered` selector ([§13](#13-delivery-and-seen-dedup))
and **resurrect a consumed message**, so the safe per-recipient id-floor that would permit deletion
is the **deferred #24 GC** item. Only the **in-memory fast path** is bounded
(`max_in_flight_entries` / byte caps); durable buffer growth is the deferred #24. The latency
budget is a benchmark gate ([§17](#17-gating-tests--per-backend-conformance-matrix-daemon-core-acceptance) test 19).
**Fan-out (S1):** every `to`/`cc`/`watcher` recipient of a message expands into its own
`(message_id, recipient = address)` row, so delivery and the consumed mark are **strictly
per-recipient** — acking one recipient never consumes another.

**Membership is in-memory and explicit-only.** Although the lease row keeps an
`occupant`/`session_id` label, the **set of addresses a session attends** is the in-memory
`MemberRecord` set ([§5](#5-membership-model-and-record-shapes)) established only by `Register` —
the exchange **never** reverse-indexes the durable `session_id` to resurrect membership on
respawn. There is **no** durable `session_incarnation`, **no** `tombstoned_at`, **no** attendance
column on the lease row, and **no `sessions` currency table** — identity is the unique, stable
`session_id` ([§14.1](#141-identity-and-in-memory-membership)). When the exchange does not know a
session/address, the relevant op returns **`NeedsAttach`** and the agent explicitly re-attaches;
membership is never *implicitly* resurrected from durable history. The one durable record in this
space is the explicit **detach tombstone** (`detach_tombstones`, written atomically with the lease
release on a deliberate `Detach`/`station stop`): it does not resurrect membership — it records that
a session/address was *deliberately* detached, so a recovery re-register is refused (`NeedsAttach`
with `DeliberatelyDetached`) and the `telex copilot push` helper stops delivering, until an explicit
re-attach clears it. See [§13.2](#132-on-deliver-push-opt-in-harness-neutral).

**Published inbound attendance** (`station_attendance`) is a receipt hint, not membership. The
daemon that owns an address's epoch lease records whether it currently has a non-idle,
inbound-capable (bidirectional) member for that `owner_instance_id`/`lease_epoch`. It writes on
register, on an idle-TTL reap, and when a heartbeat pass observes a change, and the write succeeds
only while that owner still holds that epoch. A sender's `send`/`reply` receipt is `delivered` only
if a live lease's current owner/epoch has such a member: one visible in the sender's own daemon, or
a matching published row. A row for another owner or epoch, or no row (an owner on an older build),
is unverified and yields `queued-unoccupied`. The row never resurrects membership or gates delivery.

Greenfield: the new lease columns and the per-message consumed state are created **together
in one schema-version migration** via `CREATE TABLE IF NOT EXISTS` / additive column add,
gated by the store schema-version under the per-store exclusive lock
([§3.4](#34-per-store-isolation-and-schema-version-sf5); consistent with ADR 0013). A row
whose `lease_epoch` column is `NULL` is treated as an **unowned/foreign** row; **`NULL` is
never conflated with `0`**.

There is **no occupant-null release** branch (no `release_lease ... WHERE address=? AND
(occupant=? OR occupant IS NULL)`): release is
strictly epoch- and owner-guarded (see [§11.2](#112-epoch-guarded-heartbeat-non-deleting-releaseownership-and-self-demotion-mr2-mr3)).

## 6. IPC protocol

A **daemon-scoped**, versioned, length-or-line-framed control protocol. Serialization is
**JSON, one object per line** (`serde` / `serde_json`), extending the current
`src/ipc.rs` framing. This node freezes the **frame shapes, the handshake, and the
fail-closed capability policy**; the protocol **stabilizes for embeddable-SDK (#12) reuse
at `daemon-core`** (when the compatibility table below is filled and frozen) — it is not
claimed to be an already-frozen Layer-1 SDK surface in this design node.

Every request after the handshake carries the routing/identity fields it needs:
`store_key`, and where relevant `address` and `session_id`. Privileged requests
additionally carry an authorization `proof` (see [§7](#7-authorization-and-the-trust-boundary)).

### 6.1 Version handshake + capability negotiation (Hello / HelloAck) (sf2)

The **first** frame on every connection is a handshake, so an old daemon and a new
client (or vice versa) detect skew deterministically instead of mis-framing, and
**security-sensitive incompatibility fails closed** rather than silently degrading:

```text
→ Hello    { protocol_version, client_version, store_key, capabilities: [..],
             required_capabilities: [..] }
← HelloAck { protocol_version, daemon_version, auth_policy_version,
             accepted: bool, capabilities: [..], required_capabilities: [..], reason?: string }
```

- If `protocol_major` differs, the client and daemon belong to different singletons
  ([§2.1](#21-singleton-identity)) and the client connect-or-spawns the correct one.
- A compatible-**minor** skew is accepted **only if every `required_capabilities` entry on
  each side is satisfied by the other**; an unsatisfied required capability, an unknown
  **operation**, or an unknown **required** field is rejected with `Incompatible`
  (fail-closed), never silently treated as the weaker behavior. Unknown **optional** fields
  are ignored; unknown optional capabilities are simply not used.
- **Security-sensitive behavior is always required, never optional**: the `auth_policy_version`
  and the capabilities governing `admin_cap`/peer-credential/`per_session_cap` enforcement
  are `required_capabilities`, so an old or hostile client cannot negotiate them away (it
  gets `Incompatible`/`Unauthorized`, not a weaker path).

This **stabilizes** as a Layer-1 surface for the plugin and the #12 SDK **at `daemon-core`**
(it is **not** claimed as an already-frozen surface in this node — consistent with [§6](#6-ipc-protocol)
above). A normative **IPC compatibility table** — `protocol_version`, minimum daemon/client,
each capability's required-vs-optional status, unknown-field/unknown-op behavior, and the
downgrade error code — is **owned and frozen as part of `daemon-core` acceptance** (this node
freezes the frame *shapes* and the fail-closed capability *policy*; `daemon-core` fills and
freezes the version/min-version *table*), with **N/N-1 and N+1/N tests** for attach, wait
reconnect/re-attach, Drain, Detach, and Status.

#### Optional wait-backend-recovery capability

Recovery-aware clients advertise the exact optional token
`wait-backend-recovery` in `Hello`; recovery-aware daemons advertise it in
`HelloAck`. This capability was introduced in 1.5 without changing either
required-capability set, the auth policy, or store schema 3.

Handshake success or protocol-minor equality alone does not select this
capability. The daemon uses the current requester's `Hello` to protect the closed
Status outcome vocabulary. The client checks the actual daemon `HelloAck` offer
before interpreting exhausted recovery as CLI exit `7`. A daemon offer does not
prove that a client supports the new Status value.

| Client / daemon | Wait behavior | Status behavior |
|---|---|---|
| Legacy 1.5 / recovery-aware | Daemon recovery still applies. Exhaustion uses the legacy CLI's generic exit `1` with `BackendUnavailable` detail. | Unsupported `backend-unavailable` outcome is omitted; code `7`, detail, timestamp, and other evidence remain. |
| Recovery-aware / recovery-aware | Both advertise support; exhaustion produces process/out-dir exit `7` and `backend-unavailable`. | Typed outcome is present. |
| Recovery-aware / legacy 1.5 | Unknown optional offer is ignored. Existing operations and outcomes work, without a recovery or exit-7 guarantee. Old Internal/transport errors are not relabelled as recovery exhaustion. | Existing vocabulary is unchanged. |

Unknown optional tokens do not authorize new closed-enum values. Missing or
unknown required capabilities still fail closed. The optional capability is
neither authorization nor a retry-policy switch: new daemons recover legacy and
new waiters identically. This matrix describes wire-compatible peers; existing
OS peer/executable authentication must also succeed and is not relaxed for
cross-build testing.

#### Optional pinned push member check (IPC 1.6)

`CheckPushMember` requires IPC 1.6 and the daemon's `check_push_member_v1`
offer. With admin proof it checks the exact store, session, address, owner
instance and epoch against local push membership. It does not open the
backend or renew ownership. It is not a handshake requirement for legacy
clients or other operations.

### 6.2 Request / response frames

Requests (Layer-1 operations). Privileged requests carry `proof = admin_cap`
([§7.1](#71-scoped-capability-model-v1-one-instance-admin-token)); all keys that identify
a station carry `store_key` because one exchange serves multiple stores. Identity is the
unique, stable `session_id` ([§14.1](#141-identity-and-in-memory-membership)); there is **no
incarnation token**. Membership is **in-memory and explicit-only**: a `Register` (attach)
establishes it. When the exchange does not know a session/address (e.g. after a restart),
`Wait`/`Send`/`Reply`/`Ack` return a typed **`NeedsAttach`** error (terminal for that op) and
the agent explicitly re-attaches **the addresses it still wants** — a `NeedsAttach` after a
**deliberate `Detach`** is **terminal**: the agent does **not** auto-`Register` to resurrect a
station it intentionally dropped (for `Ack`, the message simply redelivers to a future attendee,
[§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving)):

| Request | Purpose | Privileged? |
|---|---|---|
| `Hello` | version + capability handshake | no |
| `Register { store_key, address, session_id, occupant, description?, scope?, tags?, watch_pids[], replace_watch_pids?, on_deliver?, on_deliver_wake_on_cc? }` | **explicit attach** — establishes the in-memory membership `(store_key, session_id) → address` and claims/renews the durable lease for the address. **Idempotent**: re-issuing it for an already-attended address is a refresh. A refresh with explicit `on_deliver` replaces the push handler; an existing push station preserves its watch predicates unless `replace_watch_pids` explicitly replaces them. A refresh with `on_deliver = None` preserves any existing push handler. This is the **only** way membership is created; nothing implicit ever (re)creates it. The optional `on_deliver` argv registers an opt-in **push exec** ([§13.2](#132-on-deliver-push-opt-in-harness-neutral)); `on_deliver_wake_on_cc` opts that push exec into live CC observer traffic after a daemon-captured lower bound. | no (same-trust) |
| `Detach { store_key, session_id, address }` | drop one station — removes the in-memory membership entry and releases the address's waiters. Non-privileged (same-user trust): like every unprivileged op it carries **no per-session proof**, so **any same-user process can drop any same-user station** — the accepted v1 same-user-trust tradeoff ([§7.3](#73-no-intra-user-isolation-in-v1-mr6)), **not** a per-session authorization guarantee; nothing is tombstoned (a later explicit `Register` re-attaches if wanted). | no |
| `Wait { store_key, session_id, address, attention?, min_attention?, wake_on_cc?, timeout_ms?, waiter_pid?, waiter_start_time? }` | block for one delivery against the address. `min_attention` filters eligible messages by priority; `wake_on_cc` opts this wait into live CC observer wake after the daemon-captured lower bound; waiter pid/start-time are diagnostics/liveness inputs for the live waiter registry. If the exchange has no membership for `(store_key, session_id, address)`, returns **`NeedsAttach`** (the agent re-attaches then re-waits). Waiters are **detached** ([§9](#9-liveness-model)). | no |
| `Send { store_key, session_id, to_addr, … }` / `Reply { store_key, session_id, message_id, … }` | enqueue a message into the durable buffer. If the exchange does not know the sending session/address, returns **`NeedsAttach`** (the agent re-attaches its own address, then retries) — `from` is never silently `None` ([§14.6](#146-from-resolution-and-re-attach)). | no |
| `Ack { store_key, session_id, address, message_id }` | **explicit agent ack**, issued immediately on read — names the **`address` the message was delivered to** (the `recipient`), so the daemon validates the session attends `address` and writes the durable, epoch-guarded **MARK-consumed** for the exact `(message_id, recipient = address)` (idempotent). A session attends multiple addresses, so `address` is **required** to disambiguate per-recipient consumption (optionally carry the delivered `lease_epoch` as an audit input). The transport flush to stdout is **not** the consumed mark ([§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving)). | no |
| `Status { store_key?, detail?, proof? }` | Status surface (detail requires proof) | detail: **yes** |
| `Reset { store_key, address, proof }` | operator **reset** of a station: release its waiters and mark it idle (non-destructive). Replaces the former force-takeover; it mints **no** epoch for session eviction and rotates **no** nonce — there is nothing to invalidate ([§10.2](#102-operator-reset)). | **yes** |
| `Drain { proof }` | quiesce + flush + ordered transfer/exit (upgrade/stop) | **yes** |
| `DrainDeferred { store_key, session_id, proof }` | idle-drain trigger ([§13.2](#132-on-deliver-push-opt-in-harness-neutral)): clear the deferred-push skip for the session's on-deliver members and re-run the sweep, so messages the harness deferred while busy are re-attempted now the turn stopped; durable state is revalidated so an already-consumed message is skipped. Harness-neutral (no busy/idle concept in the core). | **yes** |

Responses:

| Response | Carries |
|---|---|
| `HelloAck` | protocol/daemon version, `auth_policy_version`, offered `capabilities`, `required_capabilities`, accepted |
| `Registered` | `lease_epoch`, `owner_instance_id` (the attach succeeded; membership established) |
| `Message` | `id, thread_id, parent_id, from_addr, to_addr, delivered_to, primary_to, cc, delivery_role, kind, attention, requires_disposition, requires_disposition_for_current_recipient, subject, body, sent_at_ms, buffered_at_ms, lease_epoch` |
| `DeliveryQuarantined` | structured post-acceptance progress evidence for one historical delivery that cannot fit unchanged in the current frame: `message_id, recipient, serialized_bytes, max_bytes, may_continue`. The daemon first records durable exact-recipient quarantine evidence; clients re-arm receive when `may_continue` is true. |
| `Keepalive` | `heartbeat_age_ms` |
| `Timeout` | — (idle-timeout) |
| `PresenceEnded` | the waiter-completion status the exchange writes when it reaps a blocked `Wait` (sessionEnd hook, loader-pid death, **or the idle-TTL backstop** — [§9](#9-liveness-model)/[§10](#10-reaping-and-the-idle-ttl-backstop)); non-destructive (the station survives and wakes on a new message) |
| `StatusReport` | the [§4](#4-status-surface-the-frozen-contract-shape) fields |
| `Ack` | generic success for `Register`/`Detach`/`Reset`/`Drain`; the **consume-`Ack`** carries the typed `DeliveryOutcome` (`Marked` / `AlreadyConsumed` / `AckNoOp` / `NotOwner`, [§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving)) — a daemon that collapses the attended-but-never-delivered case to generic success fails tests 5/16 |
| `StationStopped` | station teardown summary: `store_key`, `session_id`, `address`, `detached`, `waiters_before`, `waiters_after`, remaining `live_waiters`, optional `message`/`lease_epoch` |
| `Error` | `{ code, message, … }` — incl. **`NeedsAttach`** (the exchange does not know this session/address — the agent must explicitly `Register` then retry; never an implicit rebuild), `NotOwner`, `Unauthorized`, `Incompatible`, `Ambiguous` |

`delivery_quarantine_v1` is optional and advertised. The daemon emits
`DeliveryQuarantined` only when the peer advertised it; older peers receive a
decodable `Incompatible` error after the same durable quarantine action.

Exhausted backend recovery uses the existing `Error` frame with string code
`BackendUnavailable` and actionable detail, never a new Response variant.
`wait-backend-recovery` gates only the typed Status outcome and advertises the
client-visible recovery contract described above.

The `Message` frame carries `lease_epoch` (the delivery-ownership fence —
[§11](#11-lease-epoch-fence-the-spine)). Delivery is **at-least-once**: the daemon EMITs the
frame, the waiter **prints** it to stdout (**transport only**), and the **agent** issues an
explicit `Ack{address, message_id}` ([§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving))
which records the **durable, epoch-guarded MARK-consumed** for `(message_id, recipient)`. An
unacked message redelivers; consumers dedupe by `message_id`. There is **no** waiter
`DeliveryAck`, **no** per-emit `delivery_nonce`, and "delivered" is **not** the stdout flush —
the consumed commit is the explicit agent ack, decoupled from any EMIT-time connection.

CC recipients are visibility-only by default: their delivery rows are materialized as already
seen/consumed for transport, so they remain visible in `inbox --all` / `read` with
`delivery_role: "cc"` but do not wake bare `wait` and do not require manual `ack`. A per-wait
`--wake-on-cc` opt-in can wake for live CC traffic after that wait's lower bound without changing the
auto-consumed CC delivery row. The primary `--to` recipient remains the actionable, ack-required
delivery.

## 7. Authorization and the trust boundary

### 7.0 v1 threat model (normative)

The v1 threat model is **same-user, user-private, single-user, pre-beta**:

- **Cross-user isolation is mandatory and enforced by the OS** ([§7.2](#72-os-level-trust-boundary-mr5)): a *different* OS user must not be able to connect to the endpoint, read the capability, `Wait` on an address (and read `Message` bodies), or claim a lease.
- **Intra-user isolation is explicitly NOT provided in v1** ([§7.3](#73-no-intra-user-isolation-in-v1-mr6)): every process of the *same* user is trusted. A same-user process may `Register`/`Wait`/`Ack` on any address, read its `Message` bodies, and attach. This is a deliberate, documented choice, not an omission; the reserved `per_session_cap` is the forward path to intra-user isolation.
- **Capacity/scale is single-user / pre-beta**: address counts, history sizes, and attendance sets are small. The multi-user / Streamliner performance and isolation concerns are explicit acceptance limits, not v1 requirements; revisit at beta / multi-user (see [§13](#13-delivery-and-seen-dedup) budgets).

Every IPC verb — including `Wait` and `Shutdown` — is authorized under the model below; none is unauthenticated.

### 7.1 Scoped capability model (v1: one instance-admin token)

- At spawn the daemon mints an **instance secret** (the `admin_cap`) and writes it to a
  **singleton-scoped, user-private file**: `<run_dir>/daemon-<H>.cap`, where
  `H = short_hash(user_SID, config_root, protocol_major)` — the **same singleton key** as
  the endpoint ([§2.1](#21-singleton-identity)). Scoping the cap path by `<H>` is required:
  a bare `<config_root>/daemon.cap` would be **shared by two protocol-major-parallel
  daemons** under one config root, and the last writer would invalidate the other
  instance's clients (its `Reset`/`Drain` would start
  authenticating against the wrong instance). An **N / N+1 protocol-major acceptance test**
  asserts both daemons keep authenticating independently.
- **Single acquisition contract.** The cap is acquired **exactly one way**: read the
  current daemon instance's `daemon-<H>.cap`. The file is the sole source; "available in
  env" is not an alternate contract. The cap is rotated only when a new daemon instance
  mints a new file (a respawn/upgrade); clients re-read on `Unauthorized`.
- **Owner-only creation is part of readiness.** The cap file is created with
  owner-only permissions atomically (see [§7.2](#72-os-level-trust-boundary-mr5)); if it
  cannot be created owner-only, **startup fails** (the daemon does not serve without an
  enforceable cap).
- **Unprivileged** requests — `Hello`, `Register`, `Detach`, `Wait`, `Send`, `Reply`, `Ack` —
  need **no** `admin_cap` (v1 same-user trust, no intra-user isolation,
  [§7.3](#73-no-intra-user-isolation-in-v1-mr6)): any same-user process may attend, drop a
  station, wait, send, or ack.
- **Privileged** requests — `Status { detail }`, `Reset`, `Drain` — carry `proof = admin_cap`;
  the daemon verifies it equals its instance secret. These are the operator/lifecycle actions
  (status introspection, station reset, drain/handoff), not per-session traffic.

**Authorization truth table (frozen — the single source, bound to
[§6.2](#62-request--response-frames), [§7.3](#73-no-intra-user-isolation-in-v1-mr6), and
[§17](#17-gating-tests--per-backend-conformance-matrix-daemon-core-acceptance) test 15):**

| IPC op | Auth |
|---|---|
| `Hello`, `Register`, `Detach`, `Wait`, `Send`, `Reply`, `Ack` | **unprivileged** (same-user) |
| `Status { detail }`, `Reset`, `Drain` | **privileged** (`admin_cap`) |

`Detach` is **unprivileged**: dropping your own station is a same-user action, identical in trust
terms to `Register`/`Wait` ([§7.3](#73-no-intra-user-isolation-in-v1-mr6)). Test 15 asserts the
with/without-`proof` compatibility for each row.
- The capability frame **reserves `scope`, `rotation`, and `per_session_cap: Option<Cap>`
  fields** (defined now, unused in v1) for future intra-user / lateral-compromise defense.
  A per-session cap is zero-marginal-value under the v1 same-trust model, and is **not
  feasible** while the minting (`Register` child) process and the later `sessionEnd` hook
  process are different processes ([§9](#9-liveness-model)).

### 7.2 OS-level trust boundary (mr5)

The "user-private" property is enforced by the OS, made **normative** here (a predictable
endpoint name + a `0600` file alone do not stop another local user from connecting, and
data-bearing ops like `Wait → Message` body are otherwise readable):

- **Endpoint owner-only AND single-instance (exclusivity primitive).** Windows: the named
  pipe is created with a **DACL granting the current user SID only** (no `Everyone`/
  `Authenticated Users`) **and** with **`FILE_FLAG_FIRST_PIPE_INSTANCE`** (or an equivalent
  owner-only named mutex) — because a bare named pipe is **not** an exclusivity primitive
  (multiple servers can co-bind), so "bind the endpoint as the spawn-lock"
  ([§2.2](#22-auto-spawn-connect-or-spawn-and-the-spawn-lock)) requires the first-instance
  flag to actually be the singleton lock and to refuse a hostile/second co-binder. Unix:
  the socket lives under an **owner-only `0700` run directory**, created via atomic
  bind-or-fail; a **stale socket** is unlinked-and-rebound only after confirming no live
  owner (the lockfile + `daemon-<H>.cap` ownership check), never blindly.
- **Canonical path roles.** `config_root` is **identity-only** in v1: it is canonicalized
  and contributes to the singleton key, but it stores no `admin_cap`, socket, lock, or other
  authority material. If `config_root` ever stores authority material, it MUST become
  owner-private and fail closed like `run_dir`. `run_dir` is the **authority-bearing runtime
  directory** and is canonicalized (symlinks resolved) and **rejected at startup if not
  owner-private** (not owner-owned, or group/world-accessible).
- **Cap/lock file safety, as a readiness precondition (S3).** `daemon-<H>.cap` and the
  spawn-lock/lockfile are created with **`O_NOFOLLOW` + exclusive create + atomic
  write-then-rename** and owner-only mode, so a pre-planted symlink or hostile pre-existing
  file cannot redirect or capture them. **Owner-only cap creation is part of the readiness
  contract** ([§2.3](#23-readiness-ack)): if the cap cannot be created owner-only — `ENOSPC`,
  permission, partial write, symlink — **startup fails** (the daemon never serves without an
  enforceable cap). These failpoints are acceptance tests. *Where* these paths resolve from, and
  the **portability** of the owner-only requirement (the unattended environments that trip it, a
  recommended resolution policy, and a single-tenant opt-out), are `daemon-core` policy —
  [§7.4](#74-path-resolution-and-the-portability-of-fail-closed-startup-deferred-to-daemon-core).
- **Peer authenticity — server AND client, both MUST, with the *correct directional
  primitive* (R3-7).** Before the server sends `admin_cap` or any data-bearing frame
  (`Message`) it MUST verify the connected peer is the same user; and **the client MUST
  verify the server's process identity BEFORE sending `Hello` (which carries `store_key`),
  before trusting `HelloAck`, and before sending `admin_cap` or any data-bearing frame**,
  failing closed otherwise — a bearer `admin_cap` is exfiltrated the instant it is sent to a
  hostile pre-bound server, and even `store_key`/`session_id` are metadata not to disclose to
  an unauthenticated server, so server authenticity cannot be a "should" and cannot wait for
  `HelloAck`. The two directions use **different OS primitives** (a common design error is to
  cite the server-side primitive for the client check):
  - **Server verifies client** (server-side): `ImpersonateNamedPipeClient` (Windows) /
    `SO_PEERCRED` on the accepted socket (Unix) — the server inspecting who connected.
  - **Client verifies server** (client-side): on the *connected* handle, **`GetNamedPipeServerProcessId`**
    (Windows) to obtain the server PID, then verify **server PID + process-start-time, the
    server token's owner SID, and the server binary's canonical-exe path/hash**; on Unix,
    `getsockopt(SO_PEERCRED)` on the *connected* socket to read the server's uid + pid, then
    the same start-time + canonical-exe verification. `ImpersonateNamedPipeClient` is a
    **server-side** call and does **not** let a client authenticate a server.

  Both credential checks MUST be **reuse-safe** (PID + process-start-time, the same reuse
  defense as watch-pids, [§9.1](#91-typed-watch-pid-predicates-oq3)) to close the TOCTOU where
  a PID is reused before its token is read. Connect-or-spawn ([§2.2](#22-auto-spawn-connect-or-spawn-and-the-spawn-lock))
  therefore runs the **client-side server-auth as step 0, before the Hello handshake**, and
  never trusts an arbitrary first endpoint binder; the daemon **spawns only the canonical
  executable** (a verified absolute path), never a relative/`PATH`-resolved name.
- **Capability redaction (S11).** `admin_cap`/`proof` are **bearer secrets** and MUST
  **never** appear in `Status.recent_errors`, `Error.message`, logs, or traces (redact to a
  fixed placeholder). Acceptance asserts no cap material in any diagnostic surface.
- **Negative tests** (acceptance): a second OS principal cannot `Hello`/`Register`/`Wait`;
  a symlinked cap/lock is rejected; a **hostile pre-bound server is rejected client-side
  BEFORE any metadata disclosure** (before the client sends `Hello`/`store_key`, not merely
  before `admin_cap`); a **second server instance is refused** by the exclusivity
  primitive; a **PID-reuse race** does not authenticate the wrong process.

### 7.3 No intra-user isolation in v1 (mr6)

`Wait`/`Register`/`Ack`/`Detach` carry no per-session proof, so **any same-user
process** can wait on an address (and read its `Message` bodies), attach, or ack. Under
[§7.0](#70-v1-threat-model-normative) this is **accepted** (same-user
trust). The consequences are made explicit so they are deliberate:

- A same-user `Wait` is **not** treated as session presence: it is pure transport and does
  **not** establish or refresh membership, so an unrelated waiter cannot mark a station present.
  Presence is the authoritative `sessionEnd` hook + the loader-pid negative signal
  ([§9](#9-liveness-model)); membership is established only by an explicit `Register`.
- Explicit-only membership and its race-safety (`store_key` keying) are specified
  in [§14](#14-session-identity-and-explicit-membership) and hold regardless of the trust model
  (they are correctness, not isolation).
- Intra-user isolation, when needed, is the reserved `per_session_cap` path (mint a
  per-`(store_key, session_id)` cap at `Register`, require it on `Wait`/`Ack`/
  `Detach`) — deferred.

This is the **sessionEnd-removal proof**: proof without an external
session→address registry — the hook presents the singleton-scoped instance secret in an
**authoritative but non-destructive** `SessionEndHook(store_key, session_id, admin_cap)` (no
incarnation — identity is the unique, stable `session_id`); the daemon checks the secret and that
`(store_key, session_id)` is in its map, then **releases that session's blocked waiters + marks
its stations IDLE** — it never destroys a station, and a late/spurious hook self-heals on the
next `Register` ([§9](#9-liveness-model)).

### 7.4 Path resolution and the portability of fail-closed startup (deferred to `daemon-core`)

[§7.2](#72-os-level-trust-boundary-mr5) freezes a **requirement** (`run_dir`
owner-private; the cap creatable owner-only; `config_root` identity-only unless it later stores
authority material) and a **behavior** (startup **fails closed** otherwise, as readiness
acceptance tests). It deliberately does **not** freeze *where* those paths resolve from, nor
*what to do on a filesystem that cannot represent owner-only permissions* — those are
**`daemon-core` policy**. This subsection records why the gap matters and the recommended
direction, so `daemon-core` starts from it rather than rediscovering it.

**Owner-only is an EFFECTIVE-permission postcondition, not just an explicit `0700`/DACL write.**
Creating the cap/dir with an explicit owner-only mode is **necessary but not sufficient** as the
final proof: on Windows DACL + inherited ACEs, POSIX-or-NFSv4 ACLs, SMB/9p, WSL/DrvFs, and other
translated filesystems, mode bits can round-trip while the **effective** access is broader or
**unknowable**. The readiness check is therefore an **effective permission / ACL / DACL
postcondition**: confirm the artifact is owner-only *in effect*, and classify any **ambiguous or
inconclusive** representation as **cannot-enforce → fail closed** (unless the explicit
single-tenant opt-out below is set).

**The failure surface is two independent trip-wires** ([§7.2](#72-os-level-trust-boundary-mr5)):
*(a)* the directory is **not owned by the running uid**, and *(b)* it is **(effectively)
group/world-accessible**. On a normal interactive install (local disk, `~/.config`/
`%LOCALAPPDATA%`, telex creating its own owner-only dir) neither fires and fail-closed startup is
invisible. The concern is that the **environments where an agent runs unattended are exactly the
ones that trip these**, and there the failure is **total** (telex will not run) and often
**unwatched** (no human reads the error):

- **Arbitrary-uid / non-root containers** (OpenShift, K8s `runAsNonRoot` random uid, uid-remapped
  mounts): the mounted dir is not owned by the running uid → trips *(a)*. A mainstream enterprise
  pattern, not exotic.
- **Network / remapped filesystems** (NFS root-squash, SMB/CIFS, **9p on WSL2 and Docker
  Desktop**, some CSI volumes): ownership/permission/ACL bits are not faithfully represented, so
  owner-only **cannot be set or verified** — distinct from *(a)*/*(b)*: the check is not *false*,
  it is *unenforceable / inconclusive*.
- **`$HOME`/`$XDG_RUNTIME_DIR` unset or shared** (cron, systemd units without `User=`, minimal CI
  shells, distroless): resolution can fall back to a world-writable location (`/tmp`, mode `1777`)
  → trips *(b)*.
- **Redirected / roaming profiles on Windows** (`%APPDATA%`/`%LOCALAPPDATA%` redirected to a
  network home drive): network-FS semantics + non-local DACLs can trip the owner-only check.
- **The umask footgun (an implementation-correctness item, not exotic).** If `daemon-core`
  creates its `run_dir` with `0755 & ~umask` rather than an **explicit `0700`**, a *normal* user
  with `umask 022` gets a world-readable dir that the §7.2 check rejects. Create with an explicit
  owner-only mode, independent of umask.

**Recommended `daemon-core` policy (direction, not frozen here):**

1. **Deterministic, documented, PLATFORM-SCOPED path resolution with an explicit override.** Do
   **not** copy a Unix order literally onto Windows (that is what strands redirected-profile
   users). Unix: an explicit `TELEX_RUN_DIR` / `--run-dir` → `$XDG_RUNTIME_DIR` → a private subtree
   under `$HOME` (e.g. `$HOME/.local/state/telex`). Windows: an explicit `TELEX_RUN_DIR` /
   `--run-dir` → a **local** `%LOCALAPPDATA%\telex\run` (never a redirected/roaming profile path by
   default). Each runtime directory is created/repaired **explicit owner-only** (`0700` /
   current-SID-only protected DACL), with a
   refuse-to-run error that **names the configured override** so the operator has an immediate
   remedy.
2. **Distinguish "cannot enforce owner-only" from "permission denied"** with a specific,
   **actionable** message (e.g. "`run_dir` is on a filesystem that cannot represent owner-only
   permissions — set `TELEX_RUN_DIR` to a local owner-private path or tmpfs") rather than a
   generic opaque failure. **Fail-closed actionability is part of the operability contract** even
   though the message text is `daemon-core`'s.
3. **Prefer `$XDG_RUNTIME_DIR` / tmpfs (Unix) or local `%LOCALAPPDATA%` (Windows) for the runtime
   artifacts** (socket, lockfile, cap) where available — owner-private and local by construction —
   which sidesteps the network-FS class for everything except the durable store. (The "lockfile"
   here is the per-config-root OS-singleton **spawn** lock; the **canonical-store** single-writer
   lock of [§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving) deliberately does
   **not** live under the config-root-overridable `run_dir` — it uses a config-root-invariant
   per-user namespace keyed by the store file-id, so all aliases of one physical store map to one
   lock target.)
4. **The remedy is path-shaped first; the trust opt-out is a narrow last resort.** Steer an
   operator in a tripped environment to **`TELEX_RUN_DIR` / tmpfs on local owner-private storage
   FIRST**. Only if that is genuinely impossible, an **explicit, logged single-tenant opt-out**
   (e.g. `TELEX_TRUST_ENV=single-tenant`) relaxes the owner-only-*file* requirement — but it is
   **narrowly defined** (it asserts **no shared or host-mounted `run_dir`, socket, lock, or cap**,
   **not** a blanket "inside a container/VM": sidecars, shared volumes, hostPath/bind mounts, and
   WSL/Docker-Desktop shares can still expose the bearer-`admin_cap` path to another principal),
   **opt-in and audited, never a silent fallback**, and it **voids**
   [§7.0](#70-v1-threat-model-normative)/[§7.2](#72-os-level-trust-boundary-mr5) protections by
   design — a **builder/operator policy call**, not a default this design takes.

**Acceptance.** The runtime owner-private-rejection failpoint is already gated
([§17](#17-gating-tests--per-backend-conformance-matrix-daemon-core-acceptance) test 14); the
**cannot-enforce-owner-only** filesystem case and the **actionable-error** contract join it as
`daemon-core` acceptance, where the actionable error **names the configured run-dir override**
(`TELEX_RUN_DIR` is the recommended example, **not** a frozen knob — the resolution order and the
opt-out are `daemon-core`'s to fix). Recorded as **ADR 0022**, with the directory role taxonomy
and Windows local runtime default accepted in **ADR 0025**.

## 8. (reserved)

*(Section intentionally folded into §5 and §14; numbering preserved for cross-refs.)*

## 9. Liveness model

Liveness is a **non-destructive UX dial**, not a correctness gate. A station's membership and
its durable message buffer persist regardless of any liveness signal; all liveness does is
**reap blocked waiters** (complete a blocked `Wait` with a `PresenceEnded` status) and **mark
the station idle**. It **never destroys a station** — a session may idle for days and still
wake on a new message. Two signals drive reaping:

1. **The sessionEnd hook — AUTHORITATIVE but NON-DESTRUCTIVE.** Quit fires `session.ended`, and
   **dismiss is assumed to also fire it** (a clean-dismiss behavior to be confirmed by a spike —
   see [revisit conditions](#design-assumptions-and-revisit-conditions); if the
   spike shows dismiss does **not** fire the hook, the **idle-TTL becomes the primary dismiss
   bound** rather than a backstop, and the safety model is unchanged because reaping is
   non-destructive either way). The harness plugin sends
   `SessionEndHook(store_key, session_id, admin_cap)`.
   On receipt the exchange **releases that session's blocked waiters and marks its stations
   IDLE** — it **never** destroys a station. The hook is authoritative because identity is the
   unique, stable `session_id` ([§14.1](#141-identity-and-in-memory-membership)): there is no
   "which life?" ambiguity to resolve. Because the action is non-destructive and the
   `session_id` is unique, a **late or spurious hook is harmless** — it costs at most one waiter
   re-arm (the agent re-attaches and re-waits), never data loss. There is no latched,
   double-checked, or liveness-vetoed teardown, and the hook carries **no incarnation token**.
   The Copilot plugin is a thin mapper: `COPILOT_AGENT_SESSION_ID → $TELEX_SESSION_ID`.
2. **The watched LOADER pid — a NEGATIVE-only signal.** The exchange watches each station's
   `watch_pids` (the loader anchor + start-time, [§9.1](#91-typed-watch-pid-predicates-oq3)).
   **Loader death** releases that session's waiters and marks its stations idle (the same
   non-destructive reap). Loader-**alive** is **never** positive presence — a lingering loader
   after a dismiss does not keep a station "live"; it only means the negative signal has not
   fired. telex core names nothing harness-specific; for non-bridge sessions the
   Copilot plugin maps `COPILOT_LOADER_PID` onto a generic `--watch-pid`.

A single **idle-TTL >= 1 day** is a non-destructive backstop ([§10](#10-reaping-and-the-idle-ttl-backstop))
for the one residual case (an unhooked dismiss whose loader pid survives). A waiter blocked past
the TTL with no delivery and no fresh agent action is **observationally identical** to a
live-idle session, so the backstop **MAY release a live-idle waiter** — but that is harmless: it
releases only the *waiter* (a `PresenceEnded`, exit `5`), the **station and buffer persist**, the
`wait` loop **re-arms** on `PresenceEnded`, and a new message still wakes the station. So the TTL
is a **non-destructive max-blocked-wait boundary**, not a cap on legitimate idle, and **no message
is lost** (at-least-once). There is **no** time-based **destruction** of a station, ever.

### 9.1 Typed watch-pid predicates (OQ3)

The singular `--session-pid` (issues #5/#17) generalizes to **typed predicates**:

- **`anchor`** — the station is alive if **any** anchor pid survives. (A loader/root pid
  is an anchor: if it is gone, the whole tree is gone.)
- **`required`** — the station is alive only if **all** required pids survive. (A
  specific per-session pid, where one exists, is required.)
- A **pid + start-time reuse guard** accompanies every watched pid: a pid is "alive" only
  if it is alive **and** its process start-time matches the captured start-time. A pid-only
  liveness check is insufficient — it admits a pid-reuse false-positive — so the start-time
  guard is required.

**Non-bridge v1 floor = a single loader `anchor` + start-time.** The `required`/`anchor`
flag surface is exposed **only where a real consumer/test exists**: for pull/non-bridge
sessions, the populated predicate is the loader anchor. Bridge attach is intentionally
process-unanchored: the Copilot adapter registers push delivery and does not populate
daemon `watch_pids` from `COPILOT_LOADER_PID` or ambient `TELEX_SESSION_PID`. Once a
fresh bridge observes `sessionEnd(reason=complete)`, the adapter explicitly replaces
the predicates with the bridge host PID: stable across extension reloads, but a
negative teardown signal for a true App or one-shot CLI exit.

### 9.2 Loader-pid: the sufficient negative signal (OQ4)

Empirically grounded (live probe, Copilot CLI 1.0.64-1, Windows): the harness exposes
`COPILOT_AGENT_SESSION_ID` and `COPILOT_LOADER_PID`. `copilot.exe` is a **supervisor that
re-execs an identical-argv inner worker**; the inner worker's PID is **not** exposed as an
env var and spawns lazily. We **do not need** a per-session inner pid: liveness here is a
**non-destructive UX dial, not a correctness gate**, so a coarse cohort signal is exactly
right for non-bridge/pull sessions. The watched **loader pid (anchor + start-time)** is
precisely the right and sufficient
**negative** signal — when the loader is gone the whole session tree is gone, so the exchange
reaps that session's waiters and marks its stations idle. Loader-**alive** is never positive
presence (a lingering loader after a dismiss is not "live"); the negative-only reading is what
makes loader-death a safe reap trigger and a surviving loader merely a "not-yet-fired" state.

The residual case — an **unhooked dismiss where the loader pid survives** — is bounded by the
idle-TTL backstop ([§10](#10-reaping-and-the-idle-ttl-backstop)), which releases only that
station's presumed-dead waiters (non-destructively). The ppid-walk is still rejected
(superseded ADR 0012: a reparented background launch makes ppid unsound).

### 9.3 Reaping-path matrix (the four non-destructive cases)

The exchange reaps a station's blocked waiters via exactly one of four paths. **Every path is
NON-DESTRUCTIVE**: it releases waiters and marks the station idle; it never destroys the
station or its durable buffer. The station survives and wakes on the next message.

| # | Trigger | Mechanism | Action |
|---|---|---|---|
| 1 | **sessionEnd hook** (clean quit; **dismiss pending the [§9](#9-liveness-model) spike**) | authoritative `SessionEndHook(store_key, session_id, admin_cap)` ([§9](#9-liveness-model)) | release that session's waiters + mark its stations idle (never destroy) |
| 2 | **loader-pid death** — the negative-only watch-pid predicate resolves dead per [§9.1](#91-typed-watch-pid-predicates-oq3) (no anchor pid survives, or a start-time mismatch) | the daemon's local watcher reaps that session | release waiters + mark idle |
| 3 | **idle-TTL backstop** (>= 1 day) | the unhooked-dismiss + loader-alive residual ([§10](#10-reaping-and-the-idle-ttl-backstop)) | release **presumed-dead** waiters + mark idle |
| 4 | **operator reset** | privileged `Reset` (see [§10.2](#102-operator-reset)) | release waiters + mark idle |

A reaped station is **idle, not gone**: its membership and durable message buffer remain, so a
new message wakes it (the next `Wait` re-arms a waiter). The next section governs reaping and
the idle-TTL backstop.

## 10. Reaping and the idle-TTL backstop

Reaping is **non-destructive**: on a definite liveness signal the exchange **releases a
session's blocked waiters and marks its stations IDLE** — it never destroys a station, never
evicts membership, and never touches the durable message buffer. A station's membership (the
in-memory `MemberRecord`, [§5](#5-membership-model-and-record-shapes)) and the durable buffer
persist **indefinitely**: a session may idle for days and still wake on a new message. There is
no `occupied_stale`/attendance-staleness machinery and no force-takeover — those existed only to
adjudicate weak-liveness and to invalidate incarnation tokens, both of which are gone.

**Idle-station resource budget (C1).** Because reaping is non-destructive, idle stations retain
their (in-memory) membership and their durable buffer indefinitely, so a long-lived daemon can
accumulate idle entries. `daemon-core` exposes a `Status` counter + a warning threshold for
accumulated idle stations and stress-tests synthetic idle stations before beta-scale expansion;
modest at v1 single-user scale.

### 10.1 Non-destructive reaping

A blocked `Wait` is reaped (completed with a `PresenceEnded` status —
[§6.2](#62-request--response-frames)) on a **definite signal**, and the station is marked idle:

- the **authoritative sessionEnd hook** (release the session's waiters + mark idle), or
- **loader-pid death** (the negative-only watch signal — [§9](#9-liveness-model)).

Reaping changes nothing durable: the lease row keeps its epoch high-water, the membership entry
remains, and any buffered-but-unacked message is still there. A later message wakes the station
(its next `Wait` re-arms a waiter, then prints and the agent acks). Because reaping is
non-destructive and `session_id` is unique, a **late or spurious signal is harmless** — at worst
one waiter re-arms.

**The idle-TTL >= 1 day backstop.** Exactly one residual escapes both definite signals: an
**unhooked dismiss whose loader pid survives** (no hook fired, loader-alive gives no negative
signal). A single **idle-TTL of at least one day** bounds it: a waiter that has been blocked with
**no delivery and no fresh agent action** for longer than the TTL is treated as **presumed dead**
and released (the station marked idle). The TTL is:

- **non-destructive** — it releases only a (presumed-dead) waiter as a `PresenceEnded` and marks
  the station idle; it never removes membership or the buffer;
- **a max-blocked-wait boundary, not a cap on legitimate idle** — because a live-idle waiter and
  an unhooked-dead waiter are **observationally identical**, the TTL **MAY** release a *live-idle*
  waiter; that is harmless because the `wait` loop treats `PresenceEnded` (exit `5`) as a
  **re-arm**, the station + buffer persist, and a new message still wakes the station (no loss,
  at-least-once). The TTL never *destroys* a station;
- a **UX/latency dial**, not a correctness gate — at-least-once delivery + explicit ack
  ([§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving)) guarantee no message
  is lost regardless of when a waiter is released.

### 10.2 Operator reset

`Reset { store_key, address, proof }` ([§6.2](#62-request--response-frames)) is the operator
break-glass: it **releases the station's waiters and marks it idle** — the same non-destructive
action a definite signal would take, available on demand. It mints **no** new epoch for session
eviction and rotates **no** nonce: there is no incarnation token to invalidate, so there is
nothing to fence. (The lease-epoch still increments only on the genuine delivery-ownership
transitions of [§11](#11-lease-epoch-fence-the-spine) — claim/handoff/reclaim — never as a
session-eviction device.) Reset is **audited**: it emits an operator-audit `recent_error`/event
surfaced in `Status` with the prior occupant, so an operator action is never silent. A short
operator runbook (when reset is appropriate, and how to confirm the session is truly gone) is
part of the `daemon-core` operator docs.

## 11. Lease-epoch fence (the spine)

Keyed by `address` alone with no owner generation, a lease row could be written on
stall/crash/handoff/reclaim by a daemon that no longer owns it (duplicate delivery,
ownership flip-flop). The fence that prevents this is a **monotonic `lease_epoch` +
`owner_instance_id`**. This is the single-writer guarantee and the spine of daemon-down
recovery, upgrade handoff, and Postgres reclaim. The mechanism below is the same on
SQLite and Postgres; the per-backend conformance matrix is [§17](#17-gating-tests--per-backend-conformance-matrix-daemon-core-acceptance).

### 11.1 Epoch lifecycle (OQ1)

- **The epoch is a durable, monotonic, never-reused per-address high-water mark.** It
  only ever increases for an address — across claim, release, re-claim, handoff, crash,
  and reclaim. The waiter epoch-filter and "higher epoch wins" reclaim both depend on
  this, so it is a normative invariant, not a convention.
- **Claim is a compare-and-set that pins the observed epoch AND owner and increments the
  epoch in the backend** (not in the client), so two concurrent claimants cannot both
  win or skip a value. A claim sets only the **ownership/fence** columns
  (`owner_instance_id`, `lease_epoch`, `last_heartbeat`); it does **not** write `occupant`,
  which is set only by `Register`, so a bare recovery/stale-claim never forges occupancy.
  `:backend_now` is the **`BackendClock`** — a frozen contract with one
  backend-specific implementation each (**R3-Sb**), never a client-supplied local timestamp:
  on **Postgres** it is the true server clock (`now()`/`CURRENT_TIMESTAMP`, evaluated
  server-side so every writer across processes/machines shares one domain); on **SQLite**
  there is no server, so the single writer **is** the one daemon process — but `BackendClock`
  **MUST be durable across a daemon restart (R4-6)**, because the timestamp it stamps
  (`last_heartbeat`) is **persisted** and then compared
  against a *later* daemon's "now" across exactly the restart that the daemon-down TTL
  ([§14.5](#145-daemon-down-and-the-ttl-backstop)) and retention span. A bare process-monotonic
  clock **rebases on restart** and makes those comparisons meaningless (TTL/stale-cutoff could
  fail open → resurrection, or fail closed). The SQLite `BackendClock` is therefore a **durable,
  persisted, monotonic high-water clock**: a `clock_hwm_ms` is kept in the store, and each read
  returns `max(wall_now_ms, clock_hwm_ms + 1)` and persists the new high-water in the same
  transaction — so it never moves backward (across restart, suspend/resume, or wall-clock skew)
  while still tracking real time, and a respawned daemon resumes from the persisted high-water.
  (It remains injectable for tests.) Both implementations satisfy the same invariant — the
  **persisted** `last_heartbeat` and `stale_cutoff` are
  read from **one** durable clock domain ([§11.5](#115-postgres-cross-machine-reclaim-in-epochs-not-timing)).
  The normative claim statement, identical on both backends:

  ```sql
  UPDATE leases
     SET owner_instance_id = :me,
         lease_epoch = lease_epoch + 1,
         last_heartbeat = :backend_now
   WHERE address = :addr
     AND lease_epoch = :observed_epoch
     AND owner_instance_id IS NOT DISTINCT FROM :observed_owner
     AND (owner_instance_id IS NULL OR last_heartbeat < :stale_cutoff)   -- → rows: 0|1
  ```

  `0` rows = lost the race (re-read and retry, or report held-elsewhere). The increment
  is `lease_epoch + 1` evaluated by the backend, never a client-computed
  `:observed_epoch + 1`. (`Register` additionally sets `occupant` in the same transaction
  as the claim.)
- **First-ever absent row** (the address has no `leases` row yet) is created by an
  **`INSERT INTO leases (address, lease_epoch, owner_instance_id, last_heartbeat) VALUES
  (:addr, 1, :me, :backend_now) ON CONFLICT(address) DO NOTHING`** — the insert both
  **creates the epoch at `1` AND claims ownership** for the inserter (fence and ownership
  columns set together, never a transient ownerless row at epoch 1). If the insert succeeds
  (1 row) the claimant **owns the address at `lease_epoch = 1`** (then `Register` adds
  `occupant` in the same transaction); if it conflicts (0 rows — a row appeared
  concurrently), the claimant falls through to the UPDATE CAS above (which will pin the
  now-observed epoch+owner). A row whose `lease_epoch` column is `NULL` (an **unowned/foreign**
  row) is claimed by a **separate, explicit** path
  (`... WHERE address = :addr AND lease_epoch IS NULL`) that sets `lease_epoch = 1`.
  **`NULL` is never conflated with `0`** in the normal claim predicate.
- The winner's `owner_instance_id` is its stable instance identity for the daemon's life;
  `occupant` is a **human/host label of the attending session** (informational), distinct
  from `owner_instance_id` (the daemon fencing identity) and never overwritten by a claim.

### 11.2 Epoch-guarded heartbeat, non-deleting ReleaseOwnership, and self-demotion (mr2, mr3)

**Heartbeat** is epoch+owner-guarded, returns a rowcount, and updates the **lease-liveness
proof only** (`last_heartbeat`). It is **not** session-presence: membership is in-memory and
explicit-only ([§14.1](#141-identity-and-in-memory-membership)), so the heartbeat says nothing
about whether the attending agent is alive — that is the liveness model's job
([§9](#9-liveness-model)), and it is non-destructive regardless. The heartbeat keeps the
delivery-ownership lease fresh so a stale predecessor can be fenced:

```sql
heartbeat: UPDATE leases SET last_heartbeat = :backend_now
            WHERE address=? AND lease_epoch=? AND owner_instance_id=?
            -- → rows: 0|1
```

**`ReleaseOwnership` does NOT delete the row (R3-2 / spar).**
Deleting would discard the only durable carrier of `lease_epoch` (a later claim would reset
the epoch 7 → 1, breaking monotonicity). `ReleaseOwnership` is the **daemon-stop / crash
handoff** path: it clears the **fencing identity only** (`owner_instance_id`) and **preserves
the epoch high-water**, so the next claimant continues the monotonic sequence
(§16 upgrade continuity):

```sql
ReleaseOwnership: UPDATE leases SET owner_instance_id = NULL
                   WHERE address=? AND lease_epoch=? AND owner_instance_id=?   -- → rows: 0|1
```

This is a **reserved-continuity** state, not removal: the ownerless row is **immediately
re-claimable at the backend** (`owner_instance_id IS NULL`) by whichever daemon next serves the
address. Membership is unaffected — it never lived in the lease row; a session that wants the
address simply (re-)attaches with an explicit `Register`
([§14.1](#141-identity-and-in-memory-membership)).

Delivery ownership is derived from `owner_instance_id IS NOT NULL` (and not stale), **never from
row existence**. **Normative no-delete invariant:** no code path — `ReleaseOwnership`, detach,
cleanup, test helper, or migration — may `DELETE` a lease row whose `lease_epoch` matters; all
of them null the owner and preserve the high-water epoch. **There is no v1 GC of lease rows at
all** (R4-4/R5-3): rows are retained for the store's life (any future reclamation is
out-of-scope issue #24, below). (If true
row reclamation is ever needed, the high-water moves to a separate append-only
`address_epoch(address, epoch)` table; out of scope for v1, where unbounded retired-row
growth is acceptable at single-user scale — GC is issue #24.)

A **0-row heartbeat or `ReleaseOwnership`** means a higher epoch exists. The daemon
**self-demotes** for that address — stop emitting AND stop heartbeating (relinquish the
address), release its waiters, and drop the in-memory station. It must not keep heartbeating
(which would hold the lease fresh and starve a successor). The `heartbeat` backend API
**returns a rowcount** (0 rows means a higher epoch exists, triggering self-demotion); a
`Result<()>` with no rowcount is insufficient for this contract.

### 11.3 Server-side delivery fence (mr1 — at-least-once preserving)

**The fence must preserve the ratified at-least-once contract (ADR 0011) — it must never
introduce message loss.** A message is durably MARKed consumed only **after the agent has
explicitly acked it**, never on a transport event.

**Delivery-selection precondition.** Before the fence runs, an address is **eligible for
delivery only if it is owned and attended** — the daemon is the current delivery owner
(`owner_instance_id = :me` at the current `lease_epoch`) and there is an in-memory membership
record with a blocked waiter ([§5](#5-membership-model-and-record-shapes)). A `Wait` for a
session/address the exchange does not know returns **`NeedsAttach`**
([§6.2](#62-request--response-frames)), not a delivery, so the daemon never EMITs against a
session it has no membership for.

```text
mark_consumed_if_current_owner(recipient, owner_instance_id, lease_epoch, message_id)
    -> Result<DeliveryOutcome>

DeliveryOutcome = Marked | AlreadyConsumed | AckNoOp | NotOwner
```

The new commit boundary is **EMIT → the waiter PRINTS → the AGENT acks → the daemon MARKs**:

1. *(optimization only — not the fence)* if in-memory state already knows it is not the
   current owner, skip and self-demote.
2. **EMIT** `Frame::Message(M, lease_epoch)` to the blocked waiter.
3. **The waiter PRINTS `M` to stdout — transport only.** The one-shot `telex wait` client
   writes/flushes `M` to its stdout and exits. **This stdout flush is NOT the consumed mark**:
   it is pure transport. If the waiter dies, the connection drops, or the print is truncated,
   nothing is MARKed and `M` simply redelivers (at-least-once). No `DeliveryAck`, no per-emit
   nonce, no ACK deadline, no connection-binding correlation — the transport carries no commit
   authority.
4. **The AGENT issues an explicit `Ack{store_key, session_id, address, message_id}`**
   ([§6.2](#62-request--response-frames)), immediately on reading `M`, naming the `address` the
   message was delivered to. The daemon **validates the session attends `address`** and writes
   the **durable, epoch-guarded MARK-consumed** for `(message_id, recipient = address)` via
   `mark_consumed_if_current_owner(...)`. The MARK is **idempotent** on `(message_id,
   recipient)`: a replayed or duplicate ack, an ack arriving after the station went idle, or an
   ack from a second waiter that also printed the same message all converge on the one durable
   consumed row. Because the ack is decoupled from any EMIT-time connection, a late ack is never
   a race — it either records the (still-undelivered) consume or is an idempotent no-op.

   **Ack edge outcomes (frozen, M1 residual).** (a) **PRINT → `Detach` → `Ack`** (the agent
   dropped the station, then acks): membership is gone, so the `Ack` returns **`NeedsAttach`** and
   `M` stays **unconsumed** and **redelivers** — the `Ack` does **not** auto-re-attach or resurrect
   a deliberately detached station (the agent re-attaches explicitly only if it still wants the
   address). (b) **`Ack` for an attended `address` with no `(message_id, recipient)` delivery row**
   (the message was never delivered to that recipient) is a **typed `AckNoOp`** (idempotent no-op):
   the daemon does **not** insert a consumed row, so a later genuine delivery of that
   `(message_id, recipient)` is **not** masked. (`AckNoOp` joins `Marked`/`AlreadyConsumed`/
   `NotOwner` as a mark outcome.)

   **The ownership check and the mark MUST be one atomic step (R3-5).** Under the stated
   Postgres `READ COMMITTED` autocommit model a two-step *read owner → mark* races a
   transfer/reclaim that rotates ownership between the read and the mark (the mark would then
   commit as a non-current owner). The frozen shape locks the lease row first, in **one
   transaction**:
   - **Postgres:** `SELECT owner_instance_id, lease_epoch FROM leases WHERE address=:addr FOR
     UPDATE` (row-lock), compare to the caller's `(owner_instance_id, lease_epoch)`, then write
     the consumed mark, then `COMMIT`.
   - **SQLite:** the same sequence inside a **`BEGIN IMMEDIATE`** transaction. **Framing note
     (R4-S2):** `BEGIN IMMEDIATE` takes a **database-wide** write lock in SQLite, **not** a
     row-level lock — it briefly serializes **all** writers for the short
     lock→compare→mark→commit transaction (correctness is fine: on the single-host path the
     daemon is the lone writer — guaranteed by the OS-singleton + the per-store advisory lock, below — and the tx is short).
     The **per-address critical section** bounds only *in-process* concurrency. (Postgres `FOR
     UPDATE` is genuinely row-level, so unrelated addresses proceed concurrently.)

   The **owner-directed transfer** and the **reclaim CAS** take the **same lease-row lock**, so
   they serialize against the mark — closing the rotate-between-check-and-mark race. The method
   returns one of, with **strict outcome precedence**:
   - **`NotOwner`** (precedence-winning, **fatal**): returned whenever the caller is **not the
     current `(address, owner_instance_id, lease_epoch)`** — **even if the message is already
     consumed**. The daemon **self-demotes immediately**
     ([§11.2](#112-epoch-guarded-heartbeat-non-deleting-releaseownership-and-self-demotion-mr2-mr3))
     and stops draining the rest of the backlog. (Without this precedence, a successor `S` that
     marks first would make a stale predecessor `P` see `AlreadyConsumed` and keep emitting
     stale-epoch frames — the exact race the fence exists to stop.)
   - **`AlreadyConsumed`** → returned **only after** current ownership is confirmed;
     **success** (idempotent), continue draining. *Not* fatal.
   - **`Marked`** → success; continue draining.
   - **`AckNoOp`** → returned (**after** current ownership is confirmed, like `AlreadyConsumed`)
     when there is **no** `(message_id, recipient)` delivery row to mark — i.e. the recipient was
     **never delivered** this message. Consumed rows are **retained** as the durable authority and
     are **not pruned in v1** ([§5.1](#51-durable-lease-row-columns-new)), so a
     delivered-then-consumed `(message_id, recipient)` **always** has a row and resolves to
     `AlreadyConsumed`, **never** `AckNoOp` — the never-delivered meaning is **unambiguous** (no
     compaction race). **Success, idempotent, inserts nothing** — so a never-delivered
     `(message_id, recipient)` cannot be masked by a fabricated consumed row, and a genuine later
     delivery still marks normally. Because `AckNoOp` is gated **behind** the `NotOwner` check, a
     stale/superseded owner acking a never-delivered row still gets `NotOwner` (and self-demotes),
     **never** `AckNoOp`.

**Writer authority — three layers.** **(1) Per config root:** the **OS-singleton** (Unix
flock/fcntl + AF_UNIX bind / Windows named-mutex + named-pipe first-instance,
[§2.2](#22-auto-spawn-connect-or-spawn-and-the-spawn-lock) /
[§7.2](#72-os-level-trust-boundary-mr5)) guarantees exactly one exchange process per
`(user SID, config root, protocol-major)`. **(2) Per physical store — single-host SQLite:**
because the singleton key excludes store identity ([§2.1](#21-singleton-identity)) and one SQLite
file can be reached from **two distinct config roots** (two `--db`/`TELEX_DB` paths resolving to
the same file), the daemon acquires a **canonical-store-scoped advisory lock** when it opens a
SQLite store and **fails closed for that store** (refuses to serve it, surfaced in `Status`) if
another exchange already holds it — so exactly one exchange writes a given SQLite store, even
across config roots. **Lock semantics (frozen):** a **kernel/connection-owned OS advisory lock
keyed _solely_ by the canonical store file identity** (device+inode on Unix /
`GetFileInformationByHandle` file-id on Windows), held in a **per-user, config-root-INVARIANT lock
namespace** so that **every alias of one physical store — across all config roots — resolves to
exactly ONE lock target**. Two properties are required, both frozen. **(a) Separate from the SQLite
db file** — the lock is its own object, never the db file, so it can **never collide with, or be
released by, SQLite's own database-file locking protocol** (`BEGIN IMMEDIATE` etc.; locking the db
file directly would interact with SQLite's own lock bytes / fd-ownership lifetime and could **fail
open**), and it is **not** a path-derived sidecar beside the db (two hardlink paths share one inode
→ one file-id → one lock, closing the hardlink hole). **(b) Config-root-invariant location** — the
lock target is **NOT** placed under `run_dir`: `run_dir` is config-root-dependent (`TELEX_RUN_DIR` /
`--run-dir`,
[§7.4](#74-path-resolution-and-the-portability-of-fail-closed-startup-deferred-to-daemon-core)), so
two config roots that alias the **same physical store** but resolve **different** run_dirs would
otherwise take two different lock files and **both** advisory locks would succeed → **two**
exchanges writing one store (a cross-config-root single-writer hole at the lock-namespace
layer). Instead the namespace root is derived from the **stable per-OS-user identity (uid / SID),
ignoring the telex run-dir override**. **Conformance predicate (frozen):** a mechanism is conforming
only if it yields **exactly one lock target per (physical store file-id, OS user)** that is
invariant across **all config roots, `run_dir` overrides, login/logon sessions, and namespaces**,
and that a **different OS user can neither hold nor squat** (cross-user isolation,
[§7.0](#70-v1-threat-model-normative)). Any mechanism whose OS scope is **narrower** than this
per-user invariant — per-logon-session, per-network-namespace, or a world-bindable/squat-able name —
is **non-conforming** and the daemon **must fail closed** rather than use it. **Conforming mechanism
(both platforms): a filesystem advisory lock on `store-<fileid>.lock` inside a validated,
owner/SID-private, per-user lock directory** — squat-proof because a different OS principal cannot
create the lock file inside a directory it has no access to, and inode/path-scoped (not a session-
or network-namespace object), so it spans login sessions and namespaces. **Unix** — `flock`/`fcntl`
on `store-<fileid>.lock` in a **single, canonical, validated `0700` uid-scoped lock dir**. The dir
must resolve to **one** inode for **all** same-uid contexts — a deterministic per-uid root chosen by
**one** documented rule (e.g. `$XDG_RUNTIME_DIR` *validated* as the real per-user runtime dir, **or**
a fixed uid-derived path such as `/run/user/<uid>/telex/locks/` or `$HOME/.local/state/telex/locks/`),
**not** a per-process best-available fallback chain; if the canonical per-uid root cannot be resolved
and validated, **fail closed** rather than silently use a different inode (a divergent dir would
split one store across two lock targets → two writers). **Windows** — `LockFileEx` on
`store-<fileid>.lock` in a **single, canonical, validated current-SID-only local per-user lock dir**
(e.g. under a local, non-roaming `%LOCALAPPDATA%\telex\locks\` with a current-SID-only DACL),
resolved for **all** same-SID contexts by **one** documented rule (**not** a per-process
env/best-available fallback) and **fail-closed on divergence** — symmetric with the Unix
one-canonical-root rule above. This **mirrors the Unix `0700` approach** and is squat-proof for the
same reason — a different SID cannot create the lock file in a SID-private directory — and spans the
user's logon sessions because it is a filesystem path, **not** a session-named object. Here
**"validated"** is the [§7.4](#74-path-resolution-and-the-portability-of-fail-closed-startup-deferred-to-daemon-core)
**effective-permission postcondition** (owner == running uid / current-SID; effective `0700` /
current-SID-only DACL; a **local, non-roaming, advisory-lock-honoring** filesystem; any
**ambiguous/inconclusive** representation classified **cannot-enforce → fail closed**), applied to
the **canonical-store lock dir** exactly as to `config_root`/`run_dir`. **Known non-conforming
mechanisms (must ALWAYS fail closed):** net-namespace-scoped abstract `AF_UNIX` sockets (and any
world-bindable name); session-scoped `Local\` named objects; **and a bare well-known `Global\` named
object** — the `Global\` namespace is **world-creatable**, so a different OS user can **pre-create**
the predictable `Global\telex-store-<fileid>` first; opening an **already-existing** name returns the
existing object while **ignoring the supplied security descriptor**, so the daemon would either
coordinate single-writer authority through a **foreign-owned object** (squat-to-control) **or** see a
wrong-owner object and **fail closed** (squat-to-**DoS** — the squatter denies the victim its own
store). Because a world-creatable name can **always** be squatted to DoS, it can **never** satisfy
the predicate's *"neither hold nor squat"* and is therefore **never conforming** — there is **no
owner-SID escape hatch**. (An atomic creator/owner-SID check on a foreign pre-existing object remains
a sound **generic fail-closed diagnostic**, but it is **not** a conforming store-lock mechanism; the
SID-private filesystem lock above is the one conforming Windows mechanism and covers Windows fully.) The concrete mechanism is
platform-scoped `daemon-core` latitude **subject to the predicate**; the invariance is frozen. The
per-config-root OS-singleton **spawn** lock ([§7.2](#72-os-level-trust-boundary-mr5)) legitimately
stays in `run_dir`; only this **canonical-store** lock is store-identity-scoped and
config-root-invariant. If
the canonical file identity cannot be computed, **or no config-root-invariant per-user lock target
can be resolved**, **fail closed** (surfaced in `Status`). A **SQLite-concurrent
acceptance probe** holds the store lock, opens the db, runs a `BEGIN IMMEDIATE` write + checkpoint,
and proves a second alias-path daemon **fails closed without deadlock** (tests 2/5). Held for the
**store-serving lifetime**, **auto-released on daemon
crash** (so a dead daemon never wedges the stop/drain/respawn floor), and **released on clean
`Drain`/stop** so a respawn re-acquires it.
**Canonical store identity** = the canonicalized absolute path resolved through symlinks/hardlinks
plus, where available, device+inode / Windows file-id, normalized for case/short-name/UNC. On a
**weak/network filesystem where advisory locking is inconclusive** (NFS/SMB/9p/WSL-DrvFs — the
same family [§7.4](#74-path-resolution-and-the-portability-of-fail-closed-startup-deferred-to-daemon-core)
flags), the daemon **fails closed with an actionable error** (the durable store should sit on a
lock-honoring local FS), never silently runs two writers. **(3) Per store — multi-writer
Postgres:** the **lease-epoch fence** is the arbiter; per-host exchanges legitimately race, higher
epoch wins, the demoted owner stops delivering
([§11.5](#115-postgres-cross-machine-reclaim-in-epochs-not-timing)). Postgres is in v1 scope. The
store-lock is a **SQLite single-host** mechanism; the **live ordered handoff**
([§11.4](#114-ordered-handoff--owner-directed-atomic-transfer-sf3)) — where a successor opens the
backend while the predecessor still serves — is a **multi-writer (Postgres)** mechanism, so the
store-lock and a live two-daemon overlap never apply to the same store.

**Why this is at-least-once with no loss window:** any crash, pipe break, missing ack, or
ownership rotation **after EMIT but before a successful MARK** leaves `M` unconsumed in
`deliveries`, so the current owner redelivers it → a **duplicate**, never a loss. The **only**
thing that prevents a superseded owner from systematically re-delivering is the epoch-guarded
MARK returning `NotOwner` (which wins over `AlreadyConsumed`) and forcing self-demotion (the
in-memory check in step 1 is just an optimization). The at-least-once contract, stated
normatively: **`M` is delivered repeatedly until exactly one current-epoch owner records a
successful agent-acked MARK; consumers dedupe by `message_id`.** The duplicate count is bounded
by the number of failed owners/handoffs, not "exactly one." The `lease_epoch` on the frame is a
**secondary** filter a waiter applies only **after** it has independently learned a newer epoch
(via reconnect/handshake); it is **not** a live defense against a stale daemon — that defense is
the server-side MARK plus self-demotion.

The corresponding [§17](#17-gating-tests--per-backend-conformance-matrix-daemon-core-acceptance)
gating test asserts, across crash-after-PRINT/before-ACK, crash-after-ACK, two-waiters-both-
print-then-one-ack, ack-after-station-idle, ack-replay, and **ownership-rotation-after-EMIT plus
successor-marks-then-predecessor-marks**, that every message reaches a waiter **at least once**
(never zero), that the `(message_id, recipient)` consumed mark is idempotent, and that a
superseded owner stops after one `NotOwner` (even when the message was already consumed by `S`).

**Performance contract (R3-Sf).** The EMIT→PRINT→ACK→MARK path and its lease-row lock sit on the
**per-address hot path**, so the budget is frozen as acceptance, not left implicit: `daemon-core`
freezes a **p95/p99 single-delivery fence latency budget** (local IPC RTT + one lease-row-locked
mark) and a **numeric dedup resource contract** (the per-recipient `message_id` dedup set's
bounded memory/row footprint and its retention window). These are **benchmarked** as part of the
gating matrix; the fence is **not weakened** (e.g. dropping the agent ack or the lock) to meet
them — if a budget cannot be met, it is renegotiated explicitly, the correctness fence stays.

### 11.4 Ordered handoff = owner-directed atomic transfer (sf3)

A graceful handoff (coordinated upgrade/stop where a successor `S` exists) must not lapse
the lease, leave an ownerless window a third daemon could hijack, or double-deliver. The
predecessor `P` transfers ownership **directly to `S` in one guarded statement** — there
is no release-then-claim gap and no generic "claim from a live owner" path (either would
admit a hijack):

```text
prepare  → S is spawned and READY (endpoint bound, backend open, recovery pass done)
quiesce  → P stops accepting new Wait/Register for the address; stops new drains
flush    → P finishes in-flight MARK critical sections; any EMITted-but-unmarked message is left for S to redeliver
transfer → one atomic UPDATE: P@epoch E → S@epoch E+1
```

```sql
UPDATE leases
   SET owner_instance_id = :successor,
       lease_epoch = lease_epoch + 1,
       last_heartbeat = :backend_now
 WHERE address = :addr AND lease_epoch = :E AND owner_instance_id = :predecessor  -- → rows: 0|1
```

The transfer writes only ownership/fence columns (`owner_instance_id`, `lease_epoch`,
`last_heartbeat`) — it does **not** rewrite the lease row's `occupant`/`session_id` (a
daemon-to-daemon transfer carries **delivery ownership**, not a change of which session occupies
the address). **Membership** — the set of addresses a session attends — is in-memory and
explicit-only ([§14](#14-session-identity-and-explicit-membership)), so whether a station is
idle or attended is a function of in-memory waiters in the owning process, not of a durable
column; a transfer cannot make a dead-but-unhooked station look freshly present.

Properties: no ownerless gap (`P@E → S@E+1` atomically); no third-party hijack (the owner
is never `NULL`/stale during the transfer, so a normal stale-claim cannot interpose);
monotonic (epoch increments once, in-SQL, `:backend_now` = server clock); concurrent
transfers serialize on the row; the transfer's **pinned-row write also serializes against the
delivery MARK's lease-row lock** (R3-5), so an in-flight mark sees either the pre- or
post-transfer owner atomically, never a torn read; `P`'s later heartbeat/release/mark at `E`
returns 0 rows so `P` self-demotes; any `P`-emitted-but-unmarked message stays undelivered and
`S` redelivers it. **Successor readiness is a precondition:** `P` performs the transfer **only
after `S` reports READY** (the `prepare` step); if `S` crashes **before** the transfer, the
row is unchanged and `P` keeps ownership (abort the handoff, retry or fall back to release);
if `S` crashes **after** the transfer, `S@E+1` is simply a crashed owner whose lease ages
out via stale-claim recovery like any other crash — no special case. **Crash-based
handoff** (no live `S`, `P` dead/stale) is not a transfer — the successor uses the normal
stale-claim CAS ([§11.1](#111-epoch-lifecycle-oq1)); the **minimal upgrade floor**
([§16](#16-minimal-upgrade-floor)) uses non-deleting release + next-call stale-claim,
whose brief ownerless window is acceptable single-user (no competing claimant; messages
queue durably). **Backend scope (M4).** The **live** ordered transfer above — a successor that
has the **backend open** ([§11.4](#114-ordered-handoff--owner-directed-atomic-transfer-sf3)
`prepare`) while the predecessor still serves — applies to the **`shared_multi_writer` (Postgres)**
backend, where two exchanges may legitimately hold the backend open and the epoch arbitrates. On
the **single-host SQLite** path the per-store advisory lock ([§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving))
**forbids** a live two-daemon overlap on one store, so a SQLite upgrade/stop uses this
**release + next-call respawn floor** (the outgoing daemon releases the store-lock and
non-deleting-releases ownership; the successor respawns on the next client call and re-acquires
the lock). So the live successor-readiness handoff and the SQLite store-lock never contradict. A **per-step handoff crash matrix** (kill/signal after prepare, quiesce,
flush, transfer — on **both** `P` and `S`) is part of [§17](#17-gating-tests--per-backend-conformance-matrix-daemon-core-acceptance) and must
recover with no duplicate-beyond-at-least-once and no loss.

### 11.5 Postgres cross-machine reclaim (in epochs, not timing)

On Postgres two daemons can race across machines. Reclaim is **expressed in epochs, not
wall-clock**: a reclaiming daemon wins via the pinned-epoch+owner CAS of
[§11.1](#111-epoch-lifecycle-oq1); the loser self-demotes on its next 0-row heartbeat. No
timing assumption decides ownership. The **stale precondition** that *gates* a reclaim
(`last_heartbeat < stale_cutoff`) is itself a clock decision, so it uses the **backend/
database-server clock as the single time domain** for `last_heartbeat`, the
`stale_cutoff`, and the stale/TTL predicates (see
[§10.1](#101-non-destructive-reaping)) — never
one machine's local `now` compared against another's timestamp. SQLite-local is the
simple single-writer case (commit order == id order); `postgres-parity` proves the
competing-daemon behavior under MVCC. Correctness rests on READ COMMITTED autocommit reads
(the isolation precondition pinned by ADR 0013); the per-backend fault-injection and
isolation matrix is [§17](#17-gating-tests--per-backend-conformance-matrix-daemon-core-acceptance).

## 12. (reserved)

*(Legacy-holder cutover is a one-time migration off the resident-holder model, not part of the
standing design; the mechanism is recorded in [DECISIONS.md](DECISIONS.md) ADR 0024. The only
durable residue is that a `lease_epoch IS NULL` row is treated as **unowned/foreign** and never
conflated with `0` — see [§5.1](#51-durable-lease-row-columns-new) /
[§11.1](#111-epoch-lifecycle-oq1).)*

## 13. Delivery and `seen` dedup

The exchange reuses the **durable per-recipient delivery buffer** of ADRs 0011/0013 (the
`deliveries(message_id, recipient)` table, `UNIQUE(message_id, recipient)`,
`fetch_undelivered`) unchanged as the **cross-epoch / cross-restart dedup authority**.
The live drain remains "deliver the undelivered set, authoritative on delivery state,
never on id ordering" (ADR 0013), now fenced by [§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving).

The in-memory `seen` dedup set is **bounded and epoch-scoped** for a long-lived daemon: an
unbounded, never-pruned set would grow without limit and carry stale identity across epochs.
The model is:

- **Durable `deliveries` is the authority** for "has this `(message_id, recipient)` been
  consumed (agent-acked)?" — no behavioral change to 0011/0013 beyond the consumed mark now
  being triggered by the explicit agent `Ack` ([§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving)),
  not by a transport event.
- **In-memory dedup is a bounded fast-path** keyed by **`(recipient, message_id,
  lease_epoch)`** (in-flight identity, scoped to the current epoch).
- **Seed** the fast-path from `fetch_undelivered` on claim.
- **Evict** an entry on: a durable mark (`mark_consumed_if_current_owner → Marked`),
  a terminal disposition, or an epoch transition.
- **Reset/drop** the entire fast-path on epoch loss (self-demote, reclaim) — its
  identity is epoch-scoped, so it must not survive a fence.

This keeps dedup bounded and correct without relying on process restart; durable-buffer GC
is out of scope for v1.

### 13.1 Capacity and latency budgets (sf6, c1, c2)

Frozen budgets so the fence and dedup do not silently degrade, **without weakening the
ordering or the fence**:

- **Dedup fast-path resource contract.** The in-memory fast-path is bounded by a
  configurable `max_in_flight_entries` per store (and an aggregate byte cap); on pressure
  it sheds **oldest in-flight identities** (the durable `deliveries` table remains the
  authority, so shedding a fast-path entry costs at most a redundant `fetch_undelivered`
  comparison, never correctness). Default caps frozen in `daemon-core`.
- **Poll-drain / heartbeat cadence.** The poll-drain interval and heartbeat cadence have
  frozen defaults sized to agent-turn scale (seconds), with the heartbeat strictly shorter
  than `stale_cutoff` / the lease window.
- **Fence round-trip budget.** The added `mark_consumed_if_current_owner` round-trip
  carries a **p95/p99 latency budget** (benchmarked; the transaction shape is optimized —
  e.g. single round-trip CAS-style upsert) — but the budget is a target to *optimize the
  shape toward*, **never** a license to weaken the EMIT→ACK→MARK ordering for latency.
- These budgets are single-user / pre-beta acceptance limits
  ([§7.0](#70-v1-threat-model-normative)); multi-user / hot-address scaling is revisited at
  beta.

### 13.2 On-deliver push (opt-in, harness-neutral)

Delivery via `Wait` ([§6.2](#62-request--response-frames)) is **pull**: an agent-owned blocking
waiter must be armed for a message to surface. For harnesses that cannot guarantee a continuously
re-armed waiter (e.g. a CLI agent that must re-arm at every turn boundary, so a single miss makes
the station deaf while messages queue durably), the daemon offers an **opt-in push primitive** — a
member may register an **on-deliver exec** the daemon runs when a message is durably committed for
that member.

- **Registration.** `Register` ([§6.2](#62-request--response-frames)) carries an optional
  `on_deliver: Vec<String>` — an **argv** (program + args), **not** a shell string (no shell is
  spawned; no interpolation). It is stored on the member record and surfaced in the Status
  projection as `push_registered: bool`; `on_deliver_wake_on_cc` is surfaced as
  `push_wake_on_cc` with the captured `push_cc_after_ms` lower bound. An **explicit re-provision** (`Register` with a new
  `on_deliver`) replaces the handler and resets its per-message retry state; a **generic refresh**
  that re-registers with `on_deliver = None` (e.g. a `telex wait` re-attach) **preserves** the
  existing handler, so a pull re-attach cannot silently disarm the bridge. The handler lives on
  the member record, so **removing** the member (an epoch-current takedown, or a plain `Detach`)
  drops it with the record; operator reset and Copilot `sessionEnd` instead mark the member
  **idle** and do **not** clear the stored handler, so a still-undelivered message keeps being
  re-pushed (on the backoff below) — and `push_registered` stays true — until the member is
  actually removed.
- **Fire point.** The daemon runs the argv **after** the message row and its durable
  `deliveries(message_id, recipient)` entry are committed and after in-process `wait` notification
  — i.e. strictly **off the ack critical path** and **after** durability. It fires for the
  **primary** recipient by default. If the member explicitly registered
  `on_deliver_wake_on_cc`, it also fires for live CC observer traffic to that member whose delivery
  timestamp is strictly after the registration lower bound. CC push remains notification-only:
  it does not make CC ack-required. Accepted CC notifications advance the member's CC lower bound
  only as far as the first failed or in-flight notification-only push, so accepted rows do not replay
  and older transient failures remain retryable. A per-heartbeat **bounded** sweep re-fires still-undelivered primary rows, plus failed
  notification-only CC pushes still inside the registration window, so a push missed while the exec
  target was briefly absent is retried on the next tick, and a fresh `Register` / re-bind rescans
  from its new lower bound.
- **Liveness-only — never a consume.** The exec is a **wake signal**, not a delivery or an ack. It
  **never** marks a message delivered or consumed; the durable buffer and the explicit-agent-`Ack`
  fence ([§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving)) are unchanged. If
  the exec fails, is slow, or fires twice, the message is simply re-surfaced — **at-least-once with
  duplicates is the safe direction**; silent consume-without-see remains forbidden ([§13](#13-delivery-and-seen-dedup)).
  A successful exec only proves the harness **accepted** the turn, not that the agent saw or
  acked it, so "pushed" is an **attempt record, not terminal suppression**. Re-push cadence now
  depends on the last outcome: a **failed** push (target briefly absent / bridge unreachable)
  retries on a **fast per-message backoff** (base doubling to a cap) so a transiently dead target
  recovers quickly, while an **accepted** push waits on a **long backstop** — an accepted turn is
  already queued in the live session, so its real re-delivery trigger is a **re-provision**
  (reattach / reload / a new session taking the address → the attempt map is reset and the unacked
  backlog re-delivered via `fetch_undelivered`), not the timer; the backstop only guards a silent
  in-session drop of a queued turn. While the bridge heartbeat is fresh, an unacked backlog is not
  itself a turn-guard issue: enqueue-mode turns may already be queued behind the current turn, and
  `telex inbox` is a diagnostics/recovery path rather than the normal live push receive path. After
  a small attempt ceiling the daemon surfaces a **degraded** status, and after a **hard cap**
  (`ON_DELIVER_MAX_REPUSH`, 24 total attempts on the same still-unacked message) it **suppresses**
  further re-push so a never-acked message cannot be re-pushed forever — the message stays durably
  queued/readable and is surfaced via `push_suppressed_count`; a re-provision resets the budget and
  re-delivers. A message that needs **no** disposition for the recipient (a CC notification, or a
  primary `requires_disposition:false` note) is delivered **once** and then skipped forever after an
  accepted push — informational traffic never enters the re-push pool — while a message that
  **requires** disposition stays re-pushable on the backstop until acked so disposition-required
  work is not stranded within a lifecycle. The attempt map is a
  lifecycle-scoped in-memory fast-path keyed per member — pruned to the still-undelivered set each
  sweep, reset on explicit re-provision, and reclaimed on the next `Register` after a plain
  `Detach` — never the authority.
- **Self-stop honored durably.** A deliberate `Detach` (including `station stop`) records a
  **durable detach tombstone** for `(session, address)` — written **atomically with the lease
  release** by `release_epoch_lease_for_detach` (the daemon does not issue a second, non-atomic
  tombstone write, which could race a concurrent re-attach's clear). The tombstone survives a daemon
  restart and is visible to a separate process. The `telex copilot push` helper **preflights** it
  (via its baked store selector) and, if present, refuses with the permanent exit code so the daemon
  dead-letters instead of re-pushing to a deliberately-stopped session. This closes the
  commit-to-helper-exec race (an in-flight push spawned around member removal); the steady-state stop
  is member removal itself (no live member -> no on-deliver candidate). The preflight **fails open**
  on a transient tombstone-query/backend error: it is defense-in-depth, and the primary stop is
  member removal, so a backend blip must not block all delivery — **the consequence is a weaker
  guarantee under backend faults: a push that raced member removal can still be delivered once if the
  tombstone lookup itself fails.** An explicit re-attach clears the tombstone. `station stop`
  releases membership + records the tombstone but does **not** unload the in-session push producer,
  so its response reports `push_registered` and the (harness-neutral) CLI warns, pointing at the
  harness-specific detach (e.g. `telex copilot detach`).
- **Detach-tombstone trust model.** Tombstones are keyed only by `(session_id, address)` and, on the
  no-active-member path, can be created from a caller-supplied session/address without an ownership
  proof (the member-present path proves ownership via the current lease epoch). telex treats
  `session_id` as an **identity, not a security principal**, and assumes all processes that can reach
  the daemon/backend for a store are mutually trusted to administer that store's sessions (the
  same-user local-exchange model). In a shared-backend deployment where that assumption does not
  hold, a caller who knows another session/address could suppress its pushes until an explicit
  re-attach; requiring an ownership proof for no-member tombstone creation is a possible future
  hardening.
- **Wire compatibility of `attended_push`.** `station_health` gains the `attended_push` value and a
  new structured `push_delivery` field. Updated clients parse unknown future values via a
  `#[serde(other)]` catch-all, but a **pre-change** client cannot parse `attended_push`. This
  enum expansion is not gated by a new required handshake capability, so the release invariant is
  that a pre-change status **consumer** must not be paired against a newer daemon; telex ships the
  daemon and CLI together, and this node gates the first public release, so no such pairing exists in
  practice. A future cross-version pairing would need a capability gate or a downgraded emitted value.
- **Deferred outcome + on-request drain (harness-neutral).** Beyond accepted / failed / permanent
  dead-letter, the exec may report a **deferred** outcome (a distinct exit code): the harness was
  busy and did not deliver, so it is neither accepted (not queued) nor a failure (not fast-retried).
  A deferred attempt is held for a **deferred backstop** (`HEARTBEAT_INTERVAL <= deferred <
  accepted backstop`), does not count toward the degraded threshold, and is surfaced as a per-member
  `push_deferred_count`. A `DrainDeferred { store_key, session_id }` request (admin-capped) clears
  the deferred skip for that session's on-deliver members (leaving accepted attempts untouched) and
  re-runs the sweep, which revalidates durable state via `fetch_wait_candidates` — a message
  consumed before the drain is no longer a candidate. The daemon holds **no** notion of harness
  busy/idle; it only re-runs a generic sweep on request. The Copilot mapping (busy = root-agent turn
  boundary, drained by an `agentStop` hook) lives entirely in the `telex copilot` verbs. See
  [copilot-bridge-push.md](copilot-bridge-push.md) and
  [DECISIONS.md ADR 0043](DECISIONS.md#0043--copilot-bridge-defers-non-interrupt-pushes-until-turn-stop-drained-by-an-ungated-agentstop-hook).
- **Version compatibility.** Because the daemon is persistent, a new client can meet an **older**
  daemon that predates `on_deliver`. The daemon advertises an `on_deliver_exec_v1` capability in
  its handshake, and a `--copilot-bridge` bind **verifies `push_registered` after registering**; if
  an older daemon silently ignored `on_deliver`, the bind **fails closed** (rolling back the
  bridge) rather than leaving the agent believing push is live when only pull would work.
- **Bounded.** Per-exec concurrency and timeout are capped, and the sweep is batched, so a slow or
  hung exec can never block delivery, the fence, or another member. The push timeout is set strictly
  under the exec timeout so the handler fails fast rather than being killed mid-flight.
- **Harness-neutral boundary.** The daemon knows only an **opaque argv** and the harness-neutral
  message descriptor it passes on the exec's **stdin**; it holds **no** Copilot / SDK /
  session-transport knowledge. All harness specifics — deriving a session's bridge endpoint,
  injecting the message as a turn, mapping attention to immediate/enqueue — live in the `telex
  copilot` verbs and the in-session bridge they drive, **outside** the core. See
  [copilot-bridge-push.md](copilot-bridge-push.md) and
  [DECISIONS.md ADR 0039](DECISIONS.md#0039--push-delivery-via-a-generic-on-deliver-exec--copilot-session-bridge).

## 14. Session identity and explicit membership

### 14.1 Identity and in-memory membership

The exchange owns an **in-memory** membership map keyed by **`(store_key, session_id)` →
`{addresses}`** — which addresses a session attends. The `store_key` is part of the key
because **one exchange serves multiple stores**: a `session_id` that recurs across stores must
not let one store's hook drop another store's addresses, nor let a `from`-resolution
misattribute a reply. This **reshapes #23 / PR #31**: the Copilot sessionEnd hook plumbing is
reused, but the filesystem `session_registry` (verified on
`feature/copilot-session-end-plugin`: per-session JSON files) is **dropped as the authority**.
The hook becomes a **thin mapper** (`COPILOT_AGENT_SESSION_ID → TELEX_SESSION_ID`), and Copilot
JSON parsing never becomes a core protocol dependency (it lives in the plugin layer).

**Identity = the unique, stable `session_id`.** The session's identity is exactly its ambient
`session_id` (`COPILOT_AGENT_SESSION_ID`, [§4](#4-status-surface-the-frozen-contract-shape)): unique, stable across
dismiss/exit/resume, and **never reused** for a different session. There is **no incarnation
token, no currency table, and no per-session sequence/nonce** — uniqueness of `session_id`
alone is what makes a late or duplicate operation safe, because every durable fact is keyed by
`session_id` (or by `(message_id, recipient)`) and every recovery action is idempotent.
**Provenance + tripwire (S3):** uniqueness/non-reuse is the operator's authoritative statement
about the Copilot CLI harness (same source as the `COPILOT_AGENT_SESSION_ID`/loader probes), **to
be confirmed by the id-scheme + dismiss/resume spike** ([revisit conditions](#design-assumptions-and-revisit-conditions)).
Because it is the **sole** safety fence, `daemon-core` MUST add a **reuse tripwire**: a loud
`Status`/audit warning if a `session_id` is re-presented in a pattern inconsistent with
same-session resume (e.g. after a definite end), so a violated premise is **observable**, not
silent corruption.

**Membership is EXPLICIT-ONLY and IN-MEMORY.** A session attends an address **only** because it
ran a one-off `telex attach` → `Register{store_key, session_id, address}`
([§6.2](#62-request--response-frames)), which is idempotent and establishes the in-memory
`(store_key, session_id) → {addresses}` entry. The exchange **never** rebuilds membership
implicitly from history, the durable buffer, or a hook. Consequently:

- There are **no implicit resurrection tombstones** — nothing implicit ever resurrects a removed
  address, so there is nothing to suppress. `Detach{store_key, session_id, address}` drops the
  in-memory entry; a removed address stays gone until an explicit `Register` re-adds it. (There is
  one *explicit* durable record — the **detach tombstone** written atomically with the lease release
  on a deliberate detach — but it does not resurrect anything: it marks a deliberate detach so a
  recovery re-register is refused and push delivery stops until an explicit re-attach clears it. See
  [§5](#5-membership-model-and-record-shapes) and [§13.2](#132-on-deliver-push-opt-in-harness-neutral).)
- For any `Wait`/`Send`/`Reply`/`Ack` naming a `(session_id[, address])` the exchange does not
  currently know, the op returns the typed **`NeedsAttach`** error
  ([§6.2](#62-request--response-frames)) — terminal for that op — and the agent **explicitly
  re-attaches** the addresses it wants. The exchange never guesses.

The durable layer therefore holds lease-ownership (the epoch fence,
[§11](#11-lease-epoch-fence-the-spine)), the **message/ack buffer**
(`deliveries(message_id, recipient)`, [§5.1](#51-durable-lease-row-columns-new)), and the explicit
**detach tombstones** noted above. Membership itself lives in memory; identity lives in the ambient
`session_id`.

### 14.2 The sessionEnd hook

The sessionEnd hook is **authoritative but non-destructive** and is specified in
[§9 Liveness model](#9-liveness-model): on receipt it releases the session's blocked waiters and
marks its stations IDLE; it never destroys a station, and a late/spurious hook is harmless
(unique `session_id` + non-destructive + self-healing on the next `Register`). It carries no
incarnation and needs no token-file channel.

### 14.3 Crash recovery and re-attach

When the exchange crashes and respawns it has **no in-memory membership** — the map is empty by
construction (membership is in-memory + explicit-only, never rebuilt from history). Recovery is
fully driven by the agent's next op:

1. The respawned exchange holds **only** the durable lease-ownership rows and the durable
   `deliveries` message/ack buffer.
2. The next client op for a session it does not know returns **`NeedsAttach`**.
3. The agent **explicitly re-attaches** (`Register`) the addresses it wants, re-establishing the
   in-memory membership entry. A removed address is **not** resurrected — only what the agent
   chooses to re-attach comes back.
4. Any in-flight messages were **durably buffered** before the crash and are delivered
   **at-least-once** on the next `attach` + `wait` + `ack`, deduped by `message_id`
   ([§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving)) — **no loss, no
   resurrection.**

There is no `suspect`/`verified`/`lapsed` state machine: a session is either known (in the
in-memory map) or not (→ `NeedsAttach`).

### 14.4 `wait` and re-attach on `NeedsAttach`

A blocked `telex wait` is the normal long-lived presence. If the exchange does not know the
waiting session/address — first call, or after a respawn — the `Wait` returns **`NeedsAttach`**;
the `wait` client (or the agent harness) issues a one-off `Register` for its own address and
re-issues `Wait`. Because the client always knows the address it is waiting on (it was given to
it), the re-attach is unambiguous and needs no server-side history. The reconnect/grace behavior
is described in [§3.3](#33-wait-reconnect-on-eof-grace).

### 14.5 Daemon-down and the TTL backstop

If the daemon is down, its leases lapse after the **daemon-down TTL window** and/or are fenced
by the respawned daemon's higher epoch ([§11.1](#111-epoch-lifecycle-oq1)). A session that
**ends while the daemon is down** simply finds its hook no-ops against a down daemon (recorded as
a transient on the harness side, not fatal); on respawn the agent's next op returns
`NeedsAttach` and it re-attaches. Membership is in-memory and was never persisted, so there is
**nothing to resurrect** and **no permanent zombie** — a station is recreated only by an explicit
`Register`.

**Wall-clock dependence and the fail-closed path.** The daemon-down TTL is the one predicate that
inherently depends on real elapsed wall time: the durable high-water clock cannot advance while
the daemon is down, so "has the TTL elapsed?" is only observable if the respawn wall clock has
advanced past the persisted `last_heartbeat + ttl`. If the host **slept** or the wall clock was
**stepped backward**, a respawn may not be able to *prove* the downtime. This is resolved
**fail-closed**: a lease whose TTL cannot be proved elapsed is **left owned** (never auto-lapsed
on an untrustworthy clock), and recovery is routed through the **operator reset**
([§10.2](#102-operator-reset)) — a non-destructive action that releases waiters / marks a station
idle without minting an eviction epoch. (There is no `force`-takeover and no force-nonce rotation:
those existed only to invalidate incarnation tokens, which are gone.)

### 14.6 `from`-resolution and re-attach

`from`-resolution depends on the in-memory membership map, so the design must say what happens
when a `send`/`reply` needs it for a session/address the exchange does not currently know:

- **`from`-resolution** resolves `from` against *that* session's attended addresses for *that*
  store only (never across sessions or stores): exactly one → succeed; multiple → `Ambiguous`;
  none/unknown → the recovery below.
- **send/reply for an unknown session/address** returns **`NeedsAttach`**. The agent
  **re-attaches** (a one-off `Register` for its own address — which it knows, since the agent
  always knows its own attached address), which re-establishes the membership entry, then retries
  the `send`/`reply`. There is **no implicit rebuild** from durable history.
- If resolution still finds nothing after a re-attach, the send **fails actionably**
  (`refused-unrepliable`, as ADR 0010) — **never** a silent `from = None`. This preserves the
  ratified ADR 0010 guarantee (acceptance test: register, no blocked wait, kill+respawn the
  daemon mid-turn, `telex reply` without `--from` → `NeedsAttach` → re-attach → documented
  outcome).
- **One-shot verb env contract.** `TELEX_SESSION_ID` and `store_key` are present in the env of
  every `send`/`reply`/`wait`/`ack` the loader/plugin spawns, so a verb can always name its
  session for re-attach. There is **no `TELEX_SESSION_INCARNATION`, no `(session_seq, nonce)`
  token, and no token-file** — identity is the ambient `session_id` alone, and a one-off verb
  that hits `NeedsAttach` simply re-attaches.
- **Identity-propagation contract (S2 — frozen for every re-attach-capable path).** Re-attach
  works only if every verb that can receive `NeedsAttach` can name its
  `(store_key, session_id, address)`. This is frozen for **all** paths, not just plugin-spawned
  verbs; a path that cannot name its session **fails closed actionably** (never guesses):

  | Path | How identity is carried |
  |---|---|
  | **loader/plugin-spawned** (`send`/`reply`/`wait`/`ack`) | inherited env (`TELEX_SESSION_ID`, `store_key`) + the `--address` it was given |
  | **manual CLI** | explicit `--session` / `--store` / `--address` flags (or the same env vars); absent on a `NeedsAttach` → an **actionable** "name your session to re-attach" error, not a guess |
  | **embeddable SDK (#12)** | the SDK threads the same `(store_key, session_id, address)` it attached with |

  Revisit condition: if a harness cannot propagate identity to a given verb, that verb cannot
  re-attach — a propagation-failure handling path must be added before that verb is supported.

## 15. Verbs, CLI mapping, and the single-source SKILL

### 15.1 Verb mapping

The CLI verbs `attach` / `detach` / `wait` (and `send`/`reply`/etc.) are **one-shot** against
the exchange:

| CLI verb | Behavior (against the exchange) | IPC operation |
|---|---|---|
| `attach` | one-shot: register a station, exit | `Register` |
| `detach` | one-shot: remove the station | `Detach` |
| `wait` | block on the exchange for one delivery, exit | `Wait` |

`Register` / `Detach` / `Ack` are **protocol/IPC operations**, not CLI
renames. The held-stream `SessionConnect` liveness is **not** adopted. The `telex daemon`
entrypoint (and `telex daemon stop --drain`,
`telex daemon status`) is **hidden** from normal user help — the exchange is implicit and
zero-config, like `rust-analyzer`/`gopls`.

### 15.2 Single-source SKILL

One source serves every consumer: the installed **binary is the source of truth** for agent
instructions, and the plugin skill is only a locator, so a static file can never drift into
misleading an agent (see
[DECISIONS.md ADR 0040](DECISIONS.md#0040--copilot-skill-is-binary-owned-the-plugin-skill-is-a-bootstrap)):

- **Generic skill:** root `SKILL.md` is embedded (`include_str!` in `src/commands/skill.rs`)
  and printed by `telex skill` (`--raw` for the verbatim form) — version-matched because it
  ships in the binary.
- **Copilot skill:** `copilot/COPILOT.md` is embedded and printed by `telex copilot skill`, headed by
  the binary version, the Copilot bridge protocol version, and the minimum compatible plugin
  version — the version-matched source of truth for the Copilot push workflow.
- **Plugin bootstrap:** Copilot plugin discovery reads `copilot/plugin/skills/telex/SKILL.md`, a small, stable
  **bootstrap** that says what telex is and tells the agent to load the real instructions from
  the binary (`telex copilot skill` / `telex skill`) and to use `--help` for syntax. It is
  intentionally **not** a copy of the canonical skill; a test asserts it stays a thin bootstrap
  that defers to the binary and embeds no detailed recipes (superseding the former
  byte-identical mirror).
- **Invariant:** the detailed, version-accurate behavior and compatibility policy are owned by the
  binary. `telex copilot skill` provides the explicit compatibility check; the plugin's drain
  launchers only surface that the required binary-owned command could not start and direct the
  operator to the versioned upgrade path rather than silently skipping it.

## 16. Minimal upgrade floor

The full seamless-upgrade platform (rollback / gc / UX) is the `seamless-upgrade` node
(last). A **minimal floor** lands in `daemon-core`, because a daemon-aware install can hit
the Windows binary-lock (a running `telex` process locks the binary during swap). **v1
deployment is forward-only** (a newer daemon supersedes an older one; there is no supported
rollback to a pre-epoch binary while `lease_epoch >= 1` rows exist — see the downgrade note
below):

- **Versioned install + launcher shim.** A stable `telex` shim resolves to a versioned
  binary (`telex-<version>`), so an upgrade writes a new versioned binary without
  overwriting the locked one.
- **Portable `telex daemon stop --drain`.** Quiesce + flush in-flight EMIT→ACK→MARK + hand off **by
  backend**: **Postgres** uses the live owner-directed transfer where a successor exists, else
  non-deleting release; **SQLite** always uses **non-deleting release + next-call respawn** (no
  live two-daemon overlap — the store-lock forbids it), in order
  ([§11.4](#114-ordered-handoff--owner-directed-atomic-transfer-sf3)), then exit — freeing
  the binary lock. The daemon drops its endpoint before its process exits, so an endpoint that
  no longer answers is not evidence that the predecessor is gone. Before draining, the command
  opens an exit watch on the exact instance named by the capability record whose admin
  capability authenticates the drain (pid plus process start time; on Windows a retained,
  creation-time-checked process handle). It reports completion (`"exited": true`) only when
  that process has exited — on Windows, only on that process object's `WAIT_OBJECT_0` — and
  fails visibly otherwise. `--drain-timeout-ms` (default 10,000) is one end-to-end deadline
  across connect, `Ack`, and exit. `exited` proves predecessor exit, not that every store lock
  is already free or that a successor is ready: successor store admission stays fail-closed.
- **Next-call respawn.** The next client connect-or-spawn starts the new version (**SQLite**: the
  release + next-call stale-claim floor; **Postgres** may use the live transfer; both reuse
  stale-claim + crash-recovery). Presence across the respawn for a
  mid-task agent is covered by re-attach on `NeedsAttach`
  ([§14.6](#146-from-resolution-and-re-attach)).
- **Downgrade (forward-only v1).** Once rows carry `lease_epoch >= 1`, an **old pre-epoch
  binary must not run** against the store (it would write non-epoch rows and reset the
  fence). v1 states this as a constraint, not a supported path: a true downgrade contract
  (epoch-aware old binary, or an epoch-preserving rollback) is **out of scope for
  `daemon-core`** and belongs to `seamless-upgrade`. The store schema-version
  ([§3.4](#34-per-store-isolation-and-schema-version-sf5)) gates a too-old binary closed.
- **Protocol-major bump and already-blocked waits (c4).** A protocol-major bump runs a
  **separate singleton** ([§2.1](#21-singleton-identity)); a `wait` already blocked on the
  old-major daemon is not silently migrated. On reconnect-on-EOF it re-handshakes, sees the
  new major, and connect-or-spawns the new-major daemon (re-registering there). For
  `daemon-core`, cross-major live migration of a blocked wait is **out of scope**; the
  blocked wait simply re-targets the correct singleton on its next reconnect.

## 16A. Application Client installed-current daemon selection

**Scope.** This section is the daemon-side contract that the shared Application
Client relies on for
[ADR 0053](DECISIONS.md#0053--application-client-selects-the-daemon-through-an-explicitly-trusted-installed-current-bootstrap)
and for AC-C21 in
[application-client.md](application-client.md). It governs how installed
`current` selection, selector admission, pre-`Hello` peer authentication, and
upgrade/rollback publication reach a live daemon. It preserves the singleton
and IPC contract in [§2](#2-daemon-singleton-identity-and-auto-spawn),
[§6](#6-ipc-protocol), and [§7](#7-authorization-and-the-trust-boundary),
and preserves the daemon-replacement station-intent boundary tracked by
PR #138. It does not describe or modify additional implementation milestones.

**Install authority.** An install root is a caller-supplied absolute path
that owns the versioned Telex installation. The daemon-side authority chain
covers the trusted root, the selector-coordination lock file, the `current`
selector, the selected manifest, the selected version directory, and the
selected executable. Each element MUST canonicalize without symlink or
reparse-point escape, be owned by the current OS user, and deny write,
delete, or ownership control to other principals. Owner writability remains
permitted so a same-user upgrade can administer the tree. Filesystems that
cannot represent equivalent ownership or shared/exclusive lock semantics
are unsupported and MUST fail closed. `current` is the sole trust source;
`previous` is bookkeeping for rollback and never independently acceptable.

**Selected manifest.** The selected manifest MUST bind its tag and
executable and MUST supply validated build identity, package version,
protocol major/minor, supported schema range, and required daemon
capabilities, plus an explicit bootstrap-admission version proving the
selected daemon performs child-side validation before readiness.

The sole compatibility case is a raw-absent admission key, as produced
by the published v0.2.1 updater. Eligibility does not depend on a release
number. Explicit zero, null, malformed, duplicated, or future-valued
fields MUST NOT trigger a probe. Shared admission MUST be released before taking
exclusive admission for a bounded non-serving probe of the exact held
executable with credentials and store/session environment removed. The
probe MUST report admission version 1 and exact package version (including
suffixes), build, protocol, schema and capability metadata. The selector, raw manifest bytes and file
identity, canonical target, and target file identity MUST be unchanged
before and after the probe and again under a fresh shared resolution.
The resulting completion is process-local and in-memory only; it MUST
NOT rewrite the immutable manifest or act as a selection token. The
spawned child still performs independent admission and runtime proof.
The separate bundle installer may add the `bundle` member on the second
upgrade. It must preserve all other fields, including absence of the
admission key. The next client still needs proof for the new manifest.
For a missing field, drain-only resolution requires that the caller already
be the selected executable with matching image identity and compiled metadata.
It executes no probe and reports admission zero and no completion. A child
cannot start on this evidence. Other validation requirements are unchanged.
On macOS this probe MUST start suspended in a new owned process group,
and matching-child `waitid(WEXITED|WSTOPPED|WNOHANG|WNOWAIT)` MUST show
`CLD_STOPPED` with status zero or `SIGSTOP` both before authentication and
freshly before `SIGCONT`. A no-event/running observation before `SIGCONT`
MUST refuse, not substitute for the stopped precondition. Stopped-state
evidence alone is neither executable identity nor terminal/reap proof.
The client MUST
verify the selected witness against the lowest-addressed file-backed
offset-zero RX/nonwritable regular vnode, and pin the direct child's
start time before resuming only that PID. The original deadline bounds
verification, collection and attempted cleanup; it is not an unconditional
reap guarantee. During the original active attempt, still-owned stopped
state permits the single group `SIGKILL` for ordinary refusal/expiry;
sealing that signal authority does not itself lose child generation.
Stopped state remains pending during collection/reap. Only a terminal
`CLD_EXITED`, `CLD_KILLED` or `CLD_DUMPED` non-consuming observation permits
the single consuming terminal wait. Changed generation, observation error,
trapped/continued/unsupported state or mismatched PID MUST refuse and seal
generation without later numeric signals or reap.
Before spawning, the client atomically reserves one
process-local custody slot and duplicates the SAME opened witness with
`F_DUPFD_CLOEXEC`. Unconfirmed cleanup MUST refuse and retain the exact child
and witness in that bounded, non-signaling quarantine, without retaining
selector locks, a thread, a timer, or a new cleanup service. ANY parked
child-bearing record MUST remain sealed until the CLIENT process restarts,
across all roots in that process. Later admissions MUST NOT observe, signal,
reap or release it based on a numeric PID, an old ownership flag, or matching
start-time queries: a competing same-process waiter can consume the original
and allow PID reuse between checks and a consuming wait. There is NO
opportunistic parked-child reap. During the ORIGINAL ACTIVE attempt, a
confirmed terminal reap followed by independent process-group absence
releases the slot; once parked, even an apparently exited or already reaped
child retains the slot and witness until CLIENT restart.
Already-admitted manifests and cached same-key completion
do not enter this gate. Quarantine is not successful cleanup or native proof.
On macOS the final anchored group `SIGKILL` may return `EPERM` when only
the zombie leader remains. Retain that failed attempt in custody, seal
signal authority, and proceed to the exact terminal reap. Neither `EPERM`
nor a successful signal or leader reap establishes cleanup: afterward the
supported POSIX `kill(-PGID, 0)` binding MUST independently return
`-1/ESRCH` before releasing custody and its executable witness. Zero means
presence; denied or unknown observations refuse. Read-only presence checks
may continue only within the original deadline, with no later nonzero
signal or consuming wait. Unconfirmed cleanup retains the quarantine.
Failure diagnostics remain bounded; successful probes do not emit routine
library stderr. This follows the existing credential-command cleanup
contract, without changing Linux or Windows probe behavior.
Unsupported or indeterminate
launch/identity/ownership refuses without an unsuspended fallback.
This is the weaker mapped-vnode guarantee below: path replacement is
detected, not prevented, and Linux exec-link equivalence is not claimed.
Still-ineligible manifests or failed probes remain refused on every
platform. An admission-aware updater may install/reselect into a NEW
immutable manifest as explicit remediation; it MUST NOT rewrite an old
manifest and does not substitute for compatibility of the eligible shape.

These fields are compatibility and selection metadata. They
do not provide an executable-content digest or hash, an executable-content
migration or missing-digest rule, a signature, publisher or package
provenance, protection from malicious same-user administration, or
intra-user isolation. Any bundle-integrity SHA-256 published next to
`application-client.md` is design-source publication evidence, not
bootstrap trust.

**Selection token.** The parent constructs one immutable selection token
containing the selected tag, manifest identity and load-bearing fields,
canonical executable path, and platform file identity, and hands it to the
spawned daemon as a nonsecret witness of one resolution attempt. The token
is not a bearer secret and is not part of the public IPC surface. Its only
purpose is to let the child verify that it is the intended process before
publishing endpoint, capability, or readiness.

**Selector lock: OS behavior.** Selector movement is serialized by one
persistent OS-backed coordination lock beneath the trusted install root.
Unix uses a local-filesystem advisory shared/exclusive lock with
process-crash release. Windows uses the equivalent owner-restricted
`LockFileEx` range lock. The lock file MUST NOT be replaced or deleted as
part of selection. This is a coordination primitive, not a shell sidecar,
service, or second runtime actor. A `run_dir`- or `config_root`-scoped
lock is not a substitute; the selector lock lives beneath the trusted
install root itself.

**Lock lifetimes.**

- **Parent (`InstalledCurrent` connect-or-spawn).** Acquire the shared
  admission lease before reading `current`. Hold it through canonical
  resolution and validation of the root, selector, manifest, version
  directory, and executable; through reuse of a prestarted matching
  daemon or through spawn; through the client-verifies-server pre-`Hello`
  identity check ([§7.2](#72-os-level-trust-boundary-mr5)); and through
  a successful `HelloAck` ([§6.1](#61-version-handshake--capability-negotiation-hello--helloack-sf2)).
  Release only after `HelloAck` completes or the attempt fails.
- **Child (spawned daemon).** Before binding the serving endpoint,
  writing `daemon-<H>.cap`, or emitting readiness, independently acquire
  a shared admission lease. Verify a fresh `InstalledCurrent` resolution
  against the captured selection token and validate the child's own
  process image. On Windows, the parent holds the exact selected
  executable witness with replacement/deletion denied across
  `CreateProcessW`, restricts inheritance to that handle, and the child
  validates and retains the inherited handle through admission and
  readiness. The child atomically records the handle-derived file
  identity and admission version with capability instance, singleton
  scope, PID, and start time. Reopening `current_exe` is supplementary,
  never the authoritative startup identity. Hold the shared lease
  through endpoint, capability, and readiness publication, then release.
  If either process dies, the remaining or next admission still
  prevents stale-child publication.
- **Upgrade and rollback (exclusive).** Acquire the exclusive lease
  before resolving the old selection. Hold it across candidate
  validation, authenticated matching-daemon drain, predecessor exit,
  atomic `previous`/`current` switch, and selector publication. The
  drain operates inside that exclusive lease and MUST NOT reacquire the
  shared lease.
- **Install garbage collection (exclusive).** Acquire the same exclusive
  lease before reading `current` and `previous`, and hold it through the
  protected-version snapshot and every deletion.

**Lock order.** Selector admission MUST precede the daemon singleton or
spawn admission described in [§2.2](#22-auto-spawn-connect-or-spawn-and-the-spawn-lock).
The daemon MUST NOT acquire the selector lock while serving a drain
request.

**Readiness boundary.** For an `InstalledCurrent`-selected daemon,
readiness ([§2.3](#23-readiness-ack)) additionally requires that the
child holds a shared selector admission lease, has revalidated the
selection token against a fresh installed-current resolution, and has
proved its own process image matches. A missing, replaced, foreign, or
unverifiable image exits without serving and MUST NOT bind the endpoint
or write `daemon-<H>.cap`.

**Pre-`Hello` peer authentication.** The client-verifies-server check
described in [§7.2](#72-os-level-trust-boundary-mr5) is extended for
`InstalledCurrent` connect-or-spawn: before sending `Hello`, `store_key`,
`session_id`, or any data-bearing frame, the client MUST verify that the
connected server's canonical process-image path and platform file
identity match the frozen selection token and that reuse-safe
PID/start-time, UID or SID, and OS peer credentials are consistent with
the same-user, same-selection target. Linux uses open process-image
descriptor plus device/inode identity. Windows captures canonical final
path from the named-pipe server process and compares the capability
record's admission-backed startup identity to the frozen witness
identity. The record is owner-private and atomically binds identity to
the actual server PID, start time, instance, and singleton scope.
macOS compares the kernel-reported mapped vnode of the peer's
lowest-addressed file-backed image-header mapping to a held selection
witness, bracketing the read with process start time as specified below.
This detects replacement after path-based execution; it does not provide
Linux exec-link identity or descriptor execution.
Reopening the path is not file-identity proof. Missing or mismatched
runtime evidence is a foreign daemon; the client refuses it before
metadata leaves the client.

**`HelloAck` build/protocol/capability proof.** `HelloAck`
([§6.1](#61-version-handshake--capability-negotiation-hello--helloack-sf2))
is the final authoritative check that the peer serves the selected
build, protocol, authentication-policy version, and required security
and Application Client capabilities. The handshake is bounded so a
peer cannot retain shared selector admission indefinitely. The daemon
MUST project the manifest-declared build
identity, protocol major/minor, and required capabilities through
`HelloAck` so an image that matches path and file identity but exposes
an unexpected build or capability set fails closed. `admin_cap` and
per-session capability policy remain unchanged.

**Upgrade and rollback flow.** Upgrade installs and validates a
candidate under the exclusive selector lease. Managed Watcher preflight
and stop require shared admission for sender reconciliation and detach.
After this phase the writer must reacquire exclusive admission and revalidate
the complete predecessor token, candidate identity, manifest and stopped
registry before continuing. It then authenticates and
drains the currently selected daemon
([§16](#16-minimal-upgrade-floor)), waits for predecessor exit, revalidates
the candidate selection against the same tag/manifest/build/executable
identity checks, atomically moves `current`, and publishes the new
selection before releasing. Rollback follows the same rule and only then
makes the prior `previous` acceptable. A skipped drain or a selector
mutation outside the coordinated writer path never authorizes a stale or
foreign daemon: the next `InstalledCurrent` connect-or-spawn rejects a
mismatched prestarted peer, and `--skip-drain` remains a CLI break-glass
action rather than supported installed-current evidence. Neither
accepting `current` plus `previous` nor cleaning up a stale spawn after
readiness publication is permitted.

After selector publication, upgrade or rollback releases exclusive
admission before station-intent reconciliation starts. That successor
MUST use the admitted InstalledCurrent spawn path, including child
shared admission and Windows launch-witness capability evidence; the
legacy current-process spawn path is not valid successor evidence.

**Current-only trust.** Only `current` authorizes a running daemon.
`previous` exists solely to support validated rollback and MUST NOT be
substituted when `current` is missing, unstable, or fails validation.
Bounded selector-movement retries are observed only for `current`;
exhaustion fails closed as an unstable-selection outcome and does not
fall back to `previous`.

**Exact target for development and tests.** The Application Client
subordinate pinned-target policy (Rust `ApplicationDaemonBootstrap::
ExactExecutable`) shares the canonical process-image and
untrusted-writability checks and reuses the same daemon endpoint and
IPC. On Windows, its spawned child narrowly inherits the exact held
launch witness and publishes the handle-derived startup identity. A
token-absent manual peer or stale mapped image without matching evidence
is not reusable by a fresh exact policy. ExactExecutable has no
installed-manifest authority, does not follow upgrade or rollback, and
is not a supported production seam. The root Telex CLI MAY
use the same installed-current resolver where an `InstalledCurrent`
policy is in force.

**Bounded failures.** Lock acquisition, token validation, resolution
retries, and selector-movement observation are bounded. Exhaustion, an
unsupported filesystem, an incompatible manifest, a missing executable,
a mismatching platform file identity, or a foreign peer projects a
typed fail-closed outcome. Durable public evidence does not expose raw
authority paths.

**Platform evidence (Windows, Linux and macOS).** The mechanism MUST have
native process tests on each supported platform covering already-running matching
daemons, current-version spawn, upgrade, rollback, selector movement at
each resolution and spawn admission boundary, stale prestarted images,
selector-client death during spawn, PID reuse,
symlink/reparse escape, untrusted writability, incompatible manifest or
build metadata, platform file identity mismatch, and daemon-side
readiness refusal before endpoint, capability, or readiness
publication. SQLite and Postgres use the same daemon selection and
peer-authentication contract; backend concurrency and epoch behavior
remain owned by [§11](#11-lease-epoch-fence-the-spine) and
[§13](#13-delivery-and-seen-dedup). The existing daemon membership,
epoch, and push contracts, and the daemon-replacement station-intent
boundary tracked by PR #138, remain unchanged.
Native macOS evidence additionally requires mapped-vnode replacement and
unlink coverage and a public `InstalledCurrent` consumer's real send-only
sender readiness. An attach acknowledgment alone is insufficient:
registration and sender readiness must hold with no receive readiness,
attended-but-deaf state, pending inbound consumption, or inbound actionable
work. Record the exact source, architecture and OS; one host does not
establish Intel/ARM64, other OS versions, or backend parity not executed.

**Running-image identity on macOS.** macOS has no `/proc/<pid>/exe` and
cannot execute an open descriptor, so it binds the selection to the
running peer differently from Linux while keeping the same `(device,
inode)` evidence and the same refusals:

- The selected executable is opened without following a final symlink
  and its `(device, inode)` must equal the frozen selection. The open
  descriptor is held through `HelloAck`; it does not block replacement,
  it keeps the selected inode allocated so the compared number cannot be
  reissued to another file.
- The daemon is spawned by its canonical path. Replacement between
  selection and exec is therefore not prevented; it is detected, because
  the peer that then answers is running a different file.
- The connected peer's PID comes from the socket (`LOCAL_PEERPID`) and
  its UID from `getpeereid`. Its image identity is read from the kernel
  with `proc_pidinfo(PROC_PIDREGIONPATHINFO)`: the vnode behind the
  peer's lowest-addressed file-backed mapping, which must be a regular
  file mapped from offset zero, readable and executable and not
  writable, i.e. the Mach-O header mapping the kernel creates at exec.
  That `(device, inode)` must equal the selection. It is a property of
  the mapped vnode, so renaming, replacing, or unlinking the path the
  image was started from does not change it. `proc_pidpath` and any
  reopened pathname are never the identity.
- The read names the peer by PID, so it is bracketed by the peer's
  process start time and the same start time is carried into the
  capability-record PID/start-time pin. A PID recycled during
  verification is refused.
- The spawned daemon reads its own image identity the same way before
  publishing endpoint, capability, or readiness, so its startup evidence
  is the mapped image rather than a pathname lookup.

The canonical process-image path, UID, PID/start-time, admission-backed
capability evidence, and `HelloAck` build, version, protocol, and
capability checks are unchanged and all still required. The read needs
no privilege, entitlement, or helper for a same-user peer. It fails
closed as a typed unsupported result, surfaced to bootstrap callers as
a foreign peer, when the kernel will not report the peer's regions
(another user's process, an exited process), when the first file-backed
mapping is not an image header, or when no file-backed mapping is found
within a bounded walk. Unix platforms other than Linux and macOS have no
such primitive wired and refuse bootstrap before selection or spawn with
`running peer executable file identity` unsupported.

This is file identity, with the limits already stated for the contract:
it is not an executable-content digest or signature, and it does not
isolate against code already running as the same user, which could
construct an address space whose lowest file-backed mapping is the
selected file. The in-memory completion of a manifest written by the
v0.2.1 updater without the admission field must satisfy the bounded exact
version-probe contract above, including a witnessed executing image;
refusal of this reachable installation shape is not supported compatibility.

Supported packaging must produce the required offset-zero executable
header mapping. A nonzero-offset slice or another layout whose first
file-backed mapping fails that predicate is unsupported, rather than a
reason to skip to a later mapping or trust a path. This guarantee does not
approve a new distribution format, code-signing policy or release.

**Platform evidence (macOS).** The `InstalledCurrent` and
`ExactExecutable` process tests MUST run natively on macOS for both selection
modes, covering matching prestarted reuse, current-version spawn,
crash/restart and reconnect, upgrade and rollback, selector movement,
stale prestarted images, replaced exact targets, foreign binders, PID
reuse evidence, symlink escape, untrusted writability, incompatible
manifest or build metadata, and daemon-side readiness refusal. Native gating
must also exercise missing-admission compatibility completion and
immutable-manifest preservation.
Evidence from one host and architecture is evidence for that host and
architecture only.

## 17. Gating tests + per-backend conformance matrix (daemon-core acceptance)

The executable gating tests below are **frozen as `daemon-core` acceptance**, each with the
**observable assertions** (OQ7 — the assertions are part of the frozen contract; rendering
is not). Because the fence's whole point is **cross-backend single-writer correctness**,
each is annotated with its **per-backend** requirement; "N/A" is justified inline. The
isolation precondition for all Postgres concurrency tests is **READ COMMITTED autocommit**
(ADR 0013). The single clock domain is the backend/db-server clock
([§11.5](#115-postgres-cross-machine-reclaim-in-epochs-not-timing)). This matrix is the
**standing-design** acceptance; the one-time **legacy-holder cutover** is a migration concern whose
acceptance test is specified separately in [DECISIONS.md](DECISIONS.md) ADR 0024 and is **not**
counted in this matrix.

| # | Test | SQLite | Postgres | Key assertion |
|---|---|---|---|---|
| 1 | **Concurrent first-use** (thundering-herd auto-spawn) | required (multi-process) | required | exactly one daemon bound; losers connect; no duplicate/orphan |
| 2 | **OS-singleton refuses a second instance + single-writer-per-store** (mr5, M4) | required | required | a second exchange process for the same singleton key is refused by the exclusivity primitive (Unix flock/fcntl + AF_UNIX bind / Windows named-mutex + named-pipe first-instance); **and** two **distinct config roots** pointing at the **same physical store** (same physical SQLite file reached via different `--db`/`TELEX_DB` paths **and** resolving **different `run_dir`s** — `TELEX_RUN_DIR`/`--run-dir`) — the second daemon **fails closed for that store** via the canonical-store-scoped advisory lock, whose target is **config-root-invariant** (keyed solely by file-id, **not** under `run_dir`), so exactly one exchange writes a store **even across config roots and run_dirs** (**SQLite**: the canonical-store lock; on **Postgres** per-host exchanges legitimately coexist and the **lease-epoch** arbitrates — no store-lock refusal, see test 6); a **SQLite-concurrent probe** (hold the store lock + open the db + `BEGIN IMMEDIATE` write + checkpoint) proves a second alias-path daemon **fails closed without deadlock** and that the dedicated store lock does **not** collide with SQLite's own file locks; a **per-user-invariance subcase** — same OS user (same SID), two **login sessions** (Windows) and/or two **network namespaces** sharing one store (Linux), distinct config roots/run_dirs, one physical SQLite file — proves **exactly one** daemon serves the store and the others **fail closed**, and that any lock mechanism whose OS namespace is **narrower than the frozen per-user invariant** (per-session, per-net-ns, world-squat-able) is **non-conforming** and must fail closed; a **different-OS-user squat negative** — a *second* OS principal (user B) **pre-creates** the store-lock name/object before user A's daemon starts — proves A's store lock lives in an **owner/SID-private directory B cannot pre-create in** (so B can neither occupy nor deny A's lock target), and that any **world-creatable** namespace (bare `Global\`, abstract `AF_UNIX`) is **rejected as non-conforming** with an actionable error rather than used (this is the subcase that exercises a **different principal**, which the same-SID subcase does not) ([§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving)) |
| 3 | **Crash-during-`wait` → `NeedsAttach` → re-attach** | required | required | `wait` against an unknown session/address returns typed **`NeedsAttach`** (no spurious exit 3); after an explicit `Register` + re-`Wait`, the waiter blocks normally; **a previously `Detach`ed address is NOT resurrected** — only addresses the agent explicitly re-attaches come back |
| 4 | **Daemon restart: no loss, no resurrection** | required | required | messages durably buffered before the crash are delivered **at-least-once** on the next `attach` + `wait` + `ack` (no loss); the respawned exchange has **no in-memory membership** and rebuilds nothing from history; a removed address stays gone (no tombstone, no implicit rebuild); a **consumed** `(message_id, recipient)` is **not redelivered** after restart (the **retained** consumed row keeps it out of `fetch_undelivered` — consumed rows are not pruned in v1, so there is no resurrection-by-compaction) |
| 5 | **Explicit-ack at-least-once + idempotent dedup + multi-recipient fan-out** (mr1, M1) — crash-after-PRINT/before-ACK, crash-after-ACK/before-MARK, concurrent-second-waiter rejected (no duplicate handoff before ACK), ack-after-station-idle, ack-replay, **one `message_id` fanned out to >=2 recipient addresses (to/cc/watcher) the session attends** | required | required | every message reaches a waiter **>=1** time (never 0); at most one live waiter is accepted per station so a rapid re-arm before ack cannot create sibling deliveries of the same `(message_id, recipient)`; the stdout flush is **transport only** (never the consumed mark); the durable MARK fires only on the explicit agent `Ack`; the `Ack` carries the **delivered `address`** and marks **only** `(message_id, recipient = address)` — the **same `message_id`** acked for recipient `A` does **not** consume `(message_id, B)`, and an ack naming an address the session does not attend is **rejected**; the `(message_id, recipient)` consumed mark is **idempotent** (duplicate/late/replayed/post-idle acks converge, never double-consume); an `Ack` for an **attended** address with **no delivery row** returns **`AckNoOp`** and inserts no consumed row (the message stays deliverable + markable afterward); consumers dedupe by `message_id` |
| 6 | **Multi-writer Postgres delivery-ownership (epoch)** (mr3) | N/A (single-writer by the OS-singleton **+ the canonical-store lock**, [§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving)) — assert single-writer holds | **required** (cross-process/cross-machine, fault injection) | higher `lease_epoch` wins; the demoted owner **stops delivering** on its 0-row heartbeat / `NotOwner` mark; **no double-delivery**; no flip-flop |
| 7 | **Delivery fence ownership-rotation race** (mr1, R3-5) — rotation between the mark's ownership-check and the mark, successor-marks-then-predecessor-marks | required | required | the atomic lease-row-locked mark returns **`NotOwner`** on a between-check-and-mark rotation (precedence over `AlreadyConsumed`, **even when already consumed by the successor**) → the superseded owner self-demotes and stops after one; no systematic stale re-delivery |
| 8 | **Non-destructive reaping: sessionEnd hook** | required | required | an authoritative `sessionEnd` hook `(store_key, session_id, admin_cap)` **releases that session's blocked waiters + marks its stations IDLE**; it **never destroys a station**; a **late/spurious/duplicate hook** (unique `session_id`) costs at most one waiter re-arm, never data loss; the station + durable buffer survive and **wake on the next message** |
| 9 | **Non-destructive reaping: loader-pid death** (mr3) — pid + start-time guard | required | required | death of the watched **loader pid** (negative-only signal) releases that session's waiters + marks idle; **loader-alive is never treated as positive presence**; a **pid-reuse** (same pid, different start-time) does **not** count as the loader still alive; the station is not destroyed |
| 10 | **idle-TTL >= 1 day: non-destructive max-blocked-wait (both observable cases)** (S1) | required | required | a session idling past the TTL with a **surviving loader and no sessionEnd hook** has its blocked waiter released as a **`PresenceEnded` (exit 5)** — and because a **live-idle** waiter and an **unhooked-dead** waiter are **observationally identical**, the test asserts the **non-destructive outcome holds for both**: membership + durable buffer **persist**, the `wait` loop **re-arms** on `PresenceEnded`, a new message **wakes** the station, and **no message is lost**; the TTL **never destroys a station** and is **not** a cap on legitimate idle |
| 11 | **Operator reset** (replaces force-takeover) | required | required | the operator `Reset` action releases a session's waiters / marks a station idle **non-destructively**; it mints **no eviction epoch** and rotates **no force-nonce**; membership/buffer are untouched except the released waiters |
| 12 | **Epoch monotonicity across release/cleanup/re-claim** (mr2) | required | required | after `ReleaseOwnership` at epoch E and a cleanup pass, the next claim is **E+1 (never 1)**; no row deletion of an epoch-bearing address |
| 13 | **Ordered-handoff crash matrix + successor-readiness** (sf3, M4) — kill after prepare / quiesce / flush / transfer, on **both** P and S | **required** (release + next-call respawn floor — no live two-daemon overlap) | **required** (live transfer) | bounded idempotent recovery; no loss; no duplicate beyond at-least-once; no ownerless hijack window; **S-crash-before-transfer aborts the handoff (P keeps ownership), S-crash-after-transfer recovers via stale-claim**; the transfer writes ownership/fence columns only (no session/attendance column exists to refresh). **Backend split:** the **live** ordered transfer (successor opens the backend while predecessor serves) is **Postgres** (multi-writer); on **SQLite** the per-store lock forbids a live two-daemon overlap, so the upgrade path is **release + next-call respawn** ([§11.4](#114-ordered-handoff--owner-directed-atomic-transfer-sf3)) and the matrix covers that floor |
| 14 | **OS trust boundary negatives** (mr5, R3-7) | required (Unix 0700 socket / symlink) | required | a second OS principal cannot `Hello`/`Register`/`Wait`; symlinked cap/lock rejected; **a pre-bound hostile server is rejected client-side BEFORE any metadata disclosure** (before `Hello`/`store_key`, via `GetNamedPipeServerProcessId`/connected-`SO_PEERCRED`); a **PID-reuse race** does not authenticate the wrong process; **`admin_cap` never appears** in `Status`/`Error`/logs/traces; non-owner-private `run_dir`/**canonical-store lock dir** rejected at startup (`config_root` is identity-only and not a secret-bearing failpoint unless that role changes); a `run_dir` **or canonical-store lock dir** whose **effective** owner-only permission cannot be represented/verified (ACL/DACL inconclusive, or a non-local/roaming/non-advisory-lock-honoring FS) **fails closed** with an **actionable** error that **names the configured override** (e.g. `TELEX_RUN_DIR`), not an opaque failure ([§7.4](#74-path-resolution-and-the-portability-of-fail-closed-startup-deferred-to-daemon-core)) |
| 15 | **IPC version/capability compatibility** (sf2) — N/N-1 and N+1/N | required | required | security-sensitive `required_capabilities` mismatch fails closed (`Incompatible`/`Unauthorized`); attach/wait-reconnect/Drain/Detach/Ack/Status behave per the **`daemon-core`-owned IPC compatibility table** ([§6.1](#61-version-handshake--capability-negotiation-hello--helloack-sf2)); the **`NeedsAttach` error frame, the `Ack{store_key, session_id, address, message_id}` frame, and the typed `Ack` `DeliveryOutcome` result (`Marked`/`AlreadyConsumed`/`AckNoOp`/`NotOwner`)** are part of that versioned surface — N/N-1 cases assert an N-1 client/daemon either negotiates each or **fails closed**, never silently degrades |
| 16 | **N / N+1 protocol-major parallel** (mr8) | required | required | two protocol-major-parallel daemons under one config root each authenticate against their own `daemon-<H>.cap`; neither clobbers the other |
| 17 | **Durable BackendClock + daemon-down TTL fail-closed** (R4-6, R5-Sb) | required (SQLite high-water) | required (PG server clock) | persisted `last_heartbeat` stamped before a restart compares correctly against the respawned daemon's clock; the SQLite high-water never moves backward across restart/suspend/skew; a **slept / backward-wall-clock restart whose real downtime exceeds the TTL** does **not** fail open (no auto-lapse of a live address on an untrustworthy clock); recovery of a wedged lease is via the non-destructive **operator reset** ([§10.2](#102-operator-reset)) — no eviction epoch, no permanent zombie |
| 18 | **Cross-store isolation + from-Ambiguity** (M6) | required | required | the **same `session_id` registered in store A and store B**: a `SessionEndHook` / reap for store A releases **only A's** waiters and leaves B's station intact (the `(store_key, session_id)` keying, [§14.1](#141-identity-and-in-memory-membership)); a `from`-resolution that finds **multiple** attended addresses returns **`Ambiguous`** (never an arbitrary pick), and one that finds **none/unknown** returns **`NeedsAttach`** (never a silent `from = None`, [§14.6](#146-from-resolution-and-re-attach)) — fixtures MUST exercise multi-store and multi-address, not single-store/single-address; and a `session_id` re-presented inconsistently with same-session resume raises the **reuse tripwire** `Status`/audit warning (S3, [§14.1](#141-identity-and-in-memory-membership)), never silently proceeding |
| 19 | **Delivery-fence latency + dedup-retention budget** (sf6, R3-Sf, S5) | required (benchmark) | required (benchmark) | **falsifiable shape**: workload = N concurrent single-deliveries; metric = per-delivery `EMIT→PRINT→ACK→MARK` fence latency measured at the agent-ack boundary (p95/p99) + the durable `deliveries(message_id, recipient)` dedup-buffer size; the gate **fails** if the measured p95/p99 exceeds, or the buffer/`max_in_flight_entries` exceed, the values in the `daemon-core` **delivery-budget spec** (a committed artifact / tracked `daemon-core` issue the gate runner reads; numeric thresholds are `daemon-core`-owned, the artifact + this gate are not). Unacked retained until ack/terminal; **acked rows retained as the durable consumed authority (NOT pruned in v1; bulk GC is the deferred #24)**; the fence is **never weakened** (dropping the agent ack or the lock) to meet a budget |

Tests 1–7 cover the delivery/identity core; 8–11 the non-destructive reaping + idle-TTL +
operator-reset model; 12–17 the epoch lifecycle, handoff, OS-trust, IPC-version, protocol-major,
and clock axes; 18–19 cross-store isolation / from-Ambiguity and the delivery latency +
dedup-retention budget. `fencing-proof` owns 5/6/7/12/13 on Postgres; `postgres-parity` owns the
cross-machine axis of 6. Test 5 additionally asserts the **mark/transfer lease-row-lock
serialization is deadlock-free on both backends** (the SQLite db-wide `BEGIN IMMEDIATE` tx is
short and never nested under the per-address section).


## Out of scope for v1 (deferred)

The following are explicitly deferred so they are not silently dropped:

- **Full non-binary station status policy** (attended/idle/free) — the minimal idle/attended
  signal (release-waiters + mark-idle on a definite reaping signal) is in scope; the full state
  machine and any richer idle policy are deferred and **never drive teardown**.
- **fd-over-IPC pid-reuse-immune backstop** — awkward with a singleton daemon; the lighter
  pid+start-time guard is in scope; the fd path is deferred.
- **Daemon subsuming directory/occupancy reads** (`address list`) — v1 reads the backend lease
  table; the daemon does not own directory reads yet.
- **`per_session_cap` / multi-tier capability** — fields reserved now; tiers deferred (same-trust
  user-private threat model in v1).
- **Durable-buffer GC** (`mark_delivered` cap, registry GC) — the durable `deliveries` buffer is
  retained, not pruned, in v1; bulk GC is deferred.
- **Embeddable SDK client** — a separate solve that reuses this stabilized Layer-1 IPC.
- **Startup path-resolution + portability policy** (ADR 0022 / ADR 0025,
  [§7.4](#74-path-resolution-and-the-portability-of-fail-closed-startup-deferred-to-daemon-core)) —
  the `run_dir` resolution algorithm, config-root role taxonomy, the cannot-enforce-owner-only
  handling, and the single-tenant opt-out are deferred to `daemon-core`; the runtime owner-only
  **requirement** + **fail-closed** behavior are frozen.
- **Status rendering / format / verbosity** ([§4](#4-status-surface-the-frozen-contract-shape)) —
  the field **set + meaning** + the gating tests' observable assertions are frozen; how `Status`
  is *rendered* (format, verbosity, human vs JSON) is `daemon-core`'s.
- **Dismiss/resume + id-scheme spike (binding pre-implementation action).** Owner: `daemon-core`.
  Trigger: **before implementing `sessionEnd` dismiss behavior**. Action: run the dismiss/resume +
  `session_id` id-scheme spike; if dismiss does **not** fire `sessionEnd`, set the **idle-TTL as
  the primary dismiss bound** and tune its window ([§9](#9-liveness-model) caveat / revisit
  condition). Also confirms the `session_id`-uniqueness assumption
  ([§14.1](#141-identity-and-in-memory-membership)).

## Design assumptions and revisit conditions

The standing design rests on the assumptions below; each names the condition under which the
corresponding decision should be revisited.

- **`session_id` is unique and stable per session.** If `session_id` is ever reused across two
  distinct sessions (the ambient identity stops being unique/stable), an incarnation/currency
  fence returns, because uniqueness of `session_id` is the sole thing that makes late/duplicate
  ops and non-destructive recovery safe.
- **The single-host backend is self-serializing under one OS-singleton.** If a multi-writer or
  otherwise non-self-serializing single-host backend appears (something the OS-singleton cannot
  make a single writer), **or a zero-downtime hot daemon handoff is introduced** (a brief
  intentional two-daemon overlap), revisit the **single-host writer stack (OS-singleton +
  canonical-store lock)** for the single-host path (the lease-epoch fence already covers
  multi-writer Postgres, and would extend to the hot-handoff overlap).
- **SQLite store-scoped locking and a reliable canonical store identity are available.** If the
  SQLite single-host backend cannot enforce store-scoped locking or compute a reliable canonical
  store identity (a weak/network FS where advisory locks are inconclusive —
  [§7.4](#74-path-resolution-and-the-portability-of-fail-closed-startup-deferred-to-daemon-core)
  flags the family — or unresolvable path aliasing across symlink/case/short-name/UNC), the
  per-store single-writer guarantee
  ([§11.3](#113-server-side-delivery-fence-mr1--at-least-once-preserving)) cannot hold; the daemon
  **fails closed for that store**, and a portable store-identity/locking primitive must be found
  before that deployment is supported.
- **The harness can propagate identity to re-attach-capable verbs.** If a harness cannot propagate
  identity (`store_key`/`session_id`/`address`) to a re-attach-capable verb
  ([§14.6](#146-from-resolution-and-re-attach)), that verb cannot re-attach on `NeedsAttach`; a
  propagation-failure handling path must be added before that verb is supported.
- **Same-session membership mutations arrive in receipt order.** On evidence that same-session
  membership mutations can reorder over IPC (a later `Register`/`Detach` landing before an earlier
  one), add a **server-side, never-client-threaded monotonic membership op-seq** to order them; v1
  relies on the exchange applying membership ops in receipt order.
- **The `sessionEnd` hook fires on dismiss.** If the hook turns out NOT to fire on dismiss (to be
  spiked), the **idle-TTL becomes the primary dismiss bound** rather than the backstop, and its
  window is retuned accordingly.
- **The `sessionEnd` hook cannot be given a per-life token.** If a Copilot plugin API appears that
  lets the plugin pre-populate the hook's env from a value captured at `attach`, a **per-session
  cap** becomes the v1 path and
  [§7.1](#71-scoped-capability-model-v1-one-instance-admin-token) should re-tighten (not loosen).
- **`wait` can observe socket-EOF for reconnect.** If the `wait` re-attach-on-`NeedsAttach` path
  ([§14.4](#144-wait-and-re-attach-on-needsattach)) cannot be implemented because the chosen IPC
  transport masks socket-EOF, a positive-presence heartbeat from `wait` is forced.
- **The single-source SKILL mechanism is expressible without code changes.** If it
  ([§15.2](#152-single-source-skill)) hits a
  harness constraint (manifest cannot point outside the plugin dir **and** `exec` is rejected), a
  code-touching deviation is forced.

## 18. Station intents and daemon-owned reconciliation (issue #106, ADR 0052)

A **station intent** is a host-local, owner-private, versioned record of the *desired* push
registration for one `(store_key, session_id, address)` binding. It is not membership and not
attendance: in-memory `MemberRecord` (sec. 5) plus the backend epoch lease (sec. 11) remain the only
authority for who attends an address and who may deliver to it. An intent only says "if a compatible
daemon is running **and** this producer proves it is alive, restore this exact push handler."

### 18.1 Storage and scope

`<run_dir>/intents/<singleton_hash>/<sha256(store_key | 0x1f | session_id | 0x1f | address)[..32]>.intent.json`

- `run_dir` is the directory ADR 0025 designates as authority-bearing — the only one with a real
  fail-closed owner-private check on both platforms.
- `singleton_hash` hashes user identity, canonicalized config root, and protocol major, so scopes
  are isolated per config root and namespaced per protocol major.
- Filenames are hashed, so address and store strings never reach a filesystem path.
- Bounds: 512 intents per scope (a write-time rule), 16 KiB per manifest (enforced on the open
  handle). A scope may legitimately hold *more* than the cap; that is reported as `over_cap` and is
  never a reason to delete anything. Deletion happens in exactly three places, all conditional and
  lock-held: GC (sec. 18.2.2), the attach rollback, and an explicit withdrawal of an unfinalized
  `pending` record (sec. 18.2.3).
- Each intent also has a persistent `<hashed-id>.intent.json.lock` file in the same owner-private
  scope. Writers use an exclusive OS advisory lock (`flock` on supported Unix local filesystems;
  `LockFileEx` on fixed local Windows volumes). The file is never deleted, renamed, replaced, aged
  out, or stolen. An unprovable owner/privacy/local-filesystem/lock condition fails closed; a live
  hung holder yields bounded degradation. Kernel process-death cleanup releases a held lock.
  Acquisition shares one monotonic 480ms budget (the existing 24 retries at 20ms), with at most
  25 attempts. Filesystem-call time and sleep overshoot consume that same budget; sleeps are
  capped by its remainder. No attempt starts, and no acquired guard is granted to a writer, once
  the budget is spent. A synchronous filesystem call or a descheduled thread cannot be preempted:
  after control returns, a late successful guard is released and acquisition fails closed.
- A bounded scan reports `discovery_truncated`; an incomplete GC also degrades the enclosing pass.
  In either case `observed_count` and `over_cap` are lower bounds only, and automatic discovery and
  GC have only conditional eventual coverage. They make no stable-tail fairness, complete-GC, or
  exact capacity-recovery claim. Exact counts or reclaim claims require the offline recovery command:
  after stopping the daemon and every other intent writer, `telex daemon recover-intents` completes
  an enumeration on supported local storage before reporting an exact inventory; `--gc` performs that
  scan before reclamation and scans again before reporting the remaining exact count. It fails closed
  if the daemon state, existing scope, or supported-local-storage floor cannot be established.

The arming-proof unit fixtures use an explicit test-only fixed acquisition clock
when seeding a real pending record. They retain native locking, private-file
validation and manifest writes, and assert that the pending record exists before
registration. This seam is scoped to setup; registration still uses production
admission. It supplies no elapsed-budget evidence. Independent lock tests cover
pre-attempt expiry, native-call cost, sleep overshoot, attempt exhaustion and
late-guard release, alongside real-clock native contention, non-theft and
persistent-file release. Refusal diagnostics name the admission branch and
attempt count; they do not establish the cause of a historical combined error.
The hosted station-intent boundary runs these checks and the proof-write refusal
test on Linux, macOS and Windows; the default workspace suite remains required.

### 18.2 States

Persisted: `pending`, `live`, `revoked`. Everything else is a runtime projection held in an
in-memory index, so a transient probe failure never rewrites durable state.

Precedence, highest first: `tombstoned` > `revoked` > `insecure` > `incompatible` >
`ownership_conflict` > `quarantined` > `unverifiable` > `legacy_producer` > `deferred_pull_waiter` >
`deferred_lease` > `pending` > `restored` > `live`. (`tombstoned` is reserved for a future
projection that distinguishes a durable tombstone from a local revocation; this build persists and
projects `revoked` for both.)

`pending` is written **before** `Register` and is never reconciled, so a crash mid-attach cannot
leave a claimable record. It is also **not** counted as recoverable anywhere: the pre-drain report
carries its own `pending` count, because a successor cannot restore an intent that has not been
finalized.

#### 18.2.1 The armed proof, and who may finalize

A `pending` record additionally carries an optional **armed proof** (`armed: { armed_at_ms,
daemon_instance_id }`), written by the *daemon* inside `register_member` as part of committing an
armed push member. It is never written by the producer side and never inferred from the existence of
a credential file.

It exists for the window between `Register` returning and the producer-side finalize. A crash there
— of the CLI, the agent, or the machine — used to leave a bare `pending` record that the five-minute
pending TTL deleted while push delivery went on working, so recovery was silently disarmed and the
user discovered it only after the next daemon replacement.

**The proof is part of the registration transaction, not a diagnostic on the way out.** An arming
register (`on_deliver.is_some()`) observes, under the per-station admission guard and before it does
any work, whether the binding has a durable record at all. If it does, that register *owes* a proof:

- The proof is committed **before** the member is installed, at the point where every fallible step
  has already succeeded and the in-memory commit cannot fail. There is therefore no state in which a
  member is armed and no durable record says so.
- A register that owes a proof and cannot persist it — the manifest is gone, corrupt, or the scope
  is unwritable — is **refused** (`Incompatible` / `push_intent_unrecoverable`), not reported as a
  success. On the new-member path the epoch lease it claimed is released; on the refresh path the
  pre-existing (possibly adopted) member and its lease are left exactly as they were, because
  tearing down a working station over a failed write would be strictly worse than the failure.
- A binding with **no** durable record owes nothing. A pull attach, and a plain
  `telex attach --on-deliver` from a client that writes no intent, register exactly as before. That
  is why existence is observed up front rather than inferred at stamp time: "no record" at the stamp
  is otherwise indistinguishable from "the record this register owed a proof to was deleted under
  it".

The commit rule is a table (`station_intent::armed_proof_admission`), because "the proof could not
be stamped" is three conditions and only one of them is always about this binding:

| Stamp outcome | Register owes no proof | Register owes a proof |
|---|---|---|
| stamped, or already armed | commit | commit |
| no record for this binding | commit | refuse |
| the scope could not be opened | commit | refuse |
| the record is present and unreadable | **refuse** | refuse |

The last two rows carry the asymmetry. The stamp opens the scope through the **read** path, which
never creates it, so a scope with no directory is "no record" — provably nothing to prove — and the
same non-creating open the up-front observation uses. Opening the *creating* path there made a run
directory in which the scope could not be made refuse push for every client, including the ones that
write no intent and therefore have no durable state to lose; it also created a scope as a side
effect of a registration with nothing to put in it. A record that is present and unreadable is
refused either way, because that is durable state about this binding that could not be verified —
including in the concurrent window, where a record can appear between the observation and the stamp.

**Every row of that table depends on being able to tell "not there" from "could not look".** Both
the up-front observation and the stamp probe the filesystem through `platform_fs::path_present`,
never `Path::exists()`. `exists()` maps a denied ACL, an untraversable parent, a volume that went
away, and a name the platform rejects all onto the same `false` — which is the *permissive* answer
here: the register would owe nothing, the stamp would report "no record" for the same reason, and
the top-left cell of the table would commit an armed member over a durable record it had never
proven anything about. `path_present` answers `false` only for a positive `NotFound`; anything else
is an error, which the daemon classifies as "the record is present and unreadable" (the bottom row)
and refuses in both columns. Absence is the answer that admits, so absence is the answer that has to
be proven.

`ENOTDIR` is the one non-`NotFound` result that is also a *proof*: a path whose parent component is
not a directory cannot exist. It is admitted as `Ok(false)` because the platforms disagree on
nothing but the spelling — asking Windows about `some-file\child` answers "no", while Unix raises
`ENOTDIR` — and without that, a run directory with debris where the scope belongs (a leftover file
at `<run_dir>/intents`, a read-only volume, a half-finished restore) refused every push registration
on Unix while admitting the identical one on Windows. Refusing a registration that owes no proof, to
protect a record the filesystem has just proven cannot exist, is a denial with nothing to defend.

That ordering is also what closes the concurrent-attach race. Attach A writes its `pending` record
and registers; concurrent attach B replaces the record at a new generation, fails, and rolls its own
write back — deleting the file. `write_pending`, the conditional rollback delete, and the arming
stamp all take the same per-intent write lock, so B's rollback either lands *before* the stamp (the
stamp finds nothing, A is refused, and no armed member exists) or *after* it (the record carries the
proof, `rollback_removable` no longer holds, and both of the rollback's gates refuse). There is no
interleaving that yields "member armed, nothing durable".

The stamp is idempotent: an already-armed record is left untouched, so a re-attach neither churns
the generation (which would invalidate concurrent CAS holders) nor moves the clock the armed pending
TTL reads.

The proof is **not** an authorization to deliver: `is_reconcilable` stays `live`-only, so an armed
`pending` record is still never reconciled, and restoration still requires the whole chain in
sec. 18.3 plus the daemon epoch fence.

The producer-side transition table (`station_intent::finalize_admission`) is:

| Durable state | Armed durably (`armed` present, or already `live`) | Daemon reports an armed member now | Result |
|---|---|---|---|
| `live` | — | — | **refresh** the producer identity |
| `pending` | yes | either | **promote** to `live` |
| `pending` | no | yes | **promote** to `live` |
| `pending` | no | no | refused: not armed |
| `revoked` / `tombstoned` | — | — | refused: a withdrawal is never undone by a finalize |
| any runtime projection | — | — | refused: not a transition this build owns |

Two properties fall out of that asymmetry, and both matter:

- **A merely-existing bridge can never arm an attach that was never registered.** A `pending`
  record needs one of the two authorities, and the only one a proofless record can get is a daemon
  that reports `push_registered` right now.
- **An already-armed binding can re-record its producer identity with no daemon involvement.** This
  is what breaks the reload-plus-replacement deadlock: a bridge reload gives the producer a new
  `(pid, start_time)`, then the daemon is replaced, and the successor cannot create a member because
  every pass fails `producer_identity_mismatch` against the stale pair. Gating the repair on
  `push_registered` gated it on precisely the thing the repair was supposed to restore.

The admission decision is re-made *inside* the per-intent write lock against the record as it
actually is, so a detach, session end, or operator reset that lands mid-finalize always wins. That
holds for a withdrawn `pending` record too: withdrawal deletes it under the same lock, so the
finalize's locked reload fails rather than promoting a record that is no longer there.

A durable state transition also **clears the failure ladder**. The ladder is earned by a producer
descriptor, not by a binding, and a generation move means the descriptor was replaced; carrying the
backoff (or, past `RECONCILE_QUARANTINE_AFTER`, the quarantine hour) across the repair would make
recovery wait out a schedule the repaired record never earned. Evidence writes deliberately do not
move the generation, so they never clear anything.

### 18.2.2 Garbage collection

GC is one of the three places an intent file is deleted (the others are the attach rollback and an
explicit `pending` withdrawal, sec. 18.2.3); every GC reason is state-scoped and TTL-governed:

| Reason | Applies to | TTL |
|---|---|---|
| attach never finalized | unarmed `pending` **only** | `STATION_INTENT_PENDING_TTL` (5 min) since this lifecycle's `created_at_ms` |
| armed but never finalized | `pending` carrying an armed proof | `STATION_INTENT_ARMED_PENDING_TTL` (24 h) since `armed.armed_at_ms` |
| terminal past its TTL | persisted `unverifiable` / `insecure` / `revoked` | `STATION_INTENT_UNVERIFIABLE_TTL` (7 d) since the transition |
| credential file gone | finalized intents | `STATION_INTENT_CREDENTIAL_MISSING_TTL` (15 min) since the producer was last **proven** |
| foreign host/boot with a dead producer | finalized intents | immediate (it can never be restored here) |
| producer dead and unproven past its TTL | finalized intents | `STATION_INTENT_UNVERIFIABLE_TTL` since last **proven** |
| unreadable past its TTL | manifests that fail validation, **except** an unsupported schema version | `STATION_INTENT_UNVERIFIABLE_TTL` |

Four rules carry most of the weight.

`pending` is governed by its own TTL and by nothing else, because on a first attach the credential
path is a bridge registry the extension has not written yet and the producer identity is a
placeholder — any other rule would delete exactly the record the turn-boundary finalizer exists to
promote. An *armed* `pending` record gets a much longer TTL for the opposite reason: it describes
push delivery a daemon really armed, so collecting it at five minutes silently disarms recovery for
a binding that is working right now.

Each pending TTL is anchored to the **event it is about**, and neither event can be replayed by
retrying (`StationIntentV1::pending_clock_ms`). An unarmed record ages from `created_at_ms`; an
armed one ages from the proof's own timestamp, which the idempotent stamp never moves. Aging either
from `updated_at_ms` made the TTL *unreachable* for the records it exists for: a re-attach rewrites
the record through `write_pending`, so a producer whose finalize kept failing pushed its own
leftover's expiry out indefinitely simply by retrying, and the scope grew a permanent resident per
wedged binding. Deliberate state transitions still get the clock they are supposed to have — arming
moves the record onto the armed clock, and a revocation ages from the revocation.

Which clock a `pending` write inherits depends on **whether it continues a pending lifecycle or
starts a new one**, and `write_pending` is where that is decided:

- The record on disk is already `pending` — this write is another attempt at the *same*
  unfinalized attach. It inherits that lifecycle's `created_at_ms` and its armed proof, so no
  amount of retrying buys the record more life than the one attach earned, and a crash between
  `Register` and the finalize still has the proof it needs to be repaired.
- The record on disk is `revoked` or otherwise inert — its lifecycle is over, and this is a
  genuinely new attach that happens to reuse the binding. It keeps its own `created_at_ms`, which
  gives it the full pending TTL to reach its finalize, and it carries **no** armed proof.

Carrying the finished lifecycle's fields into a new attach was wrong in both directions. A
`revoked` tombstone lives for the seven-day terminal TTL, so every re-attach after a detach, a
fallback downgrade, an operator reset, or a session end was born `pending` with an already-expired
pending clock, and the next GC pass deleted it *before* `extensions_reload` and the turn-boundary
finalize could promote it — for a week. And a revocation is the explicit teardown of the arming its
proof describes, so inheriting that proof would let `finalize_admission` promote a brand-new attach
on the strength of a previous daemon's arming, which is the "a merely-existing bridge arms an attach
that was never registered" hole the admission rules exist to close. A new lifecycle proves itself
with a new daemon stamp, or it does not promote. The generation is the one field that is always
inherited-and-advanced across the transition: it is a per-file compare-and-set token, not a lifecycle
property, so the attach rollback's generation gate keeps working across a re-attach.

A *missing credential* is a transient producer condition (the bridge deletes and rewrites its
registry on every reload), not a teardown, so it is TTL-governed rather than acted on immediately.
"Missing" also has to mean *proven* missing: the credential is the bridge registry, which lives in a
directory telex shares with an external producer, so an antivirus lock, a permissions change, or a
mount that hiccupped is a metadata failure rather than a deletion. The rule reads
`platform_fs::path_present` and fires only on a positive `NotFound`; a credential telex could not
look at leaves the record in place. Deletion is the one GC action recovery cannot undo, so it is
never taken on the strength of "I could not see it".

Both orphan clocks read **proof** — a successful reconcile, a verified probe, or the durable
transition a finalize performs, which is itself gated on a live probe. Never
`evidence.last_attempt_ms`. The reconciler persists scheduling state on every genuine failure, so an
attempt-based clock is refreshed every few seconds forever, and both the credential-missing rule and
the dead-producer orphan rule became unreachable for exactly the abandoned records they exist to
collect.

Every deletion is **conditional and lock-held** — in GC, in the attach rollback, and in an explicit
`pending` withdrawal alike. GC classifies from a snapshot, then re-acquires the per-intent write
lock, reloads, and re-checks both the generation and the reason before unlinking. Without that, a
record a concurrent turn-boundary finalize had just promoted to `live`, or that a fresh attach had
replaced at a new generation, was destroyed by a decision taken against the older copy. The
attach-rollback path takes the same route, conditioned on the generation *it* wrote and on the
record still being an unarmed `pending` one; a withdrawal takes it conditioned on the generation it
observed under that same lock and on the record still being `pending`.

An unsupported schema version is never deleted, by any of the three: that is what a rollback leaves
behind, and "intents are never deleted by a rollback" is a documented guarantee. It is also never
*written over*: an unreadable manifest — bad bytes, a failed security check, or a schema telex does
not support — refuses every mutation, so a withdrawal reports failure rather than claiming a
teardown it did not perform.

### 18.2.3 Explicit withdrawal

Withdrawal is the durable half of a teardown the user already performed, and it is **one fallible
linearized operation** (`IntentStore::withdraw_binding`) rather than a per-caller wrapper. Every
explicit teardown routes through it:

| Path | Scope | Ordering note |
|---|---|---|
| `Detach` (member present) | one binding | admission taken first and held across the whole detach; withdrawal after the durable tombstone written inside the lease-release transaction |
| `Detach` (no member) | one binding | admission taken first and held; withdrawal after `record_detach_tombstone` |
| `telex copilot detach` (CLI) | one binding | after the daemon call, so it still runs when no daemon is reachable |
| `SessionEnd` / watch-pid death / definite end | every binding of the session | per binding, under that binding's admission: lease release, idle marking, then withdrawal |
| `Reset` | every binding of the **address**, in any session | enumerate durable and live bindings; then per binding, under that binding's admission: idle marking, withdrawal, and a second idle sweep; only after every binding operation succeeds, `reset_epoch_lease` releases the durable fence |
| push→pull fallback (`telex copilot fallback run`) | one binding | inside the daemon's `Register { on_deliver: None, replace_on_deliver: true }`, under the same admission that installs the pull-only member |
| reconcile projecting `revoked` | one binding, generation-conditional | inside `apply_outcome` |

The fallback row is the one that is *not* a CLI operation. The downgrade used to withdraw the intent
from the CLI process after the register returned, which is two transitions with the daemon's
admission guard released in between; a reconcile pass that took the guard in that window restored
push, and the later withdrawal revoked the manifest while leaving the restored member armed beside
the pull waiter it was downgrading to. `Register { on_deliver: None, replace_on_deliver: true }` is
already the only request shape that clears an installed `on_deliver` — the explicit-downgrade signal
the anti-downgrade guard is exempted for — so it owns the withdrawal, and no new protocol field or
request variant was added for it.

The transition rules, all decided under the per-intent write lock:

| Durable state | Result |
|---|---|
| `pending` | **deleted**, at exactly the generation this call observed |
| `live` (or any other persisted state) | transitioned to `revoked` under a generation CAS |
| `revoked` | success, unchanged — withdrawal is idempotent |
| no record (**proven** absent) | success, and nothing is written |
| unreadable, insecure, or an unsupported schema | **refused**, as an error |

`pending` is deleted rather than tombstoned because it describes an attach that never finalized: its
producer block may still be the attach-time placeholder, so persisting it as `revoked` would leave an
identity-less tombstone occupying the binding for the seven-day terminal TTL, and every re-attach in
that window would inherit a finished lifecycle's clock. Conversely a withdrawal **never creates** a
record: it carries no producer identity of its own, so there is no such thing as an identity-less
`revoked` record — and the in-memory index publication follows the same rule, updating an existing
entry only when its generation has not moved past the withdrawal, and never minting one.

Three properties make it safe against the reconciler:

- **Same admission ordering, held across the whole teardown.** The per-`MemberKey`
  delivery-admission guard — the same outermost, non-reentrant guard a reconcile pass takes around
  `reconcile_intent_locked` — is acquired *before* a teardown touches lifecycle or member state and
  held until after its withdrawal. Taking it only for the withdrawal is not a linearization: reset,
  detach, and session end each mutate member state too, and a pass holding admission could publish
  an armed push member between that mutation and the withdrawal, so the teardown revoked the
  manifest and left the member it had authorized installed. Under the guard each path also
  **re-reads** the member before acting, and sweeps again after withdrawing, so a member published
  while it waited is torn down rather than inherited. The lock order is uniformly admission guard →
  per-intent file lock; the guard may span backend awaits (a detach's tombstone and lease release
  happen inside it), but the per-intent filesystem lock never does, because
  `DaemonState::withdraw_intent_admitted` is synchronous and self-contained. Acquisition is bounded:
  a single-binding teardown by `TEARDOWN_DEADLINE`, a set-scoped one by what is left of that same
  *total* deadline, so a wedged guard surfaces as a failed teardown rather than a request handler
  that never returns.
- **Revalidation at member commit.** The restore chain is a long sequence of awaits, and a
  withdrawal can land anywhere inside it. Before publishing a member the pass re-reads the manifest
  under its write lock and requires it to be *present*, `live`, and at the generation it reconciled
  (`IntentStore::commit_if_live_generation`); the commit itself runs inside that lock and is
  synchronous, so no filesystem lock is ever held across a backend await. A refusal releases any
  epoch lease the pass claimed and reports the binding `revoked`/`withdrawn`. Withdrawal therefore
  beats both a finalize and a restored-member publication.
- **Generation-conditional when the decision was.** The reconciler withdraws only the generation its
  pass decided against, so a stale pass cannot delete the `pending` record a re-attach wrote while it
  was in flight; and because a withdrawal deletes `pending` and moves `live` to `revoked` under the
  same lock `finalize_admission` re-reads inside, a stale finalize cannot resurrect either.

Failures propagate. Every routed path returns an error to its caller — an `Error` response from the
daemon, a non-zero exit from the CLI — because "I tore down the member but could not withdraw the
desired state" is precisely the state in which the next pass brings the station back. A set-scoped
withdrawal (session end, reset) enumerates the *scope* rather than the members it changed, so a
memberless or already-idle binding is still withdrawn, and it fails the whole operation if a
manifest that claims to belong to the set cannot be read: an unvalidated identity is never acted on
(it could name another binding's record) and never silently skipped either.

A set-scoped teardown is bounded by **one total deadline** (`TEARDOWN_DEADLINE`), not by a fresh
budget per binding. The enumeration runs through `IntentStore::bindings_bounded` on a
`spawn_blocking` worker (`station_intent::run_blocking_within`), because the cooperative checks
inside a directory scan cannot bound the `read_dir` or the `read` that is currently blocked — a scope
on a wedged network mount is exactly the case the deadline exists for. Three things are refused
rather than reported as a teardown: an enumeration that overran the deadline, an enumeration that
completed but was **truncated** by it (a partial list is not the set), and a per-binding admission
attempt with no budget left. In every case the operation returns an explicit incomplete-teardown
error and publishes no further state — no idle marking, no `record_definite_session_end`, no `Ack`.

### 18.3 What restoration requires

In order, and all fail-closed:

1. Host and boot identity match this machine and this boot. Both are resolved fail-closed: on
   Windows the boot identity is minted once per boot and persisted in `HKCU\Software\telex`, and if
   it cannot be persisted *or* read back the resolver reports an error rather than handing out a
   per-process value. A per-process value is not a degradation here — it is compared for exact
   equality across processes, so it would make every intent `foreign_host_or_boot`, have GC remove
   those records as foreign identities with dead producers, and turn the anti-downgrade guard into
   a refusal of unrelated attaches, all with nothing anywhere naming the cause.
2. The handler kind is registered (composition-time registry — the daemon core learns an opaque id,
   never a Copilot symbol).
3. The producer advertises probe protocol ≥ 2; below that it is `legacy_producer` — never restored,
   never wedged.
4. No live armed pull waiter (`deferred_pull_waiter` otherwise; pull-waiter precedence is preserved).
5. The store selector resolves, and the store is opened **open-existing-only**.
6. The credential resolves: a registered producer root, canonical containment, per-file
   owner-private checks, and an mtime inside `max_age_ms` — all decided on **one open handle**, and
   the age gate runs before the secret is extracted from the bytes, connected to, or sent.

   *Containment* is proven twice over: the resolved path must canonicalize strictly under the
   registered root, **and** every component of the caller's literal path at or below that root must
   not be a symlink or reparse point. The second half has to walk the literal path, because
   canonicalization resolves links away — a chain derived from the canonical path is link-free by
   construction, so checking it accepted a link planted directly inside the root as long as the
   link's target also landed inside the root.

   *Owner-private* on Windows means the object's owner is a SID **this process may own objects as**,
   not a SID equal to the token user. Windows stamps new objects with the token's *default owner*,
   which on an elevated administrator token is `BUILTIN\Administrators`; comparing against the token
   user alone made telex reject directories and credential files it had created moments earlier, so
   `copilot attach` could not secure its own bridge producer root on any elevated host (every GitHub
   Actions Windows runner is one). The admissible set is taken from the token itself — `TokenUser`,
   `TokenOwner`, and every `TokenGroups` entry carrying `SE_GROUP_OWNER` minus the deny-only ones —
   which is Windows' own definition of the question. A standard user's token yields exactly the user
   SID, so the rule is unchanged there; an administrator's additionally admits a principal the DACL
   allowlist already trusts and that can take ownership of anything on the machine regardless. Any
   owner the token does not name still fails closed, and the DACL allowlist (current user, `SYSTEM`,
   `Administrators`, the per-logon-session SID) is untouched: `Everyone`, `Authenticated Users`,
   `Users`, and any foreign SID are still refused.
7. `verify_server_peer` succeeds **before anything is sent**: same user, matching executable,
   matching pid + start time.
8. The probe answers with the echoed nonce, the expected session, and protocol ≥ 2. The response is
   frame-capped and any producer-supplied error code is clamped to 64 `[a-z0-9_]` characters before
   it can enter the status projection.
9. The member is not idle-and-not-re-armable. That combination is what `telex station reset`
   leaves, and it means "do not re-arm this automatically": the reconciler treats it as a
   revocation rather than restoring over the one deliberate operator action that has no durable
   tombstone. `reset_station` withdraws every intent for the address for the same reason — scoped
   by address rather than by the members it changed, so a memberless or already-idle station is
   withdrawn too (sec. 18.2.3).
10. The manifest is *still* present, `live`, and at the generation this pass reconciled, re-checked
    under its own write lock at the moment the member is published. Everything above it is a
    snapshot decision separated from the commit by a chain of awaits; this is the step that makes an
    explicit withdrawal beat a restoration in flight.

Restoration also never *lowers* a live member's CC watermark, and a successful outcome refreshes the
durable watermark from the live member. The manifest value is a floor that keeps CC messages
committed during a restart gap visible; leaving it frozen at attach time made every daemon
replacement replay the whole session's CC history as injected turns.

At most one intent per `(store_key, address)` is attempted per pass, and only **reconcilable**
records compete for that slot. An inert one — a higher-generation `revoked` tombstone from another
session, say — must not consume it: taking the slot before the reconcilability check meant the
shadowed `live` record was skipped *before it was indexed*, so for as long as the tombstone survived
(up to its seven-day TTL) the live binding was invisible to `telex status`, absent from the
pre-drain report, unseen by the turn guard, and attempted by no pass at all. Every record the pass
loads is indexed; only the winner is attempted.

### 18.4 Scheduling and bounds

| Constant | Value | Why |
|---|---|---|
| `RECONCILE_INTERVAL` | `HEARTBEAT_INTERVAL` (5 s) | one loop, not two |
| `RECONCILE_PASS_DEADLINE` | 4 s | the published end-to-end bound: a pass can never overrun the tick that started it |
| `RECONCILE_RESPONSE_RESERVE` | 200 ms | serializing and writing the response, plus joining the pass task, happen *inside* the published bound |
| `RECONCILE_PASS_WORK_BUDGET` | 3.8 s | `PASS_DEADLINE - RESPONSE_RESERVE`; every internal budget is sized against this, not against the bound |
| `RECONCILE_MAINTENANCE_BUDGET` | 300 ms | GC + discovery share the head of the pass, leaving a full wave inside the work budget |
| `RECONCILE_GC_BUDGET` | 150 ms | GC is one phase of maintenance, never the whole of it |
| `RECONCILE_BLOCKING_GRACE` | 200 ms | a cooperatively truncated scan is allowed to hand back its partial page instead of being discarded |
| `RECONCILE_PER_INTENT_TIMEOUT` | 3 s | probe + validation + claim |
| `RECONCILE_SCHEDULING_RESERVE` | 250 ms | the pass's own wave scheduling, outcome application, cursor write, and logging |
| `RECONCILE_DURABLE_WRITE_RESERVE` | 100 ms | a pass-visible durable write (evidence CAS, cursor advance) is **not started** unless this much budget remains |
| `RECONCILE_EVENT_LOG_RESERVE` | 25 ms | an evidence-log append is narration; it is not started unless this much budget remains |
| `RECONCILE_ADMIN_DEADLINE` | 4 s | outer bound on the admin `ReconcileIntents` request — the **same deadline instant** as the pass, not merely the same duration |
| `RECONCILE_REQUEST_DEADLINE` | 4 s | client-side ceiling for one round trip, further clamped to whatever the caller has left |
| `RECONCILE_PASS_BUDGET` | 64 | upper bound per pass, round-robin cursor across passes |
| `RECONCILE_MAX_CONCURRENCY` | 4 | herd cap after a discovery/read opportunity completes |
| `RECONCILE_DEFERRED_LEASE_RETRY` | 5 s fixed | a not-yet-stale incumbent is *waiting*, not failing |
| `RECONCILE_BACKOFF_INITIAL`/`_MAX` | 5 s / 5 min ±20 % | genuine failures only |
| `RECONCILE_QUARANTINE_AFTER` | 10 consecutive failures → hourly | one wedged intent cannot eat the budget |
| `TEARDOWN_DEADLINE` | `RECONCILE_PER_INTENT_TIMEOUT` (3 s) | **one total** budget for a whole explicit teardown — enumeration plus every per-binding admission — not a fresh budget per binding |

The pass deadline is a **single absolute instant**, and for a request-originated pass it is computed
from the moment the *request* arrived rather than from the moment the pass task happened to be
scheduled; GC, discovery, and every wave — including the first — measure themselves against it. A
chain of independent per-phase timeouts bounds each phase and nothing at all: an unbounded discovery
of a large scope could exhaust the whole tick before the first wave started, and the first wave was
exempt from the deadline on top of that. Punctual completed passes are preserved by budgeting
maintenance instead of exempting a wave: GC and discovery are confined to
`RECONCILE_MAINTENANCE_BUDGET`, which leaves a whole `RECONCILE_PER_INTENT_TIMEOUT` behind them.
Both resume from their own persisted positions only when their enumeration/read opportunities
complete; a truncation delays coverage without promising stable-tail fairness. A discovery
truncation or incomplete GC sets `deadline_reached`; its `observed_count`/`over_cap` are lower
bounds and are merged into the index rather than overwriting it, so one slow pass cannot retract an
over-cap warning. A GC sweep advances the once-a-minute maintenance clock only when it **completed**.

The budget is arithmetic, not aspiration:
`MAINTENANCE + BLOCKING_GRACE + PER_INTENT + SCHEDULING_RESERVE <= PASS_WORK_BUDGET`, and
`PASS_WORK_BUDGET + RESPONSE_RESERVE == PASS_DEADLINE`, both enforced as compile-time assertions.
The work budget is separate from the bound because the bound is what the *caller* observes: a pass
budgeted to exactly 4 s answers at 4 s plus however long the response takes to serialize and reach
the socket, which is 4-seconds-ish rather than four seconds. The scheduling reserve is a different
thing again: a pass is not just maintenance plus waves — between and after them it spawns and joins
wave tasks, folds every outcome (a live-member lookup, an evidence CAS write, and for a terminal
outcome a linearized withdrawal), advances the round-robin cursor, and appends to the event log.
Budgeting maintenance and waves to *exactly* the deadline made the arithmetic say a pass fit while
every real pass overran by however long its bookkeeping took. The reserve is also the gate a wave is
admitted through, so a pass whose maintenance ran right up to its budget still starts — and
finishes — a whole first wave inside the bound.

**Every blocking filesystem phase on the pass path runs behind an execution boundary**
(`run_blocking_within`): the work is moved to the blocking pool and the *wait* — never the work — is
bounded by the pass deadline. Cooperative deadline checks sit *between* synchronous calls, so they
bound a phase only while every individual call returns promptly; a hung network mount, a stalled
filter driver, or a slow `fsync` is exactly the case the bound exists for, and there the check never
runs. Abandoning only the wait is what makes this safe: a staged atomic write is never torn in half,
it completes in the background, and the pass simply publishes nothing derived from a phase it
stopped waiting for (reporting `deadline_reached`, or `ran: false` with
`skipped_reason: "discovery_deadline"` when it was discovery). `RECONCILE_BLOCKING_GRACE` separates
the cooperative deadline from the hard one for the two scanning phases, because a phase that
deliberately stops *at* the deadline still has to hand back the page it stopped on — waiting to
exactly the deadline would discard every truncated page and turn a large scope's normal progress
into permanent starvation.

The cancellable filesystem boundary has one process-wide slot. Admission and worker
completion share the same absolute endpoint `D + RECONCILE_BLOCKING_GRACE`; waiting
for the slot does not renew the grace. A caller that cannot obtain the slot by that
endpoint reports `Overran` without spawning a worker. An admitted scan still
receives the original cooperative deadline `D`. Its successful partial page must
be returned when available within the remaining completion window, but admission
alone does not guarantee completion: a stalled or late worker, or a worker failure,
can still produce `Overran`. On worker timeout the cancellation signal is set and
the worker retains the slot until it actually exits. Tests of successful
partial-page delivery therefore establish uncontended admission separately from
tests of admission exhaustion and worker overrun.

Phases whose *side effect* is pass-visible get a stronger rule than "bound the wait":
`run_blocking_reserved` **declines to start them at all** unless the named reserve is still intact.
The evidence CAS write and the round-robin cursor advance take `RECONCILE_DURABLE_WRITE_RESERVE`, and
the event-log append takes `RECONCILE_EVENT_LOG_RESERVE`. Bounding only the wait is right for a read
— an abandoned scan publishes nothing — but wrong for a write, because an abandoned write still
lands, and for a request-originated pass it lands after the caller has been answered. Refusing to
start is the only way to make "nothing was published after the response" true rather than likely.
The residual case cannot be closed on any platform: a write that *was* started with the full reserve
intact and still has not returned by the deadline is reported as `BoundedPhase::Overran` and left to
finish, because cancelling a staged atomic write mid-flight trades a late write for a torn one. Its
blast radius is bounded by construction — a single-file atomic rewrite behind a generation CAS. It
cannot register a member, cannot emit a report, and cannot resurrect a record a concurrent teardown
has already moved past.

Event logging is therefore **best-effort evidence, not a ledger**. A pass at or past its deadline
skips its appends entirely, including its own `reconcile_pass` summary line, and skipping is
preferred to narrating: a pass that spent its last milliseconds describing itself would be a pass
that answered late. A gap in `pass_seq` between logged lines means those passes had no budget to
narrate, not that they did not run. The authority for what happened is the `ReconcileReport` the
caller receives (`ran` / `deadline_reached` / `skipped_reason`) and the durable per-manifest evidence
block; the log is for reconstructing *why*. `origin` and `duration_ms` on the summary line are what
make a gap interpretable after the fact.

The admin bound is the pass bound made observable at the IPC surface, not a second, looser one —
and, since M3, not even a second *clock*. A backstop at 6 s bounded the handler at 6 s, which is not
the 4-second end-to-end bound this feature publishes; replacing it with a 4-second `timeout` around a
spawned pass was worse in a subtler way, because the two clocks had equal durations but different
origins. The handler's started when the request arrived and the pass's started when the task was
scheduled, so the handler could answer `admin_deadline` with `ran: false` while the pass was still
mid-wave — and that pass then went on registering members, advancing cursors, and publishing a report
belonging to a request that had already been answered. The handler now computes one absolute deadline
from the request, hands it to `reconcile_once_until`, and **joins** the pass rather than racing it.
The pass is still spawned, so a client that hangs up mid-request cannot tear it in half at an
arbitrary await point, but nothing is detached: every publication the pass performs happens-before
the response is written. Clients clamp their own ceiling to
`remaining.min(RECONCILE_REQUEST_DEADLINE)`, so a request never outlives the budget its caller
actually had.

Post-wave work is bounded by what is *left* of the same deadline, never by a fresh per-operation
timeout. A terminal outcome's withdrawal has to wait for the binding's admission guard, and giving
it a full `RECONCILE_PER_INTENT_TIMEOUT` after a wave that had already spent the budget is how a
pass bounded at four seconds answered its caller at seven. It gets
`min(remaining_pass_time, RECONCILE_PER_INTENT_TIMEOUT)` instead, and when nothing is left the
withdrawal is deferred to the next pass with `deadline_reached` set — the record is untouched, so
the next pass re-derives the same decision.

The round-robin cursor is **per scope filter**, and the scope filter is applied inside the scan,
ahead of the page window. A scoped pass that filtered after paging spent its budget on other stores'
intents and then advanced a shared cursor past records it never considered; a store sorting behind a
large block of unrelated intents could be starved indefinitely by passes that were nominally about
it. The cursor file keeps one position per scope (plus a separate discovery position and a GC
position, which are advanced by their own phases), and an older single-position file still migrates:
its value seeds each scope the first time that scope is seen.

The ladder is `5 s → 10 s → 20 s → … → 5 min`, and the **first** transient failure waits
`RECONCILE_BACKOFF_INITIAL`, not twice it: `consecutive_failures` counts the failure being
scheduled, so the exponent is `failures - 1`. Getting that off by one made the published ladder
wrong at exactly the rung that matters most — a bridge mid-reload, which is over within a tick or
two.

A durable state transition (a finalize, a producer-identity refresh, an arming stamp, a re-attach —
anything that moves the generation) resets `consecutive_failures` and `next_attempt_ms`. An evidence
write does not move the generation and therefore forgives nothing.

Outcome classes drive retry policy and nothing else: `Restored` / `RefreshedNoOp` (success),
`DeferredLease` (fixed cadence, no backoff, no quarantine counter), `DeferredPullWaiter` (its own
backoff), `Failed` (the only backoff-eligible class), and terminal/inert classes.

Retry policy and *projected state* are deliberately independent axes. Every transient producer
condition — `credential_stale`, `credential_age_unknown`, `credential_unreadable`,
`credential_malformed`, `credential_field_missing`, `credential_unresolved` — projects
`unverifiable` for status while taking the `Failed` ladder, because the credential is a bridge
registry rewritten on a 15 s heartbeat and deleted/recreated on every reload. Only the security
classes (`credential_outside_root`, `credential_insecure`) and the genuinely inert ones
(`credential_root_unregistered`, `foreign_host_or_boot`, `handler_kind_unregistered`,
`legacy_producer`, `store_missing`, `store_selector_unresolved`, `tombstoned`, `operator_reset`)
are terminal.

The scheduling state that drives this — `attempts`, `consecutive_failures`, `next_attempt_ms` — is
persisted in the manifest's `evidence` block and **seeded back** into the index the first time a
daemon sees an intent, so backoff and quarantine survive the daemon replacement that is most likely
to follow a crash loop. Evidence is written when a scheduling-relevant field changes, and otherwise
at most once per `EVIDENCE_REFRESH_INTERVAL` (60 s), so a healthy steady state does not rewrite every
manifest on every tick.

A pass that does not run — drain suppression, single-flight contention, an unopenable scope, a
failed scan — publishes a report with `ran: false` and a `skipped_reason`. Zero counts on a pass
that never started are not evidence of a completed verification.

### 18.5 Two-level API

- `reconcile_once(state, scope)` — **acquiring**. Owns the per-scope single-flight guard, the pass
  scheduling, and takes the per-`MemberKey` `delivery_admission` guard for each intent.
- `reconcile_intent_locked(state, intent)` — **guard-free inner**. Assumes the caller already holds
  that guard.
- `DaemonState::withdraw_intent_at_generation_within` — **acquiring**. For a caller whose whole
  teardown is that one withdrawal, which today is only `apply_outcome`.
- `DaemonState::admit_binding` + `DaemonState::withdraw_intent_admitted` — the **two-step** form
  every explicit teardown uses. `admit_binding` takes the guard *before* the lifecycle or member
  mutation, and `withdraw_intent_admitted` is the guard-free inner withdrawal run inside it, so the
  mutation and the withdrawal are one admitted transition. `Detach`, `SessionEnd`, `Reset`, and the
  `Register` push→pull downgrade all take this path; none of them already holds the guard when they
  start, and none of them is called from inside the reconcile pass's guarded region.
- `DaemonState::session_teardown_bindings` / `address_teardown_bindings` — **guard-free**, and
  deliberately so: enumeration must not hold one binding's guard while another binding is torn down
  under its own, which would invert the outermost-guard ordering.

`register_member`'s anti-downgrade check may only call the locked variant: it already holds the
admission guard, which is documented as outermost and non-reentrant, so calling the acquiring entry
point there would self-deadlock the hottest register path. For the same reason the downgrade
withdrawal inside `register_member` calls `withdraw_intent_admitted` directly rather than
`admit_binding`. The rule is why `apply_outcome` — which runs *after* the guarded region of a pass —
is the place the reconciler withdraws.

### 18.6 Tombstone guarantee

`register_member_reconciled` checks the durable detach tombstone **unconditionally** before the
epoch claim and again after it, releasing the lease on a post-claim hit. It contains no call to
`clear_detach_tombstone` at all — clearing is an explicit-attach-only operation — and a unit test
asserts that structurally against the source. Detach ordering is durable tombstone first, local
intent withdrawal second, so a crash between them leaves tombstone-wins.

The tombstone covers detach only. A reset, a session end, and a fallback downgrade write no durable
tombstone, so for those the manifest re-check at member commit (sec. 18.2.3) is what stops a
restoration already in flight from publishing a member the desired state no longer authorizes.

### 18.7 Triggers

(a) daemon startup scan (asynchronous; `serve()` accepts connections immediately);
(b) the heartbeat tick; (c) `upgrade`/`rollback` driving the successor they installed (a bounded
ADR 0028 exception); (d) `Request::ReconcileIntents { proof, scope }`, admin-proofed exactly like
`Drain` because reconciliation arms delivery and spawns processes.

(c) is *not* an in-process `connect_or_spawn`. That helper spawns `current_exe()`, which during an
upgrade is the pre-switch binary, and the daemon's peer check requires the server executable to
match the client's — so an in-process attempt both spawned the wrong binary and then locked every
subsequent (new-binary) client out of a daemon that has no idle shutdown. `upgrade`/`rollback`
instead invoke `telex daemon reconcile` **on the binary the switch just selected**, which spawns
its own matched-version daemon and retries both a draining predecessor and a pass that did not run.

All triggers pulse one seam, and every completed pass publishes a `ReconcileReport` with a monotonic
`pass_seq`. Callers await a report rather than polling a clock. Pulses schedule work; they never
bypass `next_attempt_ms`. The heartbeat loop tracks its own tick deadline explicitly, so a stream of
pulses can never starve the epoch-lease heartbeat.

A producer-side finalize additionally asks the daemon to reconcile straight away, because the
durable record is written by a *different process* than the one that owns the index.

### 18.8 The pre-drain report

`drain_intent_report()` answers one question: what will a compatible successor find. It is
projected from the cached index, with a **bounded durable backfill** for bindings the index has no
fresh answer for. No probe, no connection, no backend or network I/O, and it is evaluated before the
lease-release loop, so it still cannot push a graceful drain past `--drain-timeout-ms`.

The backfill is not an optimization. The index is refreshed only by a reconcile pass, while the
record is written by a producer-side finalize in another process — so `copilot attach` immediately
followed by `telex upgrade` drained with `recoverable: 0` for a binding that had just been fully
armed and finalized, and the successor-verification step skipped itself on "no recoverable station
intents". The one path that exists to carry push delivery across a daemon replacement quietly
became a no-op.

The two sources are combined so neither masks the other, and **generation decides which one
applies**. A cached projection that names a *problem* (degraded, incompatible, revoked) wins while
it still describes the record on disk, because that is real evidence from an attempt and a successor
will hit the same wall. Once the manifest moves to a newer generation the cached verdict describes a
record that no longer exists, and the durable read wins.

That distinction is load-bearing for the exact sequence this recovery path exists for: a bridge
reloads, the pass fails `producer_identity_mismatch` against the stale `(pid, start_time)` and
caches `unverifiable` for generation *N*, and then the turn-boundary hook re-records the live
identity at generation *N+1*. Nothing refreshes the cached projection in between — only a reconcile
pass does that, and `upgrade` drains before the next tick. Holding the stale verdict made a binding
that had *just been repaired* drain as `degraded`, so successor verification skipped the hand-off it
exists to perform. Generation is the right discriminator because every durable state transition (a
finalize, a producer-identity refresh, an arming stamp, a re-attach) moves it while the reconciler's
evidence-only rewrites deliberately do not.

A cached projection is never *retracted* by the durable read at the same generation, so a scope that
vanishes under a running daemon is still reported from what that daemon proved, and a manifest that
cannot be read at all contributes nothing rather than being invented.
