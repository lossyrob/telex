# Replace an active external Watcher on Windows

Use this for an approved Windows x64 cutover from **portable v0.3.1 or
v0.3.2 to v0.4.0-rc.5**. Set `$prior` to the actual verified predecessor tag.
If opting into managed upgrades, [verify the anchor](operating.md#managed-upgrade-and-recovery-gated-windows-preview)
before pausing any watch.
Leave the old watches paused and their owner stopped for backout.
Start only reviewed replacements, with **new IDs in a new managed registry**.
Expect a monitoring gap. A restart does not transfer event sequences,
receipts, recurrence history, pending sends or recipient deduplication.

This is a separate path from [parking retired work](operating.md#parking-a-retired-external-watcher)
and [switching a managed v2 record](operating.md#rc4-to-rc5-and-watcher-opt-in).
An external **installation** schema 1 can contain **detector** v2 watches in
a **registry** schema 3. Never change a schema number, synthesize a record,
or point RC5 at the original database.

## Identify the installation

Use the [signed bundles and trial prerequisites](operating.md#windows-x64-rc-trial)
and [Desktop inventory, steps 1-2](operating.md#existing-desktop-conversations).
An agent can prepare the inventory; run maintenance from an independent,
non-elevated PowerShell 7.4+ terminal. Keep evidence in a new owner-private
directory outside both installs. Stop on any error, identity drift or
unaccounted launcher. Inspect each host as well as the operator shell:

```powershell
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$root = Join-Path $env:LOCALAPPDATA 'telex'
$launcher = Join-Path $root 'bin\telex.exe'
Get-Command telex -All | Select-Object CommandType, Source
Get-ChildItem Env: | Where-Object Name -Match '^TELEX_(HOME|CONFIG|RUN_DIR|INSTALL_ROOT|DB)$'
foreach ($dir in @($root, (Join-Path $HOME '.cargo'))) {
    $selector = Join-Path $dir 'current'
    if (Test-Path -LiteralPath $selector) { $selector; Get-Content -LiteralPath $selector }
}
```

Compare selectors, manifests, actual daemon image and scope, bridge and task
launch paths, and the original record's `installRoot`, `configRoot` and
`telexExecutable`. Only after verifying the selected executable independently,
run `& $old --json version --root $root` and check `version.current_exe`, build and
`version.install.current_binary`. `--root` describes the requested layout;
it does not prove which program a host actually runs. Never execute an
unverified PATH hit.

- **Shadow only:** all owners and pins agree on the default layout; the
  unrelated `.cargo\bin\telex.exe` wins lookup. Preserve it. Test with
  `$env:PATH = (Split-Path $launcher) + ';' + $env:PATH`. Require
  `(Get-Command telex).Source` to equal `$launcher` and verify dispatch.
  Arrange the same order in every launching host before proceeding. A
  process-only change does not fix another host, alias or hard-coded path.
- **Real custom root or ambiguous:** a `bin` launcher can dispatch through
  its own parent's `current`. If `.cargo` owns the selection, a consumer
  still uses it, roots disagree, or home/config/run paths are overridden,
  **stop before pause or drain**. RC5 existing-user admission requires the
  OS default layout. PATH reordering, `--root`, and the isolated trial layout
  do not relocate it. Keep the original working; plan a separately approved
  default-layout installation and client cutover, then repeat inventory.
  Never move `.cargo`, copy `versions`, or overwrite its launcher.

## Account for every ID

Freeze registration, edits, automatic restarts and independent launchers.
Identify every explicit and default record, companion, registry file identity,
consumer and supervisor. Leave verified archives alone. Require one known
live external owner. Tell every root and automation **not to bootstrap,
register or resume** if discovery fails during maintenance. Pin the owner's
PID **and creation time**, runtime ID, binary
and companion hashes, selector, launch environment names, backend/store,
senders and original restart instructions. Verify the private record, tool
and both binaries against trusted sources **before** invoking them. A failed
preflight, missing owner or stale pin is not authority to start another.

Set `$beforeBackup` and `$frozenBackup` to new absolute paths in private
storage. `$legacyRecord` is the verified absolute path; `$legacyTool` is
its sibling `installation.ps1`.

```powershell
$legacy = & $legacyTool -Action preflight -RecordPath $legacyRecord | ConvertFrom-Json
if ($legacy.schemaVersion -ne 1) { throw 'Expected an external installation' }
$oldWatcher = $legacy.watcherExecutable
$oldScope = @('--registry', $legacy.watcherRegistry, '--install-root', $root, '--json')
& $oldWatcher @oldScope status
$before = (& $oldWatcher @oldScope list --all | ConvertFrom-Json).result.value
$before | Select-Object id,lifecycle,health,blockedReason,runningAttemptId,pendingOperationId,
    registrationRevision,stateHash,lastAllocatedEventSequence,lastCommittedEventSequence
& $oldWatcher @oldScope backup $beforeBackup
```

Preserve the raw reports and [marked backups](https://github.com/lossyrob/telex/blob/v0.4.0-rc.5/docs/watcher-runtime.md#backup-and-restore)
locally; these can contain sensitive arguments, payloads and state. Never
paste them into chat. Record every ID **case-sensitively**, including
tombstones. For each use `& $oldWatcher @oldScope show $id`, `pending $id`,
`attempts $id --limit 1000`, `events $id --limit 1000` and
`receipt-evidence $operationId` as applicable. History queries are bounded;
keep the full backup. Check the actual recipient's inbox and outstanding ACKs.

Keep a private ledger: old ID, original lifecycle, owner, route and store,
revision, state hash, allocated/committed sequences, latest accepted receipt,
pending operation, decision and reason, new ID and verification result.
Map each consumer's old and new record path, sender, watch ID and registry.
Include clients that validate messages, deduplicate, monitor or retire watches,
not just those that register them. Agree on the mapping before downtime.
Reconcile counts with `list --all`, not just the expected active count.

| Finding | Decision |
|---|---|
| Running attempt or cancellation | Wait for completion and inventory again. Do not interrupt a send. |
| Pending operation anywhere, even a removed watch; unexplained sequence gap or uncertain acceptance | **Stop the switch.** Preserve the exact operation, payload identity and receipt. Resolve on the original owner using [recovery decisions](https://github.com/lossyrob/telex/blob/v0.4.0-rc.5/docs/watcher-runtime.md#recovery-decisions), then inventory again. Never re-send as a new watch to clear a pending operation. |
| Already paused, blocked, restored for review, unsupported, removed or terminal | Preserve as-is; do not recreate or resume. Investigate blockers separately. |
| Active but missing trusted detector, arguments, parameters, environment, route approval or usable cursor; degraded or store mismatch | Name the ID and missing evidence. Do not register it. Obtain an explicit decision to leave it offline or defer the cutover. |
| Healthy active v2, verified source, compatible state and approved recipient | Assign a fresh permanent ID. Record the old-to-new mapping and agree how the recipient will reconcile the gap and recognize duplicates. |

`show` exposes **neither** complete argv and parameters **nor** the committed
cursor. `stateHash` is not state. Review the effective registration against
trusted detector sources and the latest backup. Check working directory,
script and interpreter versions, environment allowlist, cadence, timeout,
attention, disposition, backend, sender and target. A detector tied to the
old ID, sender, session, credentials or external checkpoint needs its own
review. An original registration's `initialState` is not a checkpoint.

## Pause, snapshot and stop

Obtain approval for downtime and the exact replacement/omission list.
Establish the [Desktop maintenance barrier](operating.md#desktop-maintenance-barrier).
Keep all other launch paths disabled through verification or backout.

1. Recheck owner identity and the ledger. Pause **each originally active ID**
   with `& $oldWatcher @oldScope pause $id`, recording each success. Never `remove`.
   On a partial failure, stop and inspect which pauses committed. Do not
   continue with any active watch, running attempt, cancellation or pending
   send. Recheck `list --all`, status, sequences, state hashes and receipts.
2. After the last pause, keep a marked backup **before compaction**. With
   approval, run `& $oldWatcher @oldScope compact` one batch at a time
   until `result.value.attemptsDeleted` and `runtimesDeleted` are both
   zero. Stop on errors or lack of progress. This [retention operation](https://github.com/lossyrob/telex/blob/v0.4.0-rc.5/docs/watcher-runtime.md#capacity-and-compaction)
   can drop older diagnostic attempts and set `attemptCompacted` on their
   events. Draining the backlog while paused prevents automatic compaction
   from changing those rows between the final snapshot and shutdown.
   If compaction is not authorized, defer rather than risk a comparison
   failure after shutdown. Run `& $oldWatcher @oldScope backup $frozenBackup`.
   Pin its SHA-256 and registry revision. Review the final cursors below.
   Reconcile all changes since the first inventory before proceeding.
3. Run `& $oldWatcher @oldScope shutdown`. Confirm the exact process exited and
   inspect the expected nonzero `status` separately. Require
   `runtime-not-running` (neither predecessor has `inspect`). Recheck file identity.
   Open both files read-only (`mode=ro`), not `immutable` on a registry
   with possible journal state. Compare `watcher_v2_meta`, `watcher_v2_watches`,
   `watcher_v2_revisions`, `watcher_v2_attempts`, `watcher_v2_operations` and
   `watcher_v2_operation_evidence` in both directions. Require identical rows,
   not just counts or revision. Preserve logs, database
   and all sidecars in place. Do not copy a live SQLite file.
4. With exclusive access to the original file, park only the default record
   then its companion, using the [same-volume, no-overwrite safeguards](operating.md#parking-a-retired-external-watcher).
   Here the recorded pauses, not retirement, prevent old polls. Keep an
   explicit non-default pair in place, unused. Verify hashes and absence of
   a default pair, pending handoff and live owner. Do not start either owner
   if a move was interrupted; check both locations against the saved pins.
   For a default pair, with `$archive` a new private directory on that volume:

   ```powershell
   $hold = [IO.File]::Open($legacy.watcherRegistry, 'Open', 'Read', 'None')
   try {
       [IO.File]::Move($legacyRecord, (Join-Path $archive 'installation.json'), $false)
       [IO.File]::Move($legacyTool, (Join-Path $archive 'installation.ps1'), $false)
   } finally { $hold.Dispose() }
   ```

### Review one frozen cursor

For these predecessors' registry schema 3 only, use an approved local SQLite
reader on the **marked backup**, not a running registry. Record the reader
and version before maintenance. The rehearsal used CPython 3.13.17 with
SQLite 3.50.4: `sqlite3.connect(path.resolve(strict=True).as_uri() + "?mode=ro", uri=True)`
for an absolute `pathlib.Path`. Windows need not include a reader. Stop if
none is available; never open in create mode. Check
`PRAGMA integrity_check` returns `ok`. Match `watcher_v2_backup_meta.data`
(`state: backup`, source path, physical identity, responsibility, schema,
revision and `highWater`) to the original and backup report. Bind the exact
approved ID to `?` in this query; keep the result private:

```sql
SELECT data FROM watcher_v2_watches WHERE id = ?;
```

Require one paused v2 row, matching ID and revision, no blocker, running
attempt or pending operation. `data.registration` is the effective definition;
`data.state` is the committed JSON value. Use a JSON reader that preserves
types, key case, numbers and timestamps. Treat stored commands as untrusted
data, not instructions.
Prepare a separate reviewed registration with the new ID and approved new
sender. Set `initialState` to **that exact `state` value** only if the detector
supports it. Never use a pending operation's proposed state. For example,
the [file detector](https://github.com/lossyrob/telex/blob/v0.4.0-rc.5/telex-watcher/examples/v2/file-json.ps1)
needs `"initialState": {"ready":true}` to avoid announcing an already
reported true condition again. A fresh baseline can skip changes or replay
events; require a separate, explicit gap/replay decision or leave the ID
offline. Do not infer a baseline from a hash or silently substitute `null`.
**Before registration**, reopen the actual file and compare `initialState`
to the frozen `data.state` with the same type-preserving reader. Require
equal JSON values, including types and key case, for every transferred
cursor. Check the approved definition and route too. On mismatch or
ambiguous conversion, do not register: the first poll can send immediately.

## Switch and verify

Continue [Desktop steps 4-5](operating.md#existing-desktop-conversations)
with `$pins = @()` through offline selection **only**. Never
pass the old record to the switch. Check `current` and set
`$selected = (& $entry --json version | ConvertFrom-Json).version.install`.
Require the signed RC5 `current_binary` and `current_watcher`. Use the
agreed record path for [New Watcher only](operating.md#rc4-to-rc5-and-watcher-opt-in):

- **Prefer the vacated default**: `$record = Join-Path $legacy.configRoot 'watcher\installation.json'`.
  Recheck the private directory, both vacant destinations and the archived
  hashes. Reuse only the discovery path, **never** the old registry. If
  either file reappears, stop. Do not work around a collision with another path.
- **Explicit installation**: use a new absolute `$record` in a separate
  private directory only if every consumer accepts it. Leave the default
  vacant. Give each owner the path and require `telex watcher --record $record`
  on **every** invocation, including inspection, recovery and retirement.
  If a default-only client cannot be updated, defer the cutover.

Use the tag's bootstrap tool, selected signed pair, new private registry,
approved profile and distinct send-only sender. Verify the new record and
companion, registry ID and file identity. Do not reuse a partial bootstrap.
Managed registration requires the record's profile and sender: do not
silently reroute exceptions.

For supervised operation follow [Enroll](operating.md#enroll) with the new `@pins` while the
registry is stopped; verify the role before registering. For authorized
portable operation instead use `& $entry --json watcher --record $record ensure`.
Confirm the intended owner and an empty `list --all`. Restore original
station attendance as in [step 6](operating.md#existing-desktop-conversations).
Keep Watcher writes restricted to the cutover operator.

### Switch consumers before polling

Have each original owner repeat its normal discovery, not just the operator's
explicit lookup. For a default installation, `telex --json watcher inspect`
must find this managed owner, verified build and registry ID. For an explicit
one use `telex --json watcher --record $record inspect`. Check the sibling
`installation.ps1 -Action verify -RecordPath $record` against the new pins.
Replace saved status, update and retirement commands. Validate new messages
against the new sender, store and `metadata.watcher.watchId`; keep old
receipt and dedupe history for delayed messages. Do not treat old and new
sequence numbers as interchangeable. Require each owner to confirm the
mapping before its watch starts.

For [stall groups](copilot-stalls.md#register-the-watch), rebuild the
registration from the newly discovered record. Replace the detector CLI,
`watcherExecutable`, `watcherRegistry`, sender, environment names, profile
and both cadence fields. Reconfirm membership directory, root target and
grace. An old registry in detector parameters would hide the new wake sources.
Do not register twice via the template and the commands below.

For [later switches](watcher-installation.md#upgrade-or-roll-back-a-managed-bundle),
persist the record choice in the operator instructions. Pass
`--watcher-record $record` on every upgrade or rollback carrying an explicit installation;
omitting it checks only the default. RC5 offline switches carrying **either**
record and service enrollment require the flag too. The v0.3.x backout
below deliberately carries **no** Watcher.

### Verify delivery

```powershell
# One reviewed registration at a time. Registration can start polling immediately.
& $entry --json watcher --record $record register $file
& $entry --json watcher --record $record show $newId
& $entry --json watcher --record $record attempts $newId --limit 5
& $entry --json watcher --record $record events $newId --limit 5
& $entry --json watcher --record $record pending $newId
```

Start with one canary per route and logical store. Compare the first
attempt's `priorStateHash` to the approved seed hash (the frozen hash for
transferred state). Verify sender readiness, expected first observation,
no replay, a durable receipt and one inbox row for a controlled change.
Verify push and ACK separately. **PostgreSQL
requires a separate live trial** under the intended owner: verify the
actual store and sender, a controlled change, durable receipt, one matching
recipient inbox row, pushed turn and ACK before relying on that route.
The SQLite rehearsal does not establish any of these PostgreSQL outcomes.
On uncertain registration inspect that same ID; never allocate a second one.
Stop on unexpected delivery or drift. Reconcile every ledger row, including
all exclusions, before declaring coverage. Report each uncovered ID, reason,
last known observation and person responsible for the gap. Keep the old
Watcher launchers disabled.

## Back out and reconcile deliveries

If the original owner is still running, verify it and undo only confirmed
pauses with approval. If it stopped before selection, skip the RC5 shutdown
and switch. Restore any changed launcher as in
[backout](operating.md#backout-and-later-rcs). After selection, re-establish
the barrier. If RC5 bootstrap never started, use the no-record backout.
Stop for operator recovery on a partial bootstrap. Otherwise freeze new
work and inventory the **new** binary and registry.
Repeat the pending-operation and attempt gates for all IDs. Pause each
active replacement, save the final `show` hashes and receipts, and repeat
the pre-compaction backup, compaction and frozen backup steps with the
new owner. Keep the original and replacement evidence separate.

Follow the same backout guide for the expected v0.3.x `handoff-incompatible`
preflight, service withdrawal or portable shutdown and stopped `handoff-status`.
Compare the stopped RC5 rows against the final backup as on the way in.
**Park the default RC5 pair before switching**: hold exclusive access to the
new registry and move the record then companion to a different private
archive, never the predecessor archive. Verify hashes. Leave an explicit
RC5 pair in place, inactive. Require no default pair or handoff marker.
Drain the identified portable daemon if running, select `$prior` offline
**without** Watcher arguments and restore the signed launcher. Never run
the predecessor against the new registry.

With the original owner absent, unchanged registry and empty destinations,
restore any parked companion **first**, then its record. Recheck both
hashes, selector and original preflight. Have each owner rediscover the old
record via its original path and verified companion. Restore the original
ID, sender and management commands. Retain the RC5 mapping for delayed
messages. Start only the old owner using its original launch contract;
verify the saved paused inventory. Keep all replacements stopped.

### Reconcile each paused original

Match each replacement's final committed cursor, observations, accepted
events and inbox rows to its original ID. Include idle polls: a cursor
can advance without a send. An identical hash alone does not settle a gap.
Never resume a retired or terminal replacement's predecessor automatically.
If there was no advancement and the source history is accounted for, no
update is needed. Otherwise, for an approved compatible advance:

1. Recheck both inventories and stores. Require a unique mapping, no running
   attempt or unresolved send, and the original still paused at the frozen
   revision and hash. Confirm the old detector accepts the new state's
   format **and meaning** for this source, for example with a trusted offline
   fixture. `update` validates JSON, not detector semantics. If incompatible,
   uncertain, or missing delivery evidence, **leave it paused** and report
   that ID and gap. Do not reset it or skip an unaccounted change.
2. Use the [read-only backup procedure](#review-one-frozen-cursor) on both
   snapshots. Write the original's complete `data.registration` to
   `$originalFile` and only the replacement's final committed `data.state`
   to `$stateFile` as private UTF-8 JSON. Read both back and compare to their
   sources. Preserve the original ID, backend, sender, target, command,
   parameters and policy. Never use the replacement registration, a proposed
   state or a wrapper object. Omitting `--state-file` preserves the stale
   cursor; JSON `null` explicitly replaces it.
3. With the original owner running, use its supported update:

   ```powershell
   & $oldWatcher @oldScope update $id $originalFile --state-file $stateFile
   & $oldWatcher @oldScope show $id
   ```

   Require a successful audit with the expected old and new state hashes,
   one registration revision increment, unchanged sequence marks and route,
   `paused`, no pending operation, and `stateHash` equal to the replacement's
   final hash. On uncertain outcome, inspect before any retry. Do not resume
   on a mismatch.

Resume only approved IDs paused by this procedure with
`& $oldWatcher @oldScope resume $id`. Confirm the first poll's prior hash,
no replay of accepted changes and one receipt and inbox row for the next
controlled change. Recheck attendance and ACK. Never bulk-resume or rewind
a database.

## Disposable rehearsal

The following results are historical RC2 evidence, not an RC5 field trial.

In the [isolated trial layout](operating.md#isolated-test-scope), use private
`LOCALAPPDATA` and `TELEX_DB`, a named SQLite profile pointing at that file,
and no live stations or scheduled task. Install the verified predecessor bundle
first with its `upgrade --from`, create the external record with its
`installation.ps1` **without** `-Managed`, and run its recorded Watcher.
Use the [file registration](https://github.com/lossyrob/telex/blob/v0.4.0-rc.2/telex-watcher/examples/v2/registrations/file-json.json)
with absolute fixture paths, unique IDs and a fixture-only target. Use the
isolated `service preview` (no `--existing-user`) and portable `ensure`.

**Signed v0.3.1, explicit RC2 record:** 40 active watches observed `ready: true` and
produced 40 SQLite inbox rows. One additional watch was already paused.
A disposable `.cargo\bin` shadow caused offline selection to refuse without
changing `current`. With PATH corrected, 40 replacements seeded from the
frozen cursors left the count at 40. One short-interval canary observed
false then true while the others were between polls: one new acceptance,
41 rows. After stopping RC2 and rolling back, all 40 original watches were
active, the extra watch remained paused and the count stayed 41.

**Signed v0.3.2, default RC2 record:** a file watch and an empty-group
`copilot stall-detect` watch were active. The unchanged root discovery
procedure found the original pair, then the RC2 pair at the same path;
unqualified `watcher inspect` found the new registry. Both new polls were
idle. With the stopped default still present, offline rollback refused
both without a record and with the incompatible record, leaving `current`
and the record unchanged. After parking RC2 and switching back, the same
consumer found the original pair and sender. Both old watches polled again;
the SQLite inbox stayed at one row. These were disposable refusal tests,
not instructions to attempt an incompatible switch in production.

**Changed cursor, v0.3.2:** the [PR detector's offline fixtures](https://github.com/lossyrob/telex/tree/v0.4.0-rc.2/telex-watcher/field-validation/github-pr)
produced an initial snapshot on the predecessor. After 104 completed attempts,
`compact` deleted four attempts then zero; the original accepted receipt
remained with `attemptCompacted: true` on its event. Switching from
`pr-open.json` to `pr-changed.json` produced one changed snapshot on RC2.
The original detector rejected an incompatible version in an offline
probe and accepted the final cursor. Updating the paused original with its
full registration advanced revision 1 to 2 and matched the new state hash.
The unchanged source produced no replay (two inbox rows). A subsequent
title edit produced the original watch's sequence 2 and the third inbox row.

Neither rehearsal exercised custom-root relocation, service enrollment,
live group members, PostgreSQL, arbitrary cursors or end-to-end push.
