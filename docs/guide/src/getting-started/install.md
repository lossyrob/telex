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

**RC5 through RC9 target Windows x64 only.** Without upgrade consent, stay on
your current version and keep portable or demand-only operation unchanged.
Do not select portable RC6 through RC9 to prepare for the
[managed trial](../guides/operating.md#windows-x64-rc-trial): that can
replace the RC5 launcher. The
[RC5 to RC6 round trip](../guides/operating.md#rc5-to-rc6-and-back) covers
that pair only. Read the
[RC7](https://github.com/lossyrob/telex/blob/v0.4.0-rc.7/docs/releases/v0.4.0-rc.7.md),
[RC8](https://github.com/lossyrob/telex/blob/v0.4.0-rc.8/docs/releases/v0.4.0-rc.8.md)
or [RC9 notes](https://github.com/lossyrob/telex/blob/v0.4.0-rc.9/docs/releases/v0.4.0-rc.9.md)
before considering a separate trial. RC5 enrollment cannot stage or switch
to RC9. See the [IPC 1.8 maintenance limits](../guides/operating.md#rc9-offline-maintenance).

For the RC5 to RC6 trial, start on verified RC5 and
follow the [trial procedure](../guides/operating.md#windows-x64-rc-trial)
instead of installing or upgrading first. Already running RC4?
Use the [RC5 offline update and Watcher opt-in](../guides/operating.md#rc4-to-rc5-and-watcher-opt-in).
Upgrade permission is separate: [check Watcher enrollment and verify the anchor](../guides/operating.md#managed-upgrade-and-recovery-gated-windows-preview)
before downtime. Pass `--allow-upgrades` at RC5 enrollment to permit
switching to an eligible signed 0.4 release candidate.
With `TELEX_VERSION` unset,
the command below installs GitHub Latest (stable), not the RC.

```powershell
irm https://raw.githubusercontent.com/lossyrob/telex/main/install.ps1 | iex
```

Check `telex --json version` before attaching. If Windows cannot load the
program, see [missing DLLs](../guides/troubleshooting.md#windows-cannot-load-a-required-dll).
For a Windows trial enrolled with `--allow-upgrades`, use the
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

Prereleases can target a subset. The 0.4.0 RCs have no Windows ARM64, Linux or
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

Do not use the commands below to cross the Windows RC9 IPC boundary.
See [prerelease limits](#opt-into-a-prerelease) first.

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

For the Windows x64 RC5 trial, use the [offline cutover](../guides/operating.md#existing-desktop-conversations)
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

**Do not run the same stable upgrade twice from v0.2.1.** That updater
installs only Telex and omits `application_bootstrap_admission_version`.
Completing the same tag with the v0.3.0-v0.3.2 updater can write an explicit
`0`. A Watcher path in `telex --json version` does not prove that an
`InstalledCurrent` client can attach.

**Stable Windows x64, starting at v0.2.1:** coordinate downtime and back up
first. With both target tags available and not already installed, use the
installed launcher for two **different** tags, checking the selected
version and build after each command. Stop on failure or unexpected changes.

```powershell
telex upgrade --version v0.3.1
# Confirm v0.3.1 is selected. Do not repeat the first command.
telex upgrade --version v0.3.2
```

The second command creates a new complete v0.3.2 installation with explicit
admission `1`. Verify its raw manifest, `version.install.current_watcher`
and an actual client attach. This sequence was checked on Windows x64;
do not infer coverage on other platforms.

**Portable Windows x64 RC5:** if opting directly into the
RC from v0.2.1, use `telex upgrade --version v0.4.0-rc.5` on **both**
launcher invocations. Expect the second to run RC5 and report `bundle_completed`.
The [legacy manifest test](https://github.com/lossyrob/telex/blob/v0.4.0-rc.5/src/install.rs#L1046-L1071)
checks that completion preserves the absent key in a fixture. This is not
proof of two upgrades against the published RC5 ZIP. Verify the raw manifest
and selected bundle; stop on any discrepancy. An unversioned command requests stable Latest.
The portable client can verify the exact executable on demand. This is
**not** a [managed trial](../guides/operating.md#windows-x64-rc-trial)
installation: its strict offline switch requires an explicit `1` on both
sides. Do not use the retained v0.2.1 executable to force a reinstall.

**If the key is already zero or invalid:** stop. `installed-current manifest
is incompatible` can block an ordinary upgrade away from that version.
Do not edit the manifest, skip a drain, or force an overwrite. Preserve
the original installation and stores. With operator approval, verify a
complete signed stable bundle and use its own CLI to install into a new,
empty private root with a **separate** home, config, run directory and
test store. For example, with those isolated settings in a clean shell:

```powershell
& (Join-Path $bundle 'telex.exe') upgrade --from $bundle --version v0.3.2 --root $env:TELEX_INSTALL_ROOT
```

Verify explicit admission `1` and a fresh client attach there before
considering a separately coordinated migration. This is not an in-place
repair, a way to take over an active store, or permission to redirect
existing sessions. If you cannot isolate it, leave the original intact
and request operator recovery.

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

**RC9 on Windows x64:** a new install root alone still shares the daemon
endpoint, home and configuration, and may share the store. A fresh
install needs a clean Windows account without Telex or a fully
[isolated scope](../guides/operating.md#isolated-test-scope) with separate
install, home, run, `config.toml` and a disposable store. Use only the
layout setup there, not the RC5 commands. Keep the session PATH private
and set `$env:TELEX_NO_MODIFY_PATH = '1'` before running the installer.
Neither v0.3.2 nor RC4 (both IPC 1.6) nor earlier releases have an
in-place RC9 path here. Stay on the current version or use a fresh scope.

For an existing root, the only supported IPC 1.7/1.8 trial is an approved
[offline round trip](../guides/operating.md#rc9-offline-maintenance)
from a verified portable 1.7 pair. Do not cross by ordinary upgrade,
rollback or `install.ps1`, even if accepted and even without Watcher.
Stay on the approved pair if enrolled. Return cannot restore supervision.

For other **portable-only** upgrades on a supported target, use
`telex upgrade --version <tag>`.
This selects the release immediately; it neither enrolls nor enables a
service. If the requested target is absent the updater refuses the release
instead of installing another platform's binary. For the RC5 service trial,
[download and verify first](../guides/operating.md#windows-x64-rc-trial);
do not use this shortcut or the fresh-install commands. If you already
selected RC5 this way, use [portable RC recovery](../guides/operating.md#already-selected-a-portable-rc).
If already on portable RC6 through RC9, stay portable. The RC5 recovery steps
do not cover those starting points.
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
