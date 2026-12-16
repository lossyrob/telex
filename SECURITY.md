# Security Policy

## Supported versions

Telex is distributed as a single, batteries-included binary published to
[GitHub Releases](https://github.com/lossyrob/telex/releases). Security fixes land
on the latest release. Rather than maintain a version table that drifts, the policy
is simple:

- The **latest published release** receives security fixes.
- If you are on an older release, upgrade to the latest before reporting and
  confirm the issue still reproduces there, **unless a security product has
  flagged Telex**. In that case, follow the steps below instead.

Telex is pre-1.0 (`0.x`); interfaces and internal behavior may change between
minor releases.

## Windows Defender alerts

**Keep flagged files quarantined.** Do not restore or run them, add exclusions,
disable protection, or try another build as a workaround. If Defender stops the
daemon, all local clients may lose service.

1. From Protection History or your IT team's alert, record the detection name,
   time and time zone, security intelligence and engine versions, impact, and
   each affected file's name and SHA-256 if available. Treat the `bin\telex.exe`
   launcher separately: it may come from an earlier install.
2. Open the [release](https://github.com/lossyrob/telex/releases) for the installed
   tag, not necessarily Latest. Under **Windows executable SHA-256**, match the
   target (`x86_64` for x64 or `aarch64` for ARM64) and filename. Record the
   build ID and compare the alert hash with that row, **not** the ZIP's `.sha256`.
   A match identifies the bytes; it does not establish safety or a false positive.
   If a hash or table is missing (including on older releases), report it as
   unknown. Do not recover a file to hash it.
3. On a managed device, send the evidence and release URL privately to endpoint
   security. Ask an authorized administrator to [submit the alert or file hash
   to Microsoft](https://learn.microsoft.com/en-us/defender-endpoint/admin-submissions-mde)
   for a determination. Follow IT's recovery instructions. Report mismatches or
   suspected tampering [privately](#reporting-a-vulnerability); no CLI output or
   reproduction is needed. For an unmanaged device, contact maintainers privately
   for help escalating to Microsoft.

Track [the reported incident](https://github.com/lossyrob/telex/issues/302)
for updates. Keep device identifiers, full paths, logs and submission details
out of public issues.

## Reporting a vulnerability

**Please do not report security vulnerabilities through public GitHub issues,
pull requests, or discussions.**

Report privately through GitHub's private vulnerability reporting:

1. Go to <https://github.com/lossyrob/telex/security/advisories/new>, or open the
   repository **Security** tab and choose **Report a vulnerability**.
2. Describe the issue, the affected version (`telex --version`), the platform, and
   the steps to reproduce. A minimal proof of concept is very helpful.

If GitHub private reporting is unavailable to you, open a public issue that asks
for a private contact channel **without** including any vulnerability details, and
a maintainer will follow up.

## What to expect

- **Acknowledgement:** within 7 days of your report.
- **Assessment:** we will confirm the issue, determine its severity, and keep you
  updated on remediation progress.
- **Disclosure:** we prefer coordinated disclosure. Once a fix is released, we will
  credit reporters who wish to be named.

## Scope

Telex serves a single operating-system user over local IPC by default; its trust
model, where data is stored, and how secrets are referenced (never written to
config) are documented in the
[Security and data](https://lossyrob.github.io/telex/concepts/security.html) guide.
Reports that depend on an already-compromised local user account, or on placing the
store or socket where other OS users can read it (explicitly called out as
out-of-model in that guide), are generally out of scope. When in doubt, report it
and let us assess.
