# Releasing telex

Maintainer runbook for cutting a public GitHub release. This documents the
*process*; the authoritative *mechanics* live in code and are linked below so this
page cannot silently drift from them:

- Release automation: [`.github/workflows/release.yml`](../../.github/workflows/release.yml)
- Installers: [`install.sh`](../../install.sh), [`install.ps1`](../../install.ps1)
- Machine-checked contract: [`tests/release_contract.rs`](../../tests/release_contract.rs)
  (runs in `cargo test`)

## How a release is produced

Pushing a `v*` tag triggers `release.yml`. Except for the
[0.4.0 Windows x64 RCs](#windows-x64-release-candidates), every tag follows the full matrix:

1. Checks that the commit is on `main` and the tag matches `Cargo.toml`.
2. Builds batteries-included Telex and Watcher (`entra`) for every target in
   the build matrix, plus the same-source process guard on Unix.
3. Requires both [signing approvals](release-signing.md). Dedicated jobs sign
   Windows and Mac executables. Native runners check the signed hashes before
   running those executables and building manifests.
4. Packages each complete bundle as `telex-<tag>-<target>.{zip,tar.gz}` with
   `LICENSE`, exact-name/hash/build `bundle.json`, and a sibling `<asset>.sha256`
   checksum. `tests/release_bundle.py` probes the actual executables' build IDs.
5. After all native and PostgreSQL proofs pass, GitHub attests all five final
   archives. The `publish` job checks the five archives and their five checksum
   files against the inventory from the attestation job.
6. Before upload, `tests/release_notes.py` hashes both executables in each
   final Windows ZIP. It checks the post-signing `bundle.json`, source commit,
   sidecar and native receipts, including the install proof that checked the
   signing hashes. The release body lists the target, build ID and executable
   hashes after the curated `docs/releases/<tag>.md` notes, which every tag
   requires, and before GitHub's generated notes.
   This adds no assets.
7. For prereleases, the job verifies the draft body against the regenerated
   notes, downloads the uploaded bytes through the authenticated asset API
   and checks them against the native archive, payload and source receipts
   before publishing. Stable releases keep the direct upload policy.

The build matrix (the supported targets), the archive grammar, and the checksum
format are defined in `release.yml` and asserted by `tests/release_contract.rs` —
consult those rather than a copy here.

### Windows x64 release candidates

The [limited policy](../../.github/scripts/release_policy.py) matches only
`v0.4.0-rc.N`, where `N` is a positive decimal integer without leading zeros
or any suffix. Stable `v0.4.0`, other series and tags with build metadata
keep the full matrix. A dispatch can qualify Mac builds on demand; it cannot
publish them or change the tag's targets.

For RC3 and later matching tags, use the same release jobs as RC2:

1. Confirm the reviewed `main` SHA, matching [versions](#tag-and-version-convention),
   curated notes, required qualification evidence, no existing tag or release,
   and stable Latest. Obtain a separate publication decision for that SHA.
   Use the checklist for the exact tag: [RC9](#windows-x64-rc9), [RC8](#windows-x64-rc8),
   [RC7](#windows-x64-rc7), [RC6](#windows-x64-rc6),
   [RC5](#windows-x64-rc5), [RC4](#windows-x64-rc4) or [RC3](#windows-x64-rc3).
   No evidence exception carries over.
2. Require `windows-signing` approval, timestamped CLI and Watcher signatures
   and all native Windows x64 proofs. Require Linux x64 native and PostgreSQL
   proofs in the same run and attempt. Keep the Linux archive as evidence
   only. The tag run does not build Windows ARM64 or Mac.
3. Require attestation for `telex-<tag>-x86_64-pc-windows-msvc.zip` and
   draft verification of exactly that ZIP and its `.sha256` sidecar.
   [Check the published pair](release-signing.md#verify-the-published-windows-rc)
   against `draft-verification-<tag>` and confirm prerelease status and
   unchanged Latest. Follow the [failed tag procedure](#failed-rc1-tag-run)
   on error. Selecting an RC and enabling experimental services remain
   separate opt-ins.

### Windows x64 RC9

For **`v0.4.0-rc.9` only**, use these gates instead of the full
[pre-cut checklist](#pre-cut-checklist). No extra CI or Release dispatch,
Mac jobs or signing rehearsal. Keep the following evidence separate.

1. **Source and routine CI.** Review the full delta from the RC8 source tag
   (`259f1004fbf399339a76c5cb72e1476f8b4a38a5`) through
   [#396](https://github.com/lossyrob/telex/pull/396) and
   [#397](https://github.com/lossyrob/telex/pull/397), the preparation PR
   and the exact merged `main` SHA. Reconcile any intervening changes,
   failures and [notes](../releases/v0.4.0-rc.9.md). The tag is not
   evidence of a public RC8 bundle. Require independent review and green
   routine Windows CI on the PR and final SHA, including Watcher archive
   and required InstalledCurrent PostgreSQL coverage. Confirm on final source:
   - Run both Windows `installation` tests matching `rc_offline_switch_`
     and the CLI unit test `recheck_rejects_new_work_even_at_the_admitted_revision`.
     Require refusal for removed-watch pending sends and in-flight attempts
     in both directions, before a marker or selector change. Check the
     locked recheck, unchanged previous selection, record and registry on
     refusal, and quiet repinning and return without launch. These fixtures
     use the same build under different tags, not two signed releases.
   - Run `send_only_health_`, `send_only_proof_` and
     `sqlite_watcher_send_only_readiness_requires_every_live_lease`.
     Verify 1.7 leaves the sender group unready (`unsupported-capability`,
     no detector launches), authenticated exact-group proof without
     unrelated counts, loss and recovery.
     Check the `TELEX_PG_REQUIRE=1` Watcher matrix for actual PostgreSQL
     execution, not a skip. A shared connection can still delay readiness.
2. **Unsigned pre-tag checks.** Check [coupled versions](#tag-and-version-convention)
   and both locks. Compare Windows x64 `--release --locked` source builds
   of RC5 (`654399fa1e8df647b0ef899f32b21081ef2f6b55`), RC8 and final RC9
   using CLI `--features entra` and Watcher `--no-default-features
   --features sqlite,postgres,entra`. Record build IDs, `--json version`
   and Watcher `--json handoff-info`. Against the
   [RC5 contract](../guide/src/guides/operating.md#rc5-to-rc6-and-back),
   require IPC **1.7 to 1.8**, identical ordered required capabilities,
   station-intent schema 1, bridge 2 and minimum plugin `0.1.0`.
   `check_send_only_members_v1` is optional at handshake but required by
   RC9 Watcher. Retain the RC8 fixture and historical binary pins.
   - **Managed refusal:** exercise RC5's staging contract in isolation
     with RC9 metadata. `compatible_release` must reject the IPC minor
     before recording approval. Include a matching 1.7 control and reject
     capability reordering. A download or trust failure is not an IPC refusal.
   - **Offline round trip:** reuse those actual RC8 and final RC9 builds
     in one isolated portable scope with a stopped bundle-following Watcher
     record. Capture RC8's actual `--no-switch` output and check the
     [staging notice](../guide/src/guides/operating.md#rc9-offline-maintenance),
     unchanged selection and record pins, and RC9 launcher hash before
     entry. Run the versioned RC9 CLI both ways, as target then source.
     On each leg require pending-send refusal without a marker or changes
     to the selector, previous tag, record or registry. With a quiet fixture
     verify RC8 to RC9 and back, matching pins on the original registry
     without launching either role. Record both build IDs and hashes. This
     unsigned source proof is neither signed staging nor field continuity.
3. **Signed release.** Follow the [Windows RC gates](#windows-x64-release-candidates)
   for a separate exact-SHA tag decision and protected `windows-signing`
   approval. Require both timestamped signatures, expected profile EKU,
   post-signing hashes and [native proofs](#immutable-candidate-proof) on
   that SHA, run and attempt: Windows x64 install, upgrade, file observer,
   inherited-profile bridge and Watcher archive, plus Linux x64 install,
   upgrade and PostgreSQL proof against that Linux archive (evidence only).
   Attest only `telex-v0.4.0-rc.9-x86_64-pc-windows-msvc.zip`. Verify the
   draft body, receipts, IDs and downloaded bytes for exactly that ZIP and
   sidecar, then [verify the public pair](release-signing.md#verify-the-published-windows-rc)
   against `draft-verification-v0.4.0-rc.9`. Require prerelease status and
   unchanged Latest `v0.3.2`. Do not reuse RC8 approvals or evidence.
4. **Later isolated field proof only with separate authorization.** With
   verified public bundles, confirm RC5-anchored managed staging refuses
   RC9 even with `--no-switch`, leaving selection, launcher, registration
   and running pair intact. Do not attempt live handoff. Separately verify
   [offline entry and return](../guide/src/guides/operating.md#rc9-offline-maintenance)
   with a verified 1.7 pair, using the versioned RC9 CLI on both legs.
   Record guard and delivery evidence on return as well as entry. No
   supported 1.8 anchor or signed continuity follows from publication.

### Windows x64 RC8

For **`v0.4.0-rc.8` only**, use these gates instead of the full
[pre-cut checklist](#pre-cut-checklist). This is a Windows x64 runtime
update. Do not dispatch full CI, extra Mac jobs or a signing rehearsal.

1. **Review the net change** from published RC7
   (`bb281e17f8ef5092fa813f692fc51cffda3a6805`) to the preparation PR and
   again to the exact merged `main` SHA. Reconcile every intervening commit,
   failure and [release note](../releases/v0.4.0-rc.8.md). Require independent
   review and green routine Windows CI, including Watcher archive and live
   InstalledCurrent PostgreSQL coverage, on the PR and merged `main`.
   Confirm these results on the final SHA:
   - The owner yields after dispatching global `Command::Health` (status
     or health without a watch ID). Require
     `global_health_receiver_can_run_before_the_owner_drains_ready_work`:
     the receiver can observe the reply while the next queued request is
     pending. This is not a latency bound or evidence of notification
     delivery. Check that per-watch requests and `inspect` are unchanged.
   - Verify `detect-failures --help` on the release Watcher. This opt-in
     v2 detector samples one source via `WatchHealth`, **not** the global
     path. Neither change fixes launch suppression when the shared sender
     is unready. Run the `failure_detector` binary tests and the Windows
     `stall_gate` cases `scheduled_failure_detector_alerts_once_then_recovers_on_idle`
     and `failure_detector_refuses_self_and_bounds_unanswered_health`.
     Require one alert when the sampled failure count reaches at least
     three, quiet repeats across an observer update, and one recovery
     after a new idle commit. Check receipt and separate inbox, no private output, self
     refusal, missing or unanswered health, blocked versus paused sources
     and removal. No automatic enrollment or independent owner monitoring.
     Check the [detector inventory](../guide/src/guides/watcher-installation.md#maintain-versioned-detector-commands)
     before rollback or cleanup: record changes do not rewrite commands,
     and RC7 lacks the detector.
   - Exercise row and byte thresholds and recovery. Global status and
     health must report `result.value.retention.warning` at either limit
     without adding a blocking diagnostic or degrading `inspect`. Verify
     `maintenance-deferred` and incomplete startup reconciliation still
     block readiness.
   - Require hosted `TELEX_PG_REQUIRE=1` passes for
     `postgres_on_deliver_wake_on_cc_pushes_live_cc_without_replay`,
     `postgres_on_deliver_failed_cc_retry_survives_later_accepted_cc`,
     `postgres_disposition_and_unrelated_ack_share_lock_order` and
     `postgres_repairs_missing_deliveries_in_message_order`. Check both
     contention cases, no duplicate ACK for consumed deliveries and
     ordered primary and CC repair. Only the `postgres_cc_retry_handler`
     child is intentionally ignored in the CC trio. Investigate any
     missing first-CC marker; it does not diagnose a runtime fault.
2. **Compare the pinned contracts.** Check [versions](#tag-and-version-convention),
   both locks, the independent skill-only plugin and the RC7 fixture:
   station-intent schema 1, IPC 1.7, bridge 2, minimum plugin `0.1.0`.
   Compare Windows x64 `--release --locked` builds of the final SHA,
   RC7 and RC5 (`654399fa1e8df647b0ef899f32b21081ef2f6b55`). Use CLI
   `--features entra` and Watcher `--no-default-features --features
   sqlite,postgres,entra`, without `history-search`. Record build IDs and
   compare `--json version` and `--json handoff-info` against the
   [full managed contract](../guide/src/guides/operating.md#rc5-to-rc6-and-back).
   Require RC5's managed source probe and `compatible_release` to accept
   RC8 and reject IPC minor and capability order drift. Stop on mismatch.
   These checks do not verify signed bytes or live continuity.
3. **Authorize one tag run.** Reconfirm reviewed `main`, matching package
   and tag, no existing tag, draft or release, and Latest `v0.3.2`. Require
   a separate tag decision for that exact SHA. Before protected
   `windows-signing` approval, the maintainer checks repository, workflow,
   ref, SHA and run. Require timestamped trusted signatures with the
   approved profile EKU and post-signing hashes for both executables.
   Require [native proofs](#immutable-candidate-proof) on the **same SHA,
   run and attempt**: Windows x64 install, upgrade, file observer,
   inherited-profile bridge and Watcher archive; Linux x64 install and
   upgrade and the separate PostgreSQL proof against that Linux archive.
   Linux is evidence only. No Mac or Windows ARM64 build.
4. **Bind draft and public bytes.** Attest
   `telex-v0.4.0-rc.8-x86_64-pc-windows-msvc.zip` on GitHub. Permit only
   that ZIP and its `.sha256` sidecar. Before finalization verify draft
   notes, executable hashes, source, run, attempt, native receipts and
   downloaded asset bytes. Recheck the draft ID, asset IDs, body and Latest.
   [Verify the public pair](release-signing.md#verify-the-published-windows-rc)
   against `draft-verification-v0.4.0-rc.8`, including tag-bound attestation,
   manifest, both signatures, prerelease status and unchanged Latest.
   On failure [stop and retain evidence](#failed-rc1-tag-run).

Neither merge nor publication authorizes a trial. Keep the RC5 service
entry and launcher pinned. Require separate approvals and the
[RC8 trial precautions](../releases/v0.4.0-rc.8.md) for both legs, including
whole-registry row and byte headroom. No live switch to stable or 0.5.

### Windows x64 RC7

For **`v0.4.0-rc.7` only**, use these gates instead of the full
[pre-cut checklist](#pre-cut-checklist). This is a Windows x64 runtime
update, not a version-only successor. Do not dispatch full CI or a signing
rehearsal. Neither merge nor publication authorizes a live trial.

1. **Review the entire delta.** Compare published RC6
   (`c063af1bfb06cfb2dbd0dc923a6ba526f4d2b333`) to the preparation PR and
   again to the exact merged `main` SHA. Review these changes together:
   - Watcher scheduler ticks reuse only unchanged non-runtime retention
     totals. Check invalidation on local and external writes, rollback,
     compaction and reopen, single-snapshot reads, live runtime bytes and
     fresh request and heartbeat accounting.
   - Verify both row and byte thresholds on the final SHA. In runtime
     `telex --json watcher health` and `telex --json watcher status`
     without a watch ID, `result.value.retention.warning` must turn true
     at either limit and clear on recovery. The advisory alone must not
     enter current `diagnostics` or degrade `inspect`. Check that older
     records remain readable and that `maintenance-deferred` or incomplete
     restart reconciliation still prevents readiness.
   - PostgreSQL locks a pending delivery before the clock and advances the
     clock before the state version. Repairs insert missing rows in message
     ID order. Check both ACK/disposition contention cases, no second ACK
     for consumed deliveries and ordered primary and CC repair. Keep the
     mixed-writer warning in the [notes](../releases/v0.4.0-rc.7.md):
     replacing the CLI does not update embedded writers such as Operator
     Station. An isolated PostgreSQL 17.12 test reproduced `40P01` with a
     `3a8c19f5` send and an RC5 ACK, but passed with both writers on
     `3a8c19f5`. This does not diagnose a field incident or settle an
     uncertain send.
   - Ordinary SQLite and PostgreSQL observer summaries share refactored
     SQL and row mapping. Check unchanged recipient, projection and latest
     disposition semantics. Thread lookup, checkpoints, change evidence
     and replay remain experimental: **no `history-search`** in either
     release build. The shared Darwin registry lock is macOS-only.
     Timing fixtures, PostgreSQL password and socket fixtures, plugin
     discovery, example, test, CI and contributor changes add no targets.

   Reconcile every intervening change, open failure and note against that
   final SHA. Require independent review and green routine Windows CI on
   both the PR and merged `main`, including Watcher archive coverage and
   the live InstalledCurrent PostgreSQL job. Confirm the lock-order and
   delivery-repair tests passed. The Windows CC fixture now uses a native
   child and read-only `TestDaemon` observations, not a delivery change.
   On the final SHA require hosted passes with `TELEX_PG_REQUIRE=1` for
   `postgres_on_deliver_wake_on_cc_pushes_live_cc_without_replay` and
   `postgres_on_deliver_failed_cc_retry_survives_later_accepted_cc`.
   Only the `postgres_cc_retry_handler` child is intentionally ignored
   in this trio. Retain and investigate any first-CC marker timeout:
   a missing marker alone does not identify a runtime fault. These jobs
   do not qualify release bytes.
2. **Check the pinned contract before tagging.** Verify [coupled
   versions](#tag-and-version-convention), both locks, the independent
   skill-only plugin and the previous-release fixture against RC6:
   station-intent schema 1, IPC 1.7, bridge 2, minimum plugin `0.1.0`.
   Compare local Windows x64 `--release --locked` binaries from that SHA,
   RC6 and RC5 (`654399fa1e8df647b0ef899f32b21081ef2f6b55`), using the
   workflow's CLI `--features entra` and Watcher `--no-default-features
   --features sqlite,postgres,entra`. Record each build ID and check the
   [full managed contract](../guide/src/guides/operating.md#rc5-to-rc6-and-back)
   with `--json version` and `--json handoff-info`. Run RC5's own managed
   source probe and `compatible_release` against RC7, including negative
   controls for IPC minor and capability order. Stop on drift. Metadata
   acceptance is not provenance, signed staging or live handoff evidence.
3. **Authorize one tag run.** Reconfirm the reviewed `main` SHA, tag and
   package agreement, no existing tag, draft or release, and Latest
   `v0.3.2`. Require a separate explicit tag decision for that SHA. Check
   the repository, workflow, ref, SHA and run before protected
   `windows-signing` approval. Require timestamped, trusted signatures
   with the approved profile EKU on both programs and post-signing hashes.
   Require the [native proofs](#immutable-candidate-proof) for the **same
   SHA, run and attempt**: Windows x64 install and upgrade, file observer,
   inherited-profile bridge and Watcher archive; Linux x64 install and
   upgrade and the separate PostgreSQL proof against that Linux archive.
   Linux is evidence only. No Mac or Windows ARM64 build.
4. **Bind draft and public bytes.** Require GitHub attestation for
   `telex-v0.4.0-rc.7-x86_64-pc-windows-msvc.zip`. Permit exactly that ZIP
   and its `.sha256` sidecar. Before finalization require verified draft
   notes, executable hashes, source, run, attempt, native receipts and
   downloaded asset bytes. Recheck the same draft ID, asset IDs, body and
   Latest. [Verify the public pair](release-signing.md#verify-the-published-windows-rc)
   against `draft-verification-v0.4.0-rc.7`, including tag-bound attestation,
   manifest, both signatures, prerelease status and unchanged Latest. On
   failure [stop and retain evidence](#failed-rc1-tag-run).

Only a separately approved, isolated signed round trip can establish field
continuity. Keep the original RC5 service entry and launcher pinned; check
both releases' trust, per-version approvals, original guards on the first
admitted child, idle push and ACK, Watcher receipts and PostgreSQL delivery
in each direction. For an enrolled Watcher check the whole registry, not
an individual watch. Require `retention.warning: false` and headroom in
both `rows` and `bytes` before **each** leg, including return to RC5 or RC6.
Those owners can block departure or fail readiness on return at either
threshold. Defer rather than force. Do not infer eligibility for stable
or 0.5 from RC7.

### Windows x64 RC6

For **`v0.4.0-rc.6` only**, use this experimental Windows x64 checklist
instead of the full [pre-cut checklist](#pre-cut-checklist). The goal is a
signed successor for RC5. Do not dispatch full CI or a separate rehearsal.
This does not qualify stable, authorize a pilot or prove a live switch.

1. Review the preparation PR against published RC5
   (`654399fa1e8df647b0ef899f32b21081ef2f6b55`). At the preparation base
   `8ba8ad27aca3a3cbcd4bd6e73a06248902a11fef`, only history-search CI,
   tests and contributor guidance changed since RC5. Recheck intervening
   changes and the [notes](../releases/v0.4.0-rc.6.md) if `main` moves.
   Verify [coupled versions](#tag-and-version-convention), both locks and
   the independent skill-only plugin. Freeze RC5's four axes unchanged:
   station-intent schema 1, IPC 1.7, bridge protocol 2 and minimum plugin
   `0.1.0`. Require normal Windows CI on the PR and final merged `main` SHA.
   **Before tagging**, compare the reviewed source and local Windows x64
   release-mode builds with `entra` against RC5. Check the full
   [managed contract](../guide/src/guides/operating.md#rc5-to-rc6-and-back),
   including RC5's verifier accepting RC6 CLI metadata and matching Watcher
   capabilities. The fixture alone cannot prove this. Stop on any mismatch.
2. Confirm that reviewed SHA, no existing tag or release (including drafts)
   and stable Latest `v0.3.2`. Obtain a separate publication decision for
   that SHA. Use one real tag run with protected `windows-signing` approval
   and timestamped CLI and Watcher signatures. Require native Windows x64
   install, upgrade, bridge and Watcher proofs and native Linux x64 and
   PostgreSQL proofs for the **same SHA, run and attempt**. Linux is
   evidence only. No Mac or Windows ARM64 jobs.
3. Require attestation of `telex-v0.4.0-rc.6-x86_64-pc-windows-msvc.zip`.
   Before finalization verify the draft notes, source, run, attempt, proof
   receipts and uploaded bytes for exactly that ZIP and its `.sha256` sidecar.
   [Verify both public downloads](release-signing.md#verify-the-published-windows-rc)
   against `draft-verification-v0.4.0-rc.6`, prerelease status and unchanged
   Latest. On failure [stop and retain evidence](#failed-rc1-tag-run).

**After publication**, verify the signed public bundles separately from
the source comparison. Only with operator approval, start in the isolated
RC5 scope. [Stage RC6 with `--no-switch` and verify it](../guide/src/guides/operating.md#rc5-to-rc6-and-back)
before any live switch. Record both legs before a separate Desktop pilot.
Release proofs and timeout recovery with identical debug binaries do not
establish continuity between signed builds.

### Windows x64 RC5

For **`v0.4.0-rc.5` only**, use this experimental Windows x64 prerelease
plan instead of the full [pre-cut checklist](#pre-cut-checklist). It
qualifies the signed bootstrap, not stable, a Mac RC, service activation
or a live switch to RC6. Do not dispatch full CI or a separate rehearsal.

1. Review the preparation PR on merged `main` including the guarded
   handoff and attested enrollment changes. Check the package, both locks,
   primary plugin, marketplace, bootstrap, proof default and [notes](../releases/v0.4.0-rc.5.md).
   Keep the skill-only plugin independent. Compare against RC4: daemon IPC
   moves from 1.6 to 1.7; station-intent schema 1, bridge protocol 2 and
   minimum plugin `0.1.0` stay fixed. Require normal Windows CI on the PR
   and final merged `main` SHA. Review focused evidence for consent, anchor
   verification, guard and Watcher refusals, offline selection and recovery.
2. Confirm that exact reviewed SHA, no existing tag or release (including
   drafts) and stable Latest `v0.3.2`. Obtain a separate publication
   decision for that SHA. Use one real tag run with protected
   `windows-signing` approval, timestamped CLI and Watcher signatures and
   native Windows x64 install, upgrade, bridge and Watcher proofs. Require
   native Linux x64 and PostgreSQL proofs for the **same SHA, run and
   attempt** as evidence only. No Mac or Windows ARM64 jobs.
3. Require attestation of `telex-v0.4.0-rc.5-x86_64-pc-windows-msvc.zip`.
   Verify draft notes, source, run, attempt, proof receipts and uploaded
   bytes for exactly that ZIP and its `.sha256` sidecar before finalization.
   [Verify public downloads](release-signing.md#verify-the-published-windows-rc)
   against `draft-verification-v0.4.0-rc.5`, prerelease status and unchanged
   Latest. On failure [stop and retain evidence](#failed-rc1-tag-run).

After publication, separately authorize and record the signed RC4-to-RC5
offline cutover, anchor verification in the real profile, enrollment and
backout. A live round trip requires a **separate**, compatible signed RC6:
check the [exact compatibility axes and guard conditions](../guide/src/guides/operating.md#managed-upgrade-and-recovery-gated-windows-preview),
registered task, first launch, Desktop guard continuity, idle push and ACK,
Watcher receipts and PostgreSQL delivery in both directions. Do not infer
field results from release proofs or treat this checklist as RC6 approval.

### Windows x64 RC4

For **`v0.4.0-rc.4` only**, use this experimental Windows x64 plan instead
of the full [pre-cut checklist](#pre-cut-checklist). This is a separate
decision for RC4, not stable qualification or permission to activate services.

1. Review the preparation PR against `ba63561e48711e5baa3f711bbe4caf38d035dcc0`
   (Watcher retention and responsiveness, daemon heartbeat isolation). Check
   both locks, CLI, primary plugin and marketplace, independent skill-only
   version, proof default, unchanged compatibility axes and curated notes.
   Require normal Windows CI on the candidate and again on the final merged
   `main` SHA. Record focused disposable Windows evidence for the hardening
   changes, trial consent, offline switch and backout with the original
   stopped Watcher registry. Signed RC3-to-RC4 field maintenance is a
   post-publication trial. Do not dispatch full CI or a separate rehearsal.
2. Confirm the exact reviewed `main` SHA, no existing tag or release (including
   drafts) and stable Latest `v0.3.2`. Obtain a separate publication decision
   for that SHA. Require one real tag run with protected `windows-signing`
   approval, timestamped CLI and Watcher signatures and native Windows x64
   install, upgrade, bridge and Watcher proofs. Require native Linux x64
   and PostgreSQL proofs for the **same SHA, run and attempt** as evidence
   only. No Mac or Windows ARM64 jobs.
3. Require attestation for `telex-v0.4.0-rc.4-x86_64-pc-windows-msvc.zip`.
   Before finalization verify draft notes, source, run, attempt, proofs
   and uploaded bytes for exactly that ZIP and its `.sha256` sidecar.
   [Verify public downloads](release-signing.md#verify-the-published-windows-rc)
   against `draft-verification-v0.4.0-rc.4`, prerelease status and unchanged
   Latest. On failure [stop and retain evidence](#failed-rc1-tag-run).

### Windows x64 RC3

For **`v0.4.0-rc.3` only**, the release owner chose the RC2 evidence scope
instead of the full [pre-cut checklist](#pre-cut-checklist). This does not
qualify stable, change its full CI and signed rehearsal requirements, or
expand service activation.

1. Review one preparation PR. Check the package, both lockfiles, primary
   plugin and marketplace, proof default, unchanged compatibility axes and
   curated notes. Keep the skill-only plugin independently versioned.
   Require normal Windows CI on the candidate and the final reviewed `main`
   commit. Record focused isolated Windows evidence for release-mode consent
   and preview, offline selection and backout with the stopped registry,
   Watcher delivery and withdrawal, and atomic managed receipt publication.
   Do not request full CI, automatic Mac jobs or a separate Release rehearsal.
   Signed RC2-to-RC3 field cutover is a post-publication trial.
2. Recheck the exact merged SHA, absence of the tag and release (including
   drafts), and stable Latest `v0.3.2`. Obtain a separate publication
   decision for that SHA. Use **one real tag run** with protected
   `windows-signing` approval, timestamped CLI and Watcher signatures and
   native Windows x64 install, upgrade, bridge and Watcher proofs. Require
   Linux x64 native **and** PostgreSQL proofs for the same SHA, run and
   attempt, as evidence only. No Windows ARM64 or Mac jobs.
3. Require attestation of `telex-v0.4.0-rc.3-x86_64-pc-windows-msvc.zip`.
   Check draft notes, source, run, attempt, proof receipts and uploaded
   bytes for exactly that ZIP and its `.sha256` sidecar before finalization.
   [Verify the public downloads](release-signing.md#verify-the-published-windows-rc)
   against `draft-verification-v0.4.0-rc.3`, prerelease status and unchanged
   Latest. On failure [stop and preserve the evidence](#failed-rc1-tag-run).

### Windows x64 RC2

For **`v0.4.0-rc.2` only**, use this experimental prerelease checklist
instead of the full pre-cut matrix.

1. Review one PR. Require the Windows checks and focused evidence for
   release-mode consent, Watcher delivery after creator exit, independent
   withdrawal and offline switch/backout. Check package, both locks, plugin,
   marketplace, unchanged version axes and curated notes. Confirm the merged
   `main` SHA, no existing tag or release, and Latest `v0.3.2`. Obtain the
   release owner's publication decision for that SHA. Do not dispatch full
   CI or a separate Release rehearsal. Native Desktop survival and signed
   RC1-to-RC2 field testing are follow-ups, not pre-tag requirements.
2. Use **one real tag run**. Require reviewed source, protected
   `windows-signing` approval, timestamped CLI and Watcher signatures,
   native Windows install, upgrade, bridge and Watcher proofs. Linux x64
   native and PostgreSQL proofs are mandatory in this run but their
   artifacts are evidence only. No Windows ARM64 or Mac jobs.
3. Require attestation for `telex-v0.4.0-rc.2-x86_64-pc-windows-msvc.zip`
   and exactly that archive and its `.sha256` in the draft. Require source,
   run, attempt, proof and uploaded-byte verification before publication.
   [Verify the published pair](release-signing.md#verify-the-published-windows-rc)
   against `draft-verification-v0.4.0-rc.2`, prerelease status and unchanged
   Latest. Follow the [failed tag procedure](#failed-rc1-tag-run) on error.

### Windows x64 RC1

The original `v0.4.0-rc.1` used the [limited release policy](../../.github/scripts/release_policy.py).
It publishes one opt-in GitHub prerelease, not a second release channel.
Later 0.4.0 RCs share the asset policy, not this checklist.
Do not append Mac assets later, replace public bytes or move the tag. Use a
new reviewed RC for additional platforms.

1. Complete the [pre-cut checklist](#pre-cut-checklist) on the reviewed `main`
   commit. For this tag only, use the [signed Windows x64 rehearsal](release-signing.md#windows-x64-rehearsal)
   instead of the full **Release** rehearsal. Require its Linux x64 native
   and PostgreSQL jobs too; a Windows-only run is not RC1 evidence.
   Request full CI and follow the
   [RC1 evidence rule](#rc1-missing-mac-evidence). Confirm package, plugin and marketplace version
   `0.4.0-rc.1`, curated notes, no existing tag or release, and stable Latest
   `v0.3.2`. Obtain the separate publication decision for that SHA.
2. The tag run requires `windows-signing` approval, timestamped CLI and
   Watcher signatures, native Windows install, upgrade, bridge and Watcher
   proofs, and Linux x64 native and PostgreSQL proofs. No Mac runner or
   Mac signing approval is required by **Release**. Retain `proof-<tag>-x86_64-unknown-linux-gnu`
   with the evidence; it is a downloadable Actions artifact, not a release asset.
3. Require provenance for `telex-v0.4.0-rc.1-x86_64-pc-windows-msvc.zip`
   and exactly that ZIP and its `.sha256` in the draft. The verifier checks
   both downloads and the separate Linux proof against the same source,
   run and attempt. Do not manually publish a failed draft.
4. After publication check `gh release view v0.4.0-rc.1 --json isDraft,isPrerelease,assets`
   and `gh api repos/lossyrob/telex/releases/latest --jq .tag_name`. Require a
   public prerelease, exactly the two verified files and unchanged stable Latest.
   Compare both downloads with `draft-verification-v0.4.0-rc.1` and
   [verify the public bundle](release-signing.md#verify-the-published-windows-rc) with `$tag` set to RC1.
   Installation requires explicit version selection; experimental daemon
   registration and enablement remain separate operator actions.

For Copilot CLI, an unpinned marketplace can follow `main` even while
GitHub Latest stays stable. Pin `lossyrob/telex#<installed-tag>` to the
actual runtime. For example, a new plugin setup on `v0.3.2` uses
`copilot plugin marketplace add lossyrob/telex#v0.3.2` then
`copilot plugin install telex@telex`. Do not point non-trial systems at
RC1. A CLI plugin change does not reload a running Desktop bridge.

#### Failed RC1 tag run

Stop and retain the run, attempt, artifacts, tag SHA and any draft ID.
Check GitHub before retrying an uncertain publish. If public, never rerun
publication, edit assets or retag. If still unpublished, keep the tag fixed
and leave any draft unpublished. Do not manually upload, finalize or mix
receipts: each native `build.json` must match the publisher's run **and**
attempt. Retrying only a failed proof or publish job can reuse earlier
receipts that the verifier must reject.

For a confirmed transient failure, after operator approval and before any
public release, rerun **all jobs** of the original tag run at the unchanged
reviewed SHA. Recheck any existing draft and require fresh signing approval,
proofs, attestation and draft verification for the new attempt. A dispatch
cannot publish. If source must change, the outcome is ambiguous or the
draft cannot be reconciled, stop. Resolve ambiguity first; ship fixes under
a new reviewed version and tag.

#### RC1 missing Mac evidence

For `v0.4.0-rc.1` only, the operator accepts **missing evidence**, not a
passing Mac check, when GitHub could not assign a hosted runner. Request
the full CI matrix on the exact final commit and wait for every job to
finish. Require successful Windows, Linux and planner results and success
on every Mac job that acquired a runner.

For each missed Mac job retain the SHA, run and attempt, job link, runner
label, terminal result and GitHub annotation explicitly confirming hosted
runner non-acquisition. Verify no runner was assigned and zero steps ran.
Record the missing coverage in the readiness packet. A dependent aggregate
may be treated as missing only if its inputs and log show that those
specific absent results alone explain its failure.

Stop on pending work, unexplained cancellation, an executed check failure
or any other missing proof. Never change check results, bypass protection
or relax signing, native release proofs, PostgreSQL, attestation or draft
verification. This exception does not apply to any other tag.

### Responding to a Windows Defender alert

Ask the reporter to [keep the file quarantined](../../SECURITY.md#windows-defender-alerts).
Check each reported hash separately against the exact tag, target and build ID
from the tagged Release run. [Verify the archive attestation](release-signing.md#rehearse-and-verify)
where available. For older releases without a table, verify the ZIP
against GitHub's asset digest and the sidecar, then compare the archived member
hashes with `bundle.json` and the native receipts where available, without
running the files. Keep unknowns explicit. Investigate discrepancies privately
as potential integrity incidents.

Coordinate with endpoint security on a Microsoft determination. If a developer
submission is needed, an authorized maintainer can use [Microsoft's submission
portal](https://www.microsoft.com/en-us/wdsi/filesubmission) with the exact
verified public release sample, not a rebuilt binary or a user's quarantined
copy. Track the submission ID and verdict privately. Post sanitized status,
affected builds, Microsoft's determination and any applicable intelligence
version on the incident. Confirm recovery with the reporter or IT before
closing; a matching hash or newer release is not a resolution.

### Build-only validation

`workflow_dispatch` defaults to an unsigned build of all five targets. Use any
pushed branch, including `release/vX.Y.Z`, for unsigned validation. Signed
rehearsals require reviewed `main`. Only the [Windows x64 rehearsal](release-signing.md#windows-x64-rehearsal)
(`signing=windows-x64`) narrows the dispatch matrix. It is not a full release
rehearsal. Dispatch artifact names replace slashes in the ref with hyphens.
Only a version tag push triggers the tag comparison, attestation and
publication, never a manual run (even on a tag).

## Supported platforms

The full release builds the targets the installers know how to fetch: x86_64 and
aarch64 Windows, x86_64 Linux, and x86_64 + aarch64 macOS. `tests/release_contract.rs`
enforces that every installer-requested target is built by the workflow.

**ARM Linux (`aarch64-unknown-linux-gnu`) is intentionally not shipped as a
prebuilt asset.** `install.sh` reports it as unsupported and directs users to
`cargo install --git https://github.com/lossyrob/telex --features entra`. If demand
warrants it, adding `aarch64-unknown-linux-gnu` (on an `ubuntu-24.04-arm` runner)
to the matrix and an install.sh case arm is a self-contained follow-up.

## Tag and version convention

- Tags are `vX.Y.Z` or a SemVer prerelease such as `v0.3.0-rc.1`; the
  `Cargo.toml` `version` omits `v`. The workflow's `verify-version` job enforces
  the match and classifies the verified version. A prerelease suffix sets
  `prerelease: true` and `make_latest: false`; build metadata alone does not.
  Stable releases use `prerelease: false` and `make_latest: true`, preserving
  GitHub's default for newly published stable releases.
- Prerelease assets and curated `docs/releases/<tag>.md` cautions upload to a draft
  using the pinned release action. `tests/release_draft.py` requires exactly five
  archive/sidecar pairs (one for a limited Windows x64 RC), actual uploaded-byte equality, native source/build/
  payload receipts and unchanged stable Latest, then retains
  `draft-verification-<tag>` before finalization. A later successful step rechecks
  that exact draft ID/source/asset identities/body/Latest and publishes it,
  retaining prerelease and not-Latest flags. Verification failure leaves the draft unpublished; an
  already-public prerelease is refused before asset mutation. Stable releases
  keep the action's existing draft/upload/finalize path. Dispatch skips the
  entire publish job, including draft creation and finalization.
- Telex is pre-1.0; use `0.MINOR.PATCH`.
- Several version strings must move together with `Cargo.toml`:
  - `Cargo.toml` `version` (refresh `Cargo.lock` and `telex-station/Cargo.lock`)
  - `.github/plugin/marketplace.json` (`metadata.version` and the plugin `version`)
  - `copilot/plugin/plugin.json` (`version`)
  - the `--plugin-version` example in `copilot/plugin/skills/telex/SKILL.md`
  - the explicit candidate default in `tests/release_candidate.py`

  `tests/release_contract.rs` checks this coupled set, including the root
  package's lockfile entry. Independent workspace packages, dependencies, minimum
  compatible versions, and historical fixtures are not mechanically bumped.

## Source build identity

The version surfaces include a build identifier in addition to the package
version. Its precedence is `TELEX_BUILD_ID`, then `GITHUB_SHA`, then the source
repository's Git HEAD, otherwise `unknown`. A metadata-less copy cannot borrow
an unrelated ancestor repository's identity.

Cargo tracks HEAD, the active branch and packed refs in the owning Git metadata,
including linked worktrees. When a metadata file is absent, it watches the
nearest existing ancestor instead: creating a loose ref or `packed-refs` still
invalidates the build, while unchanged builds can reuse their artifacts.
Directory watches conservatively include other changes within that metadata
directory. The dependency-free build-ID fixtures in `tests/release_contract.rs`
check both exact identity transitions and unchanged-build freshness.

## Immutable candidate proof

Preparation and publication have separate authority, including for the
[v0.3.0-rc.1 opt-in candidate](../releases/v0.3.0-rc.1.md).
Do not push a tag or publish merely because a preparation branch or PR, CI,
or build-only Release run succeeds.

Each native Release job packages its actual binary, records checkout SHA/tree,
toolchain, target, features, and executable metadata, then runs
`tests/release_candidate.py`. The proof downloads genuine v0.1.2 assets from
release ID 359082164, pins tag source
`636ecce360de80bbcbc0d18a61d6d6cdbbcf23f3`, checks GitHub asset digests and
published sidecars against downloaded bytes, and executes the old payload.
It records the old and candidate executable hashes, commands, results, loopback
requests, installed manifest, daemon identities, and cleanup receipts.

The proof steps use the workflow's read-only token as
`TELEX_PROOF_GITHUB_TOKEN` to avoid shared-runner anonymous API limits. It is
sent only on the fixed upstream GitHub metadata requests, never forwarded
on redirects or used for archive/mirror requests. The child environment
whitelist removes it before executing any old or candidate binary, installer,
or daemon. Local proof can omit this optional token; an API rate-limit failure
remains a failed proof, not permission to skip provenance checks.

The real old upgrader performs release discovery, download/checksum validation,
metadata probing, authenticated drain, installation and selector switch.
Predecessor exit is observed before successor startup. The proof preserves
representative data through schema-2 migration and preexisting schema-3
connection, exercises the platform's fresh installer, and checks invalid
archive/sidecar/target/tag rejection plus downgrade guards. Release has a
separate Linux/PostgreSQL 16 service leg; do not infer PostgreSQL or credential
provider runtime coverage from the native platform count.

For a prerelease, the fixture advertises `prerelease: true`; the genuine old
upgrader uses `--version <candidate-tag>` and fresh installers use
`TELEX_VERSION=<candidate-tag>`. Both old and candidate binaries must refuse a
prerelease advertised as latest without opt-in. Stable candidates retain their
default latest-discovery proof. Installers and the updater require a checksum
sidecar and reject mismatches before installation.

Every native leg also runs `tests/bundled_install.py` against the actual packaged
archive. Its receipt binds the bundle hashes to fresh installation, matching
Telex-only completion, a running pinned Watcher and retained receipt, and
gc/rollback. The Windows x64 leg downloads genuine published v0.3.0-rc.3 (release
463923890, source `63caf6bb1339e4066886982554af2c2103f09854`) and stable v0.2.1
(release 400301560, source `212b76a4c586101bdc2a53264e2a4c3e2326671a`). For
each it verifies the tag, prerelease flag, GitHub digests and sidecar, and runs
its real installed launcher on its own disposable root. The receipts distinguish
the missing-Watcher first hop, successor-selected normal completion, repeat and
unchanged selected files; only v0.3.0-rc.3 adds forced-original refusal controls, since
v0.2.1 `--force` reinstalls. Candidate bytes are release-packaged but served on
loopback; this is not a public release or already-open/fresh-agent acceptance.
The draft validator requires both receipts on Windows x64.

Windows x64 also verifies published v0.3.0 (release 485225426, source
`5a936921202d2f0cead0ec1510650c7b552d9cf7`) against the tag, GitHub digests,
sidecar and bundle manifest. Its own updater installs both old members in a
disposable root. With the old Watcher running and a committed event paused,
the installed launcher must drain the daemon and select the complete candidate
in one upgrade. A normal repeat reports `already_current`; the proof repeats
with `--force` to reverify the archive and require `already_bundled`. Neither
repeat may change selected files. The old Watcher process, pinned files,
installation record and operation receipts must survive until explicit cutover.
Both stable notes generation and draft verification require this receipt.

Build-only archives retain the slash-sanitized branch/ref name. The loopback
server serves those *identical bytes* under the candidate version's asset name;
the report records that alias and its hashes. No tag or GitHub release is
created. Installed `manifest.json` is generated from the downloaded binary's
metadata; it is not fabricated release-server data.

For a local isolated proof on Windows, use an absolute candidate archive path:

```powershell
python tests\release_candidate.py `
  --archive C:\candidate\telex-candidate-x86_64-pc-windows-msvc.zip `
  --target x86_64-pc-windows-msvc --source-sha <exact-build-source-sha> `
  --tag v0.3.0-rc.1 --report C:\candidate\release-proof.json
```

The archive needs its real `.sha256` sidecar. On Unix use the corresponding
native target/archive and `python3`. PostgreSQL proof additionally requires
`psql`, an explicitly disposable loopback server, `--postgres-url`, and
`--disposable-postgres`. Never supply a shared server or operator credential
command. All commands run in disposable child-scoped config, home, runtime,
database, install, temporary, and local-state roots with ambient credentials and
backend selections removed. Successful cleanup includes server/thread joins,
owned-daemon completion, exact fixture-schema removal, and fixture-root removal.
Failed cleanup is a failed proof, not a successful run with an ignored warning.

On Windows, the release and Watcher archive proofs share the owner-only
directory constructor and use fresh volume-root children. Profile/temp
ancestors can fail install-authority validation before the intended schema
rollback check. The proofs never repair parent ACLs or accept that earlier
failure as a schema-guard pass.

Both macOS legs also execute the existing unreaped-child exit-watch regression.
The release proof's parent does not reap the daemon until `stop --drain`
returns; the daemon exit watch must recognize its exact exited child without
extending the deadline or relying on later fixture cleanup.

Download and retain `release-evidence-*` and all selected `telex-*` archive artifacts
from the exact workflow run. The publish job downloads both sets, but only the
archives and sidecars become public assets. Assemble one immutable readiness packet:

- PR base/head, review coverage and findings dispositions, design inspection,
  required CI, build-only Release run/attempt and artifact IDs.
- Candidate and final merge/tag-target SHA/tree; baseline release/tag/asset
  provenance; toolchain/features; each archive, sidecar, and executable digest.
- Executed commands/results, schema and install evidence, backend/platform
  coverage, limitations, exclusions, and complete cleanup receipts.
- A hash inventory for the packet and its evidence files, with the tracker field
  report and the separate operator publication decision.

Except where a release-specific checklist replaces the rehearsal,
when the preparation merge changes source SHA, run CI and the build-only Release
proof again at the actual final tag target. Do not relabel PR-head binaries as
merged-source evidence or assume archive reproducibility. Head movement invalidates
the prior exact-head claim. Preserve earlier evidence as history and bind the
publication decision to the final immutable packet.

### Unpublished v0.2.0 and Windows observer diagnostics

The immutable v0.2.0 tag at `1b9fc8f` had a failed publication proof and no GitHub
release object. Do not move/recreate it or treat it as a released upgrade
baseline. The operator selected corrective v0.2.1 preparation; neither candidate
version selection nor a later green preparation run authorizes its tag push.

The proof now preserves native Windows capability-read errors and a sanitized
`readiness_observations` chronology. Only open-time WinError 32 inside an owned
successor's existing 15-second budget can retry. WinError 5, unknown/errno-only
denial, read/close errors, foreign identity and persistent sharing remain
failures. The original hosted errno13 does not identify which native cause
occurred.

Run `python tests/release_windows_publication_test.py` on Windows for the
discriminating native file/ACL/publication controls. Both Windows Release targets
also upload `evidence/native-file-observer.json`; that control report does not
replace the separate genuine-binary runtime report. Recheck original packet
hashes and preserve failed-attempt evidence when assembling the new readiness
packet. Never count a generic permission exception as transient or remove
authentication/identity checks to make a release proof pass.

## Pre-cut checklist

For `v0.4.0-rc.9` use the [RC9 checklist](#windows-x64-rc9) instead.
For `v0.4.0-rc.8` use the [RC8 checklist](#windows-x64-rc8) instead.
For `v0.4.0-rc.7` use the [RC7 checklist](#windows-x64-rc7) instead.
For `v0.4.0-rc.6` use the [RC6 checklist](#windows-x64-rc6) instead.
For `v0.4.0-rc.5` use the [RC5 checklist](#windows-x64-rc5) instead.
For `v0.4.0-rc.4` use the [RC4 checklist](#windows-x64-rc4) instead.
For `v0.4.0-rc.3` use the [RC3 checklist](#windows-x64-rc3) instead.
For `v0.4.0-rc.2` use the [RC2 checklist](#windows-x64-rc2) instead.
For [later Windows x64 RCs](#windows-x64-release-candidates), confirm the
qualification plan with the release owner before requesting additional CI
platforms or rehearsals. Tag selection alone does not waive any pre-cut gate.

For both final-commit Linux evidence and full CI qualification, reuse a full
run at the final SHA or run `gh workflow run ci.yml --ref <ref> -f coverage=full`
on the pushed candidate ref. A default dispatch or `main` push runs Windows
only. Verify `gh run view <run-id> --json headSha,url,conclusion` against the
final SHA, record the URL, and check **Select CI platforms** for Linux and all
three Macs before assessing the job results. Unrequested jobs are not runner
shortages. This dispatch is separate from PR checks and **Release** qualification.

Run through this before pushing a tag:

- [ ] `git switch main && git pull` — release from an up-to-date `main`.
- [ ] Bump `Cargo.toml` `version` to the release version; run a build so `Cargo.lock`
      updates; commit.
- [ ] Bump the plugin/marketplace version strings listed above to match.
- [ ] `cargo test --workspace` is green (includes `tests/release_contract.rs`).
      Record the successful final-commit CI runs on Windows and Linux; these
      satisfy the workspace gate without a duplicate local suite. The same
      jobs run the release-candidate and draft-verifier unit tests. Use local
      tests for failures or missing coverage, not to repeat successful
      same-SHA jobs. A PR head or earlier candidate is not the final commit.
- [ ] Require the full [CI compatibility matrix](../../CONTRIBUTING.md#native-macos-ci-coverage)
      at that same final commit. Reuse an existing full run or dispatch
      **CI** on the candidate ref; a routine green check is not full coverage.
      Require all selected jobs to pass except for the documented
      [RC1 missing Mac evidence](#rc1-missing-mac-evidence) case.
- [ ] Except for [Windows x64 RC1](#windows-x64-rc1), trigger a full-matrix `workflow_dispatch` run of **Release** and confirm all matrix legs
      build/package/checksum/prove/upload artifacts — pay attention to the
      `aarch64-pc-windows-msvc` leg (`--features entra` on ARM Windows).
      `workflow_dispatch` runs against a **pushed ref**, so push the release commit
      to `main` (or a `release/vX.Y.Z` branch) first, then dispatch against it. A
      dispatch run exercises **build + package + checksum + native/Watcher/PostgreSQL
      proofs + upload**, without publication. Before tagging, also complete a
      [signed rehearsal](release-signing.md) on the reviewed commit on `main`.
- [ ] Prepare release notes (see below); skim `git log --oneline` for the range
      since the last tag. If `SCHEMA_SETUP_REVISION` (`src/backend/postgres.rs`)
      changed, say that Postgres owners must run the new `telex init` before
      upgrading hosts that use runtime-only roles.
- [ ] One-time: confirm **Settings > Code security > Private vulnerability
      reporting** is enabled on the repository (referenced by `SECURITY.md`).
- [ ] Review the **version axes** below and update
      `tests/fixtures/release/version-axes-previous.json` to record this release's values
      before starting the next one: set every entry under `axes` to the value this release
      ships, set `recorded_for_release` to this release's tag, and reset every entry under
      `expected_movement` to `"unchanged"` (an axis that has not moved *yet* in the next
      release is by definition unchanged). `tests/release_contract.rs` asserts the
      relationship the fixture declares, so performing this step keeps the suite green;
      the next change to an axis flips its `expected_movement` to `"changed"` (or
      `"introduced"` for a brand-new axis) in the same commit that bumps the constant.

## Version axes

The scoped send-only membership check moves daemon IPC from 1.7 to 1.8.
It is optional at handshake and does not change the ordered required
capabilities, station-intent schema, bridge or minimum plugin. Managed
handoff requires identical IPC minors: **do not use the 1.7 handoff procedure
to upgrade to 1.8 or roll back across this boundary**. Before tagging RC9,
require the [unsigned two-build round trip and RC5 contract refusal](#windows-x64-rc9).
The versioned RC9 CLI must refuse pending sends both as target and as
source. RC8 and earlier CLIs, including RC4, lack the guard. Only in a
separately authorized post-publication trial verify signed 1.7 enrollment
refuses 1.8 staging without changing the selector or launcher. Do not
assume an approved 1.8 enrollment anchor exists. An old client can still
request status from a new daemon, but that does not give it scoped readiness.
Keep `CANDIDATE_PROTOCOL_MINOR` in `tests/release_candidate.py` pinned to
the source daemon's exact minor. Do not change the historical binary pins.

Four independent version axes ship with the binary. They are *not* the crate version, and each moves
for its own reason. `tests/release_contract.rs` asserts each against a frozen previous-release
fixture (`tests/fixtures/release/version-axes-previous.json`), so an axis that is supposed to stay
put is checked against a **recorded** value rather than against a second copy of the current
constant — which would assert nothing.

The fixture carries an `expected_movement` map (`unchanged` / `changed` / `introduced`) alongside
the recorded values, and the test asserts that relationship rather than a hardcoded current value.
That is what makes the checklist step above executable: rolling the fixture forward and resetting
`expected_movement` leaves CI green, and the *next* commit that bumps an axis declares the movement
in the same change.

| Axis | Where | Bump when |
|---|---|---|
| `STATION_INTENT_SCHEMA_VERSION` | `src/station_intent.rs` | the on-disk station-intent manifest shape changes. Widen `_MIN_SUPPORTED` / `_MAX_SUPPORTED` deliberately: an intent outside the supported range is reported `incompatible` and never acted on. |
| `COPILOT_BRIDGE_PROTOCOL` | `src/commands/copilot.rs`, `copilot/bridge/probe-protocol.mjs` | the bridge wire contract changes (framing, verbs, request/response fields). A producer below `BRIDGE_PROBE_MIN_PROTOCOL` is classified *legacy*, not failed. |
| `PROTOCOL_MINOR` | `src/daemon_ipc.rs` | the daemon IPC surface gains a backward-compatible capability. Clients that require it gate on the minor (e.g. `RECONCILE_MIN_DAEMON_MINOR`). |
| `MIN_COMPATIBLE_PLUGIN_VERSION` | `src/commands/copilot.rs` | the **plugin** bootstrap contract (`copilot/plugin/hooks.json`, `copilot/plugin/plugin.json`) changes in a way an older plugin cannot satisfy. A bridge-extension-only change does **not** move this axis. |

Bumping any axis means updating the fixture in the *following* release, not the current one: the
fixture always records the previous release.

### Scheduled removals

- **`.bindings.json`** (`~/.copilot/telex-bridge/<session>.bindings.json`) is retained only as the
  extension teardown ref-count. Station intents (ADR 0052) are authoritative for recovery and for
  `telex copilot gc` keep decisions. Remove `.bindings.json` in the release **after** the one that
  ships station intents, once no supported binary still writes it.

## First release (v0.1.0)

1. Complete the pre-cut checklist. There is no previous tag, so the
   `workflow_dispatch` validation is the only pre-publish signal — do not skip it.
2. Tag and push:

   ```sh
   git tag v0.1.0
   git push origin v0.1.0
   ```

3. Watch the **Release** workflow. The `publish` job runs only after every build
   leg succeeds, so a single failed platform blocks the release rather than
   publishing a partial asset set.

### Release notes on the first release

`release.yml` uses `generate_release_notes: true`. On the **first** release there is
no previous tag, so GitHub generates notes from the entire commit history, which is
long and includes internal reconcile/merge commits. Before announcing:

- Edit the generated release on GitHub and replace the body with a concise,
  curated summary (highlights, install instructions, known limitations), **or**
- Draft the notes ahead of time and paste them in after the workflow creates the
  release.

Subsequent releases (with a previous tag) generate a bounded, useful changelog.

## Post-cut verification

Confirm a clean install from the published assets on each platform family:

```sh
# macOS / Linux
curl -fsSL https://raw.githubusercontent.com/lossyrob/telex/main/install.sh | sh
telex version --json    # current_tag should be the release you cut
```

```powershell
# Windows
irm https://raw.githubusercontent.com/lossyrob/telex/main/install.ps1 | iex
telex version --json
```

Verify a checksum was published alongside each archive (the installers verify it
automatically when present) and that `telex version --json` reports the expected
`version.install.current_tag`.

## Rollback / hotfix

If a published release is broken:

1. Delete the release and tag:

   ```sh
   gh release delete v0.1.0 --yes
   git push --delete origin v0.1.0
   ```

2. Fix the problem on `main`.
3. **Cut a new patch version — never re-use a tag.** Re-pushing an identical tag
   does not reliably re-trigger the workflow, and users who pinned `TELEX_VERSION`
   or hit cached `Latest` state can see stale assets. Bump to `v0.1.1` and cut it
   through the normal flow.

Users who already installed the bad release recover by re-running the install
script (which installs the new `Latest`) or `telex upgrade`.

## Install URL contract

The documented one-liners and both installers hard-code `REPO="lossyrob/telex"` and
fetch `install.{sh,ps1}` from `.../lossyrob/telex/main/...`. These URLs become an
external contract the moment a release exists. If the repository is ever renamed or
transferred, update **both** installers' `REPO` constant and every documented URL
(README, install guide, this runbook) in a single change, and post a redirect note,
because `raw.githubusercontent.com` redirects are unreliable.
