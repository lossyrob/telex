# Telex Watcher - Production Contract

## Status

**Normative design specification.** This document defines the production
contract for Telex Watcher, a separately supervised application that runs
trusted local detector commands outside agent sessions and emits normalized
Telex messages.

The implemented vertical spike and its evidence remain documented in
[Generic Watcher Spike Report](../generic-watcher-spike-report.md). The original
production boundary is recorded in
[ADR 0046](DECISIONS.md#0046--watcher-runs-provider-neutral-trusted-local-detectors-with-receipt-gated-state).
The minimal v2 authoring, registration, identity, and compatibility direction is
recorded in
[ADR 0050](DECISIONS.md#0050--watcher-v2-uses-minimal-command-registration-and-runtime-owned-event-identity).

The v2 Rust runtime and its local management CLI are documented in
[Watcher runtime and administration](../watcher-runtime.md). The same-user
management transport is recorded in
[ADR 0055](DECISIONS.md#0055---watcher-cli-administers-the-registry-owner-through-a-same-user-local-endpoint).
Service packaging and operational hardening remain separate work.

Mechanism-level Telex membership, liveness, lease, delivery, receipt, and
disposition semantics remain governed by [daemon.md](daemon.md). Telex core
treats Watcher event metadata as opaque. The namespacing guidance in
[EXTENSIONS.md](proposals/EXTENSIONS.md) is compatible with this contract but
remains a proposal and is not an interpretation dependency for Watcher.

The **Telex Watcher application** is unrelated to the daemon message-recipient
category named `watchers`. This document does not extend or reinterpret that
recipient role.

## Product boundary

Watcher has one purpose:

```text
trusted local detector
        |
        | versioned request/result
        v
Telex Watcher
        |
        | fixed-route event
        v
durable Telex send
```

Watcher:

- runs as a persistent per-user process outside agent sessions;
- executes trusted local observational commands on a bounded schedule;
- persists registration, opaque state, attempts, pending sends, event evidence,
  recurrence diagnostics, and health;
- owns backend, sender, target, attention, disposition, cadence, timeout,
  environment, process bounds, and retry policy;
- generates stable event identity and commits event-producing state only after
  durable Telex acceptance;
- performs one reaction only: send a Telex message; and
- uses the shared Telex Application Client contract owned through issue #12.

Watcher does not:

- interpret GitHub, Azure DevOps, HTTP, file, or provider semantics;
- decide provider cursor, replay, downtime, or recurrence policy;
- execute a configurable post-detection action;
- merge, approve, mutate, launch, or orchestrate downstream work;
- accept remote registration or replacement of executable code;
- claim to sandbox or attest the bytes of same-user detector commands;
- require manifests, script pinning, kind allowlists, provider preflight,
  provider fixtures, or a template framework;
- provide hosted webhook ingestion or multi-host failover; or
- define a Watcher-specific public Telex client API.

Provider behavior belongs in trusted user-owned detector code. Consequential
action belongs to the recipient woken by Telex.

## Ordinary authoring flow

The ordinary workflow is deliberately short:

1. Write or copy a local observational script.
2. Optionally run it with a sample v2 request.
3. Register its command, cadence, timeout, backend, and fixed route.
4. Leave Watcher running outside the agent session.
5. Inspect Watcher status and attempt diagnostics if it fails.

Manifests, hashes, pinning, provider preflight, downtime declarations, fixtures,
and deeper conformance tests are project choices. They are not prerequisites for
ordinary registration.

The [optional v2 examples](../../telex-watcher/examples/v2/README.md) provide
copyable GitHub, Azure DevOps, HTTP/JSON, file, and command observations with
local fixture checks. They are teaching material, not runtime or operational
acceptance evidence.

## Terms

| Term | Meaning |
|---|---|
| **Runtime** | One Watcher process incarnation. Each process has a fresh, never-reused runtime ID. |
| **Watch** | A durable local registration containing a detector command and generic Watcher policy. |
| **Detector** | A trusted local command that observes a source and returns one structured result. |
| **Non-detaching detector** | On macOS, a trusted detector whose root and every local descendant remain in the Watcher-assigned attempt process group for the full attempt. It does not daemonize, create another session or group, or delegate attempt-scoped local background work outside that group. |
| **Attempt** | One bounded detector execution against one committed prior state. |
| **Pending operation** | A durably staged event transition that has not yet been proven accepted or rejected. |
| **Event sequence** | A strictly increasing, never-reused integer allocated within one permanent watch ID. |
| **Event ID** | A runtime-generated globally unique alias bound one-to-one to `(watchId, eventSequence)`. |
| **Operation ID** | The retry-safe Application Client identity for one exact Telex send operation. |
| **Normalized event** | The fixed-route Telex message plus Watcher provenance. |
| **Committed event evidence** | Durable receipt and state-transition evidence for an accepted event identity. |
| **Recurrence hash** | A canonical hash of fixed route/policy plus detector event content, excluding runtime identity and receipt fields. |
| **Lifecycle** | The durable watch state: `active`, `paused`, `terminal`, or `removed`. |
| **Eligibility** | Whether a watch may start a detector attempt: `eligible`, `reconciliation-pending`, or `inactive`. |
| **Health** | The current operational condition of a runtime or watch, separate from lifecycle and eligibility. |

## Runtime architecture

Watcher is an application, not part of the local exchange:

```text
local management CLI
        |
        | same-user local endpoint
        v
Watcher runtime <----> Watcher registry/state
        |
        +----> Telex Application Client
        +----> bounded detector child processes
```

The registry is local administrative state. Registration and executable
mutation are local-only. Telex messages cannot add, update, or replace detector
commands.

The first production runtime supports one process per registry. A runtime may
serve many watches and many stable sender addresses. Multi-host ownership or
failover for one registry/watch is deferred.

Before sender attachment, scheduling, reconciliation, or registry mutation, the
runtime must acquire exclusive ownership keyed by the canonical physical
registry identity. Ownership is process-lifetime and PID/start-time reuse-safe.
A second runtime fails startup nonzero without touching sender membership or
registry state and exposes a supervisor-visible `registry-already-owned`
diagnostic. This application lock is separate from the Telex daemon's store
ownership and lease epoch.

## Watch registration v2

The canonical machine-readable input shape is
[watcher-registration-v2.schema.json](schemas/watcher-registration-v2.schema.json).

Required registration input is limited to command identity, generic execution
bounds, backend selection, and fixed routing:

| Field | Required | Contract / default |
|---|---:|---|
| `schemaVersion` | yes | `2`. |
| `id` | yes | Stable lowercase ASCII watch ID matching `[a-z0-9][a-z0-9._-]{0,127}`. A removed ID is tombstoned and never reusable. |
| `command` | yes | Local argv with a non-empty executable and zero or more arguments. No shell interpolation is implied. |
| `intervalSeconds` | yes | Requested cadence, subject to product minimum/maximum bounds and jitter. |
| `timeoutSeconds` | yes | Detector execution timeout, subject to product bounds. |
| `backendProfile` | yes | Explicit configured Telex backend/profile name. Credentials are not copied into registration. |
| `sender` | yes | Stable Telex sender responsibility. |
| `target` | yes | Fixed Telex target. |
| `attention` | no | Defaults to `next-checkpoint`. |
| `requiresDisposition` | no | Defaults to `true`. |
| `workingDirectory` | no | Registration command's current absolute directory is captured, validated, and persisted when omitted. |
| `environmentAllowlist` | no | Inherited environment variable names. Defaults to `[]`. |
| `sharedObservation` | no | Opt into a subscriber-neutral detector request and optional exact event-kind routing. Omit for ordinary independent execution. |
| `parameters` | no | Opaque detector parameters. Defaults to `{}`. |
| `initialState` | no | Initial opaque committed state. Defaults to `null`. |

Minimal registration example:

```json
{
  "schemaVersion": 2,
  "id": "github-pr-133",
  "command": [
    "pwsh",
    "-File",
    "C:\\watchers\\github-pr.ps1"
  ],
  "intervalSeconds": 300,
  "timeoutSeconds": 30,
  "backendProfile": "pg-rde-telex",
  "sender": "service:watcher/github",
  "target": "project:telex/node:133"
}
```

Registration validates schema version, watch ID, argv, timing bounds, addresses,
backend/profile name, working directory, environment variable names, and opaque
JSON size/canonicalizability before persistence.

Every successful update increments `registrationRevision`. `id`,
`backendProfile`, `sender`, and `target` are immutable for the lifetime of a
watch ID. Changing backend or route requires a new watch ID and the explicit
state-migration decision described below. Updates may change command, working
directory, cadence, timeout, attention, disposition, environment names,
parameters, sharing policy, or committed state only when no pending operation exists. A pending
operation rejects registration update and retains its captured revision, route,
policy, and payload until it is resolved or retained by removal.

### Opt-in shared observations

Each subscription is a normal registration with its own ID and target. A
`sharedObservation` object requires `sourceId` and `semantics` (the adapter's
behavior version). These and the optional `credentialScope` and
`visibilityScope` use the watch ID syntax. All four must be **non-secret**.
The trusted adapter or operator must establish equivalent credentials and
payload visibility. Watcher cannot verify these assertions with the provider.
Omitted or null scopes, or `unknown`, `dynamic` or `recipient-dependent` in
any label, require separate reads. Never use a token as a label.

Within one owner, up to 16 due, eligible, sender-ready watches may share a
contained process. Require identical labels, bound logical store, backend
profile, sender, argv, canonical directory, environment name list, interval,
timeout, and wire representations of parameters and committed state. Do not
cache results, join a running read, or wait for another watch. Pending sends
and running attempts exclude their watches. A diverged cursor gets a separate
read until it matches again.

The optional `eventKinds` list contains 1-64 distinct, case-sensitive kind
strings with the detector kind limits. Omit it for all events. Match the
whole kind, never a prefix. This selects notifications, not access: every
member must be allowed to see the entire result. After result validation,
a nonmatch commits the proposed cursor as an eventless success, preserving
terminal status. It allocates no event sequence. Each match stages a separate
immutable operation and commits only on its own durable acceptance. One
recipient's retry never advances another cursor. Source failures advance none.

Persist a distinct attempt per member with the same `observationId` and
containment evidence. Recheck each member before commit. Pause, update or
remove discards that member's result, cancelling the child only when no
participant remains. Restart reconciles each attempt and operation separately.

### Command and working-directory semantics

Watcher executes the argv directly and never inserts a shell. A supplied working
directory must be canonical and absolute; when omitted, registration captures
the command's current absolute directory. The persisted value is inspectable
through management status.

On macOS, the command runs under the non-detaching detector contract. Ordinary
fork/exec that preserves the assigned attempt process group is supported.
`daemon`, `setsid`, process-group changes, spawn attributes that create another
group or session, and attempt-scoped local background work outside that group
are nonconforming. Provider network calls are not local descendant processes
and are unaffected. No registration field selects this behavior; it is the
macOS host execution contract.

An absolute `argv[0]` names the executable directly. A non-absolute value is
resolved on each attempt through the controlled launch baseline: platform
executable-search path, system root, user home, temporary directory, and locale
values captured from the supervised runtime environment, plus explicitly
allowlisted per-watch variable names. Allowlisted values override baseline
values with the same name. No other ambient environment is inherited.
Users who require stable command resolution choose an absolute path or a
trusted wrapper. Watcher records the attempted argv and working directory for
diagnostics but does not claim script-byte provenance.

A missing working directory, unresolved executable, or non-executable command is
a typed process failure. It does not advance state or allocate an event. Normal
bounded failure backoff applies.

### Core versus optional project hardening

These concerns are absent from v2 registration and runtime semantics:

- manifests or template descriptors;
- script digests, pinning, or follow-path modes;
- provider vocabulary validation or allowed prefixes (opt-in routing does not
  reject detector results);
- provider preflight;
- provider cursor/downtime declarations;
- provider fixtures or provider conformance suites; and
- provider/credential budgets.

Projects may implement them in detector code, command wrappers, examples, tests,
or later separately versioned optional tooling. "Optional" does not mean an
optional v2 registration field.

Watcher retains only provider-neutral invariants: strict versioned envelopes,
canonicalizable opaque JSON, fixed content and process bounds, single-flight
execution, generic scheduling/backoff, fixed routing, receipt-gated commit,
runtime identity evidence, diagnostics, and recurrence metrics.

## Lifecycle, eligibility, and health

Lifecycle remains intentionally small:

| Lifecycle | Meaning | Legal transitions |
|---|---|---|
| `active` | Watch is enabled. It schedules only when eligibility is `eligible`. | `paused`, `terminal`, `removed` |
| `paused` | Detector attempts are disabled. May be operator-selected or health-blocked. | `active` through explicit resume or an applicable finite reconciliation/send-retry grant, `terminal` through late acceptance of a staged terminal event, `removed` |
| `terminal` | Detector completed the watch. No further detector scheduling. | `removed` |
| `removed` | Administratively removed but identity, tombstone, and unresolved evidence are retained. | none |

Eligibility is a separate scheduling axis:

| Eligibility | Meaning |
|---|---|
| `eligible` | An active watch may start a detector attempt when due. |
| `reconciliation-pending` | A pending operation bars detector execution while its original send outcome is reconciled. |
| `inactive` | Lifecycle does not permit detector attempts. |

Health is `ready`, `degraded`, `blocked`, or `inactive`.

Legal combinations include:

| Lifecycle | Eligibility | Health | Meaning |
|---|---|---|---|
| `active` | `eligible` | `ready` | Eligible and operating normally. |
| `active` | `eligible` | `degraded` | Eligible, but a bounded attempt or sender condition failed. |
| `active` | `reconciliation-pending` | `degraded` | Bounded automatic reconciliation is in progress; no detector attempt may start. |
| `paused` | `inactive` | `inactive` | Explicit operator pause. |
| `paused` | `inactive` | `blocked` | Non-transient condition requires operator action. |
| `terminal` | `inactive` | `inactive` | Detector completed. |
| `removed` | `inactive` | `inactive` | Administratively removed; evidence retained. |

`blockedReason` is non-null only for `paused`/`blocked`. V2 reasons are:

- `receipt-outcome-unresolved`;
- `send-retry-exhausted`;
- `send-permanently-rejected`;
- `operation-identity-conflict`;
- `logical-store-mismatch`;
- `unsupported-registration-version`; and
- `orphan-containment-unproven`.

Address occupancy never controls lifecycle. A target or sender becoming
unoccupied does not silently cancel or expire a watch.

Eligibility is watch-local. Even an active/eligible watch may wait on
runtime-wide concurrency, backoff, sender readiness, or containment setup for a
new attempt. Those external execution gates do not rewrite watch eligibility.
Uncertainty about containment from a prior runtime is different: it keeps the
watch ineligible and, when proof cannot be made, transitions it to
paused/inactive/blocked with `orphan-containment-unproven`.

## Detector protocol v2

Detector-request stdin is ordinary valid JSON, not necessarily RFC 8785/JCS
canonical bytes. Strict request validation, I-JSON and canonicalizability
requirements, schema and byte limits, and the admitted numeric model remain
unchanged. RFC 8785 canonical encoding remains authoritative for hashes and
durable evidence and MUST NOT replace the request transport encoding.

Watcher invokes a detector with a single JSON request on stdin. The normative
shape is
[watcher-detector-request-v2.schema.json](schemas/watcher-detector-request-v2.schema.json).

```json
{
  "schemaVersion": 2,
  "attempt": {
    "id": "attempt-uuid",
    "now": "2026-07-30T18:00:00Z"
  },
  "watch": {
    "id": "github-pr-133",
    "activatedAt": "2026-07-30T17:45:00Z",
    "lastSuccessAt": null,
    "parameters": {
      "repo": "lossyrob/telex",
      "pullRequest": 133
    }
  },
  "state": null
}
```

`attempt.now`, `watch.activatedAt`, `watch.lastSuccessAt`, parameters, and
committed opaque state give detector code enough generic facts to implement its
own provider cursor, replay, recurrence, and gap policy. A detector may persist
additional timing facts in opaque state. Watcher does not interpret them.

`activatedAt` is set when a v2 registration first becomes active and is replaced
on each explicit operator resume after a paused state. Active registration
updates, successful late reconciliation, and administrative reconciliation or
send-retry grants do not replace it. Such grants also preserve `lastSuccessAt`;
only explicit `Resume` replaces `activatedAt`. `lastSuccessAt` is `null` until
the first successful evaluation commits. It advances to
`attempt.now` when an `idle` result commits, an event is durably accepted and
commits, or an eventless/accepted terminal result commits. Detector degradation,
process failure, pending/unknown send outcomes, and rejected sends do not
advance it. Explicit resume does not clear it.

For `sharedObservation`, even a lone or incompatible subscriber uses the
same v2 request shape with `attempt.id` set to the observation ID, `watch.id`
set to `sourceId`, `watch.activatedAt` set to `attempt.now`, and
`watch.lastSuccessAt` set to `null`. Individual activation and success times
remain in the registry. Do not opt in a detector that needs those fields or
the subscriber ID; keep replay timing in the opaque cursor instead.

All request timestamps are RFC 3339 UTC values ending in `Z`, with whole-second
or millisecond precision. They are wall-clock evidence, not a monotonic clock;
detectors that compare gaps must tolerate equal or backward-adjusted values and
persist any stricter monotonic policy in opaque state.

The detector exits zero and writes exactly one JSON result to stdout. The
normative shape is
[watcher-detector-result-v2.schema.json](schemas/watcher-detector-result-v2.schema.json).
Stdout is reserved for that one JSON document. Human-readable diagnostics and
tool chatter use bounded stderr.

```json
{
  "schemaVersion": 2,
  "outcome": "event",
  "nextState": {
    "lastReviewId": 8421
  },
  "event": {
    "kind": "github.pull-request.review",
    "subject": "External review received on PR #133",
    "body": "A reviewer requested changes.",
    "metadata": {
      "reviewer": "example",
      "reviewState": "CHANGES_REQUESTED"
    }
  }
}
```

The detector does not author event identity. `event` has no `id`,
`eventSequence`, or `operationId`. It also cannot set backend, sender, target,
attention, disposition, cadence, timeout, or an action.

The outer request/result objects are strict. Unknown fields are rejected.
Detector `parameters`, `state`, and `nextState` remain arbitrary JSON.
`event.metadata`, when present, is an arbitrary JSON object.

All opaque values must be valid I-JSON and RFC 8785 canonicalizable. The parser
rejects duplicate object member names, invalid Unicode, non-finite numbers, and
numbers outside the canonicalizer's supported interoperable range.
Noncanonicalizable registration input is rejected. Noncanonicalizable detector
output is `diagnosticCategory = canonicalization-failed`: no send or state
advancement, and normal bounded failure backoff applies.

The v2 runtime accepts v2 registrations and detector results only. An unsupported
version never advances state or sends. Version selection is explicit; later
major versions require an explicit compatibility or migration decision.

### Outcomes

| Outcome | Event | State behavior | Lifecycle behavior |
|---|---|---|---|
| `idle` | forbidden | Explicit `nextState` commits immediately; omission preserves prior state | remains active |
| `event` | required | `nextState`, or unchanged prior state when omitted, commits only after durable Telex acceptance | remains active |
| `terminal` | optional | Event-producing state is receipt-gated; eventless explicit state commits directly; omission preserves prior state | becomes terminal after commit |
| `degraded` | forbidden | Must not contain or advance `nextState` | remains active with failure/backoff |

An `idle` state advance asserts that the detector successfully evaluated the
source and intentionally classified all observations through the new cursor as
non-actionable. A detector must not advance past work it did not evaluate.

A bare `terminal` result with neither `event` nor `nextState` is valid. It leaves
prior state unchanged, records the attempt, and transitions the watch to
terminal.

For every outcome that permits state, omitted `nextState` means unchanged
committed prior state. Explicit JSON `null` is a real state value and commits
`null`; it is not equivalent to omission. Omission never creates an undefined
state.

Process exit status is separate from detector outcome. Nonzero exit is an
execution failure, not `degraded`.

### Protocol limits

V2 preserves the established bounded protocol limits:

| Value | Limit |
|---|---:|
| Detector stdout | 256 KiB |
| Detector stderr | 64 KiB |
| Opaque parameters/state/`nextState` | 256 KiB each when serialized |
| Event kind | 256 UTF-8 bytes |
| Event subject | 512 UTF-8 bytes |
| Event body | 128 KiB |
| Detector metadata | 64 KiB serialized |
| Complete normalized Watcher metadata | 80 KiB serialized |

JSON Schema string lengths do not substitute for these UTF-8 byte limits. The
runtime enforces byte caps before send or commit. Oversize or truncated output is
a failure and is never sent as success.

Event kind is detector-owned opaque application vocabulary. It must be non-empty,
contain no disallowed control characters, and remain within the byte cap.
Watcher does not require the v1 lowercase dot-separated pattern or an allowlist.
Telex core continues to carry kind without interpreting it.

## Runtime versus detector responsibility

| Concern | Owner |
|---|---|
| Provider query and credentials used by that query | Detector/project |
| Provider cursor, replay, ignored observations, and downtime-gap policy | Detector opaque state |
| Event kind, subject, body, metadata, and recurrence intent | Detector |
| Command, working directory, environment names, cadence, timeout | Registration/Watcher |
| Backend, sender, target, attention, disposition | Registration/Watcher |
| Process timeout, output caps, single-flight, concurrency, jitter, backoff | Watcher |
| macOS attempt process-group assignment and cleanup | Watcher |
| Keeping detector-created local processes in the assigned macOS group | Detector |
| Event sequence, event ID, operation ID, normalized envelope | Watcher |
| Durable send, receipt reconciliation, receipt-gated state commit | Watcher + Application Client |
| Consequential downstream action | Telex recipient |

## Event identity and receipt-gated state

### Identity invariants

1. A watch ID is a permanent registry namespace allocation. Removed IDs are
   tombstoned and never reused.
2. `eventSequence` starts at 1, increases strictly within a watch ID, and is
   never reused.
3. Sequence allocation is monotonic but not guaranteed dense. A permanently
   rejected or unresolved removed operation may leave a documented gap.
4. `eventId` is generated by Watcher when the sequence is staged and is bound
   one-to-one to `(watchId, eventSequence)`.
5. `operationId` identifies the exact Application Client send operation. It is
   stable across reconciliation and same-operation retry but is not the semantic
   event identity.
6. Retry never changes sequence, event ID, operation ID, route, policy, or
   payload.
7. A later detector event after a successful commit is a recurrence and receives
   the next sequence even when its content matches a prior event.

Recipients may deduplicate by `eventId` or by the canonical
`(watchId, eventSequence)` pair.

### Staging transaction

Before the first send, Watcher atomically persists:

- watch ID, event sequence, event ID, and operation ID;
- attempt ID and captured registration revision;
- fixed backend/profile, opaque logical-store identity, sender, target,
  attention, and disposition;
- committed prior state and proposed next state;
- the complete normalized Telex envelope;
- canonical hashes of prior state, proposed state, and normalized envelope; and
- pending status plus separate reconciliation and send-retry budgets.

Persistent hashes use `sha256:<lowercase-hex>` over RFC 8785 canonical JSON
UTF-8 bytes. Each evidence record identifies the hash algorithm and pre-image
kind. A future algorithm or pre-image change requires a new evidence version;
historical hashes are never rewritten.

The complete values, not only their hashes, must survive restart. This lets
Watcher commit the exact proposed transition after a reconciled acceptance or
retry the exact same operation after a proven rejection without rerunning the
detector.

### Send and reconciliation transitions

| Evidence | Required transition |
|---|---|
| No event or staging failed | No sequence/send/state change. A later attempt may execute normally. |
| Authoritative `not-recorded` | The client proves no operation/result/receipt exists for the staged logical store and exact operation ID, and no durable acceptance occurred. Keep the staged identity and retry the exact same operation under bounded policy. |
| Definite transient rejection before acceptance | Rejection evidence explicitly classifies the condition as retryable. Keep the staged identity and retry the exact same operation under bounded policy. |
| Definite permanent rejection before acceptance | Rejection evidence explicitly classifies the condition as non-retryable. Pause/block with `send-permanently-rejected`; no automatic retry. An audited `close not accepted` operation may tombstone the allocation after external correction. |
| Repeated transient rejection exhausts retry budget | Pause/block with `send-retry-exhausted`. |
| Durable acceptance proven | Atomically commit proposed state, committed sequence, receipt/evidence, and attempt result. |
| `previously-completed` or `duplicate` with matching logical store, operation identity, canonical payload identity, and durable receipt | Treat as proven acceptance and commit. |
| `previously-completed` or `duplicate` with mismatched identity or payload | Pause/block with `operation-identity-conflict`; do not send or commit. |
| Result or receipt refers to another logical store | Pause/block with `logical-store-mismatch`; never authorize retry or commit from that evidence. |
| `partial` result | Commit only if its durable-acceptance axis is proven. If rejection is proven, follow the rejection rows. Otherwise treat as indeterminate. |
| Accepted send but local commit failed | Keep the pending operation; reconcile the original operation and commit when acceptance is proven again. |
| Indeterminate result | Set eligibility to `reconciliation-pending`; do not run the detector or author a replacement send. |
| Reconciliation budget exhausted without accepted/rejected/not-recorded proof | Pause/block with `receipt-outcome-unresolved`. |
| Late acceptance after blocking | Commit; return an event watch to active/ready or transition a staged terminal event from paused to terminal. |
| Late transient rejection or authoritative `not-recorded` after unresolved blocking | Record the proof first, remain paused/inactive/blocked, and change `blockedReason` to `send-retry-exhausted`. A later finite send-retry grant may reactivate exact same-operation send recovery. |
| Late permanent rejection after unresolved blocking | Record the proof, remain paused/inactive/blocked, and change `blockedReason` to `send-permanently-rejected`. No retry grant is available. |
| Removal while unresolved | Stop execution; retain pending operation and unresolved tombstone for later evidence closure without resurrecting the watch. |

Automatic or operator-requested retry is legal only through a retry-safe
Application Client primitive using the exact persisted operation ID, event ID,
sequence, staged logical-store identity, sender, target, payload, and retry
budget. If the supported client
cannot guarantee identity-checkable same-operation retry, recovery is query-only
reconciliation and the watch remains blocked. `Not found` is not sufficient
unless the client defines it as authoritative `not-recorded` for the selected
logical store and exact operation identity; unavailable history remains
indeterminate.

The contract forbids:

- assuming accepted or rejected;
- forced local commit;
- forced discard while keeping the watch live;
- blind resend;
- rerunning the detector while its prior event outcome is unresolved; and
- a timeout that globally chooses an acceptance direction.

This preserves the safe failure direction: a duplicate remains possible in the
accepted-send/local-commit uncertainty window, but consume-before-send loss is
not silently introduced.

### Recurrence and externally inspectable duplicates

After successful commit, every later detector `event` is a new occurrence and
receives a new sequence and event ID. Detector state decides whether a persistent
condition should return `event` again or become `idle`.

Watcher computes `recurrenceHash` from this versioned literal pre-image shape;
omitted detector metadata normalizes to `{}`:

```json
{
  "schemaVersion": 1,
  "route": {
    "backendProfile": "pg-rde-telex",
    "sender": "service:watcher/github",
    "target": "project:telex/node:133",
    "attention": "next-checkpoint",
    "requiresDisposition": true
  },
  "event": {
    "kind": "github.pull-request.review",
    "subject": "External review received on PR #133",
    "body": "A reviewer requested changes.",
    "metadata": {}
  }
}
```

The pre-image is encoded as RFC 8785 canonical JSON and the value is
`sha256:<lowercase-hex>`. A shape change requires a new pre-image
`schemaVersion`; historical hashes are not recomputed. The shape excludes event
sequence, event ID, operation ID, attempt/runtime IDs, receipts, and timestamps.
It is an exact rendered-content diagnostic, not a stable provider condition key;
detector-added timestamps or run IDs intentionally make the hash different.
Health and retained evidence expose:

- `lastRecurrenceHash`;
- `consecutiveIdenticalRecurrences`;
- `firstIdenticalAt`;
- `lastIdenticalAt`; and
- `lastIdenticalEventSequence`.

Watcher does not suppress identical events, apply content-based backoff, or
automatically pause at a universal threshold. Identical content does not prove
provider intent. Cadence is the generic rate bound. Operators may inspect,
pause, remove, change cadence, or correct detector state. Optional operational
tooling may add project-owned thresholds and routing, but must not implicitly
notify the event target.

Every normalized message carries stable Watcher identity, and committed evidence
binds it to Telex message/receipt identity. Duplicate behavior is therefore
externally inspectable even when the accepted-send/local-commit window produces
more than one Telex message for one Watcher event identity.

## Trust, credentials, and environment

Detector commands are arbitrary trusted same-user code. Environment clearing,
timeouts, output bounds, and process containment reduce accidents; they do not
create a sandbox or authorization boundary.

The macOS non-detaching rule is part of that trusted-code boundary. Watcher may
not detect every escape and does not claim to contain work that a nonconforming
detector moves outside the assigned group. A successful macOS containment
receipt therefore attests only to the assigned group, not to arbitrary work
started outside it. Windows and Linux retain the stronger detached-descendant
containment guarantee.

Registration is local-only. A Telex message cannot register, update, or replace
an executable.

Detector processes start from a documented minimal platform launch baseline plus
values for explicitly allowlisted inherited variable names. Registration stores
variable names, never values. Values are read at each attempt. Inherited
allowlist values are not serialized into detector request JSON. Opaque
`parameters` and committed `state` are serialized into the request and retained
by Watcher; detector authors must treat them as sensitive-capable data and avoid
placing credentials there unless their local storage policy explicitly permits
it.

One runtime process may serve many watches. Environment allowlists select names
from that runtime's environment; they do not create separate secret-value
domains. Mutually untrusted watches or watches requiring different values for the
same name must run under separate supervised runtime environments/registries.

An operator may use a named credential or hardening wrapper as part of the
registered command. Watcher does not interpret that wrapper or claim provenance
for the executable bytes it selects.

Stdout/stderr and diagnostic storage are bounded. Values inherited through
token/PAT/key/secret-like allowlist names are redacted from retained stderr on a
best-effort basis. Arbitrary local code and provider error bodies can still
expose sensitive context, so exported diagnostics require review/redaction.

Completed attempts whose stderr was captured retain `stderrExcerpt`: a tail
bounded to 4 KiB (4096 UTF-8 bytes), including a leading `[truncated]` marker
when earlier text is omitted. UTF-8 decoding and sensitive-value redaction
precede tail selection; a cut never splits a UTF-8 character or exposes a
partial configured secret. This persisted bound is independent of the 64 KiB
process capture limit. Empty captured stderr is `""`; unavailable capture and
attempts predating the additive registry migration have `null`.

Registry startup adds missing nullable `stderrExcerpt` and `latestFailure`
fields to existing v2 attempt and watch rows. The hardening build also advances
registry metadata from 2 to 3, independently of detector schema v2. Both changes
are forward-only: earlier builds either reject the metadata version or reject
unknown JSON fields; replacing a binary does not restore compatibility.

When the runtime host exits with `runtime-failed`, it writes a stage-labeled
cause chain to stderr before returning exit code 1. Stages distinguish runtime
and registry open, endpoint bind, runtime start, runtime run, heartbeat and
management-server failures. The entire diagnostic, including its final newline,
is capped at 4 KiB of UTF-8; truncation ends with `[truncated]`.

Runtime-failure diagnostics redact nonempty values from token/PAT/key/secret/
password/credential-like environment names at any length, using the same
case-insensitive name matching as detector stderr. Other inherited values are
redacted only when at least 8 UTF-8 bytes long, so common short shell/CI values
do not corrupt OS error numbers or ordinary messages. Static host stage labels
are never altered by value matching. Diagnostics omit unstructured causes
containing credential-like text, assignments or connection URIs.
SQLite and JSON failures expose error categories/codes or source locations,
not arbitrary database messages or values; task panic payloads are omitted.
Local registry and endpoint paths may appear. Diagnostics are transient stderr
output, including when startup fails before a runtime record exists. No startup
record or logging service is implied. The stdout envelope schema, specific error
codes and exit status are unchanged; the `runtime-failed` message points to stderr.

## Scheduling and execution

The runtime provides:

- bounded global detector concurrency;
- single-flight execution per watch;
- configured cadence within product bounds;
- deterministic per-watch jitter, or a source-specific phase for known shared scopes;
- bounded stdout/stderr draining;
- bounded execution timeout;
- process-tree termination on timeout and graceful shutdown;
- bounded exponential failure backoff; and
- one due execution after restart, never replay of every missed interval.

Provider/credential-wide rate budgets are detector/project policy. The runtime's
generic concurrency, cadence, jitter, timeout, and failure backoff remain the
common floor.

`timeoutSeconds` may exceed `intervalSeconds`. Single-flight execution prevents
overlap: due ticks while an attempt is running coalesce into at most one due
attempt after the current attempt and applicable backoff complete. Health
exposes latest attempt duration and `suppressedDueCount` so effective cadence
loss is visible.

Known shared sources still run immediately on first use and restart. Subsequent
polls align to the first source slot at least one requested interval after
dispatch. Slots are spaced one interval plus one scheduler tick (200 ms)
apart. Alignment can add up to one slot, including after backoff. It never
pulls a poll forward to match another subscriber.

Catch-up and downtime correctness belong to detector policy. The request exposes
activation time, last successful evaluation time, current time, parameters, and
committed opaque state. A detector that requires durable replay or a maximum gap
must encode and enforce that policy itself. Watcher does not silently claim that
a window-only detector is safe after downtime.

## Process containment and restart

Watcher applies an explicit host-specific containment guarantee:

- Windows contains the detector process tree with a kill-on-close Job Object,
  including descendants that create another process group or session.
- Linux contains the detector process tree with the private pipe-owned
  subreaper guardian, including descendants that change groups or sessions.
  The guardian's startup handshake and its terminal-receipt path/nonce identity
  are host-required before detector release.
- macOS contains conforming non-detaching detectors. Watcher assigns one
  process group to the attempt,
  and the detector root plus every process it creates must remain in that group
  until the attempt ends. Work moved outside the group is outside the cleanup
  guarantee. The runtime requires identity-verified sender readiness and
  capability admission before releasing the detector.
- Every other host fails closed before detector launch until a documented and
  tested containment contract is accepted for that host.

Before detector release, Watcher MUST durably persist a versioned, host-specific
containment identity sufficient to distinguish the containment instance, its
owner, and its assigned scope during recovery. The launch gate opens only after
the host's accepted containment setup and durable identity recording succeed.
Any host-required containment-owner handshake and terminal-receipt path/nonce
identity MUST also be established before release. Failure of setup, any required
handshake, or identity recording starts no detector.

On macOS the containment identity MUST name the boot session, guard process and
start identity, assigned process-group ID, PID- and PGID-reuse-safe group
anchor, receipt path, nonce, and `assigned-process-group` scope. The containment
owner remains outside the detector group and observes a private runtime-liveness
channel. Normal root exit, timeout, cancellation, bounded-output termination,
explicit cleanup, or runtime-liveness EOF triggers cleanup of the entire
assigned group.

The implementation MUST NOT infer cleanup from the detector leader exiting. It
MUST retain a PID- and PGID-reuse-safe destructive-ownership anchor through
every nonzero group signal. Before releasing that anchor, it MUST irreversibly
seal every path that can signal the group or reconstruct signal authority from
numeric identity. After exact leader reap, final observation MAY use only a read-only
former-group observation under the public documented contracts of `waitid`,
`proc_listpids` and `kill`, plus native conformance, as specified by
[ADR 0057](DECISIONS.md#0057---macos-containment-uses-capability-based-admission-and-native-conformance).
The completion predicate MUST retain a fresh terminal
`waitid(P_PID, leader, WEXITED|WNOHANG|WNOWAIT)` result and an unsaturated native
`int[2]` `PROC_PGRP_ONLY` census showing only the owned leader, followed by the
irreversible seal, exact reap and `kill(-PGID, 0) == -1/ESRCH`.
Zero or EPERM is never absence. Terminal evidence may be written and durably
synchronized only after this predicate holds; a successful Ended receipt
records that fact, not kernel-proved absence of every transient member.
Failed or ambiguous completion MUST NOT produce a successful receipt.

ADR 0057 accepts the residual of a transient fork, exec or corpse member
invisible to both census and `kill`: a false Ended can leave a stray trusted
detector with closed output that overlaps the next attempt. It cannot authorize
an unrelated process to be signaled. The 20 D items and R4/R5 open obligations
are closed as accepted risk, not proved absence. Per-build kernel, KDK, DWARF
or libsystem equivalence is not an admission or product-validation gate.

The accepted architecture domain is native arm64 and x86_64 on macOS.
Retain kernel/process architecture, `sysctl.proc_translated`,
development/KASAN exclusions and capability checks for the `proc_listpids`
ABI, `int` / `pid_t` sizes and `waitid` `WNOWAIT` support. Translated
runtime/guard execution, development/KASAN kernels, incompatible architecture
and failed or indeterminate required capability, identity or safety checks
MUST be refused before detector release, with the concrete reason. Refusal is
neither a receipt nor absence evidence.
`sysctl.proc_translated` ENOENT is the native/Intel case, not an indeterminate
failure; hosted runners and VMs are not admission failures. A translated
detector descendant remains an ordinary assigned-group member.

Under the operator's [admission clarification](https://github.com/lossyrob/telex/issues/172#issuecomment-6835298564),
there is no macOS minimum, maximum, per-major, exact-build or UUID admission
allowlist. Version collection is optional and diagnostic-only; its value or
absence MUST NOT independently reject execution or produce a warning.
An older, newer or conformance-unvalidated version alone MUST NOT trigger a
warning. Native conformance remains an engineering coverage duty, not an
admission list or a claim that every version works. The earlier macOS 15 floor
and new-major admission wording are superseded; genuine safety checks remain.
Source builds support this domain through the private per-attempt guard;
release-archive packaging and distribution remain separate.

An ordinary per-attempt private guard is Watcher runtime machinery, not a helper
service, only when it is unprivileged, ephemeral, shipped with the runtime,
controlled by inherited private handles, exposes no reusable endpoint, and
exits after evidence finalization. A privileged, entitled, installed,
persistent, shared, launchd-managed, brokered, or VM-backed component requires a
new operator decision.

Guard failure before detector release starts no detector. Guard failure after
release is never successful cleanup. Watcher may attempt bounded cleanup only
while the persisted ownership identity is still verified. Without an
identity-matched durable terminal receipt, the watch enters
`orphan-containment-unproven`, remains paused, and starts no replacement
attempt.

After restart, Watcher clears containment automatically only from an
identity-matched durable terminal receipt or a changed boot-session identity
that proves the old processes cannot still exist. A missing guard, missing or
malformed receipt, stale nonce, identity mismatch, or ambiguous assigned-group
state remains `orphan-containment-unproven`. Watcher MUST NOT signal a persisted
numeric PID or PGID without current reuse-safe identity verification.

Runtime restart also preserves the existing durable lifecycle requirements:

1. Runtime startup marks prior `running` runtimes `interrupted`.
2. Unfinished detector attempts close as `runtime-interrupted` with no event
   allocation, state commit, or send.
3. Pending operations survive restart and reconcile before that watch becomes
   eligible.
4. An affected watch remains ineligible until the new runtime proves prior
   containment ended.
5. If containment proof cannot be made, the watch is paused with
   `blockedReason = orphan-containment-unproven`.

Containment evidence never authorizes a Telex send retry, detector-state commit,
automatic resume, or bypass of sender, receipt, store-binding, or readiness
fences. Existing pending operations continue to reconcile under their own
receipt/store evidence while the watch remains ineligible; any same-operation
retry or state commit follows those independent fences. A macOS terminal
receipt records only that the ADR 0057 completion predicate held, subject to
the accepted transient-invisibility risk. It does not attest to work that
violated the non-detaching contract.

Runtime and hardening nodes own native mechanisms and destructive evidence. The
default Telex coordination daemon is never used for destructive proof.

## Failure and recovery

Daemon restart or replacement and backend connection loss are recoverable sender
outages, not runtime exit conditions. The Watcher keeps its runtime identity,
registry ownership, management endpoint and heartbeat while the sender is
unavailable. Health marks the affected sender non-ready and retains the client
error or lifecycle failure evidence. No new detector attempt or send starts for
that sender while it is non-ready; other ready senders remain independently
eligible.

Send-side bootstrap, transport or capability failures invalidate cached sender
readiness immediately and request membership reconciliation. They do not consume
further send attempts while waiting for readiness to be proved again. Receipt
queries remain independent and never infer non-acceptance from a sender failure.

An in-flight detector can finish during an outage, but its event-producing state
cannot commit without durable acceptance. An uncertain send retains the exact
pending operation and follows receipt-first reconciliation; recovery never
allocates a replacement identity or blindly resends. When the daemon or backend
returns, normal bounded membership reconciliation reattaches the sender and
eligible watches resume without a Watcher restart or operator repair command.
Existing receipt, logical-store, containment and exhausted-budget fences still
apply.

Only registry, ownership, management-transport, heartbeat or attempt-task
failures may end the runtime. An unplanned host failure reports the failing
stage and redacted stderr cause chain described in
[Runtime failure diagnostics](../watcher-runtime.md#runtime-failure-diagnostics).
Explicit graceful shutdown remains a normal exit.

| Condition | State/send effect | Lifecycle/eligibility/health | Recovery |
|---|---|---|---|
| `idle` | commit valid `nextState`; no send | active/eligible/ready | none |
| accepted `event` | atomic event/state/attempt commit | active/eligible/ready | none |
| accepted terminal event | atomic commit | terminal/inactive/inactive | remove when desired |
| eventless terminal | direct state/attempt commit | terminal/inactive/inactive | remove when desired |
| `degraded` | no state/send | active/eligible/degraded + backoff | later successful attempt |
| nonzero exit, malformed/oversize/noncanonical result, timeout | no event allocation/state/send | active/eligible/degraded + backoff | later successful attempt or operator correction |
| missing working directory/executable | no event allocation/state/send | active/eligible/degraded + backoff | registration or local path correction |
| authoritative `not-recorded` or transient rejection before acceptance | retain exact pending operation | active/reconciliation-pending/degraded | same-operation retry |
| repeated transient rejection exhausts budget | retain staged identity | paused/inactive/blocked (`send-retry-exhausted`) | finite send-retry grant or remove |
| permanent rejection before acceptance | retain staged identity and rejection evidence | paused/inactive/blocked (`send-permanently-rejected`) | after external correction, close not accepted and resume at the next sequence; otherwise remove or create a new corrected watch ID |
| indeterminate receipt or accepted-send/local-commit failure | no new detector execution | active/reconciliation-pending/degraded | result/receipt reconciliation |
| reconciliation budget exhausted | no new detector execution | paused/inactive/blocked | reconcile now, finite reconciliation budget, or remove |
| duplicate/previously-completed identity conflict | no send/state commit | paused/inactive/blocked (`operation-identity-conflict`) | investigate client/store identity, then remove |
| receipt/result logical-store mismatch | no retry/send/state commit | paused/inactive/blocked (`logical-store-mismatch`) | correct backend selection or evidence source; reconcile only against the staged store, otherwise remove |
| unsupported v1 registration | no execution | paused/inactive/blocked | explicit v2 re-registration/migration |
| missing, stale, malformed, or ambiguous containment evidence; unexpected guard loss; or unproved assigned-group cleanup | no detector execution or replacement attempt; existing pending operations continue receipt/store reconciliation, with any same-operation retry or state commit governed only by their existing evidence rules | paused/inactive/blocked (`orphan-containment-unproven`) | authoritative platform-specific proof or cleanup, including identity-matched durable terminal evidence or changed boot-session evidence where applicable, followed by explicit resume |
| sender partial/unready | no affected watch execution/send | runtime degraded | reconcile/compensate |
| registry already owned | no sender attach, scheduling, or registry mutation | runtime startup fails | stop owning runtime or select another registry |
| actionable inbound backlog on a send-only sender | no inbound consume/ack | runtime degraded, `productionReady = false` | repair routing through owning Telex workflow |

Repeated identical recurrences remain visible through the recurrence metrics.
They do not silently alter lifecycle or health.

## Runtime identity and sender membership

Each Watcher process creates a fresh, never-reused runtime ID. One runtime
application session spans all sender addresses needed by the registry. Stable
sender responsibilities survive process replacement; runtime identity does not.

Before a watch can send, the runtime:

- attaches the sender with required PID/start-time liveness;
- verifies session, address, predicate, owner, and readiness;
- reconciles senders at startup, registry revision, periodically, and after
  typed membership loss;
- remains non-ready on partial attachment;
- uses caller-bounded reconcile-and-send only when it preserves the exact staged
  operation identity;
- never force-takes an address; and
- detaches every known sender on graceful shutdown.

Collision, partial result, compensation, retry, and detach outcomes are
observable through health.

### Send-only application stations

Watcher sender addresses are dedicated send-only responsibilities. They must not
be advertised as reply-capable targets.

The shared Application Client must represent send-only membership so it does not
count as inbound application attendance. A send addressed to a send-only Watcher
sender receives the address policy's unoccupied or rejected result, not a false
application-delivered result.

Watcher never drains, acknowledges, drops, or dead-letters inbound traffic. If
an interim integration exposes inbound actionable backlog, health reports an
operational error and production readiness is false.

## Normalized Telex event v2

The emitted Telex message uses:

- `from`: registration sender;
- `to`: registration target;
- `kind`: bounded detector kind;
- `attention`: registration policy;
- `requiresDisposition`: registration policy;
- `subject` and `body`: bounded detector values; and
- `metadata`: normalized Watcher metadata.

The v2 metadata projection is:

```json
{
  "schemaVersion": 2,
  "watcher": {
    "watchId": "github-pr-133",
    "eventSequence": 7,
    "eventId": "watcher-event-uuid",
    "operationId": "application-operation-uuid",
    "attemptId": "attempt-uuid",
    "runtimeId": "runtime-uuid",
    "logicalStoreId": "store:opaque-stable-id",
    "registrationRevision": 3,
    "detectorSchemaVersion": 2
  },
  "detector": {
    "reviewer": "example",
    "reviewState": "CHANGES_REQUESTED"
  }
}
```

The top-level keys `schemaVersion`, `watcher`, and `detector` are reserved and
constructed by Watcher. Arbitrary detector metadata is nested under `detector`,
so it cannot collide with Watcher provenance.

The reserved shape is not self-authenticating. Recipients trust
`metadata.watcher` provenance only when the Telex message is bound to the
authenticated registered sender and expected logical-store evidence. Telex core
otherwise carries the metadata as opaque content.

Recipients can inspect watch identity, event ordering, retry identity, attempt,
runtime, store, registration, and detector protocol version. V2 does not
guarantee which script bytes ran. Projects that need script provenance record it
in their wrapper, detector metadata, or separate audit system.

`eventSequence` is strictly increasing within a watch ID but is not guaranteed
dense. A recipient must not interpret a gap as lost Telex delivery without
operator-assisted investigation of Watcher evidence; Watcher does not expose a
recipient-facing evidence API in v2. `attemptId` and `runtimeId` identify the
detector attempt and runtime that staged the frozen envelope, not a later runtime
that reconciles or retries it. When two Telex messages carry the same Watcher
event identity, the recipient may deduplicate its domain action, but each Telex
message still has its own transport acknowledgment and required workflow
disposition. The recipient should retire every duplicate delivery explicitly
while recording that the Watcher event was already handled.

Prior/next state hashes, normalized-envelope hash, recurrence hash, registration
policy snapshot, and typed receipt remain in the local evidence ledger. Detector
state is never exposed in the message.

## Durable acceptance and receipts

The Application Client must return typed results that distinguish:

- durable message acceptance;
- rejection before acceptance;
- partial or indeterminate outcome;
- previously completed or duplicate operation;
- target occupancy at acceptance time;
- push attempt/acceptance;
- recipient transport consumption/acknowledgment; and
- workflow disposition.

Watcher commits event state on durable acceptance only. Occupancy and push are
diagnostic facts. Recipient consumption and disposition happen later and are not
part of the detector transaction.

The spike's specific `delivered` and `queued-unoccupied` strings are evidence,
not the shared client API.

## Health and diagnostics

The management surface must expose JSON projections for runtime and watch status.
The canonical v2 projection is
[watcher-health-v2.schema.json](schemas/watcher-health-v2.schema.json). The
existing [watcher-health-v1.schema.json](schemas/watcher-health-v1.schema.json)
is frozen for experimental v1 and is not the v2 health contract.

V2 runtime status includes:

- runtime ID, PID, start/heartbeat times, status, and `productionReady`;
- registry revision and restart reconciliation state;
- sender address/store identity, readiness, lease epoch, membership loss,
  pending unconsumed count, and inbound actionable count;
- retention rows/bytes and warning thresholds; and
- typed runtime diagnostic categories.

V2 per-watch status includes:

- watch ID, registration revision, detector schema version, activation time;
- lifecycle, eligibility, health, and blocked reason;
- last allocated and committed event sequence;
- pending operation identity, state, reconciliation attempts/deadline, and last
  evidence time when present;
- last attempt, success, event, and next-attempt times;
- latest attempt duration and suppressed due-tick count;
- consecutive failures and diagnostic category;
- `latestFailure`, containing the latest failing attempt's `attemptId`,
  `diagnosticCategory`, and bounded, redacted `stderrExcerpt`, or `null` when
  no failure summary has been recorded;
- recurrence hash/count/timestamps/last sequence;
- sender readiness; and
- retained rows/bytes and warning state.

Per-watch `diagnosticCategory` includes:

- `detector-degraded`;
- `process-failure`;
- `malformed-output`;
- `canonicalization-failed`;
- `output-limit`;
- `timeout`;
- `send-failure`;
- `unknown-receipt`;
- `receipt-reconciliation-pending`; and
- `runtime-interrupted`.

`attempts` exposes each retained `stderrExcerpt`, including
`detector-degraded` attempts whose generic diagnostic alone cannot explain the
failure. `show` and per-watch `status`/`health` expose `latestFailure` beside
the current diagnostic category. This summary preserves its own attempt and
category after subsequent success or another attempt starts; it does not
change current health or imply that an older failure is still active.
Failed attempts and runtime-interrupted attempts update the summary with their
recorded category; successful and pending-send attempts leave it unchanged.

An active watch with `eligibility = reconciliation-pending` is not scheduler
eligible even though lifecycle remains active. Exhausted reconciliation changes
it to paused/blocked. Recurrence counters are observable facts and do not by
themselves change health.

Runtime heartbeat updates independently of detector execution. A local service
supervisor or operator CLI is the first consumer. Automatic remote health
notification is deferred and must later be thresholded, coalesced, and
explicitly routed; the event target is never implicitly spammed.

The canonical
[watcher-event-metadata-v2.schema.json](schemas/watcher-event-metadata-v2.schema.json)
and [watcher-health-v2.schema.json](schemas/watcher-health-v2.schema.json)
define the machine-readable projections for the concrete runtime models.
`watcher-runtime-core` owns executable conformance across those projections and
the registration, request, and result schemas.

## Management operations

### Same-user local transport

After acquiring physical-registry ownership, the owning runtime exposes one
local endpoint derived from that identity. Canonical-path aliases and hard
links reach the same owner. The CLI sends versioned JSON containing existing
typed management commands through `LocalManagement`. The owner applies the
shared safe projection and accepted read filters to its unchanged in-process
response before serialization and the response byte cap. The versioned request
envelope may carry validated presentation-only selectors for existing
list/show filters, without adding an operation or mutation authority. Required
public refusal/recovery, revision, lifecycle, eligibility, health, and
audit/evidence fields remain in the projected result consumed by both human
and JSON output. Ordinary management never opens SQLite or takes registry
ownership, and cannot bypass the owner's mutation transactions. Only `inspect`
may probe a missing listener with a non-creating, read-only handle and a
momentary shared lock on the same physical file. A conflicting lock, changed
identity, access error, timeout or lost reply cannot establish `unowned`.
The probe confers no startup authority. Explicit offline `restore` is the
maintenance exception below; it requires both physical-file locks.

Authorization is the same local OS user only: a Unix domain socket in an
owner-private directory with owner-only permissions, or a Windows named pipe
with an owner-only DACL that rejects remote clients. The endpoint is removed or
invalidated when ownership ends. Missing or stale endpoints produce typed
`runtime-not-running`, without a hang or implicit offline mutation. No
management command attaches a Telex sender.

Inspection distinguishes incompatible complete replies from lost responses.
Additive owner fields are ignored on input and never copied to the client
projection. An unsupported reply to a mutation still means `outcome-unknown`.

Managed admission is local bootstrap, not a wire command. An explicit new
installation binds the startup grant to a pre-initialized registry, including
both physical identity and durable responsibility. The client serializes
first use under selector and installation admission and re-inspects. The
child independently acquires the same physical ownership lock as a manual
host and validates the grant before scheduling; no managed start can create
a registry. Ambiguous owner, readiness or transport evidence never grants
authority to replace or stop another process.

Requests have byte, timeout, and concurrent-client bounds. Once a mutation is
admitted to `LocalManagement`, client disconnection does not roll it back.
Timeout or lost response is not proof that mutation failed: inspect the watch
and retained evidence before retrying. This endpoint cannot be carried over
Telex messages, exposed over the network, or extended into remote executable
registration.
Accepted deep state and excluded raw values must not exhaust a fitting
projected result's depth or byte budget. Genuinely oversized projected output
fails explicitly with usable fixed-ID, filter, or history-limit narrowing;
matching records are never silently truncated.

### Operation results

The contract requires management semantics but does not freeze CLI spelling.
Every mutation is local-only, audited, and returns the resulting registration
revision, lifecycle, eligibility, health, and typed refusal reason.

Management audit projections identify the action and prior/resulting
registration revision. Updates and reconciliation additionally expose and
persist canonical old/new committed-state hashes and whether state changed;
unsupported-v1 removal exposes the explicit non-applicable hash status below.
Safe JSON output and concise human output derive from the same typed result.
Opaque detector state, parameters, arbitrary argument values, payload bodies,
and credential-bearing diagnostics are excluded from default output.
The bounded, redacted `stderrExcerpt` and `latestFailure` fields are the
detector-stderr exception; arbitrary diagnostic text remains excluded.

| Operation | Required effect and refusal rules |
|---|---|
| Register | Validate and persist one v2 registration. Reject an existing or tombstoned watch ID. |
| Show/list | Include active, paused, terminal, removed, v1-unsupported, and unresolved-tombstone records through explicit filters. |
| Pause | Move an active eligible watch to paused/inactive. Refuse while a pending operation exists; use reconciliation or removal instead. |
| Resume | Move paused/inactive to active/eligible, replace `activatedAt`, and retain `lastSuccessAt`. Refuse while unresolved pending evidence exists or the blocked reason has not been corrected, except individual restore-review resume may re-enable query-required exact recovery. |
| Update | In one registry transaction, verify no pending operation exists, apply mutable fields, optionally replace committed opaque state, and increment revision so update and event staging cannot race. Omitted state replacement preserves committed state; explicit JSON `null` replaces it with null. Refuse immutable ID/backend/route changes, removed watches, unsupported v1 rows (re-register under v2), and any watch with a pending operation. Audit old/new state hashes when state changes. |
| Reconcile now | Query the exact pending operation for active, blocked, or removed watches. It may close evidence on a removed tombstone but never resurrect it. If a blocked unresolved outcome becomes authoritative `not-recorded` or transient rejection, record that proof and change the paused watch's blocked reason to `send-retry-exhausted` before any send budget can be granted. If it becomes permanent rejection, change the reason to `send-permanently-rejected`. |
| Grant reconciliation budget | Only for `receipt-outcome-unresolved`: atomically add a finite receipt-query attempt/deadline budget and transition to active/`reconciliation-pending`/degraded with `blockedReason = null` and `diagnosticCategory = receipt-reconciliation-pending`. This grant authorizes reconciliation only and MUST NOT authorize a send. No separate resume is required; `activatedAt` and `lastSuccessAt` are preserved. |
| Grant send-retry budget | Only after authoritative `not-recorded` or transient rejection is already recorded as `send-retry-exhausted`: atomically add a finite exact same-operation send-retry budget and transition to active/`reconciliation-pending`/degraded with `blockedReason = null`. No separate resume is required; `activatedAt` and `lastSuccessAt` are preserved. Refuse replacement identity or payload. |
| Close not accepted | Only for a definitively permanently rejected pre-acceptance operation. Record the rejection as terminal evidence for that allocation, retain its sequence tombstone, clear the pending operation without advancing detector state, and permit explicit resume at the next sequence after external correction. Refuse for indeterminate outcomes. |
| Remove | Stop future detector execution and retain identity, pending operation, tombstone, and evidence. Removal never asserts accepted or rejected. |
| Compact | Run one versioned bounded transaction preserving aggregate counters and the permanent proof spine; audit manual no-ops too. Never change watch revision/lifecycle/eligibility/health. |
| Backup | Through the owner, publish a private consistent marked snapshot without replacement, with provenance/high-water metadata and published-path integrity verification. |
| Restore | Explicit offline maintenance under both physical-file locks, preserving a marked snapshot of the original before one atomic in-place SQLite destination transaction. Fail closed on identity/host/backend/schema/page-size mismatch; fence every non-terminal watch for individual explicit resume. |

Late reconciliation updates a removed tombstone with accepted, rejected, or
authoritative-not-recorded closure evidence. It never changes lifecycle away
from `removed`.

## Retention and provenance

For each permanent watch ID, retain:

- the removed-ID tombstone;
- last allocated and committed sequence high-water marks;
- committed event identity/receipt spine;
- unresolved pending operation identity and payload;
- registration revision/policy snapshot for each staged or committed event; and
- enough recurrence evidence to support the health projection.

Historical event identity and receipt bindings are never rewritten in place.
`watcher-runtime-core` permanently retains the identity/receipt spine listed
above and keeps unresolved removed records discoverable until closure evidence
arrives. The version-1 compaction contract retains the newest 100 completed attempts per
watch, plus running/last/latest-failure and unresolved-operation references.
It retains the newest 10 eligible non-running runtime rows and all runtime
containment references from retained attempts. Each batch removes at most 256
rows total; a cooperative two-second SQLite work deadline rolls back excess
work. The [runtime runbook](../watcher-runtime.md#capacity-and-compaction)
documents the mutex/busy-timeout and filesystem-latency caveat.
Per-watch indexed seeks and a rotating cursor bound candidate work independently
of total completed history. Automatic deadline expiry reports
`maintenance-deferred` and retries after a minute without stopping the owner;
genuine registry failures remain fatal. Automatic maintenance normally runs
once per minute and drains full batches at one-second intervals.

Deletion preserves aggregate outcome, diagnostic-category and byte counters
transactionally. Retained operations explicitly mark `attemptCompacted` for
removed diagnostic references. All operation statuses, registration revisions,
receipt observations and management audits remain permanent. Compaction never
changes non-reuse, sequence high-water, unresolved operations, operation/payload
hashes, receipt binding, recipient dedupe evidence or watch health semantics.

The runtime health surface exposes retained rows/bytes and positive warning
thresholds: 100,000 rows or 256 MiB of live JSON content by default. Reaching
either sets `retention.warning`, not a readiness diagnostic or a hard limit.
SQLite disk usage can exceed the live-byte count even after an offline vacuum.
Permanent evidence grows with events; bounded disposable history does not
bound total registry size.

The initial operating target is 100 watches with default concurrency four.
Telex release bundles distribute Watcher on Windows x64/ARM64, Linux x64 and
macOS Apple Silicon/Intel. Unix bundles include the matching adjacent process
guard. Linux and macOS automated SQLite/PostgreSQL lifecycle and health coverage
is not a production soak. Bundle installation does not start or cut over the
runtime: the separate installation record remains its exclusive path/hash trust
anchor. Additive complete-bundle metadata is published only after companion
verification; legacy Telex-only versions remain readable and reversible.
Bundle-aware gc conservatively retains pinned-capable version directories,
requiring explicit named removal; older gc implementations ignore that metadata.

### Snapshot authority and restore fencing

Snapshots are owner-only before writing, durably published without replacement,
closed without a journal/WAL/SHM, integrity-checked at the published path, and
marked so ordinary startup refuses them. Metadata binds the host, original
physical registry identity and responsibility, schema/revision, backend/store
routes and sequence/pending marks. Unsupported no-replace publication fails
closed, never falling back to replacement.

Restore first publishes a marked `.pre-restore-<uuid>` snapshot of the original's
logical contents (not free pages). It then commits a prepared fenced image to
that same physical file in one SQLite backup write transaction while holding
both ownership locks. The file never moves; a pre-commit crash leaves the old
contents intact and rerunnable. The restored image's startup mark and per-watch
review fences are distinct states. Runtime startup is permitted, but every
active/paused watch remains fenced until individual explicit resume; grants,
updates, receipt reconciliation and restart cannot clear that fence.

Registry metadata version 3 is forward-only. Pre-hardening binaries refuse both
marked snapshots and restored fenced registries. A provably current snapshot,
including frozen staged operations, supports no-loss/no-duplicate continuation
through exact recovery. Only an unchanged conservative logical digest counts
as evidence of currency; diagnostic/audit changes can report changed safely.
Stale restoration or rollback can reuse high-water sequences and detector state,
so no lossless/no-duplicate claim applies without operator review of later
sends and receiver dedupe. Automatic sequence repair is out of scope.

## Experimental v1 compatibility

The following schemas remain frozen historical artifacts:

- [watcher-detector-request-v1.schema.json](schemas/watcher-detector-request-v1.schema.json);
- [watcher-detector-result-v1.schema.json](schemas/watcher-detector-result-v1.schema.json);
- [watcher-event-metadata-v1.schema.json](schemas/watcher-event-metadata-v1.schema.json);
- [watcher-health-v1.schema.json](schemas/watcher-health-v1.schema.json).

A v2 runtime does not silently execute persisted v1 registrations or accept v1
detector results. Mixed registries remain usable: unsupported v1 registrations
are visibly paused/blocked with `unsupported-registration-version`, while valid
v2 watches continue.

An admitted `Remove` of an unsupported-v1 record retains its opaque state and
permanent identity/evidence without v2 state hashing. Its audit reports
`stateChanged: false`, `stateHashStatus: "not-applicable"`, and
`stateHashReason: "unsupported-registration-version"`. Both `oldStateHash`
and `newStateHash` are omitted entirely, never emitted as null or replaced by
a legacy/fallback digest. Other unsupported-v1 mutations remain refused; this
does not relax v2 validation, state hashing, or removal semantics.

The former spike implementation in the `telex-watcher` crate and the retained
detectors under `telex-watcher/examples/detectors` remain historical v1
implementation evidence. The crate's current runtime implements the v2 contract;
`telex-watcher/examples/v2` and `telex-watcher/field-validation/github-pr`
consume that contract. Retained v1 artifacts do not claim v2 conformance.

Baseline migration is explicit:

1. Choose a new v2 watch ID.
2. Update the detector or place a compatibility wrapper around it.
3. Review and choose opaque state: import a reviewed v1 state value, supply a
   new baseline, or intentionally start from `null`.
4. Register under v2 and preserve the old watch tombstone.

No automatic event-ID, cursor, or script-provenance translation is implied. An
optional importer or v1 detector adapter may be built later. It must discard v1
detector-authored event identity in favor of runtime-owned v2 identity and must
not constrain the v2 core surface.

## Application Client requirements

Watcher consumes the shared API-neutral Application Client contract. It does not
select a package, language binding, or daemon wire representation.

The client must support:

1. stable sender responsibility with fresh runtime identity;
2. process-bound liveness;
3. atomic or explicitly partial multi-address lifecycle;
4. caller-selected strict or bounded membership recovery;
5. typed membership loss and collision;
6. explicit sender selection;
7. send-only station capability;
8. typed separation of durable acceptance, occupancy, push, consumption, and
   disposition;
9. stable opaque logical-store identity on status and receipts;
10. restart-stable application operation identity;
11. accepted, rejected, partial, indeterminate, previously-completed, and
    duplicate operation outcomes, with pre-acceptance rejection classified as
    transient/retryable or permanent/non-retryable;
12. operation-result and receipt lookup after restart, including authoritative
    `not-recorded` scoped to the exact logical store and operation identity;
13. identity-checkable retry of the exact same operation, preserving sender,
    target, staged logical-store binding, exact payload bytes/identity,
    operation identity, and retry budget;
14. comparable canonical payload identity on duplicate/previously-completed
    evidence so Watcher can reject mismatched results; and
15. health, reconciliation, compensation, and cleanup primitives without CLI
    parsing or raw daemon IPC.

If the supported client cannot provide same-operation retry at that strength,
Watcher uses query-only reconciliation and remains blocked. It never falls back
to CLI subprocess parsing, raw daemon IPC, spike-private helpers, or a
Watcher-private client.

The supported public Rust Application Client now supplies authoritative
exact-operation `NotRecorded`, identity-checkable retry, and
`RetentionBoundaryCrossed`. Watcher consumes that conformance without changing
shared client semantics.

## Schema and documentation conformance

The canonical v2 schema set produced by this contract is:

- [watcher-registration-v2.schema.json](schemas/watcher-registration-v2.schema.json);
- [watcher-detector-request-v2.schema.json](schemas/watcher-detector-request-v2.schema.json);
- [watcher-detector-result-v2.schema.json](schemas/watcher-detector-result-v2.schema.json);
- [watcher-event-metadata-v2.schema.json](schemas/watcher-event-metadata-v2.schema.json); and
- [watcher-health-v2.schema.json](schemas/watcher-health-v2.schema.json).

Contract validation must:

- validate all five against JSON Schema draft 2020-12;
- accept the normative registration, request, and result examples in this
  document and the canonical event-metadata and health fixture corpus;
- reject detector-authored event identity, route, attention, disposition,
  cadence, timeout, and action fields;
- reject invalid outcome/event/state combinations;
- prove that omitted `nextState` preserves prior state while explicit `null`
  commits JSON null;
- enforce watch-ID grammar, metadata object shape, command NUL rules, and
  runtime absolute-working-directory validation;
- assert JSON Schema `date-time` format (or perform an equivalent
  calendar-validity check) in addition to the UTC `Z`/precision lexical pattern,
  rejecting invalid calendar dates and excess fractional precision;
- verify v1 schemas remain unchanged and are linked only as v1 compatibility
  artifacts; and
- verify design links and ADR anchors resolve.

`watcher-runtime-core` owns executable repository checks for the items above and
conformance between its concrete v2 registration, request, result, normalized
metadata, and health models and these five schemas.
Provider-specific fixtures and conformance suites remain project-owned, not
prerequisites for Watcher registration.

## Downstream implementation checklist

`watcher-runtime-core` is ready to detail only when it can answer:

- Where are registrations, lifecycle, eligibility, opaque state, attempts,
  pending operations, sequence high-water marks, committed receipt evidence,
  recurrence diagnostics, runtime records, and health persisted?
- Which canonical registry identity and PID/start-time-safe lock enforce one
  mutation owner?
- How are complete staged payloads and hashes committed before send and recovered
  after restart?
- Which Application Client primitives prove accepted/rejected/indeterminate/
  previously-completed/duplicate/authoritative-not-recorded outcomes and
  same-operation retry?
- How are late acceptance, late rejection, permanent rejection, removal, and
  unresolved tombstones represented?
- How are backend/profile selection and opaque logical-store identity threaded
  through registration, membership, receipts, evidence, and health?
- Does each supported host prove its declared containment scope: arbitrary
  descendants on Windows/Linux and the assigned group of a conforming
  non-detaching detector on macOS, including abrupt runtime death, guard
  failure, PID/PGID reuse, restart, and unrelated-process survival?
- How does service supervision consume health and detect staleness?
- How are register, show/list, pause, resume, update/state replacement,
  reconcile-now, finite reconciliation grant, finite send-retry grant,
  close-not-accepted, remove, and removed-evidence closure implemented with the
  required refusal rules and authority split?
- How are `activatedAt`, `lastSuccessAt`, UTC timestamp emission, and wall-clock
  adjustment behavior tested?
- How are unsupported v1 rows isolated without blocking valid v2 watches?
- How are retention warnings configured while preserving the identity/receipt
  spine?
- How is the accepted shared client consumed without a private fallback?

`minimal-example-pack` remains optional teaching material. Examples may document
provider cursor/replay, optional hardening, credentials, and tests, but agents
may ignore them and author a detector directly.

## Open-question dispositions

| Question | Disposition |
|---|---|
| Minimal registration | Command, cadence, timeout, backend, sender, and target are required; other generic fields have explicit defaults. |
| Event identity | Runtime-owned permanent watch namespace plus monotonic sequence and stable event ID. |
| Unknown receipt | Reconcile the exact staged operation; never guess acceptance. Exhaustion blocks visibly. |
| Recurrence | Every post-commit detector event is a new occurrence. Watcher observes identical recurrence but does not infer intent or suppress it. |
| Script provenance | Not a v2 core claim. Projects may add wrappers, hashes, or metadata. |
| Kind policy | Detector-owned opaque vocabulary subject only to generic string and byte bounds. |
| Downtime/cursor policy | Detector-owned through request timing facts and opaque state. |
| Templates/manifests/preflight/tests | Optional project/tooling choices, absent from v2 registration/runtime semantics. |
| V1 migration | Explicit new watch ID, detector update/wrapper, and reviewed state decision. Optional adapter deferred. |
| Shared Application Client | Required; no private fallback. |
| macOS detached-descendant containment | Closed by ADR 0054. macOS uses the non-detaching detector and assigned-process-group contract. The specific ordinary-user guard and group-empty mechanism remain implementation proof in issue #172, not an open product-contract decision. |
| Machine-readable v2 metadata and health | Closed by `watcher-event-metadata-v2.schema.json` and `watcher-health-v2.schema.json`, with executable schema and concrete-model conformance owned by `watcher-runtime-core`. |

## Test isolation

All daemon lifecycle, strict-send, crash, upgrade, handoff, branch-binary, and
real wake proofs use an isolated test plane:

- unique absolute `TELEX_HOME`;
- dedicated `TELEX_DB`;
- unique `TELEX_INSTALL_ROOT`; and
- absolute worktree branch binary.

The default local daemon and installed launcher are campaign coordination
infrastructure and are never destructive test targets.
