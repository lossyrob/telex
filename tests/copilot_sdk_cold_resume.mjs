// Opt-in Windows integration proof using the App's SDK and native stdio runtime,
// not the desktop UI. Run from the repository root; see guides/copilot-push.md.
import assert from "node:assert/strict";
import { execFile, execFileSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { cp, mkdir, mkdtemp, readFile, readdir, rename, rm, utimes, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { pathToFileURL } from "node:url";

const [sdkDir, runtimeExe, sourceExe] = process.argv.slice(2).map(p => resolve(p));
assert(process.platform === "win32" && sourceExe, "Expected Windows and arguments: SDK_DIRECTORY RUNTIME_EXE TELEX_EXE");
const { CopilotClient, RuntimeConnection } = await import(pathToFileURL(join(sdkDir, "index.js")));
const denyReload = process.argv[5] === "--deny-reload";
const watchOnly = process.argv[5] === "--watch-bridge";
const readyOnly = process.argv[5] === "--bridge-ready";
const refuseRotation = process.argv[5] === "--watch-rotation-refusals";
const restoredWatch = process.argv[5] === "--watch-after-restore";
const crossSession = process.argv[5] === "--cross-session";
const reloadWatch = process.argv[5] === "--watch-after-reload" || refuseRotation || restoredWatch;
const replaceDaemon = process.argv[5] === "--cold-new-daemon";
const refuseCold = process.argv[5] === "--cold-refusals";
const rejectWake = process.argv[5] === "--busy-rejection";
const background = rejectWake || process.argv[5] === "--busy-background";
const coldStart = background || replaceDaemon || refuseCold || process.argv[5] === "--cold-same-daemon";
const root = await mkdtemp(join(tmpdir(), "telex-cold-sdk-"));
const home = join(root, ".copilot"), work = join(root, "work"), sessionId = randomUUID();
const extension = join(home, "session-state", sessionId, "extensions", "telex-bridge");
const registry = join(home, "telex-bridge", `${sessionId}.json`);
// The CLI verifies the daemon's image path. Start both from the same private install.
const telexExe = (coldStart && !refuseCold) || readyOnly ? join(root, "local", "telex", "bin", "telex.exe") : sourceExe;
const env = Object.fromEntries(Object.entries(process.env).filter(([key]) =>
  /^(systemroot|comspec|pathext|temp|tmp|os|processor_architecture|programfiles)$/i.test(key)));
Object.assign(env, {
  PATH: `${dirname(telexExe)};${process.env.PATH}`, HOME: root, USERPROFILE: root,
  APPDATA: join(root, "roaming"), LOCALAPPDATA: join(root, "local"), COPILOT_HOME: home,
  TELEX_HOME: join(root, ".telex"), TELEX_RUN_DIR: join(root, "run"),
  TELEX_CONFIG: join(root, ".telex", "config.toml"), TELEX_LAUNCHER_ACTIVE: "1",
  COPILOT_AGENT_SESSION_ID: sessionId,
});
const cmd = (...args) => JSON.parse(execFileSync(telexExe, ["--json", ...args], {
  env, cwd: work, encoding: "utf8", timeout: 20000,
}));
const backend = "sdk-cold", address = reloadWatch ? "telex://example.test/sdk/receiver" : "sdk:owner", sender = "sdk:sender";
let nonce = randomUUID();
const telex = (...args) => cmd("--backend", backend, ...args);
const database = join(root, "disposable.sqlite");
const pid = async () => {
  try { return JSON.parse(await readFile(registry, "utf8")).pid; }
  catch (error) { if (error.code === "ENOENT") return null; throw error; }
};
async function until(read, reason, timeout = 60000, interval = 250) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    const result = await read();
    if (result) return result;
    await sleep(interval);
  }
  throw Error(reason);
}

async function startWatch(args, timeout = 35000) {
  let diagnostics = "";
  let child;
  const stopped = new Promise((ok, fail) => {
    child = execFile(telexExe, ["--json", ...args], { env, cwd: work, timeout },
      (error, stdout, stderr) => error ? fail(Object.assign(error, {stdout, stderr})) : ok(stdout));
    child.stderr.on("data", chunk => { diagnostics += chunk; });
  });
  let earlyExit;
  stopped.then(out => { earlyExit = Error(`Watch ended early: ${out}`); }, error => { earlyExit = error; });
  const expect = text => until(() => {
    if (earlyExit) throw earlyExit;
    return diagnostics.includes(text);
  }, `Missing watch diagnostic: ${text}`, timeout);
  await expect("Watching authenticated");
  return { stopped, expect, pid: child.pid, get diagnostics() { return diagnostics; } };
}

const pushedTurn = (e, body) => e.type === "user.message" && e.data.content.startsWith("[telex]") &&
  e.data.transformedContent?.includes(body);

async function acknowledgePushedTurn(session, messageId, store = backend, body = nonce, timeout) {
  assert(Number.isSafeInteger(messageId));
  const turn = await until(async () => (await session.getEvents()).find(e => pushedTurn(e, body)),
    `Message ${messageId} did not become a separate pushed user turn`, timeout);
  const ack = cmd("--backend", store, "--address", address, "ack", "--session", sessionId, "--id", String(messageId), "--recipient", address);
  assert.equal(ack.message_id, messageId);
  assert.equal(ack.state, "acknowledged");
  assert.equal(ack.recipient, address);
  return { backend: store, messageId, turn: turn.id, state: ack.state };
}

const destination = (store, ...argv) => JSON.parse(execFileSync(telexExe, ["--json", "--backend", store, ...argv], {
  env: { ...env, TELEX_HOME: join(root, "destination-home"), TELEX_RUN_DIR: join(root, "destination-run") },
  cwd: work, encoding: "utf8", timeout: 20000,
}));

async function crossSessionLoss(session, firstPid) {
  const stores = [backend, "sdk-pg"];
  const args = store => ["--backend", store, "--address", address];
  const status = store => cmd(...args(store), "status");
  const check = (store, instance, attended) => {
    const info = cmd(...args(store), "copilot", "push-status");
    assert.equal(info.backend, store);
    assert.equal(info.bridge_reachable, true);
    assert.equal(info.bridge_pid, firstPid);
    assert.equal(info.daemon_present, instance !== null);
    assert.equal(info.daemon_instance_id, instance);
    assert.equal(info.attended_push, attended, JSON.stringify(info));
    assert(!JSON.stringify(info).includes(env.TELEX_PG_PASSWORD));
    assert(!JSON.stringify(info).includes("127.0.0.1"));
    return info;
  };
  const owner = execFile(telexExe, ["daemon", "serve"], {
    env: { ...env, COPILOT_AGENT_SESSION_ID: randomUUID() }, cwd: work,
  });
  const exited = new Promise(resolve => owner.once("exit", resolve));
  try {
    const original = await until(() => cmd("daemon", "status").instance_id, "Fixture daemon A did not start");
    const withdrawn = "sdk:withdrawn";
    telex("--address", withdrawn, "copilot", "attach", "--session", sessionId, "--copilot-bridge");
    const guards = [];
    for (const store of stores) {
      cmd(...args(store), "copilot", "attach", "--session", sessionId, "--copilot-bridge");
      assert.equal(status(store).lease.owner_instance_id, original);
      guards.push(await startWatch([...args(store), "copilot", "watch-bridge"]));
    }
    telex("--address", withdrawn, "copilot", "detach", "--session", sessionId);
    const differentSession = randomUUID();
    const mismatch = (hook = "drain") => JSON.parse(execFileSync(telexExe, ["--json", "copilot", hook], {
      env: { ...env, COPILOT_AGENT_SESSION_ID: differentSession }, cwd: work,
      input: JSON.stringify({ sessionId }), encoding: "utf8", timeout: 20000,
    }));
    const notice = mismatch("turn-guard");
    assert.equal(notice.decision, "block");
    assert.match(notice.reason, /copilot push-status/);
    assert.equal(mismatch().outcome, "session_mismatch");
    // Hard-stop only the daemon owned by this test. B never receives sessionStart.
    owner.kill();
    await exited;
    for (const [index, guard] of guards.entries()) {
      await assert.rejects(guard.stopped, error => {
        assert(error.stderr.includes(stores[index]));
        assert.match(error.stderr, /copilot push-status/);
        assert.match(error.stderr, /daemon can no longer confirm/);
        return true;
      });
    }
    assert.equal(await pid(), firstPid);
    for (const store of stores) check(store, null, false);
    const intents = join(env.TELEX_RUN_DIR, "intents");
    const generations = async () => {
      const files = (await readdir(intents, { recursive: true })).filter(f => f.endsWith(".intent.json")).sort();
      return Promise.all(files.map(async f => JSON.parse(await readFile(join(intents, f))).generation));
    };
    const before = await generations();
    assert(before.length >= stores.length);
    assert.deepEqual(mismatch("turn-guard"), { decision: "allow" });
    assert.equal(mismatch().outcome, "session_mismatch");
    assert(!cmd("daemon", "status").instance_id);
    // Withhold PostgreSQL access only from the bootstrap process, not from B.
    const { TELEX_PG_PASSWORD, ...limited } = env;
    execFileSync(telexExe, ["--json", "copilot", "drain"], {
      env: limited, cwd: work, input: JSON.stringify({ sessionId }), timeout: 20000,
    });
    const replacement = cmd("daemon", "status").instance_id;
    assert(replacement && replacement !== original);
    assert.deepEqual(await generations(), before, "Bootstrap rewrote the unchanged producer");
    await until(() => status(backend).station_health === "attended_push", "SQLite never recovered");
    assert.equal(mismatch().outcome, "session_mismatch");
    check(backend, replacement, true);
    const partial = check(stores[1], replacement, false);
    assert(!partial.daemon_member_present);
    assert.equal(partial.intent_state, "unverifiable");
    assert.match(partial.detail, /backend_unavailable.*credentials/);
    const drained = cmd("copilot", "drain", "--session", sessionId);
    assert(drained.detail.includes(partial.store));
    assert.match(drained.detail, /backend_unavailable/);
    assert(!drained.detail.includes("127.0.0.1"));
    assert.equal(await pid(), firstPid);
    const outgoing = await startWatch([...args(backend), "copilot", "watch-bridge"]);
    cmd("daemon", "stop", "--drain");
    cmd("daemon", "reconcile");
    const result = await outgoing.stopped.then(out => JSON.parse(out).outcome,
      error => { assert.match(error.stderr, /daemon can no longer confirm/); return "daemon_gone"; });
    assert(["binding_changed", "daemon_gone"].includes(result));
    assert.match(outgoing.diagnostics, /copilot push-status/);
    const recovered = cmd("daemon", "status").instance_id;
    assert(recovered && recovered !== replacement);
    for (const store of stores) {
      await until(() => status(store).station_health === "attended_push", `${store} did not recover`, 90000);
      check(store, recovered, true);
      cmd("--backend", store, "--address", sender, "attach", "--session", "fixture-sender", "--description", "fixture");
      const body = randomUUID();
      const sent = cmd("--backend", store, "send", "--session", "fixture-sender", "--from", sender,
        "--to", address, "--body", body, "--attention", "interrupt");
      console.log(JSON.stringify(await acknowledgePushedTurn(session, sent.id, store, body)));
    }
    assert.equal(await pid(), firstPid);
    assert(!telex("--address", withdrawn, "status").daemon_member_present);
    const pg = stores[1];
    const lease = status(pg).lease;
    try {
      destination(pg, "--address", address, "station", "takeover", "--from-instance", recovered,
        "--from-epoch", String(lease.lease_epoch), "--session", "fixture-successor");
      cmd("copilot", "drain", "--session", sessionId);
      check(pg, recovered, false);
      assert.equal(status(pg).lease.lease_epoch, lease.lease_epoch + 1);
      assert.notEqual(status(pg).lease.owner_instance_id, recovered);
    } finally { destination(pg, "daemon", "stop", "--drain"); }
    cmd("daemon", "stop", "--drain");
    check(backend, null, false);
    assert(!cmd("daemon", "status").instance_id);
  } finally {
    if (owner.exitCode === null && owner.signalCode === null) owner.kill();
    await exited;
  }
}

// Keep inference local. The assertion is against a real SDK user.message, not
// this canned assistant response or a positive session.send return value.
let reloadRequests = 0;
let heldTurn;
let shellRequested = false;
const shellCommand = "Start-Sleep -Seconds 45";
const model = createServer(async (req, res) => {
  const parts = [];
  for await (const part of req) parts.push(part);
  const request = JSON.parse(Buffer.concat(parts));
  const latest = request.messages?.at(-1);
  if (heldTurn && latest?.role === "user" && JSON.stringify(latest).includes("Hold this turn")) {
    heldTurn.started = true;
    await heldTurn.release;
  }
  const recovery = latest?.role === "user" && JSON.stringify(latest).includes("extensions_reload");
  const shell = background && heldTurn?.started && !shellRequested;
  const tool = (shell || recovery) && request.tools?.find(t => t.function?.name === (shell ? "powershell" : "extensions_reload"));
  if (shell) {
    assert(tool, "Native runtime must expose PowerShell");
    shellRequested = true;
  }
  const answer = tool ? { role: "assistant", tool_calls: [{ id: "reload", type: "function",
    function: { name: tool.function.name, arguments: shell ? JSON.stringify({
      command: shellCommand, description: "Hold fixture shell", mode: "async", detach: false,
    }) : "{}" } }] } : { role: "assistant", content: "Received." };
  if (tool) reloadRequests++;
  const finish = tool ? "tool_calls" : "stop";
  if (request.stream) {
    res.writeHead(200, { "content-type": "text/event-stream" });
    if (tool) answer.tool_calls[0].index = 0;
    for (const [delta, finish_reason] of [[answer, null], [{}, finish]]) {
      res.write(`data: ${JSON.stringify({ id: "fixture", object: "chat.completion.chunk", model: "offline",
        choices: [{ index: 0, delta, finish_reason }] })}\n\n`);
    }
    res.end("data: [DONE]\n\n");
  } else {
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ id: "fixture", object: "chat.completion", model: "offline",
      choices: [{ index: 0, message: answer, finish_reason: finish }],
      usage: { prompt_tokens: 2, completion_tokens: 1, total_tokens: 3 } }));
  }
});
let bound = false;
const status = () => telex("--address", address, "status");
let original, manifest, originalOwner;
try {
  for (const directory of [home, work, env.TELEX_HOME]) await mkdir(directory);
  if (telexExe !== sourceExe) await cp(sourceExe, telexExe);
  if (coldStart) {
    await cp(resolve("copilot", "bridge"), extension, { recursive: true });
    if (rejectWake) {
      // Fault only the first foreground SDK call in this disposable copy.
      // Keep the pipe handler, daemon backoff and all real deliveries intact.
      const entry = join(extension, "extension.mjs");
      const source = await readFile(entry, "utf8");
      assert.equal(source.split("session.send(options)").length, 2);
      await writeFile(entry, source.replace("session.send(options)", "fixtureSend(options)") + `
        let rejected = false;
        async function fixtureSend(options) {
          if (!rejected && options.mode === "immediate") {
            rejected = true;
            await new Promise(resolve => setTimeout(resolve, 250));
            const kind = options.prompt.includes("requires_disposition: true") ? "request" : "note";
            await writeFile(join(homedir(), "rejected-" + kind), "");
            throw new Error("fixture rejected foreground wake");
          }
          return session.send(options);
        }
      `);
    }
  }
  await new Promise((ok, fail) => model.once("error", fail).listen(0, "127.0.0.1", ok));
  if (reloadWatch && process.env.TELEX_PG_URL) {
    assert(process.env.TELEX_PG_PASSWORD, "Set TELEX_PG_PASSWORD for the disposable PostgreSQL fixture");
    env.TELEX_PG_PASSWORD = process.env.TELEX_PG_PASSWORD;
    cmd("backend", "add", backend, "--postgres", process.env.TELEX_PG_URL,
      "--schema", `sdk_${sessionId.replaceAll("-", "")}`, "--password-env", "TELEX_PG_PASSWORD");
  } else cmd("backend", "add", backend, "--sqlite", "--path", database);
  if (crossSession) {
    assert(process.env.TELEX_PG_URL && process.env.TELEX_PG_PASSWORD);
    const pg = new URL(process.env.TELEX_PG_URL);
    assert(["localhost", "127.0.0.1", "[::1]"].includes(pg.hostname) && !pg.password && !pg.searchParams.has("host"),
      "Use a disposable loopback PostgreSQL URL with the password supplied separately");
    env.TELEX_PG_PASSWORD = process.env.TELEX_PG_PASSWORD;
    cmd("backend", "add", "sdk-pg", "--postgres", process.env.TELEX_PG_URL,
      "--schema", `sdk_${sessionId.replaceAll("-", "")}`, "--password-env", "TELEX_PG_PASSWORD");
  }
  env.TELEX_BACKEND = backend;
  // Desktop gives the agent's shell a session ID, but the extension host can
  // inherit a wrapper's unrelated value or no value at all.
  const runtimeEnv = { ...env };
  if (coldStart) {
    delete runtimeEnv.COPILOT_AGENT_SESSION_ID;
    if (replaceDaemon) runtimeEnv.COPILOT_AGENT_SESSION_ID = "unrelated-wrapper";
  }
  let firstPid, messageId;
  for (const phase of readyOnly || background || watchOnly || reloadWatch || crossSession ? ["setup"] : ["setup", "without-controller", "restored"]) {
    const launches = [];
    if (coldStart && phase === "without-controller") continue;
    const client = new CopilotClient({
      mode: "coding-agent", github: { useLoggedInUser: false },
      runtime: RuntimeConnection.forSpawnedStdio({ path: runtimeExe, baseDirectory: home, env: runtimeEnv, workingDirectory: work }),
      extensions: { launchProvider: { async resolve({ modulePath, source }) {
        if (source !== "session" || modulePath !== join(extension, "extension.mjs")) return {};
        launches.push(modulePath);
        return { launch: { executable: process.execPath,
          args: [join(dirname(runtimeExe), "preloads", "extension_bootstrap.mjs")], env: { EXTENSION_PATH: modulePath } } };
      } } },
    });
    let stops = 0;
    const config = {
      ...(background && { hooks: { handlers: { onAgentStop(input) {
        stops++;
        if (stops === 1) return { decision: "block", reason: "Continue the held turn once" };
        if (stops === 2) assert(input.stopHookActive);
      } } } }),
      workingDirectory: work, enableConfigDiscovery: true, model: "fixture/offline",
      github: { capi: { enabled: false }, telemetry: false },
      inference: { providers: [{ name: "fixture", baseUrl: `http://127.0.0.1:${model.address().port}/v1` }],
        models: [{ provider: "fixture", id: "offline", modelId: "gpt-4o", maxContextWindowTokens: 128000 }],
        defaultProvider: "fixture" },
      permissions: { onRequest: async r =>
        (background && r.kind === "shell" && r.fullCommandText === shellCommand) ||
        (r.kind === "extension-launch" && r.extensionName === `session:${sessionId}:telex-bridge` && !r.capabilities?.length) ||
        (!denyReload && r.kind === "extension-management" && r.operation === "reload")
        ? { kind: "approve-once" } : { kind: "denied-interactively-by-user" } },
      plugins: { directories: readyOnly || coldStart || watchOnly || reloadWatch || crossSession
        ? [resolve("copilot", "skill-only")]
        : [resolve("copilot", "plugin")] },
      extensions: phase === "without-controller" ? { sdkPath: sdkDir } : { enabled: true, sdkPath: sdkDir },
    };
    try {
      const session = phase === "setup"
        ? await client.createSession({ ...config, name: "Disposable Telex lifecycle", sessionId })
        : await client.resumeSession(sessionId, config);
      if (coldStart && phase === "setup") {
        firstPid = await until(pid, "Startup discovery missed the initial bridge");
        bound = true;
        telex("--address", address, "copilot", "attach", "--session", sessionId, "--copilot-bridge",
          "--wake-on-cc", "--description", "Cold receiver", "--scope", "sdk", "--tags", "case:264",
          "--occupant", "fixture-owner");
        const intentRoot = join(env.TELEX_RUN_DIR, "intents");
        const files = (await readdir(intentRoot, { recursive: true })).filter(f => f.endsWith(".intent.json"));
        assert.equal(files.length, 1);
        manifest = join(intentRoot, files[0]);
        original = JSON.parse(await readFile(manifest));
        assert.equal(original.producer.pid, firstPid);
        assert.equal(original.state, "live");
        assert.equal(original.wake_on_cc, true);
        assert.equal(status().station_health, "attended_push");
        originalOwner = status().lease.owner_instance_id;
        for (const other of ["sdk:stopped", "sdk:detached"])
          telex("--address", other, "copilot", "attach", "--session", sessionId, "--copilot-bridge");
        assert(telex("--address", "sdk:stopped", "station", "stop", "--session", sessionId).detached);
        telex("--address", "sdk:detached", "copilot", "detach", "--session", sessionId);
        const host = JSON.parse(await readFile(registry)).lifecyclePid;
        await until(() => status().daemon_members.some(m => m.session_id === sessionId &&
          m.watch_pids.some(w => w.pid === host && w.binding_lifetime)), "Missing automatic host anchor");
        telex("--address", sender, "attach", "--session", "fixture-sender", "--description", "fixture");
        if (!refuseCold) {
          let release;
          heldTurn = { release: new Promise(resolve => { release = resolve; }) };
          const events = [];
          session.on(event => {
            if (background) events.push({ type: event.type, stops, data: event.data });
          });
          const running = background ? session.send({ prompt: "Hold this turn" })
            : session.sendAndWait({ prompt: "Hold this turn" }, 60000);
          const note = randomUUID();
          const sendNote = body => telex("send", "--session", "fixture-sender", "--from", sender,
            "--to", address, "--body", body, "--attention", "background", "--subject", "notification").id;
          let noteId;
          try {
            await until(() => heldTurn.started, "Model did not receive busy turn", 15000);
            messageId = telex("send", "--session", "fixture-sender", "--from", sender, "--to", address,
              "--body", nonce, "--attention", "background", "--subject", "during busy turn",
              ...(background ? ["--requires-disposition"] : [])).id;
            if (background) noteId = sendNote(note);
            await until(() => status().daemon_members.some(m => m.push_deferred_count === (background ? 2 : 1)),
              "Not all busy pushes were deferred", 10000);
            assert.throws(() => cmd("copilot", "bridge-ready", "--idle", "--session", sessionId,
              "--pid", String(process.pid), "--host-pid", String(host)), /does not match/);
            assert.throws(() => cmd("copilot", "bridge-ready", "--idle", "--session", randomUUID(),
              "--pid", String(firstPid), "--host-pid", String(host)), /differs from the current Copilot session/);
          } finally {
            release();
            await running;
          }
          if (background) {
            await until(() => events.some(e => e.type === "assistant.idle"), "Missing foreground idle", 15000);
            // A transient SDK failure uses the daemon's 15 s retry, not the
            // 30 s busy backstop. A concurrent peer must still drain promptly.
            if (rejectWake) {
              const rejected = await until(async () => (await readdir(root))
                .find(name => name === "rejected-request" || name === "rejected-note"),
                "Missing injected rejection", 8000);
              const peer = rejected === "rejected-request" ? note : nonce;
              await until(() => events.some(e => pushedTurn(e, peer)),
                "Rejection stranded the deferred peer", 6000);
            }
            const timeout = rejectWake ? 23000 : 12000;
            const receipts = await Promise.all([
              acknowledgePushedTurn(session, messageId, backend, nonce, timeout),
              acknowledgePushedTurn(session, noteId, backend, note, timeout),
            ]);
            const later = randomUUID();
            receipts.push(await acknowledgePushedTurn(session, sendNote(later), backend, later, 12000));
            await until(() => events.some(e => e.type === "assistant.idle" && e.stops === 5),
              "Foreground did not finish three distinct pushes", 5000);
            assert.equal(new Set(receipts.map(r => r.turn)).size, 3);
            for (const body of [nonce, note, later]) {
              const matches = events.filter(e => pushedTurn(e, body));
              assert.equal(matches.length, 1, "Expected exactly one real user turn per message");
              assert(matches[0].data.transformedContent.includes(`requires_disposition: ${body === nonce}`));
            }
            assert(events.some(e => e.type === "tool.execution_complete" && e.data.success &&
              e.data.result?.content?.includes("command started in background")));
            const idle = events.findIndex(e => e.type === "assistant.idle");
            assert(idle >= 0 && events[idle].stops === 2, "Idle must follow both stops");
            assert(events.findIndex(e => e.type === "user.message" && e.data.content.startsWith("[telex]")) > idle);
            assert.deepEqual(events.filter(e => e.type === "user.message" && e.data.content.startsWith("[telex]"))
              .map(e => e.stops), [2, 3, 4], "Each push must start after its predecessor stops");
            assert(!events.some(e => e.type === "session.idle"), "Shell must still hold full idle");
            console.log("Deferred fan-in and later traffic during attached shell after continuation", receipts);
            continue;
          }
          const receipt = await acknowledgePushedTurn(session, messageId, backend, nonce, 12000);
          assert(!(await session.getEvents()).some(e => e.type === "hook.start" &&
            ["agentStop", "userPromptSubmitted", "sessionStart"].includes(e.data.hookType)));
          console.log("Hook-free idle retry before backstop:", receipt);
          nonce = randomUUID();
        }
      } else if (phase === "setup") {
        await cp(resolve("copilot", "bridge"), extension, { recursive: true });
        assert.deepEqual(cmd("copilot", "prompt-start"), {}, "Provisioning alone must not request reload");
        if (watchOnly || readyOnly) {
          bound = true;
          telex("--address", address, "copilot", "attach", "--session", sessionId, "--copilot-bridge");
        }
        await session.rpc.extensions.reload();
        firstPid = await until(pid, "Initial bridge never registered");
        bound = true;
        if (readyOnly) {
          const intentRoot = join(env.TELEX_RUN_DIR, "intents");
          const files = (await readdir(intentRoot, { recursive: true })).filter(f => f.endsWith(".intent.json"));
          assert.equal(files.length, 1);
          const live = async expected => {
            const intent = JSON.parse(await readFile(join(intentRoot, files[0])));
            return intent.state === "live" && intent.producer.pid === expected && intent;
          };
          const first = await until(() => live(firstPid), "Ready did not finalize first attach", 15000);
          const { lease_epoch: epoch } = status().lease;
          await session.rpc.extensions.reload();
          const next = await until(async () => {
            const replacement = await pid();
            return replacement && replacement !== firstPid && live(replacement);
          }, "Ready did not refresh warm replacement", 15000);
          assert.deepEqual(next.armed, first.armed);
          assert.equal(status().lease.lease_epoch, epoch);
          cmd("daemon", "stop", "--drain");
          cmd("daemon", "reconcile");
          await until(() => status().station_health === "attended_push", "Warm replacement not restored");
          console.log("First attach, warm reload and daemon replacement verified without watch or hooks");
          continue;
        }
        if (crossSession) {
          await crossSessionLoss(session, firstPid);
          continue;
        }
        if (!watchOnly) telex("--address", address, "copilot", "attach", "--session", sessionId, "--copilot-bridge");
        if (reloadWatch) {
          const intentRoot = join(env.TELEX_RUN_DIR, "intents");
          const files = (await readdir(intentRoot, {recursive:true})).filter(f => f.endsWith(".intent.json"));
          assert.equal(files.length, 1);
          const intent = async () => JSON.parse(await readFile(join(intentRoot, files[0])));
          const before = await intent();
          assert.equal(before.producer.pid, firstPid);
          assert.equal(before.state, "live");
          const status = () => telex("--address", address, "status");
          let { lease_epoch: epoch, owner_instance_id: owner } = status().lease;
          await session.rpc.extensions.reload();
          const secondPid = await until(async () => { const p = await pid(); return p && p !== firstPid && p; }, "Reload did not replace producer");
          assert.equal((await intent()).producer.pid, firstPid);
          assert.equal(status().station_health, "attended_push");
          const result = telex("--address", address, "copilot", "watch-bridge", "--for-secs", "1");
          console.log(JSON.stringify({address, firstPid, secondPid, epoch, result}));
          assert.equal(result.outcome, "window_ended");
          assert.equal(result.pid, secondPid);
          assert.equal(status().lease.lease_epoch, epoch);
          const live = await intent();
          assert.equal(live.state, "live");
          assert.equal(live.producer.pid, secondPid);
          assert.deepEqual(live.armed, before.armed);
          assert.equal(live.generation, before.generation + 1);
          const args = ["--backend", backend, "--address", address, "copilot", "watch-bridge"];
          if (restoredWatch) {
            const outgoing = await startWatch(args);
            cmd("daemon", "stop", "--drain");
            cmd("daemon", "reconcile");
            const restored = await until(() => {
              const state = status();
              return state.station_health === "attended_push" && state.lease;
            }, "New daemon did not restore the existing push member");
            const stopped = await outgoing.stopped.then(out => JSON.parse(out).outcome,
              error => { assert.match(error.stderr, /daemon can no longer confirm/); return "daemon_gone"; });
            assert(["binding_changed", "daemon_gone"].includes(stopped));
            assert.notEqual(restored.owner_instance_id, owner);
            assert(restored.lease_epoch > epoch);
            assert.deepEqual((await intent()).armed, live.armed);
            owner = restored.owner_instance_id;
            epoch = restored.lease_epoch;
            console.log("Original watch ended; starting a fresh watch after daemon recovery");
          }
          const checkMember = () => {
            const current = status();
            assert.equal(current.lease.lease_epoch, epoch);
            assert.equal(current.lease.owner_instance_id, owner);
            const member = current.daemon_members.find(m => m.session_id === sessionId);
            assert.equal(member.station_health, "attended_push");
            assert.equal(member.push_registered, true);
          };
          const unload = async (guard, oldPid) => {
            await rename(extension, join(root, "parked-extension"));
            await session.rpc.extensions.reload();
            await guard.expect(`Waiting up to 30s for a replacement of bridge PID ${oldPid}`);
            assert.throws(() => process.kill(oldPid, 0), { code: "ESRCH" });
          };
          const reload = async (oldPid, drain = false) => {
            const [successor] = await Promise.all([until(async () => {
              const p = await pid();
              if (!p || p === oldPid) return false;
              if (drain) {
                telex("copilot", "drain", "--session", sessionId);
                assert.equal((await intent()).producer.pid, p);
              }
              return p;
            }, "Replacement never registered", 60000, drain ? 10 : 250), session.rpc.extensions.reload()]);
            return successor;
          };
          if (refuseRotation) {
            const manifest = join(intentRoot, files[0]);
            const replaceIntent = async record => {
              record.generation++;
              await writeFile(`${manifest}.replacement`, JSON.stringify(record));
              await rename(`${manifest}.replacement`, manifest);
            };
            const expectExit = async (guard, oldPid, reason) => {
              await assert.rejects(guard.stopped, error => {
                assert.equal(error.code, 1);
                assert.equal(error.killed, false);
                const result = JSON.parse(error.stdout);
                assert.equal(result.outcome, "producer_exited");
                assert.equal(result.pid, oldPid);
                assert.doesNotMatch(error.stderr, /Continuing authenticated/);
                if (reason) {
                  assert.match(error.stderr, reason);
                  assert.match(error.stderr, /Do not automatically relaunch or reattach/);
                  assert(error.stderr.includes(`daemon ${live.armed.daemon_instance_id}, lease epoch ${epoch}`));
                } else assert.doesNotMatch(error.stderr, /Waiting up to|relaunch/);
                return true;
              });
              assert.equal((await intent()).producer.pid, oldPid);
            };
            // A changed descriptor is not proof of exit, even when the generation advances.
            const early = await startWatch(args);
            const changed = await intent();
            changed.producer.pid = process.pid;
            await replaceIntent(changed);
            assert.equal(JSON.parse(await early.stopped).outcome, "binding_changed");
            assert.match(early.diagnostics, /descriptor changed before the original process exited/);
            assert.doesNotMatch(early.diagnostics, /Waiting up to|Continuing authenticated/);
            process.kill(secondPid, 0);
            telex("copilot", "drain", "--session", sessionId);
            assert.equal((await intent()).producer.pid, secondPid);
            const limited = await startWatch([...args, "--for-secs", "20"]);
            let currentPid = await reload(secondPid);
            await expectExit(limited, secondPid);
            const expired = await startWatch(args, 50000);
            await unload(expired, currentPid);
            await expectExit(expired, currentPid, /no successor registered within 30s/);
            await rename(join(root, "parked-extension"), extension);
            currentPid = await reload(currentPid);
            const foreign = await startWatch(args);
            const original = JSON.parse(await readFile(registry, "utf8"));
            await unload(foreign, currentPid);
            await writeFile(registry, JSON.stringify({...original, sessionId: randomUUID(), pid: process.pid}));
            await expectExit(foreign, currentPid, /different session/);
            await rm(registry);
            await rename(join(root, "parked-extension"), extension);
            currentPid = await reload(currentPid);
            env.TELEX_LIVENESS_WINDOW_SECS = "0";
            const stale = await startWatch(args);
            delete env.TELEX_LIVENESS_WINDOW_SECS;
            const newer = await reload(currentPid);
            await expectExit(stale, currentPid, /lease expired/);
            const superseded = await startWatch(args);
            await unload(superseded, newer);
            const replaced = await intent();
            replaced.armed.armed_at_ms++;
            await replaceIntent(replaced);
            assert.equal(JSON.parse(await superseded.stopped).outcome, "binding_changed");
            assert.match(superseded.diagnostics, /live binding changed or was revoked/);
            assert.doesNotMatch(superseded.diagnostics, /Continuing authenticated/);
            assert.deepEqual((await intent()).armed, replaced.armed);
            await rename(join(root, "parked-extension"), extension);
            const lastPid = await reload(newer);
            const ending = await startWatch(args);
            await unload(ending, lastPid);
            const ended = JSON.parse(execFileSync(telexExe, ["--json", "--backend", backend, "copilot", "session-end"],
              { env, cwd: work, encoding: "utf8", input: '{"reason":"user_exit"}', timeout: 20000 }));
            assert.equal(ended.session_end, true);
            assert.equal(JSON.parse(await ending.stopped).outcome, "binding_changed");
            assert.match(ending.diagnostics, /binding was withdrawn|live binding changed or was revoked/);
            assert.doesNotMatch(ending.diagnostics, /Continuing authenticated/);
            console.log("Verified pre-exit descriptor change, limited exit, bounded absence, foreign session, expired lease, supersession and session end during rotation");
            continue;
          }
          const watch = await startWatch(args, 155000);
          cmd("copilot", "session-start");
          assert.equal((await intent()).producer.pid, secondPid);
          await unload(watch, secondPid);
          await sleep(2200);
          assert.throws(() => cmd(...args, "--for-secs", "1"), /exclusive bridge watch/);
          await rename(join(root, "parked-extension"), extension);
          let previous = await intent();
          for (const rotation of ["delayed", "immediate", "drain"]) {
            const oldPid = previous.producer.pid;
            if (rotation === "drain") {
              await unload(watch, oldPid);
              await rename(join(root, "parked-extension"), extension);
            }
            const successor = await reload(oldPid, rotation === "drain");
            await watch.expect(`Continuing authenticated push bridge watch from PID ${oldPid} to PID ${successor}`);
            process.kill(watch.pid, 0);
            const current = await intent();
            assert.equal(current.state, "live");
            assert.equal(current.producer.pid, successor);
            assert(current.generation === previous.generation + 1 ||
              (rotation === "drain" && current.generation === previous.generation + 2));
            assert.deepEqual(current.armed, live.armed);
            assert.equal(current.created_at_ms, live.created_at_ms);
            checkMember();
            assert.throws(() => cmd(...args, "--for-secs", "1"), /exclusive bridge watch/);
            previous = current;
            console.log(JSON.stringify({rotation, watchPid: watch.pid, oldPid, successor, epoch}));
          }
          const successor = previous.producer.pid;
          assert.deepEqual(cmd("copilot", "prompt-start"), {});
          assert.deepEqual(cmd("copilot", "turn-guard"), { decision: "allow" });
          assert.equal((await session.getEvents()).filter(e => e.type === "user.message").length, 0);
          telex("--address", sender, "attach", "--session", "fixture-sender", "--description", "fixture");
          await sleep(6000);
          checkMember();
          messageId = telex("send", "--session", "fixture-sender", "--from", sender, "--to", address,
            "--body", nonce, "--attention", "interrupt", "--subject", "delayed replacement").id;
          const receipt = await acknowledgePushedTurn(session, messageId);
          checkMember();
          process.kill(watch.pid, 0);
          console.log(JSON.stringify({watchPid: watch.pid, successor, epoch, ...receipt}));
          if (process.env.TELEX_PG_URL) {
            // Keep the refreshed descriptor through a real periodic evidence write.
            const evidenceRefresh = until(async () => {
              const current = await intent();
              return current.evidence.last_success_ms > previous.evidence.last_success_ms && current;
            }, "Daemon never refreshed live intent evidence", 80000);
            await Promise.race([watch.stopped.then(out => { throw Error(`Watch ended across evidence refresh: ${out}`); }),
              (async () => {
                const refreshed = await evidenceRefresh;
                assert.equal(refreshed.generation, previous.generation);
                assert.deepEqual(refreshed.producer, previous.producer);
                await sleep(6000);
              })()]);
            const dest = (...argv) => destination(backend, ...argv);
            try {
              await unload(watch, successor);
              dest("--address", address, "station", "takeover", "--from-instance", owner, "--from-epoch", String(epoch),
                "--session", "fixture-successor");
              assert.equal(JSON.parse(await watch.stopped).outcome, "binding_changed");
              const lease = dest("--address", address, "status").lease;
              assert.equal(lease.lease_epoch, epoch + 1);
              assert.notEqual(lease.owner_instance_id, owner);
              assert.equal((await intent()).producer.pid, successor);
            } finally { dest("daemon", "stop", "--drain"); }
          } else {
            await unload(watch, successor);
            telex("--address", address, "copilot", "detach", "--session", sessionId);
            const stopped = JSON.parse(await watch.stopped);
            assert.equal(stopped.pid, successor);
            assert.equal(stopped.outcome, "binding_changed");
            assert.throws(() => cmd(...args), /not armed/);
          }
          continue;
        }
        if (watchOnly) {
          const args = ["--backend", backend, "--address", address, "copilot", "watch-bridge"];
          assert.equal(cmd(...args, "--for-secs", "1").outcome, "window_ended");
          const intents = join(env.TELEX_RUN_DIR, "intents");
          const manifests = (await readdir(intents, { recursive: true })).filter(name => name.endsWith(".intent.json"));
          assert.equal(manifests.length, 1);
          const manifest = join(intents, manifests[0]);
          const recovered = JSON.parse(await readFile(manifest));
          assert.equal(recovered.state, "live");
          assert.equal(recovered.producer.pid, firstPid);
          const interrupted = await startWatch(args);
          await rename(manifest, `${manifest}.parked`);
          try { await assert.rejects(interrupted.stopped, /without a durable withdrawal/); }
          finally { await rename(`${manifest}.parked`, manifest); }
          // Delay the read itself, not the daemon or the watch process. The
          // private fixture view returns no proof until its aggregate finishes.
          const { DatabaseSync } = await import("node:sqlite");
          env.TELEX_WATCH_BRIDGE_PROOF_TIMEOUT_SECS = "3";
          const stalled = await startWatch(args);
          delete env.TELEX_WATCH_BRIDGE_PROOF_TIMEOUT_SECS;
          const slowDb = new DatabaseSync(database);
          try {
            slowDb.exec(`PRAGMA busy_timeout = 3000;
              BEGIN IMMEDIATE;
              ALTER TABLE detach_tombstones RENAME TO saved_tombstones;
              CREATE VIEW detach_tombstones(session_id, address, reason, at_ms) AS
                WITH RECURSIVE delay(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM delay WHERE n<100000000)
                SELECT NULL, NULL, NULL, max(n) FROM delay;
              COMMIT;`);
            await rename(manifest, `${manifest}.parked`);
            try {
              await assert.rejects(stalled.stopped, error => {
                assert.equal(error.code, 1);
                assert.equal(error.killed, false);
                assert.match(error.message, /timed out after 3s verifying durable bridge-watch withdrawal/);
                return true;
              });
            }
            finally { await rename(`${manifest}.parked`, manifest); }
            slowDb.exec(`BEGIN IMMEDIATE; DROP VIEW detach_tombstones;
              ALTER TABLE saved_tombstones RENAME TO detach_tombstones; COMMIT;`);
          } finally { slowDb.close(); }
          // Starting this watch on the same binding proves timeout released its lock.
          const { stopped } = await startWatch(args);
          await sleep(2100);
          assert.throws(() => cmd(...args, "--for-secs", "1"), /exclusive bridge watch/);
          telex("--address", address, "copilot", "detach", "--session", sessionId);
          assert.equal(JSON.parse(await stopped).outcome, "binding_changed");
          assert.equal(JSON.parse(await readFile(manifest)).state, "revoked");
          assert.throws(() => cmd(...args), /not armed/);
          // A later turn hook is no longer needed to finalize this binding.
          await session.rpc.extensions.reload();
          telex("--address", address, "copilot", "attach", "--session", sessionId, "--copilot-bridge");
          await session.rpc.extensions.reload();
          await until(pid, "Reprovisioned bridge never registered");
          const promoted = await startWatch(args);
          assert.equal(JSON.parse(await readFile(manifest)).state, "live");
          cmd("copilot", "session-start");
          assert.equal(JSON.parse(await readFile(manifest)).state, "live");
          await sleep(2400);
          assert.throws(() => cmd(...args, "--for-secs", "1"), /exclusive bridge watch/);
          telex("--address", address, "copilot", "detach", "--session", sessionId);
          assert.equal(JSON.parse(await promoted.stopped).outcome, "binding_changed");
          // Keep the original producer and its live manifest while another
          // owner takes the durable epoch. Only the daemon heartbeat sees the loss.
          await session.rpc.extensions.reload();
          telex("--address", address, "copilot", "attach", "--session", sessionId, "--copilot-bridge");
          await session.rpc.extensions.reload();
          const originalPid = await until(pid, "Handoff fixture bridge never registered");
          assert.equal(JSON.parse(await readFile(manifest)).state, "pending");
          const original = await startWatch(args);
          const beforeHandoff = JSON.parse(await readFile(manifest));
          assert.equal(beforeHandoff.state, "live");
          const owner = telex("--address", address, "status").lease;
          // SQLite is single-daemon. Model only the successor's fenced CAS;
          // heartbeat demotion, IPC checks and the producer watch are real.
          const db = new DatabaseSync(database);
          try {
            db.exec("PRAGMA busy_timeout = 3000");
            assert.equal(db.prepare(`UPDATE leases SET owner_instance_id = ?, lease_epoch = lease_epoch + 1,
              daemon_fence_token = daemon_fence_token + 1 WHERE address = ? AND owner_instance_id = ? AND lease_epoch = ?`)
              .run("fixture-successor", address, owner.owner_instance_id, owner.lease_epoch).changes, 1);
            assert.equal(JSON.parse(await original.stopped).outcome, "binding_changed");
            const lease = db.prepare("SELECT owner_instance_id, lease_epoch FROM leases WHERE address = ?").get(address);
            assert.equal(lease.owner_instance_id, "fixture-successor");
            assert.equal(lease.lease_epoch, owner.lease_epoch + 1);
          } finally { db.close(); }
          const afterHandoff = JSON.parse(await readFile(manifest));
          assert.equal(afterHandoff.generation, beforeHandoff.generation);
          assert.deepEqual(afterHandoff.producer, beforeHandoff.producer);
          assert.deepEqual(afterHandoff.armed, beforeHandoff.armed);
          assert.equal(await pid(), originalPid);
          process.kill(originalPid, 0);
          assert(!telex("daemon", "status").members.some(m => m.session_id === sessionId && m.address === address));
          console.log("Verified stalled withdrawal fails closed and releases the lock, window expiry, finalization, explicit detach and heartbeat demotion with unchanged manifest and producer");
          continue;
        }
        assert.deepEqual(cmd("copilot", "prompt-start"), {}, "Do not reload a live bridge");
        telex("--address", sender, "attach", "--session", "fixture-sender", "--description", "fixture");
      } else if (coldStart) {
        const replacement = await until(async () => {
          const current = await pid();
          return current && current !== firstPid && current;
        }, "Startup discovery did not launch the replacement");
        assert.equal(launches.length, 1);
        if (refuseCold) {
          // Withhold only the installed launcher. The CLI on PATH must not run.
          await until(async () => (await session.getEvents()).some(e =>
            e.data.message?.includes("launcher missing") && e.data.message.includes("copilot resume")),
          "Missing launcher did not surface recovery guidance", 15000);
          const host = JSON.parse(await readFile(registry)).lifecyclePid;
          const ready = (id, producer, parent) => cmd("copilot", "bridge-ready", "--session", id,
            "--pid", String(producer), "--host-pid", String(parent));
          assert.throws(() => ready(randomUUID(), replacement, host), /differs from the current Copilot session/);
          assert.throws(() => ready(sessionId, process.pid, host), /does not match/);
          assert.throws(() => ready(sessionId, replacement, process.pid), /does not match/);
          assert.equal(JSON.parse(await readFile(manifest)).producer.pid, firstPid);
          assert(!status().daemon_member_present);
          assert(!(await session.getEvents()).some(e => e.type === "user.message"));
          console.log("No launcher fallback, unrelated session, producer or host accepted; no push or ACK");
          continue;
        }
        const receipt = await acknowledgePushedTurn(session, messageId);
        const restored = JSON.parse(await readFile(manifest));
        assert.equal(restored.producer.pid, replacement);
        assert(restored.generation > original.generation);
        for (const key of ["store_key", "address", "session_id", "occupant", "scope", "description", "tags",
          "handler", "armed", "wake_on_cc", "cc_watermark_ms"]) assert.deepEqual(restored[key], original[key], key);
        const current = status();
        assert.equal(current.lease.owner_instance_id !== originalOwner, replaceDaemon);
        const member = current.daemon_members.find(m => m.session_id === sessionId);
        assert.equal(member.station_health, "attended_push");
        assert.equal(member.push_registered, true);
        assert.equal(member.push_wake_on_cc, true);
        for (const other of ["sdk:stopped", "sdk:detached"])
          assert(!telex("--address", other, "status").daemon_member_present);
        nonce = randomUUID();
        if (replaceDaemon) telex("--address", sender, "attach", "--session", "fixture-sender", "--description", "fixture");
        const next = telex("send", "--session", "fixture-sender", "--from", sender, "--to", address,
          "--body", nonce, "--attention", "interrupt", "--subject", "after startup").id;
        const followUp = await acknowledgePushedTurn(session, next);
        assert.notEqual(receipt.turn, followUp.turn);
        assert(!(await session.getEvents()).some(e => e.data.message?.includes("Telex could not verify")));
        assert.equal(reloadRequests, 0);
        console.log(JSON.stringify({ firstPid, replacement, replaceDaemon, receipt, followUp }));
      } else if (phase === "without-controller") {
        const catalog = await session.rpc.extensions.list();
        assert.equal(catalog.configured, false);
        assert.equal(launches.length, 0);
        assert.equal(await pid(), firstPid);
        assert(!(await session.getEvents()).some(e => e.type === "user.message"));
      } else {
        assert.equal(launches.length, 0);
        await rename(join(root, "parked-extension"), extension);
        if (denyReload) {
          await utimes(registry, 1, 1);
          const before = cmd("copilot", "turn-guard");
          assert.equal(before.decision, "block", JSON.stringify(before));
          assert(before.reason.includes("push bridge is not live") && before.reason.includes("extensions_reload"));
        }
        await session.sendAndWait({ prompt: "Please continue." }, 30000);
        assert.equal(reloadRequests, 1, "Normal turn must request exactly one host reload");
        if (denyReload) {
          const log = await readFile(join(env.TELEX_RUN_DIR, "copilot", "hook-events.ndjson"), "utf8");
          assert(log.trim().split("\n").map(line => JSON.parse(line)).some(row =>
            row.hook === "agentStop" && row.session_id === sessionId &&
            row.reason_code === "push_recovery_already_offered" && row.detail.includes(address)),
          "The actual stop hook must diagnose stale coverage without blocking");
          assert.deepEqual(cmd("copilot", "turn-guard"), { decision: "allow" });
          await session.sendAndWait({ prompt: "Continue the original task." }, 30000);
          assert.equal(reloadRequests, 1, "Neither prompt nor stop should repeat the refused reload");
          assert.equal(launches.length, 0);
          assert.deepEqual(cmd("copilot", "prompt-start"), {});
          telex("--address", "sdk:uncovered", "attach", "--session", sessionId, "--description", "Unrelated pull binding");
          const mixed = cmd("copilot", "turn-guard");
          assert.equal(mixed.decision, "block");
          assert(mixed.reason.includes("sdk:uncovered has no live waiter") && mixed.reason.includes("recovery was already offered"));
          assert(!mixed.reason.includes("extensions_reload"), mixed.reason);
          console.log("Refused reload: no second nudge, no launch and no acknowledgement");
          continue;
        }
        assert.equal(launches.length, 1, "The host must admit and launch exactly one replacement");
        const replacement = await until(async () => {
          const current = await pid();
          return current && current !== firstPid && current;
        }, "Cold resume did not replace the producer");
        const receipt = await acknowledgePushedTurn(session, messageId);
        console.log(JSON.stringify({ firstPid, replacement, ...receipt }));
      }
    } finally {
      assert.deepEqual(await client.stop(), []);
    }
    if (phase === "setup") {
      assert.throws(() => process.kill(firstPid, 0), { code: "ESRCH" });
      if (coldStart) await until(() => !status().daemon_member_present, "Unloaded station is still occupied");
      messageId = telex("send", "--session", "fixture-sender", "--from", sender, "--to", address,
        "--body", nonce, "--attention", "interrupt", "--subject", "disposable SDK restart").id;
      assert(Number.isSafeInteger(messageId));
      if (replaceDaemon) {
        cmd("daemon", "stop", "--drain");
        cmd("daemon", "reconcile");
      }
    }
    if (phase === "without-controller") {
      // Reproduce a live controller that did not discover the provisioned module
      // during startup, without patching the runtime or launching Node ourselves.
      await rename(extension, join(root, "parked-extension"));
    }
  }
} finally {
  model.close();
  if (bound && (!crossSession || cmd("daemon", "status").instance_id)) cmd("daemon", "stop", "--drain");
  await rm(root, { recursive: true, force: true, maxRetries: 3 });
}
