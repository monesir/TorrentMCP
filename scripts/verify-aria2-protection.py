"""Exercise actual Windows aria2 and Defender with harmless loopback downloads."""

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
import threading
import uuid


PAYLOAD = b"fLaC" + bytes(256)


class Fixture(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Length", str(len(PAYLOAD)))
        self.end_headers()
        self.wfile.write(PAYLOAD)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for argument in ("program", "aria2", "output"):
        parser.add_argument("--" + argument, type=Path, required=True)
    args = parser.parse_args()
    root = args.output.resolve()
    root.mkdir()
    with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        results = {}
        try:
            for name, policy in (("sample.flac", "allowed"), ("sample.zip", "held")):
                target = root / name
                job = uuid.uuid4().hex
                url = f"http://127.0.0.1:{server.server_port}/file"
                subprocess.run(
                    [str(args.program.resolve()), "aria2-worker", str(root), job,
                     str(target), str(args.aria2.resolve()), "--", "-d", str(root),
                     "-o", name, url],
                    check=True, timeout=150,
                )
                report = json.loads((root / "torrentx-aria2" / f"{job}.json").read_text())
                evidence = report["download_protection"]
                assert evidence["policy"] == policy, report
                assert evidence["verdict"] == "no_threat_reported", report
                if policy == "allowed":
                    assert evidence["published_identity_verified"]
                    assert target.read_bytes() == PAYLOAD
                else:
                    assert not target.exists()
                results[name] = evidence
            assert not list(root.glob(".torrentx-aria2-*"))
        finally:
            server.shutdown()
            thread.join()
    print(json.dumps(results))


if __name__ == "__main__":
    main()
