#!/bin/bash
# Run only on a disposable GitHub-hosted Mac with the macos-signing environment.
set -euo pipefail
umask 077
: "${RUNNER_TEMP:?}" "${DEVELOPER_ID_P12:?}" "${DEVELOPER_ID_PASSWORD:?}"
: "${APPLE_TEAM_ID:?}" "${APPLE_ID:?}" "${APPLE_APP_PASSWORD:?}"
[[ "$APPLE_TEAM_ID" =~ ^[A-Z0-9]{10}$ ]] || exit 1
scratch=$(mktemp -d "$RUNNER_TEMP/telex-sign.XXXXXXXX")
chain="$scratch/release.keychain-db"
cleanup() {
  security delete-keychain "$chain" >/dev/null 2>&1 || true
  rm -f "$scratch/identity.p12" "$scratch/submission.zip" "$scratch/result.json"
  rmdir "$scratch" || true
}
trap cleanup EXIT
password=$(openssl rand -hex 32)
security create-keychain -p "$password" "$chain"
security unlock-keychain -p "$password" "$chain"
printf '%s' "$DEVELOPER_ID_P12" | base64 -D > "$scratch/identity.p12"
security import "$scratch/identity.p12" -k "$chain" -P "$DEVELOPER_ID_PASSWORD" -T /usr/bin/codesign
rm -f "$scratch/identity.p12"
unset DEVELOPER_ID_P12 DEVELOPER_ID_PASSWORD
security set-key-partition-list -S apple-tool:,apple: -s -k "$password" "$chain" >/dev/null
# Even with --keychain, codesign needs the identity and its intermediate on
# the user's search list. Limit this disposable runner to our temporary chain
# and check discovery through the same search list before signing.
security list-keychains -d user -s "$chain"
identity=$(security find-identity -v -p codesigning |
  awk -v team="($APPLE_TEAM_ID)\"" '/"Developer ID Application: / && $NF == team {print $2}')
[[ "$identity" =~ ^[A-F0-9]{40}$ ]] || { echo 'Expected one matching Developer ID Application identity'; exit 1; }
requirement="anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"$APPLE_TEAM_ID\""
for arch in aarch64 x86_64; do
  for name in telex telex-watcher watcher_process_guard; do
    file="inputs/unsigned-$arch-apple-darwin/$name"
    chmod 755 "$file"
    codesign --force --sign "$identity" --keychain "$chain" --timestamp --options runtime \
      --identifier "com.lossyrob.telex.${name//_/-}" "$file"
    codesign --verify --strict --all-architectures -R="$requirement" "$file"
    details=$(codesign -dvvv "$file" 2>&1)
    grep -q '^Timestamp=' <<< "$details"
    grep -q 'flags=.*runtime' <<< "$details"
  done
done
# notarytool accepts ZIP, not the distribution tarballs. Tickets for standalone
# executables are looked up online. Never re-sign or strip after submission.
(cd inputs && /usr/bin/zip -q -r "$scratch/submission.zip" .)
xcrun notarytool submit "$scratch/submission.zip" --apple-id "$APPLE_ID" \
  --team-id "$APPLE_TEAM_ID" --password "$APPLE_APP_PASSWORD" \
  --wait --timeout 30m --output-format json > "$scratch/result.json"
unset APPLE_APP_PASSWORD
/usr/bin/plutil -extract id raw "$scratch/result.json"
test "$(/usr/bin/plutil -extract status raw "$scratch/result.json")" = Accepted
