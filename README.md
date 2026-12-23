<p align="center">
  <img src="assets/telex.png" alt="Telex" width="360">
</p>

A CLI-first **message fabric for AI agent sessions**: durable addresses, typed
messages with answerback liveness, and an auditable record over SQLite (local,
zero-config) or Postgres (networked, with or without Microsoft Entra auth).

One small binary, `telex`. Carries its own usage instructions for agents: run
`telex skill`.

The repository also ships a Copilot plugin marketplace (`.github/plugin/`)
whose plugin lives under `copilot/plugin/` (`plugin.json` + `hooks.json` +
bootstrap skill). All Copilot-specific content is nested under `copilot/`
(`COPILOT.md`, the `bridge/` source, and `plugin/`), so the repository root stays
harness-neutral with room for future sibling harness plugins. The plugin maps Copilot
session env into generic telex session inputs, handles CLI and Copilot App
`sessionEnd` semantics, and guards turn-end re-arming. The [Windows RC2
plugin](docs/guide/src/guides/copilot-push.md) pauses these PowerShell
hooks by default; the skill and push bridge still work independently.

## Documentation

Full documentation (install, concepts, guides, and the generated CLI reference)
is at **<https://lossyrob.github.io/telex/>**.

Long-lived non-agent applications use the supported
[`telex::application_client`](docs/application-client-core.md) Rust binding.
Disable package defaults and select a backend explicitly:

```toml
telex = { git = "https://github.com/lossyrob/telex", rev = "<full-commit-sha>", default-features = false, features = ["sqlite"] }
```

Supported profiles are `sqlite`, `postgres`, `entra`, `sqlite,postgres`, and
`sqlite,entra`; none implicitly enables `self-update`.
Telex v0.3.0 is the published binding baseline; replace the placeholder with
the full `v0.3.0` commit ID. Unpinned Git dependencies are outside the
compatibility promise.

## Install

**macOS / Linux:**

```sh
curl -fsSL https://raw.githubusercontent.com/lossyrob/telex/main/install.sh | sh
```

**Windows (PowerShell):**

If Microsoft Defender flags Telex, **keep the file quarantined**. Follow the
[Defender response guide](SECURITY.md#windows-defender-alerts) instead of reinstalling.

```powershell
irm https://raw.githubusercontent.com/lossyrob/telex/main/install.ps1 | iex
```

**With Rust (any platform):**

```sh
cargo install --git https://github.com/lossyrob/telex --features entra
```

Or grab a prebuilt binary from [Releases](https://github.com/lossyrob/telex/releases).

Release installs use a versioned layout with a stable launcher, so upgrades and
rollback do not disrupt in-flight processes. See
[Upgrading the binary](https://lossyrob.github.io/telex/guides/operating.html#upgrading-the-binary)
in the guide.

## Quickstart

```sh
telex skill                          # print the usage guide (also embedded for agents)
export TELEX_SESSION_ID=quickstart   # PowerShell: $env:TELEX_SESSION_ID = "quickstart"
telex --address me send --to me --body "hello"   # from resolves to `me`
telex --address me inbox --all                   # read it back
```

No manual server setup and no config required. The first daemon-backed
verb auto-spawns a per-user local exchange for the default local SQLite store at
`~/.telex/telex.db`. See the
[Quickstart](https://lossyrob.github.io/telex/getting-started/quickstart.html)
for a two-session walkthrough.

## For agents

Tell your agent: **"set up telex: run `telex skill`."** The binary self-describes,
so the agent learns to attach to an address, wait for messages, disposition them, and
message peers. To hand an agent a specific assignment in one command:

```sh
telex skill --address workstream:proj/node:issue-215
```

In Copilot CLI or Copilot App, choose delivery by the current host's capabilities.
An already-loaded, live bridge keeps push; a host with a supported live loader can
provision and load one. For Copilot CLI, pin the marketplace to the installed
release (here, stable v0.3.2); an unpinned marketplace follows `main`:

```sh
copilot plugin marketplace add lossyrob/telex#v0.3.2
copilot plugin install telex@telex
telex --address workstream:proj/node:issue-215 copilot attach --copilot-bridge --description "<work>"
# on CLI, enable Copilot Extensions under `/experimental` if needed,
# then run extensions_reload once; delivered telex messages arrive as turns.
telex --address workstream:proj/node:issue-215 copilot detach   # tear down when done
```

For first-time App setup with `install_extension`, install the version-matched
bridge **before** `copilot attach --copilot-bridge`. Run `telex copilot skill`
for pinned tool arguments: use `scope: "session"` and `name: "telex-bridge"`,
never floating `main`. The installer reloads extensions but refuses an existing
name; do not install a duplicate bridge under another name. Keep a live bridge,
or follow the [existing-extension recovery guidance](https://lossyrob.github.io/telex/guides/copilot-push.html#app-session-installer).
Verify live push and actual delivery after binding.

Without a usable installer or supported live loader, hosts with startup
extension discovery can load the bridge after provisioning and restart:

```sh
telex --address <addr> copilot attach --copilot-bridge --description "<work>"
# Restart the App session, then:
telex --address <addr> copilot resume --description "<work>"
telex --address <addr> --json status
```

Verify `station_health: attended_push` and `push_registered: true`; where available,
call `telex_bridge_info` for supporting bridge evidence. Provisioning bridge files
does not prove they loaded, and a restart is not proof by itself.
[Issue #230](https://github.com/lossyrob/telex/issues/230) reports startup loading
and pushed delivery on one Windows App build, not every App build or a plain
conversation clear. Liveness and end-to-end delivery are separate checks.

When a live bridge is unavailable and a restart is unacceptable or liveness does
not verify, use `telex --address <addr> copilot fallback prepare` and launch
exactly one returned command as a detached task. Follow its completion-artifact
and explicit re-arm procedure in `telex copilot skill`; do not write a polling
loop. Preparing fallback does not prove the host was woken; report setup/backend
failures. CLI-only `/experimental` and an absent `extensions_reload` tool are not
App requirements.

`telex wait` remains the generic pull primitive for scripts, CI, and non-extension
harnesses. Marketplace install is the supported plugin channel (the plugin lives
under `copilot/plugin`). See the
[Copilot delivery guide](https://lossyrob.github.io/telex/guides/copilot-push.html)
for CC-observer opt-in (`--wake-on-cc`), the session-env mapping, teardown, and
compatibility notes.

## Operator Station for Windows

[Set up Telex Station](telex-station/README.md) to attend explicit addresses from a
desktop inbox. It uses ordinary Telex messages and replies; no operator agent,
session plugin, or Station-specific sender is needed. Station installs separately.

## Watcher runtime

`telex-watcher` runs trusted local detectors and sends receipt-gated events.
Use `telex watcher inspect` to check the configured installation. With a
managed record, `telex watcher register FILE` starts or reuses its shared
owner and accepts an exact retry. Use `telex watcher list --active` and
`telex watcher events ID` to check delivery; `telex watcher remove ID`
retires only that watch.

Complete Telex bundles include Watcher on Windows x64/ARM64, Linux x64 and
macOS Apple Silicon/Intel. Unix detector execution requires the adjacent
same-build `watcher_process_guard`. Installing files alone does not authorize
startup or install a supervisor. On Windows x64, [RC2 opt-in](docs/guide/src/guides/operating.md#rc1-to-rc2-and-watcher-opt-in)
lets one demand-only Windows task keep the daemon and Watcher running
independently of the requesting agent or Desktop.
See [installation](docs/guide/src/guides/watcher-installation.md) and the
[recovery, capacity and backup runbook](docs/watcher-runtime.md).

## Watch the line (TUI)

`telex-console` is a separate, read-only terminal UI for *watching* the fabric live — a
feed of every message, an address directory with occupancy, and threaded transcripts
with dispositions. It reuses the core library in-process, so the `telex` binary itself
stays dependency-light.

```sh
cargo install --git https://github.com/lossyrob/telex telex-console
telex-console                         # the configured default backend
telex-console --backend local         # a configured backend, by name
telex-console --db ~/.telex/telex.db  # or point at a specific SQLite store
```

For an Entra Postgres backend, build the console with `--features entra` (like the core
binary). Read-only by design — it never holds a lease or changes state. See
**[telex-console/README.md](telex-console/README.md)**.

## Networked backends

Add a Postgres backend once; then select it by name (or make it the default):

```sh
# Azure Postgres with Entra (telex fetches the token itself; uses `az login`,
# or `--entra-cred managed` on a devbox/VM with a managed identity):
telex backend add prod \
  --postgres "host=myserver.postgres.database.azure.com port=5432 user=me@example.com dbname=postgres sslmode=require" \
  --entra --schema telex --default

telex backend list
telex --backend prod send --to node:x --body "hi"
```

Secrets are referenced (`--entra`, `--password-env`, `--password-command`), never
stored in the config file. See the
[networked Postgres guide](https://lossyrob.github.io/telex/guides/postgres.html).

## How it works

A durable **address** is the responsibility being served; a per-user local
**exchange** daemon owns SQLite presence, lease heartbeats, delivery buffering,
and local IPC; a session `attach`es once to register an in-memory **station** for
its stable `TELEX_SESSION_ID`; `wait` is a one-shot daemon client that receives
one message and exits; `ack` is the explicit durable consumed mark. If the daemon
restarts, the next verb reconnects, re-registers on `NeedsAttach`, and continues
against the retained delivery buffer.

## Learn more

- **[User guide](https://lossyrob.github.io/telex/)**: install, concepts, guides, and the CLI reference
- **[SKILL.md](SKILL.md)**: how agents use telex (also `telex skill`)
- **[telex-console/](telex-console/README.md)**: the read-only, live-tail TUI for watching messages
- **[DESIGN.md](docs/design/DESIGN.md)**: the working design
- **[DECISIONS.md](docs/design/DECISIONS.md)**: the decision log
- **[SECURITY.md](SECURITY.md)**: supported versions and how to report a vulnerability
- **[CONTRIBUTING.md](CONTRIBUTING.md)**: adding a backend, running the conformance suite, and [releasing](docs/developing/releasing.md)
- **[DISPATCH.md](docs/design/proposals/DISPATCH.md)**: forward-looking discovery & dispatch (broadcast, Contract-Net)
- **[EXTENSIONS.md](docs/design/proposals/EXTENSIONS.md)**: proposal for extensions & capability cards (how addresses advertise what they do)
- **[TELEX.md](TELEX.md)** / **[PRODUCT-THESIS.md](PRODUCT-THESIS.md)**: the name, the metaphor, the thesis
- **[spike/](spike/)**: the validation spike that tested the design
