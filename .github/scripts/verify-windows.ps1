$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# Azure rotates the leaf daily. Match the durable profile-specific EKU in
# addition to the Public Trust marker, not a shared issuer or leaf thumbprint.
$public = '1.3.6.1.4.1.311.97.1.0'
if ($env:PROFILE_EKU -notmatch '^1\.3\.6\.1\.4\.1\.311\.97\.(\d+\.){3,}\d+$') {
    throw 'Set AZURE_SIGNING_PROFILE_EKU to the full unique EKU of the approved Public Trust profile'
}
$kits = Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Windows Kits\10\bin'
$tool = Get-ChildItem "$kits\*\x64\signtool.exe" -File |
    Sort-Object { [version]$_.Directory.Parent.Name } -Descending | Select-Object -First 1
if (-not $tool) { throw 'No x64 Windows SDK SignTool found' }

$architectures = if ($env:X64_ONLY -ceq 'true') { 'x86_64' } else { 'aarch64','x86_64' }
foreach ($arch in $architectures) {
    foreach ($name in 'telex.exe','telex-watcher.exe') {
        $file = (Resolve-Path -LiteralPath "inputs\unsigned-$arch-pc-windows-msvc\$name").Path
        & $tool.FullName verify /pa /all /tw $file
        # SignTool returns 2 on warnings, including a missing timestamp.
        if ($LASTEXITCODE -ne 0) { throw "SignTool verification failed for $file" }
        $sig = Get-AuthenticodeSignature -LiteralPath $file
        if ($sig.Status -ne 'Valid' -or $sig.SignatureType -ne 'Authenticode' -or
            -not $sig.TimeStamperCertificate) {
            throw "Expected a valid embedded timestamped signature for $file"
        }
        $eku = $sig.SignerCertificate.Extensions['2.5.29.37'].EnhancedKeyUsages.Value
        if ($public -notin $eku -or $env:PROFILE_EKU -notin $eku) {
            throw "Unexpected Artifact Signing profile for $file"
        }
    }
}
