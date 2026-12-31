# Release signing

The [release workflow](../../.github/workflows/release.yml) signs the CLI bundle
on both Windows and Mac architectures. The Linux archive shares the same GitHub
provenance check as all other archives. The Windows Operator Station has its
own workflow; see [Operator Station](#operator-station).

## Before enabling tagged releases

Set up the two protected environments below before cutting a release from this
workflow. Every version tag requires both except the
[0.4.0 Windows x64 RCs](releasing.md#windows-x64-release-candidates),
which require `windows-signing` only. There is no unsigned fallback.
The [RC9](releasing.md#windows-x64-rc9), [RC8](releasing.md#windows-x64-rc8),
[RC7](releasing.md#windows-x64-rc7),
[RC6](releasing.md#windows-x64-rc6)
and [RC5](releasing.md#windows-x64-rc5)
checklists require the real tag run, not a separate signing rehearsal. See the separate
[RC4](releasing.md#windows-x64-rc4) and [RC3](releasing.md#windows-x64-rc3)
checklists for those tags.
Configure a required maintainer reviewer, disable admin bypass and
select just the branch `main` and the tag pattern `v*` in each environment.
Limit tag creation and changes to trusted release maintainers.

Review each approval against the expected repository, workflow file, source
commit, tag and build run. In particular, an environment-based OIDC subject
does not by itself constrain the workflow file. Never approve a request from an
unreviewed workflow. The signing jobs accept only their own run's input artifacts.
They check the architecture and exact file set without running the programs.

### Windows

1. Follow [Microsoft's setup guide](https://learn.microsoft.com/en-us/azure/artifact-signing/quickstart)
   for an eligible paid subscription. For personal signing check the Individual
   billing account and certificate subject preview. Register `Microsoft.CodeSigning`,
   create a Basic signing account, complete public identity validation and create
   a Public Trust certificate profile. Record the regional endpoint and the
   [profile-specific EKU](https://learn.microsoft.com/en-us/azure/artifact-signing/concept-certificate-management)
   from a certificate issued by this profile. The shared Public Trust marker
   `1.3.6.1.4.1.311.97.1.0` cannot identify a publisher.
2. Create a dedicated Microsoft Entra application and service principal. Set up
   [GitHub federation](https://docs.github.com/en/actions/how-tos/secure-your-work/security-harden-deployments/oidc-in-azure)
   with issuer `https://token.actions.githubusercontent.com`, audience
   `api://AzureADTokenExchange` and the exact subject for `windows-signing`.
   Check the repository's current subject prefix before creating the credential.

   ```sh
   gh api repos/lossyrob/telex/actions/oidc/customization/sub --jq '.sub_claim_prefix + ":environment:windows-signing"'
   ```

3. Give the service principal [Artifact Signing Certificate Profile Signer](https://learn.microsoft.com/en-us/azure/artifact-signing/tutorial-assign-roles)
   scoped to that certificate profile only. Keep subscription management and identity
   verification with the account holder. No Azure client secret is needed.
4. Set the environment **variables** in [windows-signing](https://github.com/lossyrob/telex/settings/environments).
   Use `AZURE_CLIENT_ID`, `AZURE_TENANT_ID`, `AZURE_SUBSCRIPTION_ID`,
   `AZURE_SIGNING_ENDPOINT`, `AZURE_SIGNING_ACCOUNT`, `AZURE_SIGNING_PROFILE`
   and `AZURE_SIGNING_PROFILE_EKU`.

The x64 signer timestamps the CLI and Watcher for each selected Windows
architecture with SHA-256. SignTool warnings, a missing timestamp, an invalid
trust chain or an unexpected EKU fail the job. A
fresh launcher must match the signed CLI. On an existing installation check
the actual launcher separately because an old launcher can remain in place.

### macOS

1. Enroll in the [Apple Developer Program](https://developer.apple.com/programs/enroll/).
   Use a [Developer ID Application](https://developer.apple.com/help/account/certificates/create-developer-id-certificates)
   identity with its private key. Export just that identity to a password-protected
   PKCS#12 file on a trusted Mac. Use a Keychain Access export with the Developer ID
   intermediate and check it with `security import` in a disposable keychain.
   A package that opens in OpenSSL can still fail the macOS import step.
2. In `macos-signing` set the variable `APPLE_TEAM_ID`. Set environment **secrets**
   `APPLE_ID`, `APPLE_APP_PASSWORD` (a dedicated [app-specific password](https://support.apple.com/en-us/102654)),
   `DEVELOPER_ID_PASSWORD` (PKCS#12 password) and `DEVELOPER_ID_P12` (base64).
   Supply the certificate by pipe and use interactive hidden input for passwords.
   Never put key material in the checkout, a chat, a command argument or a log.

   ```sh
   base64 -i "$P12_PATH" | gh secret set DEVELOPER_ID_P12 --repo lossyrob/telex --env macos-signing
   gh secret set DEVELOPER_ID_PASSWORD --repo lossyrob/telex --env macos-signing
   gh secret set APPLE_ID --repo lossyrob/telex --env macos-signing
   gh secret set APPLE_APP_PASSWORD --repo lossyrob/telex --env macos-signing
   ```

The disposable hosted Mac sets its [keychain search list](https://docs.github.com/en/actions/how-tos/deploy/deploy-to-third-party-platforms/sign-xcode-applications)
to the temporary signing keychain so `codesign` can find the identity and its
intermediate. It signs all six programs with secure timestamps and hardened
runtime, checks the Apple certificate and Team ID,
then waits for Apple to accept a temporary ZIP containing both architectures.
The distributed tarballs contain those exact bytes. Gatekeeper may need network
access because Apple [cannot staple tickets to standalone executables](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow).

## Rehearse and verify

Run **Release** manually with `signing=none` to test packaging from a branch.
On reviewed `main`, select `windows` or `macos` to test one provider, then
`both` to rehearse the release. These modes run the full matrix.
For early Windows testing or the limited RC1, use the [Windows x64 rehearsal](#windows-x64-rehearsal).
A signed rehearsal uses live identities.
Workflow artifacts in a public repository are downloadable even without a
GitHub Release. Only approve code suitable for public distribution.

```sh
gh workflow run release.yml --ref main -f signing=both
```

For the full rehearsal, check that both signer jobs succeeded, each native runner tested the signed
bundle, and all five targets and PostgreSQL proofs passed. Manual runs must skip
`attest` and `publish`. A failure requires a new full run after repair. Keep
the same tag immutable once published.

After a tagged release verify a downloaded archive against the expected source
repository, release ref and workflow, replacing the example shell variables.

```sh
gh attestation verify "$ARCHIVE" --repo lossyrob/telex --source-ref "refs/tags/$TAG" \
  --signer-workflow lossyrob/telex/.github/workflows/release.yml
```

Signing and attestation do not establish a Defender verdict. Keep any flagged
copy quarantined and follow [the security policy](../../SECURITY.md). The
installer and self-updater still check SHA-256 and do not enforce publisher
identity locally. Review trust settings before rotating the certificate profile
or changing publishers. Renew Azure identity validation and Apple membership
before expiry.

### Windows x64 rehearsal

For an early test bundle without waiting for Mac runners, run:

```sh
gh workflow run release.yml --repo lossyrob/telex --ref main -f signing=windows-x64
```

Before approving `windows-signing`, check the run ID, repository, workflow
(`.github/workflows/release.yml`), `workflow_dispatch` event, `main` branch
and exact reviewed commit. Stop if `main` moved to an unreviewed commit.
Require a successful x64 compile, signing and native package job, including
installation, upgrade, bridge and Watcher proofs. Mac jobs, Windows ARM,
attestation and publication must not run.

For [limited `0.4.0-rc.N` package versions](releasing.md#windows-x64-release-candidates)
this dispatch **also requires**
Linux x64 compilation, native package proofs and the PostgreSQL upgrade job.
Retain `proof-main-x86_64-unknown-linux-gnu`, `release-evidence-x86_64-unknown-linux-gnu`
and `release-evidence-postgres`. Match both proof reports' candidate archive,
sidecar and binary SHA-256 values to each other and the Linux bundle. Require
`coverage.postgres` to be `executed` with both schema paths and cleanup.
This Linux archive is for evidence only. Other package versions rehearse
Windows x64 alone and skip PostgreSQL in this mode.

Download only the final bundle and receipts from that successful run into
an empty directory. Replace `RUN_ID` with its numeric ID:

```sh
gh run download RUN_ID --repo lossyrob/telex -n telex-main-x86_64-pc-windows-msvc -n release-evidence-x86_64-pc-windows-msvc
```

Before running either executable:

1. Match `build.json` to the reviewed SHA, run ID, attempt and x64 target.
   Match the ZIP name and SHA-256 to the `.sha256` sidecar and the archive
   digest in `release-proof.json`. The ZIP name uses `main`, not a version tag.
2. Check `telex.exe` and `telex-watcher.exe` against the hashes and build IDs
   in `bundle.json` and `bundled-install-proof.json`. Verify both timestamped
   Authenticode signatures and the [approved profile EKU](#windows).

Reject missing, expired or mismatched artifacts. Never use the intermediate
signer inputs or outputs as a bundle or install a rehearsal as an existing tag.
This run never publishes or changes Latest. It replaces `signing=both` only
for [Windows x64 RC1](releasing.md#windows-x64-rc1). The actual RC tag run
must sign again and repeat the Linux/PostgreSQL proof before publication.

### Verify the published Windows RC

Use PowerShell 7.4+, current `gh` and the Windows SDK from a clean checkout
of the independently reviewed release commit. Replace the four placeholders
from the approved publication record. Run in a fresh shell with access to
the run artifacts and the protected environment variable. If unavailable,
ask the release operator for the verified inventory; never derive the
expected EKU from the download. This does not install or run either program.

```powershell
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$sha = 'REVIEWED_MAIN_SHA'
$id = 'RELEASE_RUN_ID'
$attempt = 'RELEASE_ATTEMPT'
$repo = 'lossyrob/telex'
$tag = 'REVIEWED_RC_TAG'
$target = 'x86_64-pc-windows-msvc'
$zip = "telex-$tag-$target.zip"
$run = gh api "repos/$repo/actions/runs/$id" | ConvertFrom-Json
if ((git rev-parse HEAD) -cne $sha -or (git status --porcelain) -or
    $run.path -cne '.github/workflows/release.yml' -or $run.event -cne 'push' -or
    $run.head_sha -cne $sha -or "$($run.run_attempt)" -ne $attempt -or
    $run.conclusion -ne 'success') { throw 'Wrong checkout or Release run' }
$release = gh api "repos/$repo/releases/tags/$tag" | ConvertFrom-Json
if ($release.draft -or !$release.prerelease -or $release.tag_name -cne $tag -or
    (Compare-Object @($zip,"$zip.sha256") $release.assets.name -CaseSensitive) -or
    (gh api "repos/$repo/releases/latest" --jq .tag_name) -cne 'v0.3.2') { throw 'Unexpected release' }
$env:PROFILE_EKU = gh api "repos/$repo/environments/windows-signing/variables/AZURE_SIGNING_PROFILE_EKU" --jq .value
$verify = (Resolve-Path .\.github\scripts\verify-windows.ps1).Path
$dir = New-Item -ItemType Directory -Path (Join-Path $env:TEMP "telex-$([guid]::NewGuid())")
Push-Location $dir.FullName
try {
    gh run download $id -R $repo -n "draft-verification-$tag" -D proof
    $v = Get-Content .\proof\draft-verification.json -Raw | ConvertFrom-Json
    if ($v.status -cne 'verified' -or $v.source_sha -cne $sha -or $v.tag -cne $tag -or
        "$($v.run_id)" -ne $id -or "$($v.attempt)" -ne $attempt -or
        $v.release_id -ne $release.id) { throw 'Wrong verification receipt' }
    gh release download $tag -R $repo -p "$zip*"
    foreach ($asset in $release.assets) {
        $file = $asset.name
        $expected = $v.state.assets.$file
        if ($expected.id -ne $asset.id -or $expected.sha256 -ne (Get-FileHash $file).Hash) {
            throw "Public bytes or asset identity changed: $file"
        }
    }
    if ((Get-Content "$zip.sha256" -Raw).TrimEnd() -cne "$($v.state.assets.$zip.sha256)  $zip") {
        throw 'Wrong checksum or filename'
    }
    gh attestation verify $zip -R $repo --source-ref "refs/tags/$tag" --source-digest $sha `
        --signer-workflow "$repo/.github/workflows/release.yml"
    $bundle = Join-Path $dir.FullName "inputs\unsigned-$target"
    Expand-Archive -LiteralPath $zip -DestinationPath $bundle
    $manifest = Get-Content "$bundle\bundle.json" -Raw | ConvertFrom-Json
    if ($manifest.build_id -cne $sha -or $manifest.members.Count -ne 2) { throw 'Wrong bundle' }
    foreach ($exe in 'telex.exe','telex-watcher.exe') {
        $member = @($manifest.members | Where-Object name -ceq $exe)
        $hash = (Get-FileHash "$bundle\$exe").Hash.ToLowerInvariant()
        $row = '| `{0}` | `{1}` | `{2}` |' -f $target,$exe,$hash
        if ($member.Count -ne 1 -or $member[0].build_id -cne $sha -or
            $member[0].sha256 -cne $hash -or !$release.body.Contains($row)) { throw "Wrong $exe" }
    }
    $env:X64_ONLY = 'true'
    & $verify
    $rcHash = (Get-FileHash "$bundle\telex.exe").Hash
    $bundle
    Get-FileHash $zip,"$zip.sha256","$bundle\telex.exe","$bundle\telex-watcher.exe" | Format-List
} finally { Pop-Location }
```

Only after all checks pass, retain the hashes, `$bundle` and `$rcHash` in
the approved inventory. `unsigned-` is the verification script's input
directory convention, not a request for unsigned bytes. For an existing
Desktop installation follow the tagged cutover instructions, not a normal
upgrade. On failure see [failed RC1 tag run](releasing.md#failed-rc1-tag-run).

## Operator Station

[`station-release.yml`](../../.github/workflows/station-release.yml) builds the
Windows x64 Station from `telex-station/` with its own version and never touches
CLI releases. Pull requests and manual `signing=none` runs build and test only.
With `signing=windows`, allowed only on `main`, it reuses `windows-signing` and
its approval twice:

1. **Build** runs the suites, builds the unsigned setup and extracts the
   `telex-station.exe` it embeds. Tauri stamps the NSIS bundle type into the
   packaged copy only, so this is the exact program the installer carries.
2. **Sign Station program** signs that program.
3. **Package** bundles NSIS around the signed bytes, extracts the program back
   out of the real setup (7-Zip, never running it) and requires it to be
   byte-identical, then builds the portable ZIP from the same program.
4. **Sign Station setup** signs the setup separately.

Both signing jobs accept exactly one named PE image from their own run: the
program must be x64 and the setup x86, because the NSIS wrapper is 32-bit even
for an x64 payload. They verify the timestamp and profile EKU like the CLI
signer and report the approved EKU, a nonsecret value, as a job output. The
repository-scoped verify job never reads the environment variable. **Verify**
requires both signing jobs to report the same EKU, then re-checks both
signatures, the portable contents and the setup's embedded program, and writes
`SHA256SUMS.txt` once over exactly the ZIP and setup. It then reads the
manifest back, in signed and unsigned runs alike, and requires those two
entries with matching hashes. Publish re-checks the same manifest with
`sha256sum -c`. Approve each request only for reviewed `main` and this
workflow file. The NSIS uninstaller that the setup writes is not separately
signed.

```sh
gh workflow run station-release.yml --ref main -f signing=windows
gh workflow run station-release.yml --ref main -f signing=windows -f publish=true
```

`publish` creates `station-v<version>` as a GitHub pre-release that is never
marked Latest, so the CLI installers and `telex upgrade`, which read the latest
full release, never select it. A failed tag lookup stops the run. Publishing
creates the tag ref at the reviewed commit through the Git refs API, which
refuses an existing tag, then attaches assets with `--verify-tag`. Bump
`telex-station/Cargo.toml`, `package.json` and `tauri.conf.json` together.
