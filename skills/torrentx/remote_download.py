"""Submit selected HTTPS files to a Windows SSH host. Provider credentials stay local."""
import base64
import gzip
from ipaddress import IPv6Address
import json
from pathlib import Path
import re
import subprocess
from urllib.parse import unquote, urlsplit

from runtime_config import safe_filename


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
$bytes=[Convert]::FromBase64String([Console]::ReadLine())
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
    ).encode())).decode() + "\n"
    encoded = base64.b64encode(BOOTSTRAP.encode("utf-16-le")).decode()
    try:
        response = subprocess.run(
            ["ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes",
             "-o", "ConnectTimeout=8", "-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=2", alias,
             "powershell.exe", "-NoLogo", "-NoProfile", "-NonInteractive", "-EncodedCommand", encoded],
            input=payload, encoding="utf-8", errors="replace", capture_output=True, timeout=25,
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


def submit(files, options, job_id):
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
    return {"remote_host": options["remote_host"], **call(
        options["remote_host"], "submit", job_id, {"directory": options["output_dir"], "files": batch},
    )}
