# Read the Station program out of an NSIS setup without running the setup.
# With -Destination, copy the embedded telex-station.exe there. With -Expected,
# require the embedded program to be byte-identical to that file.
# Usage: station-setup-payload.ps1 <setup> (-Destination <dir> | -Expected <file>)
param(
    [Parameter(Mandatory, Position = 0)] [string] $Setup,
    [string] $Destination,
    [string] $Expected
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if ([string]::IsNullOrEmpty($Destination) -eq [string]::IsNullOrEmpty($Expected)) {
    throw 'Pass exactly one of -Destination or -Expected'
}
$sevenZip = (Get-Command 7z -ErrorAction SilentlyContinue)?.Source
if (-not $sevenZip) { $sevenZip = Join-Path $env:ProgramFiles '7-Zip\7z.exe' }
if (-not (Test-Path -LiteralPath $sevenZip)) { throw '7-Zip is required to inspect the NSIS payload' }

$setupPath = (Resolve-Path -LiteralPath $Setup).Path
$entries = @(& $sevenZip l -ba -slt $setupPath | Where-Object { $_ -like 'Path = *' } |
    ForEach-Object { $_.Substring(7) })
if ($LASTEXITCODE -ne 0) { throw "7-Zip could not list $setupPath" }
$programs = @($entries | Where-Object { $_ -ieq 'telex-station.exe' })
if ($programs.Count -ne 1) { throw "Expected exactly one root telex-station.exe in the setup, found $($programs.Count)" }

$work = Join-Path ([IO.Path]::GetTempPath()) ("station-setup-" + [guid]::NewGuid().ToString('n'))
New-Item -ItemType Directory $work | Out-Null
try {
    & $sevenZip x -y -bso0 -bsp0 "-o$work" $setupPath 'telex-station.exe' | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "7-Zip could not extract the Station program from $setupPath" }
    $embedded = Join-Path $work 'telex-station.exe'
    $hash = (Get-FileHash -LiteralPath $embedded -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($Expected) {
        $want = (Get-FileHash -LiteralPath $Expected -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($hash -ne $want) { throw "Setup embeds telex-station.exe $hash, expected $want" }
        "setup embeds the expected program: $hash"
    } else {
        New-Item -ItemType Directory $Destination -Force | Out-Null
        Copy-Item -LiteralPath $embedded -Destination (Join-Path $Destination 'telex-station.exe')
        "extracted embedded program: $hash"
    }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
