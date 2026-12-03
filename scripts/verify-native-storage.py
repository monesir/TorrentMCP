"""Exercise Windows reservation interoperability between the Python and Rust bundles."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import importlib.util
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import time

spec = importlib.util.spec_from_file_location("benchmark", Path(__file__).with_name("benchmark-subtitle-paths.py"))
helper = importlib.util.module_from_spec(spec)
spec.loader.exec_module(helper)


def tool(client, name, request):
    raw = client.request("tools/call", {"name": name, "arguments": request})
    return raw.get("structuredContent") or json.loads(raw["content"][0]["text"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("before-bundle", "after-bundle", "output"):
        parser.add_argument("--" + name, type=Path, required=True)
    args = parser.parse_args()
    out = args.output.resolve()
    out.mkdir(parents=True)
    profile = out / "profile"
    first, second = out / "first", out / "second"
    first.mkdir()
    second.mkdir()
    env = dict(os.environ, TORRENTX_CONFIG_DIR=str(profile))
    request = {"directories":[str(first),str(second)],"size_bytes":400_000_000,"temporary_bytes":100_000_000}
    clients = {}

    def call(client, **arguments):
        return tool(clients[client], "storage", arguments)

    def start(label, bundle, no_python=False):
        logs = out/label
        logs.mkdir()
        popen = subprocess.Popen
        if no_python:
            def spawn(argv, **options):
                assert argv[-1] == "mcp"
                return popen([argv[0], "--python", str(out/"missing.exe"), "mcp"], **options)
            helper.subprocess.Popen = spawn
        try:
            client = helper.Mcp(bundle.resolve(), logs, env)
        finally:
            helper.subprocess.Popen = popen
        clients[label] = client
        client.request("initialize", {"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"shared-storage-reservations","version":"1"}})
        tools = {tool["name"] for tool in client.request("tools/list", {})["tools"]}
        assert "storage" in tools

    trials = []
    try:
        start("before", args.before_bundle)
        start("after", args.after_bundle, no_python=True)
        for repeat in range(7):
            for label in (("before","after") if repeat%2==0 else ("after","before")):
                begin=time.perf_counter()
                result=call(label,**request)
                trials.append({"version":label,"seconds":time.perf_counter()-begin})
                assert result["state"]=="completed" and not result["reserved"],result
                assert result["free_bytes"]==result["available_bytes"]
                assert result["required_bytes"]==500_000_000
                assert [Path(row["directory"]) for row in result["candidates"]]==[first/"Movies",second/"Movies"]
                assert not Path(result["directory"]).exists()
                status=tool(clients[label],"execution_status",{"job_id":result["job_id"]})
                assert status["state"]=="completed" and status["operation"]=="status"
        for owner, reader in (("before","after"),("after","before")):
            reserved=call(owner,action="reserve",**request)
            assert reserved["reserved"] and Path(reserved["directory"]).is_dir(),reserved
            planned=call(reader,**request)
            assert all(row["volume"]==reserved["volume"] and row["free_bytes"]-row["available_bytes"]==500_000_000
                       for row in planned["candidates"]),planned
            release=call(reader,action="release",reservation_id=reserved["reservation_id"])
            assert release["released"],release
            assert call(owner,action="release",reservation_id=reserved["reservation_id"])["released"] is False
        for relative in ("../escape", "child/../escape", "C:\\escape", "\\escape", "child\\.. \\escape"):
            assert call("after",action="reserve",relative_directory=relative,**request)["state"]=="failed"
        assert not (out/"escape").exists()

        # If Rust does not share Python's byte-range lock, both operations can
        # begin while this separate Python process holds it.
        lock = profile/"torrentx-storage/reservations.lock"
        source = args.before_bundle.resolve()/"skills/torrentx"
        script = "import sys;sys.path.insert(0,sys.argv[1]);from execution_lock import locked\nwith locked(sys.argv[2]):\n print('locked',flush=True)\n sys.stdin.readline()"
        holder = subprocess.Popen([sys.executable,"-c",script,str(source),str(lock)],stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True)
        assert holder.stdout.readline().strip()=="locked"
        try:
            with ThreadPoolExecutor(max_workers=1) as pool:
                pending=pool.submit(call,"after",**request)
                try:
                    time.sleep(.4)
                    assert not pending.done(),"Rust bypassed the Python-held reservation lock"
                finally:
                    holder.stdin.write("\n")
                    holder.stdin.flush()
                assert pending.result(timeout=15)["state"]=="completed"
        finally:
            holder.stdin.close()
            assert holder.wait(timeout=10)==0

        free=call("after",**request)["free_bytes"]
        big=min(free*3//4, 16*1024**4)
        assert free//2 < big < free
        with ThreadPoolExecutor(max_workers=2) as pool:
            jobs=[pool.submit(call,label,action="reserve",directories=[str(folder)],size_bytes=big)
                  for label,folder in (("after",first),("before",second))]
            results=[job.result(timeout=15) for job in jobs]
        winners=[result for result in results if result.get("reserved")]
        assert len(winners)==1 and {result["state"] for result in results}=={"completed","insufficient_space"},results
        assert call("after",action="release",reservation_id=winners[0]["reservation_id"])["released"]
        assert json.loads((profile/"torrentx-storage/reservations.json").read_text(encoding="utf-8-sig"))=={}
        assert tool(clients["after"],"subtitle_search",{"query":"control"})["error"]["code"]=="python_unavailable"
    finally:
        assert all(code==0 for code in [client.close() for client in clients.values()])
    medians={label:statistics.median(row["seconds"] for row in trials if row["version"]==label) for label in clients}
    audit={"success":True,"subprocess_lock_shared":True,"prevents_concurrent_overbooking":True,
           "bidirectional_ledger_compatibility":True,"no_python":True,"all_mcp_stopped":True,
           "medians_seconds":medians,"trials":trials,
           "before_program_sha256":helper.digest(args.before_bundle/"torrentx.exe"),
           "after_program_sha256":helper.digest(args.after_bundle/"torrentx.exe")}
    helper.write_json(out/"audit.json",audit)
    print(json.dumps({k:v for k,v in audit.items() if k!="trials"},indent=2))


if __name__ == "__main__":
    main()
