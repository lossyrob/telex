// Launch the packaged webview, the real Watcher host and an isolated versioned
// Telex installation. Only the Codex clock and automation identity are synthetic.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { ROOT, sleep } from "./lib.mjs";

assert.equal(process.platform, "darwin", "the Station bundle requires macOS");
const bin = path.resolve(ROOT, "../../target/debug");
const app = path.join(ROOT, "target/debug/bundle/macos/Telex Station.app/Contents/MacOS/telex-station");
const watcher = path.join(bin, "telex-watcher");
const detector = path.join(bin, "watcher_resilience_detector");
let cli = process.env.STATION_TELEX_EXE || path.join(bin, "telex");
for (const file of [app, cli, watcher, detector, path.join(bin, "watcher_process_guard")]) {
  fs.accessSync(file, fs.constants.X_OK);
}

const postgres = process.argv.includes("--postgres");
let backend = 'kind="sqlite"';
if (postgres) {
  assert.ok(process.env.TELEX_PG_URL, "set TELEX_PG_URL to a disposable PostgreSQL database");
  assert.ok(process.env.TELEX_PG_PASSWORD, "set TELEX_PG_PASSWORD for the disposable database");
  backend = [
    'kind="postgres"', 'auth="password"',
    `url=${JSON.stringify(process.env.TELEX_PG_URL)}`,
    `schema="station_${randomUUID().replaceAll("-", "")}"`,
    'password_env="TELEX_PG_PASSWORD"',
  ].join("\n");
}

// Watcher's Unix socket needs a short home with private ancestry.
const home = fs.mkdtempSync(path.join(process.env.TELEX_TEST_HOME_ROOT || os.homedir(), "w"));
const base = fs.mkdtempSync("/private/tmp/tsx-");
const root = path.join(base, "install");
const log = path.join(base, "app.log");
const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !/^(TELEX_|STATION_)/.test(k)));
if (postgres) env.TELEX_PG_PASSWORD = process.env.TELEX_PG_PASSWORD;
else backend += `\npath="${base}/demo.db"`;
Object.assign(env, {
  HOME: home, CODEX_THREAD_ID: randomUUID(),
  TELEX_INSTALL_ROOT: root, TELEX_HOME: path.join(base, "h"), TELEX_RUN_DIR: path.join(base, "r"),
  TELEX_CONFIG: path.join(base, "h/config.toml"), XDG_STATE_HOME: path.join(base, "s"),
  STATION_HOME: path.join(base, "ui"), STATION_INSTALLED_ROOT: root, STATION_DEBUG: "1",
  STATION_OPERATOR: "fixture", STATION_ADDRESS: "operator:fixture", STATION_BACKEND: "fixture",
});

function run(args, optional = false) {
  const result = spawnSync(args[0], args.slice(1), { env, timeout: 20_000, encoding: "utf8" });
  if (result.status !== 0) {
    if (optional) return null;
    throw result.error || new Error(`${args[0]} failed: ${result.stderr} ${result.stdout}`);
  }
  return JSON.parse(result.stdout);
}
const tx = (...args) => run([cli, "--json", ...args]);
const hostArgs = [watcher, "--registry", path.join(base, "registry.db"), "--json"];
const watch = (...args) => run([...hostArgs, ...args]);
const launch = (args, fd) => spawn(args[0], args.slice(1), { env, stdio: ["ignore", fd, fd] });
const alive = (child) => child && child.exitCode === null && child.signalCode === null;
let station, host, binding;

async function waitFor(label, condition) {
  const end = Date.now() + 30_000;
  while (Date.now() < end && alive(station) && (!host || alive(host))) {
    if (condition()) return;
    await sleep(250);
  }
  throw new Error(`Failed waiting for ${label}\n${fs.readFileSync(log, "utf8").slice(-2000)}`);
}

async function stop(child) {
  if (!alive(child)) return;
  child.kill("SIGTERM");
  for (let i = 0; alive(child) && i < 50; i++) await sleep(100);
  if (alive(child)) child.kill("SIGKILL");
}

const fd = fs.openSync(log, "w");
try {
  for (const dir of [root, env.TELEX_HOME, env.TELEX_RUN_DIR, env.XDG_STATE_HOME, env.STATION_HOME]) {
    fs.mkdirSync(dir, { mode: 0o700 });
  }
  fs.writeFileSync(env.TELEX_CONFIG, `default="fixture"\n[backends.fixture]\n${backend}\n`, { mode: 0o600 });
  tx("upgrade", "--from", cli, "--root", root, "--version", "localtest", "--skip-drain");
  cli = env.STATION_TELEX_EXE = tx("version", "--root", root).version.install.current_binary;
  tx("init");
  station = launch([app], fd);
  await waitFor("native waiter", () => tx("--address", env.STATION_ADDRESS, "status").live_waiters_count === 1);
  const targets = [["native", env.STATION_ADDRESS]];
  if (process.env.STATION_TEST_CODEX === "1") {
    binding = tx("--address", "agent:fixture", "codex", "bind", "--every", "1m").binding;
    tx("codex", "confirm", "--binding", binding, "--automation", "synthetic-test");
    targets.push(["scheduled", "agent:fixture"]);
  }
  host = launch([...hostArgs, "--install-root", root, "run"], fd);
  await waitFor("Watcher", () => run([...hostArgs, "status"], true)?.ok);

  for (const [id, target] of targets) {
    const dir = path.join(base, id);
    fs.mkdirSync(dir);
    fs.writeFileSync(path.join(dir, "permit-0"), "");
    const file = dir + ".json";
    fs.writeFileSync(file, JSON.stringify({
      schemaVersion: 2, id, command: [detector, dir], intervalSeconds: 3600, timeoutSeconds: 15,
      backendProfile: "fixture", sender: "service:watcher", target, initialState: 0,
    }));
    watch("register", file);
    await waitFor(`Watcher event for ${target}`, () => watch("show", id).result.value.lastSuccessAt);
    watch("pause", id);
  }
  const state = path.join(env.STATION_HOME, "data/station-state.json");
  await waitFor("Station acknowledgment", () => fs.existsSync(state) &&
    Object.values(JSON.parse(fs.readFileSync(state, "utf8")).messages).some(m => m.body === "cursor 0" && m.acked));
  await waitFor("native UI", () => fs.readFileSync(log, "utf8").includes("ui -> engine: snapshot"));
  console.log("PASS Native Station acknowledged its Watcher event");
  if (binding) {
    const check = () => tx("codex", "check", "--binding", binding);
    const { message, receipt } = check();
    assert.equal(message.body, "cursor 0");
    tx("codex", "ack", "--binding", binding, "--receipt", receipt);
    assert.equal(check().result, "empty");
    console.log("PASS Scheduled Codex acknowledged its Watcher event");
  }
} finally {
  if (alive(host)) {
    run([...hostArgs, "shutdown"], true);
    for (let i = 0; alive(host) && i < 50; i++) await sleep(100);
    await stop(host);
  }
  if (binding) run([cli, "--json", "codex", "unbind", "--binding", binding], true);
  await stop(station);
  fs.closeSync(fd);
  if (env.STATION_TELEX_EXE) {
    const drain = spawnSync(cli, ["daemon", "stop", "--drain"], { env, timeout: 20_000, encoding: "utf8" });
    if (drain.status !== 0 && !drain.stderr?.includes("daemon is not running")) {
      throw new Error(`Could not drain fixture at ${base}: ${drain.stderr || drain.error}`);
    }
  }
  for (const dir of [home, base]) fs.rmSync(dir, { recursive: true, force: true, maxRetries: 3 });
}
