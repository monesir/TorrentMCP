"""Submit selected HTTPS files to a Windows SSH host. Provider credentials stay local."""
import base64
import gzip
import hashlib
from ipaddress import IPv6Address
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
from urllib.parse import unquote, urlsplit

from runtime_config import config_dir, read_json, safe_filename, write_json

MAX_SUBTITLE_BYTES = 1024 * 1024
SUBTITLE_EXTENSIONS = {".srt", ".ass", ".ssa", ".vtt"}


def selected_manifest_path(request):
    paths = request.get("selection", {}).get("paths", [])
    if request.get("download", {}).get("remote_host") and len(paths) == 1:
        return paths[0]
    return None


def prepare_subtitle(path):
    from download_execution import ExecutionError
    source = Path(path)
    extension = source.suffix.lower()
    if not source.is_absolute() or extension not in SUBTITLE_EXTENSIONS or not source.is_file():
        raise ExecutionError("Supply an absolute path to an existing SRT, ASS, SSA or VTT file")
    with source.open("rb") as stream:
        content = stream.read(MAX_SUBTITLE_BYTES + 1)
    if not content or len(content) > MAX_SUBTITLE_BYTES:
        raise ExecutionError("The remote subtitle must contain between 1 byte and 1 MiB")
    return {"extension":extension, "size_bytes":len(content),
            "data":base64.b64encode(content).decode("ascii"),
            "sha256":hashlib.sha256(content).hexdigest()}


def validate(alias, directory):
    if not isinstance(alias, str):
        raise ValueError("remote_host must be an SSH alias, hostname or IP address")
    user, separator, host = alias.rpartition("@")
    valid_host = re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,252}", host)
    if not valid_host and ":" in host and "%" not in host:
        try:
            IPv6Address(host)
            valid_host = True
        except ValueError:
            pass
    if not valid_host or (separator and not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9._-]{0,63}", user)):
        raise ValueError("remote_host must be an SSH alias, hostname or IP address, optionally preceded by user@")
    if not isinstance(directory, str) or not re.match(r"^[A-Za-z]:[\\/]", directory):
        raise ValueError("Remote downloads require an absolute Windows output_dir")


# The shell sees only a fixed command. Script and data travel on SSH stdin.
BOOTSTRAP = """
$ErrorActionPreference='Stop'
[Console]::OutputEncoding=[Text.Encoding]::UTF8
$count=[int][Console]::ReadLine()
if ($count -lt 1 -or $count -gt 20480) { throw 'Invalid request length' }
$encoded=New-Object Text.StringBuilder
for ($i=0; $i -lt $count; $i++) {
    $line=[Console]::ReadLine()
    if (-not $line) { throw 'Incomplete request' }
    [void]$encoded.Append($line)
}
$bytes=[Convert]::FromBase64String($encoded.ToString())
$memory=New-Object IO.MemoryStream(,$bytes)
$gzip=New-Object IO.Compression.GzipStream($memory,[IO.Compression.CompressionMode]::Decompress)
$reader=New-Object IO.StreamReader($gzip,[Text.Encoding]::UTF8)
try { $message=$reader.ReadToEnd() | ConvertFrom-Json } finally { $reader.Dispose() }
& ([scriptblock]::Create($message.script)) -Action $message.action -JobId $message.job_id -Request $message.request -WorkerSource $message.script
"""


def call(alias, action, job_id, request=None):
    from download_execution import ExecutionError
    script = Path(__file__).with_suffix(".ps1").read_text(encoding="utf-8")
    payload = base64.b64encode(gzip.compress(json.dumps(
        dict(script=script, action=action, job_id=job_id, request=request)
    ).encode())).decode()
    # Short lines also work with Windows OpenSSH sessions launched via Git Bash.
    chunks = [payload[index:index + 768] for index in range(0, len(payload), 768)]
    payload = "\n".join([str(len(chunks)), *chunks, ""])
    encoded = base64.b64encode(BOOTSTRAP.encode("utf-16-le")).decode()
    wait_ms = (request or {}).get("wait_ms", 0) if action in ("status", "submit") else 0
    if type(wait_ms) is not int or not 0 <= wait_ms <= 20_000:
        raise ValueError("wait_ms must be 0..20000")
    for timeout in (10, 15) if action == "preflight" else (25 + wait_ms / 1000,):
        try:
            response = subprocess.run(
                ["ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes",
                 "-o", "ConnectTimeout=8", "-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=2", alias,
                 "powershell.exe", "-NoLogo", "-NoProfile", "-NonInteractive", "-EncodedCommand", encoded],
                input=payload, encoding="utf-8", errors="replace", capture_output=True, timeout=timeout,
                creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            )
            if response.returncode == 0:
                receipt = json.loads(response.stdout.lstrip("\ufeff"))
                if isinstance(receipt, dict) and receipt.get("state"):
                    return receipt
        except (OSError, subprocess.TimeoutExpired, ValueError):
            pass
    if action == "status":
        return {"state": "remote_unreachable", "completion_confirmed": False}
    if action == "submit":
        return {"state": "submission_unknown", "reason": "Check execution_status before retrying",
                "completion_confirmed": False}
    raise ExecutionError("Could not reach the Windows SSH host with non-interactive authentication and a trusted host key")


def preflight(options, job_id):
    return call(options["remote_host"], "preflight", job_id, {"directory": options["output_dir"]})


def submit(files, options, job_id, *, subtitle=None):
    from download_execution import ExecutionError
    batch = []
    for file in files:
        link = urlsplit(file["url"])
        if link.scheme != "https" or not link.hostname or link.username or link.password:
            raise ExecutionError("Remote file delivery requires an HTTPS link")
        if any(ord(c) < 32 for c in file["url"]):
            raise ExecutionError("Invalid remote download link")
        name = file.get("name") or unquote(link.path.rsplit("/", 1)[-1])
        if not name:
            raise ExecutionError("Supply a filename for the selected remote download")
        name = safe_filename(name).rstrip(". ")
        stem = name.split(".")[0].rstrip().upper()
        if (not name or any(ord(c) < 32 for c in name)
                or re.fullmatch(r"CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|(?:COM|LPT)[1-9¹²³]", stem)):
            raise ExecutionError("Invalid Windows download filename")
        batch.append({"name": name, "url": file["url"], "size_bytes": file.get("size_bytes")})
    if not batch or len({f["name"].casefold() for f in batch}) != len(batch):
        raise ExecutionError("Remote file targets must be unique")
    request = {"directory": options["output_dir"], "files": batch}
    if subtitle is not None:
        if len(batch) != 1:
            raise ExecutionError("A remote subtitle belongs to exactly one selected media file")
        request["subtitle"] = subtitle
    if "remote_expected_sha256" in options:
        digest = options["remote_expected_sha256"]
        if len(batch) != 1 or not isinstance(digest, str) or not re.fullmatch(r"[0-9a-fA-F]{64}", digest):
            raise ExecutionError("Remote integrity verification requires exactly one file and a SHA-256 digest")
        request["expected_sha256"] = digest.lower()
    if options.get("remote_wait_ms"):
        request["wait_ms"] = options["remote_wait_ms"]
    return {"remote_host": options["remote_host"], **call(
        options["remote_host"], "submit", job_id, request,
    )}


def schedule_wait(request, transfer, job_id, record_path, *, subtitle=None):
    """Hand an already added transfer to a detached local coordinator."""
    from download_watch import LaunchUncertain, detached

    options = request["download"]
    pending = {**transfer, "job_id": job_id, "remote_host": options["remote_host"],
               "remote_auto_wait": True, "monitoring": "remote_status",
               "completion_confirmed": False, "deadline_at": time.time() + 24 * 3600}
    # Persist a transfer ID and selection only. The original magnet and
    # any temporary links are unnecessary for the handoff.
    manifest = record_path.with_suffix(".remote-wait")
    continued = {"reference": {"kind": "provider_transfer", "service": "torbox", "id": transfer["transfer_id"]},
                 "selection": request.get("selection", {}), "download": options}
    if subtitle is not None:
        continued["download"] = {key:value for key,value in options.items() if key != "remote_subtitle_path"}
    selected_path = selected_manifest_path(request)
    write_json(manifest, {"request": continued, "record_path": str(record_path.resolve()),
                          "config": str(config_dir().resolve()), "pending": pending, "subtitle": subtitle})
    write_json(record_path, {"operation": "download", "result": pending, "remote_selected_path": selected_path})
    bootstrap = ("import runpy,sys;from pathlib import Path;p=sys.argv[1];"
                 "sys.path.insert(0,str(Path(p).parent));sys.argv=[p,sys.argv[2]];"
                 "runpy.run_path(p,run_name='__main__')")
    try:
        detached([sys.executable, "-c", bootstrap, str(Path(__file__).resolve()), str(manifest.resolve())])
    except LaunchUncertain:
        return {**pending, "worker_acknowledgement": "unknown"}
    except Exception:
        manifest.unlink(missing_ok=True)
        raise
    return pending


def provider_poll_intervals(wait_ms):
    # Leave time within an explicitly requested wait for the remote handoff.
    # After two possible early checks, restore the usual 20-second cadence.
    previous = 0
    for at in (3, 9, 20):
        if at == 20 or wait_ms >= (at + 2) * 1000:
            yield at - previous
            previous = at
    while True:
        yield 20


def wait_for_provider(manifest):
    data = read_json(manifest)
    os.environ["TORRENTX_CONFIG_DIR"] = data["config"]
    record = Path(data["record_path"])
    pending = data["pending"]
    request = data["request"]
    import debrid_manager as manager
    from download_execution import ExecutionError, ProviderError, read_transfer, submit as execute_download

    result = pending
    failures = 0
    intervals = provider_poll_intervals(request["download"].get("remote_wait_ms", 0))
    try:
        while time.time() < pending["deadline_at"]:
            try:
                transfer = read_transfer(manager, pending["transfer_id"], "torbox")
                if transfer["state"] == "provider_ready":
                    result = execute_download(request, manager, pending["job_id"], ready_transfer=transfer,
                                              subtitle=data.get("subtitle"))
                    if result["state"] != "waiting_provider":
                        break
                failures = 0
            except (ExecutionError, ProviderError):
                failures += 1
                if failures >= 3:
                    raise
                intervals = provider_poll_intervals(0)
                time.sleep(30)
                continue
            time.sleep(next(intervals))
        else:
            result = {"state": "failed", "error": {"code": "remote_provider_timeout"}}
    except Exception:
        result = {"state": "failed", "error": {"code": "remote_provider_handoff_failed"}}
    finally:
        # Preserve the original provider identity even when launching the
        # remote worker failed, so recovery never needs a second magnet add.
        finished = {**pending, **result, "remote_auto_wait": False}
        write_json(record, {"operation": "download", "result": finished,
                            "remote_selected_path": selected_manifest_path(request)})
        manifest.unlink(missing_ok=True)


if __name__ == "__main__":
    wait_for_provider(Path(sys.argv[1]))
