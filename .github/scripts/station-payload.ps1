# Check an Operator Station signing input without executing it: the directory
# holds exactly the named files and each is an x64 PE image. Prints
# name=sha256 lines and, under GitHub Actions, records them as `hashes`.
# Usage: station-payload.ps1 <directory> <name> [<name> ...]
param(
    [Parameter(Mandatory)] [string] $Directory,
    [Parameter(Mandatory, ValueFromRemainingArguments)] [string[]] $Names
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$root = (Resolve-Path -LiteralPath $Directory).Path
$actual = @(Get-ChildItem -LiteralPath $root -Force | ForEach-Object Name | Sort-Object)
$expected = @($Names | Sort-Object)
if (($actual -join '|') -cne ($expected -join '|')) {
    throw "Unexpected signing input in ${root}: found [$($actual -join ', ')], expected [$($expected -join ', ')]"
}
$lines = foreach ($name in $Names) {
    $item = Get-Item -LiteralPath (Join-Path $root $name) -Force
    if ($item.PSIsContainer -or $item.LinkType) { throw "Invalid payload path: $($item.FullName)" }
    $stream = [IO.File]::OpenRead($item.FullName)
    try {
        $reader = [IO.BinaryReader]::new($stream)
        if ($reader.ReadUInt16() -ne 0x5A4D) { throw "Invalid DOS header: $name" }
        $stream.Position = 60
        $stream.Position = $reader.ReadUInt32()
        if ($reader.ReadUInt32() -ne 0x00004550 -or $reader.ReadUInt16() -ne 0x8664) {
            throw "Not an x64 PE image: $name"
        }
    } finally { $stream.Dispose() }
    "$name=$((Get-FileHash -LiteralPath $item.FullName -Algorithm SHA256).Hash.ToLowerInvariant())"
}
$lines
if ($env:GITHUB_OUTPUT) {
    "hashes=$($lines -join ';')" | Out-File -FilePath $env:GITHUB_OUTPUT -Append -Encoding utf8
}
