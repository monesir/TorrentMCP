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

function Read-ReceiptText {
    # Allow the worker to replace the snapshot while an SSH reader holds
    # the old file open. The opened handle still reads one complete receipt.
    $sharing = [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete
    $stream = [IO.File]::Open($receipt, [IO.FileMode]::Open, [IO.FileAccess]::Read, $sharing)
    $reader = New-Object IO.StreamReader($stream, [Text.Encoding]::UTF8)
    try { $reader.ReadToEnd() } finally { $reader.Dispose() }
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

function Get-SubtitleTarget($plan, [string]$directory) {
    if ($null -eq $plan.subtitle) { return }
    if ($plan.files.Count -ne 1 -or $plan.subtitle.extension -cnotin @('.srt','.ass','.ssa','.vtt') -or
        $plan.subtitle.size_bytes -lt 1 -or $plan.subtitle.size_bytes -gt 1048576 -or
        $plan.subtitle.sha256 -notmatch '\A[0-9a-f]{64}\z') {
        throw 'Invalid subtitle attachment'
    }
    $mediaName = $plan.files[0].name
    $name = [IO.Path]::GetFileNameWithoutExtension($mediaName) + $plan.subtitle.extension
    if ($name -ieq $mediaName) { throw 'Subtitle target is the media target' }
    return Join-Path $directory $name
}

function Get-HttpMetadata([string]$url) {
    try {
        $http = [Net.HttpWebRequest]::Create($url)
        $http.Method = 'HEAD'
        $http.Timeout = 5000
        $response = $http.GetResponse()
        try {
            $tag = $response.Headers['ETag']
            if ($tag -notmatch '^"[^\x00-\x1f"]*"$') { $tag = $null }
            @{ etag=$tag; length=$response.ContentLength }
        } finally { $response.Dispose() }
    } catch { @{} }
}

function Read-PartialLength([string]$part) {
    if ([IO.File]::Exists($part)) { return [int64](Get-Item -LiteralPath $part).Length }
    return [int64]0
}

function Assert-RegularPath([string]$path) {
    while ($path) {
        if ((Test-Path -LiteralPath $path) -and
            ([IO.File]::GetAttributes($path) -band [IO.FileAttributes]::ReparsePoint)) {
            throw 'Download paths cannot contain junctions or symbolic links'
        }
        $path = [IO.Path]::GetDirectoryName($path)
    }
}

function Get-DefenderVerdict([string]$path) {
    $platform = Join-Path $env:ProgramData 'Microsoft\Windows Defender\Platform'
    $program = Get-ChildItem -LiteralPath $platform -Directory -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match '^\d+\.\d+\.\d+\.\d+-\d+$' } |
        Sort-Object { [version]($_.Name.Split('-')[0]) }, { [int]($_.Name.Split('-')[1]) } -Descending |
        ForEach-Object { Join-Path $_.FullName 'MpCmdRun.exe' } |
        Where-Object { [IO.File]::Exists($_) } | Select-Object -First 1
    if (-not $program) { $program = Join-Path $env:ProgramFiles 'Windows Defender\MpCmdRun.exe' }
    if (-not [IO.File]::Exists($program)) { return 'unavailable' }
    $process = New-Object Diagnostics.Process
    try {
        $process.StartInfo.FileName = $program
        $process.StartInfo.Arguments = '-Scan -ScanType 3 -DisableRemediation -File "' + $path + '"'
        $process.StartInfo.UseShellExecute = $false
        $process.StartInfo.CreateNoWindow = $true
        $process.StartInfo.RedirectStandardOutput = $true
        $process.StartInfo.RedirectStandardError = $true
        if (-not $process.Start()) { return 'unavailable' }
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit(120000)) {
            try { $process.Kill() } catch {}
            return 'timed_out'
        }
        if (-not $stdout.Wait(1000) -or -not $stderr.Wait(1000) -or $stdout.Result.Length -gt 16384) {
            return 'inconclusive'
        }
        $lines = $stdout.Result -split '\r?\n' | ForEach-Object { $_.Trim() }
        if ($lines -match '^(Threat detected:|Threat Name:)') { return 'detected' }
        if ($process.ExitCode -eq 0 -and $lines -ccontains 'Scan finished.' -and
            $lines -contains "Scanning $path found no threats.") { return 'no_threat_reported' }
        return 'inconclusive'
    } catch {
        return 'inconclusive'
    } finally {
        $process.Dispose()
    }
}

function Publish-ScannedFile([string]$part, [string]$target, [int64]$size, [string]$digest) {
    Assert-RegularPath $part
    Assert-RegularPath $target
    $timer = [Diagnostics.Stopwatch]::StartNew()
    $result = @{engine='microsoft_defender';verdict='inconclusive';policy='held'}
    $stream = $null
    try {
        $stream = [IO.File]::Open($part, 'Open', 'Read', 'Read')
        if ($stream.Length -ne $size -or $size -lt 1) { throw 'Staging size mismatch' }
        if ($digest) {
            $sha256 = [Security.Cryptography.SHA256]::Create()
            try { $actual = [BitConverter]::ToString($sha256.ComputeHash($stream)).Replace('-','') }
            finally { $sha256.Dispose() }
            if ($actual -ine $digest) { $result.reason = 'integrity_mismatch'; return $result }
            $stream.Position = 0
        }
        $head = [byte[]]::new(8)
        $count = $stream.Read($head, 0, $head.Length)
        $prefix = [BitConverter]::ToString($head, 0, $count)
        $extension = [IO.Path]::GetExtension($target.TrimEnd(' ', '.')).ToLowerInvariant()
        $executable = $extension -in @('.exe','.dll','.msi','.scr','.com','.bat','.cmd','.ps1','.vbs','.js','.lnk','.hta','.pif','.reg','.url','.jar','.apk','.sh','.py') -or
            $prefix -match '^(4D-5A|7F-45-4C-46|23-21|D0-CF-11-E0)'
        $archive = $extension -in @('.zip','.7z','.rar','.iso','.tar','.gz','.epub') -or
            $prefix -match '^(50-4B-03-04|52-61-72-21|37-7A-BC-AF-27-1C)'
        $result.file_class = if ($executable) { 'executable_or_script' } elseif ($archive) { 'archive' } else { 'unclassified' }
        $result.verdict = Get-DefenderVerdict $part
        if ($executable -or $result.verdict -eq 'detected') { $result.policy = 'blocked' }
        elseif (-not $archive -and $result.verdict -eq 'no_threat_reported') {
            Assert-RegularPath $target
            New-Item -ItemType HardLink -Path $target -Target $part -ErrorAction Stop | Out-Null
            $result.policy = 'allowed'
            $result.published_identity_verified = $true
        }
    } catch {
        $result.reason = 'publication_unverified'
    } finally {
        if ($stream) { $stream.Dispose() }
        $result.elapsed_ms = $timer.ElapsedMilliseconds
    }
    return $result
}

function Receive-WithPowerShell([string]$url, [string]$part, [string]$tag) {
    $offset = Read-PartialLength $part
    $http = [Net.HttpWebRequest]::Create($url)
    $http.Timeout = 30000
    $http.ReadWriteTimeout = 30000
    if ($offset -gt 0) {
        $http.AddRange($offset)
        $http.Headers['If-Range'] = $tag
    }
    $response = $http.GetResponse()
    try {
        if ($offset -gt 0 -and ([int]$response.StatusCode -ne 206 -or
            $response.Headers['Content-Range'] -notmatch ('^bytes ' + $offset + '-\d+/\d+$'))) {
            throw 'Server did not accept the requested byte range'
        }
        if ($tag -and $response.Headers['ETag'] -cne $tag) { throw 'HTTP representation changed' }
        $mode = if ($offset -gt 0) { [IO.FileMode]::Append } else { [IO.FileMode]::Create }
        $file = [IO.File]::Open($part, $mode, [IO.FileAccess]::Write, [IO.FileShare]::Read)
        try {
            $stream = $response.GetResponseStream()
            try { $stream.CopyTo($file) } finally { $stream.Dispose() }
        } finally { $file.Dispose() }
        if ($response.ContentLength -ge 0 -and (Read-PartialLength $part) -ne ($offset + $response.ContentLength)) {
            throw 'Incomplete HTTP response'
        }
    } finally { $response.Dispose() }
}

function Invoke-Download($engine, [string]$url, [string]$part, [string]$tag) {
    if ($engine.client -eq 'powershell') {
        Receive-WithPowerShell $url $part $tag
        return
    }
    if ($engine.client -eq 'aria2') {
        # aria2 uses per-item paths for input-file URLs. The system resolver
        # handles the host's IPv4/IPv6 routing without an extra DNS client.
        $lines = @($url, "  dir=$([IO.Path]::GetDirectoryName($part))", "  out=$([IO.Path]::GetFileName($part))")
        if ($tag) { $lines += "  header=If-Match: $tag" }
        $lines | & $engine.executable --no-conf --async-dns=false --input-file=- --follow-torrent=false --follow-metalink=false --file-allocation=none --split=1 --continue=true --auto-file-renaming=false --allow-overwrite=false --max-tries=1 --timeout=30 --summary-interval=0 --console-log-level=error *> $null
    } else {
        # Prevent curl config syntax from interpreting URL characters.
        $escaped = $url.Replace('\','\\').Replace('"','\"')
        $config = @("url = ""$escaped""")
        $options = @()
        if ($tag) {
            $escapedTag = $tag.Replace('\','\\').Replace('"','\"')
            $config += "header = ""If-Match: $escapedTag"""
        }
        if ((Read-PartialLength $part) -gt 0) {
            $options += @('--continue-at', '-')
            if ($tag) { $config += "header = ""If-Range: $escapedTag""" }
        }
        $config | & $engine.executable -q --config - --fail --silent --location --proto '=https' --proto-redir '=https' --connect-timeout 15 @options --output $part *> $null
    }
    if ($LASTEXITCODE -ne 0) { throw 'The selected downloader reported failure' }
}

function Receive-File($engine, [string]$url, [string]$part, $metadata, [int64]$expected) {
    for ($attempt = 0; $attempt -lt 3; $attempt++) {
        if ($attempt -gt 0 -and (-not $metadata.etag -or $attempt -eq 2)) {
            # Restart if the representation cannot be bound to a strong ETag,
            # or the server rejected the previous attempt to resume by range.
            [IO.File]::Delete($part)
            [IO.File]::Delete("$part.aria2")
        }
        try {
            Invoke-Download $engine $url $part $metadata.etag
            $length = Read-PartialLength $part
            if (-not [IO.File]::Exists($part) -or ($expected -gt 0 -and $length -ne $expected)) {
                throw 'Downloaded size does not match'
            }
            return $length
        } catch {
            if ($attempt -eq 2) { throw }
            Start-Sleep -Seconds 1
        }
    }
}

function Get-TransferBytes($result) {
    $bytes = [int64]0
    foreach ($item in $result.submissions) {
        if ($item.state -eq 'completed') { $bytes += [int64]$item.size_bytes }
        elseif ($item.state -eq 'downloading') { $bytes += Read-PartialLength "$($item.target_path).$JobId.part" }
    }
    return $bytes
}

function Read-WorkerReceipt {
    if (-not [IO.File]::Exists($receipt)) {
        return [PSCustomObject]@{state='remote_job_not_found';completion_confirmed=$false}
    }
    $result = (Read-ReceiptText) | ConvertFrom-Json
    $workerId = $result.process_id
    if (-not $workerId -and [IO.File]::Exists($pidPath)) {
        $workerId = [IO.File]::ReadAllText($pidPath) -as [int]
    }
    if ($result.state -in @('submitted','downloading') -and $workerId -and
        -not (Get-Process -Id $workerId -ErrorAction SilentlyContinue)) {
        # The worker writes completion before it exits. Re-read to cover that race.
        $result = (Read-ReceiptText) | ConvertFrom-Json
        if ($result.state -in @('submitted','downloading')) {
            $result.state = 'failed'
            $result | Add-Member -Force -NotePropertyName error -NotePropertyValue @{code='remote_worker_stopped';message='Remote worker exited without reporting completion'}
        }
    }
    return $result
}

function Wait-WorkerReceipt([int]$requestedWait) {
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    $result = Read-WorkerReceipt
    if ($requestedWait -eq 0 -and $result.state -eq 'downloading') { $requestedWait = 350 }
    $sample = $null
    $before = [int64]0
    $interval = if ($Request.wait_ms -gt 0) { 250 } else { 350 }
    while ($result.state -in @('submitted','downloading')) {
        $remaining = $requestedWait - [int]$deadline.ElapsedMilliseconds
        if ($remaining -le 0) { break }
        if ($remaining -le $interval -and $result.state -eq 'downloading') {
            $before = Get-TransferBytes $result
            $sample = [Diagnostics.Stopwatch]::StartNew()
        }
        Start-Sleep -Milliseconds ([Math]::Min($remaining, $interval))
        $result = Read-WorkerReceipt
    }
    if ($result.state -eq 'downloading') {
        $now = Get-TransferBytes $result
        $result | Add-Member -Force -NotePropertyName bytes_downloaded -NotePropertyValue $now
        if ($null -ne $sample -and $sample.Elapsed.TotalSeconds -gt 0) {
            $result | Add-Member -Force -NotePropertyName download_speed_bps -NotePropertyValue ([int64][Math]::Max(0, ($now - $before) / $sample.Elapsed.TotalSeconds))
        }
    }
    return $result
}

if ($Action -eq 'status' -or $Action -eq 'submit') {
    $requestedWait = if ($null -eq $Request.wait_ms) { 0 } else { [int]$Request.wait_ms }
    if ($requestedWait -lt 0 -or $requestedWait -gt 20000) { throw 'Invalid status wait' }
}

if ($Action -eq 'status') {
    Output-Receipt (Wait-WorkerReceipt $requestedWait)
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
        if ($requestedWait -gt 0 -and [IO.File]::Exists($receipt)) {
            Output-Receipt (Wait-WorkerReceipt $requestedWait)
        }
        elseif ([IO.File]::Exists($receipt)) { Read-ReceiptText }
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
        $subtitleTarget = Get-SubtitleTarget $Request $directory.path
        if ($subtitleTarget) {
            if (Test-Path -LiteralPath $subtitleTarget) {
                $reason = 'remote_subtitle_target_exists'
                throw 'Subtitle destination exists'
            }
            $remaining -= [decimal]$Request.subtitle.size_bytes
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
        $accepted = @{state='submitted';process_id=$process.ProcessId;completion_confirmed=$false;monitoring='remote_status';evidence_source='remote_worker_acknowledgement'}
    } catch {
        $failure = @{state='failed';completion_confirmed=$false;error=@{code=$reason;message='The SSH host did not accept the download'}}
        if ([IO.Directory]::Exists($job)) {
            if ([IO.File]::Exists($inputPath)) { [IO.File]::Delete($inputPath) }
            Save-Receipt $failure
        }
        Output-Receipt $failure
        return
    }
    if ($requestedWait -gt 0) {
        # A failed read after launch must not overwrite the worker's receipt.
        try { Output-Receipt (Wait-WorkerReceipt $requestedWait) }
        catch { Output-Receipt $accepted }
    } else {
        Output-Receipt $accepted
    }
    return
}

$state = @{state='downloading';completion_confirmed=$false;process_id=$PID;submissions=@();total_bytes=0}
$failureCode = 'remote_download_failed'
$failureMessage = 'The remote downloader failed, or the destination or file size did not match'
$subtitlePart = $null
$stagedDownload = $null
try {
    try { $request = [IO.File]::ReadAllText($inputPath) | ConvertFrom-Json }
    finally { [IO.File]::Delete($inputPath) }
    if ($null -ne $request.expected_sha256 -and
        ($request.files.Count -ne 1 -or $request.expected_sha256 -notmatch '^[0-9a-fA-F]{64}$')) {
        throw 'Invalid integrity check'
    }
    $directory = Get-RemoteDirectory $request.directory
    $subtitleTarget = Get-SubtitleTarget $request $directory.path
    $engine = Get-DownloadEngine
    Assert-RegularPath $directory.path
    [IO.Directory]::CreateDirectory($directory.path) | Out-Null
    Assert-RegularPath $directory.path
    $state.client = $engine.client
    foreach ($file in $request.files) {
        if ($file.size_bytes -gt 0 -and $null -ne $state.total_bytes) { $state.total_bytes += [int64]$file.size_bytes }
        else { $state.total_bytes = $null }
    }
    foreach ($file in $request.files) {
        if ([IO.Path]::GetFileName($file.name) -cne $file.name -or $file.name -match '[:\x00-\x1f]' -or
            $file.name.EndsWith('.') -or $file.name.EndsWith(' ')) { throw 'Unsafe filename' }
        $target = Join-Path $directory.path $file.name
        $part = "$target.$JobId.part"
        $item = @{filename=$file.name;target_path=$target;state='downloading';client=$engine.client}
        $state.submissions += $item
        Save-Receipt $state
        Assert-RegularPath $part
        Assert-RegularPath "$part.aria2"
        if (Test-Path -LiteralPath $target) { throw 'Destination exists' }
        $metadata = Get-HttpMetadata $file.url
        $expected = if ($file.size_bytes -gt 0) { [int64]$file.size_bytes } else { [int64]$metadata.length }
        if ($request.files.Count -eq 1 -and $expected -gt 0) {
            $state.total_bytes = $expected
            Save-Receipt $state
        }
        $length = Receive-File $engine $file.url $part $metadata $expected
        $stagedDownload = $part
        if ($subtitleTarget) {
            $subtitleBytes = [Convert]::FromBase64String($request.subtitle.data)
            if ($subtitleBytes.Length -ne $request.subtitle.size_bytes) { throw 'Subtitle size mismatch' }
            $sha256 = [Security.Cryptography.SHA256]::Create()
            try { $subtitleHash = [BitConverter]::ToString($sha256.ComputeHash($subtitleBytes)).Replace('-','') }
            finally { $sha256.Dispose() }
            if ($subtitleHash -ine $request.subtitle.sha256) { throw 'Subtitle integrity mismatch' }
            $subtitleTemporary = "$subtitleTarget.$JobId.part"
            $stream = [IO.File]::Open($subtitleTemporary, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
            $subtitlePart = $subtitleTemporary
            try {
                $stream.Write($subtitleBytes, 0, $subtitleBytes.Length)
            } finally { $stream.Dispose() }
        }
        $item.download_protection = Publish-ScannedFile $part $target $length $request.expected_sha256
        if ($item.download_protection.policy -ne 'allowed') {
            [void]$item.Remove('target_path')
            $failureCode = if ($item.download_protection.reason -eq 'integrity_mismatch') { 'remote_integrity_mismatch' } else { 'remote_download_protection_failed' }
            $failureMessage = 'The remote file did not pass the publication checks'
            throw 'Publication stopped'
        }
        [IO.File]::Delete($part)
        $stagedDownload = $null
        $item.state = 'completed'
        $item.size_bytes = $length
        if ($request.expected_sha256) {
            $item.integrity_verified = $true
            $state.integrity_verified = $true
        }
        if ($subtitleTarget) {
            $failureCode = 'remote_subtitle_publish_failed'
            $failureMessage = 'The media completed, but the subtitle destination could not be published'
            $subtitleProtection = Publish-ScannedFile $subtitlePart $subtitleTarget $subtitleBytes.Length $subtitleHash
            $state.subtitle = @{state='failed';download_protection=$subtitleProtection}
            if ($subtitleProtection.policy -ne 'allowed') { throw 'Subtitle publication stopped' }
            [IO.File]::Delete($subtitlePart)
            $subtitlePart = $null
            $state.subtitle = @{state='completed';target_path=$subtitleTarget;
                                size_bytes=$subtitleBytes.Length;integrity_verified=$true;download_protection=$subtitleProtection}
        }
    }
    $state.state = 'completed'
    $state.completion_confirmed = $true
    $state.bytes_downloaded = Get-TransferBytes $state
    $state.total_bytes = $state.bytes_downloaded
} catch {
    if ($item -and $item.state -eq 'downloading') { $item.state = 'failed' }
    $state.state = if ($failureCode -eq 'remote_subtitle_publish_failed') { 'partial' } else { 'failed' }
    $state.error = @{code=$failureCode;message=$failureMessage}
} finally {
    if ($stagedDownload) {
        try { [IO.File]::Delete($stagedDownload) } catch {}
    }
    if ($subtitlePart) {
        try { [IO.File]::Delete($subtitlePart) } catch {}
    }
}
Save-Receipt $state
