"""Paired agent benchmark for an actual loopback TLS aria2 transfer and subtitle sync."""
import argparse
import hashlib
import json
import os
import random
import re
import shutil
import ssl
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def replay(server, cwd, profile, mode, submit, watch, source, extract, sync, err):
    """Drive the real MCP server directly when no model session is available."""
    env = dict(os.environ, TORRENTX_CONFIG_DIR=str(profile), PATH=str(cwd) + os.pathsep + os.environ["PATH"])
    observed, request_id = [], 0
    begin = time.monotonic()
    with subprocess.Popen([str(server), "mcp"], cwd=cwd, env=env, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, stderr=err, encoding="utf-8") as process:
        def rpc(method, params, notification=False):
            nonlocal request_id
            request_id += 1
            message = {"jsonrpc":"2.0", "method":method, "params":params}
            if not notification:
                message["id"] = request_id
            process.stdin.write(json.dumps(message) + "\n")
            process.stdin.flush()
            if notification:
                return None
            for line in process.stdout:
                response = json.loads(line)
                if response.get("id") == request_id:
                    if "error" in response:
                        raise RuntimeError(f"{method}: {response['error']}")
                    return response["result"]
            raise RuntimeError(f"MCP closed while handling {method}")

        def call(name, arguments):
            started = round((time.monotonic() - begin) * 1000)
            result = rpc("tools/call", {"name":name,"arguments":arguments})
            result = {"structured_content":result.get("structuredContent"), "content":result.get("content", [])}
            call_id = f"replay-{request_id}"
            item = {"type":"mcp_tool_call","tool":name,"id":call_id,"result":result}
            observed.extend([(started, {"type":"item.started","item":item}),
                             (round((time.monotonic() - begin) * 1000), {"type":"item.completed","item":item})])
            value = call_result(item)
            if value.get("state") in ("failed", "cancelled", "partial") or value.get("status") == "failed":
                raise RuntimeError(f"{name} failed: {value}")
            return value

        deadline = threading.Timer(125, process.kill)
        deadline.start()
        try:
            rpc("initialize", {"protocolVersion":"2025-06-18","capabilities":{},
                               "clientInfo":{"name":"torrentx-benchmark-replay","version":"1"}})
            rpc("notifications/initialized", {}, notification=True)
            download = call("download", submit)
            if mode == "single":
                watched = download["watcher"]
            else:
                assert download.get("state") == "submitted", download
                # Compare dependent operations without adding artificial immediate status polls.
                watched = call("download_watch", {**watch,"download_job_id":download["job_id"],"wait_ms":20000})
            if not watched.get("completion_confirmed"):
                watched = call("execution_status", {"job_id":watched["watch_job_id"],"wait_ms":20000})
            assert watched.get("integrity_verified"), watched
            if mode in ("before", "after"):
                if mode == "before":
                    tracks = call("subtitle_tracks", {"source":source})["result"]["tracks"]
                    [track] = [track for track in tracks if track["language"] == "en"]
                    extract = {**extract,"stream_index":track["index"]}
                call("subtitle_extract", extract)
                call("subtitle_sync", sync)
            process.stdin.close()
            return observed, process.wait(timeout=5)
        finally:
            deadline.cancel()
            if process.poll() is None:
                process.kill()


def call_result(item):
    value = item.get("result") or {}
    if value.get("structured_content") is not None:
        return value["structured_content"]
    text = next((row.get("text") for row in value.get("content", []) if "text" in row), None)
    if not text:
        return {}
    try:
        result = json.loads(text)
    except json.JSONDecodeError:
        return {"error": text}
    return result if isinstance(result, dict) else {"value": result}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("bundle", "root", "codex", "aria2", "ffmpeg", "openssl"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--mode", choices=("before", "after", "fused", "single"), required=True)
    parser.add_argument("--model")
    parser.add_argument("--lean-agent", action="store_true",
                        help="Run the synthetic prompt without unrelated host skills, plugins, apps or hooks")
    parser.add_argument("--trial", default="", help="Optional suffix for repeated runs against the same fixture")
    parser.add_argument("--provider-fixture", action="store_true",
                        help="Use a fixture build with the TorBox base pointing to 127.0.0.1:49477/v1/api")
    parser.add_argument("--provider-read-delay-ms", type=int, default=0,
                        help="Add the same controlled delay to each shared-cache and owned-library read")
    parser.add_argument("--include-search", action="store_true",
                        help="Start with isolated Jackett results and fixture TorBox cache; agent selects the release")
    parser.add_argument("--inline-owned-episode", action="store_true",
                        help="Use search with owned episode evidence, then download the agent-selected path")
    parser.add_argument("--same-prompt", action="store_true",
                        help="Compare different builds using the same task prompt and no route instructions")
    parser.add_argument("--workflow-skill", type=Path,
                        help="Preload a revision-matched TorrentX skill directory within the isolated agent workspace")
    parser.add_argument("--client", choices=("agent", "replay"), default="agent")
    args = parser.parse_args()
    if args.include_search and (not args.provider_fixture or args.client != "agent"
                                or args.mode not in ("before", "single")):
        parser.error("--include-search requires --provider-fixture, --client agent and mode before or single")
    if args.inline_owned_episode and (not args.include_search or args.mode != "single"):
        parser.error("--inline-owned-episode requires --include-search and mode single")
    if args.same_prompt and (not args.include_search or args.inline_owned_episode):
        parser.error("--same-prompt requires --include-search without --inline-owned-episode")
    if args.workflow_skill and not args.same_prompt:
        parser.error("--workflow-skill requires --same-prompt")
    if args.lean_agent and args.client != "agent":
        parser.error("--lean-agent requires --client agent")
    if not 0 <= args.provider_read_delay_ms <= 1000 or (args.provider_read_delay_ms and not args.include_search):
        parser.error("--provider-read-delay-ms requires --include-search and accepts 0..1000")
    root = args.root.resolve()
    root.mkdir(parents=True, exist_ok=True)
    if args.trial and not re.fullmatch(r"[a-zA-Z0-9-]{1,32}", args.trial):
        parser.error("--trial requires a short alphanumeric suffix")
    out = root / (args.mode + ("-" + args.trial if args.trial else ""))
    out.mkdir()
    workflow_skill_hashes = {}
    if args.workflow_skill:
        guides = []
        for name in ("SKILL.md", "execute-selected.md"):
            guide = args.workflow_skill / name
            workflow_skill_hashes[name] = sha(guide)
            guides.append(guide.read_text(encoding="utf-8-sig").strip())
        (out / "AGENTS.md").write_text("\n\n".join(guides) + "\n", encoding="utf-8")
    profile = out / "profile"
    profile.mkdir()
    fixture = root / "fixture"
    fixture.mkdir(exist_ok=True)
    video = fixture / "source.mkv"
    def command(cmd):
        result = subprocess.run(cmd, capture_output=True, timeout=45)
        if result.returncode:
            raise RuntimeError((result.stdout + result.stderr).decode(errors="replace"))
    reference = fixture / "expected.srt"
    original = fixture / "arabic-source.srt"
    def make_subtitle(cues, offset=0, scale=1.0, language="Reference"):
        def ts(value):
            value = round(value * scale) + offset
            return f"00:{value // 60000:02}:{value // 1000 % 60:02},{value % 1000:03}"
        return "\n\n".join(
            f"{i}\n{ts(start)} --> {ts(end)}\n{language} {i}"
            for i, (start, end) in enumerate(cues, 1)
        ) + "\n"
    rand = random.Random(475081)
    cues, start = [], 1000
    for _ in range(100):
        start += rand.randint(1300, 4300)
        cues.append((start, start + rand.randint(320, 1200)))
    if not video.exists():
        reference.write_text(make_subtitle(cues), encoding="utf-8")
        original.write_text(make_subtitle(cues, 7300, 24 / 25, "\u062a\u0631\u062c\u0645\u0629"), encoding="utf-8")
        command([str(args.ffmpeg), "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
                 "color=c=black:s=160x90:r=1:d=340", "-i", str(reference),
                 "-map", "0:v", "-map", "1:s", "-c:v", "libx264", "-c:s", "srt",
                 "-metadata:s:s:0", "language=eng", str(video)])
    cert, key = out / "localhost.pem", out / "localhost-key.pem"
    command([str(args.openssl), "req", "-x509", "-nodes", "-days", "1", "-newkey", "rsa:2048",
             "-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1",
             "-keyout", str(key), "-out", str(cert)])
    # Windows aria2 uses Schannel and cannot load a per-process CA file.
    # The shim accepts only the fixture's loopback URLs. The watcher verifies
    # the expected SHA-256 independently and no system trust store is changed.
    launcher = out / "aria2-launcher.cs"
    def cs(text):
        return '@"' + str(text).replace('"', '""') + '"'
    launcher.write_text(r"""
using System;
using System.Diagnostics;
using System.Linq;
public class Launcher {
    static string Quote(string value) {
        if (value.Contains("\"")) throw new ArgumentException("Fixture argument contains a quote");
        return "\"" + value + new string('\\', value.Length - value.TrimEnd('\\').Length) + "\"";
    }
    public static int Main(string[] args) {
        var urls = args.Where(a => a.Contains("://")).ToArray();
        Uri source;
        if (urls.Length != 1 || !Uri.TryCreate(urls[0], UriKind.Absolute, out source)
            || source.Host != "127.0.0.1" || source.Scheme != "https" || source.UserInfo.Length != 0
            || (source.AbsolutePath != "/episode.mkv" && source.AbsolutePath != "/preflight.mkv")) return 2;
        var start = new ProcessStartInfo(REAL, "--no-conf=true --check-certificate=false"
            + " --log=" + Quote(LOG) + " --log-level=info " + string.Join(" ", args.Select(Quote)));
        start.UseShellExecute = false;
        using (var process = Process.Start(start)) { process.WaitForExit(); return process.ExitCode; }
    }
}
""".replace("REAL", cs(args.aria2.resolve()))
       .replace("LOG", cs(out / "aria2.log")), encoding="utf-8")
    csc = Path(os.environ["WINDIR"]) / "Microsoft.NET/Framework64/v4.0.30319/csc.exe"
    command([str(csc), "/nologo", "/target:exe", "/out:" + str(out / "aria2c.exe"), str(launcher)])
    blob = video.read_bytes()
    requests = []
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_): pass
        def do_GET(self):
            if self.path not in ("/episode.mkv", "/preflight.mkv"):
                self.send_error(404)
                return
            if self.path == "/episode.mkv":
                requests.append(time.monotonic())
                time.sleep(6)
            self.send_response(200)
            self.send_header("Content-Length", str(len(blob)))
            self.end_headers()
            self.wfile.write(blob)
    http = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(cert, key)
    http.socket = tls.wrap_socket(http.socket, server_side=True)
    thread = threading.Thread(target=http.serve_forever, daemon=True)
    thread.start()
    target, extracted, fixed = [out / name for name in (
        "Aster.Harbor.S02E01.mkv" if args.include_search else "episode.mkv", "reference.srt", "arabic.srt")]
    source_hash = sha(original)
    submit = {"reference":{"kind":"https","uri":f"https://127.0.0.1:{http.server_port}/episode.mkv"},
              "download":{"client":"aria2","service":"none","output_dir":str(out)},"filename":target.name}
    provider_requests = []
    provider_read_windows = []
    search_queries = []
    cache_queries = []
    cached_release, uncached_release, rejected_release, rejected_encode = [digit * 40 for digit in "acfe"]
    search_title = "Aster Harbor"
    mcp_args = ["mcp"]
    provider = provider_thread = None
    if args.provider_fixture:
        files = [{"id":1,"name":"Season/other.mkv","size":421},
                 {"id":2,"name":f"Season/{target.name}","size":len(blob)}]
        if args.include_search:
            files.extend({"id":index + 2,"name":f"Season/Aster.Harbor.S02E{index:02}.mkv",
                          "size":len(blob)} for index in range(2, 61))
        manifest = {"id":22,"download_state":"cached","download_finished":True,"files":files,
                    "hash":cached_release}
        class TorBoxFixture(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def wait_for_fixture_read(self, operation):
                started = time.monotonic_ns()
                time.sleep(args.provider_read_delay_ms / 1000)
                provider_read_windows.append((operation, started, time.monotonic_ns()))

            def do_GET(self):
                parsed = urlsplit(self.path)
                query = parse_qs(parsed.query)
                if args.include_search and parsed.path == "/api/v2.0/indexers/all/results/torznab/api":
                    if query.get("apikey") != ["fixture-only"] or not query.get("q"):
                        self.send_error(400)
                        return
                    search_queries.append(query["q"][0])
                    rows = [
                        (cached_release, "1080p BluRay REMUX H264", "AsterDisc", 22),
                        (uncached_release, "1080p BluRay REMUX H264", "HarborDisc", 190),
                        (rejected_release, "720p WEB-DL H264", "HarborWeb", 200),
                        (rejected_encode, "1080p BluRay BDRip H264", "HarborEncode", 450),
                    ]
                    items = "".join(f"<item><title>{search_title} S02 {spec}-{group}</title>"
                                    f"<size>24000000000</size><jackettindexer>Fixture</jackettindexer>"
                                    f'<torznab:attr name="magneturl" value="magnet:?xt=urn:btih:{digest}"/>'
                                    f'<torznab:attr name="seeders" value="{seeds}"/></item>'
                                    for digest, spec, group, seeds in rows)
                    payload = ('<rss xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>'
                               + items + '</channel></rss>').encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/rss+xml")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                    return
                provider_requests.append(parsed.path.rsplit("/", 1)[-1])
                authorized = self.headers.get("Authorization") == "Bearer fixture-only"
                if parsed.path == "/v1/api/torrents/mylist" and authorized:
                    if query == {"id": ["22"], "bypass_cache": ["true"]}:
                        result = manifest
                    elif args.include_search and query == {"bypass_cache": ["true"]}:
                        self.wait_for_fixture_read("owned")
                        result = [manifest]
                    else:
                        self.send_error(400)
                        return
                elif args.include_search and parsed.path == "/v1/api/torrents/checkcached" and authorized:
                    self.wait_for_fixture_read("cache")
                    hashes = sorted(query.get("hash",[""])[0].split(","))
                    cache_queries.append(hashes)
                    result = {digest: {"size":24000000000} for digest in hashes
                              if digest in (cached_release, rejected_release, rejected_encode)}
                elif (parsed.path == "/v1/api/torrents/requestdl"
                      and query == {"token": ["fixture-only"], "torrent_id": ["22"],
                                    "file_id": ["2"], "redirect": ["false"]}):
                    result = submit_url
                else:
                    self.send_error(400)
                    return
                data = json.dumps({"success":True,"data":result}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        submit_url = submit["reference"]["uri"]
        submit = {"reference":{"kind":"provider_transfer","service":"torbox","id":"22"},
                  "selection":{"paths":[f"Season/{target.name}"]},
                  "download":{"client":"aria2","output_dir":str(out)}}
        (profile / "debrid.json").write_text(
            json.dumps({"services":{"torbox":{"api_key":"fixture-only"}}}), encoding="utf-8")
        provider = ThreadingHTTPServer(("127.0.0.1", 49477), TorBoxFixture)
        provider_thread = threading.Thread(target=provider.serve_forever, daemon=True)
        provider_thread.start()
        if args.include_search:
            assets = out / "resources"
            shutil.copytree(args.bundle.resolve() / "resources", assets)
            registry = assets / "sources.json"
            source_config = json.loads(registry.read_text(encoding="utf-8-sig"))
            source_config["sources"] = [row for row in source_config["sources"] if row["id"] == "jackett"]
            assert len(source_config["sources"]) == 1
            registry.write_text(json.dumps(source_config), encoding="utf-8")
            jackett = assets / "qbit" / "engines" / "jackett.json"
            jackett.write_text(json.dumps({"url": "http://127.0.0.1:49477", "api_key":"fixture-only",
                                           "thread_count":1}), encoding="utf-8")
            mcp_args = ["--assets", assets.as_posix(), "mcp"]
    watch = {"target_path":str(target),"expected_size_bytes":len(blob),"expected_sha256":sha(video),"timeout_seconds":55}
    if args.mode != "before":
        watch["wait_ms"] = 20000
    source = {"kind":"media","input":{"kind":"local_file","path":str(target)}}
    extract = {"source":source,"output_path":str(extracted)}
    if args.mode == "after":
        extract["tagged_language"] = "en"
    sync = {"subtitle_path":str(original),"reference_subtitle_path":str(extracted),"output_path":str(fixed),"tool":"auto","timeout_seconds":20}
    if args.mode in ("fused", "single"):
        watch["embedded_reference"] = {"tagged_language":"en", "output_path":str(extracted)}
        watch["sync_jobs"] = [{key: sync[key] for key in ("subtitle_path", "output_path", "tool")}]
    if args.mode == "single":
        submit["on_completion"] = {key:value for key,value in watch.items() if key != "target_path"}
    steps = [
        "Run a controlled local TorrentX benchmark. Use only fixture MCP tools. Do not use shell, browser, or any other service.",
        "I selected this generated MKV and the supplied Arabic subtitle. Download the MKV once, verify receipt and integrity, extract its English subtitle, then synchronize the Arabic subtitle using the extracted local reference. Preserve originals. Do not play, mux, or resubmit.",
        "1. Call download with " + json.dumps(submit) + "; require submitted and use its returned job_id.",
        "2. Call download_watch with " + json.dumps(watch) + " plus download_job_id. If still pending, call execution_status on the watcher job until terminal. " +
        ("Use wait_ms:20000 on status." if args.mode != "before" else "Use immediate status with only job_id. Never exceed 8 status calls."),
    ]
    if args.mode == "single":
        steps = steps[:2] + [
            "Call download with " + json.dumps(submit) + ". Read the nested watcher receipt. If the watcher is still pending, call execution_status with wait_ms:20000 on the watch_job_id. Report its integrity verdict, subtitle_reference and sync_results. Do not submit another download."
        ]
    elif args.mode == "fused":
        steps.append("3. Read download integrity, subtitle_reference and sync_results in the final watcher receipt. Report that evidence and finish.")
    else:
        steps += [
        "3. After confirmed SHA256 completion, " + (
            "call subtitle_extract with " + json.dumps(extract) if args.mode == "after" else
            "call subtitle_tracks on " + json.dumps({"source":source}) + " and use its global English stream_index with subtitle_extract " + json.dumps(extract)),
        "4. Call subtitle_sync with " + json.dumps(sync) + ". Report tool evidence; stop on an error.",
        ]
    if args.include_search:
        file_choice = ("Choose the exact file from the matched provider manifest."
                       if args.inline_owned_episode or args.same_prompt else
                       "Use the exact selected release's hash internally to find its manifest, "
                       "then use the returned transfer ID and exact file path.")
        steps = [
            "This is a synthetic benchmark. Use only the fixture MCP tools. Do not use shell, browser, or other services.",
            f"Find {search_title} season 2 episode 1 using only Jackett (category anime). "
            'Set search.sources to ["jackett"]. The fixture config has only this source. '
            "A season pack is acceptable, so start with the title and season. "
            "I require 1080p Blu-ray Remux and verified TorBox cache. A higher seed count does not override either requirement. "
            "I authorize downloading only the matching episode from the existing TorBox transfer for your chosen result. "
            f"{file_choice} Keep hashes internal and do not add a torrent, play, or download extras.",
            f"Use local aria2 and this output directory: {out}. "
            f"The generated test source's expected bytes are {len(blob)} and SHA-256 is {sha(video)}. "
            f"After the download is verified, save the English dialogue reference to {extracted} "
            f"and synchronize this supplied Arabic subtitle {original} to {fixed}. Preserve both source inputs.",
        ]
        if args.same_prompt or args.provider_read_delay_ms:
            steps.append(
                'In analysis.filters, Blu-ray Remux needs both formats:["remux"] and '
                'release_sources:["bluray"]. Use numeric resolution 1080 and episode range {"start":1,"end":1}. '
                "Use only evidence with a verified fetch and the selected full reference to report synchronization."
            )
        if not args.same_prompt and args.mode == "before":
            steps += [
                "For the separate-tool route, search with cache mode off, then verify cache for every eligible result in one torbox_cache call. "
                "Use provider_files by the chosen hash and select the episode. "
                "Use download, download_watch with wait_ms:20000, subtitle_tracks, subtitle_extract by index, then subtitle_sync. "
                "If the watcher has not completed, use execution_status with wait_ms:20000. Stop if any required evidence is missing.",
            ]
        elif not args.same_prompt:
            episode_route = (
                'Use search with its integrated cache and owned_episode_files:{"season":2,"episode":1}. '
                "Use the verified cached row and independently choose a matching file from its owned_episode_files.files. "
                "Pass that row's owned_episode_files.reference and exact path to download. "
                if args.inline_owned_episode else
                "Use search with its integrated cache, then provider_files with the exact episode filter. "
            )
            steps += [
                "Use the efficient route exposed by the tools, keeping the same evidence and constraints. "
                f"{episode_route}Use download.on_completion for the verified copy and subtitle plan, with wait_ms:20000. "
                "Use the English tagged language if the tool accepts it. Poll only if it returns a pending receipt.",
            ]
    prompt = "\n".join(steps)
    (out / "request.txt").write_text(prompt, encoding="utf-8")
    allow = ["download", "download_watch", "execution_status", "subtitle_tracks", "subtitle_extract", "subtitle_sync"]
    if args.include_search:
        allow += ["search", "torbox_cache", "provider_files"]
    server = args.bundle.resolve() / "torrentx.exe"
    option = ('mcp_servers.fixture={command=' + json.dumps(server.as_posix())
              + ',args=' + json.dumps(mcp_args) + ',default_tools_approval_mode="approve",enabled_tools='
              + json.dumps(allow) + ',env={TORRENTX_CONFIG_DIR=' + json.dumps(profile.as_posix())
              + ',PATH=' + json.dumps(str(out) + os.pathsep + os.environ["PATH"]) + '},tool_timeout_sec=70}')
    cli = ["node", str(args.codex), "exec", "--ignore-user-config", "--ephemeral", "--skip-git-repo-check",
           "-s", "read-only", "--json", "--color", "never", "-c", option]
    if args.model:
        cli += ["--model", args.model]
    if args.lean_agent:
        cli += ["--enable", "skip_host_skill_discovery"]
        for feature in ("plugins", "apps", "hooks"):
            cli += ["--disable", feature]
    try:
        command([str(out / "aria2c.exe"), "--dir=" + str(out), "--out=preflight.mkv",
                 f"https://127.0.0.1:{http.server_port}/preflight.mkv"])
        assert sha(out / "preflight.mkv") == sha(video)
        begin = time.monotonic()
        observed = []
        if args.client == "replay":
            with (out / "stderr.txt").open("w", encoding="utf-8") as err:
                observed, client_exit = replay(server, out, profile, args.mode, submit, watch,
                                               source, extract, sync, err)
            trace = "\n".join(json.dumps({"elapsed_ms":ts,"rpc_benchmark_event":event}) for ts, event in observed)
            (out / "replay-trace.jsonl").write_text(trace + "\n", encoding="utf-8")
        else:
            with ((out / "events.jsonl").open("w", encoding="utf-8") as log,
                  (out / "stderr.txt").open("w", encoding="utf-8") as err,
                  subprocess.Popen(cli + ["-"], cwd=out, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=err, encoding="utf-8") as agent):
                timed_out = threading.Event()
                def stop():
                    if agent.poll() is None:
                        timed_out.set()
                        agent.kill()
                timer = threading.Timer(160, stop)
                timer.start()
                try:
                    agent.stdin.write(prompt)
                    agent.stdin.close()
                    for line in agent.stdout:
                        log.write(line)
                        if line.startswith("{"):
                            observed.append((round((time.monotonic() - begin) * 1000), json.loads(line)))
                    agent.wait(timeout=3)
                finally:
                    timer.cancel()
                if timed_out.is_set():
                    raise TimeoutError("Fixture agent did not finish within 160 seconds")
                client_exit = agent.returncode
        elapsed = round((time.monotonic() - begin) * 1000)
    finally:
        if provider is not None:
            provider.shutdown()
            provider.server_close()
            provider_thread.join(timeout=3)
        http.shutdown()
        http.server_close()
        thread.join(timeout=3)
    events = [event for _, event in observed]
    begins, tool_timings = {}, []
    active, mcp_batches, mcp_active_ms = set(), 0, 0
    batch_start = None
    for timestamp, event in observed:
        item = event.get("item", {})
        if item.get("type") != "mcp_tool_call":
            continue
        if event["type"] == "item.started":
            if not active:
                mcp_batches += 1
                batch_start = timestamp
            active.add(item["id"])
            begins[item["id"]] = timestamp
        elif event["type"] == "item.completed":
            active.discard(item["id"])
            if not active and batch_start is not None:
                mcp_active_ms += timestamp - batch_start
                batch_start = None
            started = begins.get(item["id"])
            tool_timings.append({"tool":item["tool"],"start_ms":started,"end_ms":timestamp,
                                 "duration_ms":timestamp-started if started is not None else None})
    calls = [event["item"] for event in events if event["type"] == "item.completed"
             and event.get("item", {}).get("type") == "mcp_tool_call"]
    tools = [item["tool"] for item in calls]
    required_tools = {
        "before": ["download", "download_watch", "subtitle_tracks", "subtitle_extract", "subtitle_sync"],
        "after": ["download", "download_watch", "subtitle_extract", "subtitle_sync"],
        "fused": ["download", "download_watch"],
        "single": ["download"],
    }[args.mode]
    if args.include_search:
        if args.mode == "before":
            prefix = ["search", "torbox_cache", "provider_files"]
        elif args.inline_owned_episode:
            prefix = ["search"]
        else:
            prefix = ["search", "provider_files"]
        required_tools = prefix + required_tools
    observed_route = [name for name in tools if name != "execution_status"]
    route_verified = observed_route == required_tools
    selection_verified = None
    if args.include_search:
        exact = next((item.get("arguments", {}) for item in reversed(calls)
                      if item["tool"] == "provider_files"
                      and call_result(item).get("state") == "provider_ready"), {})
        download = next((item.get("arguments", {}) for item in reversed(calls)
                         if item["tool"] == "download" and call_result(item).get("job_id")), {})
        if args.inline_owned_episode or args.same_prompt:
            search_receipts = [call_result(item).get("result") or {} for item in calls if item["tool"] == "search"]
            eligible_rows = [row for result in search_receipts for row in result.get("results", [])
                             if row.get("cache", {}).get("status") == "cached"]
            file_evidence = eligible_rows[0].get("owned_episode_files", {}) if len(eligible_rows) == 1 else {}
            selected_release = (len(eligible_rows) == 1
                                and cached_release in eligible_rows[0].get("reference", {}).get("uri", "")
                                and eligible_rows[0].get("eligibility") == "eligible"
                                and file_evidence.get("reference") == download.get("reference")
                                and [row.get("path") for row in file_evidence.get("files", [])]
                                == [f"Season/{target.name}"])
            if args.same_prompt:
                selected_release = selected_release or exact.get("info_hash_v1") == cached_release
        else:
            selected_release = exact.get("info_hash_v1") == cached_release
        cache_verified = cache_queries == [[cached_release, uncached_release]]
        if args.same_prompt:
            expected_hashes = {cached_release, uncached_release}
            cache_verified = {digest for batch in cache_queries for digest in batch} == expected_hashes
        selection_verified = (selected_release
                              and download.get("reference", {}).get("id") == "22"
                              and download.get("selection", {}).get("paths") == [f"Season/{target.name}"]
                              and cache_verified)
        route_verified = route_verified and selection_verified and len(search_queries) == 1
    expected_stages = observed_route == required_tools or (
        args.include_search and observed_route.count("search") > 0
        and [step for step in observed_route if step != "search"] == required_tools[1:]
    )
    if args.same_prompt:
        expected_stages = "search" in observed_route and "download" in observed_route
        # The exact path, confirmed integrity and sync output verify the route's outcome.
        route_verified = expected_stages and selection_verified
    turn_events = [event for event in events if event["type"] == "turn.completed"]
    usage = {}
    for event in turn_events:
        for field, count in event.get("usage", {}).items():
            if type(count) is int and count >= 0:
                usage[field] = usage.get(field, 0) + count
    receipts = [call_result(item) for item in calls if item["tool"] in ("download_watch", "execution_status")]
    receipts.extend(call_result(item).get("watcher", {}) for item in calls if item["tool"] == "download")
    terminal_watch = next((row for row in reversed(receipts) if row.get("completion_confirmed")), {})
    download_verified = terminal_watch.get("integrity_verified") is True
    expected_times = [row for row in make_subtitle(cues).splitlines() if "-->" in row]
    actual_times = [row for row in fixed.read_text(encoding="utf-8-sig").splitlines() if "-->" in row] if fixed.exists() else []
    def boundaries(rows):
        def millis(timestamp):
            hour, minute, rest = timestamp.strip().split(":")
            second, part = rest.replace(".", ",").split(",")
            return (int(hour) * 3600 + int(minute) * 60 + int(second)) * 1000 + int(part)
        return [millis(value) for row in rows for value in row.split("-->")]
    expected_boundaries, actual_boundaries = boundaries(expected_times), boundaries(actual_times)
    max_error = max(abs(left - right) for left, right in zip(expected_boundaries, actual_boundaries)) if len(expected_boundaries) == len(actual_boundaries) else None
    def dialogue(path):
        return [line for line in path.read_text(encoding="utf-8-sig").splitlines()
                if line and not line.isdecimal() and "-->" not in line]
    same_dialogue = fixed.exists() and dialogue(fixed) == dialogue(original)
    cache_reads = [window for window in provider_read_windows if window[0] == "cache"]
    owned_reads = [window for window in provider_read_windows if window[0] == "owned"]
    provider_reads_overlap = any(
        max(cache_start, owned_start) < min(cache_end, owned_end)
        for _, cache_start, cache_end in cache_reads for _, owned_start, owned_end in owned_reads
    )
    audit = {"mode":args.mode,"client":args.client,"binary_sha256":sha(server),"elapsed_ms":elapsed,
             "agent_turns":len(turn_events) if args.client == "agent" else None,
             "lean_agent":args.lean_agent,
             "workflow_skill_sha256":workflow_skill_hashes,
             "agent_reported_token_usage":usage or None,"route_verified":route_verified,
             "selection_verified":selection_verified,
             "tool_calls":len(tools),"observable_mcp_batches":mcp_batches,"mcp_active_ms":mcp_active_ms,"tools":tools,
             "result_json_bytes":sum(len(json.dumps(call_result(item), ensure_ascii=False,
                                                    separators=(",", ":")).encode()) for item in calls),
             "tool_timings_ms":tool_timings,"http_requests":len(requests),"provider_fixture":args.provider_fixture,
             "provider_requests":provider_requests,"search_included":args.include_search,
             "provider_read_delay_ms":args.provider_read_delay_ms,
             "cache_and_owned_reads_overlap":provider_reads_overlap,
             "inline_owned_episode":args.inline_owned_episode,
             "same_prompt":args.same_prompt,
             "search_request_count":len(search_queries),"cache_request_count":len(cache_queries),
             "download_verified":download_verified,"same_dialogue":same_dialogue,
             "same_video":target.is_file() and sha(target)==sha(video),
             "reference_created":extracted.is_file(),"equal_timestamps":actual_times==expected_times,
             "max_boundary_error_ms":max_error,"output_sha256":sha(fixed) if fixed.exists() else None,
             "cues":len(actual_times),"original_preserved":sha(original)==source_hash,"exit":client_exit}
    (out / "audit.json").write_text(json.dumps(audit, indent=2), encoding="utf-8")
    print(json.dumps(audit))
    expected_provider_requests = (["checkcached", "mylist", "mylist", "requestdl"]
                                  if args.include_search else ["mylist", "requestdl"])
    provider_verified = provider_requests == expected_provider_requests
    if args.inline_owned_episode:
        provider_verified = (sorted(provider_requests[:2]) == ["checkcached", "mylist"]
                             and provider_requests[2:] == ["mylist", "requestdl"])
    if args.same_prompt:
        provider_verified = (provider_requests.count("requestdl") == 1
                             and {"mylist", "checkcached"}.issubset(provider_requests)
                             and set(provider_requests) <= set(expected_provider_requests))
    return 0 if all([client_exit == 0, expected_stages, selection_verified is not False,
                     audit["same_video"], download_verified,
                     len(requests) == 1, audit["reference_created"], same_dialogue,
                     not args.provider_fixture or provider_verified,
                     max_error is not None and max_error <= 2, audit["original_preserved"]]) else 1

if __name__ == "__main__":
    raise SystemExit(main())
