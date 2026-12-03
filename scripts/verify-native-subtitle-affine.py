"""Compare automatic FPS correction before and after the native port on ssh pc."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import time

spec = importlib.util.spec_from_file_location("benchmark", Path(__file__).with_name("benchmark-subtitle-paths.py"))
helper = importlib.util.module_from_spec(spec)
spec.loader.exec_module(helper)

SCALES = (24 / 25, 25 / 24, (24000 / 1001) / 25, 25 / (24000 / 1001), 1000 / 1001, 1001 / 1000)


def raw(client, tool, arguments):
    reply = client.request("tools/call", {"name": tool, "arguments": arguments})
    return reply.get("structuredContent") or json.loads(reply["content"][0]["text"])


def write_subtitle(path, rows, encoding="utf-8"):
    document = "\r\n\r\n".join(f"{i}\r\n{helper.timestamp(a)} --> {helper.timestamp(b)}\r\n{text}"
                              for i, (a, b, text) in enumerate(rows, 1)) + "\r\n"
    path.write_bytes(document.encode(encoding))


def main():
    p = argparse.ArgumentParser(description=__doc__)
    for name in ("before-bundle", "after-bundle", "output", "fixtures"):
        p.add_argument("--" + name, type=Path, required=True)
    args = p.parse_args()
    out = args.output.resolve()
    out.mkdir(parents=True)
    real = (args.fixtures / "reference-ar.srt").resolve()
    expected = helper.cues(real)
    real_source = out / "anime-fps.srt"
    helper.make_candidate(expected, real_source, "fps_drift", expected[-1][1])
    cases = [("anime", real_source, real, expected, "utf-8-sig", True)]
    target = [(10 + i * 8.13 + (i*i % 11)*.037, 12 + i*8.13 + (i*i % 11)*.037, f"سطر {i}") for i in range(48)]
    ref = out / "irregular-reference.srt"
    write_subtitle(ref, target)
    for i, scale in enumerate(SCALES):
        candidate = out / f"scale-{i}.srt"
        encoding = "utf-16" if i == 0 else "utf-8-sig"
        write_subtitle(candidate, [(a/scale+7.3, b/scale+7.3, text) for a,b,text in target], encoding)
        cases.append((f"scale-{i}", candidate, ref, helper.cues(ref), encoding, True))
    damaged = out / "one-mismatched-boundary.srt"
    rows = [(a/.96+7.3, b/.96+7.3, text) for a,b,text in target]
    a,b,t = rows[27]
    rows[27] = (a, b+.1, t)
    write_subtitle(damaged, rows)
    cases.append(("one-mismatched-boundary", damaged, ref, None, "utf-8", False))
    periodic = [(i*10+10,i*10+12,f"سطر {i}") for i in range(48)]
    periodic_ref, periodic_candidate = out/"periodic-ref.srt", out/"periodic-candidate.srt"
    write_subtitle(periodic_ref, periodic)
    write_subtitle(periodic_candidate, [(a/.96+7.3,b/.96+7.3,text) for a,b,text in periodic])
    cases.append(("periodic", periodic_candidate, periodic_ref, None, "utf-8", False))
    piecewise = out / "anime-piecewise.srt"
    helper.make_candidate(expected, piecewise, "piecewise", expected[-1][1])
    cases.append(("piecewise", piecewise, real, expected, "utf-8", False))
    protected = {str(path):helper.digest(path) for _,candidate,reference,*_ in cases for path in (candidate,reference)}

    def inspect(path, original, reference, encoding):
        if encoding == "utf-16":
            data = path.read_bytes()
            assert data.startswith(b"\xff\xfe")
            utf8 = path.with_suffix(".utf8.srt")
            utf8.write_bytes(data.decode("utf-16").encode())
            rows = helper.cues(utf8)
        else:
            rows = helper.cues(path)
        assert len(rows) == len(reference)
        assert [r[2] for r in rows] == [r[2] for r in reference]
        assert path.read_bytes().startswith(b"\xef\xbb\xbf") == original.read_bytes().startswith(b"\xef\xbb\xbf")
        return max(abs(a[i]-b[i])*1000 for a,b in zip(rows,reference) for i in (0,1))

    mcps, trials = {}, []
    statuses = []
    no_python = False
    build = {"before":args.before_bundle.resolve(), "after":args.after_bundle.resolve()}
    try:
        for label,bundle in build.items():
            directory = out/label
            directory.mkdir()
            profile = directory/"profile"
            profile.mkdir()
            shutil.copyfile(args.fixtures/"profile/sync-engines.json", profile/"sync-engines.json")
            c = helper.Mcp(bundle,directory,dict(os.environ,TORRENTX_CONFIG_DIR=str(profile)))
            mcps[label] = c
            c.request("initialize",{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"fps-port","version":"1"}})
            tools = {tool["name"] for tool in c.request("tools/list", {})["tools"]}
            assert "subtitle_sync" in tools
        for name,source,reference,known,encoding,affine in cases:
            for repeat in range(7 if name=="anime" else 1):
                order=("before","after") if repeat%2==0 else ("after","before")
                for label in order:
                    output=out/f"{name}-{repeat}-{label}.srt"
                    request={"subtitle_path":str(source),"reference_subtitle_path":str(reference),"output_path":str(output)}
                    started=time.perf_counter()
                    result=raw(mcps[label],"subtitle_sync",request)
                    elapsed=time.perf_counter()-started
                    tool=result.get("tool")
                    if affine:
                        assert result["state"]=="completed" and tool=="torrentx_verified_affine",result
                        assert result["verification"]["every_parsed_boundary_checked"] is True and result["whole_track_verified"] is False
                    else:
                        assert tool != "torrentx_verified_affine",result
                        assert result["attempts"][0]["tool"] == "lapse",result
                        if known:
                            assert result["state"]=="completed",result
                    error=inspect(output,source,known,encoding) if known else None
                    if error is not None:
                        assert error <= (2.00001 if affine else 25), (name,label,error)
                    status=raw(mcps[label],"execution_status",{"job_id":result["job_id"]})
                    assert status["state"]==result["state"],status
                    if result["state"]=="completed":
                        assert status["operation"]=="status",status
                    trials.append({"case":name,"repeat":repeat,"version":label,"seconds":elapsed,"tool":tool,"max_boundary_error_ms":error})
        # Explicit LAPSE must still win even for a document the affine path can fit.
        request={"subtitle_path":str(real_source),"reference_subtitle_path":str(real),"tool":"lapse","output_path":str(out/"explicit-lapse.srt")}
        result=raw(mcps["after"],"subtitle_sync",request)
        assert result["state"]=="completed" and result["tool"]=="lapse",result
        assert inspect(Path(request["output_path"]),real_source,expected,"utf-8") <= 25
        assert raw(mcps["after"],"subtitle_sync",request)["state"]=="failed"
        assert all(helper.digest(Path(path))==digest for path,digest in protected.items())
    finally:
        statuses.extend(c.close() for c in mcps.values())
        assert all(code==0 for code in statuses),statuses

    directory=out/"missing-python"
    directory.mkdir()
    popen=subprocess.Popen
    def spawn_without_python(argv, **options):
        assert argv[-1]=="mcp"
        return popen([argv[0],"--python",str(directory/"missing.exe"),"mcp"],**options)
    helper.subprocess.Popen=spawn_without_python
    try:
        c=helper.Mcp(build["after"],directory,dict(os.environ,TORRENTX_CONFIG_DIR=str(directory/"profile")))
    finally:
        helper.subprocess.Popen=popen
    try:
        c.request("initialize",{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"fps-no-python","version":"1"}})
        output=directory/"sync.srt"
        result=raw(c,"subtitle_sync",{"subtitle_path":str(real_source),"reference_subtitle_path":str(real),"output_path":str(output)})
        assert result["state"]=="completed" and result["tool"]=="torrentx_verified_affine", result
        assert inspect(output,real_source,expected,"utf-8")<=2.00001
        assert raw(c,"execution_status",{"job_id":result["job_id"]})["state"]=="completed"
        uncertain=raw(c,"subtitle_sync",{"subtitle_path":str(periodic_candidate),"reference_subtitle_path":str(periodic_ref),"output_path":str(directory/"uncertain.srt")})
        assert uncertain["error"]["code"]=="python_unavailable" and not (directory/"uncertain.srt").exists(),uncertain
        no_python=True
    finally:
        assert c.close()==0
    medians={label:statistics.median(row["seconds"] for row in trials if row["case"]=="anime" and row["version"]==label) for label in build}
    audit={"success":True,"all_mcp_stopped":True,"no_python":no_python,"trials":trials,"anime_median_seconds":medians,
           "anime_cues":len(expected),"explicit_lapse":True,"protected_sha256":protected,
           "program_sha256":{label:helper.digest(bundle/"torrentx.exe") for label,bundle in build.items()}}
    helper.write_json(out/"audit.json",audit)
    print(json.dumps({k:v for k,v in audit.items() if k not in ("protected_sha256","trials")},indent=2))


if __name__ == "__main__":
    main()
