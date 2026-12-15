$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# Verify Operator Station Authenticode signatures from the approved Artifact
# Signing profile. Usage: verify-station-windows.ps1 <file> [<file> ...]
$public = '1.3.6.1.4.1.311.97.1.0'
if ($env:PROFILE_EKU -notmatch '^1\.3\.6\.1\.4\.1\.311\.97\.(\d+\.){3,}\d+$') {
    throw 'Set AZURE_SIGNING_PROFILE_EKU to the full unique EKU of the approved Public Trust profile'
}
if ($args.Count -lt 1) { throw 'Name at least one file to verify' }
$kits = Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Windows Kits\10\bin'
$tool = Get-ChildItem "$kits\*\x64\signtool.exe" -File |
    Sort-Object { [version]$_.Directory.Parent.Name } -Descending | Select-Object -First 1
if (-not $tool) { throw 'No x64 Windows SDK SignTool found' }

foreach ($path in $args) {
    $file = (Resolve-Path -LiteralPath $path).Path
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
    "verified $(Split-Path -Leaf $file): $($sig.SignerCertificate.Subject)"
}
