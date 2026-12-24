# Copilot bridge push: converged path forward (issue #53)

> Status: design of record for Copilot push delivery (issue #53). It supersedes the
> `--ui-server`-only framing in the original #53 body and folds in the in-session bridge
> proposal with a small set of deliberate changes; the "why" behind each change is spelled
> out so the reasoning stays visible to future maintainers.
>
> **Normative contract:** the daemon primitive this doc introduces is specified in
> [daemon.md sec.13.2](daemon.md#132-on-deliver-push-opt-in-harness-neutral) and
> [DECISIONS.md ADR 0039](DECISIONS.md#0039--push-delivery-via-a-generic-on-deliver-exec--copilot-session-bridge);
> [ARCHITECTURE.md sec.9](ARCHITECTURE.md#9-push-delivery-on-deliver-exec--in-session-bridge)
> carries the sequence diagram. This doc is the design narrative behind those contracts.

## TL;DR

A telex-aware Copilot session with a live bridge receives pushed messages as real turns without
running, re-arming, or babysitting a `telex wait` waiter. The transport is an
**in-session extension bridge** (Namra's mechanism), but **provisioned on bind**
rather than auto-loaded everywhere, **provisioned and addressed by telex**
(optionally first loaded by App's session installer), and fed by a **generic, Copilot-agnostic
on-deliver exec primitive** in the daemon. The daemon never learns what Copilot,
a session, or a port is; all Copilot specifics stay in the existing `copilot.rs`
harness-boundary module plus a small embedded bridge script.

On a host exposing `extensions_reload`, setup is two one-time calls at bind:

```
telex --address <addr> copilot attach --copilot-bridge   # telex writes the bridge + registers the handler
# observer/table seats that want live CC turns opt in:
telex --address <addr> copilot attach --copilot-bridge --wake-on-cc
extensions_reload                                 # agent tool: loads the bridge live, same turn
```

After that, delivery is push: daemon -> exec `telex copilot push` -> bridge ->
`session.send` -> the message lands as a turn the agent sees and dispositions.
No loop. No re-arm. That removes the #45 "deaf station" and per-turn coordination
tax at its root, because the fragile thing (the agent-managed waiter) is gone.

## Host capability boundary

Push requires a live bridge. Keep an already-loaded, live bridge; first-time
loading can use a supported live loader or startup extension discovery after
provisioning. Copilot CLI can expose `extensions_reload` when Copilot Extensions
is enabled under `/experimental`; that setting and tool are not universal
Copilot App capabilities.

App's `install_extension` provides another first-time live-loading path:
install the published `copilot/bridge` folder at the commit matching the installed
binary, with `scope: "session"` and `name: "telex-bridge"`, **before**
`copilot attach --copilot-bridge`. The binary-owned skill prints pinned arguments
for a full Git build id; unknown or unmatched source requires another loader.
Never use floating `main`. The installer downloads files and reloads extensions;
it refuses an existing extension name, so it cannot replace reload after
provisioning. Do not use another name and load competing bridges for one socket.
Keep an already-live bridge; otherwise prefer supported reload/startup discovery,
or intentionally detach every affected binding before installing and reattaching
with the original backend/options. Do not delete shared files to bypass refusal.

A macOS App 1.1.35 experiment verified installer-first loading in a fresh child
session and an acknowledged pushed-message round trip over local SQLite with no
pull waiters. It does not establish support in every App build or OS. Installer
success, liveness and end-to-end delivery remain separate evidence.

For first-time App setup without a usable installer or advertised live loader, provision with
`telex --address <addr> copilot attach --copilot-bridge`, restart the App session,
then run `telex --address <addr> copilot resume`. Verify
`telex --address <addr> --json status` reports `station_health: attended_push` and
`push_registered: true`; where available, call `telex_bridge_info` for supporting
bridge evidence. Resume re-arms daemon attendance and rescans unacked backlog;
the host's startup discovery, not the resume command, loads the bridge.

Provisioning bridge files and registering the handler do not prove the bridge
loaded. A restart is not proof by itself.
[Issue #230](https://github.com/lossyrob/telex/issues/230) records Campaign's
startup-loading and pushed-message observation on one Windows App build, not
every App build or a plain conversation clear. Liveness verification, not an App
version, is the gate. Liveness is not end-to-end delivery proof; live-bridge,
pushed-turn and pull-completion evidence must remain distinct.

When a live bridge is unavailable and a restart is unacceptable or liveness does
not verify, use the existing Telex-owned `copilot fallback prepare` path in the
[operator guide](../guide/src/guides/copilot-push.md#fallback) and binary-owned
`telex copilot skill`. These are existing loading and delivery paths; this
guidance adds no host API or transport and does not change the issue #53 push contract.

Fallback preparation leaves push unchanged until its generated launcher starts.
The task runner launches exactly one detached wait; the agent reads `exit.code`
and the run's completion artifacts, dedupes/acks by message id, records disposition,
and explicitly prepares the next run. Live push refuses downgrade unless
`prepare --force` was intentional. Returning to push requires stopping pull first
and choosing an already-live bridge, supported live loader, or startup discovery
with an acceptable session restart. Verify liveness after loading; if it does not
verify, return to prepared pull fallback rather than claiming attended push.
Stop without re-arming when attendance ends. No shell polling loop or replacement
launcher is required.
Preparing fallback or passing source-text tests does not demonstrate real App
wakeup; wait-setup/backend failures remain failures requiring separate repair.

## How it works (data flow)

1. **Bind (once).** `telex --address <addr> copilot attach --copilot-bridge` does two things:
   (a) materializes the bridge `extension.mjs` into this session's extension
   discovery dir, and (b) registers an on-deliver handler command with the
   daemon for this address: `telex copilot push --session <id>`. Neither step
   needs the bridge to be running yet. On the App installer path, install first,
   then bind; the installer-loaded bytes must match the binary's embedded bridge.
   `--wake-on-cc` is an additional per-bind opt-in:
   the daemon records a CC lower bound and pushes only live CC observer messages after
   that point.
2. **Load (once, on a host supporting live reload or startup discovery).** The agent
   uses the supported live loader, such as `extensions_reload` when exposed, or
   restarts the App session after provisioning and runs `copilot resume`.
   The App installer path already loaded the bridge before step 1.
   Copilot forks the bridge as a child
   process; it calls `joinSession()` to attach to the live foreground session,
   opens a private local endpoint, and writes a registry entry keyed by the
   Copilot session id. Verify liveness before treating push as attended.
3. **Deliver (per message).** When a durable message is committed for the
   address (or, with `--wake-on-cc`, live CC traffic is committed for the address),
   the daemon execs the registered handler argv. `telex copilot push`
   derives the bridge endpoint from the session id (checking the registry only for
   liveness / session ownership, not trusting its path), hands the message body to
   the bridge over the local endpoint, and the bridge calls `session.send(...)`,
   which injects the message as a queued user turn.
4. **See and disposition.** The agent processes the injected turn like any other
   message and records a normal telex disposition (`ack` / `rejected` / ...).
   Only then is the message marked consumed.

The two registrations are independent: the bridge endpoint (Copilot side, keyed
by session id) and the address -> handler mapping (daemon side, keyed by telex
address). `telex copilot push` is the join point between them.

## What changes vs Namra's proposal, and why

Namra's published bridge (`namra98/copilot-session-bridge`) is the right
transport and we are adopting it. The changes below are about *when* it loads,
*who* owns it, and *how* the daemon stays agnostic and durable. Each one is a
response to a concrete constraint, not a stylistic preference.

### 1. Load on bind (lazy self-load), not blanket auto-load

- **Namra:** install the extension at user scope so it loads in every Copilot
  session automatically.
- **Change:** telex writes the bridge into the *session* discovery dir at bind
  time, then the host loads it through supported live reload or startup discovery.
- **Why:** memory pressure on sessions that never use telex. An extension is a
  forked Node child process. Measured here (Node v24): a bridge-shaped extension
  is roughly 50-65 MB RSS / ~25 MB private per session. Auto-loading it at user
  scope makes *every* Copilot session -- including the large majority that never
  touch telex -- pay that cost for nothing. Loading on bind means non-telex
  sessions pay zero and there is no always-on resident process for them.
- **Proven on a loader-capable CLI host:** a session can load an extension into itself at runtime. Verified
  empirically: scaffolding `extension.mjs` into
  `session-state/<id>/extensions/<name>/` (a dir absent at session start) and
  calling `extensions_reload` forks it live, same turn, and its registered tool
  is immediately callable. Removing the dir + reload unloads it. The newer
  build's `agent-author.md` documents exactly this loop: write the file ->
  `extensions_reload({})` -> "New tools are available immediately in the same
  turn (mid-turn refresh)."

### 2. telex owns and writes the bridge; no MCP server

- **Considered:** ship an MCP server in the plugin that runs the bind and copies
  in the extension and reloads.
- **Change:** rejected the MCP server. telex materializes the bridge bytes
  (embedded in the binary via `include_str!`) and the agent does the reload.
- **Why, in the tested CLI host:** extensions have two reload triggers -- `/clear`
  (or foreground-session replacement) and the `extensions_reload` agent tool.
  There is no filesystem-watch and no external/programmatic reload trigger. An
  MCP server runs in a subprocess and **cannot** call `extensions_reload`; that
  tool is exposed only to the agent. So an MCP server could copy the file but
  could not perform the one step we would want it for -- the agent must reload
  regardless. On top of that, an MCP server is itself an always-on per-session
  process, which reintroduces the exact blanket-memory cost change #1 removes,
  for every plugin-enabled session. Net: an MCP server adds cost and removes no
  agent step. A skill that documents the two-call sequence, plus telex owning
  the bridge bytes, is strictly better: single source of truth, versioned with
  the daemon protocol, ~100 lines, no new heavy dependencies.

### 3. Generic daemon on-deliver exec, not a Copilot-coupled daemon

- **Change:** the daemon gains a generic primitive: an address may register a
  delivery-handler command; on commit the daemon execs that argv, same-user,
  timeout- and concurrency-capped, off the durable critical path, retried from
  unacked store state. The daemon never parses Copilot payloads, never knows
  about sessions, ports, or the SDK.
- **Why:** hard architectural constraint -- telex core/daemon must hold zero
  Copilot/SDK coupling. This is already how the codebase is organized:
  `src/commands/copilot.rs` is explicitly "the harness boundary ... Core daemon
  protocol and identity helpers intentionally remain unaware of Copilot-specific
  names." The on-deliver exec keeps that boundary: Copilot-specifics live in
  `telex copilot push` (the registered handler) and the embedded bridge; the
  daemon only execs an opaque, operator-registered command. This also makes the
  same primitive reusable by any future harness (Claude Code, a plain webhook,
  etc.) with a different handler.
- **Note on the existing `--push` flag:** the current `AttachArgs.push` is a
  deprecated no-op (`cli.rs`: "Deprecated compatibility flag; daemon delivery
  owns push/poll behavior"; `attach.rs` warns it is ignored). It is unrelated
  to this on-deliver exec, which is new daemon work.

### 4. Keep agent disposition; do not ack on push

- **Change:** the bridge is a dumb transport. It does not ack telex. The agent
  dispositions after seeing the message in a turn.
- **Why:** the durability invariant is sacred -- a message must not be marked
  consumed until its content provably reached a turn. Acking at push time (when
  the daemon hands off, or when the bridge POSTs) would mark consume-before-see,
  which is silent loss on a crash between push and turn. Deferring to agent
  disposition keeps at-least-once (a duplicate redelivery) as the only failure
  direction, which is the safe one. The operator's #45 pain was the waiter's
  *fragility*, never the disposition step; we keep disposition and delete the
  waiter. An inject-receipt-gated handler ack is a possible future optimization,
  not a v1 requirement.

### 5. Lazy endpoint resolution (order-independent, self-healing)

- **Change:** `telex copilot push` resolves the bridge endpoint at delivery time,
  not at bind time. As shipped it **derives** the endpoint from the session id and
  checks the registry only for liveness / session ownership, so a tampered registry
  path cannot redirect a push.
- **Why:** it removes a bind-vs-load ordering dependency and a chicken-and-egg.
  Bind can register the handler before the bridge is loaded; if a message
  arrives before the bridge is up, the handler simply fails to find a live
  endpoint and the daemon's retry redelivers later. The same path absorbs the
  bridge's endpoint changing across a `/clear` reload. This is the #46
  deaf-evidence + retry half doing its job.

### 6. Named pipe, not loopback TCP + bearer token

- **Namra:** loopback HTTP on `127.0.0.1:<random>` with a random bearer token
  written into a plaintext registry file.
- **Change (recommended):** bind a per-session OS named pipe
  (`\\.\pipe\telex-bridge-<sessionId>` on Windows; a unix domain socket under a
  user-only dir on POSIX), authorized by filesystem/pipe ACL to the current
  user.
- **Why:** (a) no token at rest in a plaintext file; the trust boundary is the
  same-user OS ACL, which is what loopback was approximating anyway. (b) No TCP
  port to collide or to be reachable by other local users. (c) The endpoint is
  derivable from the session id and stable across `/clear` reloads, so there is
  no random-port/token rewrite race when the bridge reloads. The registry then
  carries liveness/pid, not a secret.

### 7. displayPrompt label

- **Change:** the bridge sends with `displayPrompt` so the timeline shows a
  clean `[telex] SUBJECT: <subject> FROM: <addr>` label instead of the raw injected prompt.
  The subject comes first so long sender URIs do not hide the topic. Leading
  `Re:` chains (case-insensitive, allowing whitespace around the markers) collapse
  to one `Re: ` before the subject is flattened to one line and capped at 96
  characters, including `...` when truncated. This also makes legacy threads
  readable without changing stored subjects or the full injected message.
  New replies inherit the parent subject with exactly one `Re: `; explicitly
  authored subjects are stored unchanged.
- **Why:** operator legibility. `displayPrompt` is a first-class send option in
  the current SDK (`MessageOptions.displayPrompt`, 1.0.66) and is preserved on
  the underlying session RPC; the bridge uses the path that preserves it. (An
  earlier build's high-level wrapper dropped it; the bridge does not rely on that
  wrapper.) Confirmed rendering in a live run: the timeline showed the
  `[telex] ...` label.

## Lifecycle: load on bind, unload on detach

Load-on-bind needs a symmetric **unload-on-detach**, because a session-scoped
extension is durable. The bridge `extension.mjs` lives in
`session-state/<sessionId>/extensions/telex-bridge/`, and that directory
**persists across session resume**. On hosts with startup extension discovery,
a bridge left there can reload when the session is resumed -- not just for the
run that bound it. Without an unbind step, that session can keep loading the
bridge after its Telex work ends.

The full push lifecycle, on a host supporting extension loading:

- **Bind** -- `telex --address <addr> copilot attach --copilot-bridge` writes the embedded
  `extension.mjs` into the session extension dir and registers the daemon
  on-deliver handler. Use supported live reload or startup discovery, then verify
  liveness.
- **Unbind** -- `telex --address <addr> copilot detach` deregisters the handler and **removes the
  `extension.mjs`** (so it will not reload on a later resume); the agent uses
  a supported reload to unload the live process now, or it ends with the session.
  Removal is **ref-counted
  to the session's last telex binding**: one bridge serves all of a session's
  addresses, so it is removed only when the final binding for that session goes
  away. Both steps live in the `copilot.rs` boundary, so the daemon stays
  agnostic.
- **No elevated permission** -- the bridge requests no `skipPermission` and
  needs no agent tool for delivery (the pipe is the interface). So a (re)load is
  **silent** -- no permission prompt. This is what makes the orphan case below
  painless. (Observed: a `skipPermission` debug tool triggered an
  elevated-permission prompt on every resume; dropping it removes the prompt.)
- **Orphan safety (closed without detach)** -- if a session is killed or closed
  before `telex --address <addr> copilot detach`, the file persists and the bridge
  can reload silently on the next resume on hosts with startup discovery.
  Mitigations, in order of cost: (a) silent load
  means it is harmless if unused; (b) a `telex copilot gc` (or an attach-time sweep)
  prunes session-bridge dirs whose session ids telex no longer binds; (c) optionally
  the bridge self-exits on load if telex shows no binding for its session id, keeping
  orphan memory near zero. **v1 ships silent-load-is-harmless plus explicit cleanup**
  (`copilot detach`, fallback transition, `telex copilot gc`, and attach-failure
  rollback each remove the extension dir / registry / bindings); attach-time sweep
  and self-exit are **deferred** (ADR 0039).

## Effect on sessions that do not use this

- **Non-telex sessions:** zero. No extension is written, nothing is loaded, no
  process is forked, no port or pipe is opened. This is the whole point of
  load-on-bind.
- **Relationship to `--ui-server`:** the original #53 framing leaned on the
  hidden `--ui-server` flag (an in-process JSON-RPC server an external process
  injects into). The bridge path does **not** require `--ui-server` and does not
  change its behavior. `--ui-server` remains a viable lighter-weight transport
  for flag-launched sessions (in-process, no extra process), and an agent that
  detects it was started with `--ui-server` could choose that path instead. The
  bridge works without the flag on hosts supporting extension loading; `--ui-server` is an
  optional optimization for sessions that happen to have it. Both feed the same
  generic daemon on-deliver exec; only the handler differs.

## What is proven (spikes)

- **External injection into a live session** works end to end (first proven via
  `--ui-server`: an external same-user process connected to the loopback JSON-RPC
  server, with no token on loopback, and drove a full user-message ->
  assistant-message -> idle turn).
- **`joinSession()`** is a real SDK export; the returned session exposes
  `sessionId`, `send(...)` (returns a message id), and a raw `rpc` surface.
- **`session.send` enqueue mode is non-interrupting:** it queues behind the
  current turn rather than interrupting in-flight work.
- **Runtime self-load** of an extension into a running loader-capable CLI session
  works (change #1 above). This is not first-time loading proof for an App host
  without that capability.
- **Memory** numbers above are measured, not estimated.
- **Namra's bridge** is published and working; we are forking its transport, not
  reinventing it.

## Risks and mitigations

| Risk | Mitigation |
|---|---|
| Resident Node process (~25 MB) once loaded | Only for telex sessions, only after bind; non-telex pay zero |
| `/clear` reloads the bridge (in-memory state lost) | Endpoint is derived from session id (named pipe) so it is stable; the daemon registration is daemon-side and survives `/clear`; one idempotent re-load re-arms |
| Delivery racing a reload gap | Lazy endpoint resolution + daemon retry redelivers; named pipe keeps the endpoint stable so the window is tiny |
| Stale registry on hard kill (SIGKILL skips cleanup) | `telex copilot push` treats a dead endpoint as a failed delivery -> daemon retry; the bridge best-effort removes its registry entry on SIGTERM/SIGINT, while explicit `copilot detach` and `telex copilot gc` clean up abandoned files. Ordinary `sessionEnd` preserves bridge state for resumable startup discovery. |
| `extensions_reload` is global (restarts all extensions) | Acceptable; reload is idempotent and infrequent (bind, `/clear`) |
| Address mapping | telex owns address -> session mapping via `attach`; the Copilot-side registry is keyed by session id and correlated by the handler |
| Bridge bytes drift from protocol | telex embeds the bridge (`include_str!`) so it is versioned with the daemon |

## Where this lives in the code

- `src/commands/copilot.rs` -- the harness boundary. Add `CopilotCmd::Push`
  (the `telex copilot push` handler) and the `--copilot-bridge` provisioning on
  the copilot bind path (write the embedded `extension.mjs`, register the
  handler).
- daemon -- the generic on-deliver exec primitive (register a handler command
  per address; exec on commit, capped, off the critical path, retried).
- embedded bridge -- `extension.mjs` bytes carried in the binary, written on
  bind. Lives under `copilot/bridge/` in this repository.
- `copilot/plugin/skills/telex/SKILL.md` -- a small **bootstrap** that points the agent at
  `telex copilot skill` (version-matched, binary-owned) and `--help` for syntax,
  rather than embedding the workflow. See
  [DECISIONS.md ADR 0040](DECISIONS.md#0040--copilot-skill-is-binary-owned-the-plugin-skill-is-a-bootstrap).
- `copilot/COPILOT.md` + `telex copilot skill` -- the binary-owned, version-matched Copilot
  workflow (bind, load bridge, pushed turns, disposition, teardown, fallback) with a
  plugin/binary compatibility header (`telex v..`, bridge protocol, minimum plugin).

## Open questions

> **Resolved as shipped in PR #55.** The normative answers live in
> [daemon.md sec.13.2](daemon.md#132-on-deliver-push-opt-in-harness-neutral) and
> [DECISIONS.md ADR 0039](DECISIONS.md#0039--push-delivery-via-a-generic-on-deliver-exec--copilot-session-bridge).
> For the record: daemon registration is `Register.on_deliver: Vec<String>` (an argv), exec'd
> off the ack path with capped concurrency/timeout and a bounded per-heartbeat retry sweep;
> `telex copilot push` does a bounded round-trip to the bridge but delivery stays
> **at-least-once** via the sweep (no ack-gating in v1); the POSIX endpoint is a per-session UDS
> under `~/.copilot/telex-bridge/` with a `0700` dir and fail-closed `0600` socket; and the
> copilot module ships in the binary (no feature gate).

The original open questions, retained for history:

- Exact name/shape of the daemon on-deliver registration (per-address handler
  argv; capping and retry policy; how it reads from unacked store state).
- Whether `telex copilot push` blocks for an inject receipt (future ack-gating)
  or is fire-and-forget with daemon retry (v1).
- POSIX endpoint path/permissions for the unix-socket equivalent.
- Whether to feature-gate the copilot module (`#[cfg(feature = "copilot")]`)
  given it is the primary use case (current lean: keep it in the binary, no
  extraction; the module is ~960 lines with only `anyhow` + `serde`).

## Post-review hardening (PR #55)

Namra's PR review flagged edge cases where "push registered" could still let a station go
silently deaf or strand a durable message. Fixed in this PR (see
[daemon.md sec.13.2](daemon.md#132-on-deliver-push-opt-in-harness-neutral)):

- **Push accept is not delivery.** The bridge waits briefly for the SDK `session.send` RPC ack, then
  replies success once the enqueue is confirmed or still pending behind a busy current turn; it does
  **not** wait for the injected turn to be processed. "Pushed" is an **attempt record**, not terminal
  suppression: the durable ack fence remains authoritative, and a crash/reload after
  accept-but-before-ack no longer strands it.
- **Handler survives a pull re-attach.** A generic refresh that re-registers with
  `on_deliver = None` **preserves** the existing bridge handler; only an explicit re-provision
  replaces it.
- **Guard is mixed-session aware.** The turn guard no longer suppresses coverage for a whole
  session when any member is push-registered: pull members still get waiter-coverage checks, and a
  push member whose bridge heartbeat is stale is surfaced (`push_registered` is "handler
  registered", not "bridge live"). A live push member's unacked backlog is **not** surfaced by the
  guard, because enqueue-mode turns may already be queued behind the current turn.
- **Compatibility gate.** The daemon advertises an `on_deliver_exec_v1` capability, and a
  `--copilot-bridge` bind **verifies `push_registered`** and fails closed against an older daemon
  that would silently ignore `on_deliver`.
- **Prompt fence.** The untrusted-content fence uses a per-message **nonce** so a sender cannot
  forge the `END TELEX MESSAGE` delimiter and smuggle instructions past it.
- **POSIX reload cleanup.** The bridge's unix-socket unlink is now inside the pid-ownership guard,
  so an old bridge's reload cannot unlink a newer bridge's socket.

Deferred as follow-up hardening (non-blocking): per-endpoint push ordering when queued-turn
order matters, and session-id token validation in the JS bridge.

## Further hardening (PR #55)

A second review pass and builder-directed follow-ups added:

- **Oversize dead-letter.** `telex copilot push` preflights the fully-encoded request against the
  bridge frame cap; a message that cannot fit returns a permanent exit and the daemon
  **dead-letters** it (skips further pushes, surfaces a status) instead of retrying forever -- it
  stays durably queued and readable via `telex inbox`.
- **Negotiated / larger frame cap.** The bridge advertises its `maxRequestBytes` in the registry
  and the cap is raised (8 MiB) so realistic large messages push as turns; dead-letter is only a
  backstop for anything larger than the negotiated cap.
- **Atomic bridge bindings.** The per-session bridge ref-count uses a lock + temp-file-rename and
  distinguishes an absent bindings file (empty) from a corrupt one (error), so teardown never
  removes a bridge another address still shares; a failed bind rolls back.
- **Per-session pipe secret.** The bridge mints a registry secret and rejects pushes whose
  secret does not match. Unix keeps that registry owner-private. RC2 Windows uses the inherited
  profile permissions, without an owner/DACL privacy check: a reader with pipe-write permission
  can inject prompts. Server peer verification does not authenticate incoming prompt senders.
  See [Windows delivery limits](../guide/src/guides/copilot-push.md#windows-inherited-permissions-and-rc1-upgrades).
- **Store-correct disposition hints.** Attach and restore derive the handler argv from
  the effective store key. SQLite uses `--sqlite-store` with the absolute file path for
  both the helper and the receipt commands; PostgreSQL uses the matching `--backend`
  profile. A bare `--db` only overrides a path on an already selected SQLite backend.
- **Direct bridge-liveness signal.** The bridge heartbeats into its registry; the turn guard treats
  a push member whose registry heartbeat is stale as uncovered (bridge not loaded / live) and
  gives the prerequisite-aware resume/reload/fallback sequence, rather than only inferring
  deafness from unacked backlog or repeating an unavailable-tool instruction.
- **CI JS gate.** `node --check copilot/bridge/extension.mjs` runs in CI so a broken embedded
  bridge cannot ship baked into the binary.
- **Re-delivery is re-provision-triggered, not timer-churned.** An **accepted** push (already queued
  in the live session) is no longer re-pushed on the fast failure backoff; while the same session
  stays continuously attached it is not re-sent on that cadence -- only a long backstop may re-check
  it every few minutes if it stays unacked. Un-acked messages are re-delivered when the
  **attachment changes** -- a reattach, a
  `/clear` bridge-reload re-provision, or a new session taking the address -- which resets the
  attempt map and rescans `fetch_undelivered`. A **failed** push (dead / absent bridge) still retries
  on the fast backoff, and a long backstop covers the rare silent in-session drop of a queued turn.
  This removes the redelivery amplification a busy / slow recipient hit under the old fixed backoff
  (each re-push was a duplicate turn the agent had to dedupe) while preserving at-least-once: nothing
  is dropped, and the durable+ack fence is unchanged.
- **Bridge success is a bounded enqueue acknowledgement.** The bridge waits a short window for
  `session.send(...)` to return its message id (idle path), but if that promise is still blocked
  behind a long-running current turn, it writes `{ok:true, accepted:"pending"}` before the Rust
  handler's timeout. Without this, the daemon sees a false failed push, retries on the fast failure
  backoff, and a late SDK enqueue plus fast retry inject duplicate turns. The bridge **retains and
  observes** the pending `session.send(...)` promise until it settles, so the SDK request remains
  live after the socket response. Synchronous / quick `session.send` failures still return failure;
  asynchronous rejection after the pending ack is logged by the bridge and the durable long-backstop
  / re-provision path remains the recovery route.
- **Inbox is recovery, not the live push receive path.** With a fresh bridge heartbeat, unacked
  backlog can simply mean enqueue-mode turns are already queued behind the current turn. Agents
  should not proactively `inbox`+ack unseen messages in that state; doing so can consume the message
  before the already-queued turn arrives, making that later turn look like a duplicate. `telex inbox`
  remains the diagnostic/recovery path for stale bridge, reload/re-provision, degraded/backstop, or
  explicit operator intervention.

## Liveness / self-stop hardening (issue #66; folds in #62/#64/#67)

A later node hardened the liveness and stop edges of this push path (see DECISIONS ADR 0042):

- **A live push bridge reports live, not `unattended`/`deaf`.** Station health for a registered
  push station is derived from the daemon's own push-attempt outcomes (harness-neutral — the daemon
  never reads the bridge registry): a recent accepted push -> `attended_push` (structured
  `push_delivery: delivering`), a busy bridge that explicitly delays an enqueue until turn-idle ->
  `deferred`, a backlog with no attempt yet (e.g. post-restart) -> `probing`, an
  accepted push whose 300s backstop elapsed with no fresh accept -> `stale_accepted` (an
  earlier-than-deaf hint), and only actually-**failing** pushes -> `unattended_with_backlog`/`deaf`.
  A successful push is answerback that clears a stale deaf state. This fixes #64 (a live bridge was
  called `unattended`) and the persistent false-deaf of #66 without coupling the daemon to Copilot.
- **Actionable-inbound is reported distinctly from raw pending** (`inbound_actionable_count` vs
  `pending_unconsumed_count`), so a station whose only "pending" is no-disposition notes or
  shared-address traffic is not mistaken for having actionable backlog.
- **The re-push pool is bounded.** No-disposition notes are delivered once and skipped forever after
  accept; a still-unacked disposition-required message is re-pushed until a hard cap
  (`ON_DELIVER_MAX_REPUSH`) then suppressed (durable/readable, surfaced via `push_suppressed_count`).
  Consumed / terminally-dispositioned messages were already excluded from re-push.
- **Self-stop is durable and honored by the push helper.** A deliberate `telex copilot detach` (and
  `station stop`) records a **durable** detach tombstone, written atomically with the lease release
  (no separate follow-up write that could race a re-attach's clear). `telex copilot push` preflights
  the tombstone (via its baked `--backend`/`--db` selector) and refuses with the permanent exit code
  if the session was detached, so delivery stops and sticks — across a daemon restart and against a
  push racing member removal. The check is **fail-open** on a transient backend error (defense-in-depth;
  member removal is the primary steady-state stop), so the honored guarantee is weaker under backend
  faults: a push that raced member removal can still be delivered once if the tombstone lookup itself
  fails. `station stop` does **not** unload the in-session bridge extension, so its response reports
  `push_registered` and the CLI warns, pointing the operator at `telex copilot detach`.

## Idle drain: defer non-interrupt pushes until turn-stop (issue #65)

> This section is the authoritative narrative for the push scheduling state machine (deferred /
> accepted / failed). [DECISIONS.md ADR 0043](DECISIONS.md#0043--copilot-bridge-defers-non-interrupt-pushes-until-turn-stop-drained-by-an-ungated-agentstop-hook)
> is the decision record; it supersedes-and-links ADR 0041 where the busy path now differs.

ADR 0041's `accepted:"pending"` busy path still queued a non-`interrupt` turn behind the current
one. If the agent inspected Telex and acked/handled the message manually during that turn, the
queued turn arrived later as stale, already-handled work. Issue #65 replaces "queue while busy" with
"defer until the turn stops, then revalidate durable state and push."

- **Busy = the root-agent turn boundary.** Root `user.message` and `assistant.turn_start`
  set busy. `assistant.idle` or `session.idle` clears it; child events cannot.
  `assistant.turn_end` can precede a blocked stop. Full session idle alone can wait
  indefinitely on an attached shell. The first foreground-only idle wake uses SDK
  `immediate` because `enqueue` can also wait on that shell. It reserves busy
  before sending so concurrent ordinary pushes defer until the next idle.
  Rejection restores idle and retries deferred peers only if no newer root
  boundary superseded the reservation. Boot and hard-ceiling self-healing remain.
- **Defer, don't send.** A non-`interrupt` push arriving while busy returns `deferred_until_idle`
  **without** calling `session.send`. `interrupt` (`immediate`) still sends immediately. A one-tick
  yield before answering lets an idle event settle before deferring.
- **Deferred is a distinct daemon outcome.** `telex copilot push` maps `deferred_until_idle` to
  `PUSH_EXIT_DEFERRED`; the daemon records a **deferred** attempt that is neither accepted (not
  queued, no CC lower-bound advance) nor a transient failure (no fast re-push, no error log), does
  not count toward the degraded-status threshold, and is held for `ON_DELIVER_DEFERRED_BACKSTOP`
  (invariant `HEARTBEAT_INTERVAL <= deferred < accepted backstop`). `telex status` reports a
  member's `push_deferred_count`, so deferred is diagnosable distinctly from accepted-unacked and
  failed-transient.
- **Idle drains it.** After deferral the Windows bridge uses the installed launcher
  and authenticated `bridge-ready --idle` to request `DrainDeferred` without starting
  a daemon. In `telex@telex` a dedicated `agentStop` hook also runs a small launcher that
  forwards the hook payload to `telex --json copilot drain`, independent of `TELEX_TURN_GUARD` /
  its nudge cap, with its own `TELEX_COPILOT_DRAIN` off-switch. It sends `DrainDeferred`; the daemon
  clears the deferred skip for the session's on-deliver members (leaving accepted attempts
  untouched, so a genuinely queued turn is not
  duplicated) and re-runs the on-deliver sweep. The sweep re-fetches `fetch_wait_candidates`, so a
  message acked before the drain is no longer a candidate and is skipped — the repro guarantee. The
  drain re-sweeps **every** on-deliver member of the session (matched by `session_id` across stores,
  so a named-`--backend`/`--db` session still drains), which closes a deferred-vs-drain inflight race
  and opportunistically re-attempts messages whose backstop elapsed; the only zero-work fast path is
  client-side (`telex copilot drain` skips the daemon round-trip when the session has no bridge
  registry). Once the binary command starts, the drain returns before the sweeps complete and has a
  client-side deadline below the hook timeout, so runtime/daemon failures remain fail-open. Success,
  no-op, and the explicit drain off-switch emit neutral hook output so they cannot cancel the
  turn-guard command's independent block. Before dispatch, a missing or stale PATH binary blocks
  with actionable plugin/binary-skew and PATH-winner guidance rather than failing silently. The
  daemon stays harness-neutral: it re-runs a generic sweep on request;
  "busy/idle" lives only in the bridge.
- **No loss.** If the drain hook is missed or races a still-busy bridge, the deferred backstop +
  heartbeat sweep re-attempt within a bounded delay (a re-defer while busy is cheap and injects no
  stale turn); re-provision (reattach / `/clear` reload) still re-delivers unacked backlog. Durable
  Telex state remains authoritative throughout.

## Liveness probe verb: bridge protocol 2 (issue #106)

`COPILOT_BRIDGE_PROTOCOL` moves `1 -> 2`. The bridge gains one verb, and the registry it writes
gains three fields.

**Request** (same newline-delimited framing, same per-session secret):

```json
{"op": "probe", "nonce": "<32 hex chars>", "protocol": 2, "secret": "<registry secret>"}
```

**Response:**

```json
{"ok": true, "nonce": "<echoed byte-for-byte>", "sessionId": "...", "protocol": 2, "bridgeGeneration": 1785000000000}
```

Deliberately absent from the response: file paths, endpoint details, busy/idle diagnostics, and the
secret. A probe answers "are you alive and are you the session I recorded" and nothing else; the
endpoint's whole job makes it a natural information-disclosure surface otherwise.

Errors are `unauthorized`, `nonce_required`, `unsupported_protocol`, `unsupported_op`, and
`rate_limited`. `unsupported_op` / `unsupported_protocol` classify the producer as **legacy**, not
failed — a pre-probe bridge is never auto-restored, but it never wedges anything either, and the
documented manual `telex copilot resume` path keeps working.

Hardening:

- The secret comparison is constant-time (`crypto.timingSafeEqual`), on the push path too.
- Probes are rate limited (30 per 10 s sliding window) so an unbounded verb on a long-lived endpoint
  cannot burn a session's CPU.
- The protocol lives in `copilot/bridge/probe-protocol.mjs`, a pure SDK-free module (the
  `busy-state.mjs` precedent), so the contract is unit-tested and its literal op/field/error strings
  are asserted against their Rust counterparts.

Registry additions: `protocol`, `bridgeGeneration`, `startTimeMs`. `startTimeMs` is diagnostic only
— the authoritative process start time in a station intent is captured by telex through the shared
platform primitive, never trusted from this file.

Authorization order matters: telex verifies the peer process at the OS level (same user, matching
executable, matching pid + start time) **before** sending the probe, so the secret only ever reaches
a process already proven to be the recorded producer.
