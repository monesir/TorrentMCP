<#
.SYNOPSIS
    Run the verified Windows portable installer or set up an existing bundle.
.EXAMPLE
    .\install.ps1 -BundlePath 'D:\TorrentX\portable' -Yes
#>
[CmdletBinding()]
param(
    [string]$BundlePath,
    [switch]$Yes
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
    throw 'TorrentX portable bundles currently support Windows x64 only.'
}

$setupArguments = @('setup')
if ($Yes) { $setupArguments += '--yes' }

if ($BundlePath) {
    $bundle = (Resolve-Path -LiteralPath $BundlePath -ErrorAction Stop).Path
    foreach ($relative in @('torrentx.exe', 'resources/sources.json', 'runtime/python.exe',
            'runtime/media/ffprobe.exe', 'runtime/torrent/rqbit.exe', 'skills/torrentx/SKILL.md')) {
        if (-not (Test-Path -LiteralPath (Join-Path $bundle $relative) -PathType Leaf)) {
            throw "Incomplete portable bundle: missing $relative"
        }
    }
    & (Join-Path $bundle 'torrentx.exe') @setupArguments
} else {
    $launcher = Join-Path $PSScriptRoot 'npm/bin/torrentx.js'
    if (-not (Test-Path -LiteralPath $launcher -PathType Leaf)) {
        throw 'Run this script from the repository, or supply -BundlePath for a complete portable bundle.'
    }
    $node = Get-Command node -ErrorAction SilentlyContinue
    if (-not $node) {
        throw 'Node.js is required for release installation. Alternatively, download the portable bundle and supply -BundlePath.'
    }
    & $node.Source $launcher @setupArguments
}
if ($LASTEXITCODE -ne 0) {
    throw "TorrentX setup failed with exit code $LASTEXITCODE."
}
