param(
    [ValidateSet('preflight','submit','status','worker')][string]$Action,
    [ValidatePattern('^[a-f0-9]{32}$')][string]$JobId,
    $Request,
    [string]$WorkerSource
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$root = Join-Path $env:LOCALAPPDATA 'TorrentXRemoteJobs'
$job = Join-Path $root $JobId
$receipt = Join-Path $job 'status.json'
$pidPath = Join-Path $job 'worker.pid'
$inputPath = Join-Path $job 'input.json'
$utf8 = New-Object Text.UTF8Encoding($false)

function Output-Receipt($data) {
    ConvertTo-Json -InputObject $data -Depth 10 -Compress
}

function Save-Receipt($data) {
    $temporary = "$receipt.tmp"
    [IO.File]::WriteAllText($temporary, (Output-Receipt $data), $utf8)
    if ([IO.File]::Exists($receipt)) {
        $backup = "$receipt.bak"
        [IO.File]::Replace($temporary, $receipt, $backup)
        [IO.File]::Delete($backup)
    } else {
        [IO.File]::Move($temporary, $receipt)
    }
}

function Get-RemoteDirectory([string]$directory) {
    if ($directory -notmatch '^[A-Za-z]:[\\/]' -or $directory.Substring(2).Contains(':')) {
        throw 'Supply an absolute path on a local Windows drive'
    }
    $path = [IO.Path]::GetFullPath($directory)
    $drive = New-Object IO.DriveInfo([IO.Path]::GetPathRoot($path))
    if (-not $drive.IsReady) { throw 'Destination drive is disconnected or unavailable' }
    @{ path = $path; available_bytes = $drive.AvailableFreeSpace }
}

function Get-DownloadEngine {
    foreach ($name in @('aria2c.exe','curl.exe')) {
        $command = Get-Command $name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($command) {
            $client = if ($name -eq 'aria2c.exe') { 'aria2' } else { 'curl' }
            return @{ client = $client; executable = $command.Source }
        }
    }
    @{ client = 'powershell' }
}

function Invoke-Download($engine, [string]$url, [string]$part) {
    if ($engine.client -eq 'powershell') {
        Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $part
        return
    }
    if ($engine.client -eq 'aria2') {
        # aria2 uses per-item paths for input-file URLs. The system resolver
        # handles the host's IPv4/IPv6 routing without an extra DNS client.
        @($url, "  dir=$([IO.Path]::GetDirectoryName($part))", "  out=$([IO.Path]::GetFileName($part))") |
            & $engine.executable --no-conf --async-dns=false --input-file=- --follow-torrent=false --follow-metalink=false --file-allocation=none --auto-file-renaming=false --allow-overwrite=false --max-tries=3 --timeout=30 --summary-interval=0 --console-log-level=error *> $null
    } else {
        # Prevent curl config syntax from interpreting URL characters.
        $escaped = $url.Replace('\','\\').Replace('"','\"')
        "url = ""$escaped""" | & $engine.executable -q --config - --fail --silent --location --proto '=https' --proto-redir '=https' --connect-timeout 15 --retry 2 --output $part *> $null
    }
    if ($LASTEXITCODE -ne 0) { throw 'The selected downloader reported failure' }
}

if ($Action -eq 'status') {
    if (-not [IO.File]::Exists($receipt)) {
        Output-Receipt @{ state = 'remote_job_not_found'; completion_confirmed = $false }
        return
    }
    $result = [IO.File]::ReadAllText($receipt) | ConvertFrom-Json
    $workerId = $result.process_id
    if (-not $workerId -and [IO.File]::Exists($pidPath)) {
        $workerId = [IO.File]::ReadAllText($pidPath) -as [int]
    }
    if ($result.state -in @('submitted','downloading') -and $workerId -and
        -not (Get-Process -Id $workerId -ErrorAction SilentlyContinue)) {
        # The worker writes completion before it exits. Re-read to cover that race.
        $result = [IO.File]::ReadAllText($receipt) | ConvertFrom-Json
        if ($result.state -in @('submitted','downloading')) {
            $result.state = 'failed'
            $result | Add-Member -NotePropertyName error -NotePropertyValue @{code='remote_worker_stopped';message='Remote worker exited without reporting completion'}
        }
    }
    Output-Receipt $result
    return
}

if ($Action -eq 'preflight') {
    try {
        $directory = Get-RemoteDirectory $Request.directory
        $engine = Get-DownloadEngine
        Output-Receipt @{state='remote_ready'; client=$engine.client; available_bytes=$directory.available_bytes}
    } catch {
        Output-Receipt @{state='failed';error=@{code='remote_destination_unavailable';message='The destination drive or path is unavailable on the SSH host'}}
    }
    return
}

if ($Action -eq 'submit') {
    if ([IO.Directory]::Exists($job)) {
        if ([IO.File]::Exists($receipt)) { [IO.File]::ReadAllText($receipt) }
        else { Output-Receipt @{state='submission_unknown';completion_confirmed=$false} }
        return
    }
    $reason = 'remote_destination_unavailable'
    try {
        $directory = Get-RemoteDirectory $Request.directory
        $remaining = [decimal]$directory.available_bytes
        foreach ($file in $Request.files) {
            $target = Join-Path $directory.path $file.name
            if (Test-Path -LiteralPath $target) {
                $reason = 'remote_target_exists'
                throw 'Destination exists'
            }
            if ($file.size_bytes -gt 0) { $remaining -= [decimal]$file.size_bytes }
        }
        if ($remaining -lt 0) {
            $reason = 'remote_insufficient_space'
            throw 'Insufficient space'
        }
        [IO.Directory]::CreateDirectory($job) | Out-Null
        $worker = Join-Path $job 'worker.ps1'
        $powershell = Join-Path $PSHOME 'powershell.exe'
        [IO.File]::WriteAllText($worker, $WorkerSource, $utf8)
        [IO.File]::WriteAllText($inputPath, (Output-Receipt $Request), $utf8)
        $reason = 'remote_worker_launch_failed'
        Save-Receipt @{state='submitted';completion_confirmed=$false}
        $command = '"{0}" -NoProfile -NonInteractive -WindowStyle Hidden -File "{1}" -Action worker -JobId {2}' -f $powershell,$worker,$JobId
        $process = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{CommandLine=$command}
        if ($process.ReturnValue -ne 0 -or -not $process.ProcessId) { throw 'Worker launch failed' }
        try { [IO.File]::WriteAllText($pidPath, [string]$process.ProcessId, $utf8) } catch {}
        Output-Receipt @{state='submitted';process_id=$process.ProcessId;completion_confirmed=$false;monitoring='remote_status';evidence_source='remote_worker_acknowledgement'}
    } catch {
        $failure = @{state='failed';completion_confirmed=$false;error=@{code=$reason;message='The SSH host did not accept the download'}}
        if ([IO.Directory]::Exists($job)) {
            if ([IO.File]::Exists($inputPath)) { [IO.File]::Delete($inputPath) }
            Save-Receipt $failure
        }
        Output-Receipt $failure
    }
    return
}

$state = @{state='downloading';completion_confirmed=$false;process_id=$PID;submissions=@()}
try {
    try { $request = [IO.File]::ReadAllText($inputPath) | ConvertFrom-Json }
    finally { [IO.File]::Delete($inputPath) }
    $directory = Get-RemoteDirectory $request.directory
    $engine = Get-DownloadEngine
    [IO.Directory]::CreateDirectory($directory.path) | Out-Null
    $state.client = $engine.client
    foreach ($file in $request.files) {
        $target = Join-Path $directory.path $file.name
        $part = "$target.$JobId.part"
        $item = @{filename=$file.name;target_path=$target;state='downloading';client=$engine.client}
        $state.submissions += $item
        Save-Receipt $state
        if (Test-Path -LiteralPath $target) { throw 'Destination exists' }
        Invoke-Download $engine $file.url $part
        $length = (Get-Item -LiteralPath $part).Length
        if ($file.size_bytes -gt 0 -and $length -ne $file.size_bytes) { throw 'Downloaded size mismatch' }
        [IO.File]::Move($part, $target)
        $item.state = 'completed'
        $item.size_bytes = $length
    }
    $state.state = 'completed'
    $state.completion_confirmed = $true
} catch {
    if ($item -and $item.state -eq 'downloading') { $item.state = 'failed' }
    $state.state = 'failed'
    $state.error = @{code='remote_download_failed';message='The remote downloader failed, or the destination or file size did not match'}
}
Save-Receipt $state
