"""Serve the live TorrentX chat-card preview on loopback."""

import argparse
import base64
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit


ROOT = Path(__file__).resolve().parent.parent
CARD = ROOT / "src" / "mcp_dashboard.html"
PREVIEW = ROOT / "scripts" / "dashboard-preview.html"
FAMILY = Path(os.environ.get("TORRENTX_DASHBOARD_FONT_DIR") or Path.home() / "Downloads/Thmanyah-Font-Family")
FONT_DIR = FAMILY / "thmanyah typeface/thmanyahsans/woff2"
FONTS = [(FONT_DIR / f"thmanyahsans-{name}.woff2", weight) for name, weight in (("Regular", 400), ("Bold", 700))]
MAX_FONT_SIZE = 256 * 1024


def card_html():
    fonts = []
    for path, weight in FONTS:
        try:
            with path.open("rb") as stream:
                data = stream.read(MAX_FONT_SIZE + 1)
        except OSError:
            continue
        if len(data) <= MAX_FONT_SIZE and data.startswith(b"wOF2"):
            fonts.append({"weight": weight, "bytes": base64.b64encode(data).decode("ascii")})
    return CARD.read_text(encoding="utf-8").replace("[]; // local Thmanyah", json.dumps(fonts) + ";")


def revision():
    stamps = []
    for path in (CARD, *(path for path, _ in FONTS)):
        try:
            stamps.append(path.stat().st_mtime_ns)
        except OSError:
            stamps.append(None)
    return json.dumps(stamps)


class PreviewRequest(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.headers.get("Host") != f"127.0.0.1:{self.server.server_port}":
            self.send_error(400)
            return
        path = urlsplit(self.path).path
        if path == "/":
            content = PREVIEW.read_bytes()
        elif path == "/card":
            content = card_html().encode("utf-8")
        elif path == "/revision":
            content = revision().encode("utf-8")
        else:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", "application/json; charset=utf-8" if path == "/revision" else "text/html; charset=utf-8")
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        if path == "/card":
            self.send_header("Content-Security-Policy", "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'")
        self.send_header("Content-Length", str(len(content)))
        self.end_headers()
        self.wfile.write(content)

    def log_message(self, *_):
        pass


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=8766)
    args = parser.parse_args()
    with ThreadingHTTPServer(("127.0.0.1", args.port), PreviewRequest) as server:
        print(f"http://127.0.0.1:{server.server_port}/", flush=True)
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass


if __name__ == "__main__":
    main()
