"""Compare detached watcher startup and verify a real loopback aria2 transfer."""
import argparse
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import json
import os
from pathlib import Path
import statistics
import subprocess
import threading
import time
import uuid

spec = importlib.util.spec_from_file_location("benchmark", Path(__file__).with_name("benchmark-subtitle-paths.py"))
helper = importlib.util.module_from_spec(spec)
spec.loader.exec_module(helper)


def tool(client, name, arguments):
    raw = client.request("tools/call", {"name":name,"arguments":arguments})
    return raw.get("structuredContent") or json.loads(raw["content"][0]["text"])


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    for name in ("before-bundle","after-bundle","output","aria2"):
        parser.add_argument("--"+name,type=Path,required=True)
    args=parser.parse_args()
    out=args.output.resolve()
    out.mkdir(parents=True)
    profile=out/"profile"
    records=profile/"torrentx-execution"
    records.mkdir(parents=True)
    payload=b"TorrentX local fixture\n"*8192
    digest=hashlib.sha256(payload).hexdigest()
    gate=threading.Event()
    http_started=threading.Event()

    class Server(BaseHTTPRequestHandler):
        def do_GET(self):
            http_started.set()
            if not gate.wait(15):
                self.send_error(503)
                return
            self.send_response(200)
            self.send_header("Content-Length",str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
        def log_message(self,*args):
            pass

    def receipt(target, state="submitted"):
        job=uuid.uuid4().hex
        helper.write_json(records/(job+".json"),{"operation":"download","result":{"state":state,
            "submissions":[{"state":"submitted","client":"aria2","target_path":str(target)}]}})
        return {"download_job_id":job,"target_path":str(target),"expected_size_bytes":len(payload),
            "expected_sha256":digest,"timeout_seconds":30}

    def status(job,timeout=40):
        path=records/(job+".json")
        stop=time.monotonic()+timeout
        while time.monotonic()<stop:
            try:
                value=json.loads(path.read_text(encoding="utf-8-sig"))["result"]
            except (FileNotFoundError, PermissionError):
                time.sleep(.05)
                continue
            if value.get("state") in ("completed","failed"):
                return value
            time.sleep(.05)
        raise RuntimeError("Watcher did not reach terminal state: "+str(path))

    clients={}
    def start(label,bundle,native=False):
        directory=out/label
        directory.mkdir()
        spawn=subprocess.Popen
        if native:
            def no_python(argv, **options):
                return spawn([argv[0],"--python",str(out/"missing.exe"),"mcp"],**options)
            helper.subprocess.Popen=no_python
        try:
            c=helper.Mcp(bundle.resolve(),directory,dict(os.environ,TORRENTX_CONFIG_DIR=str(profile)))
        finally:
            helper.subprocess.Popen=spawn
        clients[label]=c
        c.request("initialize",{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"native-watch","version":"1"}})
        return c

    def watch(c,request):
        result=tool(c,"download_watch",request)
        assert result["state"]=="scheduled",result
        return result

    server=ThreadingHTTPServer(("127.0.0.1",0),Server)
    server_thread=threading.Thread(target=server.serve_forever,daemon=True)
    server_thread.start()
    aria=None
    trials=[]
    try:
        before=start("before",args.before_bundle)
        after=start("after",args.after_bundle,native=True)
        target=out/"transfer.bin"
        with (out/"aria2.log").open("wb") as log:
            aria=subprocess.Popen([str(args.aria2.resolve()),"--no-conf=true","--allow-overwrite=false",
                "--auto-file-renaming=false","--file-allocation=none","--max-tries=1","--timeout=10",
                "--dir="+str(out),"--out="+target.name,f"http://127.0.0.1:{server.server_port}/fixture.bin"],stdout=log,stderr=log)
        assert http_started.wait(10)
        request=receipt(target)
        assert tool(after,"download_watch",{**request,"target_path":str(out/"other.bin")})["state"]=="failed"
        assert tool(after,"download_watch",receipt(target,"waiting_provider"))["state"]=="failed"
        actual=watch(after,request)
        dup=tool(before,"download_watch",request)
        assert dup["state"]=="already_scheduled" and dup["watch_job_id"]==actual["job_id"],dup
        assert after.close()==0
        del clients["after"]
        gate.set()
        assert aria.wait(timeout=25)==0
        final=status(actual["job_id"])
        assert final["state"]=="completed" and final["integrity_verified"] and final["worker_pid"]==actual["worker_pid"],final
        assert helper.digest(target)==digest
        after=start("after-reconnected",args.after_bundle,native=True)
        assert tool(after,"execution_status",{"job_id":actual["job_id"]})["state"]=="completed"
        corrupt=out/"correct-length-wrong-hash.bin"
        corrupt.write_bytes(b"x"*len(payload))
        corrupt_job=watch(after,receipt(corrupt))
        expired=watch(after,{**receipt(out/"not-downloaded.bin"),"timeout_seconds":1})
        assert status(corrupt_job["job_id"])["state"]=="failed"
        assert "SHA256" in status(corrupt_job["job_id"])["error"]["message"]
        assert status(expired["job_id"])["state"]=="failed"
        assert corrupt.read_bytes()==b"x"*len(payload)
        for repeat in range(7):
            jobs=[]
            for label in ("before","after") if repeat%2==0 else ("after","before"):
                target=out/f"paired-{repeat}-{label}.bin"
                target.write_bytes(payload)
                request=receipt(target)
                begin=time.perf_counter()
                result=watch(before if label=="before" else after,request)
                trials.append({"version":label,"repeat":repeat+1,"seconds":time.perf_counter()-begin})
                jobs.append(result["job_id"])
            for job in jobs:
                result=status(job)
                assert result["state"]=="completed" and result["completion_confirmed"] and result["integrity_verified"],result
        assert not list((profile/"torrentx-watch").glob("*.claim"))
        assert not list((profile/"torrentx-watch").glob("*.json"))
    finally:
        gate.set()
        if aria and aria.poll() is None:
            aria.terminate()
            aria.wait(timeout=10)
        server.shutdown()
        server.server_close()
        server_thread.join(5)
        assert not server_thread.is_alive()
        assert all(code==0 for code in [client.close() for client in clients.values()])
    result={"success":True,"real_loopback_aria2":True,"mcp_exit_before_completion":True,"cross_language_duplicate_claim":True,
        "independent_sha256":digest,"no_python":True,"all_mcp_stopped":True,"trials":trials,
        "medians_seconds":{label:statistics.median(row["seconds"] for row in trials if row["version"]==label) for label in ("before","after")},
        "before_program_sha256":helper.digest(args.before_bundle/"torrentx.exe"),
        "after_program_sha256":helper.digest(args.after_bundle/"torrentx.exe")}
    helper.write_json(out/"audit.json",result)
    print(json.dumps({k:v for k,v in result.items() if k!="trials"},indent=2))


if __name__=="__main__":
    main()
