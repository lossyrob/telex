# Windows x64 demand-only supervision for stable 0.4

**Proposal, not release approval.** Decide whether to qualify explicit
demand-only enrollment for 0.4 or keep 0.4 portable and defer supervision.
Both options keep ordinary installs portable. Neither permits live version
changes, automatic enrollment or an RC-to-stable handoff. RC7 needs no
bridge: the original scheduled executable enforces its own RC policy.

## Verify the anchor without granting upgrades

An anchor is the versioned executable a per-user task will run. Prove
which bytes it contains separately from who may start it or replace it.

1. **Install:** No task, intent, Watcher grant or upgrade receipt. A
   launcher, matching version, checksum or local installation alone is
   not evidence of a published build.
2. **Verify:** For an explicitly admitted Windows x64 release build with
   SQLite and self-update, use `service verify-anchor` from the independently
   verified extracted bundle. Reuse `authenticate_anchor`, not the portable
   downloader alone. Require the official repository and endpoints, exact
   compiled stable tag (initial scope `v0.4.0` only), explicit `draft: false`
   and `prerelease: false`, and the matching x64 ZIP and sidecar. Reject
   absent flags rather than trusting the portable reader's serde defaults.
   No Latest, mirror, user-supplied tag, build suffix or RC. Keep the
   system GitHub CLI, release workflow, tag-ref and hosted-runner attestation
   checks, held file identities, Windows signature checks on both programs,
   and authenticated bundle hashes and build IDs. Cache only the existing
   owner-private, host/SID/layout/build-bound `AnchorApproval` for 24 hours.
   This step must not inspect or write service intent.
3. **Enroll:** Require a separate explicit install command and separate
   consent for the default user scope. Under selector exclusion, verify the
   selected versioned caller, root and file identities, strict manifest
   admission, exact compatibility axes, launcher bytes and PATH, profile
   eligibility and no competing owner, registration or pending handoff.
   Recheck fresh approval, installed manifest against the attested bundle,
   member hashes and offline signatures **even for daemon only**. The RC
   daemon-only path alone is insufficient. Register disabled, not running.
   Bind the verified selection and raw manifest digest in the existing
   private entry and enrollment. Keep `Entry.archive_sha256` absent: in v3
   that field means RC upgrade consent. Never synthesize `managed-release.json`.
4. **Demand:** Only explicit enable permits startup. Recheck the exact task,
   original entry, selection, manifest digest, CLI member hash, generation,
   enabled/running intent and retry budget. Approval expiry after enrollment
   must not stop an authorized restart; cache refresh must never start one.
   Keep `allow_upgrades` and `guardHandoff` false. Reject `--allow-upgrades`,
   pending switches, staging, selector changes and GC while enrolled, even
   with a valid candidate receipt. Preserve status, stop, disable and removal.

The durable proof is the binding to the verified installed manifest, not a
permanent online check. This preserves the v3 record shape but does not
retain a separate archive digest in the task entry. If durable archive
evidence in the entry is required, version the record and qualify prior
readers separately; never overload the grant field. Keep the RC tag checks
on every existing upgrade, rollback and recovery path. Share only the
underlying release, bundle and compatibility checks with demand admission.

## Watcher and transition

Only a separately requested stopped, compatible, bundle-following v2
record can join enrollment. Verify its program, companion, fingerprint,
registry identity and revision, with no pending sends or in-flight attempts
including removed watches. No record argument means no supervised Watcher.
Preserve withdrawn roles: omit them absent new consent; if explicitly
enrolled but intended stopped, confirm `watcher-stop` while disabled and
again after enable. A damaged Watcher must not mask a healthy daemon.

Use the [offline exit](../../guide/src/guides/operating.md#leaving-the-trial-for-portable-use)
from the original RC, including settlement, verified return to the anchor,
withdrawal, removal and offline repin. Only fresh stable enrollment could
restore supervision. For backout, withdraw and remove the new registration
first, restore the verified RC launcher, select offline with that RC as
target and recheck pins before any fresh consent. Never restore a database
or use removal to bypass failed recovery. Every subsequent version change
requires downtime. A separate 0.5 trial cannot inherit this authority.

## Qualification sequence

The [release workflow](../../../.github/workflows/release.yml) attests only
tag pushes. A [signed rehearsal](../../developing/release-signing.md#rehearse-and-verify)
has no public release or tag attestation. A draft is not public either.
Stable publication makes the release Latest; it is not a private test step.

- **Signed rehearsal:** Independently match the signed rehearsal's
  reviewed SHA, run, attempt, ZIP and sidecar to the retained native proofs;
  verify both timestamped signatures, approved publisher profile, bundle
  and installed bytes in isolation. Never rename rehearsal assets, seed a
  production approval, accept drafts or ship a test override.
- **Published control:** Exercise the existing ignored
  `managed_release_attestation_and_native_signatures_without_execution`
  on its pinned public stable archive when authorized. This checks the
  attestation and signature chain, not the new candidate or discovery.
- **Before publication:** Require missing, draft or mismatched releases to
  fail closed, with no new proof or registration. Exercise scope, bytes,
  withdrawal and grant boundaries in release-mode tests with disposable
  roots and injected task results. A correct refusal is a pass here.
- **Native qualification:** If the rehearsal cannot enter the verified
  path, use a separately approved signed public RC exercising the same
  proof-required demand-only enrollment, without `--allow-upgrades`.
  Today's unverified RC daemon-only install is not equivalent. Neither
  route requires a change to RC7. On a disposable standard-user desktop
  prove disabled creation, denial and cleanup, concurrent demand, requester
  job and owner loss, reboot, bounded retries and withdrawal. Require SQLite
  and PostgreSQL, actual bridge turns and ACKs, two zero-client Watcher
  deliveries, selective retirement, and signed offline cutover and backout
  with interruption on both sides of selection. A signed RC exercises common
  behavior, not the stable admission branch.
- **After stable publication:** Verify exact-tag discovery, download,
  attestation and end-to-end enrollment with those public bytes. Recheck
  the actual tagged artifacts; do not assume a rebuild matches rehearsal.
  This is not a pre-tag gate. On failure stop enrollment and preserve the
  evidence; do not fall back to an unsigned or RC approval.

## Local contract checks

On Windows x64, run from the repository root:

```powershell
cargo test --offline --locked --release --features entra -p telex --lib -- `
  stable_anchor_ managed_trial_ managed_pending_settlement release_trial_admits `
  service_registration_survives managed_switch_requires_the_anchor_contract `
  release_consent_is_not_inherited managed_staging_refuses `
  managed_publication_is_atomic_and_retryable ensure_publishable_rejects
```

These tests compare parsed metadata, match an inert installed bundle to
synthetic evidence, reject unsigned programs and exercise disabled records
with fake task operations. They do not authorize a stable tag. Before
wiring in stable discovery, test explicit flag presence on raw API responses:
the current `Release` type loses the distinction between absent and false.
The existing production caller still requires a published trial.
