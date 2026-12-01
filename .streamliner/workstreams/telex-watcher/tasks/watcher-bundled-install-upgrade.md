# Bundle Watcher with Telex install and upgrade

- **Workstream:** `telex-watcher`
- **Node:** `watcher-bundled-install-upgrade`
- **Type:** task
- **Status:** planned
- **Attention:** focus
- **Tracker:** [lossyrob/telex#271](https://github.com/lossyrob/telex/issues/271)
- **Depends on:** completed `watcher-runtime-core` and
  `watcher-installation-bootstrap`
- **Owner:** not yet bound; this record does not launch a worker

## Outcome

Ordinary Telex installation and `telex upgrade` deliver matching Telex and
Watcher executables together, including an upgrade from a Telex-only
installation, without manual archive extraction or PATH edits. Archive
inclusion alone is not installation.

Issue #271 defines the implementation and delivery contract. This is a new
product task, not a reopening of completed installation/bootstrap #222 or
runtime-hardening #245. Issue #232 remains the usability gate; its existing
acceptance, closure limitations and evidence are unchanged.

Read the associated [RC4 prerequisite and agent uptake acceptance](
https://github.com/lossyrob/telex/issues/271#issuecomment-7326584816) and
[Watcher design steward decisions S1-S7](
https://github.com/lossyrob/telex/issues/271#issuecomment-7326615725).
These define the additional acceptance and shared-contract constraints;
implementation choices remain with the product owner.

## Scope and compatibility

Assess all five existing release targets: Windows x64, Windows ARM64, Linux
x64, macOS ARM64 and macOS x64. Provide native packaging/install evidence
where support is claimed, and report material platform blockers explicitly
rather than silently narrowing delivery to Windows.

Wherever Unix Watcher ships, bundle and install its matching adjacent
`watcher_process_guard` from the same build. Reject missing, mismatched,
corrupt or partial bundle contents; never report complete bundled
installation when only Telex was installed.

Account for the already-published RC3 updater, not only the new updater.
Exercise a real Windows x64 RC3-to-successor upgrade using the existing
opt-in command in a disposable install root, with no manual extraction or
PATH edits. Verify the old extractor's actual behavior. Document any necessary
one-time bootstrap step or limitation and the subsequent ordinary upgrade
path; a successor archive alone must not be assumed to change an old updater.

Preserve versioned installation, selector admission, daemon switch/drain,
compatibility and rollback contracts. Staging or promotion failure must
preserve the prior usable installation.

Preserve pinned and running Watcher installations, their executable/guard
pair, registry, pending receipts and installation records. File installation
must not implicitly start, stop, replace or take over a runtime; choose a
profile, credential or sender; migrate a registry; overwrite a pinned
executable; or silently invalidate an installation record. Any required
cutover stays explicit and documented.

## Delivery evidence

Use branch executables and disposable absolute configuration, database,
installation and local-app-data roots, never the operator's installation.
Cover fresh install, Telex-only upgrade, already-bundled upgrade, actual
Windows x64 RC3 first-hop behavior, rollback, staged/partial/corrupt bundle
failures, and existing pinned/running Watcher installations. Distinguish
unavailable native execution from a failing test.

Update installation, upgrade and Watcher guidance so a cold reader can find
the installed executables and distinguish file installation from explicit
runtime/bootstrap readiness. Retain the exact-path/hash trust boundaries in
`docs/guide/src/guides/watcher-installation.md`.

The coordinator binds one clean default-base implementation writer through
the standard launch adapter before implementation. Coordinate shared
installer/release surfaces with the existing release owner; do not write
them concurrently. Use the #271 implementation PR and ordinary exact-head
review, CI and design gates, then report the exact merged SHA and supported
platform results to Campaign and Local.

RC4 publication is a separate release-owner action after merged-source and
platform evidence. This task neither changes published RC3 nor grants release
publication, runtime/credential/record cutover, other node completion, debt
clearance or historical acceptance changes.
