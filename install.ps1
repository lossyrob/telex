<#
.SYNOPSIS
  Install telex from GitHub Releases.

  irm https://raw.githubusercontent.com/lossyrob/telex/main/install.ps1 | iex

  Environment variables:
    TELEX_INSTALL_ROOT versioned install root (default: $env:LOCALAPPDATA\telex)
    TELEX_INSTALL_DIR  legacy override; if it ends in \bin, its parent is used as TELEX_INSTALL_ROOT
    TELEX_VERSION      version tag to install (default: latest)
    TELEX_NO_MODIFY_PATH set to 1 to leave the persistent user PATH unchanged
    TELEX_UPGRADE_API_BASE / TELEX_UPGRADE_DOWNLOAD_BASE
                       trusted release mirror overrides (default: GitHub)
    GITHUB_TOKEN       optional, raises GitHub API rate limits
#>
$ErrorActionPreference = 'Stop'

$repo = 'lossyrob/telex'
$apiBase = if ($env:TELEX_UPGRADE_API_BASE) { $env:TELEX_UPGRADE_API_BASE.TrimEnd('/') } else { 'https://api.github.com' }
$downloadBase = if ($env:TELEX_UPGRADE_DOWNLOAD_BASE) { $env:TELEX_UPGRADE_DOWNLOAD_BASE.TrimEnd('/') } else { 'https://github.com' }
$installRoot = if ($env:TELEX_INSTALL_ROOT) {
    $env:TELEX_INSTALL_ROOT
} elseif ($env:TELEX_INSTALL_DIR) {
    if ((Split-Path -Leaf $env:TELEX_INSTALL_DIR) -eq 'bin') {
        Split-Path -Parent $env:TELEX_INSTALL_DIR
    } else {
        $env:TELEX_INSTALL_DIR
    }
} else {
    Join-Path $env:LOCALAPPDATA 'telex'
}
$binDir = Join-Path $installRoot 'bin'

if (Test-Path -LiteralPath (Join-Path $installRoot 'managed-entry.json')) {
    throw 'This installation has a managed service record. Inspect telex --json service status and use the managed upgrade path, not install.ps1.'
}

$arch = $env:PROCESSOR_ARCHITECTURE
switch ($arch) {
    'AMD64' { $target = 'x86_64-pc-windows-msvc' }
    'ARM64' { $target = 'aarch64-pc-windows-msvc' }
    default {
        throw "no prebuilt Windows binary for $arch yet - install with: cargo install --git https://github.com/$repo --features entra"
    }
}

$headers = @{ 'User-Agent' = 'telex-install' }
if ($env:GITHUB_TOKEN) { $headers['Authorization'] = "Bearer $($env:GITHUB_TOKEN)" }

# Resolve the version tag.
$tag = $env:TELEX_VERSION
if (-not $tag) {
    $rel = Invoke-RestMethod -Headers $headers "$apiBase/repos/$repo/releases/latest"
    $tag = $rel.tag_name
    if (-not $tag) { throw 'could not determine the latest release tag (is a release published?)' }
}

$asset = "telex-$tag-$target.zip"
$url = "$downloadBase/$repo/releases/download/$tag/$asset"

$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("telex-install-" + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
try {
    Write-Host "Downloading $asset ..."
    $zip = Join-Path $tmp $asset
    Invoke-WebRequest -Headers $headers -Uri $url -OutFile $zip

    $sumFile = "$zip.sha256"
    Invoke-WebRequest -Headers $headers -Uri "$url.sha256" -OutFile $sumFile -ErrorAction Stop
    $expected = ((Get-Content $sumFile -Raw).Trim() -split '\s+')[0].ToLower()
    $actual = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
    if ($expected -ne $actual) { throw "checksum mismatch for $asset" }
    Write-Host 'Checksum OK.'

    Expand-Archive -Path $zip -DestinationPath $tmp -Force
    $payload = Join-Path $tmp 'telex.exe'
    $probe = & $payload --json version --root $installRoot
    if ($LASTEXITCODE -in -1073741515, 3221225781) {
        throw "Windows could not load a required DLL (0xC0000135). If VCRUNTIME140.dll is missing, install or repair the Microsoft Visual C++ v14 Redistributable for $arch, then retry: https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist"
    }
    if ($LASTEXITCODE -ne 0) { throw "downloaded Telex metadata probe failed (exit $LASTEXITCODE)" }
    $metadata = $probe | ConvertFrom-Json
    $bundled = $null -ne $metadata.version.install.PSObject.Properties['current_watcher']
    if ($bundled) {
        foreach ($member in @('telex.exe', 'telex-watcher.exe', 'bundle.json')) {
            if (-not (Test-Path -LiteralPath (Join-Path $tmp $member) -PathType Leaf)) {
                throw "incomplete release bundle: missing $member"
            }
        }
    }
    $source = if ($bundled) { $tmp } else { $payload }
    & $payload --json upgrade --from $source --version $tag --root $installRoot --force | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "downloaded telex $tag could not run the versioned installer; install a newer release or use cargo install"
    }

    Write-Host ""
    Write-Host "Installed telex $tag under $installRoot"
    Write-Host "Launcher: $binDir\telex.exe"
    if ($bundled) {
        Write-Host "Watcher files: $installRoot\versions\$tag\watcher\telex-watcher.exe"
        Write-Host "Watcher runtime setup/cutover remains explicit; see the Watcher installation guide."
    } else {
        Write-Host 'Legacy release: Telex only; no Watcher bundle installed.'
    }

    # Add to the user PATH if it is not already there.
    if ($env:TELEX_NO_MODIFY_PATH -ne '1') {
        $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        if (($userPath -split ';') -notcontains $binDir) {
            [Environment]::SetEnvironmentVariable('Path', "$userPath;$binDir", 'User')
            Write-Host "Added $binDir to your user PATH (restart your terminal to pick it up)."
        }
    } else {
        Write-Host "User PATH unchanged (TELEX_NO_MODIFY_PATH=1)."
    }
    Write-Host "Next:  telex skill"
    Write-Host "Copilot plugin marketplace:"
    Write-Host "  copilot plugin marketplace add lossyrob/telex#$tag"
    Write-Host "  copilot plugin install telex@telex"
}
finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
