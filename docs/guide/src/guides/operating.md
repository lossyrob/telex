# Operating telex

## The daemon lifecycle

Portable installations normally start the exchange on `attach`. An ordinary
`wait` or `send` does not start a missing daemon. Inspect the resolved backend
and address projection with:

```sh
telex status --address <addr>
```

The daemon runs per user. Inspect and control it with the `telex daemon` family
(run `telex daemon --help` for the full set):

```sh
telex daemon status            # daemon internals
telex daemon version           # running daemon version
telex daemon stop --drain      # portable only; wait for the exact daemon to exit
```

**Check ownership before maintenance.** On Windows `telex --json daemon status`
reports `mode: portable` or `mode: managed` for a verified scope. An unreadable
index or damaged record returns nonzero with `mode: unknown`. A known scope
with different caller settings returns an informational diagnostic (exit 0),
not an authenticated peer. Always inspect `reason` and `authenticated` before
assuming readiness. An older CLI with no `mode` field does not establish
portable ownership or authorize a drain. See [verified Windows enrollment](#verified-windows-enrollment)
or the [earlier Windows x64 RC trial](#windows-x64-rc-trial).
A managed scope rejects `daemon stop --drain` even when
offline. Do not escalate a refusal into a service stop. A service operator
can explicitly use `telex service stop` to withdraw restart permission for
**all sessions and stores in the scope** until `service start`. This guards
against accidental cleanup, not other code running as the same user.

For a legacy portable installation, confirm it is the private home and
installation you provisioned, with no enrollment history, no `managed-runtime`
under that home and no `managed-entry.json` in the install root. Missing
files alone are not proof if a service previously existed. A newer portable
`service status` reports `registration: records_absent`, not confirmation that
the scheduler has no orphaned tasks.

If the mode or ownership is uncertain, stop and inspect the registration.
`conflicting_enrollment` and `peer_mismatch` require investigation, not a
second daemon. Respect `desired_stopped`. Clients may retry within their
existing deadlines on `managed_restarting`, `activation_unconfirmed`
or `switch_pending`. For `activation_host_ineligible`, use a non-elevated
interactive account. For `activation_profile_unavailable`, check profiles
for shell-only credentials. A scheduler or RPC outage can produce
`activation_unconfirmed` before Run. `task_inspection_failed` means
inspection failed, not that the enrollment record is corrupt. `task_disabled`
can mean the task was disabled outside Telex. Leave it disabled and ask
the operator to reconcile it. None authorizes a private launch.

### Verified Windows enrollment

**Portable is the default.** Starting with Windows x64 0.4.0 RC10 and
for exactly 0.4.0 stable, a separately approved signed public release
can own a per-user daemon outside the requesting job. Installing or
verifying files never enrolls a service. The selected CLI becomes the
fixed task entry. It cannot upgrade, roll back or collect versions under
enrollment. Do not use `--allow-upgrades`.

Use a non-elevated interactive PowerShell 7.4+ terminal outside Copilot.
Start with an [isolated scope](#isolated-test-scope): use just the private
directory and path settings there, **not the RC5 commands**. Use a
disposable store. Keep an existing RC5 service intact if you need its
supervision: a second install root alone does not isolate the home,
configuration, runtime or store. For a separately approved default-layout
installation use `--existing-user` consistently on verify, preview and
install. Do not use redirected paths, a shared registry or `password_env`
in any profile. Require the x64 Visual C++ runtime and system GitHub CLI.

1. Verify the exact published release and reviewed commit, ZIP, sidecar,
   hosted release-workflow attestation for that tag and both timestamped
   signatures and publisher identities **before execution**. Require a
   prerelease for RC10 and a non-prerelease for `v0.4.0`. Dispatch
   artifacts, drafts and source builds cannot enroll. Set `$bundle` to
   the verified extraction directory and `$tag` to the exact approved
   tag. Run individually; stop on any error or unexpected output:

   ```powershell
   $PSNativeCommandUseErrorActionPreference = $true
   $root = $env:TELEX_INSTALL_ROOT # isolated scope
   $entry = Join-Path $root "versions\$tag\telex.exe"
   $source = Join-Path $bundle 'telex.exe'
   & $source --json service verify-anchor
   # Fresh, empty isolated installation only. Skip for a staged transition.
   & $source --json upgrade --from $bundle --version $tag --root $root
   & $entry --json version
   ```

   Require the approved archive digest and matching installed hashes, build
   ID, manifest and `current_watcher`. Verify `bin\telex.exe` matches this
   CLI and resolves first on PATH. The private approval lasts 24 hours
   for enrollment, not for subsequent restarts. Refresh it only from the
   verified extraction in the same scope. It grants no permission to switch.
2. Confirm the endpoint is free, no task or enrollment remains and no
   handoff is pending. The daemon and any Watcher must be stopped. Verify
   the [stopped Watcher](#backout-and-later-rcs) including its registry
   identity and revision, zero in-flight attempts and zero pending sends
   (including removed watches). Prepare a new v2 record only if explicitly
   requested; never recreate an existing registry.
3. Choose each permission separately. By default the task has no trigger
   and supervises only messaging. Add `--recover-on-login` to **both**
   preview and install only if this user wants sign-in recovery. Add
   `--watcher-record <absolute-path>` to **install only** for an explicitly
   authorized, stopped, bundle-following Watcher. The record alone does
   not grant supervised startup.

   ```powershell
   & $entry --json service preview
   & $entry --json service install --experimental-windows
   & $entry --json service status
   ```

   Require the exact executable, `task: Disabled`, `fixed_anchor: true`,
   `allow_upgrades: false` and the expected `recover_on_login`. If a role
   must remain withdrawn, omit its enrollment or confirm `service watcher-stop`
   **before** enabling. Follow the [disabled registration checks](#check-the-disabled-registration).
   Only `service enable` authorizes initial startup. Verify authenticated
   readiness and each authorized role independently.
4. Sign-in can request only the previously enabled, running scope. It does
   not re-enable a task, reset retries, override `service stop` or restart a
   withdrawn Watcher. Demand remains available. `service disable` stops
   both roles and disables the trigger. To change trigger consent, disable,
   confirm exit, remove and enroll again. Verify actual bridge delivery and
   ACKs separately; no login, background task or receipt establishes attendance.

For maintenance see [offline transition and backout](#offline-transition-and-backout).

### Windows x64 RC trial

RC5 and RC6 target **Windows x64 only**. GitHub Latest stays `v0.3.2`.
Already enrolled on RC5 with `allow_upgrades: true`? Wait for the public
signed RC6 release, then follow [RC5 to RC6 and back](#rc5-to-rc6-and-back).
Do not repeat enrollment or replace the launcher.
Without upgrade consent, stay on your current version and keep your
portable or demand-only setup. The code can verify other eligible anchors,
but this trial starts only from RC5. Do not install portable RC6 or enroll
RC6 as the anchor for this procedure.

**Getting to RC5 requires downtime.** RC5 is the first anchor
for [managed upgrades](#managed-upgrade-and-recovery-gated-windows-preview):
an explicitly approved starting bundle for a later compatible signed release.
It cannot demonstrate that handoff alone. The same on-demand task can supervise both the
daemon and an explicitly enrolled Watcher. Neither installation nor login
starts the task. Closing Desktop need not stop monitoring, but a Watcher
cannot load a bridge or attend a conversation.
PowerShell lifecycle hooks remain enabled by default. On each Windows
trial machine [opt out explicitly](#windows-trial-hook-opt-out) before cutover.
Numeric `rc.N` builds on Windows x64 require explicit consent. The version
gate is not proof of origin. Stable releases remain portable by default.

Use a non-elevated PowerShell outside an agent. For bootstrap, download
[the RC5 ZIP](https://github.com/lossyrob/telex/releases/download/v0.4.0-rc.5/telex-v0.4.0-rc.5-x86_64-pc-windows-msvc.zip)
and its [SHA-256 sidecar](https://github.com/lossyrob/telex/releases/download/v0.4.0-rc.5/telex-v0.4.0-rc.5-x86_64-pc-windows-msvc.zip.sha256)
from the [RC5 release](https://github.com/lossyrob/telex/releases/tag/v0.4.0-rc.5).
Do **not** run `install.ps1` or `telex upgrade --version v0.4.0-rc.5`
before this procedure. An ordinary portable upgrade may replace the
launcher, drain a live daemon and select the candidate immediately.
First verify the Windows x64 ZIP and sidecar against the approved
source revision and the [published RC verification procedure](https://github.com/lossyrob/telex/blob/v0.4.0-rc.5/docs/developing/release-signing.md#verify-the-published-windows-rc).
Check both executables' signatures, timestamp and expected publisher profile
before running them. For a published tag also check the release attestation.
Use the matching x64 Visual C++ v14 runtime. Extract to a private directory
and set `$bundle` to that directory. The CLI's local installer does **not**
authenticate your source for you.

- **RC4, supervised or portable:** use the [RC5 cutover](#rc4-to-rc5-and-watcher-opt-in).
  Retain the verified [RC4 bundle and checksum](https://github.com/lossyrob/telex/releases/tag/v0.4.0-rc.4) for backout.
- **Older trials:** first reach and verify RC4. Follow each applicable
  tagged procedure in order: [RC1 (including failed registration) to RC2](https://github.com/lossyrob/telex/blob/v0.4.0-rc.2/docs/guide/src/guides/operating.md#rc1-to-rc2-and-watcher-opt-in),
  [RC2 to RC3](https://github.com/lossyrob/telex/blob/v0.4.0-rc.3/docs/guide/src/guides/operating.md#rc2-to-rc3-and-watcher-opt-in),
  [RC3 to RC4](https://github.com/lossyrob/telex/blob/v0.4.0-rc.4/docs/guide/src/guides/operating.md#rc3-to-rc4-and-watcher-opt-in).
  Never mix tags or skip a verification step.
- **Already selected portable RC5:** use [portable recovery](#already-selected-a-portable-rc).
  For an eligible portable stable installation use [Desktop maintenance](#existing-desktop-conversations);
  for a disposable comparison use the [isolated trial](#isolated-test-scope).

#### Windows trial hook opt-out

This procedure applies to `telex@telex` starting with RC2.
The [skill-only plugin](copilot-push.md#install-the-plugin)
registers no hooks, regardless of this variable.

For the trial account on **each machine**, record the previous User value
and set only Telex's hook switch. This affects all of that user's Windows
Copilot hosts with the updated plugin, not other users, Bash or other plugins.

```powershell
$previousHooks = [Environment]::GetEnvironmentVariable('TELEX_COPILOT_HOOKS', 'User')
[Environment]::SetEnvironmentVariable('TELEX_COPILOT_HOOKS', 'off', 'User')
$env:TELEX_COPILOT_HOOKS = 'off'
```

Save `$previousHooks` outside the shell for reversal. Refresh the Telex
plugin, not just the CLI: for an existing marketplace tracking the RC5
source run `copilot plugin marketplace update telex` then
`copilot plugin update telex@telex`. For an older pinned source, use the
[plugin installation steps](copilot-push.md#install-the-plugin) with
`lossyrob/telex#v0.4.0-rc.5` instead. Verify the installed `hooks.json`
checks `TELEX_COPILOT_HOOKS` before invoking Telex. An older or already
loaded plugin can ignore the switch. Keep existing local hook disables
in place until the refreshed plugin and environment are confirmed.

After saving work and coordinating downtime, fully quit Desktop (not just
its window) and restart the affected hosts from a refreshed environment.
Verify `$env:TELEX_COPILOT_HOOKS` is `off` in the new host and a prompt
does not invoke Telex through the hook. PowerShell can still run. Check
each original `copilot push-status`, resume only authorized missing
bindings and re-arm pull manually. Keep `watch-bridge` separate. Without
hooks, verify an unattended message remains unacknowledged until the
original recipient resumes and consumes it. Deferred pushes may be slower.

To reverse, restore the saved value (`$null` if originally absent) with
`[Environment]::SetEnvironmentVariable('TELEX_COPILOT_HOOKS', $previousHooks, 'User')`
and `$env:TELEX_COPILOT_HOOKS = $previousHooks`. Fully restart again and
confirm a lifecycle invocation in the host hook log.

#### RC4 to RC5 and Watcher opt-in

Use the same non-elevated account, default paths and PowerShell 7.4+.
This is **not a live managed upgrade**. Keep the original station intents,
profiles, addresses, sessions and databases. Follow the inventory, launcher
and credential checks in [Desktop steps 1-2](#existing-desktop-conversations)
for the actual owner (expect a verified registration for supervised RC4).
For managed upgrades, [decide Watcher enrollment and verify the anchor](#managed-upgrade-and-recovery-gated-windows-preview)
**before downtime**. A stopped but unenrolled default managed record bound
to this root blocks managed switches even with `allow_upgrades: true`.
Require explicit admission `1` in the predecessor's raw manifest. Save
the approved RC4 and RC5 **CLI** SHA-256 values as `$oldHash` and `$rcHash`
respectively, and the actual pre-staging launcher hash as `$beforeHash`.
Save the original task and Watcher enrollment, enabled/running intent
and any deliberate withdrawal for backout. Establish
the [maintenance barrier](#desktop-maintenance-barrier) across all clients.
Run commands individually; stop on any error or unexpected identity.

```powershell
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$root = Join-Path $env:LOCALAPPDATA 'telex'
$prior = 'v0.4.0-rc.4'
$tag = 'v0.4.0-rc.5'
$old = Join-Path $root "versions\$prior\telex.exe"
$entry = Join-Path $root "versions\$tag\telex.exe"
$launcher = Join-Path $root 'bin\telex.exe'
$record = Join-Path $HOME '.telex\watcher\installation.json'
$pins = @()
& $old --json service status
```

**Existing Watcher:** for one compatible, bundle-following managed v2
record, replace `$record` with its exact absolute path, including for a
non-default installation. Freeze clients, inspect with
`& $old --json watcher --record $record inspect`, save the registry ID,
file identity and revision. While the owner is running, save `list --all`
(including removed IDs), per-watch `show`, attempts, events, pending
operations and receipts privately. If already stopped, use the saved
inventory and exclusive `handoff-status` below. It reports counts and
revision, not individual cursors. Stop on missing evidence; do not restart
a withdrawn owner to collect it.
Preserve committed cursors in place; `stateHash` is a comparison, not a
restorable cursor. In **either direction**, stop for unresolved sends,
including on removed watches. Preserve the operation ID and payload; use
[receipt recovery](https://github.com/lossyrob/telex/blob/v0.4.0-rc.5/docs/watcher-runtime.md#recovery-decisions)
on the original owner, then inventory again. Never re-register or resend
to clear a pending operation. Set `$pins = @('--watcher-record', $record)`.
Do not recreate, edit or copy the registry. Never substitute a second
record, standalone program, pinned or external installation. Leave already
archived records and their databases alone. With **no record**, keep
`$pins` empty through selection.

**Supervised RC4 only:** disable the task through its pinned CLI, not
`daemon stop` or a direct shutdown of its supervised Watcher. Confirm
the exact task is disabled and the supervisor and both children are gone.

```powershell
& $old service disable
& $old --json service status
# Only after confirmed exit:
& $old service remove --restore-portable
& $old --json service status
```

Confirm removal of the task and registration and return to portable mode.
Stop on a partial registration or unknown owner. **Already portable RC4:**
skip service removal. For a separately running portable Watcher, stop only
its verified owner with the recorded Watcher executable and
`--registry <original-file> shutdown`. With a record, confirm `unowned`
and use the [stopped `handoff-status` check](#backout-and-later-rcs).
Require both `summary.inFlight: 0` and `summary.pending: 0`.
Reconcile the final revision and counts with the saved inventory. Stop
on an in-flight operation, interrupted switch or unexplained difference.

`watcher preflight` checks compatibility, not quiescence. Repeat the stopped
check before **each** offline switch, including backout. RC8 and earlier
CLIs, including RC4, lack the offline pending-send guard. Check
`& $entry rollback --help` on the verified versioned CLI: builds with the
guard describe pending sends and in-flight attempts under `--offline-from`.
When moving to a guarded bundle, invoke its verified versioned CLI directly
as the target on the way in and as the source on the way back. The switch
refuses a caller that is neither source nor target. For the historical
RC4/RC5 pair neither side has this guard; the manual checks are essential.

**Stage in portable mode.** Follow step 4 below with the saved hashes and
verified RC5 bundle. This local install does not add a managed receipt.
Never force, edit or reinstall a tag. Require `current` still names RC4,
the RC5 launcher and both staged executables match the approved hashes,
and both raw manifests have explicit admission `1`. With a record require
`& $old --json watcher --record $record preflight --version $tag` to pass.
Only if a verified **portable** daemon was running, drain that exact peer
once with `& $old --json daemon stop --drain` and confirm exit. Never
drain a late owner. With the endpoint free, use **the staged RC5 entry**:

```powershell
& $entry --json rollback --offline-from $prior --version $tag @pins
$selected = (& $entry --json version | ConvertFrom-Json).version.install
```

Require `current_tag` equal to `$tag`, `current_binary` equal to `$entry`
and a verified RC5 `current_watcher`. If moving an existing
record, require the same registry ID and revision and no runtime in the
switch report. Verify the record's unchanged registry path and file identity
and updated executable pins. On an interrupted Watcher switch, inspect `current` and
use `& $entry --json watcher --record $record recover` with the original
record before enrollment. Recovery follows `current`, never another switch.
To stay portable, skip enrollment and restore only authorized portable
operation and [attendance](#restore-desktop-attendance).

**New Watcher only:** when no current record or companion exists and the
operator wants monitoring, use the [RC5 bootstrap tool](https://github.com/lossyrob/telex/blob/v0.4.0-rc.5/telex-watcher/installation.ps1)
from the verified source checkout. Supply an existing named `$profileName`,
a new distinct send-only `$sender`, and the checkout's absolute `$tool` path.
Keep any retired registry in place. Use a new private registry path:

```powershell
& $tool -Action create -Managed -RecordPath $record `
  -TelexExecutable $selected.current_binary -WatcherExecutable $selected.current_watcher `
  -InstallRoot $root -WatcherRegistry (Join-Path $HOME '.telex\watcher-rc5\registry.sqlite') `
  -BackendProfile $profileName -Sender $sender -EnvironmentNames @('TELEX_HOME','LOCALAPPDATA')
$pins = @('--watcher-record', $record)
```

##### Enroll

Choose one mode. The commands below register a demand-only
service. For upgrade permission use the [upgrade-enabled preview and install](#managed-upgrade-and-recovery-gated-windows-preview)
**instead**. Keep `@pins` for both offline switches with a record. For
demand-only supervision, include it on the install line only with separate
Watcher enrollment consent. Omit it there for daemon-only operation.
Do not re-enroll a withdrawn role without renewed approval.

```powershell
& $entry --json service preview --existing-user
& $entry service install --experimental-windows --existing-user @pins
& $entry --json service status
```

##### Check the disabled registration

Require `task: Disabled` and the intended `allow_upgrades` value.
**Enrolling a Watcher sets its desired state to running.** If enrollment
is authorized but monitoring must remain stopped, run the following
**while the task is still disabled, before enabling it**:

```powershell
& $entry service watcher-stop
& $entry --json service status
```

Require the task to remain disabled and, under `managed.watcher`,
`verified: true`, `desired: false`, `startup_confirmed: false` and
`runtime_id: null`. Stop on any mismatch. This withdraws startup permission
without removing the role. Recheck those Watcher fields after daemon
enablement and each switch. Only with separate daemon startup approval:

```powershell
& $entry service enable
& $entry --json service status
```

After authorized startup check `authenticated` and `managed.supervisor_pid`.
For a Watcher authorized to run, check
`managed.watcher.verified`, `desired`, `startup_confirmed` and `runtime_id`.
Confirm `watcher --record <path> inspect` shows the intended owner and
registry. Compare the stopped inventory, accounting for new work since
restart. Restore [original attendance](#restore-desktop-attendance) only
for authorized stations. Leave withdrawn roles and paused watches alone.
Only for authorized monitoring, verify independent receipts and inbox rows with two disposable watches
after both registering clients exit; remove one test watch and check the
other still delivers. Leave existing watches intact. Check live turns
and ACKs separately. `service watcher-stop` suspends just monitoring;
only an authorized `service watcher-start` restores it. A damaged Watcher
does not require stopping healthy messaging.

Check `senderReady` and `productionReady`, not the membership `degraded`
flag alone. For a **new** PR watch, use the [retained helper instructions](https://github.com/lossyrob/telex/tree/v0.4.0-rc.5/telex-watcher/field-validation/github-pr).
Pin both Python scripts outside the worktree from the verified RC5 source
or an approved full SHA; neither the bundle nor the plugin contains them.
Pass the exact record, receiving address, GitHub CLI `--profile` and
`--account`. Keep normal cadence. Require a fresh committed scheduled read
and check delivery separately. Do not migrate or reset legacy watches.

**Backout to RC4:** follow [backout and later RCs](#backout-and-later-rcs)
including compatibility preflight, service removal if enrolled, the same
`@pins` for offline selection and signed launcher restoration. Compare
the original registry identity, latest stopped positions, paused states
and receipts against the saved evidence; verify individual positions
again after authorized startup. Restore the original RC4 plugin choice, hook
settings and matching bridge. Return a portable predecessor to portable operation.
For a previously supervised RC4 only, with approval, repeat the
[RC4 enrollment](https://github.com/lossyrob/telex/blob/v0.4.0-rc.4/docs/guide/src/guides/operating.md#rc3-to-rc4-and-watcher-opt-in)
using `$old`, **without** `--allow-upgrades`, for the originally authorized
roles. Restore the saved intent, not unconditional enablement. Recheck
delivery and attendance.

#### Existing Desktop conversations

Use this only for an approved maintenance window covering **all** stations
in the ordinary user scope. No new conversations are necessary. Keep the
original sessions, backend profiles, addresses, options and station intents.
Do **not** detach, stop stations, reassign addresses or reset intent files.
This is a change of daemon owner, not a live takeover of the old process.
An eligible signed `v0.3.1` installation can stage this RC directly; no
`v0.3.2` intermediate is required. Verify the actual installed version.
Do not assume an older bridge has a later startup hook.
If an earlier portable upgrade already selected the RC, stop here and
follow [portable RC recovery](#already-selected-a-portable-rc).
For upgrade-enabled supervision, [verify the RC5 anchor](#managed-upgrade-and-recovery-gated-windows-preview)
before downtime. The example in step 5 is demand-only.

1. **Inventory before touching the installation.** Before the maintenance
   window, inspect the selected predecessor's raw `versions\<tag>\manifest.json`.
   Require exactly one top-level `application_bootstrap_admission_version`
   with the JSON integer `1`. Check the staged target too if present.
   Do not infer this from the executable's version output. A missing key
   can support a verified **portable** client but not strict offline
   selection, enrollment or backout. Explicit zero, duplicated or invalid
   values are not probe-eligible. In either case stop **before draining**;
   see [legacy installation recovery](../getting-started/install.md#upgrade-from-v021).
   Never add or change the key yourself.

   If `.cargo\bin` appears first, [distinguish a PATH shadow from a
   different install root](watcher-replacement.md#identify-the-installation)
   before changing anything. Check `Get-Command telex -All`
   and the versioned root's `current` selector in the operator shell and
   the original hosts. Require the standard user paths below,
   no custom home/config/run/install overrides, the same portable selection,
   and no prior service index, registration, orphan or handoff. Record the
   current tag, build, original launcher hash and signature. Preserve a
   different local launcher as inert evidence, not the default backout
   executable. Verify the selected predecessor's publisher, timestamp,
   executable digest and source independently. Stop if the older launcher
   has a local-only behavior that the signed predecessor lacks. Retain both
   version directories. Do not run GC or run unknown bytes. Set `$old`
   to the verified selected executable as in step 4. Use `& $old --json
   version` and `& $old --json daemon status` to confirm the original state.
   A launcher can dispatch to a signed selection without itself being signed.
   Keep a private list of each original session, backend, address, intent
   generation, options and lease; exclude quarantined, revoked, detached
   or transferred intents and confirm these remain unchanged throughout.
2. **Verify clients and credentials.** Hooks must resolve the expected
   launcher first. A fixed path to an older CLI, an old background waiter
   or a stale launcher can still start a portable owner outside the new
   contract. Plan the [maintenance barrier](#desktop-maintenance-barrier)
   below. Do not kill processes to release a lock.
   A matching 0.3.1 plugin already speaks bridge protocol 2; keep a working
   loaded bridge. Its module lacks the 0.3.2 Windows startup notification.
   An on-disk hash or a CLI upgrade is **not** proof of loaded code.
   Check every profile for `password_env` (unsupported even if unused).
   For Entra CLI, verify the same user's noninteractive sign-in, applicable
   access and `az` resolution outside the shell. Verify actual backend
   access again under the scheduled owner. In the same non-elevated
   user's clean shell verify `Get-Command az` and the intended identity.
   For **each** existing PostgreSQL profile and address, invoke the verified
   old versioned CLI directly (not an unverified launcher):

   ```powershell
   & $old --backend $profileName --address $stationAddress --json status
   ```

   Require the intended backend, live lease and original member. For a push
   station require `station_health: "attended_push"` and
   `push_registered: true`; record pull coverage separately.
   This v0.3.1 status command queries the store and an existing daemon.
   `copilot push-status` is not a v0.3.1 command and requires the recipient
   session on the RC. Do not print tokens. Neither the shell check nor a
   successful enable proves scheduled access; require delivery through the
   actual scheduled owner. Never copy shell credentials into a task.
3. **Resolve Watcher first.** Check all explicit records as well as the
   default. For a stopped bundle-following v2 record use [the RC5 record
   procedure](#rc4-to-rc5-and-watcher-opt-in) and pass `@pins` on both offline
   selection and backout. Otherwise require no remaining default record,
   pending handoff or legacy client sharing the scope. For active external
   watches on portable v0.3.1 or v0.3.2, **switch to the
   [replacement runbook](watcher-replacement.md) now**. It tells you when
   to return to step 4. Stop for other active external versions. For retired work only,
   see [parking a retired external Watcher](#parking-a-retired-external-watcher).
   With no existing record
   use `$pins = @()`. Do not just move a live record.
4. **Stage without selecting.** Run each command separately. Inspect the
   result and stop on any error, unexpected warning or change of ownership.
   Use the recorded tag, not the mutable `previous` pointer. Set `$prior`
   from the verified inventory, for example `v0.3.1`. Invoke the selected
   executable directly so this call does not hold the launcher open. Set
   `$oldHash` and `$rcHash` from the **independently approved executable**
   SHA-256 values, not the ZIP hashes. Before staging, record `$beforeHash`
   from the original launcher. Keep `$prior`, `$bundle`, `$oldHash`,
   `$rcHash`, `$beforeHash` and the private inventory outside Desktop.
   Establish the maintenance barrier and keep it through enable or backout.

   **Re-enter from a fresh independent terminal:** as the same user,
   restore those five values from the saved inventory (never recalculate
   `$beforeHash` after staging). Verify no `TELEX_*` overrides or inherited
   agent identity (the trial hook opt-out is allowed), then run just this
   path and hash block. Inspect the
   selector, registration and task before choosing the recovery step.

   ```powershell
   $root = Join-Path $env:LOCALAPPDATA 'telex'
   $tag = 'v0.4.0-rc.5'
   $old = Join-Path $root "versions\$prior\telex.exe"
   $entry = Join-Path $root "versions\$tag\telex.exe"
   $launcher = Join-Path $root 'bin\telex.exe'
   if ((Get-FileHash -LiteralPath $old).Hash -ne $oldHash) { throw 'Unexpected predecessor' }
   if ((Get-FileHash -LiteralPath (Join-Path $bundle 'telex.exe')).Hash -ne $rcHash) { throw 'Unexpected candidate' }
   ```

   **First staging only**, with the predecessor selected and RC tag absent.
   If the verified RC is already staged after portable recovery, skip this
   block and use the launcher refresh below. Never overwrite an installed tag.

   ```powershell
   if ((Get-FileHash -LiteralPath $launcher).Hash -ne $beforeHash) { throw 'Launcher changed' }
   & $old --json upgrade --from $bundle --version $tag --no-switch
   ```

   **`--no-switch` can replace the launcher.** Recheck `current`, the
   complete installed bundle, and both `$entry` and `$launcher` against
   the signed candidate hash. Verify `& $entry --json version` reports
   the expected build. If staging fails or the launcher is stale, **do
   not drain**. A mapped launcher can leave an immutable staged version
   with exit 0 and a warning. Do not repeat staging, use `--force` or
   overwrite the tag. For a fully verified staged RC, if only the launcher
   needs refreshing and the blocker is gone, run:

   ```powershell
   & $entry --json service refresh-launcher --version $tag --expect-current $prior `
     --expect-sha256 $beforeHash --source-sha256 $rcHash
   if ($LASTEXITCODE -or (Get-FileHash -LiteralPath $launcher).Hash -ne $rcHash) { throw 'Launcher not ready' }
   ```

   This does not switch versions. Check the launcher signature and verify
   `& $launcher --json version` still dispatches to `$old`. Never change a
   hash argument to accommodate unexpected bytes. On any unresolved
   failure use the backout and restore original attendance, **even before
   drain**. Keep the verified standalone RC available outside the install.
5. **Switch once, offline.** Before any drain, recheck **both** raw
   manifests (`$old` and `$entry` directories) for explicit admission `1`
   as in step 1. Stop if either fails or has changed. Recheck quiescence,
   then run the following individually. Require authenticated drain and exit
   of the identified portable owner (if running), then a matching selector.

   ```powershell
   & $old --json daemon stop --drain
   & $entry --json rollback --offline-from $prior --version $tag @pins
   ```

   For monitoring or upgrade permission, continue at [Enroll](#enroll)
   instead of the daemon-only example below. Require a successful preview
   before installing. Do not enable twice.

   ```powershell
   & $entry --json service preview --existing-user
   & $entry --json service install --experimental-windows --existing-user
   & $entry --json service status
   ```

   `--offline-from` checks the original selection and reserves the endpoint
   during publication. It **never** drains, starts or reconciles a late
   owner. Do not substitute ordinary rollback (which may do all three)
   or `--skip-drain`. Enrollment competes for the endpoint again. If an
   older hook wins either gap, leave the peer alone, inspect the actual
   selection and index, and return to the operator for another coordinated
   drain or backout. Do not loop. An unconfirmed registration requires
   inspection and cleanup with the pinned CLI before any switch.
6. **Activate and verify.** Only after status shows the expected disabled
   registration, run `& $entry service enable`. Require an enabled verified
   task, authenticated daemon and live supervisor. Only now release the
   barrier, reopen the same sessions if closed and
   [restore attendance](#restore-desktop-attendance).
   Check each originally attended station with `telex --backend <profile>
   --address <address> --json status`. Require its original session, a live
   lease on this daemon, `attended_push` and `push_registered`. A new owner
   may legitimately have a new epoch. Send a separate nonce to **each**
   station from another attended sender and verify a pushed turn and its
   matching ACK after idle as below. Do not reattach healthy members.
   Even healthy members need their host watches verified. For an absent
   binding, verify ownership and intent before [resuming and, if necessary,
   reloading the same session](copilot-push.md#refresh-an-existing-session-bridge).
   Recheck every binding sharing a refreshed module. Do not claim recovery
   for a dormant or quarantined session. Test a full Desktop exit only
   under the [separate field protocol](#full-desktop-exit-field-test).

#### Backout and later RCs

For every RC leg, [inventory versioned detector commands](watcher-installation.md#maintain-versioned-detector-commands)
alongside the record pins, including paused and terminal watches. A selector change
does not rewrite `registration.command`. Keep the referenced binaries and
check alert-detector support before switching; a rollback target may lack
`detect-failures`. After each leg, recheck the selected executable and
verify a fresh committed observer attempt on the expected registry.

**Check the actual selection before disabling or removing anything.**
`$entry` is the pinned RC5 service CLI, not necessarily the selected CLI.
Read `current` and, if enrolled, `& $entry --json service status`. Verify
the selected bundle and launcher before comparing the launcher's
`--json version` with that selection. A managed switch to RC6 leaves
`bin\telex.exe` at the **RC5** hash (`$rcHash`), even while RC6 runs.
Do not use the launcher hash or `previous` to infer the selection.

If a compatible RC6 is selected, **keep enrollment**. First use the
[managed rollback](#rc5-to-rc6-and-back)
to return to RC5: with healthy supervision and fresh guard and Watcher
checks, run `& $launcher --json rollback --version v0.4.0-rc.5`.
Require an authenticated result, RC5 selected, no pending switch, the
correct Watcher pins and fresh attendance and delivery evidence. For an
unhealthy scope use managed recovery, not this live command. Stop for
operator recovery if a verified RC5 return is not possible. Never start a
known-bad version or remove enrollment to bypass a refusal.

Before interrupting either owner for a switch, recheck the source and
destination raw manifests as in step 1. If either
fails, stop the switch and seek operator recovery. This does not prevent
emergency withdrawal. Re-establish the maintenance barrier. If `current`
already names `$prior`, skip to launcher restoration. Stop on any unexpected tag.

**Before disabling RC5**, identify the exact record (default or explicit)
and original registry. With no Watcher record use `$pins = @()` and skip
the Watcher-specific steps, not service removal. Otherwise
verify both bundles, the record and companion hashes, registry identity
and absence of a pending handoff. Save the inventory of watches, cursors,
pending sends, receipts and revision. Run the read-only compatibility check:

```powershell
& $entry --json watcher --record $record preflight --version $prior
```

- **Compatible Watcher target (including RC4):** require successful preflight.
  Set `$pins = @('--watcher-record', $record)` even for a newly created
  or withdrawn role. The stopped record will follow the selector.
- **v0.3.0 through v0.3.2:** the old Watcher lacks `handoff-info`. Expect
  `handoff-incompatible` with `candidate has no compatible Watcher handoff
  metadata`. Do **not** pass the record to rollback. Prepare the parking
  procedure below and set `$pins = @()`. If the shell stops on nonzero
  exit, inspect the JSON before continuing. Never treat any other error
  as evidence of this known incompatibility.

If registered, use the intact pinned **RC5** `$entry`, never RC4, for
`service disable` and `--json service status`. Require a disabled task
and confirmed exit of the supervisor and both roles. If an interrupted
managed switch needs `service settle`, run it from that same entry after
exit, then recheck selection, pins and status before continuing. Stop on
an unresolved transition, partial registration or unknown owner. Only
with RC5 confirmed, run `& $entry service remove --restore-portable`
and verify task and registration removal. RC4 cannot read the
upgrade-enabled registration.
For a portable Watcher, stop only its verified owner. Set `$watcher` and
`$registry` to the verified record's `watcherExecutable` and `watcherRegistry`
paths. Confirm the stopped state:

```powershell
& $watcher --json --registry $registry --install-root $root handoff-status --record $record
```

Require `runtimeId: null`, `summary.inFlight: 0`, `summary.pending: 0`,
the same registry ID and a reconciled inventory. Keep the database,
sidecars and all history in place.

**Only for a v0.3.x target:** freeze every launcher and confirm exclusive
access to the stopped registry. For a default v2 record, move
`installation.json` first, then its `installation.ps1` companion to a
new owner-private directory on the same volume, without overwriting.
Verify both hashes. Do not move the enclosing directory or any registry.
For a non-default explicit record, leave the verified pair in place,
unused and still pinned to RC5. Require no default record or handoff
marker in either case. Do not run the old Watcher against the RC5 registry.

For portable RC5, drain only the originally verified portable daemon if
running (`& $entry --json daemon stop --drain`) and confirm exit. Do not
drain a late peer.

With the endpoint free, recheck `current` equals `$tag` (`v0.4.0-rc.5`).
`--offline-from` requires the actual selected source tag and a versioned
trial CLI that is **the source or target**. RC5 is eligible here as the
source, not by virtue of service enrollment. It cannot switch RC6 directly
to RC4. Run `& $entry --json rollback --offline-from $tag --version $prior @pins`
(`$prior = 'v0.4.0-rc.4'` for RC4; no Watcher arguments for v0.3.x).
Verify `current` now names `$prior` and any switched record follows it. Restore the signed
predecessor as both launcher and selector, **not** an unsigned local backup.
Use the verified extracted **RC5** `$bundle` for launcher recovery even
if staging was incomplete. Never substitute RC6 bytes or add a new hash
to the allow-list.

```powershell
$repair = Join-Path $bundle 'telex.exe'
if ((Get-FileHash -LiteralPath $repair).Hash -ne $rcHash) { throw 'Unexpected recovery binary' }
$observed = (Get-FileHash -LiteralPath $launcher).Hash
if ($observed -notin @($beforeHash, $rcHash, $oldHash)) { throw 'Unknown launcher' }
& $repair --json service refresh-launcher --version $prior --expect-current $prior `
  --expect-sha256 $observed --source-sha256 $oldHash
if ($LASTEXITCODE) { throw 'Launcher restore not confirmed' }
if ((Get-Command telex).Source -ne $launcher -or
    (Get-FileHash -LiteralPath $launcher).Hash -ne $oldHash -or
    (Get-AuthenticodeSignature -LiteralPath $launcher).Status -ne 'Valid') { throw 'Check PATH and signature' }
& $launcher --json version
```

Confirm the predecessor publisher, selected tag, `current_exe` and build ID.
If locked, missing or unverifiable, stop for manual repair. For replaced
active watches, [restore the original consumers and reconcile deliveries](watcher-replacement.md#back-out-and-reconcile-deliveries)
before resuming anything. Otherwise restore only the predecessor's
[retired external pair](#parking-a-retired-external-watcher) if applicable
and authorized. For an RC4 predecessor, [restore its original roles](#rc4-to-rc5-and-watcher-opt-in).
**For v0.3.x only, keep any RC5 pair parked or inactive.**
To re-enter RC5 from v0.3.x, park any restored external pair again, verify
the retained bundles and refresh the RC5 launcher. Drain the identified
portable daemon as in step 5 if running. Select RC5 offline
without Watcher arguments. Only then restore a parked RC5 companion first
and its record last to empty original paths. For an explicit record use its
unchanged path. Verify both hashes, registry identity, revision, retained
work and unowned status before any fresh enrollment. Never run `create`
again or replay the old registry from backup.

If the original portable peer was drained and it is
safe to resume, run `& $old --json daemon reconcile` in the original context.
Do not start a duplicate peer or reverse deliberate withdrawal. Release
the barrier only once the original verified setup is ready. Complete
[attendance recovery](#restore-desktop-attendance) on **every** exit path.
Never roll back a database to undo a CLI switch. Use offline maintenance
for a demand-only registration or incompatible release. For eligible
enrollments see [managed upgrade and recovery](#managed-upgrade-and-recovery-gated-windows-preview).

### Offline transition and backout

**This ends supervision.** An RC5 or RC6 task entry cannot accept stable
or another RC series, even after a managed switch to a later 0.4 RC. If
you need supervision, keep the verified trial. Do not install over it or
remove enrollment to bypass a refusal. RC5 cannot stage IPC 1.8 even
with `--no-switch`. Use an isolated scope for [verified Windows enrollment](#verified-windows-enrollment)
instead. A portable return does not restore the original task. Fresh RC5
enrollment requires separate verification, consent and support for that
exact release; it is not part of this procedure.

1. Before approving downtime, independently verify both complete releases,
   including publisher, signatures, checksums and workflow attestations.
   Require a qualified reverse path for the exact pair and registry.
   Retain the original entry, launcher hashes, role intent and backups.
2. Resolve any [interrupted switch](#interrupted-switch-and-offline-recovery)
   first. If another version is selected, return to the verified anchor
   under enrollment. Follow the [RC5 exit barrier](#rc9-offline-maintenance)
   for the inventory, withdrawal, confirmed exit and removal with the pinned
   entry. Stop at verified portable RC5. Do not continue without separate
   approval for a portable transition.
3. For an approved **portable** 1.7 or 1.8 pair use the
   [offline maintenance checks](#rc9-offline-maintenance) on both legs
   with the verified RC10 or stable destination in place of RC9. No direct
   transition from 1.6 or earlier. Verify the destination anchor before
   downtime. Stage from the original CLI with `upgrade --from $bundle
   --version $tag --no-switch` once. Require the documented files-only
   notice. Verify the destination launcher hash,
   the unchanged selection and explicit bootstrap admission on both sides.
   Require a free endpoint and successful preflight of the exact stopped,
   bundle-following Watcher record, if present. Require zero pending sends
   and in-flight attempts, including removed watches.
4. Run `rollback --offline-from <selected-RC> --version <destination>`
   from the **new versioned CLI**, as target on entry and source on
   return. Pass
   `--watcher-record <record>` in both directions if moving a record.
   Before backout from a new enrollment, use its pinned entry to disable,
   confirm both exits and `service remove --restore-portable`. Reverse
   the tags from the new executable. After return or abandoned staging,
   restore the original launcher with the new CLI's hash-guarded
   `service refresh-launcher` as in RC9 maintenance.
   Never use `previous` to infer the direction.
5. Verify the selector, launcher, registry identity, revision and pins
   before restoring only authorized portable operation and
   [attendance](#restore-desktop-attendance). A return to the RC is
   still portable; re-enrollment requires fresh approval. If a switch
   is interrupted, inspect `current` and the handoff marker. Use
   `watcher --record <path> recover` with the original record before
   any further switch. Never roll back a database. Stop on uncertain
   ownership or evidence.

#### Already selected a portable RC

An ordinary portable upgrade does **not** enroll the service. To remain
on the portable RC, no cutover is required. For the IPC 1.7/1.8 boundary
use only [RC9 offline maintenance](#rc9-offline-maintenance), not ordinary
upgrade or rollback. An unversioned `telex upgrade`
requests stable Latest, even when it is older. For an ordinary portable
return to a verified compatible installed tag, coordinate the drain and
use `telex rollback --version <prior>`; it does not restore launcher bytes.
For the service trial after a portable RC5 upgrade, **return to the
verified predecessor first**. Do not enroll in place, even after
`verify-anchor`. This procedure requires a known backout path. For RC4
itself already selected portably, use its [tagged recovery procedure](https://github.com/lossyrob/telex/blob/v0.4.0-rc.4/docs/guide/src/guides/operating.md#already-selected-a-portable-rc)
if seeking RC4 enrollment; otherwise use it as the verified portable
predecessor for RC5. Never treat a tag as its own predecessor.

1. From an independent terminal, reconstruct the private inventory and
   step 4 variables **without staging**. Use the independently verified
   pre-upgrade tag for `$prior`, not a guess from `previous`. Confirm
   RC5 is selected and `$prior` is RC4 or an eligible stable predecessor.
   If the upgrade skipped intermediate RCs or the predecessor is
   unverifiable, stop for operator recovery. Use the verified `$entry` (not `$old`) for the
   status checks in steps 1-2. Require explicit admission `1` in both
   raw manifests **before any drain**, no registration or interrupted
   handoff, and no remaining Watcher conflict. A key-absent portable RC
   cannot use this procedure. Require the expected peer and live leases
   if online. If confirmed offline, use the saved station inventory and
   verify no ownership transfer or deliberate withdrawal; do not claim
   live attendance until it is restored. Without the original launcher
   hash, accept only a verified `$rcHash` or `$oldHash` match and use
   `$beforeHash = $oldHash` for the recovery allow-list. Do not trust an
   unknown hash by recording it as the original. Stop on any ambiguity.
2. With downtime approved, follow [Backout and later RCs](#backout-and-later-rcs)
   once, from the maintenance barrier through Watcher preflight, stopped
   registry checks, portable drain (only if running), offline selection,
   signed launcher restoration and attendance. A late owner is a refusal,
   not permission for a second drain.
3. Verify the signed predecessor, original stations and fresh
   delivery before a new attempt. Begin again at step 1 with a new inventory
   and the restored signed predecessor's hash (`$beforeHash = $oldHash`).
   The RC remains staged: verify the full bundle and refresh only its
   launcher in step 4, without repeating `upgrade`.

#### Desktop maintenance barrier

Run the cutover from an independent non-elevated terminal with the approved
signed binaries and a private copy of this runbook. It must not depend on an
agent conversation staying alive. Before any change, record each binding's
authorized watch or wait, original shell ID, PID/start time, image, parent
launcher, backend and remaining timeout. Check every original session's own
task list, not just `daemon status`: bridge watches are not pull waiters.

**Operator Station can restart the daemon when it reconnects.** Before
disabling or draining the owner, coordinate with everyone using Station
in this scope. With their consent, choose **Quit Station (stop attending)**
from the tray and confirm exit. Closing the window leaves Station attending
in the tray. Keep it closed until the verified cutover (including any
enrollment and authorized startup) or backout is complete and the barrier
is released. If a full exit cannot be authorized or confirmed, defer.

Arrange a quiet period across **every affected Desktop session**. Pause
automations, scheduled prompts, new turns and hook-producing activity with
the owners' approval. Let current turns and their turn-stop hooks finish.
Do not open retired sessions, reload extensions or trigger session-start
hooks while the barrier is held. A turn-stop or session-start hook can
launch a late portable daemon. A quiet task list is not a lock. If any
activity resumes, recheck ownership before continuing.

Only the **owning session**, with explicit maintenance approval, may stop its
identified `copilot watch-bridge` or wait using its own task handle. Let
in-flight deliveries finish. Preserve receipts and note any unacknowledged
message. Do not use `station stop`, `copilot detach`, PID guessing or a
process-name kill. A completion may wake a hook: wait for it to finish and
recheck the inventory, including any launcher parent. Abort if a task cannot
be identified, a client re-arms, or another writer is active.

If individual quiescence cannot be guaranteed, a **separately approved**
orderly Desktop exit can close the hosts together. First save work and
handoff to the independent operator. Check shutdown and hook effects,
including any withdrawal, and recheck remaining jobs; a Desktop exit does not
prove all tasks stopped. Never close Desktop automatically or assume its
session-end behavior preserved every binding. Defer if the operator cannot
verify these conditions.

**SessionEnd exception:** v0.3.1 may record `SessionEnd` during a full
exit. Only if the binding was live in the pre-exit inventory, the withdrawal
is attributable solely to that approved maintenance exit, and the same
session still owns and explicitly wants it, authorize that original session
to run `telex --backend <profile> --address <address> copilot resume` with
all original options after the barrier is released. Verify the bridge,
lease and replacement watch. Never undo an explicit detach, deliberate
stop, handoff or ambiguous withdrawal. Do not recreate a conversation.

#### Restore Desktop attendance

On success, backout **and pre-drain failure**, return to the original
sessions on the verified selection. No new conversations. Recheck saved
authority and intent before any action. Do not resurrect an intentionally
stopped, detached, revoked, quarantined or transferred station. If the
original watch is healthy, retain it, including after verified managed
succession. A suspended guard is not a stopped guard. Confirm the original
watch has ended before replacing it; `attended_push` alone is insufficient.
Manual recovery restores attendance but fails the continuity criterion.

Before arming on v0.3.2 or later, verify the loaded bridge and live binding
with `copilot push-status`. On v0.3.1, use the original backend and address
with `$old --json status` as in step 2. Require the original member, live
lease, `attended_push` and `push_registered: true`, then verify the guard's
own authenticated banner.
For an isolated [warm bridge replacement](copilot-push.md#warm-replacement-before-guard-startup)
use that procedure instead of starting a second guard. A daemon change
is not a warm replacement.
For each authorized push binding whose watch ended, have the **recipient
session** start exactly one replacement
[unlimited bridge watch](copilot-push.md#keeping-a-windows-desktop-push-station-attended)
with its own approved detached PowerShell task. In the original host,
verify `current`, the selected manifest and executable against that
version's approved hashes. Set `$selectedExe` to the verified
`version.install.current_binary` from `telex --json version`. Require
that exact versioned path and build to match the healthy authenticated
daemon; stop on any mismatch. A new guard authenticates its own image.

- With RC6 selected, use `versions\v0.4.0-rc.6\telex.exe` under the
  verified root, **not** `$entry`. Keep the RC5 `$entry` for service
  recovery and leave the RC5 launcher unchanged.
- With RC5 selected, use the verified RC5 `$entry`. After offline backout
  or pre-drain recovery on the original predecessor, use the verified `$old`.

The launcher remains first on PATH for hooks and normal commands. For the
long-running watch only, invoke the identical selected version directly
so a waiting launcher parent does not keep `bin\telex.exe` mapped:

```powershell
& $selectedExe --backend <profile> --address <address> copilot watch-bridge
```

Use the original scope; omit `--backend` for implicit SQLite. Require a new
PID, `Watching authenticated push bridge PID ...`, a retained shell handle,
and one live watch. A timed watch or a station not previously authorized
for unattended monitoring needs explicit consent; never extend it silently.
An external terminal cannot supply the host's session-retention guarantee.
For pull, check the original inbox, ACK and deduplicate any completed
delivery, then restore only the original authorized wait or prepare a
new [single-shot fallback](copilot-push.md#fallback) in the same session.
Never run a pull waiter alongside push.

Let each receiver go idle beyond the observed host retirement interval,
then send a new nonce from a peer. Require a distinct pushed turn and
explicit matching ACK per recipient, unchanged daemon and supervisor
where managed, and the expected session and lease. Repeat after backout.
If idle duration or a delivery is unobserved, mark coverage unconfirmed.
If recovery is incomplete, report the exact outstanding binding privately.
Resume authorized automations only after checking coverage. Signing and
packaging establish artifact identity, not these field results. Record the
two original stations' idle push and ACK outcomes separately for forward
and backout trials. A successful archive or offline rehearsal proves neither.

#### Full Desktop exit field test

This is a separately approved test **after enable and initial recovery**,
not part of signing or permission to close anyone's Desktop. Use an
independent terminal and another authorized PostgreSQL sender that will
remain available. Record each recipient's original binding and watch.

1. Record `instance_id` from `& $entry --json daemon status` and
   `managed.supervisor_pid` and `authenticated` from `& $entry --json
   service status`. Verify the supervisor's image, PID and creation time
   and the unique child running the selected daemon image. Record the
   child's PID and creation time separately; the supervisor PID is **not**
   the daemon PID. If identity is uncertain, the test is inconclusive.
2. With approval, exit Desktop fully. Do not stop the service or sign out.
   Confirm the host exited. From the independent terminal repeat the
   identity checks and direct PostgreSQL status queries. Require the same
   instance, supervisor and daemon processes. From the independent sender,
   send a distinct nonce to **each** original address while Desktop is
   closed. Save the message IDs. A durable send is not a pushed turn.
3. Reopen Desktop and the original sessions. Recheck those same identities.
   Observe whether each closed-interval message produces a turn before
   any prompt or repair. Record prompt, reload and explicit resume separately;
   apply the `SessionEnd` rule above. Require receipt and a matching ACK
   per message, restore authorized watches and repeat the idle nonce test.
   Queued delivery after reopen is not wake while closed. A changed daemon
   is recovery, not survival. Repeat the actual two-station delivery and ACK
   checks on portable backout without expecting the managed owner to remain.

#### Parking a retired external Watcher

Only a verified external schema-1 **installation record** with no remaining
work is eligible. It may point at a newer registry schema. Freeze registration
and all independent launchers. Inventory additional explicit or archived
records by registry identity. A differently named preserved record and tool
are not proof of a second owner, nor proof there is no scheduled consumer.
Leave confirmed archives alone. If a specific record may still launch an
older client, identify it privately and stop the cutover until the owner
confirms it is archival or independently isolates that consumer.
Pin the original record, companion, Watcher,
registry file identity, runtime ID and process creation time. Verify the
tool and program hashes independently. Use the exact approved Watcher with
`--registry <original-file> --json status` and `list --all`; do not invoke
an unverified helper or rely on `list --active` alone. Preserve a verified
backup and inventory of IDs, states, committed sequences, cursors and receipts.
Stop on any nonterminal watch (including paused or blocked), active attempt,
unresolved send, identity change, unsupported state or unaccounted consumer.

With separate shutdown approval, recheck that inventory and use the same
Watcher and registry with `shutdown`. Verify the exact process exited.
Require exclusive access to the original registry file. Compare the stopped
inventory with the snapshot before moving anything, including all receipts
and outstanding operations. On any change or new work, abort. Preserve the
original database and all sidecars **in place**. While holding exclusion,
archive only `installation.json` then its verified `installation.ps1` in a
new owner-private directory on the same volume, without overwriting files.
Verify both hashes, confirm no replacement record or owner, and keep all
legacy launchers stopped. Do not convert the registry or recreate watches.

For backout, require unchanged, unowned registry evidence, intact archive
hashes and empty destination paths. Restore the companion first, the record
last. If interrupted, inspect each pin before completing either direction.
Preserve any pre-existing selector drift: do not start a legacy owner unless
the original pins and selected build match and the operator authorizes it.
For active monitoring, follow the separate [external Watcher replacement
procedure](watcher-replacement.md) instead of treating it as retired.

#### Isolated test scope

Use a clean account for the disposable comparison, **not** an existing
Desktop process. Do not move other conversations into this test environment.

```powershell
# Fresh shell only. Use a new private local directory, never the normal root.
$ErrorActionPreference = 'Stop'
if (Get-ChildItem Env: | Where-Object Name -Match '^(TELEX_|COPILOT_)') { throw 'Use a clean non-agent shell' }
$base = Join-Path $env:LOCALAPPDATA ('telex-rc-' + [guid]::NewGuid().ToString('N'))
if (Test-Path -LiteralPath $base) { throw 'Trial directory already exists' }
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User
$acl = [Security.AccessControl.DirectorySecurity]::new()
$acl.SetOwner($sid)
$acl.SetAccessRuleProtection($true, $false)
$acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
    $sid,'FullControl','ContainerInherit,ObjectInherit','None','Allow'))
if ($PSVersionTable.PSEdition -eq 'Desktop') {
    $null = [IO.Directory]::CreateDirectory($base, $acl)
} else {
    $null = [IO.FileSystemAclExtensions]::CreateDirectory($acl, $base)
}
# To re-enter in a clean shell, set $base to the retained absolute private
# directory and repeat the following block through $entry. Never reinstall.
$env:TELEX_INSTALL_ROOT = Join-Path $base 'install'
$env:TELEX_HOME = Join-Path $base 'home'
$env:TELEX_RUN_DIR = Join-Path $base 'run'
$env:TELEX_CONFIG = Join-Path $base 'config.toml'
$env:PATH = (Join-Path $env:TELEX_INSTALL_ROOT 'bin') + ';' + $env:PATH
$entry = Join-Path $env:TELEX_INSTALL_ROOT 'versions\v0.4.0-rc.5\telex.exe'
$base # Retain this path and these process-only settings for removal.
& (Join-Path $bundle 'telex.exe') upgrade --from $bundle --version v0.4.0-rc.5 --root $env:TELEX_INSTALL_ROOT
if ($LASTEXITCODE) { throw 'Trial installation failed' }
& $entry --json version
& $entry --json service preview
```

Confirm the build ID, selected path, `bin\telex.exe` hash and
`Get-Command telex` resolution match the verified CLI. The preview must report the exact
selected executable and `on_demand`. The parent directory must be owner-private;
all four paths above must be siblings. Do not use a shared store or redirected
paths. A profile with `password_env` anywhere in this config blocks enrollment.

Before enrollment, for a PostgreSQL comparison use an authorized empty
schema and `telex backend add trial --postgres <password-free-URL> --entra
--schema <schema>`. Have the schema owner run `telex init --backend trial`
before using the least-privileged runtime role. Never reuse production data.

For demand-only supervision run `& $entry service install --experimental-windows`
only with operator approval. For [upgrade permission](#managed-upgrade-and-recovery-gated-windows-preview)
instead, verify the anchor in this isolated scope, then use the upgrade-enabled
preview and install without `--existing-user`. Check `& $entry --json service status` for a **disabled** task
before running `& $entry service enable` separately. Stop on any failure.
Verify `entry_verified`, `authenticated`, `task: Enabled`, desired `running`
and a live supervisor. Preserve the original executable and its manifest.
On a disposable desktop, run the optional [native job test](https://github.com/lossyrob/telex/blob/v0.4.0-rc.5/docs/design/daemon.md#25-native-owner-qualification-and-macos-handoff)
separately, not alongside this trial.

**Live PostgreSQL push is a separate test.** Use a new, authorized database
or dedicated empty schema with a least-privileged test role. Configure a
[named profile](postgres.md) in the trial config. Verify a noninteractive
credential source from the scheduled user's context after restart, not just
the launching shell. Use an approved absolute-path credential provider or
an available Entra identity; do not embed passwords or rely on shell tokens.
Do not change guest egress for this test.

Use a clean test account with no other Telex plugin. Check out the reviewed
source matching the binary's build ID separately; set `$plugin` to its
absolute `copilot\plugin` directory. Verify `plugin.json` reports `0.4.0-rc.5`.
`service enable` has **already started** the daemon. To prove on-demand
startup, sign out and back in on the disposable desktop only. Re-enter the
trial environment. Require `activation_due`, enabled/running intent, no
supervisor and no authenticated peer before the first attach. In two
fresh shells with the same trial settings, check `Get-Command telex -All`
and `telex --json version`, then launch `copilot --plugin-dir $plugin` in each.
This loads the plugin for the invocation; it does not replace an installed
plugin. Enable `/experimental` extensions in Copilot CLI. If that option
is unavailable or duplicate hooks are active, stop. Check `$env:TELEX_HOME`,
`Get-Command telex` and `telex --json version` inside each host before attach.
The bridge resolves `TELEX_INSTALL_ROOT\bin\telex.exe`; hooks use PATH.
Existing Desktop sessions do not inherit these overrides. Do not replace
their launcher, refresh their plugins or count them as RC participants.
In A, then in B,
use `telex --backend trial --address <unique-test-address> copilot attach --copilot-bridge`
and [load and verify the bridge](copilot-push.md#bind-and-provision-the-bridge).
Verify the supervisor starts after A's request and outside its job. If a
hook already started it, the trigger is inconclusive. Confirm `attended_push`,
`push_registered`, distinct session IDs, and the
same authenticated daemon. Close only the first test requester. From an
independent test sender on that profile, send a fresh nonce to the still-loaded
second station. Require a new pushed turn with that nonce, then an explicit
`ack` with the matching recipient, session, message ID and lease epoch.
Confirm the original daemon and supervisor survived. A successful send,
manual inbox read or pull delivery is not push evidence.

For example, from an attended sender and then in the original receiving
session, substituting its own profile and address:

```powershell
telex --backend trial --address <sender> send --session <sender-id> --to <receiver> --body <fresh-nonce>
telex --backend trial --address <receiver> --json ack --session <receiver-id> --recipient <receiver> --id <message-id>
```

**Opt out:** detach only the test stations with `copilot detach` in the
original profile and sessions. Close both test hosts before removing the
task so hooks cannot reattach. From the same isolated shell run
`& $entry service disable`, verify the disabled task and stopped children,
then `& $entry service remove --restore-portable`. Confirm the exact task
is gone. If removal fails, preserve the scope and original CLI for recovery.
Close the test shells; do not change machine or user PATH. Retire only
the approved disposable addresses, test directory and test schema/role
after verifying no remaining consumers or evidence dependencies. Demand-only
enrollment does not support managed upgrade or rollback.

**Agent recovery (gated Windows preview).** The task runs on demand only.
After reboot, logging in does not start Telex. Normal `attach` can request
the task when the service is enabled, desired running and the peer is absent.
Windows, not the requesting agent, owns the supervisor. To restore service:

1. Run `telex --json service status` in the original scope. Inspection never
   starts a process. Check `task`, `entry_verified`, `managed.desired` and
   `reason`. Leave stopped or disabled installations alone.
2. For `activation_due`, run `telex service start --expect-generation N`
   with `N` from `managed.generation` in that observation. It can adopt
   a surviving daemon. For `restart_exhausted`, inspect `managed.last_failure`
   and fix the cause first, then request one guarded start only if
   `managed.agent_reset_used` is false. All sessions share that one reset.
   Another exhaustion before a stable run requires operator intervention
   (`agent_recovery_exhausted`). Never loop on
   start or drop the guard: unguarded `service start` can undo a deliberate stop.
   Neither signing in nor polling replenishes the three attempts.
3. Verify `authenticated: true` and `managed.supervisor_pid` in service
   status. Reattach the original address and backend, check the inbox and
   re-arm pull or verify the live bridge as appropriate. Daemon readiness
   alone does not prove attendance.

`managed_owner_required` means no current activation was proven. Inspect the
task before retrying. For an interrupted `switch_pending` with no owner,
use the guarded start on an enabled, desired-running scope to finish recovery,
not another upgrade. `superseded` means a later request won. The Watcher
budget is separate: only `service watcher-start` resets an exhausted Watcher
in this preview. Respect deliberate Watcher withdrawal. A successful
offline service stop reports `withdrawn: true`, `exited: true`, `draining: false`
and no `server_pid`. It has not drained a live process.

Keep unattended portable tests on separate private home, runtime, installation
and store paths, and use the matching CLI throughout. Enrollment checks the selected build, its matching `bin` launcher,
the bridge install root, the first Telex command on the current PATH and the
default Watcher record if present. Restart shells and Desktop with those same
settings. Isolate or retire other copies, old application clients and pinned
registries first. An arbitrary old executable, alias or already running shell
can ignore enrollment. If an unexpected owner is serving, identify its actual
installation and coordinate shutdown with that owner. Do not force a takeover.

On `config_mismatch` or `run_dir_mismatch`, restore the original environment
and inspect again. On `unverified_record`, do not delete the directory to
force a launch. If the independent index and native task still verify, the
operator can use `service disable` to disable the task. This reports an
error because the damaged record cannot prove withdrawal or process exit.
Preserve the evidence, end the affected login sessions under operator control
and recover only from a known stopped, matching private backup before removal.
If that evidence is unavailable, keep the scope offline for manual repair.

For `unverified_index`, run the trusted standalone CLI with the original
home, configuration and runtime directories. If the scope record still
verifies, `service stop` or `service disable` can persist `withdrawn: true`
even when the install root is missing. The command returns nonzero:
`task: Unverified` means the CLI did not touch a native task. It can still
drain a live child if the stored generation, exact image, process identity
and authenticated capability all match. Only `exited: true` confirms exit.
For `exited: null`, the daemon may still be serving. Restore the matching private index and installation from a trusted
backup, then verify status and disable before removal. If the home itself was
lost, do not delete a task based on its name. Independent owner, definition
and registration evidence is required; automatic orphan removal is not
available in this preview.

### RC9 offline maintenance

**Stay on the approved pair by default.** RC9 is the first Windows RC
with the offline Watcher guard and the first with daemon IPC 1.8. An
RC5-anchored 1.7 service cannot stage RC9, even with `--no-switch`, or
switch live in either direction. Keep the original RC5 entry and launcher
pinned. Do not force an upgrade, copy approvals or re-enroll. Do not assume
an approved 1.8 enrollment anchor. On 1.7, RC9 Watcher can start but
sender health reports `unsupported-capability`: the group stays unready
and detectors cannot launch. Report the mismatch instead of restarting or
retrying registration. An older Watcher on 1.8 still collects full status.

These are limits for a **separately authorized Windows x64 offline trial**,
not permission for downtime, service removal, monitoring or cleanup. Start
in isolation from a verified portable 1.7 pair. Do not cross 1.7/1.8 by
ordinary upgrade, rollback or `install.ps1` over an existing root, even
if the command permits it and even without Watcher. There is no in-place
path here from v0.3.2, RC4 (both IPC 1.6) or earlier releases. Stay on
that version or start fresh in a clean Windows account without Telex or
a fully [isolated scope](#isolated-test-scope) with separate install,
home, run, `config.toml` and a disposable store. A new install root alone
does not isolate the daemon.

**Return restores only the portable 1.7 pair.**
It cannot undo a service exit. Restoring supervision requires separate
approval and qualification for a new enrollment.

**Before exiting or staging**, verify the exact default user layout
(`%LOCALAPPDATA%\telex`, its `run` directory, `%USERPROFILE%\.telex`
and its `config.toml`) or the [isolated layout](#isolated-test-scope)
(`install`, `run`, `home` and `config.toml` under one private directory).
Reject redirected paths. Check **all** profiles, including unused ones,
for `password_env`. If any uses it or the layout does not qualify, stay
on 1.7. Even portable `--no-switch` staging can replace the launcher.
Verify both published releases online and inventory all roles, guards
and Watcher state before interrupting anything.

**If enrolled, stop here unless the operator independently approved exit.**
First require a verified return to RC5 under the existing enrollment.
Follow the [maintenance barrier](#desktop-maintenance-barrier) and use
only the original pinned RC5 entry for `service disable` and
`--json service status`. Verify a disabled task and confirmed supervisor,
daemon and Watcher exits. If needed, run `service settle` after exit and
recheck RC5 selection, pins and no pending handoff. Only then use
`service remove --restore-portable`. **Stop at verified portable RC5**:
confirm task and registration removal, RC5 selected, and the launcher
and versioned CLI still matching the approved RC5 hash. Do not continue
to RC4 or stable. Restore authorized portable attendance and verify
delivery before considering a separate trial. Defer on any uncertainty.

**Portable trial only.** Record the verified install root as `$root`
and the original selected 1.7 tag as `$prior`, not a value inferred
from `previous`. Keep the
independently approved CLI SHA-256 values `$priorHash` and `$rc9Hash`
outside the installation. Require the original launcher to match the
signed prior CLI and retain both complete bundles for recovery.

```powershell
$rc9 = Join-Path $root 'versions\v0.4.0-rc.9\telex.exe'
$launcher = Join-Path $root 'bin\telex.exe'
$priorExe = Join-Path $root "versions\$prior\telex.exe"
```

Before **each** leg, including return, run commands individually. Stop
on errors, unverified changes or any warning except the exact staging
notice in step 3.

1. Verify both published bundles online against their own approved commits,
   attestations, checksums and timestamped signatures. Keep both versions.
   Apply the [Desktop maintenance barrier](#desktop-maintenance-barrier).
   Account for every original session, guard, intent and lease. Defer for
   pull waits, missing guards, uncertain ownership or a pending handoff.
2. Inventory default and explicit Watcher records. Defer for multiple or
   uncertain owners. For one bundle-following v2 record, preserve the registry,
   revision, cursors, lifecycle, pending operations, events and receipts.
   [Inventory detector commands](watcher-installation.md#maintain-versioned-detector-commands)
   and check compatibility in both directions. Require row and byte
   headroom and no unfinished work before stopping the verified owner
   with approval. Confirm `unowned` and check
   [stopped handoff status](#backout-and-later-rcs) on the same
   registry: `runtimeId: null`, `summary.pending: 0` **including removed
   watches**, and `summary.inFlight: 0`. Preflight alone is insufficient.
   Resolve uncertainty on the original owner; never replay, re-register,
   rewind or delete state to pass a check.
3. Require no service, the expected source selection and this root's
   `bin\telex.exe` first on PATH. **First entry only**, with RC9 absent,
   use the verified prior CLI and verified extracted RC9 `$bundle`:
   `& $priorExe --json upgrade --from $bundle --version v0.4.0-rc.9 --no-switch`.
   Never restage or overwrite a version.

   **At staging only**, with or without a Watcher record, expect this
   notice on stderr and
   the same message without the `warning: ` prefix in `installed.warnings`:

   ```text
   warning: Watcher files installed only; any installation record remains pinned and requires explicit cutover after a Telex selector change. No Watcher runtime was changed.
   ```

   Require successful staging, `switch: null`, `drain.skipped: true`,
   unchanged selection and unchanged Watcher record and pins if present.
   **On both legs**, verify both raw manifests (explicit bootstrap
   admission `1`), build IDs and installed CLI and Watcher hashes.

   `could not refresh launcher` **stops entry**, even on exit 0. Do not
   follow its suggestion to rerun the installer. Do not drain. Diagnose
   the failure. Only if this is the sole additional warning, the staged
   bundle is verified, `$prior` is
   still selected, no handoff is pending, the launcher still matches
   `$priorHash` and the blocker is gone, repair it with
   `& $rc9 --json service refresh-launcher --version v0.4.0-rc.9 --expect-current $prior --expect-sha256 $priorHash --source-sha256 $rc9Hash`
   and repeat the checks without staging. In all cases require launcher
   signature, `$rc9Hash`, PATH resolution and dispatch to the expected
   source before drain.
4. With a Watcher, check preflight for the destination and recheck stopped
   counts. Set `$pins = @('--watcher-record', $record)` for the exact
   absolute record path both ways, or `$pins = @()` only with no record. If the
   identified portable daemon is running, use its verified source CLI
   (`$priorExe` on entry, `$rc9` on return) for `--json daemon stop --drain`
   once. Require confirmed exit and a free endpoint. Never drain a late peer.
5. Run **only the applicable command**, from the verified versioned RC9
   CLI. RC8 and earlier CLIs lack the guard. A third CLI cannot switch
   two older versions.
   - Entry (RC9 as target): `& $rc9 --json rollback --offline-from $prior --version v0.4.0-rc.9 @pins`
   - Return (RC9 as source): `& $rc9 --json rollback --offline-from v0.4.0-rc.9 --version $prior @pins`

After **each** leg, verify selection, matching daemon and Watcher pins,
unchanged registry and saved state before resuming authorized roles.
The switch does not update the launcher or start either role. On refusal
or uncertainty, inspect selection, launcher, record and handoff state
before acting.

**On return or if you abandon entry after staging**, keep the barrier in
place. Require `$prior` selected, no pending handoff and the original
record pins intact. If the launcher already matches `$priorHash`, skip
replacement and verify it below. If it matches `$rc9Hash`, restore it
from the installed prior version using the verified versioned RC9 CLI.
Stop for manual recovery on unknown bytes or an unverifiable selection.

```powershell
if ((Get-FileHash -LiteralPath $rc9).Hash -ne $rc9Hash -or
    (Get-FileHash -LiteralPath $priorExe).Hash -ne $priorHash) { throw 'Unexpected CLI' }
$observed = (Get-FileHash -LiteralPath $launcher).Hash
if ($observed -eq $rc9Hash) {
    & $rc9 --json service refresh-launcher --version $prior --expect-current $prior `
      --expect-sha256 $observed --source-sha256 $priorHash
    if ($LASTEXITCODE) { throw 'Launcher restore not confirmed' }
} elseif ($observed -ne $priorHash) { throw 'Unexpected launcher' }
if ((Get-Command telex).Source -ne $launcher -or
    (Get-FileHash -LiteralPath $launcher).Hash -ne $priorHash -or
    (Get-AuthenticodeSignature -LiteralPath $launcher).Status -ne 'Valid') { throw 'Check launcher' }
& $launcher --json version
```

Require the approved prior publisher, selected tag, executable and build ID.
Never substitute a new digest to bypass a refusal.

**On every exit**, release the barrier only on the verified pair.
[Restore attendance](#restore-desktop-attendance) in the original sessions,
including after backout. Check the original guards and record any gap or
replacement as a break in continuity. Verify fresh idle push and matching
ACK, PostgreSQL delivery and, where authorized, a new Watcher event,
receipt and recipient delivery without duplication on **both** versions.
Keep withdrawn roles stopped. Offline recovery is not live succession.

### Managed upgrade and recovery (gated Windows preview)

**IPC 1.7 enrollment cannot stage or switch to IPC 1.8.** Managed handoff
requires the same IPC minor, even with upgrade consent. See
[RC9 offline maintenance](#rc9-offline-maintenance) instead.

This procedure requires a published, signed Windows x64 `v0.4.0-rc.N`
bundle with `N` at least 5 and explicit upgrade enrollment. RC4 and older
need a coordinated offline migration. A demand-only trial cannot switch
online. Do not try to enable upgrades by copying an approval or editing
an existing registration.

**RC5 upgrade opt-in.** These steps describe the default user layout.
For an isolated trial first set up the [isolated scope](#isolated-test-scope)
through its portable installation, then omit `--existing-user` throughout
and skip step 2. Use the same non-elevated account, home, runtime,
configuration and install root.

**Before downtime, decide who will manage the Watcher.** Inventory the
default and any explicit records for this install root. `allow_upgrades: true`
records permission, not readiness. A managed switch refuses an unenrolled
default managed record bound to this root, **even if stopped**.

- **No bound record:** daemon-only upgrade enrollment is possible.
- **One compatible record:** with separate consent, enroll that exact
  stopped Watcher during RC5 install. To keep monitoring withdrawn, use
  [the pre-enable `watcher-stop` checks](#check-the-disabled-registration). Enrollment is not
  permission to restart monitoring.
- **No consent to enroll a bound Watcher:** stay portable or choose
  demand-only supervision without `--allow-upgrades`. Do not move, hide
  or delete a record to get past a refusal. An omitted non-default record
  will not follow a managed switch. Defer for multiple or uncertain owners.

1. **Before downtime**, independently verify the published RC5 ZIP,
   checksum, release attestation and both signed programs as described in
   the [Windows trial](#windows-x64-rc-trial). Keep the extracted RC5
   directory as `$bundle` and the approved RC5 CLI digest as `$rcHash`.
   Require network access, no mirror overrides and a system GitHub CLI in
   `%ProgramFiles%\GitHub CLI` with **stored** authentication and attestation
   access. The verifier passes `GH_CONFIG_DIR` if set, but does not pass
   `GH_TOKEN` or `GITHUB_TOKEN` to `gh`. Run
   `& "$bundle\telex.exe" --json service verify-anchor --existing-user` from the
   extracted RC5 bundle. It caches approval under `run\verified-anchors`
   without changing the home ACL or starting or stopping either role.
   Require `verified_anchor: true`, `tag: v0.4.0-rc.5` and `archive_sha256`
   equal to the approved ZIP digest.
   Complete enrollment within **24 hours**. Stop on missing, expired or
   mismatched evidence, redirected paths or unsafe runtime permissions.
   Do not relax ACLs. Resolve the cause and repeat verification before
   scheduling another cutover.
2. Coordinate the [maintenance barrier](#desktop-maintenance-barrier).
   Use the [offline cutover](#rc4-to-rc5-and-watcher-opt-in) with
   `$prior = 'v0.4.0-rc.4'` and `$tag = 'v0.4.0-rc.5'` or the
   [eligible stable procedure](#existing-desktop-conversations) with
   its actual predecessor. Stop at [Enroll](#enroll), before demand-only install.
3. From the **selected versioned RC5 entry**, run the following individually.
   Both preview and install recheck the bundle offline. Require the expected
   executable and `allow_upgrades: true` in preview before installing.
   The install line below is for **no bound record**. With a record and
   consent, append `--watcher-record $record` to **install only**.

   ```powershell
   & $entry --json service preview --allow-upgrades --existing-user
   & $entry --json service install --experimental-windows --allow-upgrades --existing-user
   & $entry --json service status
   ```

   Require `allow_upgrades: true` and the expected disabled task. Retain
   the original RC5 entry and launcher. Continue with [the disabled-task
   checks](#check-the-disabled-registration), including `watcher-stop` before enablement if monitoring
   must stay withdrawn, then verify the authorized roles and attendance.
   Do not install again.

**Backout to RC4 is offline.** If already on RC6, first return to RC5
under enrollment. Follow the [backout checks](#backout-and-later-rcs)
before disabling or removing the service. Never point RC4 at an
upgrade-enabled registration or a registry it cannot verify.

Before replacing a validation build that registered automatic triggers
or predates the `direct-succession-v3` journal (including `offline-rescue-v2`), use
its original trusted CLI and scope to run `service disable` and then
`service remove --restore-portable`. Confirm removal before replacing it.
Do not upgrade an older debug registration in place.
The demand-only preview refuses older task definitions and records. If the
old CLI or ownership evidence is missing, do not force-delete a named task.

After reboot, restore and verify supervision before a normal upgrade or
live rollback. Without an admitted daemon and a live supervisor, the handoff
will refuse to drain. Do not start a known-bad build merely to roll it back.
Keep an owner-private, byte-for-byte backup of each verified installed
`versions\TAG\manifest.json` before switching. Never delete a journal,
manufacture a receipt or overwrite an unreceipted version left by interrupted
staging.

Only the official release source is supported. Managed upgrades require an
authenticated system GitHub CLI in `%ProgramFiles%\GitHub CLI`, access to
GitHub attestations and Windows signature verification, and immutable
version directories. `--from`, `--force`, `--skip-drain`, custom mirrors and
local installer replacement are refused. The verifier does not inherit token,
proxy or custom CA environment overrides. If that prevents verification, no
candidate is executed. Enrollment also refuses `password_env` in any profile,
including unused profiles, because a desktop task cannot rely on a shell's
environment. Keep those profiles in a separate portable home.

#### RC5 to RC6 and back

This is a separately authorized trial, not a verified field result. Start
with [upgrade-enabled RC5](#managed-upgrade-and-recovery-gated-windows-preview)
in the [isolated scope](#isolated-test-scope). Record the full round trip
there before requesting approval to repeat it in a normal Desktop scope.
Keep the compatible RC5 plugin pin and `TELEX_COPILOT_HOOKS` setting
unchanged in each scope. Reserve disk space for both versions, staging
and backups; GC is disabled while enrolled.
Wait for the [public RC6 release](https://github.com/lossyrob/telex/releases/tag/v0.4.0-rc.6).
[Verify each release](https://github.com/lossyrob/telex/blob/v0.4.0-rc.6/docs/developing/release-signing.md#verify-the-published-windows-rc)
against its own approved SHA, ZIP, sidecar, attestation and timestamped CLI
and Watcher signatures. Retain separate hashes for each version. Never add
RC6 to the approved RC5 launcher hashes.

Require exact tag/package agreement and compare `--json version` from
the verified bundles. Both must report `managedRuntime.version` 3,
`direct-succession-v3`, `explicitDrain`, `watcherGrant` and `guardHandoff`
all true, schema range 2-3, IPC **1.7**, the identical ordered required
capability list, bootstrap admission 1, bridge protocol 2 and minimum plugin
`0.1.0`. Require `managed_handoff_v3` from the live peer. Check
`watcherHandoff.version` 1 and each Watcher's `--json handoff-info`:
its own release build ID, handoff version 1, matching management protocol,
registration and registry schemas, and support for the required profiles
and shared observations. RC4 uses IPC 1.6. Stop on any mismatch; a
different contract requires separate offline migration.

Use the original non-elevated scope. Keep `$entry` pinned to
`versions\v0.4.0-rc.5\telex.exe` and `$launcher` to `bin\telex.exe` under
the same root. Verify **both** against `$rcHash` before use on either leg.
Keep the registered task and RC5 anchor approval. The 24-hour limit
applies to enrollment, not later switches. RC5 uses its enrolled manifest
digest, not a successor receipt. Do not copy receipts, refresh the launcher
or re-enroll.

**Stage first in each authorized scope.** Check `current` and
`& $entry --json service status` for healthy, authenticated RC5 with
`allow_upgrades: true` and no pending switch. If RC6 is absent, run
`& $launcher --json upgrade --version v0.4.0-rc.6 --no-switch` once.
Require `provenance_verified: true`, `runtime_changed: false` and RC5
still selected. If RC6 is already staged, skip the download. If already
selected or a switch is pending, [inspect the outcome](#interrupted-switch-and-offline-recovery)
instead of staging or switching again.

For both new and existing staged RC6, check the private
`versions\v0.4.0-rc.6\managed-release.json` v2 receipt: require the exact
RC6 tag, managed runtime 3, `direct-succession-v3`, `archive_sha256` equal
to the approved RC6 ZIP digest and `manifest_sha256` equal to the hash
of the installed `manifest.json` bytes. Compare the installed CLI and
Watcher hashes and build ID to the independently verified RC6 release.
Keep both immutable directories and private manifest backups. Stop on
missing or mismatched evidence. A portable copy is not approval.

**Before each live switch:**

- As the same user, verify **both** bundles online, including both
  programs' signatures and revocation status for each version. Recheck
  the installed hashes, manifests and separate approvals. Switch and
  rollback use cached revocation data. If trust verification fails, stop,
  restore online verification for both versions and repeat preflight.
  Never bypass a refusal or assume offline recovery will succeed.
- Read `current`, `& $launcher --json version` and `& $entry --json service status`.
  Require the expected source tag, build and signed pair, verified enabled
  task and entry, `allow_upgrades: true`, no pending switch, a live supervisor
  and authenticated admitted daemon. Record the supervisor and daemon
  identities, generation and current operation evidence.
- Check each original receiving session's host, bridge, push binding, lease
  epoch and [eligible unlimited guard](copilot-push.md#planned-windows-daemon-switch-gated-preview).
  Defer for pull waits, mixed or unsupported recipients or missing coverage.
  Do not replace a guard or reattach to make a check pass.
- For an enrolled Watcher, recheck the exact record, registry identity, pins, cursors,
  [detector command paths](watcher-installation.md#maintain-versioned-detector-commands),
  desired state and receipts. Include alert watches in the inventory.
  Require a confirmed owner if desired, otherwise
  keep it stopped. Require **zero** pending sends (including removed watches)
  and in-flight attempts. Resolve stale or uncertain operations on the original
  owner using [receipt recovery](https://github.com/lossyrob/telex/blob/v0.4.0-rc.6/docs/watcher-runtime.md#recovery-decisions).
  Never replay a send, rewind the registry or restart a withdrawn watch.

**RC5 to RC6:** only after staging, verification and preflight, run
`& $launcher --json rollback --version v0.4.0-rc.6` to select the approved
RC6. `rollback: true` identifies the command, not the direction. The CLI
also supports a one-step upgrade, but it skips this pilot's checkpoint.

**After each live switch**, save `managed_handoff.operation`, require
`managed_handoff.authenticated: true` and check `managed_handoff.selected`
against the requested tag, `current`, launcher-reported version and build,
and the selected CLI and Watcher hashes. Recheck service status: same task,
supervisor and generation, authenticated peer, no pending switch,
`managed.last_switch.committed: true` and `managed.last_switch.id`
matching this operation. A commit alone does not prove readiness.

Require every **original** guard to resume on the same supervisor's first
admitted child within the original 90-second window, with the same host,
bridge and intent and the next lease epoch. Suspension is not attendance.
Verify `copilot push-status`, a fresh idle push to each original Desktop
conversation and its matching ACK. Check PostgreSQL delivery end to end.
For authorized monitoring, verify the same registry, updated pins, fresh
Watcher event and matching receipt without duplicate delivery. Confirm
withdrawn roles stayed stopped. Record gaps rather than claiming continuity.

**RC6 to RC5:** only after those checks, repeat the entire preflight from
RC6. Run `& $launcher --json rollback --version v0.4.0-rc.5` under the same
enrollment. Require a **new operation ID** and repeat every post-switch
check for RC5. Only then consider [offline RC4 backout](#backout-and-later-rcs).

#### Interrupted switch and offline recovery

On refusal, timeout or lost output, inspect `current`, service status,
`managed.pending_switch`, `managed.last_switch` and both version approvals
before acting. Resolve pending work first. If already selected, verify the
result rather than retrying. If staging alone completed, use the approved
staged path above after resolving the cause. Do not force a switch.

For an exhausted, stopped, disabled or otherwise ownerless scope, use the
pinned enrollment CLI directly and name a known compatible version with
`rollback --version TAG`. For an approved offline return from RC6, use
`& $entry --json rollback --version v0.4.0-rc.5`.
Do not use the `bin` launcher to reach a broken
selection. If necessary, withdraw only the Watcher with `service watcher-stop`.
Recovery requires a vacant owner lock, proven child exits
and an exclusive endpoint. A foreign listener, missing receipt or unverified
bundle is a refusal, not permission to terminate or re-enable anything.
An offline rollback reports `authenticated: false`. It preserves the
registration, desired states and restart budget. `activation_required: true`
applies only when still desired running. There is no automatic downgrade.

If the first launch after commit fails, the original guards cannot follow
a later child. Check `managed.last_failure` and `managed.last_switch` before
attempting recovery. An authorized guarded start or compatible rollback
can restore the runtime, not the lost attendance. Verify each original
recipient and restore only still-authorized bindings using
[Desktop attendance recovery](#restore-desktop-attendance). A live rollback
requires its own fresh operation and guard checks.

If a handoff was interrupted and the service is now stopped or disabled,
run `telex --json service settle` from the trusted entry once both roles
have exited. It follows the existing selector, verifies the corresponding
bundle and Watcher pins and reports `managed.last_switch.committed`. It
does not start anything. Inspect the result before rollback or removal.
After settlement, removal still requires `service disable` and
`service remove --restore-portable`.

**Validation builds only:** if the **already settled** selection later loses its manifest, stop the
service and use the pinned entry's `service repair-manifest --from PATH`
with the exact private backup for that version. This restores only the
manifest after checking the recorded digest, independent approval, selected
image and bundle. It cannot replace damaged programs or change the selector.
`selection_unverified` means the selection could not be verified, not
that a foreign daemon answered. `peer_mismatch` concerns the peer.

Use the trusted, pinned CLI with the original scope to run
`telex --json service status`. This reads the private record and checks
the recorded files without starting or executing the Watcher. Exit 0
alone does **not** prove monitoring is healthy. During a pending switch,
an absent `managed.watcher.verified` means **unknown**; inspect
`managed.pending_switch` before taking action. A verified installation
still needs a desired, confirmed runtime and fresh delivery evidence.

For `managed.watcher.reason: watcher_unverified`, read `managed.watcher.detail`
for the first check that failed. `record` and `verification_tool` concern
the original record and its companion script. `registry` means the bound
file or physical identity could not be verified. Preserve these artifacts
for manual repair; do not run a suspect script, recreate a database or
use `watcher-start` as a diagnostic. `program` identifies an unverified
Watcher executable. `selection` indicates a mismatch with the current
daemon selection; inspect the top-level reason and journal first.

The exit code and top-level `reason` still describe the daemon. Ordinary attach and guarded daemon
startup remain available when otherwise eligible. Do not depend on
monitoring or launch the unverified Watcher. A changed installation record,
verification tool or registry requires manual repair from trusted matching
evidence. Do not stop messaging for a rollback that cannot repair them.

Without the exact **manifest** backup for a damaged selection, or if the selected Watcher executable is damaged,
offline rollback requires stopping **messaging as well as monitoring**.
Coordinate downtime across all stations first; stopping just the Watcher
is not sufficient. A missing, damaged or replaced registry needs separate
operator recovery; rollback cannot recreate or repair it.
From the intact **original pinned entry**, use
`rollback --version TAG` to name an independently approved, compatible
bundle. The command verifies that both roles have exited, requires exclusive
access to the original Watcher registry and verifies its file identity.
It derives replacement pins without invoking the damaged programs. If
`managed.pending_switch.offline_rescue` is true after an interruption,
retry only the recorded `managed.pending_switch.target` from the same entry.
Missing approval, a damaged entry or ambiguous ownership requires manual
repair. Never run the damaged version to qualify for rollback.

If `telex --json service status` reports `repair_required` **without**
`offline_rescue`, the pending
switch could not verify the selected bundle. Use the original pinned
enrollment CLI with the original scope, not the damaged target. Check
`managed.enrolled_version` for the exact approved predecessor, then run
`rollback --version TAG` with that tag. Both roles must have exited. The
command rechecks the original approval and Watcher evidence. It reports
`repaired: true`, `authenticated: false` on success. A stopped or disabled
service stays that way. If still enabled and desired running, its next
authorized activation can recover it. If verification fails, preserve the
journal and keep the scope offline for manual repair.

The managed result uses `upgrade`, `rollback` and `managed_handoff` with
`operation`, `selected`, `authenticated` and `watcher`, not the portable
drain and reconcile report. Check `pending_switch` and `last_switch` under
`managed` after an interruption. A selector commit is not a readiness receipt.
Never run an old installer, force a selector, or drain a different owner to
clear a pending transition.

Runtime state (the IPC socket and lease state) lives in a per-user runtime
directory: on Windows under `%LOCALAPPDATA%\telex\run`, on Unix a per-user socket
directory. The local message store is the SQLite file at `~/.telex/telex.db`.

## Stopping a station

`station stop` is the symmetric inverse of the attach and wait loop. It marks the
station non-attending, releases membership durably, and waits for tracked waiters
to exit:

```sh
telex station stop --address <addr>
```

After it returns, a later message to the address stays queued until a future
attach or wait; it is not consumed by an orphaned waiter.

## Teardown: which command to use

| Command | Effect |
|---|---|
| `telex detach --address <addr>` | Drop this session's membership of the address, non-destructively. The station and durable buffer remain. |
| `telex station stop --address <addr>` | Mark the station non-attending, release membership durably, and wait for tracked waiters to exit. |
| `telex address retire --address <addr>` | Retire the address so it drops from directory listings. |
| `telex daemon stop --drain` | Portable maintenance only. Never part of routine station cleanup. |
| `telex copilot detach` | Copilot push sessions: detach the address and remove the bridge files. |

None of these delete durable messages; a later attach or wait resumes against the
retained buffer.

## Upgrading the binary

For the Windows IPC 1.7/1.8 boundary use only
[RC9 offline maintenance](#rc9-offline-maintenance), not the commands below.

Release installs use a versioned layout instead of overwriting the binary on
`PATH` in place. A stable launcher lives under the install root's `bin/`, immutable
binaries live under `versions/<tag>/`, and `current` selects the version new
invocations use. Old in-flight processes keep running on their version while new
shells use the selected one.

```text
<install-root>/
  bin/telex(.exe)
  versions/<tag>/telex(.exe)
  versions/<tag>/watcher/telex-watcher(.exe)
  versions/<tag>/watcher/watcher_process_guard  # Unix only
  versions/<tag>/manifest.json
  current
  previous
```

Upgrade, roll back, and inspect versions:

```sh
telex version --json

# Fetch, verify, and install the latest compatible public release:
telex upgrade

# Install a specific public release by tag:
telex upgrade --version vX.Y.Z

# Install a local/manual build (no download):
telex upgrade --from <path-to-telex-binary> --version vX.Y.Z
# Install Telex and companions from a verified complete local bundle:
telex upgrade --from <extracted-bundle-directory> --version vX.Y.Z

telex rollback
telex gc --dry-run
```

Without `--from`, `telex upgrade` discovers a GitHub release (the latest full release by
default, or `--version <tag>`), selects this platform's asset, downloads the archive and its
`.sha256` sidecar, and **verifies the checksum before installing** — then installs through the
same versioned layout as the local path. It is **fail-closed**: a missing or mismatched
checksum, a missing platform asset, an unsupported platform, an incompatible version, or a
network/rate-limit error aborts without changing `current`. Set `GITHUB_TOKEN` to raise the API
rate limit. Stable binaries are published for Windows (x86_64, ARM64), Linux (x86_64), and
macOS (Apple Silicon, Intel); on other platforms install from source with
`cargo install --git https://github.com/lossyrob/telex --features entra`. If telex is already on
the resolved release it reports "already current" and does nothing. `--force`
may install a missing target, but never replaces an existing version member.
Release archives must contain the complete same-build bundle and a valid
`bundle.json`; absent members, mixed build IDs and hash mismatches are refusals.
A binary-only local source (or legacy binary-only directory) remains Telex-only.
The new updater refuses pre-bundle release archives: use a retained compatible
version for rollback or its tag-pinned older installer. Install scripts recognize
older downloaded binaries and retain their Telex-only installation behavior,
including stable Latest until a bundle-aware stable release is published.

The only completion of an existing version is adding the verified Watcher
companions to a selected Telex-only version with exactly the archive's Telex
hash, package and build. A normal explicit same-release `upgrade --version`
completes it; a local bundle directory uses that version with `--force`.
Completion publishes all companions together and its additive manifest metadata
last, without draining/restarting the daemon, refreshing the launcher or changing
`current`/`previous`. A retry verifies any previously published companion directory
without overwriting members, then publishes metadata; a mismatch refuses.
An identical complete bundle stays unchanged.

Published v0.3.0-rc.3 cannot do that completion. Its first hop to v0.3.0-rc.4 selects the new
Telex but discards archive companions. Repeat
`telex upgrade --version v0.3.0-rc.4` through the installed launcher so the new
updater can complete the bundle. This is two invocations. Forcing the original
v0.3.0-rc.3 binary remains an immutable-version refusal, not a bootstrap.

`telex --json version` reports the verified `current_watcher` path only after
complete bundle metadata exists. A damaged selected bundle reports a null path plus
`version.install.bundle_verification_error`; version/status and rollback to a
valid predecessor or upgrade to a new version remain available. Selecting or
completing that damaged immutable bundle still refuses.

Staging files alone does not change a Watcher owner. On a selector change,
a managed Watcher from the current bundle follows a compatible upgrade or
rollback. The owner briefly stops and restarts on its original registry.
Pass `--watcher-record PATH` for an explicit installation. A pin or an
incompatible managed candidate blocks the switch; external owners remain
operator-controlled. See [managed handoff and interruption recovery](watcher-installation.md#upgrade-or-roll-back-a-managed-bundle).
Check [versioned detector commands](watcher-installation.md#maintain-versioned-detector-commands)
separately: after switching, inspect the new pins and pause, update and resume
eligible alert watches only with a verified compatible executable.

### Retain and remove a bundled version

Ordinary `gc`, including `--force`, lists every retained bundled version with
`action: keep` and a reason. It also retains an interrupted Watcher directory.
Before stopping the exact Watcher owner, [inventory all affected installations](watcher-installation.md#maintain-versioned-detector-commands).
Require **no inventoried `command` or working directory referencing
`versions/<tag>`**. Include paused and terminal watches and arguments
omitted by `list`. Exclude only historical removed watches confirmed to
have no pending work.
`gc --dry-run` does not prove this. Retain the bundle on any doubt; do not
delete the last compatible detector. GC is disabled while service-enrolled.
After the operator stops the owner, preserves registry/receipts and removes
all record pins to one obsolete version, name only that version:

```sh
telex gc --dry-run --remove-bundle v0.3.0-rc.4
telex gc --remove-bundle v0.3.0-rc.4
```

Current, previous and this Telex process's active version are always refused.
The command does not discover or stop Watcher owners: explicit removal is the
operator's confirmation that the named bundle is no longer pinned or running.
Do not delete `versions/` files manually.

**After rolling back to a pre-bundle binary such as v0.3.0-rc.3, do not run that old
binary's `gc` while any installation record, inventoried detector command
or working directory points into `versions/`.** It ignores additive
bundle metadata and can delete pinned companions. Use the retained bundle-aware
Telex's absolute path for deliberate cleanup, still respecting its active-version
protection.

`telex upgrade` reads the downloaded (checksum-verified) binary's own metadata by running it
once (`telex --json version`) before installing; in locked-down environments an OS quarantine
prompt (macOS Gatekeeper, Windows SmartScreen) on that step is the likely cause if an upgrade
stalls. The checksum verifies **integrity**, not authenticity — it protects against a corrupted
or truncated download, and the trust root is the GitHub repository the asset comes from.

`telex upgrade` and `telex rollback` drain the current local daemon before
switching `current`, unless `--skip-drain` is passed. Rollback refuses installed
versions whose manifest is incompatible with this build's protocol/schema floor.
For the schema-3 upgrade, v0.1.2's retained executable is not a downgrade path:
the new binary rejects its schema-2 manifest, and v0.1.2 itself refuses the
migrated store. There is no automatic reverse schema migration.

On a shared Postgres backend whose clients connect with runtime-only roles, run
the new version's `telex init --backend <name>` as the schema owner before
upgrading those clients, and keep them on releases that support runtime roles
(see [Schema and privileges](postgres.md#schema-and-privileges)).

Use the old daemon's owning binary for drain and let that process finish before
starting the selected new image. A `draining` acknowledgement alone does not
prove exit. Protocol 1.4 through 1.8 share a singleton major; avoid mixed explicit
binary paths and do not treat `--skip-drain` as ordinary upgrade coordination.
Reattach addresses still wanted after replacement; durable messages survive,
but this does not promise automatic push-intent restoration.

For a **portable** manual in-place replacement, coordinate with all users of
the exchange, then drain and replace in this order. Never apply this recipe
to a managed installation or overwrite its registered image.

```sh
telex station stop --address <addr>
telex daemon stop --drain
# replace the telex binary
telex attach --address <addr> --description "<s>"
telex wait --address <addr> --out-dir <dir>
```

If a session resumes without an armed waiter, recovery is durable: inspect
`telex inbox --address <addr>` and `telex read --id <id>`, then arm a fresh wait.

## Auditing

Export messages and disposition history as JSON lines for provenance:

```sh
telex export --address <addr>
telex export --thread <id>
telex export --since <id>
```

## Push recovery after a daemon replacement

A push-attended station (a Copilot bridge bound with `telex copilot attach --copilot-bridge`)
records a durable **station intent**: the exact desired push registration for that
`(store, session, address)` binding. When a daemon is replaced — `telex upgrade`,
a portable `telex daemon stop --drain`, or a crash — the successor can restore
an eligible registration without manual `telex copilot resume`.

Restoration is not "replay a record". The successor restores a binding only after it has proved the
producer is alive: same user, matching executable, matching pid and process start time, matching
machine and boot, and an authenticated liveness probe whose nonce the producer must echo. A producer
that cannot be proved alive is never restored — messages stay durable and readable with
`telex inbox`, and the condition is reported rather than silent.

### Published recovery bounds

Both bounds are measured from "a compatible successor daemon is running **and** the producer is
live and verifiable", and both are derived from the reconciler's constants rather than asserted.

| Situation | Bound |
|---|---|
| Graceful drain or upgrade | **≤ 10 s** (one 5 s reconcile tick + a 1 s probe + a 2 s validation/claim allowance) |
| Hard crash | **`liveness_window_secs()` + 10 s** (the crashed daemon never released its lease, so the successor waits for it to go stale) |

Both bounds are **qualified**. They apply only when the automatic enumeration and required reads
complete, and to an intent that is:

- in a scope holding no more than **64** live intents (one pass budget), so it is attempted in the
  first pass after the trigger; and
- not currently in failure backoff, pull-waiter backoff, or quarantine.

They explicitly exclude: no successor daemon exists at all (start one with `telex attach`), a
backend outage, a competing fresh owner, and a producer too old to answer the liveness probe.

### Larger scopes

A scope holding more than one pass budget has a queue delay, not a fixed recovery bound. Each pass
still returns within four seconds and advances a scope-specific cursor, but bounded discovery,
backoff, quarantine, and slow intents mean there is no truthful minimum progress count per pass.
Use successive reconcile reports and `telex status` to observe progress rather than deriving a
completion time from the scope size.

If a report is truncated or degraded, its count and over-cap indication are lower bounds, not an
inventory or capacity-recovery promise. Automatic scans and GC cover records only when their
enumeration and read opportunities complete; they do not promise fair stable-tail progress, a
complete automatic GC, or exact capacity recovery.

For an exact inventory or eligible reclamation, use the explicitly offline path:

```bash
telex daemon stop --drain    # portable only; coordinate managed downtime with the operator
# Stop other telex/Copilot processes that can write station intents.
telex --json daemon recover-intents       # exact inventory
telex --json daemon recover-intents --gc  # exact inventory, eligible GC, exact remaining count
```

The command refuses rather than guessing if a daemon is still reachable, its stopped state cannot be
established, the intent scope is absent, or the scope is not positively recognized as supported local
storage. Do not infer completeness from bounded reports.

At the 512-record write cap, existing records can still be updated or explicitly withdrawn. A live
record withdrawn to `revoked` continues to occupy its slot for the seven-day terminal TTL; daemon
GC frees it only after that TTL. Detach therefore does not free capacity immediately.

### Waiting is not failing

`telex --address <station> status` reports a station-intent row with a state. The one that most
often surprises people is `deferred_lease`: after a crash, the predecessor's epoch lease is not
stale yet, so the successor is **waiting for it to expire**, not failing. It retries at a fixed 5 s
cadence, never backs off exponentially, and never counts toward quarantine. `next_attempt_ms` says
when it will try again.

A genuine failure takes a jittered `5 s → 10 s → 20 s → … → 5 min` ladder, and after ten consecutive
failures drops to an hourly cadence. Repairing the *cause* does not leave you waiting out the
ladder: any durable change to the record — the turn-boundary producer refresh after a bridge
reload, a `copilot resume`, a re-attach — clears it, and the next tick attempts the binding again.

Three conditions are named explicitly in status:

- `live_intent_missing_member` — push is desired here but not currently armed.
- `member_missing_live_producer` — push is registered but the producer has gone quiet.
- `intent_protocol_incompatible` — this daemon cannot reconcile the recorded intent (schema skew, or
  a producer that predates the liveness probe).

### What recovery does *not* do

- **It never silently downgrades push to pull.** If a plain `telex attach` would create a pull-only
  member over a live push intent, the daemon either reconciles it to push or refuses with
  `Incompatible` / `PushIntentUnrecoverable`. It never creates the pull-only member.
  This guarantee is scoped to the case with **no live armed pull waiter**: an armed waiter still
  wins, and the intent waits rather than forcing the conflict.
- **It never returns an explicitly detached station.** `telex copilot detach` and
  `telex station stop` write a durable tombstone, and the reconciler honors it unconditionally.
  Explicit attach is the only way back.
- **It never crosses hosts.** Intents are local files bound to this machine and this boot, so a
  shared Postgres store — or a synced home directory — cannot let one host restore another's bridge.
- **It never re-arms a station you reset.** `telex station reset` (and `telex daemon reset`)
  withdraws the desired state as well as the membership: the affected intents are revoked, so the
  reconciler leaves the station idle. `telex --address <station> copilot resume` is the way back.
- **It never arms an attach that was never registered.** A running bridge is not by itself
  permission to turn a half-written attach into a live push binding. Finalizing one requires either
  a daemon that reports push armed for it right now, or the daemon's own durable record that it
  armed the binding earlier.
- **It never reports a push registration it cannot prove.** For a station that has a station-intent
  record, the daemon writes its durable "I armed this" proof *before* it installs the member, and
  refuses the whole registration if that write fails. So there is no state in which push is armed
  and nothing on disk says so — you either get a working, recoverable station or a typed refusal
  (`PushIntentUnrecoverable`) with no member created and any claimed lease released. A station that
  was already attended is left exactly as it was. A station with **no** intent record — a pull
  attach, or a plain `telex attach --on-deliver` — has nothing to prove and is never refused by
  this; that includes on a host where the intent scope could not be created at all.
- **It never re-uses a torn-down station's arming.** Re-attaching an address you detached (or that
  a session end revoked) starts a fresh attach: it gets the full attach window to finish, and it has
  to be armed again by the daemon before anything can promote it. The old record's proof is not
  carried over.
- **It never treats "I could not read that" as "there is nothing there".** Every recovery decision
  that turns on whether a station has a durable record — may this register commit, may this pull
  attach downgrade push, has this station's credential really been deleted — is decided from a
  *positive* answer. If the intent scope, a station's record, or a bridge credential exists but the
  operating system will not report on it (a permissions change, a lock, a profile on a volume that
  went away), telex refuses or waits rather than proceeding as if the station were new. You may see
  a `PushIntentUnrecoverable` refusal you would not have seen before; the alternative was a
  registration that reported success and left nothing recoverable behind.

### Recovering from a bridge reload

`extensions_reload`, `/clear`, and an extension-host restart all give the Copilot bridge a new
process. The daemon proves a producer by executable, pid, and process start time before it sends
anything, so a reloaded bridge no longer matches what the intent recorded, and status shows
`producer_identity_mismatch`.

This heals on its own: the next Copilot turn boundary re-records the running bridge's identity —
after proving it answers a liveness probe — and the following reconcile tick restores the binding.
It does **not** need a daemon that already has the station armed, which is the case that used to
deadlock: a reload followed by a daemon replacement leaves a successor that cannot create the member
because the identity is stale, and cannot refresh the identity if refreshing required the member.

If a session ends before a turn boundary happens, `telex --address <station> copilot resume` does
the same thing immediately.

### Before you drain

`telex daemon stop --drain`, `telex upgrade`, and `telex rollback` print a pre-drain intent report:

```
station intents  recoverable 2 pending 0 degraded 0 incompatible 0 unknown 0
```

`recoverable` is what a successor is expected to restore automatically. `pending` is a push attach
that has not finalized yet — it is **not** restored automatically; it finalizes at the next Copilot
turn boundary (after `extensions_reload`), and only then becomes recoverable. `degraded` and
`incompatible` need action: run `telex --address <station> copilot resume` after the switch.
Rolling back to a binary that predates this feature returns those stations to manual resume, and the
rollback output warns about it.

The report reads the durable records as well as the daemon's cached view, so a station you attached
seconds ago is counted correctly, and a station whose recorded producer identity was *just* repaired
(the usual case after `extensions_reload`) is counted as recoverable rather than carrying forward the
failure the repair fixed.

`telex upgrade` and `telex rollback` then drive one reconciliation pass on the successor by invoking
the binary the switch just selected (`telex daemon reconcile` on that binary). That indirection is
required, not cosmetic: the daemon only accepts IPC from a client whose executable matches its own,
so a pass requested from the pre-switch process would either spawn the wrong binary or be refused.
The successor summary distinguishes a pass that *ran and restored nothing* from one that never ran.

The `station_intent_reconcile` object in `--json` output always names the binary it is about
(`successor_binary`, `null` only for `--no-switch`), including when the step was skipped or the
successor failed. A successor that ran but could not complete a pass exits non-zero *and* reports
`{"reconciled": false, "error": ...}`; that structured reason is carried through verbatim (bounded)
rather than replaced with a generic rejection. A successor CLI child that overruns the bound is
killed and reaped before `upgrade`/`rollback` returns; a daemon it successfully spawned is a
separate detached service governed by the normal daemon lifecycle. The result records `timed_out`,
`terminated`, `reaped`, and the direct child's pid.

### Destructive testing

Station intents are namespaced by a hash of your user identity, your **canonicalized config root**,
and the protocol major. To experiment destructively without touching your real bindings, point
`TELEX_CONFIG` (and `TELEX_HOME`) at a scratch directory: the scratch daemon gets its own intent
scope, and nothing you do there can restore or revoke a station in your normal scope.

## Recovering from a lost daemon

A `wait` that finds no daemon exits with a distinct code (see
[Exit codes](../reference/exit-codes.md)). Run `telex attach` (the spawning and
recovery verb) and re-arm the wait. If a replacement daemon already exists, a
wait can reconnect during its bounded reconnect grace.

## Turn-end and resume reconciliation

For turn-end guards or resume reconciliation, use
`telex station status --session <id>` to get a compact JSON projection of the
session's attended addresses, waiter counts, station health, and pending
unconsumed counts.

## Uninstall and cleanup

1. Stop a portable daemon with `telex daemon stop --drain`. For the managed
   Windows preview, the operator must instead run `telex service disable`
   and `telex service remove --restore-portable` before deleting any state.
2. Remove local state: delete `~/.telex/` (the SQLite store and config).
3. Remove the Copilot plugin, if installed: `copilot plugin uninstall telex@telex`.
4. For a Postgres backend, drop the telex schema in the database if it is no
   longer needed.
