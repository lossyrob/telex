# Install

Published Telex bundles install Telex and a matching Watcher, plus the adjacent
process guard on Linux and macOS. Installation copies verified files; it does
not start Watcher or create/change its runtime installation record.

## macOS / Linux

```sh
curl -fsSL https://raw.githubusercontent.com/lossyrob/telex/main/install.sh | sh
```

## Windows (PowerShell)

Prebuilt Windows binaries use the Microsoft Visual C++ runtime. On a clean
image, provision the [current supported v14 Redistributable](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist)
matching the binary architecture (x64 or ARM64). The installer does not
elevate or install system prerequisites. Use the versioned installer for
a new portable root only if it has no service enrollment.

**v0.4.0-rc.1 targets Windows x64 only.** This guide can appear before
publication. Wait for the public release and its ZIP and checksum. For managed testing,
follow the [trial procedure](../guides/operating.md#windows-x64-rc-trial)
instead of installing or upgrading first. With `TELEX_VERSION` unset,
the command below installs GitHub Latest (stable), not the RC.

```powershell
irm https://raw.githubusercontent.com/lossyrob/telex/main/install.ps1 | iex
```

Check `telex --json version` before attaching. If Windows cannot load the
program, see [missing DLLs](../guides/troubleshooting.md#windows-cannot-load-a-required-dll).
For an enrolled validation installation, use the
[managed upgrade procedure](../guides/operating.md#managed-upgrade-and-recovery-gated-windows-preview)
instead. Reinstalling an old binary can bypass newer ownership checks.

## With Rust (any platform)

```sh
cargo install --git https://github.com/lossyrob/telex --features entra
```

The `entra` feature adds Azure Entra authentication for Postgres backends; the
published release binaries include it. Omit the feature if you do not need it.
`cargo install` builds only the requested package, not the release bundle. For
source-built Watcher and its Unix guard, follow the
[Watcher installation guide](../guides/watcher-installation.md).

Prebuilt binaries are also attached to each
[GitHub release](https://github.com/lossyrob/telex/releases).

## Supported platforms

Stable release binaries are published for Windows (x86_64 and ARM64), Linux
(x86_64), and macOS (Apple Silicon and Intel). On other platforms — including ARM
Linux (Raspberry Pi, Graviton, ARM WSL) — install from source with `cargo install`
(the install script points ARM-Linux users there automatically).

Prereleases can target a subset. RC1 has no Windows ARM64, Linux or
macOS bundle. Stay on the existing stable release on those platforms.
Do not substitute the Windows x64 ZIP or a source build for a missing asset.

## Verify

For an installation that must not change the Windows user PATH, set
`$env:TELEX_NO_MODIFY_PATH = '1'` before running `install.ps1`. The default still
adds the install's `bin` directory to user PATH when absent.

Both installers accept the same trusted mirror overrides as `telex upgrade`:
`TELEX_UPGRADE_API_BASE` (default `https://api.github.com`) and
`TELEX_UPGRADE_DOWNLOAD_BASE` (default `https://github.com`). These are intended
for controlled release validation or an explicitly trusted mirror, not a new
authentication boundary. Do not send a real `GITHUB_TOKEN` to a fixture or
untrusted endpoint. An isolated install root alone does not isolate the daemon,
configuration, or database.

```sh
telex --version
```

## Updating

Once telex is installed, update in place to the latest compatible public release:

```sh
telex upgrade
```

This discovers the latest GitHub release, downloads this platform's asset, verifies its
SHA-256 checksum, and installs the complete same-build bundle through the
versioned layout (keeping the previous version for `telex rollback`). Pin an
explicit release with `telex upgrade --version vX.Y.Z`. A local
`telex upgrade --from <binary>` remains Telex-only; pass an extracted complete
bundle directory to install its companions. See
[Operating telex](../guides/operating.md) for details, including the fail-closed behavior and
`GITHUB_TOKEN` for higher API rate limits.

Retaining a previous executable does not guarantee a safe downgrade. In
particular, schema-3 migration is not reversed by rollback: v0.1.2 supports only
schema 2 and refuses schema-3 stores. Back up before upgrading and reattach
wanted addresses after ordered daemon replacement.

### Upgrade from v0.3.0 or v0.3.1

For the Windows x64 RC1 daemon trial, use the [offline cutover](../guides/operating.md#existing-desktop-conversations)
instead of the ordinary portable upgrade below.

Coordinate the daemon drain with other sessions. Once the target release is
published, run `telex upgrade --version <tag>` once through the installed
launcher. Check `telex --json version` for the new `current_tag`, build ID
and `current_watcher`. A running Watcher stays pinned until
[explicit cutover](../guides/watcher-installation.md).

Match the [CLI plugin](#copilot-cli-plugin) to the release. In a **new App
session**, use the [session installer](../guides/copilot-push.md#app-session-installer)
before attaching. For an **existing authorized push binding**, the CLI upgrade
alone leaves the old bridge on disk. In the original session, verify ownership,
then use `copilot resume` with the original backend, address and options and
load the updated files with a supported reload or session restart. Follow the
[bridge refresh procedure](../guides/copilot-push.md#refresh-an-existing-session-bridge)
before testing cold resume. Do not detach or reclaim a binding to upgrade.

On Windows, the old `copilot watch-bridge` task does not survive the drain.
[Verify push and re-arm once](../guides/copilot-push.md#a-new-bridge-pid-without-an-app-restart)
if still authorized and wanted. An unlimited watch started with v0.3.1 or
later can follow an authenticated bridge replacement on the same daemon and
lease epoch. A v0.3.0 watch cannot.

### Upgrade from v0.2.1

**PostgreSQL with runtime-only roles:** v0.3.0 raises the PostgreSQL setup
revision. Have the schema owner run the new version's `telex init --backend <name>`
before upgrading or installing on hosts that use runtime-only roles;
until then, commands that open that store fail. See the
[v0.3.0 PostgreSQL warning](https://github.com/lossyrob/telex/blob/main/docs/releases/v0.3.0.md).

**Run `telex upgrade` twice for stable.** For a published Windows x64
portable RC1 upgrade, use `telex upgrade --version v0.4.0-rc.1` on
**both** invocations; an unversioned second command requests stable Latest.
This is not the managed trial cutover. The v0.2.1 updater installs only the new
Telex executable on the first invocation. The second invocation through the
ordinary installed launcher runs the new version, verifies the matching archive again
and completes its Watcher bundle: it prints `completed bundle <tag>`, or reports
the status `bundle_completed` with `telex --json upgrade`. Then confirm that
`telex --json version` reports `version.install.current_watcher`. Do not run
the retained v0.2.1 executable directly with `--force`; it reinstalls the
Telex-only version. Upgrading from published RC3 also takes two invocations;
later RCs complete the bundle in one.

Pin the CLI plugin marketplace to the installed release, for example
`copilot plugin marketplace add lossyrob/telex#<tag>`, followed by
`copilot plugin install telex@telex`. See the
[v0.3.0 notes](https://github.com/lossyrob/telex/blob/main/docs/releases/v0.3.0.md)
for migration notes, platform limits and rollback cautions. For Copilot App,
use the [session installer](../guides/copilot-push.md#app-session-installer)
for a new session or [refresh an existing bridge](../guides/copilot-push.md#refresh-an-existing-session-bridge).
The CLI plugin command is not an App loader.

### Opt into a prerelease

The default installers and `telex upgrade` select GitHub's latest stable release.
They do not opt you into a prerelease. The following commands require that
prerelease's published release assets; preparation/build-only artifacts are not
installable through this public release path. Replace `<tag>` with the
prerelease tag and read its notes under `docs/releases/<tag>.md` first.

For a **portable-only** installation on a supported target, use
`telex upgrade --version <tag>` (for example, `v0.4.0-rc.1` on Windows x64
once published).
This selects the release immediately; it neither enrolls nor enables a
service. If the requested target is absent the updater refuses the release
instead of installing another platform's binary. For the RC1 daemon trial,
[download and verify first](../guides/operating.md#windows-x64-rc-trial);
do not use this shortcut or the fresh-install commands. If you already
selected RC1 this way, use [portable RC recovery](../guides/operating.md#already-selected-a-portable-rc).
For a fresh portable install, pin both the installer source and the
requested version:

```sh
curl -fsSL https://raw.githubusercontent.com/lossyrob/telex/<tag>/install.sh |
  TELEX_VERSION=<tag> sh
```

```powershell
$previousTelexVersion = $env:TELEX_VERSION
try {
    $env:TELEX_VERSION = '<tag>'
    irm https://raw.githubusercontent.com/lossyrob/telex/<tag>/install.ps1 | iex
} finally {
    $env:TELEX_VERSION = $previousTelexVersion
}
```

Pin the CLI plugin marketplace to the same tag with
`copilot plugin marketplace add lossyrob/telex#<tag>`.

## Initialize (optional)

Telex creates its local store and schema on first use, so no init step is
required for the default SQLite store. To pre-create and validate a backend
(useful for Postgres, to surface connection or permission errors early):

```sh
telex init --backend <name>
```

## Shell notes

Examples in this guide use POSIX shell syntax. On Windows PowerShell, set
environment variables with `$env:` instead of `export`, for example
`$env:TELEX_SESSION_ID = "quickstart"`. The binary is `telex.exe`, invoked as
`telex`.

## Watcher runtime

Watcher remains a separate application and process. All five release targets
install its verified executable under `versions/<tag>/watcher/`; Unix bundles
also install `watcher_process_guard` in that same directory. Read
`version.install.current_watcher` from `telex --json version` for the exact path.
It is `null` for a legacy Telex-only version or interrupted, unpublished
completion; a `watcher` directory alone does not establish a complete bundle.
If a selected member is missing or damaged, it is also `null` and
`version.install.bundle_verification_error` explains the failure. Version/status
and recovery remain available; bootstrap and selection of the damaged bundle
still refuse.
Probes and discovery never complete an installation implicitly. The
[Watcher installation and launch guide](../guides/watcher-installation.md)
provides its Windows/Linux/macOS bootstrap, default discovery record,
backend/authentication prerequisites, shutdown and rollback. Session-group stall
monitoring starts from that verified record. Both Telex and Watcher need the
`entra` feature when the existing backend profile uses Entra.
Source-built Linux and macOS Watcher deployments also require the same-build
`watcher_process_guard` executable beside Watcher. Installing files does not
establish backend readiness, preserve a running installation record across a
selector change, or prove that an already-open or fresh agent discovered them.

## Copilot CLI plugin

The unpinned marketplace tracks `main`, including prerelease plugin versions
on every platform. To stay on stable, pin the tag matching your installed CLI,
for example `v0.3.2`:

```sh
copilot plugin marketplace add lossyrob/telex#v0.3.2
copilot plugin install telex@telex
```

Release install scripts print a tag-pinned marketplace command
(`copilot plugin marketplace add lossyrob/telex#vX.Y.Z`) so the plugin and the
installed binary stay on the same release. See the
[Copilot CLI push delivery](../guides/copilot-push.md) guide.
