"""Paired agent benchmark for an actual loopback TLS aria2 transfer and subtitle sync."""
import argparse
import hashlib
import json
import os
import random
import re
import ssl
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("bundle", "root", "codex", "aria2", "ffmpeg", "openssl"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--mode", choices=("before", "after", "fused", "single"), required=True)
    parser.add_argument("--model")
    parser.add_argument("--trial", default="", help="Optional suffix for repeated runs against the same fixture")
    args = parser.parse_args()
    root = args.root.resolve()
    root.mkdir(parents=True, exist_ok=True)
    if args.trial and not re.fullmatch(r"[a-zA-Z0-9-]{1,32}", args.trial):
        parser.error("--trial requires a short alphanumeric suffix")
    out = root / (args.mode + ("-" + args.trial if args.trial else ""))
    out.mkdir()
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
    target, extracted, fixed = [out / name for name in ("episode.mkv", "reference.srt", "arabic.srt")]
    source_hash = sha(original)
    submit = {"reference":{"kind":"https","uri":f"https://127.0.0.1:{http.server_port}/episode.mkv"},
              "download":{"client":"aria2","service":"none","output_dir":str(out)},"filename":target.name}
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
    prompt = "\n".join(steps)
    (out / "request.txt").write_text(prompt, encoding="utf-8")
    allow = ["download", "download_watch", "execution_status", "subtitle_tracks", "subtitle_extract", "subtitle_sync"]
    server = args.bundle.resolve() / "torrentx.exe"
    option = 'mcp_servers.fixture={command=' + json.dumps(server.as_posix()) + ',args=["mcp"],default_tools_approval_mode="approve",enabled_tools=' + json.dumps(allow) + ',env={TORRENTX_CONFIG_DIR=' + json.dumps(profile.as_posix()) + ',PATH=' + json.dumps(str(out) + os.pathsep + os.environ["PATH"]) + '},tool_timeout_sec=70}'
    cli = ["node", str(args.codex), "exec", "--ignore-user-config", "--ephemeral", "--skip-git-repo-check",
           "-s", "read-only", "--json", "--color", "never", "-c", option]
    if args.model:
        cli += ["--model", args.model]
    try:
        command([str(out / "aria2c.exe"), "--dir=" + str(out), "--out=preflight.mkv",
                 f"https://127.0.0.1:{http.server_port}/preflight.mkv"])
        assert sha(out / "preflight.mkv") == sha(video)
        begin = time.monotonic()
        observed = []
        with (out / "events.jsonl").open("w", encoding="utf-8") as log, (out / "stderr.txt").open("w", encoding="utf-8") as err:
            with subprocess.Popen(cli + ["-"], cwd=out, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=err, encoding="utf-8") as agent:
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
        elapsed = round((time.monotonic() - begin) * 1000)
    finally:
        http.shutdown()
        http.server_close()
        thread.join(timeout=3)
    events = [event for _, event in observed]
    begins, tool_timings = {}, []
    for timestamp, event in observed:
        item = event.get("item", {})
        if item.get("type") != "mcp_tool_call":
            continue
        if event["type"] == "item.started":
            begins[item["id"]] = timestamp
        elif event["type"] == "item.completed":
            started = begins.get(item["id"])
            tool_timings.append({"tool":item["tool"],"start_ms":started,"end_ms":timestamp,
                                 "duration_ms":timestamp-started if started is not None else None})
    calls = [event["item"] for event in events if event["type"] == "item.completed"
             and event.get("item", {}).get("type") == "mcp_tool_call"]
    tools = [item["tool"] for item in calls]
    def call_result(item):
        value = item.get("result") or {}
        if "structured_content" in value:
            return value["structured_content"]
        text = next((row.get("text") for row in value.get("content", []) if "text" in row), None)
        return json.loads(text) if text else {}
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
    audit = {"mode":args.mode,"binary_sha256":sha(server),"elapsed_ms":elapsed,
             "agent_turns":sum(event["type"] == "turn.completed" for event in events),
             "tool_calls":len(tools),"dependent_tool_steps":len(tools),"tools":tools,
             "tool_timings_ms":tool_timings,"http_requests":len(requests),
             "download_verified":download_verified,"same_dialogue":same_dialogue,
             "same_video":target.is_file() and sha(target)==sha(video),
             "reference_created":extracted.is_file(),"equal_timestamps":actual_times==expected_times,
             "max_boundary_error_ms":max_error,"output_sha256":sha(fixed) if fixed.exists() else None,
             "cues":len(actual_times),"original_preserved":sha(original)==source_hash,"exit":agent.returncode}
    (out / "audit.json").write_text(json.dumps(audit, indent=2), encoding="utf-8")
    print(json.dumps(audit))
    return 0 if all([agent.returncode == 0, audit["same_video"], download_verified,
                     len(requests) == 1, audit["reference_created"], same_dialogue,
                     max_error is not None and max_error <= 2, audit["original_preserved"]]) else 1

if __name__ == "__main__":
    raise SystemExit(main())
