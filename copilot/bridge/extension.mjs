// telex copilot bridge
//
// An in-session Copilot CLI extension that lets an external same-user process
// (the telex daemon's on-deliver handler, `telex copilot push`) inject a
// message into THIS live session as a turn -- without the agent running or
// re-arming a `telex wait` waiter.
//
// telex embeds these bytes (include_str!) and writes them into the session
// extension dir on `telex copilot attach --copilot-bridge`; the agent then runs
// the `extensions_reload` tool once to load it into an already-running session.
// Normal session resume uses startup extension discovery. `telex copilot detach`
// removes the file (and the agent reloads to unload).
//
// Transport (Option A): a per-session OS named pipe (Windows) / unix domain
// socket (POSIX). The endpoint path is derived from the Copilot session id so it
// is stable across `/clear` reloads. Access is gated two ways: the OS (POSIX 0700 dir +
// 0600 socket) AND a per-session secret, written into the owner-only registry, that every
// push request must present. The secret is required because the default Windows named-pipe
// DACL grants Everyone READ, so the OS ACL alone does not restrict the pipe to the owner.
//
// Wire protocol: one JSON request per connection, newline-terminated:
//   {"prompt": "...", "displayPrompt": "[telex] FROM: <addr> SUBJECT: <subject>", "mode": "enqueue"}
// Response, newline-terminated:
//   {"ok": true, "sessionId": "...", "mode": "enqueue", "accepted": "queued"|"pending"}
// or, when a non-`interrupt` push arrives while a root turn is running (issue #65):
//   {"ok": false, "sessionId": "...", "mode": "enqueue", "error": "deferred_until_idle"}
// The response echoes the requested mode. An idle foreground wake may
// use immediate internally when background work blocks the SDK queue.

import { mkdir, writeFile, rm, chmod, readFile, rename } from "node:fs/promises";
import { createServer } from "node:net";
import { homedir, platform } from "node:os";
import { join } from "node:path";
import { joinSession } from "@github/copilot-sdk/extension";
import { randomBytes } from "node:crypto";
import { createBusyTracker, DEFERRED_UNTIL_IDLE } from "./busy-state.mjs";
import {
  COPILOT_BRIDGE_PROTOCOL,
  PROBE_ERRORS,
  buildProbeError,
  buildProbeResponse,
  classifyRequest,
  createProbeRateLimiter,
  secretMatches,
  validateProbeRequest,
} from "./probe-protocol.mjs";

const isPosix = platform() !== "win32";
const MAX_REQUEST_BYTES = 8 * 1024 * 1024; // 8 MiB: fits a max daemon message plus JSON-escaped prompt wrapping, so large messages push as turns instead of dead-lettering
const SEND_ACK_TIMEOUT_MS = 2_000;
const pendingSends = new Set();

// Busy/idle tracking (issue #65) lives in the side-effect-free `busy-state.mjs` module so its
// contract is unit-tested (busy-state.test.mjs). The bridge defers non-`interrupt` pushes while a
// root turn is running so a queued turn cannot land behind (and duplicate) work the agent handles
// manually mid-turn. This is liveness/scheduling state only -- durable Telex state stays authoritative.
const busyTracker = createBusyTracker({
  onDeferredIdle() {
    if (!isPosix) void notifyBridgeReady(true).catch(() =>
      session.log("Telex idle retry unavailable; deferred messages remain on the daemon retry timer.", { level: "warning" }));
  },
});
const currentlyBusy = () => busyTracker.currentlyBusy();

const registryDir = join(homedir(), ".copilot", "telex-bridge");
await mkdir(registryDir, { recursive: true, mode: 0o700 });
if (isPosix) {
  await chmod(registryDir, 0o700).catch(() => {});
}

// joinSession first: we need session.sessionId to derive the endpoint + registry.
const session = await joinSession({
  tools: [
    {
      name: "telex_bridge_info",
      description:
        "Return this session's telex bridge endpoint, registry path, and pid.",
      parameters: { type: "object", properties: {} },
      // No skipPermission: the bridge requests no elevated permission, so a
      // (re)load is silent (no permission prompt). The push path is the pipe,
      // not this tool; the tool is only a debug affordance.
      handler: async () =>
        JSON.stringify(
          { sessionId, endpoint, registryPath, pid: process.pid },
          null,
          2,
        ),
    },
  ],
});

const sessionId = session.sessionId;

// Feed every session event to the busy tracker; it filters to root-agent turn boundaries and
// maintains the self-heal timers (see busy-state.mjs for the contract).
session.on((event) => busyTracker.onEvent(event));

// Per-session shared secret: an application-layer capability so only a client that can read
// the owner-only registry (i.e. `telex copilot push`) may inject a turn. Defense-in-depth
// over the OS ACL, needed because the default Windows named-pipe DACL grants Everyone READ.
const secret = randomBytes(32).toString("hex");
const registryPath = join(registryDir, `${sessionId}.json`);

// Bridge generation: a monotonic marker for "this bridge process". The daemon carries it through a
// probe response so a reload is distinguishable from a still-running instance. It is diagnostic
// only — never an authorization input; process identity is proved at the OS level before a probe
// is ever sent.
const bridgeGeneration = Date.now();
const startTimeMs = Math.round(Date.now() - process.uptime() * 1000);
const probeRateLimiter = createProbeRateLimiter();

// Derive the same-user endpoint from the session id (stable across reloads).
const endpoint =
  platform() === "win32"
    ? { kind: "pipe", path: `\\\\.\\pipe\\telex-bridge-${sessionId}` }
    : { kind: "unix", path: join(registryDir, `${sessionId}.sock`) };

function writeResponse(socket, value) {
  try {
    socket.write(JSON.stringify(value) + "\n");
  } catch {}
}

function sendAckTimeout() {
  return new Promise((resolve) => {
    setTimeout(() => resolve({ timedOut: true }), SEND_ACK_TIMEOUT_MS).unref();
  });
}

function observeSend(options, releaseWake) {
  const observed = Promise.resolve()
    .then(() => session.send(options))
    .then((messageId) => ({ ok: true, messageId }))
    .catch((e) => {
      releaseWake?.();
      console.error(
        "telex-bridge: session.send rejected:",
        (e && e.message) || e,
      );
      return { ok: false, error: String((e && e.message) || e) };
    })
    .finally(() => {
      pendingSends.delete(observed);
    });
  pendingSends.add(observed);
  return observed;
}

async function handleConnection(socket) {
  // Newline-delimited framing: process the first complete line (one JSON
  // request), respond with one JSON line, then close. Does not depend on the
  // client half-closing first.
  let raw = "";
  let handled = false;
  socket.setEncoding("utf8");
  socket.on("data", async (chunk) => {
    if (handled) return;
    raw += chunk;
    if (raw.length > MAX_REQUEST_BYTES) {
      handled = true;
      writeResponse(socket, { ok: false, error: "request_too_large" });
      socket.end();
      return;
    }
    const nl = raw.indexOf("\n");
    if (nl === -1) return; // wait for a full line
    handled = true;
    const line = raw.slice(0, nl);
    let input;
    try {
      input = JSON.parse(line.trim() || "{}");
    } catch (e) {
      writeResponse(socket, { ok: false, error: "bad_json" });
      socket.end();
      return;
    }
    if (typeof input.secret !== "string" || !secretMatches(input.secret, secret)) {
      writeResponse(socket, { ok: false, error: "unauthorized" });
      socket.end();
      return;
    }
    // Liveness probe (protocol 2): answer "yes, this is session X's bridge" and nothing more. No
    // paths, no busy diagnostics, no secret. Handled before the push path so a probe never touches
    // the busy tracker or the send queue.
    if (classifyRequest(input).kind === "probe") {
      if (!probeRateLimiter.allow()) {
        writeResponse(socket, buildProbeError(PROBE_ERRORS.RATE_LIMITED));
        socket.end();
        return;
      }
      const validated = validateProbeRequest(input, secret);
      if (!validated.ok) {
        writeResponse(socket, buildProbeError(validated.error));
        socket.end();
        return;
      }
      writeResponse(
        socket,
        buildProbeResponse({
          nonce: validated.nonce,
          sessionId,
          bridgeGeneration,
          lifecyclePid: process.ppid,
        }),
      );
      socket.end();
      return;
    }
    if (typeof input.prompt !== "string" || input.prompt.trim() === "") {
      writeResponse(socket, { ok: false, error: "prompt_required" });
      socket.end();
      return;
    }
    const mode = input.mode === "immediate" ? "immediate" : "enqueue";
    // Defer-until-idle (issue #65): a non-`interrupt` push while a root turn is running must NOT be
    // sent yet, or it queues behind the current turn and can duplicate work the agent handles
    // manually mid-turn. Allow a pending session.idle event to settle before deferring.
    if (mode === "enqueue" && currentlyBusy()) {
      await new Promise((r) => setImmediate(r));
      if (currentlyBusy()) {
        busyTracker.markDeferred();
        writeResponse(socket, {
          ok: false,
          error: DEFERRED_UNTIL_IDLE,
          sessionId,
          mode,
        });
        socket.end();
        return;
      }
    }
    // Enqueue waits for full session idle even after the assistant is free
    // when an attached shell is running. Wake only the idle foreground loop.
    const releaseWake = busyTracker.reserveForegroundWake();
    const options = { prompt: input.prompt, mode: releaseWake ? "immediate" : mode };
    if (typeof input.displayPrompt === "string" && input.displayPrompt) {
      options.displayPrompt = input.displayPrompt;
    }
    try {
      const observedSend = observeSend(options, releaseWake);
      // Wait briefly for the SDK's `session.send` RPC ack. In the normal/idle path this preserves
      // the old positive confirmation and message id. When the agent is busy, that promise can sit
      // behind the current turn; if `telex copilot push` times out first, the daemon records a failed
      // push and retries quickly, producing duplicate turns even though the original enqueue often
      // lands later. After this short window, report "pending" success and keep observing the promise
      // for logging; durable re-provision/backstop redelivery covers the rare async failure.
      const result = await Promise.race([observedSend, sendAckTimeout()]);
      if (result && result.timedOut) {
        writeResponse(socket, { ok: true, sessionId, mode, accepted: "pending" });
      } else if (!result.ok) {
        writeResponse(socket, { ok: false, error: result.error });
      } else {
        writeResponse(socket, {
          ok: true,
          sessionId,
          messageId: result.messageId,
          mode,
          accepted: "queued",
        });
      }
    } catch (e) {
      writeResponse(socket, {
        ok: false,
        error: String((e && e.message) || e),
      });
    }
    socket.end();
  });
  socket.on("error", () => {});
}

const server = createServer(handleConnection);

// On POSIX a stale socket file blocks listen(); remove it first.
if (endpoint.kind === "unix") {
  await rm(endpoint.path, { force: true }).catch(() => {});
}

await new Promise((resolve, reject) => {
  server.once("error", reject);
  server.listen(endpoint.path, resolve);
});
if (isPosix && endpoint.kind === "unix") {
  // Fail closed: if we cannot restrict the socket to the owner, do not serve an insecure
  // endpoint. The daemon's push handler then fails and retries, and the failure is visible.
  try {
    await chmod(endpoint.path, 0o600);
  } catch (e) {
    try {
      server.close();
    } catch {}
    await rm(endpoint.path, { force: true }).catch(() => {});
    throw new Error(
      "telex-bridge: refusing to serve, could not secure socket permissions: " +
        (e && e.message ? e.message : e),
    );
  }
}

const createdAt = new Date().toISOString();
// Registry write, re-run on a heartbeat so `telex copilot push` and the turn guard can tell a
// live bridge (fresh heartbeat + live pid) from a stale registry a crashed process left behind.
// It also advertises the max request size so push can preflight against the real (negotiated) cap.
//
// Written temp-then-rename rather than in place: a plain `writeFile` truncates first, so a reader
// landing in that window sees a partial document. The daemon reads this file on every reconcile
// pass to resolve the producer credential, and a truncated read there is classified as a
// credential failure for the binding, so the partial-write window was a routine source of
// spurious failures at the 15 s heartbeat cadence.
let registrySeq = 0;
async function writeRegistry() {
  const payload = JSON.stringify(
      {
        sessionId,
        endpoint,
        pid: process.pid,
        lifecyclePid: process.ppid,
        secret,
        maxRequestBytes: MAX_REQUEST_BYTES,
        // Wire protocol this bridge speaks. `telex copilot attach/resume` records the range in the
        // station intent so the daemon can tell a probe-capable producer (>= 2) from a *legacy*
        // one — legacy is never auto-restored, but it never wedges anything either.
        protocol: COPILOT_BRIDGE_PROTOCOL,
        bridgeGeneration,
        // Diagnostic. The authoritative process start time in a station intent is captured by
        // telex through the platform primitive, never trusted from this file.
        startTimeMs,
        createdAt,
        heartbeatAt: new Date().toISOString(),
        // Diagnostic only (issue #65): the bridge's connect-time answer is the ONLY authoritative
        // busy signal. Nested under `diagnostics` and never read by `telex copilot push` as a
        // decision input -- a 15s-stale flag used for scheduling would reopen the mistimed-injection
        // bug. `busyStaleHealCount` tallies stale-busy self-heals so a missed-turn_end regression is
        // visible in the field rather than silent.
        diagnostics: {
          busyAtLastHeartbeat: busyTracker.currentlyBusy(),
          busySince: busyTracker.snapshot().busySince,
          busyStaleHealCount: busyTracker.snapshot().staleHealCount,
        },
      },
      null,
      2,
    );
  const tmpPath = `${registryPath}.${process.pid}.${registrySeq++}.tmp`;
  try {
    await writeFile(tmpPath, payload, { encoding: "utf8", mode: 0o600 });
    if (isPosix) {
      await chmod(tmpPath, 0o600).catch(() => {});
    }
    await rename(tmpPath, registryPath);
  } catch (e) {
    await rm(tmpPath, { force: true }).catch(() => {});
    throw e;
  }
}
let registryWrite = Promise.resolve();
function queueRegistryWrite() {
  const next = registryWrite.catch(() => {}).then(writeRegistry);
  registryWrite = next;
  return next;
}
await queueRegistryWrite();
const heartbeatTimer = setInterval(() => {
  queueRegistryWrite().catch(() => {});
}, 15000);
// Never let the heartbeat keep the process alive on its own.
heartbeatTimer.unref?.();

await session.log(
  `telex-bridge ready for ${sessionId} on ${endpoint.kind} ${endpoint.path}`,
);

const cleanup = async () => {
  try {
    clearInterval(heartbeatTimer);
  } catch {}
  // Let a queued heartbeat finish before removing the published registry.
  await registryWrite.catch(() => {});
  try {
    server.close();
  } catch {}
  // Only remove the registry AND the unix socket if they still point at THIS process, so a
  // /clear reload (old process SIGTERM'd after the new one rewrote the registry and rebound the
  // same session-derived endpoint) does not delete the newer bridge's registry/socket and make
  // push report "no live bridge".
  try {
    const raw = await readFile(registryPath, "utf8");
    if (JSON.parse(raw).pid === process.pid) {
      await rm(registryPath, { force: true });
      if (endpoint.kind === "unix") {
        await rm(endpoint.path, { force: true }).catch(() => {});
      }
    }
  } catch {}
};

process.once("SIGTERM", cleanup);
process.once("SIGINT", cleanup);

// Windows can launch the extension on resume but defer sessionStart until the
// first prompt. Never wait for a prompt to discover the buffered first turn.
async function notifyBridgeReady(idle = false) {
  // The teardown refcount is only a hint to skip unbound sessions. The CLI
  // checks the armed intent and authenticates this process over the live pipe.
  const { stat } = await import("node:fs/promises");
  try {
    await stat(join(registryDir, `${sessionId}.bindings.json`));
  } catch (error) {
    if (error.code === "ENOENT") return;
    throw error;
  }
  // Never search the workspace or PATH for an executable.
  const root = process.env.TELEX_INSTALL_ROOT || join(process.env.LOCALAPPDATA, "telex");
  if (!/^[a-z]:[\\/]/i.test(root)) throw new Error("expected local install root");
  const bin = join(root, "bin");
  const { execFile } = await import("node:child_process");
  const { promisify } = await import("node:util");
  await promisify(execFile)(join(bin, "telex.exe"), [
    "--json", "copilot", "bridge-ready", "--session", sessionId,
    "--pid", String(process.pid), "--host-pid", String(process.ppid),
    ...(idle ? ["--idle"] : []),
  ], {
    // Desktop's extension host may inherit an unrelated shell session ID.
    // Scope the CLI child to the session joined by this bridge.
    env: { ...process.env, COPILOT_AGENT_SESSION_ID: sessionId },
    cwd: bin, windowsHide: true, timeout: 10000, maxBuffer: 16384,
  });
}

if (!isPosix) {
  try {
    await notifyBridgeReady();
  } catch (error) {
    // Do not log child output or command lines containing local paths.
    const reason = error.code === "ENOENT" ? "launcher missing"
      : error.killed ? "launcher timed out"
      : Number.isInteger(error.code) ? `CLI exited with code ${error.code}`
      : "launcher unavailable";
    await session.log(
      `Telex could not verify push recovery (${reason}). Check this session's attendance on the original backend and address. Only if still owned, authorized and not stopped or detached, run telex --backend <backend> --address <address> copilot resume with the original options.`,
      { level: error.code === "ENOENT" ? "info" : "warning" },
    );
  }
}
