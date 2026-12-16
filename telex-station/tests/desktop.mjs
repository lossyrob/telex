// Invoked by the Rust process fixture, never against a user's desktop data.
import assert from "node:assert/strict";
import { spawn, execFileSync } from "node:child_process";
import { once } from "node:events";
import { dirname, join } from "node:path";
import net from "node:net";
import { setTimeout as sleep } from "node:timers/promises";
import { chromium } from "playwright-core";

const {
  STATION_TEST_EXE,
  STATION_TEST_TELEX,
  TELEX_STATION_CONFIG,
  TELEX_DB,
  TELEX_RUN_DIR,
} = process.env;
const benchmark = !!process.env.STATION_BENCH_CASES;
const scope = benchmark ? "telex-app-station-pg-" : "telex-app-station-ui-";
assert(
  STATION_TEST_EXE &&
    STATION_TEST_TELEX &&
    TELEX_STATION_CONFIG?.includes(scope) &&
    (benchmark ? !TELEX_DB : TELEX_DB?.includes(scope)) &&
    TELEX_RUN_DIR?.includes(scope),
);
function cli(...args) {
  return JSON.parse(
    execFileSync(STATION_TEST_TELEX, ["--json", ...args], {
      encoding: "utf8",
      timeout: 18000,
    }),
  );
}
const addr = "session:impl";
const send = (to, subject, attention, body, more = []) =>
  cli(
    "send",
    "--session",
    "ui-agent",
    "--from",
    addr,
    "--to",
    to,
    "--attention",
    attention,
    "--subject",
    subject,
    "--body",
    body,
    ...more,
  );
let app, browser, page;
async function start() {
  const reservation = net.createServer();
  reservation.listen(0, "127.0.0.1");
  await once(reservation, "listening");
  const port = reservation.address().port;
  await new Promise((r) => reservation.close(r));
  app = spawn(STATION_TEST_EXE, [], {
    stdio: "inherit",
    env: {
      ...process.env,
      WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${port} --remote-debugging-address=127.0.0.1`,
    },
  });
  const url = `http://127.0.0.1:${port}`;
  for (let i = 0; i < 80; i++) {
    if (app.exitCode != null) throw Error(`Station exited ${app.exitCode}`);
    try {
      const r = await fetch(`${url}/json/version`);
      if (r.ok) break;
    } catch {}
    await sleep(250);
  }
  browser = await chromium.connectOverCDP(url);
  const ctx = browser.contexts()[0];
  page = ctx.pages()[0] ?? (await ctx.waitForEvent("page"));
  page.setDefaultTimeout(benchmark ? 90000 : 18000);
  await page.locator(".topbar").waitFor();
  for (let i = 0; i < 30; i++) {
    if (
      await page.getByText("2/2 addresses attending", { exact: true }).count()
    )
      return;
    await settings("Connection");
    const retry = page
      .locator(".msg")
      .filter({ hasText: /collision/i })
      .getByRole("button", { name: "Retry attendance (no takeover)" })
      .first();
    if (await retry.isVisible())
      await retry.click({ timeout: 1500 }).catch(() => {});
    await sleep(600);
  }
  throw Error(
    `Attendance did not recover: ${await page.locator("body").innerText()}`,
  );
}
async function settings(section) {
  const gear = page
    .getByRole("navigation", { name: "Workspaces" })
    .getByRole("button", { name: "Settings", exact: true });
  if ((await gear.getAttribute("aria-current")) !== "page") await gear.click();
  await page
    .getByRole("navigation", { name: "Settings sections" })
    .getByRole("button", { name: section, exact: true })
    .click();
}
async function rail(name) {
  await page
    .getByRole("navigation", { name: "Workspaces" })
    .getByRole("button", { name, exact: true })
    .click();
}
async function activity(filter = "Needs you") {
  await rail("Activity");
  await page
    .getByRole("group", { name: "Activity filter" })
    .getByRole("button", { name: new RegExp(`^${filter}`) })
    .click();
}
const replyBox = () => page.getByLabel(/^Reply to .* as /);
async function stop() {
  if (app && app.exitCode === null) {
    const exited = once(app, "exit");
    app.kill();
    await exited;
  }
  if (browser) {
    await browser.close();
    browser = undefined;
  }
}
async function timeReplies() {
  await activity();
  for (const item of process.env.STATION_BENCH_CASES.split("\n").map((v) =>
    JSON.parse(v),
  )) {
    const row = page.locator(".thread-row").filter({ hasText: item.subject });
    await row.click();
    const submit = page.getByRole("button", { name: /^Send( & mark done)?$/ });
    await replyBox().fill("Measured reply");
    await page
      .getByRole("checkbox", {
        name: /Resolves their request|Also mark this request done/,
      })
      .waitFor();
    await submit.waitFor();
    await page.waitForFunction(
      () => !document.querySelector(".chat-composer .btn-primary")?.disabled,
    );
    await page.evaluate(({ delivery, subject }) => {
      window.bench = {};
      const capture = () => {
        const b = window.bench;
        if (!b.click) return;
        if (
          !b.feedback &&
          /checking acceptance/i.test(
            document.querySelector(".composer")?.textContent ?? "",
          )
        )
          b.feedback = Date.now();
        if (
          !b.done &&
          document
            .querySelector(".cm-focus .receipt")
            ?.textContent.includes("Reply sent / handled")
        )
          b.done = Date.now();
        if (
          !b.refreshed &&
          !Array.from(document.querySelectorAll(".thread-row")).some((e) =>
            e.textContent.includes(subject),
          )
        )
          b.refreshed = Date.now();
      };
      window.benchObserver = new MutationObserver(capture);
      window.benchObserver.observe(document.body, {
        subtree: true,
        characterData: true,
        childList: true,
      });
      document.addEventListener(
        "click",
        () => (window.bench.click = Date.now()),
        { capture: true, once: true },
      );
      // Reproduce a periodic selected-thread refresh already in flight at click.
      void window.__TAURI_INTERNALS__.invoke("station", {
        command: { action: "thread", id: delivery },
      });
    }, item);
    await sleep(60);
    try {
      await submit.click({ timeout: 15000 });
    } catch (e) {
      console.error(
        "Synthetic benchmark state:",
        (await page.locator("body").innerText()).slice(0, 6000),
        "draft length",
        await replyBox()
          .inputValue()
          .then((v) => v.length),
      );
      throw e;
    }
    await page.waitForFunction(
      () => window.bench.refreshed && window.bench.done,
      null,
      { timeout: 65000 },
    );
    const timing = await page.evaluate(() => {
      window.benchObserver.disconnect();
      return window.bench;
    });
    console.log(
      "BENCH_UI",
      JSON.stringify({ parent: item.message, ...timing }),
    );
    const dismiss = page.getByRole("button", { name: "Dismiss", exact: true });
    if (await dismiss.isVisible()) await dismiss.click();
  }
}

async function exerciseDesktop() {
  await settings("Notifications");
  const prefs = page.getByRole("region", { name: "Notification preferences" });
  await prefs.getByLabel("Exact message kind").fill("question");
  await prefs.getByRole("button", { name: "Add override" }).click();
  const kind = prefs.getByRole("row", { name: /Kind: question/ });
  await kind.getByLabel("Kind: question popup").uncheck();
  await kind.getByLabel("Kind: question sound").selectOption("im");
  await prefs.locator("fieldset:not([disabled])").waitFor();
  const wave = Buffer.alloc(124, 0x80);
  wave.write("RIFF", 0);
  wave.writeUInt32LE(wave.length - 8, 4);
  wave.write("WAVEfmt ", 8);
  wave.writeUInt32LE(16, 16);
  wave.writeUInt16LE(1, 20);
  wave.writeUInt16LE(1, 22);
  wave.writeUInt32LE(8000, 24);
  wave.writeUInt32LE(8000, 28);
  wave.writeUInt16LE(1, 32);
  wave.writeUInt16LE(8, 34);
  wave.write("data", 36);
  wave.writeUInt32LE(80, 40);
  const picker = kind.getByLabel("Choose WAV for Kind: question");
  await picker.setInputFiles({
    name: "fixture.wav",
    mimeType: "audio/wav",
    buffer: wave,
  });
  await prefs
    .getByRole("status")
    .filter({ hasText: "Saved fixture.wav" })
    .waitFor();
  await picker.setInputFiles({
    name: "invalid.wav",
    mimeType: "audio/wav",
    buffer: Buffer.from("not audio"),
  });
  await prefs.getByRole("alert").waitFor();
  assert.equal(
    await kind.getByLabel("Kind: question sound").inputValue(),
    "wave",
  );
  if (process.env.STATION_NOTIFICATIONS_SCREENSHOT) {
    await kind.getByLabel("Kind: question popup").check();
    await prefs
      .getByRole("status")
      .filter({ hasText: "Saved Kind: question" })
      .waitFor();
    await page.screenshot({
      path: process.env.STATION_NOTIFICATIONS_SCREENSHOT,
    });
  }
  assert(
    await kind
      .getByRole("button", { name: "Test Kind: question alert" })
      .isDisabled(),
    "fixture config disables real popups",
  );
  await activity();
  // Exercise each button without replacing the operator's shared Windows clipboard.
  const addresses = page.getByRole("region", {
    name: "Your operator addresses",
  });
  await addresses.waitFor();
  await page.evaluate(() => {
    Object.defineProperty(navigator.clipboard, "writeText", {
      configurable: true,
      value: async (value) => {
        window.stationTestCopy = value;
      },
    });
  });
  for (const address of ["desk:primary", "desk:copy"]) {
    await addresses
      .getByRole("button", { name: `Copy address ${address}`, exact: true })
      .click();
    assert.equal(await page.evaluate(() => window.stationTestCopy), address);
    await addresses
      .getByRole("status")
      .filter({ hasText: `Copied ${address}` })
      .waitFor();
  }
  await page.evaluate(() => {
    Object.defineProperty(navigator.clipboard, "writeText", {
      configurable: true,
      value: async () => {
        throw new DOMException("Clipboard denied", "NotAllowedError");
      },
    });
  });
  await addresses
    .getByRole("button", { name: "Copy address desk:copy", exact: true })
    .click();
  await addresses
    .getByRole("alert")
    .filter({ hasText: "Could not copy desk:copy" })
    .waitFor();
  await page.evaluate(() => {
    delete navigator.clipboard.writeText;
  });
  cli(
    "attach",
    "--session",
    "ui-agent",
    "--address",
    addr,
    "--session-pid",
    String(process.pid),
  );
  const plan = send(
    "desk:copy",
    "Approve the Station receive-loop plan?",
    "next-checkpoint",
    "Plan review is ready.",
    ["--requires-disposition"],
  );
  // Enter through Chats so the first target is suggested, not explicitly chosen.
  await rail("Chats");
  await page.getByRole("button", { name: `Chat with ${addr}` }).click();
  const resolves = () =>
    page.getByRole("checkbox", { name: "Also mark this request done" });
  await replyBox().fill("Draft for the plan");
  await resolves().uncheck();
  await sleep(1100);
  const markdown = [
    "## CI report",
    "",
    "Check **credentials** before retrying.",
    "",
    "- [x] Reviewed `pg-ci`",
    "- [ ] Rotate the test credential",
    "",
    "> Synthetic environment only.",
    "",
    "| Job | Status |",
    "| --- | --- |",
    "| Postgres | Blocked |",
    "",
    "```text",
    "<fixture>literal code</fixture>",
    "```",
    "",
    "[Build log](https://md-fixture.invalid/build) and ![Chart](https://md-fixture.invalid/chart.png)",
    "",
    "<button>literal HTML</button> and encoded control: &#x202e;",
  ].join("\n");
  let resourceRequests = 0;
  await page.route("https://md-fixture.invalid/**", async (route) => {
    resourceRequests++;
    await route.abort();
  });
  const blocked = send(
    "desk:primary",
    "CI is red: Postgres credentials expired",
    "interrupt",
    markdown,
    ["--cc", "desk:copy", "--requires-disposition"],
  );
  await page.getByText(/2 requests need your decision/).waitFor();
  const assertPlanDraft = async () => {
    assert.equal(await replyBox().inputValue(), "Draft for the plan");
    assert.match(await replyBox().getAttribute("aria-label"), /as desk:copy$/);
    assert.match(
      await page.locator(".compose-context").innerText(),
      /receive-loop plan/,
    );
    assert(!(await resolves().isChecked()));
    await page
      .getByRole("button", { name: "Send reply", exact: true })
      .waitFor();
  };
  await assertPlanDraft();
  await activity();
  const critical = page
    .locator(".thread-row")
    .filter({ hasText: "CI is red:" });
  const earlier = () =>
    page
      .locator(".thread-row")
      .filter({ hasText: "Approve the Station receive-loop plan?" });
  const arrival = (row) => row.locator("time.received-time");
  await arrival(earlier()).waitFor();
  await arrival(critical).waitFor();
  const { DatabaseSync } = await import("node:sqlite");
  const store = new DatabaseSync(TELEX_DB, { readOnly: true });
  let earlierMs, blockedMs;
  try {
    const recorded = store.prepare(
      "SELECT delivered_at_ms AS ms FROM deliveries WHERE message_id=? AND recipient=?",
    );
    earlierMs = recorded.get(plan.id, "desk:copy").ms;
    blockedMs = recorded.get(blocked.id, "desk:primary").ms;
  } finally {
    store.close();
  }
  assert(earlierMs < blockedMs);
  assert.equal(
    await arrival(earlier()).getAttribute("datetime"),
    new Date(earlierMs).toISOString(),
  );
  assert.equal(
    await arrival(critical).getAttribute("datetime"),
    new Date(blockedMs).toISOString(),
  );
  assert.notEqual(
    await arrival(earlier()).innerText(),
    await arrival(critical).innerText(),
  );
  await critical.click();
  assert.equal(await replyBox().inputValue(), "");
  assert(await resolves().isChecked());
  await replyBox().fill("Draft for CI");
  await page.getByRole("button", { name: "Show", exact: true }).click();
  assert.equal(await replyBox().inputValue(), "Draft for CI");
  assert.match(await replyBox().getAttribute("aria-label"), /as desk:primary$/);
  await earlier().click();
  await assertPlanDraft();
  await critical.click();
  assert.equal(await replyBox().inputValue(), "Draft for CI");
  const body = page.locator(".cm-focus .msg-body");
  await body.getByRole("heading", { name: "CI report" }).waitFor();
  await page.emulateMedia({ colorScheme: "dark" });
  await checkContrast(body, ".cm-focus");
  await page.emulateMedia({ colorScheme: "light" });
  assert.equal(await body.locator("strong").innerText(), "credentials");
  assert.equal(await body.locator("li").count(), 2);
  assert.equal(await body.locator("li code").innerText(), "pg-ci");
  assert.equal(
    await body.locator("pre code").textContent(),
    "<fixture>literal code</fixture>\n",
  );
  assert.equal(await body.getByRole("cell", { name: "Blocked" }).count(), 1);
  const rendered = await body.innerText();
  for (const literal of [
    "[x]",
    "[ ]",
    "<button>literal HTML</button>",
    "[U+202E]",
    "Build log (https://md-fixture.invalid/build)",
    "Image: Chart (https://md-fixture.invalid/chart.png)",
  ]) {
    assert(rendered.includes(literal), `Missing inert text: ${literal}`);
  }
  assert.equal(
    await body.locator("a,img,button,input,[href],[src]").count(),
    0,
  );
  assert.equal(resourceRequests, 0);
  // List previews read as prose; the reading pane keeps the exact body.
  assert(
    (await critical.locator(".thread-snippet").innerText()).startsWith(
      "CI report Check credentials before retrying.",
    ),
  );
  // One chat holds both requests from this agent, oldest first, each with
  // its own decision card; the clicked one is focused and is the reply target.
  const chat = page.getByRole("region", { name: "Chat with session:impl" });
  assert.equal(await chat.getByRole("group", { name: "Request" }).count(), 2);
  await chat.getByRole("button", { name: "Details", exact: true }).click();
  const details = page.getByRole("complementary", { name: "Agent details" });
  await details.getByText(/Source: authoritative/).waitFor();
  const detailTime = arrival(page.locator(".cm-focus"));
  assert.equal(
    await detailTime.getAttribute("datetime"),
    await arrival(critical).getAttribute("datetime"),
  );
  assert.equal(
    await detailTime.getAttribute("aria-label"),
    await arrival(critical).getAttribute("aria-label"),
  );
  assert.equal(
    await page
      .locator(".list-scroll .thread-row")
      .first()
      .innerText()
      .then((s) => s.includes("CI is red:")),
    true,
  );
  // Station-local name, icon and note; the address is unchanged.
  await details.getByLabel("Display name").fill("CI Bot");
  await details.getByRole("button", { name: "🧪", exact: true }).click();
  await details
    .getByLabel(/How I get to this session/)
    .fill("devbox-2 · tmux main:3.1 (local note)");
  await details.getByRole("button", { name: "Save", exact: true }).click();
  const named = page.getByRole("region", { name: "Chat with CI Bot" });
  await named.getByRole("heading", { name: "CI Bot" }).waitFor();
  await named
    .locator(".chat-head")
    .getByText(/devbox-2 · tmux main:3\.1 \(local note\)/)
    .waitFor();
  assert((await critical.innerText()).includes("CI Bot needs your decision"));
  // Later on the other request keeps it open but changes its status.
  await named
    .locator("article", { hasText: "Plan review is ready." })
    .getByRole("button", { name: "◷ Later" })
    .click();
  await earlier().locator(".st-later").waitFor();
  await critical.click();
  await replyBox().fill("Unsent personal draft");
  await exerciseExplorer(critical, blocked.id);
  if (process.env.STATION_TEST_SCREENSHOT)
    await page.screenshot({ path: process.env.STATION_TEST_SCREENSHOT });
  const replyMarkdown = "Rotated **test credentials**; re-run `pg-ci`.";
  await replyBox().fill(replyMarkdown);
  assert(await resolves().isChecked(), "a fresh request defaults to handling");
  await page.getByRole("button", { name: "Send & mark done" }).waitFor();
  await replyBox().press("Control+Enter");
  await page
    .locator(".msg-mine .receipt summary")
    .filter({ hasText: "Reply sent / handled" })
    .waitFor();
  await activity("Sent");
  await page
    .locator(".op-row .st")
    .filter({ hasText: "Reply sent / handled" })
    .waitFor();
  assert.equal(await page.locator(".toast").count(), 0);
  await page.emulateMedia({ colorScheme: "dark" });
  await checkContrast(page.locator(".msg-mine .msg-body"), ".cm-main");
  await page.emulateMedia({ colorScheme: "light" });
  await activity();
  await earlier().click();
  await assertPlanDraft();
  await page.getByRole("button", { name: "New chat", exact: true }).click();
  const sender = page.getByLabel("Send as", { exact: true });
  const sendButton = page.getByRole("button", { name: "Send", exact: true });
  await page.getByLabel("To", { exact: true }).fill(addr);
  await page.getByLabel("Message CI Bot", { exact: true }).fill("New message");
  assert(await sender.isVisible());
  assert(await sendButton.isDisabled());
  await page.getByLabel("Message CI Bot", { exact: true }).press("Control+Enter");
  assert(await sender.isVisible());
  await sender.selectOption("desk:primary");
  assert(await sendButton.isEnabled());
  await page.getByRole("button", { name: "Discard", exact: true }).click();
  const reply = cli(
    "wait",
    "--address",
    addr,
    "--session",
    "ui-agent",
    "--timeout-ms",
    "4000",
  );
  assert(JSON.stringify(reply).includes(replyMarkdown));
  execFileSync("pwsh", [
    "-NoProfile",
    "-NonInteractive",
    "-Command",
    `if (!(Get-Process -Id ${app.pid}).CloseMainWindow()) {throw 'fixture close failed'}`,
  ]);
  // Closing the window is not quitting. Observe through this fixture's own
  // webview even when Windows throttles hidden-window repaint/timers.
  send(
    "desk:copy",
    "Arrived with the window closed",
    "background",
    "Tray trial.",
    ["--requires-disposition"],
  );
  await page.waitForFunction(
    async () => {
      const s = await window.__TAURI_INTERNALS__.invoke("station", {
        command: { action: "snapshot" },
      });
      return s.feed.some(
        (r) =>
          r.subject === "Arrived with the window closed" &&
          r.consumed &&
          r.open,
      );
    },
    null,
    { polling: 500, timeout: 18000 },
  );
  await stop();
  const offline = send(
    "desk:primary",
    "Arrived while Station was stopped",
    "background",
    "Review after restart.",
    ["--requires-disposition"],
  );
  // Distinguish the three clocks deterministically: yesterday's Telex queue
  // timestamp, the sender's clock, and today's startup backfill. Fixture only.
  const delivered = new Date();
  delivered.setDate(delivered.getDate() - 1);
  delivered.setHours(9, 8, 7, 456);
  const fixture = new DatabaseSync(TELEX_DB);
  try {
    assert.equal(
      fixture
        .prepare(
          "UPDATE deliveries SET delivered_at_ms=? WHERE message_id=? AND recipient=?",
        )
        .run(delivered.getTime(), offline.id, "desk:primary").changes,
      1,
    );
  } finally {
    fixture.close();
  }
  const projection = new DatabaseSync(
    join(dirname(TELEX_STATION_CONFIG), "station.sqlite3"),
  );
  try {
    assert.equal(
      projection
        .prepare(
          "UPDATE feed SET row_json=json_remove(row_json,'$.received') WHERE message=? AND address=?",
        )
        .run(plan.id, "desk:copy").changes,
      1,
    );
  } finally {
    projection.close();
  }
  await start();
  await activity();
  const backfilled = page
    .locator(".thread-row")
    .filter({ hasText: "Arrived while Station was stopped" });
  await backfilled.waitFor();
  assert.equal(
    await arrival(backfilled).getAttribute("datetime"),
    delivered.toISOString(),
  );
  assert(!(await arrival(backfilled).innerText()).includes("Today"));
  assert.equal(
    await arrival(earlier()).getAttribute("datetime"),
    new Date(earlierMs).toISOString(),
  );
  assert.equal(
    await page.locator(".thread-row").filter({ hasText: "CI is red:" }).count(),
    0,
  );
  // Projects group chats; a rule files matching addresses automatically.
  await settings("Projects");
  const fresh = page.getByRole("article", { name: "New project" });
  await fresh.getByLabel("Project name").fill("Payments");
  await fresh.getByLabel("Auto-file rule").fill("impl");
  await fresh.getByRole("button", { name: "Add project" }).click();
  await page
    .getByRole("article", { name: "Project Payments" })
    .getByText("CI Bot")
    .waitFor();
  await rail("Chats");
  await page
    .getByRole("group", { name: "Payments" })
    .getByRole("button", { name: "Chat with CI Bot" })
    .click();
  assert.equal(await page.locator(".msg-mine").count(), 1);
  assert.equal(
    await page.locator(".msg-mine .msg-body strong").innerText(),
    "test credentials",
  );
  assert.equal(
    await page.locator(".msg-mine .msg-body code").innerText(),
    "pg-ci",
  );
  if (process.env.STATION_UX_SCREENSHOT_DIR) {
    const shot = (name) =>
      page.screenshot({
        path: join(process.env.STATION_UX_SCREENSHOT_DIR, `${name}.png`),
      });
    await shot("ux-sent");
    await page.getByRole("button", { name: "New chat", exact: true }).click();
    await page.getByLabel("To", { exact: true }).waitFor();
    await shot("ux-compose");
    await page.getByRole("button", { name: "Discard", exact: true }).click();
    await settings("Connection");
    await shot("ux-connection");
  }
  await settings("Notifications");
  const restored = page.getByRole("region", {
    name: "Notification preferences",
  });
  await restored
    .getByRole("row", { name: /Kind: question/ })
    .getByRole("option", { name: "WAV: fixture.wav" })
    .waitFor({ state: "attached" });
  assert.equal(
    await restored.getByLabel("Kind: question sound").inputValue(),
    "wave",
    "WAV choice survives restart",
  );
  await restored
    .getByRole("button", { name: "Remove Kind: question override" })
    .click();
  await restored
    .getByRole("status")
    .filter({ hasText: "Override removed" })
    .waitFor();
  await activity();
  await earlier().click();
  await replyBox().fill("Still deciding");
  await replyBox().press("End");
  await replyBox().press("Enter");
  assert.equal(await replyBox().inputValue(), "Still deciding\n");
  await resolves().uncheck();
  await page.getByRole("button", { name: "Send reply", exact: true }).click();
  await earlier().waitFor();
  await page
    .locator(".msg-mine .receipt summary")
    .filter({ hasText: "Reply accepted · still open" })
    .waitFor();
  const plain = cli("read", "--id", String(plan.id), "--full");
  assert(
    plain.thread.some(
      ({ message }) =>
        message.parent_id === plan.id &&
        message.from_addr === "desk:copy" &&
        message.body === "Still deciding\n",
    ),
  );
  assert(!plain.dispositions.some((d) => d.state === "handled"));
  await exerciseDraftLifecycle(DatabaseSync);
  console.log(
    "Windows WebView2: personal alerts and WAV selection persist; ordinary CLI -> Station reply/handle, tray receive and restart verified.",
  );
}

async function exerciseDraftLifecycle(DatabaseSync) {
  const peer = "session:drafts";
  cli(
    "attach",
    "--session",
    peer,
    "--address",
    peer,
    "--session-pid",
    String(process.pid),
  );
  cli(
    "send",
    "--session",
    peer,
    "--from",
    peer,
    "--to",
    "desk:primary",
    "--subject",
    "Review draft",
    "--body",
    "Can you review this?",
    "--requires-disposition",
  );
  await rail("Chats");
  const chat = page.getByRole("button", { name: `Chat with ${peer}` });
  await chat.click();
  const editor = replyBox();
  const resolve = page.getByRole("checkbox", {
    name: "Also mark this request done",
  });
  const sendOnly = page.getByRole("button", { name: "Send reply", exact: true });
  await editor.fill("First submission");
  await resolve.uncheck();
  await page.locator(".chat-composer .btn-primary:enabled").waitFor();

  // Hold only the disposable projection's writer until the editor has remounted.
  const db = new DatabaseSync(
    join(dirname(TELEX_STATION_CONFIG), "station.sqlite3"),
    { timeout: 3000 },
  );
  db.exec("BEGIN IMMEDIATE");
  try {
    await sendOnly.click();
    await page.getByText(/Sending; checking acceptance/).waitFor();
    await page.getByRole("button", { name: "Chat with CI Bot" }).click();
    await chat.click();
    assert.equal(await editor.inputValue(), "First submission");
    assert(!(await editor.isEditable()), "submitted text is locked on return");
    assert(await resolve.isDisabled(), "pending resolution choice is locked");
  } finally {
    db.exec("ROLLBACK");
    db.close();
  }
  const sent = page.locator(".msg-mine");
  await sent.filter({ hasText: "First submission" }).waitFor();
  assert.equal(await editor.inputValue(), "");
  assert(await editor.isEditable());
  await editor.fill("Second submission");
  await resolve.uncheck();
  await sendOnly.click();
  await sent.filter({ hasText: "Second submission" }).waitFor();
  const ids = await sent.evaluateAll((rows) => rows.map((r) => r.id));
  assert.equal(new Set(ids).size, 2, "the second reply has a new operation ID");

  await editor.fill("Needs explicit follow-up");
  const question = page.getByRole("article", { name: `${peer}: Review draft` });
  await question
    .getByRole("button", { name: /Mark done without replying/ })
    .click();
  const changed = page.getByText(/This request changed/);
  await changed.waitFor();
  await activity("Sent");
  await page.locator(".op-row").filter({ hasText: "First submission" }).click();
  assert(await changed.isVisible(), "viewing Sent cannot confirm a follow-up");
  assert(await sendOnly.isDisabled());
  await editor.press("Control+Enter");
  assert.equal(await editor.inputValue(), "Needs explicit follow-up");
  assert.equal(await sent.count(), 2);

  await question.hover();
  await question.getByRole("button", { name: "Reply", exact: true }).click();
  await page.locator(".chat-composer .btn-primary:enabled").waitFor();
  assert.equal(await editor.inputValue(), "Needs explicit follow-up");
  await editor.press("Control+Enter");
  await sent.filter({ hasText: "Needs explicit follow-up" }).waitFor();
  assert.equal(await sent.count(), 3);
  assert(await question.getByText(/Done · handled/).isVisible());
}

async function checkContrast(body, surface) {
  const ratio = await body.evaluate((el, selector) => {
    function luminance(rgb) {
      const [r, g, b] = rgb.match(/\d+/g).map((v) => {
        const c = Number(v) / 255;
        return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
      });
      return 0.2126 * r + 0.7152 * g + 0.0722 * b;
    }
    const fg = luminance(getComputedStyle(el).color);
    const bg = luminance(getComputedStyle(el.closest(selector)).backgroundColor);
    return (Math.max(fg, bg) + 0.05) / (Math.min(fg, bg) + 0.05);
  }, surface);
  assert(ratio >= 4.5, `${surface} text contrast was ${ratio.toFixed(2)}:1`);
}

async function exerciseExplorer(personalRow, personalId) {
  const outside = "session:outside",
    second = "session:archive";
  for (const a of [outside, second])
    cli(
      "attach",
      "--session",
      a,
      "--address",
      a,
      "--session-pid",
      String(process.pid),
    );
  const root = cli(
    "send",
    "--session",
    outside,
    "--from",
    outside,
    "--to",
    second,
    "--subject",
    "Observer-only traffic",
    "--body",
    "## Observer reader\n\nSynthetic private message.",
    "--requires-disposition",
  );
  cli(
    "reply",
    "--session",
    second,
    "--address",
    second,
    "--to-message",
    String(root.id),
    "--subject",
    "Fixture follow-up",
    "--body",
    "External follow-up",
  );
  const toolCall = cli(
    "send",
    "--session",
    outside,
    "--from",
    outside,
    "--to",
    second,
    "--kind",
    "icm-call",
    "--subject",
    "Tool call fixture",
    "--body",
    JSON.stringify({ protocol: 1, tool: "lookup", arguments: { id: "x" } }),
  );
  const snapshot = () =>
    page.evaluate(async () => {
      const s = await window.__TAURI_INTERNALS__.invoke("station", {
        command: { action: "snapshot" },
      });
      return s.feed
        .map((r) => [
          r.key.message_id,
          r.key.delivery_id,
          r.unread,
          r.open,
          r.consumed,
        ])
        .sort((a, b) => a[1] - b[1]);
    });
  // The earlier question also has a CC delivery, visible on Station's next
  // history sync. Don't mistake its legitimate arrival for an Explorer edit.
  const untilSnapshot = async (predicate) => {
    const deadline = Date.now() + 20000;
    do {
      const rows = await snapshot();
      if (predicate(rows)) return rows;
      await sleep(250);
    } while (Date.now() < deadline);
    throw Error(
      "Expected exact fixture deliveries did not appear before timeout",
    );
  };
  // The open chat marks what it shows as seen, including the CC copy once it
  // syncs. Wait for that so Explorer is the only thing left to observe.
  const before = await untilSnapshot(
    (rows) =>
      rows.filter(([id, , unread]) => id === personalId && !unread).length ===
      2,
  );
  await page.getByRole("button", { name: "Explorer", exact: true }).click();
  const scope = page.locator(".explorer");
  // Threads is the default view: one card per thread, newest activity first.
  const card = scope.getByRole("button", { name: /Observer-only traffic/ });
  await card.waitFor();
  assert.equal(await card.getAttribute("aria-expanded"), "false");
  assert((await card.innerText()).includes("2 messages"));
  await card.click();
  const tree = scope.getByRole("tree", { name: `Thread #${root.id} messages` });
  const reply = tree
    .locator('[role="treeitem"][aria-level="2"]')
    .filter({ hasText: "Fixture follow-up" });
  await reply.waitFor();
  assert.equal(await reply.getAttribute("aria-level"), "2");
  await tree
    .getByRole("button", { name: `Collapse 1 reply to #${root.id}` })
    .click();
  assert.equal(await reply.count(), 0);
  await tree
    .getByRole("button", { name: `Expand 1 reply to #${root.id}` })
    .click();
  await scope.getByRole("button", { name: "Expand all", exact: true }).click();
  await scope
    .getByRole("tree", { name: `Thread #${personalId} messages` })
    .waitFor();
  await scope
    .getByRole("button", { name: "Collapse all", exact: true })
    .click();
  assert.equal(await scope.getByRole("tree").count(), 0);
  await card.click();
  await reply.locator(".tree-node").click();
  await scope
    .getByRole("region", { name: "Read-only message reader" })
    .getByText("External follow-up")
    .waitFor();
  if (process.env.STATION_EXPLORER_SCREENSHOT)
    await page.screenshot({ path: process.env.STATION_EXPLORER_SCREENSHOT });
  await scope
    .getByRole("button", { name: "All messages", exact: true })
    .click();
  await scope.getByRole("button", { name: /Observer-only traffic/ }).waitFor();
  // JSON bodies render formatted, with a summary, never as Markdown prose.
  await scope.getByRole("button", { name: /Tool call fixture/ }).click();
  const json = scope
    .getByRole("region", { name: "Read-only message reader" })
    .locator(".json-body");
  await json.getByText("JSON · tool lookup").waitFor();
  assert((await json.locator("pre").innerText()).includes(`"tool": "lookup"`));
  assert.ok(toolCall.id);
  await scope
    .getByRole("button", { name: "Follow latest", exact: true })
    .click();
  const arrival = send(
    "desk:copy",
    "Arrival during inspection",
    "background",
    "Synthetic concurrent receive.",
  );
  await scope
    .getByRole("button", { name: /Arrival during inspection/ })
    .waitFor();
  await untilSnapshot((rows) =>
    rows.some(
      ([id, , unread, , consumed]) => id === arrival.id && unread && consumed,
    ),
  );
  await scope.getByRole("button", { name: /Observer-only traffic/ }).click();
  const reader = scope.getByRole("region", {
    name: "Read-only message reader",
  });
  await reader
    .getByRole("heading", { name: "Observer reader", exact: true })
    .waitFor();
  await reader.getByText(/Not consumed/).waitFor();
  await reader.getByRole("button", { name: "Expand reader" }).click();
  assert.equal(
    await scope.getByRole("region", { name: "Explorer message list" }).count(),
    0,
  );
  await reader.getByRole("button", { name: "Split view" }).click();
  assert.equal(
    await scope
      .getByRole("button", { name: /handle|acknowledge|reply &/i })
      .count(),
    0,
  );
  await reader.getByRole("button", { name: `View thread #${root.id}` }).click();
  await scope
    .getByRole("navigation", { name: "Explorer location" })
    .getByText(`Thread #${root.id}`)
    .waitFor();
  await scope
    .getByRole("tree", { name: `Thread #${root.id} messages` })
    .locator('[role="treeitem"][aria-level="2"]')
    .filter({ hasText: "Fixture follow-up" })
    .waitFor();
  await scope
    .getByRole("button", { name: "Address directory", exact: true })
    .click();
  await scope.getByLabel("Address filter").fill(second);
  await scope.getByRole("button", { name: "Apply", exact: true }).click();
  await scope
    .getByRole("button", { name: new RegExp(`${second}.*2 queued`) })
    .click();
  await scope.getByRole("button", { name: /Observer-only traffic/ }).waitFor();
  assert.deepEqual(
    (await snapshot()).filter(([id]) => id !== arrival.id),
    before,
  );
  await activity();
  assert(await personalRow.isVisible());
  assert.equal(await replyBox().inputValue(), "Unsent personal draft");
  assert(before.some(([id]) => id === personalId));
}

try {
  await start();
  if (benchmark) await timeReplies();
  else await exerciseDesktop();
} finally {
  await stop();
}
