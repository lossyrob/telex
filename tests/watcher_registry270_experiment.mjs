import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawn, execFileSync } from "node:child_process";

const candidate = "cc2d9928b65d4d1d7784af856c1f1e9f5c01402f";
const output = path.resolve("registry270-evidence");
const cargoArgs = [
  "test", "--locked", "-p", "telex-watcher", "--no-default-features",
  "--features", "sqlite", "--lib", "--no-run", "--message-format=json",
];
const plan = {
  candidate,
  buildTimeoutSeconds: 900,
  experimentTimeoutSeconds: 600,
  conditionTimeoutSeconds: 120,
  maximumParallelConditions: 6,
  serialControls: 1,
  filter: "registry_v2::tests::",
  qualification: "Diagnostic experiment only; cannot clear PR270's original red check. No product lock change, retries, or sleeps.",
};
if (process.argv.includes("--dry-run")) {
  console.log(JSON.stringify({ plan, cargoArgs }, null, 2));
  process.exit(0);
}
assert.equal(process.platform, "darwin");
assert.equal(process.arch, "arm64");
assert.equal(process.env.RUST_TEST_THREADS, undefined);
const git = (...args) => execFileSync("git", args, { encoding: "utf8" }).trim();
assert.equal(git("rev-parse", "HEAD"), process.env.EXPECTED_EXPERIMENT_HEAD);
execFileSync("git", ["merge-base", "--is-ancestor", candidate, "HEAD"]);
const expectedPaths = [
  ".github/workflows/watcher-registry270-experiment.yml",
  "telex-watcher/src/registry_tests.rs",
  "tests/watcher_registry270_experiment.mjs",
].sort();
assert.deepEqual(git("diff", "--name-only", candidate, "HEAD").split("\n").sort(), expectedPaths);
assert.equal(git("status", "--porcelain"), "");
fs.mkdirSync(output);
const digest = file => createHash("sha256").update(fs.readFileSync(file)).digest("hex");
const result = {
  plan,
  experimentHead: git("rev-parse", "HEAD"),
  experimentTree: git("rev-parse", "HEAD^{tree}"),
  arch: process.arch,
  platform: process.platform,
  availableParallelism: os.availableParallelism(),
  imageOS: process.env.ImageOS,
  imageVersion: process.env.ImageVersion,
  macOS: execFileSync("sw_vers", { encoding: "utf8" }),
  kernel: execFileSync("uname", ["-a"], { encoding: "utf8" }),
  rustc: execFileSync("rustc", ["-Vv"], { encoding: "utf8" }),
  files: [...expectedPaths, "telex-watcher/src/ownership.rs", "telex-watcher/src/registry_v2.rs"]
    .map(file => ({ path: file, sha256: digest(file) })),
  conditions: [],
};
const save = () => fs.writeFileSync(path.join(output, "result.json"), JSON.stringify(result, null, 2) + "\n");
save();

async function run(command, args, label, timeoutSeconds, env) {
  const stdoutPath = path.join(output, `${label}.stdout.log`);
  const stderrPath = path.join(output, `${label}.stderr.log`);
  const stdout = fs.openSync(stdoutPath, "w");
  const stderr = fs.openSync(stderrPath, "w");
  const started = Date.now();
  let timedOut = false;
  const child = spawn(command, args, { env, stdio: ["ignore", stdout, stderr], detached: true });
  fs.closeSync(stdout);
  fs.closeSync(stderr);
  const timer = setTimeout(() => {
    timedOut = true;
    try {
      process.kill(-child.pid, "SIGKILL");
    } catch (error) {
      if (error.code !== "ESRCH") throw error;
    }
  }, timeoutSeconds * 1000);
  const status = await new Promise((resolve, reject) => {
    child.once("error", reject);
    child.once("exit", (code, signal) => resolve({ code, signal }));
  }).finally(() => clearTimeout(timer));
  return {
    label, command, args, pid: child.pid, timeoutSeconds, timedOut,
    startedAt: new Date(started).toISOString(),
    elapsedMs: Date.now() - started, ...status,
    stdout: { path: path.basename(stdoutPath), sha256: digest(stdoutPath) },
    stderr: { path: path.basename(stderrPath), sha256: digest(stderrPath) },
  };
}

result.build = await run("cargo", cargoArgs, "build", plan.buildTimeoutSeconds, process.env);
save();
assert.equal(result.build.code, 0, "native test binary build failed; see retained build logs");
const artifacts = fs.readFileSync(path.join(output, "build.stdout.log"), "utf8")
  .split("\n").filter(Boolean).map(line => JSON.parse(line))
  .filter(item => item.reason === "compiler-artifact" && item.target.name === "telex_watcher" &&
    item.target.kind.includes("lib") && item.profile.test && item.executable);
assert.equal(artifacts.length, 1, "expected exactly one native Watcher library test executable");
const binary = artifacts[0].executable;
result.binary = { path: binary, sha256: digest(binary) };
const started = Date.now();
let failed = false;
const condition = async (label, serial) => {
  const remaining = plan.experimentTimeoutSeconds - (Date.now() - started) / 1000;
  assert(remaining > 0, "experiment total deadline exhausted");
  const root = fs.mkdtempSync(path.join(os.tmpdir(), `registry270-${label}-`));
  const env = {
    ...process.env,
    TELEX_HOME: path.join(root, "home"),
    TELEX_DB: path.join(root, "telex.sqlite"),
    TELEX_INSTALL_ROOT: path.join(root, "install"),
    LOCALAPPDATA: path.join(root, "local"),
  };
  for (const name of ["TELEX_TEST_RESTORE_ROOT", "TELEX_TEST_RESTORE_PHASE", "TELEX_TEST_REGISTRY_OWNER_ROOT"]) {
    delete env[name];
  }
  const args = [plan.filter, "--nocapture", ...(serial ? ["--test-threads=1"] : [])];
  const receipt = await run(binary, args, label, Math.min(plan.conditionTimeoutSeconds, remaining), env);
  receipt.isolatedRoot = root;
  receipt.condition = serial ? "serial control" : "original default parallelism";
  result.conditions.push(receipt);
  failed ||= receipt.code !== 0;
  save();
  console.log(JSON.stringify(receipt));
  return receipt;
};
for (let index = 1; index <= plan.maximumParallelConditions; index++) {
  const receipt = await condition(`parallel-${index}`, false);
  if (receipt.code !== 0) break;
}
if ((Date.now() - started) / 1000 < plan.experimentTimeoutSeconds) {
  await condition("serial-control", true);
} else {
  result.serialControlUnavailable = "total experiment deadline exhausted";
  failed = true;
}
result.disposition = failed ?
  "Inspect diagnostic failures; no automatic fix, rerun or PR270 clearance." :
  "No failure reproduced in this finite instrumented sample; cause remains unproved and original PR270 red check is not waived.";
save();
console.log(JSON.stringify(result, null, 2));
process.exitCode = failed ? 1 : 0;
