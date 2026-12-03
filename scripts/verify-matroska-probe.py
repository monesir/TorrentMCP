"""Compare bounded inspection with full FFprobe on controlled font-heavy Matroska.

Uses installed ffmpeg only to generate test media; never modifies a user video.
python scripts/verify-matroska-probe.py --program NEW_EXE --baseline-program OLD_EXE
  --ffmpeg FFMPEG --ffprobe FFPROBE --output NEW_DIRECTORY
"""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import time


def run(command, **kwargs):
    return subprocess.run([str(value) for value in command], capture_output=True,
                          timeout=90, **kwargs)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("program", "ffmpeg", "ffprobe", "output"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--baseline-program", type=Path)
    parser.add_argument("--font", type=Path, default=Path("C:/Windows/Fonts/arial.ttf"))
    args = parser.parse_args()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    repo = Path(__file__).resolve().parents[1]
    for language, text in (("en", "Reference dialogue"), ("ar", "ترجمة تجريبية")):
        (output / (language + ".srt")).write_text(
            "1\n00:00:00,000 --> 00:00:01,500\n" + text + "\n", encoding="utf-8")
    font = output / "large-font.ttf"
    with font.open("xb") as target:
        target.write(args.font.read_bytes())
        target.truncate(24 * 1024 * 1024)
    source = output / "font-heavy.mkv"
    command = [args.ffmpeg.resolve(), "-hide_banner", "-loglevel", "error",
               "-f", "lavfi", "-i", "testsrc2=size=160x90:rate=24:duration=2",
               "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=2",
               "-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000:duration=2",
               "-i", output / "en.srt", "-i", output / "ar.srt",
               "-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:s", "-map", "4:s",
               "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac", "-c:s", "srt",
               "-metadata:s:a:0", "language=eng", "-metadata:s:a:1", "language=ara",
               "-metadata:s:s:0", "language=eng", "-metadata:s:s:1", "language=ara",
               "-attach", font, "-metadata:s:t:0", "mimetype=application/x-truetype-font", source]
    generated = run(command)
    if generated.returncode:
        raise RuntimeError(generated.stderr.decode("utf-8", errors="replace"))
    source_hash = hashlib.sha256(source.read_bytes()).hexdigest()
    standard = run([args.ffprobe.resolve(), "-v", "error", "-show_streams", "-show_format",
                    "-of", "json", source])
    assert standard.returncode == 0, standard.stderr
    raw = json.loads(standard.stdout)
    (output / "ffprobe-full.json").write_text(json.dumps(raw, indent=2), encoding="utf-8")

    def inspect(program, name, budget):
        request = {"schema_version": 1, "operation": "inspect_media", "media": {
            "input": {"kind": "local_file", "path": str(source)},
            "limits": {"timeout_seconds": 30, "max_read_bytes": budget}}}
        started = time.perf_counter()
        result = run([program.resolve(), "--assets", repo / "resources", "--python", sys.executable,
                      "--ffprobe", args.ffprobe.resolve(), "agent", "--no-daemon"],
                     input=json.dumps(request).encode("utf-8"))
        wall_ms = round((time.perf_counter() - started) * 1000)
        (output / (name + ".stderr.log")).write_bytes(result.stderr)
        value = json.loads(result.stdout)
        (output / (name + ".json")).write_text(json.dumps(value, indent=2), encoding="utf-8")
        assert value["status"] == "completed", value
        return value["result"], wall_ms

    baseline, baseline_ms = (None, None)
    if args.baseline_program:
        baseline, baseline_ms = inspect(args.baseline_program, "baseline", 128 * 1024 * 1024)
    current, current_ms = inspect(args.program, "current", 65536)
    assert current["probe_method"] == "matroska_compact_headers", current
    assert current["format"]["file_size_bytes"] == source.stat().st_size
    assert current["read_bytes_charged"] <= 65536, current["read_bytes_charged"]
    streams = current["streams"]
    assert len(streams) == len(raw["streams"]) == 6
    for observed, expected in zip(streams, raw["streams"]):
        assert observed["index"] == expected["index"]
        assert observed["kind"] == expected["codec_type"]
        assert observed["codec"] == expected["codec_name"]
        for ours, theirs in (("width", "width"), ("height", "height"),
                            ("channels", "channels"), ("pixel_format", "pix_fmt")):
            assert observed[ours] == expected.get(theirs), (ours, observed, expected)
        assert observed["tags"] == expected.get("tags", {}), (observed, expected)
    assert [(s["kind"], s["language"]) for s in streams[:5]] == [
        ("video", None), ("audio", "en"), ("audio", "ar"), ("subtitle", "en"), ("subtitle", "ar")]
    assert streams[0]["component_bit_depth"]["value"] == 8
    if baseline:
        for before, after in zip(baseline["streams"], streams):
            assert before == after, (before, after)
        assert baseline["read_bytes_charged"] > 16 * 1024 * 1024
    assert hashlib.sha256(source.read_bytes()).hexdigest() == source_hash
    audit = {"success": True, "controlled_fixture": True, "source_sha256": source_hash,
             "source_bytes": source.stat().st_size, "stream_count": len(streams),
             "current_read_bytes": current["read_bytes_charged"], "current_wall_ms": current_ms,
             "baseline_read_bytes": baseline["read_bytes_charged"] if baseline else None,
             "baseline_wall_ms": baseline_ms, "streams_identical": True, "source_unchanged": True}
    (output / "audit.json").write_text(json.dumps(audit, indent=2), encoding="utf-8")
    print(json.dumps(audit))


if __name__ == "__main__":
    main()
