# Release signing

The [release workflow](../../.github/workflows/release.yml) signs the CLI bundle
on both Windows and Mac architectures. The Linux archive shares the same GitHub
provenance check as all other archives. The Windows Operator Station has its
own workflow; see [Operator Station](#operator-station).

## Before enabling tagged releases

Set up the two protected environments below before cutting a release from this
workflow. Every version tag, including an RC, requires both. There is no unsigned
fallback. Configure a required maintainer reviewer, disable admin bypass and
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

The x64 signer timestamps all four executables with SHA-256. SignTool warnings,
a missing timestamp, invalid trust chain or unexpected EKU fail the job. A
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
`both` to rehearse the release. A signed rehearsal uses live identities.
Workflow artifacts in a public repository are downloadable even without a
GitHub Release. Only approve code suitable for public distribution.

```sh
gh workflow run release.yml --ref main -f signing=both
```

Check that both signer jobs succeeded, each native runner tested the signed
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

## Operator Station

[`station-release.yml`](../../.github/workflows/station-release.yml) builds the
Windows x64 Station from `telex-station/` with its own version and never touches
CLI releases. Pull requests and manual `signing=none` runs build and test only.
With `signing=windows`, allowed only on `main`, it reuses `windows-signing` and
its approval twice:

1. **Sign Station program** signs `telex-station.exe` after Tauri has stamped its
   bundle type, so the signed bytes are final.
2. **Package** bundles NSIS around that exact program and fails if bundling
   changes it, then builds the portable ZIP from the same bytes.
3. **Sign Station setup** signs the setup separately.

Both signing jobs accept exactly one named x64 PE image from their own run and
verify the timestamp and profile EKU like the CLI signer. **Verify** checks both
signatures and the portable contents and writes `SHA256SUMS.txt`. Approve each
request only for reviewed `main` and this workflow file. The NSIS uninstaller
that the setup writes is not separately signed.

```sh
gh workflow run station-release.yml --ref main -f signing=windows
gh workflow run station-release.yml --ref main -f signing=windows -f publish=true
```

`publish` creates `station-v<version>` as a GitHub pre-release that is never
marked Latest, so the CLI installers and `telex upgrade`, which read the latest
full release, never select it. It refuses an existing tag; bump
`telex-station/Cargo.toml`, `package.json` and `tauri.conf.json` together.
