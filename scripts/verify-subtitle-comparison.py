"""Controlled real-MCP sample comparison, timing shift, cache and read-budget check.

python scripts/verify-subtitle-comparison.py --program PATH --ffprobe PATH --ffmpeg PATH --output NEW_DIRECTORY
Only generated local media and a loopback range server are used. No paid account.
"""
import argparse
import hashlib
import importlib.util
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import queue
import random
import re
import subprocess
import socket
import struct
import sys
import threading
import time
from urllib.parse import urlencode,urlsplit
from urllib.request import Request,urlopen


def timestamp(value):
    value=round(value*1000)
    return f"{value//3600000:02d}:{value//60000%60:02d}:{value//1000%60:02d},{value%1000:03d}"


def main():
    parser=argparse.ArgumentParser()
    for name in ("program","ffprobe","ffmpeg","output"):
        parser.add_argument("--"+name,type=Path,required=True)
    parser.add_argument("--rqbit",type=Path,help="Also verify actual local peer-to-peer sampling and service shutdown")
    parser.add_argument("--shared-reference", choices=("baseline", "coalesced"),
                        help="Measure overlapping reads of the same cold reference")
    parser.add_argument("--tagged-language", action="store_true",
                        help="Compare one-call language extraction with explicit index extraction")
    parser.add_argument("--repeated-tracks", choices=("baseline", "shared"),
                        help="Measure repeated identical subtitle header reads")
    args=parser.parse_args();root=args.output.resolve();root.mkdir(parents=True,exist_ok=False)
    repo=Path(__file__).resolve().parents[1]
    reference=[];rng=random.Random(20261024);start=6.0
    for index in range(470):
        start+=rng.uniform(.65,4.25)
        reference.append((start,start+rng.uniform(.45,1.7)))
    candidates={}
    for name in ("exact","offset","drift","cut","unrelated"):
        path=root/(name+".srt");lines=[]
        for index,(start,end) in enumerate(reference):
            if name=="offset":start+=7.3;end+=7.3
            if name=="drift":start=start*(25/23.976)+7;end=end*(25/23.976)+7
            if name=="cut":start+=18 if start>700 else 7;end+=18 if end>700 else 7
            if name=="unrelated":start=index*2.7;end=start+.4
            lines.append(f"{index+1}\n{timestamp(start)} --> {timestamp(end)}\n{'Reference' if name=='exact' else 'ترجمة تجريبية'} {index+1}\n")
        path.write_text("\n".join(lines),encoding="utf-8");candidates[name]=path
    video=root/"episode.mkv"
    subprocess.run([str(args.ffmpeg),"-hide_banner","-loglevel","error","-f","lavfi","-i","color=c=black:s=160x90:r=1:d=1200",
                    "-i",str(candidates["exact"]),"-map","0:v","-map","1:s","-c:v","libx264","-preset","ultrafast","-c:s","srt","-metadata:s:s:0","language=eng",str(video)],check=True,capture_output=True,timeout=30)
    video_bytes=video.read_bytes();reads=[];release_slow=threading.Event()
    spec=importlib.util.spec_from_file_location("workflow",repo/"scripts/verify-torrent-workflow.py")
    workflow=importlib.util.module_from_spec(spec);spec.loader.exec_module(workflow)
    peer_port,api_port=workflow.port(),workflow.port()
    info={"name":video.name,"length":len(video_bytes),"piece length":16384,"pieces":b"".join(hashlib.sha1(video_bytes[i:i+16384]).digest() for i in range(0,len(video_bytes),16384))}
    torrent_bytes=b""
    class Handler(BaseHTTPRequestHandler):
        def log_message(self,*_):pass
        def do_HEAD(self):
            self.send_response(200);self.send_header("Content-Length",str(len(video_bytes)));self.end_headers()
        def do_GET(self):
            path=urlsplit(self.path).path
            if path in ("/announce","/fixture.torrent"):
                data=workflow.bencode({"interval":1,"complete":1,"incomplete":0,"peers":socket.inet_aton("127.0.0.1")+struct.pack("!H",peer_port)}) if path=="/announce" else torrent_bytes
                self.send_response(200);self.send_header("Content-Length",str(len(data)));self.end_headers();self.wfile.write(data);return
            if path=="/slow.mkv":release_slow.wait(10)
            if path=="/shared.mkv":time.sleep(.03)
            match=re.fullmatch(r"bytes=(\d+)-(\d*)",self.headers.get("Range",""))
            if not match:self.send_error(400);return
            start=int(match[1]);end=min(int(match[2]) if match[2] else len(video_bytes)-1,len(video_bytes)-1)
            reads.append([start,end])
            self.send_response(206);self.send_header("Content-Length",str(end-start+1));self.send_header("Content-Range",f"bytes {start}-{end}/{len(video_bytes)}");self.end_headers()
            try:self.wfile.write(video_bytes[start:end+1])
            except ConnectionError:pass
    http=ThreadingHTTPServer(("127.0.0.1",0),Handler);http.daemon_threads=True
    origin=f"http://127.0.0.1:{http.server_port}"
    torrent_bytes=workflow.bencode({"announce":origin+"/announce","info":info})
    threading.Thread(target=http.serve_forever,daemon=True).start()
    flags=getattr(subprocess,"CREATE_NO_WINDOW",0)
    process=subprocess.Popen([str(args.program.resolve()),"--assets",str(repo/"resources"),"--python",sys.executable,"--rqbit",str(args.rqbit.resolve()) if args.rqbit else "missing-rqbit","--torrent-cache",str(root/"sessions"),"--ffprobe",str(args.ffprobe.resolve()),"mcp"],
                             stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True,encoding="utf-8",creationflags=flags,
                             env=dict(os.environ,TORRENTX_SKILL_DIR=str(repo/"skills/torrentx"),TORRENTX_CONFIG_DIR=str(root/"profile")))
    replies=queue.Queue()
    def reader():
        for line in process.stdout:replies.put(json.loads(line))
    threading.Thread(target=reader,daemon=True).start()
    counter=0
    def request(method,params):
        nonlocal counter
        counter+=1;identifier=counter
        process.stdin.write(json.dumps({"jsonrpc":"2.0","id":identifier,"method":method,"params":params})+"\n");process.stdin.flush()
        response=replies.get(timeout=20);assert response.get("id")==identifier,response
        (root/f"response-{identifier}.json").write_text(json.dumps(response,ensure_ascii=False,indent=2),encoding="utf-8")
        return response
    def compare(label,options):
        started=time.perf_counter();response=request("tools/call",{"name":"compare_subtitles","arguments":{"comparison":options}})
        assert not response.get("error"),response
        payload=json.loads(response["result"]["content"][0]["text"])
        assert payload["result"] is not None,payload
        value=payload["result"];audit["checks"].append({"name":label,"wall_ms":round((time.perf_counter()-started)*1000),"read_bytes_charged":value.get("read_bytes_charged"),"cache_hit":value.get("reference",{}).get("cache_hit"),"state":value["state"]})
        return value
    audit={"success":False,"checks":[],"server_stopped":False,"http_stopped":False}
    seeder=None;seed_log=None;service_directory=None
    original_hashes={name:hashlib.sha256(path.read_bytes()).hexdigest() for name,path in candidates.items()}
    try:
        request("initialize",{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"subtitle-comparison-verification","version":"1"}})
        tools=request("tools/list",{})["result"]["tools"]
        assert {"compare_subtitles","subtitle_shift","torrent_files","subtitle_tracks","subtitle_extract"}.issubset({tool["name"] for tool in tools})
        def extract(label,source,selector=None):
            target=root/(label+".srt")
            started=time.perf_counter()
            if selector is None:
                selector = {"stream_index": 1}
            response=request("tools/call",{"name":"subtitle_extract","arguments":{"source":source,**selector,"output_path":str(target),"limits":{"timeout_seconds":12,"max_read_bytes":8388608}}})
            payload=json.loads(response["result"]["content"][0]["text"])["result"]
            assert payload["state"]=="completed",payload
            assert payload["cues_written"]==len(reference) and payload["complete_track_verified"] is False,payload
            assert payload["timing_changed"] is False and payload["coverage"]=="all_indexed_packets",payload
            parsed=target.read_text(encoding="utf-8").replace("\r\n","\n").strip()
            assert parsed==candidates["exact"].read_text(encoding="utf-8").replace("\r\n","\n").strip()
            assert hashlib.sha256(target.read_bytes()).hexdigest()==payload["sha256"]
            audit["checks"].append({"name":label,"wall_ms":round((time.perf_counter()-started)*1000),"read_bytes_charged":payload["read_bytes_charged"],"cues_written":payload["cues_written"]})
            return payload
        options={"source":{"kind":"media","input":{"kind":"download_service","url":f"http://127.0.0.1:{http.server_port}/episode.mkv","size_bytes":len(video_bytes)}},
                 "stream_index":1,"candidates":[{"id":name,"path":str(path)} for name,path in candidates.items()],"max_offset_seconds":60}
        track_started = time.perf_counter()
        tracks=request("tools/call",{"name":"subtitle_tracks","arguments":{"source":options["source"]}})
        tracks_wall_ms = round((time.perf_counter() - track_started) * 1000)
        tracks=json.loads(tracks["result"]["content"][0]["text"])["result"]
        assert tracks["state"]=="completed" and len(tracks["tracks"])==1,tracks
        assert tracks["tracks"][0]["index"]==1 and tracks["tracks"][0]["language"]=="en",tracks
        assert tracks["tracks"][0]["sample_comparison_supported"] is True,tracks
        audit["subtitle_track_discovery"]={"read_bytes_charged":tracks["read_bytes_charged"],"no_general_inspection":True}
        if args.repeated_tracks:
            source = {"kind": "media", "input": {
                "kind": "download_service", "url": origin + "/shared.mkv",
                "size_bytes": len(video_bytes),
            }}
            calls = [{"id": str(i), "tool": "subtitle_tracks",
                      "arguments": {"source": source}} for i in range(12)]
            if args.repeated_tracks == "baseline":
                reads_before = len(reads)
                started = time.perf_counter()
                for call in calls:
                    response = request("tools/call", {"name": "subtitle_tracks", "arguments": call["arguments"]})
                    result = json.loads(response["result"]["content"][0]["text"])["result"]
                    assert result["tracks"] == tracks["tracks"]
                audit["sequential_track_reads"] = {
                    "calls": len(calls), "read_requests": len(reads) - reads_before,
                    "wall_ms": round((time.perf_counter() - started) * 1000)
                }
            reads_before = len(reads)
            started = time.perf_counter()
            response = request("tools/call", {"name": "read_batch", "arguments": {"calls": calls}})
            batch = json.loads(response["result"]["content"][0]["text"])
            assert [item["id"] for item in batch["results"]] == [call["id"] for call in calls]
            assert all(item["result"]["result"]["tracks"] == tracks["tracks"] for item in batch["results"])
            read_count = len(reads) - reads_before
            assert read_count == (12 if args.repeated_tracks == "baseline" else 1), read_count
            audit["repeated_track_reads"] = {
                "mode": args.repeated_tracks, "read_requests": read_count,
                "wall_ms": round((time.perf_counter() - started) * 1000),
                "same_tracks": True, "results": len(batch["results"]),
            }
        by_index = extract("extracted-http",options["source"])
        if args.tagged_language:
            baseline_ms = tracks_wall_ms + audit["checks"][-1]["wall_ms"]
            tagged = extract("extracted-by-language", options["source"], {"tagged_language": "en"})
            assert tagged["stream_index"] == 1 and tagged["sha256"] == by_index["sha256"]
            assert tagged["language_selection_evidence"] == "matroska_track_headers"
            audit["tagged_language"] = {
                "baseline_calls": 2, "new_calls": 1, "same_sha256": True,
                "baseline_wall_ms": baseline_ms, "new_wall_ms": audit["checks"][-1]["wall_ms"],
                "baseline_read_bytes": tracks["read_bytes_charged"] + by_index["read_bytes_charged"],
                "new_read_bytes": tagged["read_bytes_charged"],
            }
        ass_video=root/"episode-ass.mkv";expected_ass=root/"reference.ass";extracted_ass=root/"extracted.ass"
        subprocess.run([str(args.ffmpeg),"-hide_banner","-loglevel","error","-i",str(video),"-map","0:v","-map","0:s","-c:v","copy","-c:s","ass",str(ass_video)],check=True,capture_output=True,timeout=20)
        subprocess.run([str(args.ffmpeg),"-hide_banner","-loglevel","error","-i",str(ass_video),"-map","0:1","-c:s","copy",str(expected_ass)],check=True,capture_output=True,timeout=20)
        response=request("tools/call",{"name":"subtitle_extract","arguments":{"source":{"kind":"media","input":{"kind":"local_file","path":str(ass_video)}},"stream_index":1,"output_path":str(extracted_ass)}})
        ass_payload=json.loads(response["result"]["content"][0]["text"])["result"]
        assert ass_payload["state"]=="completed" and ass_payload["cues_written"]==len(reference),ass_payload
        normalize=lambda path:path.read_text(encoding="utf-8-sig").replace("\r\n","\n").strip()
        assert normalize(extracted_ass)==normalize(expected_ass),"ASS output differs from FFmpeg's independent demux"
        audit["ass_matches_independent_ffmpeg_demux"]=True
        first=compare("first_read",options)
        assert first["score_basis"]=="sampled_timing_heuristic_not_percentage_verified",first
        results={value["id"]:value for value in first["candidates"]}
        assert results["exact"]["verdict"]=="compatible_samples",first
        assert results["offset"]["verdict"]=="constant_offset",first
        assert abs(results["offset"]["suggested_offset_seconds"]+7.3)<=.15,first
        assert results["drift"]["verdict"]=="drift_detected",first
        assert results["cut"]["verdict"] in ("inconsistent_samples","uncertain"),first
        assert results["unrelated"]["verdict"]=="uncertain",first
        count=len(reads);second=compare("cached_reference",options)
        assert second["reference"]["cache_hit"] is True and second["read_bytes_charged"]==0 and len(reads)==count,second
        if args.shared_reference:
            shared_source = {"kind": "media", "input": {
                "kind": "download_service", "url": origin + "/shared.mkv",
                "size_bytes": len(video_bytes),
            }}
            ids = ("exact", "offset", "drift", "cut")
            calls = [{"id": name, "tool": "compare_subtitles", "arguments": {"comparison": {
                **options, "source": shared_source,
                "candidates": [{"id": name, "path": str(candidates[name])}],
            }}} for name in ids]
            before_reads = len(reads)
            started = time.perf_counter()
            response = request("tools/call", {"name": "read_batch", "arguments": {"calls": calls}})
            batch = json.loads(response["result"]["content"][0]["text"])
            comparisons = [item["result"]["result"] for item in batch["results"]]
            def stable(value):
                if isinstance(value, dict):
                    return {key: stable(item) for key, item in value.items()}
                if isinstance(value, list):
                    return [stable(item) for item in value]
                return round(value, 12) if isinstance(value, float) else value
            actual = [item["candidates"][0] for item in comparisons]
            expected = [results[name] for name in ids]
            if args.shared_reference == "baseline":
                assert stable(actual) == stable(expected)
            else:
                assert actual == expected
            hits = sum(item["reference"]["cache_hit"] for item in comparisons)
            assert hits == (0 if args.shared_reference == "baseline" else 3), comparisons
            audit["shared_reference"] = {
                "mode": args.shared_reference, "cache_hits": hits,
                "read_requests": len(reads) - before_reads,
                "bytes_charged": sum(item["read_bytes_charged"] for item in comparisons),
                "wall_ms": round((time.perf_counter() - started) * 1000),
                "identical_candidate_results": True,
            }
        low=compare("minimum_read_budget",{**options,"refresh_reference":True,"limits":{"timeout_seconds":2,"max_read_bytes":65536}})
        assert low["state"]=="partial" and low["read_bytes_charged"]<=65536,low
        if low.get("reference",{}).get("evidence_source")=="matroska_subtitle_cue_index":
            assert low["candidates"][0]["verdict"]=="compatible_samples",low
        else:
            # Older muxers can omit subtitle CueDuration; the packet fallback
            # must stay uncertain if its smaller read budget is exhausted.
            assert all(c["verdict"]=="uncertain" for c in low["candidates"]),low
        wrong=compare("wrong_stream",{**options,"stream_index":0})
        assert wrong["state"]=="partial" and all(c["verdict"]=="uncertain" for c in wrong["candidates"]),wrong
        slow=compare("deadline",{**options,"source":{"kind":"media","input":{"kind":"download_service","url":origin+"/slow.mkv","size_bytes":len(video_bytes)}},"limits":{"timeout_seconds":1}})
        assert slow["state"]=="partial" and slow["reason"]=="reference_timeout" and slow["elapsed_ms"]<3000,slow
        release_slow.set()
        shifted=root/"chosen.shifted.srt"
        shift=request("tools/call",{"name":"subtitle_shift","arguments":{"subtitle_path":str(candidates["offset"]),"offset_seconds":results["offset"]["suggested_offset_seconds"],"output_path":str(shifted)}})["result"]["structuredContent"]
        assert shift["state"]=="completed",shift
        after=compare("shifted_candidate",{**options,"candidates":[{"id":"shifted","path":str(shifted)}]})
        assert after["candidates"][0]["verdict"]=="compatible_samples",after
        if args.rqbit:
            seed_log=(root/"seeder.log").open("wb")
            seeder=subprocess.Popen([str(args.rqbit.resolve()),"--http-api-listen-addr",f"127.0.0.1:{api_port}","--listen-port",str(peer_port),"--disable-dht","--disable-upnp-port-forward","--disable-lsd","server","start","--disable-persistence",str(root)],stdout=seed_log,stderr=seed_log,creationflags=flags)
            api=f"http://127.0.0.1:{api_port}"
            def seed_request(path,data=None):
                with urlopen(Request(api+path,data=data,headers={"Content-Type":"application/x-bittorrent"}),timeout=2) as response:return json.load(response)
            deadline=time.monotonic()+10
            while True:
                try:seed_request("/");break
                except OSError:
                    assert seeder.poll() is None and time.monotonic()<deadline
                    time.sleep(.05)
            added=seed_request("/torrents?"+urlencode({"is_url":"false","overwrite":"true","output_folder":str(root)}),torrent_bytes)
            deadline=time.monotonic()+10
            while not seed_request(f"/torrents/{added['id']}/stats/v1").get("finished"):
                assert time.monotonic()<deadline;time.sleep(.05)
            files=request("tools/call",{"name":"torrent_files","arguments":{"reference":{"kind":"http","uri":origin+"/fixture.torrent","source_id":"controlled-fixture"},"resolve_http":False,"view":"full"}})
            listing=json.loads(files["result"]["content"][0]["text"])["result"]
            catalog=listing["torrent"];service_directory=Path(listing["service"]["working_directory"])
            assert catalog["info_hash_v1"]==hashlib.sha1(workflow.bencode(info)).hexdigest()
            p2p_source={"kind":"torrent","torrent":catalog,"file_id":catalog["files"][0]["id"]}
            catalog["resolved_reference"]={"kind":"magnet","uri":"magnet:?xt=urn:btih:"+catalog["info_hash_v1"]}
            # Reproduce an agent copying the catalog but omitting redundant hashes
            # on nested magnet references. btih must still resolve identically.
            for key in ("source_reference","resolved_reference"):
                if catalog.get(key,{}).get("kind")=="magnet":
                    catalog[key].pop("info_hash_v1",None)
            short_source={"kind":"torrent_file","reference":catalog["resolved_reference"],"file_id":p2p_source["file_id"]}
            tracks=request("tools/call",{"name":"subtitle_tracks","arguments":{"source":short_source}})
            tracks=json.loads(tracks["result"]["content"][0]["text"])["result"]
            assert tracks["state"]=="completed" and tracks["tracks"][0]["index"]==1,tracks
            p2p=compare("real_p2p",{**options,"source":short_source,"candidates":[{"id":"exact","path":str(candidates["exact"])}]})
            assert p2p["candidates"][0]["verdict"]=="compatible_samples",p2p
            assert p2p["source_identity"]==tracks["source_identity"],p2p
            extracted=extract("extracted-p2p",short_source)
            assert extracted["source_identity"]==tracks["source_identity"]
            audit["p2p_verified"]=True
        assert all(hashlib.sha256(path.read_bytes()).hexdigest()==original_hashes[name] for name,path in candidates.items())
        audit.update(success=True,verdicts={name:r["verdict"] for name,r in results.items()},video_bytes=len(video_bytes),sampled_cues=first["reference"]["sampled_cues"],originals_preserved=True)
    finally:
        process.stdin.close()
        try:process.wait(timeout=8)
        except subprocess.TimeoutExpired:process.kill();process.wait(timeout=5)
        audit["server_stopped"]=process.poll() is not None
        audit["server_exit_code"]=process.returncode
        audit["success"]=audit["success"] and process.returncode==0
        (root/"stderr.log").write_text(process.stderr.read(),encoding="utf-8")
        if seeder:
            seeder.terminate()
            try:seeder.wait(timeout=5)
            except subprocess.TimeoutExpired:seeder.kill();seeder.wait(timeout=5)
            audit["seeder_stopped"]=seeder.poll() is not None;seed_log.close()
        if service_directory:
            audit["inspection_session_removed"]=not service_directory.exists()
            audit["success"]=audit["success"] and audit["inspection_session_removed"]
        release_slow.set();http.shutdown();http.server_close();audit["http_stopped"]=True
        (root/"range-requests.json").write_text(json.dumps(reads))
        (root/"audit.json").write_text(json.dumps(audit,indent=2),encoding="utf-8")
    print(json.dumps(audit))
    assert audit["success"],audit


if __name__=="__main__":main()
