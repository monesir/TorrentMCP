"""Compare repeated status calls with one bounded SSH wait on a controlled job."""
import argparse
import base64
import json
from pathlib import Path
import subprocess
import sys
import time
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "skills/torrentx"))
from remote_download import call, validate

FIXTURE = r"""
$ErrorActionPreference = 'Stop'
$jobId = '__JOB__'
$job = Join-Path (Join-Path $env:LOCALAPPDATA 'TorrentXRemoteJobs') $jobId
if (Test-Path -LiteralPath $job) { throw 'Fixture ID already exists' }
[void][IO.Directory]::CreateDirectory($job)
$target = Join-Path $job 'fixture.bin'
$part = "$target.$jobId.part"
$receipt = Join-Path $job 'status.json'
$encoding = New-Object Text.UTF8Encoding($false)
function Save-TestReceipt([string]$state, [bool]$complete) {
    $json = [ordered]@{state=$state;completion_confirmed=$complete;process_id=$PID;total_bytes=8192;
        submissions=@(@{state=$state;target_path=$target;filename='fixture.bin';size_bytes=8192})} |
        ConvertTo-Json -Depth 8 -Compress
    [IO.File]::WriteAllText("$receipt.tmp", $json, $encoding)
    if ([IO.File]::Exists($receipt)) {
        [IO.File]::Replace("$receipt.tmp", $receipt, "$receipt.bak")
        [IO.File]::Delete("$receipt.bak")
    } else {
        [IO.File]::Move("$receipt.tmp", $receipt)
    }
}
[IO.File]::WriteAllBytes($part, [byte[]]::new(4096))
Save-TestReceipt 'downloading' $false
[Console]::WriteLine('READY')
Start-Sleep -Milliseconds __DELAY__
[IO.File]::WriteAllBytes($part, [byte[]]::new(8192))
[IO.File]::Move($part, $target)
Save-TestReceipt 'completed' $true
"""

def test_method(host, mode, delay):
    job = uuid.uuid4().hex
    source = FIXTURE.replace("__JOB__", job).replace("__DELAY__", str(delay))
    encoded = base64.b64encode(source.encode("utf-16-le")).decode()
    fixture = subprocess.Popen(
        ["ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", "-o", "ConnectTimeout=8",
         host, "powershell.exe", "-NoProfile", "-NonInteractive", "-EncodedCommand", encoded],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    try:
        assert fixture.stdout.readline().strip() == "READY", fixture.stderr.read()
        start = time.monotonic()
        calls = 0
        states = []
        if mode == "short_wait":
            pending = call(host, "status", job, {"wait_ms":500})
            assert pending["state"] == "downloading" and not pending["completion_confirmed"], pending
            assert pending["bytes_downloaded"] == 4096 and pending["download_speed_bps"] == 0, pending
            completed = call(host, "status", job, {"wait_ms":delay + 1000})
            assert completed["state"] == "completed" and completed["total_bytes"] == 8192, completed
            assert fixture.wait(timeout=5) == 0, fixture.stderr.read()
            return {"mode":mode,"calls":2,"bytes_at_deadline":4096,"bytes_at_completion":8192}
        while time.monotonic() - start < 30:
            value = call(host, "status", job, {"wait_ms":delay + 2000} if mode == "bounded" else None)
            calls += 1
            states.append(value["state"])
            if value["state"] == "completed":
                break
            assert mode != "bounded" and value["state"] in ("submitted", "downloading"), value
        elapsed = round((time.monotonic() - start) * 1000)
        assert value["completion_confirmed"] is True and value["total_bytes"] == 8192, value
        assert value["submissions"][0]["state"] == "completed"
        assert value["submissions"][0]["size_bytes"] == 8192
        assert fixture.wait(timeout=5) == 0, fixture.stderr.read()
        return {"mode":mode,"calls":calls,"ms":elapsed,"states":states,"bytes":8192,"fixture_job":job}
    finally:
        if fixture.poll() is None:
            fixture.terminate()
            fixture.wait(timeout=5)
        fixture.stdout.close()
        fixture.stderr.close()

def main():
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("--host", required=True)
    args.add_argument("--delay-ms", type=int, default=12_000)
    options = args.parse_args()
    validate(options.host, r"D:\fixture")
    if not 500 <= options.delay_ms <= 15_000:
        args.error("--delay-ms must be between 500 and 15000")
    results = [test_method(options.host, mode, options.delay_ms) for mode in ("immediate", "bounded", "short_wait")]
    print(json.dumps(results))

if __name__ == "__main__":
    main()
