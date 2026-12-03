"""Bounded local timing adjustment. Originals are never edited in place."""
import importlib.util
import json
import math
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

TIMESTAMP_LINE = r"(?m)^\s*(\d{1,3}:\d{2}(?::\d{2})?[,.]\d{2,3})\s*-->\s*(\d{1,3}:\d{2}(?::\d{2})?[,.]\d{2,3})[^\n]*\n"


def read_text(path):
    with Path(path).open("rb") as source:
        raw = source.read(8 * 1024 * 1024 + 1)
    if len(raw) > 8 * 1024 * 1024:
        raise ValueError("Subtitle exceeds 8 MiB")
    for prefix, encoding in ((b"\xff\xfe", "utf-16-le"), (b"\xfe\xff", "utf-16-be"), (b"\xef\xbb\xbf", "utf-8")):
        if raw.startswith(prefix):
            return raw[len(prefix):].decode(encoding), encoding, prefix
    return raw.decode("utf-8"), "utf-8", b""


def cues(path):
    # Do not guess a lossy legacy encoding. The caller can convert a copy explicitly.
    text, _, _ = read_text(path)
    result = []
    if Path(path).suffix.lower() in (".ass", ".ssa"):
        fields = None
        for line in text.splitlines():
            if line.strip().lower() == "[events]":
                fields = []
            elif fields is not None and line.lower().startswith("format:"):
                fields = [part.strip().lower() for part in line.split(":", 1)[1].split(",")]
            elif fields and line.lower().startswith("dialogue:"):
                values = line.split(":", 1)[1].split(",", len(fields) - 1)
                record = dict(zip(fields, values))
                result.append((seconds(record["start"]), seconds(record["end"]), record["text"].strip()))
    else:
        matches = list(re.finditer(TIMESTAMP_LINE, text.replace("\r\n", "\n")))
        text = text.replace("\r\n", "\n")
        for index, match in enumerate(matches):
            end = matches[index + 1].start() if index + 1 < len(matches) else len(text)
            body = text[match.end():end]
            if Path(path).suffix.lower() == ".srt":
                # Embedded SubRip can contain blank lines inside one packet.
                # Bound its text by the next timestamp, removing only that
                # next cue's index, rather than truncating at the first blank.
                if index + 1 < len(matches):
                    body = re.sub(r"\n[ \t]*\d+[ \t]*$", "", body.rstrip())
                body = body.strip()
            else:
                body = re.split(r"\n[ \t]*\n", body, maxsplit=1)[0].strip()
            result.append((seconds(match[1]), seconds(match[2]), body))
    if not result or any(start < 0 or end <= start for start, end, _ in result):
        raise ValueError("No valid subtitle cues, or invalid cue times")
    return result


def seconds(value):
    parts = value.strip().replace(",", ".").split(":")
    total = 0.0
    for part in parts:
        total = total * 60 + float(part)
    return total


def retimed_bytes(original, adjusted):
    """Transfer only timestamps back onto the original document, including ASS styles/fonts."""
    text, encoding, prefix = read_text(original)
    def timestamp(value, template):
        separator = "," if "," in template else "."
        digits = len(template.rsplit(separator, 1)[1])
        unit = 10 ** digits
        ticks = round(value * unit)
        hours, remainder = divmod(ticks, 3600 * unit)
        minutes, remainder = divmod(remainder, 60 * unit)
        whole, fraction = divmod(remainder, unit)
        tail = f"{minutes:02d}:{whole:02d}{separator}{fraction:0{digits}d}"
        if template.count(":") == 1:
            return f"{hours*60+minutes:02d}:{whole:02d}{separator}{fraction:0{digits}d}"
        return f"{hours:0{len(template.split(':')[0])}d}:" + tail
    index = 0
    if Path(original).suffix.lower() in (".ass", ".ssa"):
        fields = None
        lines = []
        for line in text.splitlines(keepends=True):
            if line.strip().lower() == "[events]":
                fields = []
            elif fields is not None and line.lower().startswith("format:"):
                fields = [part.strip().lower() for part in line.split(":",1)[1].split(",")]
            elif fields and line.lower().startswith("dialogue:"):
                label, values = line.split(":",1)
                parts = values.split(",",len(fields)-1)
                for kind, value in zip(("start", "end"), adjusted[index][:2]):
                    position = fields.index(kind)
                    parts[position] = re.sub(r"\d+:\d{2}:\d{2}[.]\d{2,3}",lambda match:timestamp(value, match[0]),parts[position],count=1)
                line = label + ":" + ",".join(parts)
                index += 1
            lines.append(line)
        text = "".join(lines)
    else:
        def replace(match):
            nonlocal index
            start, end = adjusted[index][:2]
            index += 1
            # Preserve arrows, cue settings, line endings, numbering and text.
            value = match[0]
            end_start, end_end = match.start(2)-match.start(),match.end(2)-match.start()
            value = value[:end_start] + timestamp(end, match[2]) + value[end_end:]
            start_start, start_end = match.start(1)-match.start(),match.end(1)-match.start()
            return value[:start_start] + timestamp(start, match[1]) + value[start_end:]
        text = re.sub(TIMESTAMP_LINE,replace,text)
    if index != len(adjusted):
        raise ValueError("Not all subtitle cues could be retimed")
    return prefix + text.encode(encoding)


def validate_shift(subtitle_path, offset_seconds, output_path=None):
    if not isinstance(subtitle_path, str) or not Path(subtitle_path).is_file():
        raise ValueError("subtitle_path must name an existing subtitle")
    if type(offset_seconds) not in (int, float) or not math.isfinite(offset_seconds) or abs(offset_seconds) > 3600:
        raise ValueError("offset_seconds must be a finite number between -3600 and 3600")
    source = Path(subtitle_path)
    if source.suffix.lower() not in (".srt", ".ass", ".ssa", ".vtt"):
        raise ValueError("Use a supported text subtitle")
    if output_path is not None and (not isinstance(output_path, str) or not output_path):
        raise ValueError("Invalid output_path")
    output = Path(output_path) if output_path else source.with_name(source.stem + ".shifted" + source.suffix)
    if output.exists() or not output.parent.is_dir() or output.suffix.lower() != source.suffix.lower():
        raise ValueError("Choose a new output file preserving the subtitle extension")
    return output


def shift(subtitle_path, offset_seconds, output_path=None):
    output = validate_shift(subtitle_path, offset_seconds, output_path)
    before = cues(subtitle_path)
    adjusted = [(start + offset_seconds, end + offset_seconds, text) for start,end,text in before]
    if any(start < 0 for start,_,_ in adjusted):
        raise ValueError("Offset would produce negative timestamps; choose a matching subtitle instead of dropping cues")
    data = retimed_bytes(subtitle_path, adjusted)
    with output.open("xb") as target:
        target.write(data)
    return {"state":"completed", "success":True,"output_file":str(output),"offset_seconds":offset_seconds,
            "cue_count":len(adjusted),"original_preserved":True,"timing_status":"adjusted_unverified","tool":"torrentx_constant_offset"}


def validate_fields(request):
    if ("video_path" in request) == ("reference_subtitle_path" in request):
        raise ValueError("Supply exactly one video_path or reference_subtitle_path")
    for key in ("video_path", "subtitle_path", "reference_subtitle_path"):
        if key in request and (not isinstance(request[key], str) or not Path(request[key]).is_file()):
            raise ValueError(key + " must name an existing local file")
    if request.get("tool", "auto") not in ("auto", "alass", "lapse", "ffsubsync", "autosubsync"):
        raise ValueError("tool must be auto, alass, lapse, ffsubsync or autosubsync")
    if "reference_stream" in request and ("video_path" not in request or request.get("tool", "auto") not in ("auto", "ffsubsync")
            or not isinstance(request["reference_stream"], str) or not re.fullmatch(r"[as]:\d{1,4}", request["reference_stream"])):
        raise ValueError("reference_stream requires a local video and ffsubsync/auto; use a:0 or s:0 (zero-based within kind)")
    if type(request.get("timeout_seconds", 540)) is not int or not 1 <= request.get("timeout_seconds", 540) <= 540:
        raise ValueError("timeout_seconds must be 1..540")
    source = Path(request["subtitle_path"])
    if source.suffix.lower() not in (".srt", ".ass", ".ssa", ".vtt"):
        raise ValueError("Use a text subtitle: srt, ass, ssa or vtt")
    if request.get("tool") == "autosubsync" and ("reference_subtitle_path" in request or source.suffix.lower() != ".srt"):
        raise ValueError("autosubsync requires a video/audio reference and an SRT subtitle; use alass, lapse or ffsubsync for subtitle references")
    output = Path(request.get("output_path") or source.with_name(source.stem + ".synced" + source.suffix))
    if output.exists() or output.suffix.lower() != source.suffix.lower() or not output.parent.is_dir():
        raise ValueError("output_path must be a new file in an existing directory, preserving the subtitle extension")
    return output


def command(tool):
    directory = Path(__file__).resolve().parent
    if tool in ("alass", "lapse", "ffsubsync", "autosubsync"):
        from runtime_config import config_dir, read_json
        configured = read_json(config_dir() / "sync-engines.json").get(tool)
        if configured is not None:
            if not isinstance(configured, list) or not configured or any(not isinstance(a,str) or not a for a in configured):
                raise ValueError('Sync engine command must be a nonempty argv array')
            executable = Path(configured[0])
            if not executable.is_absolute() or not executable.is_file() or executable.suffix.lower() in ('.bat','.cmd'):
                raise ValueError('Sync engine command must start with an existing absolute executable')
            return tool, configured
    for name in ("alass-cli.exe", "alass.exe"):
        for folder in (directory / "bin" / "alass-windows64", directory / "bin" / "alass-windows64" / "bin"):
            path = folder / name
            if tool in ("auto", "alass") and path.is_file():
                return "alass", [str(path)]
    if tool in ("auto", "alass"):
        path = shutil.which("alass-cli") or shutil.which("alass")
        if path and Path(path).suffix.lower() not in (".bat", ".cmd"):
            return "alass", [path]
    if tool in ("auto", "ffsubsync"):
        path = shutil.which("ffsubsync") or shutil.which("ffs")
        if path:
            return "ffsubsync", [path]
        if importlib.util.find_spec("ffsubsync"):
            return "ffsubsync", [sys.executable, "-c", "import sys; from ffsubsync import main; sys.exit(main())"]
    # Lapse has unrelated namesakes; only run the explicitly configured build.
    if tool == "autosubsync":
        path = shutil.which("autosubsync")
        if path:
            return tool, [path]
    return None, None


def stop_process(process):
    if os.name == "nt":
        subprocess.run(["taskkill", "/PID", str(process.pid), "/T", "/F"], stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, timeout=15, creationflags=subprocess.CREATE_NO_WINDOW)
    else:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    process.kill()
    process.wait()


def cue_text_matches(original, adjusted, engine):
    if original == adjusted:
        return True
    if engine != "alass":
        return False
    # alass trims horizontal padding at line ends. Only tolerate that change:
    # word spacing, indentation, line breaks, markup and Unicode stay exact.
    # Published text still comes from the original via retimed_bytes(), never
    # from this normalized comparison or the engine's rewritten document.
    trim_line_ends = lambda text: re.sub(r"[ \t]+(?=\n|$)", "", text)
    return trim_line_ends(original) == trim_line_ends(adjusted)


def lapse_assessment(log_path):
    """Read LAPSE --json's own verdict, separately from independent verification."""
    with Path(log_path).open('rb') as stream:
        stream.seek(0, 2)
        stream.seek(max(0, stream.tell() - 65536))
        lines = stream.read().decode('utf-8', errors='replace').splitlines()
    for line in reversed(lines):
        try:
            report = json.loads(line)
        except ValueError:
            continue
        if isinstance(report, dict) and isinstance(report.get('verdict'), str):
            result = {'verdict':report['verdict'], 'source':'lapse_engine', 'whole_track_verified':False}
            for name in ('sigma', 'agreement', 'confidence', 'margin'):
                value = report.get(name)
                if type(value) in (int, float) and math.isfinite(value):
                    result[name] = value
            return result
    return {'verdict':'not_reported', 'source':'lapse_engine', 'whole_track_verified':False}


def alass_reference_copy(reference, directory):
    """Give alass strict SubRip without changing the extracted reference."""
    if Path(reference).suffix.lower() != ".srt":
        return reference
    rows = cues(reference)
    def stamp(value):
        ticks = round(value * 1000)
        hours, ticks = divmod(ticks, 3600000)
        minutes, ticks = divmod(ticks, 60000)
        whole, fraction = divmod(ticks, 1000)
        return f"{hours:02d}:{minutes:02d}:{whole:02d},{fraction:03d}"
    blocks = []
    for start, end, text in rows:
        # Empty reference cues carry no dialogue for alignment. Internal blank
        # lines are a SubRip separator to alass, so omit them in this input only.
        lines = [line for line in text.splitlines() if line.strip()]
        if lines:
            blocks.append(f"{len(blocks)+1}\n{stamp(start)} --> {stamp(end)}\n" + "\n".join(lines))
    if not blocks:
        raise ValueError("Reference subtitle contains no dialogue cues")
    prepared = directory / "alass-reference.srt"
    prepared.write_text("\n\n".join(blocks) + "\n", encoding="utf-8")
    return str(prepared)


def _synchronize_once(video_path, subtitle_path, output_path=None, *, reference_subtitle_path=None, reference_stream=None, tool="auto", timeout_seconds=540):
    request = {"subtitle_path":subtitle_path,"tool":tool,"timeout_seconds":timeout_seconds}
    if video_path is not None:
        request["video_path"] = video_path
    if reference_subtitle_path is not None:
        request["reference_subtitle_path"] = reference_subtitle_path
    if reference_stream is not None:
        request["reference_stream"] = reference_stream
    if output_path is not None:
        request["output_path"] = output_path
    output = validate_fields(request)
    try:
        before = cues(subtitle_path)
    except (ValueError, UnicodeError, KeyError):
        return {"success":False,"state":"failed","error":{"code":"invalid_subtitle","message":"Input must contain valid UTF-8/UTF-16 timed text; convert legacy encodings on a copy first"}}
    engine, executable = command("ffsubsync" if reference_stream and tool == "auto" else tool)
    if not executable:
        return {"success":False,"state":"needs_dependency","error":{"code":"sync_tool_unavailable","message":"Install alass or ffsubsync locally; ffmpeg is required for a video reference"}}
    reference = str(Path(reference_subtitle_path or video_path).resolve())
    with tempfile.TemporaryDirectory(prefix="torrentx-sync-", dir=output.parent) as temporary:
        root = Path(temporary)
        source = root / ("input" + Path(subtitle_path).suffix)
        destination = root / ("output" + output.suffix)
        shutil.copyfile(subtitle_path, source)
        if engine == "alass" and reference_subtitle_path:
            reference = alass_reference_copy(reference, root)
        if engine in ("alass", "autosubsync"):
            arguments = executable + [reference,str(source),str(destination)]
        elif engine == "lapse":
            # Configured argv uses explicit placeholders for the installed build.
            replacements = {"{reference}":reference,"{subtitle}":str(source),"{output}":str(destination)}
            if not all(marker in executable for marker in replacements):
                raise ValueError('Configured lapse argv must include {reference}, {subtitle} and {output}')
            arguments = [replacements.get(arg,arg) for arg in executable]
        else:
            arguments = executable + [reference,"-i",str(source),"-o",str(destination)]
        if engine == "ffsubsync" and video_path:
            selected_stream = reference_stream or "a:0"
            arguments += ["--reference-stream", selected_stream]
            if selected_stream.startswith("a:"):
                arguments += ["--vad", "webrtc"]
        # No first-three-minutes shortcut and no parsing a log to invent a fallback shift.
        with (root / "engine.log").open("wb") as log:
            process = subprocess.Popen(arguments, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                                       creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
                                       start_new_session=os.name != "nt")
            try:
                code = process.wait(timeout=timeout_seconds)
            except subprocess.TimeoutExpired:
                stop_process(process)
                return {"success":False,"state":"failed","tool":engine,"error":{"code":"sync_timeout","message":"Synchronization exceeded its deadline; original preserved"}}
        assessment = lapse_assessment(root / 'engine.log') if engine == 'lapse' else None
        if engine == 'lapse' and (code == 3 or (assessment['verdict'] not in ('solid', 'not_reported'))):
            return {'success':False,'state':'uncertain','tool':engine,'exit_code':code,'engine_assessment':assessment,
                    'error':{'code':'sync_uncertain','message':'LAPSE did not report a solid alignment; original preserved'}}
        if code != 0 or not destination.is_file():
            return {"success":False,"state":"failed","tool":engine,"exit_code":code,
                    "error":{"code":"sync_engine_failed","message":"Engine did not successfully create a new subtitle"}}
        try:
            after = cues(destination)
            if len(before) != len(after) or any(not cue_text_matches(a[2], b[2], engine) for a, b in zip(before, after)):
                raise ValueError("Cue text or count changed")
            preserved = root / ("preserved" + output.suffix)
            preserved.write_bytes(retimed_bytes(subtitle_path, after))
            after = cues(preserved)
        except (ValueError, UnicodeError, KeyError):
            return {"success":False,"state":"failed","tool":engine,"error":{"code":"invalid_sync_output","message":"Output did not preserve valid subtitle cues and text"}}
        # Exclusive creation prevents clobbering originals, old outputs or concurrent files.
        with output.open("xb") as target:
            target.write(preserved.read_bytes())
    positions = sorted({0,len(before)//2,len(before)-1})
    reference_kind = "subtitle" if reference_subtitle_path else "embedded_subtitle" if reference_stream and reference_stream.startswith("s:") else "video_audio" if engine == "ffsubsync" else "video_engine_default"
    return {"success":True,"state":"completed","output_file":str(output),"tool":engine,
            "engine_assessment":assessment,
            "timing_status":"adjusted_unverified","reference_kind":reference_kind,
            "reference_stream":(reference_stream or "a:0") if video_path and engine == "ffsubsync" else None,
            "reference_scope":"whole_reference","cue_count":len(after),"original_preserved":True,
            "changed_cues":sum(a[:2]!=b[:2] for a,b in zip(before,after)),
            "sampled_offsets_seconds":[{"cue":index+1,"start_delta":round(after[index][0]-before[index][0],3),"end_delta":round(after[index][1]-before[index][1],3)} for index in positions],
            "note":"Engine execution and cue preservation verified; whole-work dialogue alignment and translation quality still require review"}


def verify_reference_timings(candidate, reference):
    """Conservative independent samples, not whole-work or translation proof."""
    from bisect import bisect_left
    ref = [a for a,_,_ in cues(reference)]
    sub = sorted(a for a,_,_ in cues(candidate))
    if len(ref)<12 or len(sub)<12 or max(ref)-min(ref)<30:
        return {"verdict":"uncertain","reason":"insufficient_reference_coverage","whole_track_verified":False}
    def fraction(times, offset):
        hits=0
        for value in times:
            at=bisect_left(sub,value-offset)
            if any(abs(sub[i]+offset-value)<=.35 for i in (at-1,at) if 0<=i<len(sub)):hits+=1
        return hits/len(times)
    span=(max(ref)-min(ref))/3
    windows=[]
    for window in range(3):
        low=min(ref)+window*span;high=low+span
        times=[v for v in ref if low<=v<(high if window<2 else high+1)]
        if len(times)<4:
            return {"verdict":"uncertain","reason":"sparse_reference_window","whole_track_verified":False}
        score=fraction(times,0)
        alternative=max(fraction(times,offset) for offset in (-30,-10,-3,-1,1,3,10,30))
        windows.append({'start':low,'end':high,'cues':len(times),'onset_match_fraction':score,'alternative_margin':score-alternative})
    compatible=all(w['onset_match_fraction']>=.7 and w['alternative_margin']>=.1 for w in windows)
    return {'verdict':'compatible_samples' if compatible else 'uncertain','windows':windows,
            'basis':'Three reference onset windows; score is not a verified dialogue percentage','whole_track_verified':False}


def _try_uniform_fps(subtitle_path, reference_path, output, deadline):
    """Avoid an engine process only when the complete supplied reference agrees."""
    from subtitle_affine import fit_uniform_fps, MAX_RESIDUAL_SECONDS
    try:
        before, reference = cues(subtitle_path), cues(reference_path)
        fitted = fit_uniform_fps(reference, before)
        if fitted is None or time.monotonic() >= deadline:
            return None
        data = retimed_bytes(subtitle_path, fitted['adjusted'])
        # Reparse the serialized timestamps as well: ASS rounding, for example,
        # can make a good floating-point model unsuitable for the actual file.
        with tempfile.TemporaryDirectory(prefix='torrentx-affine-', dir=output.parent) as directory:
            trial = Path(directory) / ('adjusted' + output.suffix)
            trial.write_bytes(data)
            after = cues(trial)
            if len(after) != len(reference) or any(a[2] != b[2] for a, b in zip(before, after)):
                return None
            residual = max(abs(a[i]-b[i]) for a, b in zip(after, reference) for i in (0, 1))
            if residual > MAX_RESIDUAL_SECONDS + 1e-9:
                return None
            verification = verify_reference_timings(trial, reference_path)
            if verification['verdict'] != 'compatible_samples' or time.monotonic() >= deadline:
                return None
    except (ValueError, UnicodeError, KeyError, IndexError, OSError):
        return None
    verification.update(every_parsed_boundary_checked=True, paired_cues=len(after),
                        max_boundary_residual_ms=round(residual*1000, 4),
                        boundary_basis='All ordered starts and ends in the supplied reference; not reference completeness or text quality')
    with output.open('xb') as stream:
        stream.write(data)
    return {'success':True, 'state':'completed', 'output_file':str(output),
            'tool':'torrentx_verified_affine', 'reference_kind':'subtitle', 'reference_scope':'whole_reference',
            'original_preserved':True, 'cue_count':len(after), 'timing_status':'compatible_samples',
            'whole_track_verified':False, 'verification':verification,
            'affine_model':{k:v for k,v in fitted.items() if k != 'adjusted'},
            'attempts':[{'tool':'torrentx_verified_affine','state':'completed','verification':verification}]}


def synchronize(video_path, subtitle_path, output_path=None, *, reference_subtitle_path=None, reference_stream=None, tool="auto", timeout_seconds=540, prior_sync_seconds=0):
    # Validate before discovering/running engines, including when none is present.
    request={'subtitle_path':subtitle_path,'tool':tool,'timeout_seconds':timeout_seconds}
    if video_path is not None:request['video_path']=video_path
    if reference_subtitle_path is not None:request['reference_subtitle_path']=reference_subtitle_path
    if reference_stream is not None:request['reference_stream']=reference_stream
    if output_path is not None:request['output_path']=output_path
    output=validate_fields(request)
    deadline=time.monotonic()+timeout_seconds-prior_sync_seconds
    if tool == 'auto' and reference_subtitle_path:
        affine = _try_uniform_fps(subtitle_path, reference_subtitle_path, output, deadline)
        if affine is not None:
            return affine
    engines=[tool] if tool!='auto' else ['ffsubsync'] if reference_stream else ['lapse','alass']
    available=[]
    for name in engines:
        # AutoSubSync's published CLI only supports SRT against video/audio.
        if name == 'autosubsync' and (reference_subtitle_path or Path(subtitle_path).suffix.lower() != '.srt'):
            continue
        actual,executable=command(name)
        if executable and actual not in available:available.append(actual)
    if not available:
        return {'success':False,'state':'needs_dependency','error':{'code':'sync_tool_unavailable','message':'Configure LAPSE or install alass for auto; ffsubsync and autosubsync remain explicitly selectable'}}
    attempts=[];best=None
    with tempfile.TemporaryDirectory(prefix='torrentx-fallback-',dir=output.parent) as directory:
        for index,name in enumerate(available):
            remaining=deadline-time.monotonic()
            if remaining<=0:break
            budget=max(1,int(remaining)//(len(available)-index))
            candidate=Path(directory)/(name+output.suffix)
            try:
                result=_synchronize_once(video_path,subtitle_path,str(candidate),reference_subtitle_path=reference_subtitle_path,
                                         reference_stream=reference_stream,tool=name,timeout_seconds=budget)
            except OSError:
                result={'success':False,'state':'failed','tool':name,'error':{'code':'sync_engine_unavailable','message':'Engine could not start; original preserved'}}
            verification={'verdict':'uncertain','reason':'no_independent_subtitle_reference','whole_track_verified':False}
            if result.get('success') and reference_subtitle_path:
                verification=verify_reference_timings(candidate,reference_subtitle_path)
            attempts.append({'tool':name,'state':result['state'],'error':result.get('error'),
                             'engine_assessment':result.get('engine_assessment'),'verification':verification})
            if result.get('success'):
                compatible = verification['verdict']=='compatible_samples'
                engine_solid = name != 'lapse' or (result.get('engine_assessment') or {}).get('verdict')=='solid'
                accepted = compatible or (not reference_subtitle_path and engine_solid)
                if best is None or accepted:best=(candidate,result,verification)
                if accepted:break
        if best:
            candidate,result,verification=best
            with output.open('xb') as stream:stream.write(candidate.read_bytes())
            return {**result,'output_file':str(output),'attempts':attempts,'verification':verification,
                    'timing_status':'compatible_samples' if verification['verdict']=='compatible_samples' else 'adjusted_unverified',
                    'whole_track_verified':False}
    return {**result,'attempts':attempts} if attempts else {'success':False,'state':'failed','error':{'code':'sync_timeout','message':'Shared synchronization deadline expired'}}
