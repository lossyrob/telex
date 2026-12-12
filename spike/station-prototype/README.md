# Telex Station prototype (macOS)

> **Prototype only.** This exists to define the Station user interface and prove
> it against real Telex. It is not hardened, not a supported client, and not the
> `station-app` workstream node. The design it argues for is in
> [DESIGN.md](DESIGN.md).

A messaging surface for a fleet of agents: agents send ordinary Telex messages
to an address you attend, and you triage, reply and organize from one window.

![Inbox](evidence/01-inbox-organized.jpg)

## What is here

| Path | What |
|---|---|
| `core/` | `station-core`: the engine. Attends Telex addresses, keeps a durable local projection (ingest before ack), notification policy, organization rules. UI-independent. |
| `core/src/bin/station-headless.rs` | The same engine behind a loopback HTTP + SSE API, for browser development and end-to-end tests. |
| `src/` | The React UI (three panes, Organize sheet, Settings). One codebase for the Mac app and the browser. |
| `src-tauri/` | The Mac shell: native notifications, menu-bar item, dock badge, "demand attention". |
| `agent-kit/` | What agents use: `station-notify.mjs` and the skill text to give them. |
| `scenarios/` | A demo fleet seed and the end-to-end suite. Real `telex`, nothing mocked. |
| `evidence/` | Screenshots, the end-to-end run, and a live Copilot CLI session transcript. |

## Run it

Prerequisites: Rust, Node 22, and the `telex` binary built from this worktree.

```bash
# If the local linker rejects the default SDK, select a compatible installed SDK.
# export SDKROOT=/Library/Developer/CommandLineTools/SDKs/MacOSX26.sdk
cargo build --bin telex                       # at the repo root
cd spike/station-prototype && npm ci
```

By default the Station runs in an **isolated Telex sandbox** under
`~/.telex-station/` with the worktree's `telex` binary. It never touches
`~/.telex`.

**Mac app**

```bash
npm run app:build
npm run app
```

**Browser (fastest for UI work)**

```bash
npm run station        # terminal 1: engine on http://127.0.0.1:4317
npm run dev            # terminal 2: UI on http://localhost:1430
```

**Fill it with a believable fleet**

```bash
npm run demo:seed
```

Run one or the other against a given sandbox, not both: the Mac app and
`station-headless` are the same Station and would compete for the address.

### Configuration

| Variable | Default | Meaning |
|---|---|---|
| `STATION_HOME` | `~/.telex-station` | Holds `sandbox/` (Telex) and `data/` (Station state). |
| `STATION_OPERATOR` | `$USER` | Your name; default address is `operator:<name>`. |
| `STATION_ADDRESS` | `operator:$USER` | First attended address (more can be added in Settings). |
| `STATION_TELEX_EXE` | worktree `target/debug/telex` | The `telex` binary to use. |
| `STATION_PORT` | `client` | How Station talks to Telex. See below. |
| `STATION_INSTALLED_ROOT` | unset | Use a real Telex install root instead of the sandbox. |
| `STATION_BACKEND` | config default | Named Telex backend profile. |

## How it talks to Telex

The default build includes both SQLite and PostgreSQL. The Rust Application
Client uses the exact sandbox executable or
the selected binary under `STATION_INSTALLED_ROOT`. Keep the executable
stable during a session. Rebuilding it while Station is running can trigger
an identity mismatch. Restart Station with the matching daemon after a rebuild.
Counterpart presence still uses `telex address list --json` on the selected
backend, so set `STATION_TELEX_EXE` to the corresponding versioned binary
when using an installed root.

A local scheduled Codex session can appear as **Awaiting first check**,
**Scheduled checks** or **Check overdue**. These states come from Telex's
observed checks. The next successful check can pick up a queued message.
Scheduled checks require a Telex binary with [Codex support](https://github.com/lossyrob/telex/pull/267).

Set `STATION_PORT=cli` for the ordinary CLI session fallback. This mode lacks
exact reconciliation of interrupted sends, human-authored metadata on
replies and “seen by a person” receipts.

## Giving agents the other half

```bash
export TELEX_ADDRESS=telex://me/project/impl-1     # this agent's address
export STATION_ADDRESS=operator:rob                # where the human listens
node agent-kit/station-notify.mjs --priority blocked \
  --subject "CI is red" --body "Need the PG secret rotated" \
  --options "Rotated, re-run|Skip the Postgres leg" --wait 900
```

The helper attaches the agent's address, sends one message with a
self-reported card (harness, machine, repo, branch, folder, terminal, session),
and with `--wait` blocks until you reply and prints your answer. Give agents
[`agent-kit/STATION-SKILL.md`](agent-kit/STATION-SKILL.md).

To point an agent at the sandbox this prototype uses, export the same `TELEX_*`
variables `scenarios/lib.mjs` sets in `sandboxEnv()`.

## Tests

```bash
cargo test --locked -p station-core
cargo build --locked -p station-core --bin station-headless
npm test                       # 9 UI model tests
npm run e2e                    # Application Client
STATION_PORT=cli npm run e2e    # CLI fallback
```

For a native smoke test, run these commands from the repository root after
`npm ci` in this prototype. The test opens the Mac app in a temporary home,
installs a private copy of Telex and checks the webview connection and
Station acknowledgment of a Watcher event. With a Codex-enabled CLI, set
`STATION_TEST_CODEX=1` for both suites to include the scheduled inbox.
Use `STATION_TELEX_EXE` to select that binary. The extra scenario uses a
synthetic Codex thread and creates no desktop automation.

```bash
cargo build --locked --workspace --bins
cd spike/station-prototype
npm run app:build
node scenarios/mac-smoke.mjs
# Optional, with TELEX_PG_URL and TELEX_PG_PASSWORD set for a disposable DB
node scenarios/mac-smoke.mjs --postgres
```

The PostgreSQL run creates a unique schema that lasts until you discard
the test database. If your home path is too long for a Watcher socket,
set `TELEX_TEST_HOME_ROOT` to a short private directory as described in
[the fixture instructions](../../CONTRIBUTING.md#stall-detector-fixture-isolation).

The end-to-end suite starts a real `station-headless` in a throwaway sandbox and
drives simulated agents through the real agent kit and CLI:

1. priority tiers map to status, counts and notification channels
2. self-reported card and Telex-recorded presence are both shown
3. a blocked agent gets the human's reply; the outcome is recorded in Telex
4. a reply to an absent agent queues durably and delivers on re-attach
5. an agent follow-up reopens the thread at the new priority
6. snooze defers in Telex, hides the thread, and wakes on time
7. flag, unread and per-message outcomes
8. organize: suggestions, rules, nesting, manual filing and precedence
9. notification overrides: project mute, agent elevate, thread mute, focus
10. a burst of banners folds into one summary; Blocked is never folded
11. the human can start a conversation and the agent can answer it
12. optional scheduled Codex delivery, threaded reply retry, acknowledgment and late tick rejection
13. multiple attended addresses, and a deliberate stop
14. untrusted content stays inert data
15. crash and restart: nothing lost, nothing duplicated, one summary

Also exercised by hand, with evidence in `evidence/`:

- **A live Copilot CLI session** was told it could only reach its operator
  through the helper. It sent a Blocked question, waited, received the reply
  typed into the Station UI, wrote the file the reply named, and reported back.
  See `copilot-cli-live-session.txt`.
- **The Mac app bundle** was built and launched: it attended the address with a
  live waiter anchored to the app process, its window loaded the UI and called
  the engine, and a Blocked message was submitted to macOS as a banner with
  sound and "demand attention" with no error.

## Not verified

- **How the native window, menu-bar item, dock badge and banner look on
  screen.** This was built from an automated session without screen-capture
  permission, so the Mac shell was checked by process, Telex and log evidence
  only. All UI screenshots are from the same UI running in a browser.
- Drag and drop onto projects, link opening, and the menu-bar "jump to thread"
  are implemented but were not exercised by an automated check. Keyboard
  shortcuts, the Organize sheet, replying, Settings and dark mode were driven in
  the browser.
- Real multi-machine use. The PostgreSQL smoke test runs on one Mac.
- Desktop scheduling across sleep and app restarts. The Codex scenario drives
  the CLI checks directly using a synthetic thread and automation identifier.
