"""Compare local subtitle repair and duplicate detection against Python via MCP."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import statistics
import time
import importlib.util

spec = importlib.util.spec_from_file_location("subtitle_benchmark", Path(__file__).with_name("benchmark-subtitle-paths.py"))
helper = importlib.util.module_from_spec(spec)
spec.loader.exec_module(helper)


def call(client, tool, arguments):
    raw = client.request("tools/call", {"name": tool, "arguments": arguments})
    return raw.get("structuredContent") or json.loads(raw["content"][0]["text"])


def fingerprint(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("before-bundle", "after-bundle", "output", "real-subtitle"):
        parser.add_argument("--" + name, type=Path, required=True)
    args = parser.parse_args()
    out = args.output.resolve()
    out.mkdir(parents=True)
    source = args.real_subtitle.resolve()
    inputs = [source]
    trials, clients = [], {}
    repair = "subtitle_repair_encoding"
    dedup = "subtitle_deduplicate"

    def fixture(name, text, encoding, bom=b""):
        path = out / name
        path.write_bytes(bom + text.encode(encoding))
        inputs.append(path)
        return path

    ass = "[Events]\r\nFormat: Layer, End, Start, Style, Text\r\nDialogue: 0,0:00:12.00,0:00:10.00,Default,{\\i1}سلام\\Nف، \\i0\r\n"
    srt = "1\r\n00:00:10,000 --> 00:00:12,000\r\nسلام\r\n\r\nف، \\i0\r\n"
    vtt = "WEBVTT\n\n00:10.000 --> 00:12.000 align:start\nسلام ف، \\i0\n"
    repaired_inputs = []
    for ext, text in (("ass", ass), ("ssa", ass), ("srt", srt), ("vtt", vtt)):
        mangled = "".join(bytes([b]).decode("cp1252", errors="surrogateescape") if b not in (0x81, 0x8d, 0x8f, 0x90, 0x9d) else chr(b) for b in text.encode())
        for encoding, bom in (("utf-8", b""), ("utf-8", b"\xef\xbb\xbf"), ("utf-16-le", b"\xff\xfe"), ("utf-16-be", b"\xfe\xff")):
            path = fixture(f"broken-{len(repaired_inputs)}.{ext}", mangled, encoding, bom)
            repaired_inputs.append((path, bom + text.encode(encoding)))
    clean = fixture("clean.ass", ass, "utf-8")
    plain = fixture("clean.srt", srt, "utf-8")
    vtt_path = fixture("clean.vtt", vtt, "utf-8")
    other = fixture("punctuation.srt", srt.replace("،", "!"), "utf-8")
    other_tagged = fixture("punctuation.vtt", vtt.replace("،", "!").replace("سلام", "<b>سلام</b>"), "utf-8")
    nfc = fixture("nfc.srt", srt.replace("سلام", "é"), "utf-8")
    nfd = fixture("nfd.srt", srt.replace("سلام", "e\u0301"), "utf-8")
    corpus = [clean, other, source, plain, other_tagged, vtt_path, nfc, nfd, source]
    protected = {path: fingerprint(path) for path in inputs}

    try:
        for label, bundle in (("before", args.before_bundle), ("after", args.after_bundle)):
            folder = out / label
            folder.mkdir()
            client = helper.Mcp(bundle.resolve(), folder, dict(os.environ, TORRENTX_CONFIG_DIR=str(folder / "profile")))
            clients[label] = client
            client.request("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "native-local-subtitles", "version": "1"}})
            tools = {tool["name"] for tool in client.request("tools/list", {})["tools"]}
            assert {repair, dedup} <= tools
        for index, (path, expected) in enumerate(repaired_inputs):
            receipts = []
            for label, client in clients.items():
                target = out / f"repaired-{index}-{label}{path.suffix}"
                arguments = {"subtitle_path": str(path), "output_path": str(target)}
                result = call(client, repair, arguments)
                assert result["state"] == "completed", result
                assert target.read_bytes() == expected and result["output_sha256"] == fingerprint(target)
                status = call(client, "execution_status", {"job_id": result["job_id"]})
                assert status["state"] == "completed" and status["operation"] == "status" and status["output_sha256"] == result["output_sha256"], status
                assert call(client, repair, arguments)["state"] == "failed"
                assert target.read_bytes() == expected
                receipts.append({k:v for k,v in result.items() if k not in ("job_id", "output_file")})
            assert receipts[0] == receipts[1], receipts
        for label, client in clients.items():
            target = out / f"clean-must-fail-{label}.ass"
            result = call(client, repair, {"subtitle_path": str(clean), "output_path": str(target)})
            assert result["state"] == "failed" and not target.exists(), result
            for paths in ([], [str(source)] * 33, [str(out / "missing.srt")]):
                assert call(client, dedup, {"paths": paths})["state"] == "failed"
        for repeat in range(7):
            order = ("before", "after") if repeat % 2 == 0 else ("after", "before")
            duplicate_results = []
            path, expected = repaired_inputs[0]
            for label in order:
                client = clients[label]
                target = out / f"paired-{repeat}-{label}{path.suffix}"
                for tool, arguments in ((repair, {"subtitle_path": str(path), "output_path": str(target)}), (dedup, {"paths": list(map(str, corpus))})):
                    start = time.perf_counter()
                    result = call(client, tool, arguments)
                    seconds = time.perf_counter() - start
                    assert result["state"] == "completed", result
                    trials.append({"operation": tool, "version": label, "repeat": repeat + 1, "seconds": seconds})
                    if tool == repair:
                        assert target.read_bytes() == expected
                    else:
                        duplicate_results.append(result)
            assert duplicate_results[0] == duplicate_results[1], duplicate_results
            assert duplicate_results[0]["duplicate_groups"] == [[0, 3, 5], [1, 4], [2, 8], [6, 7]], duplicate_results[0]
        assert all(fingerprint(path) == digest for path, digest in protected.items())
    finally:
        exits = {label: client.close() for label, client in clients.items()}
        assert all(code == 0 for code in exits.values()), exits
    medians = {tool: {version: statistics.median(r["seconds"] for r in trials if r["operation"] == tool and r["version"] == version) for version in ("before", "after")} for tool in (repair, dedup)}
    audit = {"success": True, "repair_byte_cases": len(repaired_inputs), "duplicate_input_count": len(corpus),
             "duplicate_group_order": duplicate_results[0]["duplicate_groups"], "medians_seconds": medians,
             "trials": trials, "real_subtitle_sha256": protected[source], "all_mcp_stopped": True,
             "before_program_sha256": fingerprint(args.before_bundle / "torrentx.exe"),
             "after_program_sha256": fingerprint(args.after_bundle / "torrentx.exe")}
    (out / "audit.json").write_text(json.dumps(audit, indent=2), encoding="utf-8")
    print(json.dumps({k:v for k,v in audit.items() if k != "trials"}, indent=2))


if __name__ == "__main__":
    main()
