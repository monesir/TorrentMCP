"""Run the detached Windows remote download worker against a loopback fixture."""

import argparse
import base64
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
import threading
import uuid

PAYLOAD = b"fLaC" + bytes(256)
SUBTITLE = b"1\r\n00:00:00,000 --> 00:00:01,000\r\nControlled fixture\r\n"


class Fixture(BaseHTTPRequestHandler):
    def do_HEAD(self):
        self.send_response(200)
        self.send_header("Content-Length", str(len(PAYLOAD)))
        self.end_headers()

    def do_GET(self):
        self.do_HEAD()
        self.wfile.write(PAYLOAD)


def invoke(worker, request, job):
    message = base64.b64encode(json.dumps(request).encode()).decode()
    source = (
        "$ErrorActionPreference='Stop'; "
        f"$worker=[IO.File]::ReadAllText('{str(worker).replace(chr(39), chr(39)*2)}'); "
        f"$request=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{message}')) | ConvertFrom-Json; "
        f"& ([scriptblock]::Create($worker)) -Action submit -JobId {job} -Request $request -WorkerSource $worker"
    )
    encoded = base64.b64encode(source.encode("utf-16-le")).decode()
    result = subprocess.run(
        ["powershell.exe", "-NoProfile", "-NonInteractive", "-EncodedCommand", encoded],
        capture_output=True, check=True, timeout=35,
    )
    return json.loads(result.stdout)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    options = parser.parse_args()
    root = options.output.resolve()
    root.mkdir()
    with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            results = []
            for name, digest, state, code in (
                ("sample.flac", hashlib.sha256(PAYLOAD).hexdigest(), "completed", None),
                ("sample.zip", None, "failed", "remote_download_protection_failed"),
                ("incorrect.flac", "0" * 64, "failed", "remote_integrity_mismatch"),
            ):
                payload = {"directory": str(root), "wait_ms": 20_000, "files": [{
                    "url": f"http://127.0.0.1:{server.server_port}/file",
                    "name": name, "size_bytes": len(PAYLOAD),
                }]}
                if digest:
                    payload["expected_sha256"] = digest
                if state == "completed":
                    payload["subtitle"] = {"extension": ".srt", "size_bytes": len(SUBTITLE),
                                           "sha256": hashlib.sha256(SUBTITLE).hexdigest(),
                                           "data": base64.b64encode(SUBTITLE).decode()}
                result = invoke(options.worker.resolve(), payload, uuid.uuid4().hex)
                assert result["state"] == state, result
                if code:
                    assert result["error"]["code"] == code and not (root / name).exists(), result
                    assert "target_path" not in result["submissions"][0], result
                else:
                    assert result["completion_confirmed"] and (root / name).read_bytes() == PAYLOAD
                    assert result["submissions"][0]["download_protection"]["published_identity_verified"], result
                    assert result["subtitle"]["download_protection"]["published_identity_verified"], result
                    assert (root / "sample.srt").read_bytes() == SUBTITLE
                results.append(result)
            assert not list(root.glob("*.part"))
            print(json.dumps(results))
        finally:
            server.shutdown()
            thread.join()


if __name__ == "__main__":
    main()
