"""Controlled end-to-end check: real rqbit seeder, local tracker, CLI, and ffprobe.

No third-party media is used. All generated files, requests and responses are retained.
Usage: python scripts/verify-torrent-workflow.py --program ... --rqbit ... --ffmpeg ... --ffprobe ... --output NEW_DIRECTORY
"""
import argparse
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import threading
import time
from urllib.parse import urlencode, urlsplit, parse_qs
from urllib.request import Request, urlopen
from zipfile import ZipFile


def bencode(value):
    if isinstance(value, int):
        return b"i" + str(value).encode() + b"e"
    if isinstance(value, str):
        value = value.encode()
    if isinstance(value, bytes):
        return str(len(value)).encode() + b":" + value
    if isinstance(value, list):
        return b"l" + b"".join(bencode(v) for v in value) + b"e"
    return b"d" + b"".join(bencode(k) + bencode(value[k]) for k in sorted(value)) + b"e"


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]

def verify_selected_download(args, output, seed, catalog, selected, fixture_name="E01.mkv"):
    destination = output / ("book-download" if fixture_name.endswith(".epub") else "download")
    destination.mkdir()
    environment = dict(os.environ, TORRENTX_CONFIG_DIR=str(output / "download-profile"))
    command = [str(args.program.resolve()), "--assets", str(args.assets.resolve()),
               "--python", "missing-python", "--torrent-cache", str(output / "sessions")]
    if not args.bundled_runtime:
        command += ["--rqbit", str(args.rqbit.resolve()), "--ffprobe", str(args.ffprobe.resolve())]
    command.append("mcp")

    def call(tool, arguments):
        with subprocess.Popen(command, env=environment, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              encoding="utf-8", creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0)) as proc:
            deadline = threading.Timer(35, proc.kill)
            deadline.start()
            try:
                def exchange(i, method, params):
                    proc.stdin.write(json.dumps({"jsonrpc":"2.0","id":i,"method":method,"params":params})+"\n")
                    proc.stdin.flush()
                    reply = json.loads(proc.stdout.readline())
                    assert reply["id"] == i, reply
                    return reply["result"]
                exchange(1,"initialize",{"protocolVersion":"2025-06-18","capabilities":{},
                                        "clientInfo":{"name":"selected-download-test","version":"1"}})
                reply = exchange(2,"tools/call",{"name":tool,"arguments":arguments})
                return reply.get("structuredContent") or json.loads(reply["content"][0]["text"])
            finally:
                deadline.cancel()
                proc.stdin.close()
                proc.wait(timeout=8)

    if fixture_name.endswith(".epub"):
        listing = call("torrent_files", {"reference": catalog["resolved_reference"],
                                        "book_filter": {"formats": ["epub"], "isbn": "9780141439518"}})
        files = listing["result"]["torrent"]["files"]
        assert [file["id"] for file in files] == [selected["id"]], listing

    request = {"reference":{"kind":"torrent_file","torrent":catalog["resolved_reference"],
                            "info_hash_v1":catalog["info_hash_v1"],"file_id":selected["id"]},
               "download":{"output_dir":str(destination)}}
    def wait(submitted):
        assert submitted["state"] == "scheduled", submitted
        end = time.monotonic() + 40
        while True:
            receipt = call("execution_status", {"job_id":submitted["job_id"],"wait_ms":1000})
            if receipt["state"] not in ("scheduled", "running", "downloading"):
                return receipt
            assert time.monotonic() < end, receipt

    completed = wait(call("download", request))
    assert completed["state"] == "completed" and completed["completion_confirmed"], completed
    actual = Path(completed["target_path"])
    assert actual.read_bytes() == (seed / fixture_name).read_bytes()
    assert completed["sha256"] == hashlib.sha256(actual.read_bytes()).hexdigest()
    assert completed["bytes_downloaded"] == selected["size_bytes"]
    files = [path for path in destination.rglob("*") if path.is_file()
             and not (path.name.startswith(".torrentx-") and path.suffix == ".lock")]
    assert [path.name for path in files] == [actual.name], files
    if fixture_name.endswith(".epub"):
        inspected = call("books", {"action": "inspect", "path": str(actual)})
        assert inspected["format"] == "epub" and inspected["complete"] is None, inspected
        assert inspected["evidence"]["titles"] == ["TorrentX test book"], inspected
        assert inspected["evidence"]["spine_items"] == 1, inspected
        reference = output / "book-reference.txt"
        reference.write_text("Test   text", encoding="utf-8")
        comparison = call("books", {"action": "compare_text", "path": str(actual),
                                    "reference": {"kind": "local", "path": str(reference)}})
        assert comparison["verdict"] == "same_normalized_text", comparison
    collision = wait(call("download", request))
    assert collision["state"] == "failed" and collision["error"]["code"] == "destination_exists", collision
    wrong = {**request,"reference":{**request["reference"],"info_hash_v1":"0"*40}}
    rejected = wait(call("download", wrong))
    assert rejected["state"] == "failed" and rejected["error"]["code"] == "torrent_identity_mismatch", rejected
    return {"file_id":selected["id"],"byte_identical":True,"no_other_media":True,
            "survived_mcp_restart":True,"wrong_hash_rejected":True,"overwrite_rejected":True}


def main():
    parser = argparse.ArgumentParser()
    for arg in ("program", "rqbit", "ffmpeg", "ffprobe", "output"):
        parser.add_argument("--" + arg, type=Path, required=True)
    parser.add_argument("--bundled-runtime", action="store_true", help="Exercise the executable's default bundled runtime discovery")
    parser.add_argument("--subtitles", action="store_true", help="Also verify selective sidecar download and overwrite protection")
    parser.add_argument("--exact-episode", action="store_true", help="Compare the one-call episode selector with explicit file inspection")
    parser.add_argument("--books", action="store_true", help="Verify ebook filtering, exact download and local inspection")
    parser.add_argument("--selected-download", action="store_true", help="Download a single selected file through the native Windows MCP worker")
    parser.add_argument("--assets", type=Path, default=Path(__file__).resolve().parents[1] / "resources")
    args = parser.parse_args()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    seed = output / "seed"
    seed.mkdir()
    for lang in ("en", "ar"):
        (output / (lang + ".srt")).write_text("1\n00:00:00,000 --> 00:00:01,500\n" + ("Sample subtitle" if lang == "en" else "ترجمة تجريبية") + "\n", encoding="utf-8")
    command = [str(args.ffmpeg.resolve()), "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=160x90:rate=24:duration=2",
               "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=2", "-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000:duration=2",
               "-i", str(output / "en.srt"), "-i", str(output / "ar.srt"), "-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:s", "-map", "4:s",
               "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac", "-c:s", "srt", "-metadata:s:a:0", "language=eng", "-metadata:s:a:1", "language=ara",
               "-metadata:s:s:0", "language=eng", "-metadata:s:s:1", "language=ara", str(seed / "E01.mkv")]
    subprocess.run(command, check=True, timeout=30, capture_output=True)
    subprocess.run([str(args.ffmpeg.resolve()), "-hide_banner", "-loglevel", "error", "-i", str(seed / "E01.mkv"), "-map", "0", "-c", "copy", "-metadata", "comment=" + "x"*4096, str(seed / "E02.mkv")], check=True, timeout=30, capture_output=True)
    subprocess.run([str(args.ffmpeg.resolve()), "-hide_banner", "-loglevel", "error", "-i", str(seed / "E01.mkv"), "-map", "0:v", "-map", "0:a:0", "-map", "0:s:0", "-c", "copy", str(seed / "E03.mkv")], check=True, timeout=30, capture_output=True)
    (seed / "readme.txt").write_text("Controlled fixture only", encoding="utf-8")
    names = ["E01.mkv", "E02.mkv", "E03.mkv", "readme.txt"]
    if args.subtitles:
        for lang in ("ar", "en"):
            name = "E01." + lang + ".srt"
            (seed / name).write_bytes((output / (lang + ".srt")).read_bytes())
            names.append(name)
    book_name = "TorrentX test book 9780141439518.epub"
    if args.books:
        with ZipFile(seed / book_name, "w") as book:
            book.writestr("mimetype", "application/epub+zip")
            book.writestr("META-INF/container.xml", """<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
                <rootfiles><rootfile full-path="book.opf" media-type="application/oebps-package+xml"/></rootfiles>
                </container>""")
            book.writestr("book.opf", """<package xmlns="http://www.idpf.org/2007/opf" xmlns:dc="http://purl.org/dc/elements/1.1/"
                version="3.0" unique-identifier="book"><metadata><dc:title>TorrentX test book</dc:title>
                <dc:identifier id="book">urn:isbn:9780141439518</dc:identifier><dc:language>en</dc:language>
                </metadata><manifest><item id="chapter" href="chapter.xhtml" media-type="application/xhtml+xml"/>
                </manifest><spine><itemref idref="chapter"/></spine></package>""")
            book.writestr("chapter.xhtml", '<html xmlns="http://www.w3.org/1999/xhtml"><body>Test text</body></html>')
        names.append(book_name)
    content = b"".join((seed / n).read_bytes() for n in names)
    info = {"name": "Fixture", "piece length": 65536, "pieces": b"".join(hashlib.sha1(content[i:i+65536]).digest() for i in range(0, len(content), 65536)),
            "private": 0, "files": [{"length": (seed / n).stat().st_size, "path": [n]} for n in names]}
    info_hash = hashlib.sha1(bencode(info)).hexdigest()
    peer_port, api_port = port(), port()
    requests = []
    torrent_bytes = b""

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            parsed = urlsplit(self.path)
            requests.append({"method": "GET", "path": parsed.path})
            if parsed.path == "/announce":
                response = bencode({"interval": 1, "complete": 1, "incomplete": 0, "peers": socket.inet_aton("127.0.0.1") + struct.pack("!H", peer_port)})
            elif parsed.path == "/fixture.torrent":
                response = torrent_bytes
            else:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)

        def do_POST(self):
            body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            requests.append({"method": "POST", "path": self.path, "body": body.decode()})
            if self.path != "/fixture.torrent" or parse_qs(body.decode()) != {"id": ["fixture"]}:
                self.send_error(400)
                return
            self.send_response(200)
            self.send_header("Content-Length", str(len(torrent_bytes)))
            self.end_headers()
            self.wfile.write(torrent_bytes)

    http = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    http.daemon_threads = True
    origin = "http://127.0.0.1:" + str(http.server_port)
    torrent_bytes = bencode({"announce": origin + "/announce", "info": info})
    (output / "fixture.torrent").write_bytes(torrent_bytes)
    threading.Thread(target=http.serve_forever, daemon=True).start()
    log = (output / "seeder.log").open("wb")
    flags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
    seeder = subprocess.Popen([str(args.rqbit.resolve()), "-v", "debug", "--http-api-listen-addr", f"127.0.0.1:{api_port}", "--listen-port", str(peer_port),
                              "--disable-dht", "--disable-upnp-port-forward", "--disable-lsd", "server", "start", "--disable-persistence", str(seed)], stdout=log, stderr=log, creationflags=flags)
    api = f"http://127.0.0.1:{api_port}"
    summary = {"info_hash_v1": info_hash, "seeder_stopped": False, "checks": []}

    def service_request(path, data=None):
        with urlopen(Request(api + path, data=data, headers={"Content-Type": "application/x-bittorrent"}), timeout=10) as response:
            return json.load(response)

    def agent(name, request, inspection_cache="inspection-cache"):
        (output / (name + "-request.json")).write_text(json.dumps(request, ensure_ascii=False, indent=2), encoding="utf-8")
        started = time.perf_counter()
        command = [str(args.program.resolve()), "--assets", "missing-assets", "--python", "missing-python", "--torrent-cache", str(output / "sessions")]
        if not args.bundled_runtime:
            command += ["--rqbit", str(args.rqbit.resolve()), "--ffprobe", str(args.ffprobe.resolve())]
        command += ["agent"]
        # A crashed CLI can leave a downloader holding inherited pipe handles.
        # Files preserve the real crash/status instead of communicate() hanging
        # until that downloader exits.
        stdout_path = output / (name + ".json")
        stderr_path = output / (name + ".stderr.txt")
        with stdout_path.open("wb") as stdout, stderr_path.open("wb") as stderr:
            env = dict(os.environ, TORRENTX_INSPECTION_CACHE_DIR=str(output / inspection_cache))
            result = subprocess.run(command, input=json.dumps(request).encode(), stdout=stdout, stderr=stderr, timeout=85, creationflags=flags, env=env)
        stdout = stdout_path.read_bytes()
        stderr = stderr_path.read_bytes()
        assert stdout, (name, result.returncode, stderr)
        envelope = json.loads(stdout)
        assert not stderr, stderr
        if envelope["result"] and "service" in envelope["result"]:
            assert envelope["result"]["service"]["stopped"] is True, envelope
        summary["checks"].append({"name": name, "exit": result.returncode, "status": envelope["status"], "elapsed_ms": round((time.perf_counter()-started)*1000), "error": envelope.get("error")})
        return result.returncode, envelope

    try:
        deadline = time.monotonic() + 10
        while True:
            try:
                service_request("/")
                break
            except Exception:
                if seeder.poll() is not None or time.monotonic() > deadline:
                    raise
                time.sleep(.05)
        added = service_request("/torrents?" + urlencode({"is_url": "false", "overwrite": "true", "output_folder": str(seed)}), torrent_bytes)
        torrent_id = added["id"]
        deadline = time.monotonic() + 15
        while True:
            stats = service_request(f"/torrents/{torrent_id}/stats/v1")
            if stats.get("finished"):
                break
            assert time.monotonic() < deadline, stats
            time.sleep(.1)
        reference = {"kind": "http", "uri": origin + "/fixture.torrent", "source_id": "controlled-fixture", "post_form": {"id": "fixture"}}
        # A search result reference is passed intact; POST references require no search runtime.
        search = {"title": "Controlled fixture", "reference": reference, "observations": []}
        (output / "selected-search-result.json").write_text(json.dumps(search, indent=2), encoding="utf-8")
        code, response = agent("files", {"schema_version": 1, "operation": "torrent_files", "reference": search["reference"], "limits": {"timeout_seconds": 45}})
        assert code == 0, response
        catalog = response["result"]["torrent"]
        assert catalog["info_hash_v1"] == info_hash, catalog
        assert len(catalog["files"]) == len(names)
        assert catalog["source_reference"] == reference
        assert not list(Path(response["result"]["service"]["working_directory"]).rglob("*.mkv")), "Metadata listing must not create media files"
        direct = {"kind": "http", "uri": origin + "/fixture.torrent", "source_id": "controlled-fixture"}
        code, direct_response = agent("direct-http-files", {"schema_version": 1, "operation": "torrent_files", "reference": direct, "resolve_http": False})
        assert code == 0 and direct_response["result"]["torrent"]["info_hash_v1"] == info_hash, direct_response
        if args.subtitles:
            chosen = next(file for file in catalog["files"] if file["path"].endswith("E01.ar.srt"))
            subtitle_path = output / "selected.ar.srt"
            subtitle_request = {"schema_version":1,"operation":"torrent_subtitle_download","subtitle":{
                "reference":reference,"file_id":chosen["id"],"output_path":str(subtitle_path),"limits":{"timeout_seconds":45}}}
            code, downloaded = agent("subtitle-download", subtitle_request)
            assert code == 0 and downloaded["result"]["service_stopped"] is True, downloaded
            assert downloaded["result"]["file"] == chosen, downloaded
            assert subtitle_path.read_bytes() == (seed / "E01.ar.srt").read_bytes()
            assert downloaded["result"]["sha256"] == hashlib.sha256(subtitle_path.read_bytes()).hexdigest()
            code, collision = agent("subtitle-existing-output", subtitle_request)
            assert code == 1 and collision["error"]["code"] == "invalid_request", collision
            assert subtitle_path.read_bytes() == (seed / "E01.ar.srt").read_bytes()
            summary["sidecar_download"] = {"file_id":chosen["id"],"bytes":subtitle_path.stat().st_size,"original_preserved":True}
        first = next(f for f in catalog["files"] if f["path"].endswith("E01.mkv"))
        assert first["size_bytes"] < max(f["size_bytes"] for f in catalog["files"]), "Fixture must catch largest-file selection"
        request = {"schema_version": 1, "operation": "inspect_torrent_file", "torrent": catalog, "file_id": first["id"], "limits": {"timeout_seconds": 60},
                   "inspection_limits": {"timeout_seconds": 45, "max_read_bytes": 16777216}, "selection": {"audio_languages": ["ar"], "subtitle_languages": ["ar", "en"]}}
        analysis = {"constraints": {"min_video_width": 160, "min_video_height": 90, "audio_languages": ["en"], "subtitle_languages": ["ar"], "max_file_size_bytes": 1048576},
                    "preferences": {"rank_by": ["smaller_file"]}}
        request["analysis"] = analysis
        code, response = agent("inspection", request)
        assert code == 0, response
        assert response["result"]["file"] == first
        assert response["result"]["torrent"]["info_hash_v1"] == info_hash
        streams = response["result"]["media"]["streams"]
        assert len(streams) == 5, streams
        assert {s["language"] for s in streams if s["kind"] == "audio"} == {"en", "ar"}
        assert {s["language"] for s in streams if s["kind"] == "subtitle"} == {"en", "ar"}
        assert not response["result"]["media"]["selection"]["missing_audio_languages"]
        assert response["result"]["assessment"]["eligibility"] == "eligible"
        if args.books:
            book = next(file for file in catalog["files"] if file["path"].endswith(book_name))
            summary["book_download"] = verify_selected_download(args, output, seed, catalog, book, book_name)
        if args.selected_download:
            summary["selected_download"] = verify_selected_download(args, output, seed, catalog, first)
        if args.exact_episode:
            exact_request = {
                **request,
                "operation": "inspect_torrent",
                "episode_filter": {"episode": 1},
                "reference": reference,
            }
            del exact_request["torrent"], exact_request["file_id"]
            code, exact_result = agent("inspection-exact-episode", exact_request, "inspection-cache-exact-episode")
            assert code == 0, exact_result
            exact_torrent = exact_result["result"]
            assert exact_torrent["torrent"]["info_hash_v1"] == info_hash
            assert len(exact_torrent["inspections"]) == 1
            verified = exact_torrent["inspections"][0]
            assert verified["file"] == first and verified["file_id"] == first["id"]
            assert verified["media"]["streams"] == streams
            assert "inspection_cache" not in verified["media"]
            assert verified["media"]["read_requests"] > 0
            assert verified["assessment"]["eligibility"] == "eligible"
            summary["exact_episode"] = {
                "same_file": True, "same_streams": len(streams),
                "baseline_calls": 2, "new_calls": 1,
            }
        inspected = [{"id": "complete-small", "inspection": response}]
        for name, candidate_id in [("E02.mkv", "complete-large"), ("E03.mkv", "missing-arabic")]:
            other = json.loads(json.dumps(request))
            other["file_id"] = next(f["id"] for f in catalog["files"] if f["path"].endswith(name))
            code, other_response = agent("inspection-" + candidate_id, other)
            assert code == 0, other_response
            assert other_response["result"]["assessment"]["eligibility"] == ("excluded" if candidate_id == "missing-arabic" else "eligible"), other_response
            inspected.append({"id": candidate_id, "inspection": other_response})
        bad = json.loads(json.dumps(request))
        bad["torrent"]["files"][0]["size_bytes"] += 1
        code, response = agent("changed-catalog", bad)
        assert code == 1 and response["error"]["code"] == "torrent_catalog_changed", response
        bad = json.loads(json.dumps(request))
        bad["file_id"] = 99
        code, response = agent("invalid-selection", bad)
        assert code == 1 and response["error"]["code"] == "invalid_request", response
        magnet = {"kind": "magnet", "uri": f"magnet:?xt=urn:btih:{info_hash}&tr=" + origin.replace(":", "%3A").replace("/", "%2F") + "%2Fannounce", "info_hash_v1": info_hash}
        code, response = agent("magnet-files", {"schema_version": 1, "operation": "torrent_files", "reference": magnet, "limits": {"timeout_seconds": 45}})
        assert code == 0 and response["result"]["torrent"]["info_hash_v1"] == info_hash, response
        missing = {"kind": "magnet", "uri": "magnet:?xt=urn:btih:" + "0"*40, "info_hash_v1": "0"*40}
        code, response = agent("timeout", {"schema_version": 1, "operation": "torrent_files", "reference": missing, "limits": {"timeout_seconds": 1}})
        assert code == 1 and response["error"]["code"] == "torrent_service_timeout", response
        inspected.append({"id": "unavailable", "inspection": response})
        code, comparison = agent("comparison", {"schema_version": 1, "operation": "compare_media", "analysis": analysis, "candidates": inspected})
        assert code == 3, comparison
        assert comparison["result"]["summary"] == {"total": 4, "eligible": 2, "uncertain": 1, "excluded": 1}, comparison
        assert [r["id"] for r in comparison["result"]["results"]] == ["complete-small", "complete-large", "unavailable", "missing-arabic"], comparison
        summary["comparison"] = comparison["result"]["summary"]
        summary["success"] = True
    finally:
        seeder.terminate()
        try:
            seeder.wait(timeout=5)
        except subprocess.TimeoutExpired:
            seeder.kill()
            seeder.wait(timeout=5)
        log.close()
        http.shutdown()
        http.server_close()
        summary["seeder_stopped"] = seeder.poll() is not None
        (output / "http-requests.json").write_text(json.dumps(requests, indent=2), encoding="utf-8")
        (output / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
    print(json.dumps(summary))


if __name__ == "__main__":
    main()
