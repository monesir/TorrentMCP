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
$wgcfVersion = '2.3.1'
$wgcfRelease = "https://github.com/ViRb3/wgcf/releases"
$wgcfAsset = "wgcf_${wgcfVersion}_windows_amd64.exe"
$wgcfHash = 'e222fd9443d7cb3264d825a3e86967797fc9c938507c5d93e3cc21e4aed11dcc'
$wgcfLicenseHash = '6f59111d0cb4d443c0cda4b85932c1f93a32137e31903b24877899e44e5d4a07'

function Assert-Hash([string]$Path, [string]$Expected) {
    if ((Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant() -ne $Expected) {
        throw "Search runtime integrity check failed for $([IO.Path]::GetFileName($Path))."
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
$wgcf = Join-Path $cache.FullName $wgcfAsset
$wgcfLicense = Join-Path $cache.FullName 'wgcf-LICENSE'
Get-PinnedFile "$release/$archiveName" $archive $archiveHash
Get-PinnedFile "https://raw.githubusercontent.com/windtf/wireproxy/$version/LICENSE" $license $licenseHash
Get-PinnedFile "$wgcfRelease/download/v$wgcfVersion/$wgcfAsset" $wgcf $wgcfHash
Get-PinnedFile "https://raw.githubusercontent.com/ViRb3/wgcf/v$wgcfVersion/LICENSE" $wgcfLicense $wgcfLicenseHash

$runtime = New-Item -ItemType Directory -Path $Destination
& tar.exe -xf $archive -C $runtime.FullName wireproxy.exe
if ($LASTEXITCODE -ne 0) { throw 'wireproxy archive extraction failed.' }
$program = Join-Path $runtime.FullName 'wireproxy.exe'
Assert-Hash $program $executableHash
Copy-Item -LiteralPath $license -Destination (Join-Path $runtime.FullName 'LICENSE')
Copy-Item -LiteralPath $wgcf -Destination (Join-Path $runtime.FullName 'wgcf.exe')
Copy-Item -LiteralPath $wgcfLicense -Destination (Join-Path $runtime.FullName 'wgcf-LICENSE')
& $program -v | Out-Null
if ($LASTEXITCODE -ne 0) { throw 'Bundled wireproxy did not start.' }
& (Join-Path $runtime.FullName 'wgcf.exe') --help | Out-Null
if ($LASTEXITCODE -ne 0) { throw 'Bundled wgcf did not start.' }
[ordered]@{
    wireproxy = [ordered]@{
        version = $version
        origin = "https://github.com/windtf/wireproxy/releases/tag/$version"
        archive_sha256 = $archiveHash
        executable_sha256 = $executableHash
        license_sha256 = $licenseHash
    }
    wgcf = [ordered]@{
        version = "v$wgcfVersion"
        origin = "$wgcfRelease/tag/v$wgcfVersion"
        executable_sha256 = $wgcfHash
        license_sha256 = $wgcfLicenseHash
    }
}
