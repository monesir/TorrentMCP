param(
    [Parameter(Mandatory)][string]$Destination,
    [Parameter(Mandatory)][string]$CacheDirectory
)
$ErrorActionPreference = 'Stop'
$version = 'v1.1.3'
$release = "https://github.com/windtf/wireproxy/releases/download/$version"
$archiveName = 'wireproxy_windows_amd64.tar.gz'
$archiveHash = 'bce041ea9fe0f8a3351301dcbe29cdf6a523bb25cf9c62f17ebb5699a8051d0f'
$executableHash = 'b176b561fd8bf15d828fcab484cfd5b4fb941cb9f61807901ca64b955af27e1f'
$licenseHash = '12e05cf70e2876d0cfd1c649e1c0032f82a370b365dcccd7d5a03feee17f2625'

function Assert-Hash([string]$Path, [string]$Expected) {
    if ((Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant() -ne $Expected) {
        throw "wireproxy integrity check failed for $([IO.Path]::GetFileName($Path))."
    }
}

function Get-PinnedFile([string]$Url, [string]$Path, [string]$Expected) {
    if (!(Test-Path -LiteralPath $Path)) {
        $partial = "$Path.$([Guid]::NewGuid().ToString('N')).partial"
        try {
            Invoke-WebRequest -UseBasicParsing $Url -OutFile $partial
            Assert-Hash $partial $Expected
            if (!(Test-Path -LiteralPath $Path)) {
                Move-Item -LiteralPath $partial -Destination $Path
            }
        } finally {
            if (Test-Path -LiteralPath $partial) { Remove-Item -LiteralPath $partial }
        }
    }
    Assert-Hash $Path $Expected
}

$cache = New-Item -ItemType Directory -Force -Path $CacheDirectory
$archive = Join-Path $cache.FullName $archiveName
$license = Join-Path $cache.FullName 'wireproxy-LICENSE'
Get-PinnedFile "$release/$archiveName" $archive $archiveHash
Get-PinnedFile "https://raw.githubusercontent.com/windtf/wireproxy/$version/LICENSE" $license $licenseHash

$runtime = New-Item -ItemType Directory -Path $Destination
& tar.exe -xf $archive -C $runtime.FullName wireproxy.exe
if ($LASTEXITCODE -ne 0) { throw 'wireproxy archive extraction failed.' }
$program = Join-Path $runtime.FullName 'wireproxy.exe'
Assert-Hash $program $executableHash
Copy-Item -LiteralPath $license -Destination (Join-Path $runtime.FullName 'LICENSE')
& $program -v | Out-Null
if ($LASTEXITCODE -ne 0) { throw 'Bundled wireproxy did not start.' }
[ordered]@{
    version = $version
    origin = "https://github.com/windtf/wireproxy/releases/tag/$version"
    archive_sha256 = $archiveHash
    executable_sha256 = $executableHash
    license_sha256 = $licenseHash
}
