[CmdletBinding(DefaultParameterSetName='Profile')]
param(
    [Parameter(Mandatory)][ValidateNotNullOrEmpty()][string[]]$Address,
    [Parameter(Mandatory, ParameterSetName='Profile')][ValidateNotNullOrEmpty()][string]$Backend,
    [Parameter(Mandatory, ParameterSetName='SQLite')][ValidateNotNullOrEmpty()][string]$Database,
    [string]$InstallRoot = $(if ($env:TELEX_INSTALL_ROOT) { $env:TELEX_INSTALL_ROOT } else { Join-Path $env:LOCALAPPDATA 'telex' }),
    [string]$ConfigPath = $(if ($env:TELEX_STATION_CONFIG) { $env:TELEX_STATION_CONFIG } else { Join-Path $env:LOCALAPPDATA 'TelexStation\station.toml' }),
    [ValidateNotNullOrEmpty()][string]$Responsibility = 'operator-station',
    [switch]$NoNotifications
)
$ErrorActionPreference = 'Stop'
function Quote-Toml([string]$Value) {
    if ($Value -match '[\x00-\x1f\x7f]') { throw 'Control characters are not allowed in configuration values.' }
    return '"' + $Value.Replace('\','\\').Replace('"','\"') + '"'
}
foreach ($p in @($InstallRoot,$ConfigPath)) {
    if (![IO.Path]::IsPathFullyQualified($p)) { throw "Use an absolute path: $p" }
}
if (!(Test-Path -LiteralPath (Join-Path $InstallRoot 'current') -PathType Leaf)) {
    throw "No installed Telex current selector under $InstallRoot. Install a supported versioned Telex release first."
}
if ($PSCmdlet.ParameterSetName -eq 'SQLite') {
    if (![IO.Path]::IsPathFullyQualified($Database)) { throw 'Use an absolute SQLite path.' }
    $store = 'database = ' + (Quote-Toml $Database)
} else {
    $store = 'backend = ' + (Quote-Toml $Backend)
}
$quoted = foreach ($a in $Address) {
    if ([string]::IsNullOrWhiteSpace($a) -or $a.Trim() -ne $a) { throw 'Select exact nonempty addresses.' }
    Quote-Toml $a
}
$lines = @(
    ('install_root = ' + (Quote-Toml $InstallRoot)),
    ('responsibility = ' + (Quote-Toml $Responsibility)),
    ('addresses = [' + ($quoted -join ', ') + ']'),
    $store,
    'history_limit = 200',
    ('notifications = ' + (!$NoNotifications).ToString().ToLowerInvariant())
)
[IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($ConfigPath)) | Out-Null
$bytes = [Text.UTF8Encoding]::new($false).GetBytes(($lines -join "`n") + "`n")
# CreateNew refuses to replace a working Station's deployment choices.
$file = [IO.File]::Open($ConfigPath,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None)
try { $file.Write($bytes,0,$bytes.Length); $file.Flush($true) } finally { $file.Dispose() }
Write-Output "Created $ConfigPath. Start Telex Station; check Health before sending."
