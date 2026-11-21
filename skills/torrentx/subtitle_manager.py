import os
import sys
import json
import re
import urllib.request
import urllib.parse
import urllib.error
import zipfile
import io
import subprocess
import shutil

try:
    sys.stdout.reconfigure(encoding='utf-8', errors='replace')
except Exception:
    pass

from runtime_config import config_dir
CONFIG_PATH = str(config_dir() / "subtitles.json")

def load_config():
    if os.path.exists(CONFIG_PATH):
        try:
            with open(CONFIG_PATH, "r", encoding="utf-8") as f:
                return json.load(f)
        except Exception:
            pass
    return {
        "services": {
          "subdl": {"api_key": "", "api_url": "https://subdl.com/panel/api"},
          "subsource": {"api_key": "", "api_url": "https://subsource.net/dashboard/api"},
          "subscene": {"web_url": "https://sub-scene.com/"}
        },
        "autosubsync_path": r"C:\Users\9jhp9/Downloads\AutoSubSync\AutoSubSync.exe",
        "default_language": "ar",
        "preferred_encoding": "utf-8-sig"
    }

def convert_to_utf8_bom(file_path):
    """Ensures subtitle is saved in UTF-8 with BOM and clean line endings for correct Arabic rendering and parser compatibility."""
    if not os.path.exists(file_path):
        return False
    with open(file_path, "rb") as f:
        raw = f.read()
    
    encodings = ["utf-8-sig", "utf-8", "windows-1256", "cp1256", "iso-8859-6"]
    for enc in encodings:
        try:
            text = raw.decode(enc)
            # Normalize line endings to avoid \r\r\n bugs in ffsubsync
            text = text.replace('\r\r\n', '\n').replace('\r\n', '\n').replace('\r', '\n')
            with open(file_path, "w", encoding="utf-8-sig", newline="\n") as out_f:
                out_f.write(text)
            return True
        except Exception:
            continue
    return False

# ==========================================
# 1. SubDL Integration
# ==========================================
def search_subdl(query, imdb_id=None, lang="ar", *, season=None, episode=None, filename=None):
    cfg = load_config()
    api_key = cfg.get("services", {}).get("subdl", {}).get("api_key")
    if not api_key:
        return {"error": True, "message": "SubDL API key not configured. Obtain at https://subdl.com/panel/api"}
    
    params = {"api_key": api_key, "languages": lang, "releases": 1}
    if season is not None:
        params.update(type="tv", season_number=season, episode_number=episode, full_season=0)
    if filename:
        params["file_name"] = filename
    if imdb_id:
        clean_imdb = imdb_id if imdb_id.startswith("tt") else f"tt{imdb_id}"
        params["imdb_id"] = clean_imdb
    else:
        params["film_name"] = query
        
    url = f"https://api.subdl.com/api/v1/subtitles?{urllib.parse.urlencode(params)}"
    req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0"})
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            data = json.loads(resp.read().decode("utf-8"))
            subs_list = data.get("subtitles", [])
            # Fallback to film_name if imdb returned no subtitles
            if not subs_list and imdb_id and query and season is None and not filename:
                fparams = {"api_key": api_key, "languages": lang, "film_name": query}
                furl = f"https://api.subdl.com/api/v1/subtitles?{urllib.parse.urlencode(fparams)}"
                freq = urllib.request.Request(furl, headers={"User-Agent": "Mozilla/5.0"})
                with urllib.request.urlopen(freq, timeout=15) as fresp:
                    fdata = json.loads(fresp.read().decode("utf-8"))
                    subs_list = fdata.get("subtitles", [])
                    
            results = []
            for s in subs_list:
                dl_url = s.get("url", "")
                if dl_url.startswith("/"):
                    dl_url = f"https://dl.subdl.com{dl_url}"
                results.append({
                    "provider": "subdl",
                    "id": s.get("subtitlePage"),
                    "name": s.get("release_name") or s.get("name"),
                    "author": s.get("author", ""),
                    "language": s.get("lang") or s.get("language"),
                    "download_url": dl_url,
                    "hi": s.get("hi", False), "fps": s.get("fps"),
                    "season": s.get("season"), "episode": s.get("episode"),
                    "all_releases": s.get("releases", []),
                    "match_evidence": {"hash_match": "unknown", "episode_filter_sent": season is not None}
                })
            return {"success": True, "provider": "subdl", "count": len(results), "subtitles": results}
    except Exception as e:
        return {"error": True, "provider": "subdl", "message": str(e)}

# ==========================================
# 2. SubSource Integration
# ==========================================
def search_subsource(query, imdb_id=None, lang="arabic"):
    cfg = load_config()
    api_key = cfg.get("services", {}).get("subsource", {}).get("api_key")
    if not api_key:
        return {"error": True, "message": "SubSource API key not configured. Obtain at https://subsource.net/dashboard/api"}
    
    headers = {"User-Agent": "Mozilla/5.0", "X-API-Key": api_key}
    
    # Step 1: Find movie ID
    movie_id = None
    if imdb_id:
        clean_imdb = imdb_id if imdb_id.startswith("tt") else f"tt{imdb_id}"
        search_url = f"https://api.subsource.net/api/v1/movies/search?searchType=imdb&imdb={clean_imdb}"
    else:
        search_url = f"https://api.subsource.net/api/v1/movies/search?searchType=text&q={urllib.parse.quote(query)}"
        
    try:
        req = urllib.request.Request(search_url, headers=headers)
        with urllib.request.urlopen(req, timeout=15) as resp:
            mdata = json.loads(resp.read().decode("utf-8"))
            items = mdata.get("data", [])
            if items:
                movie_id = items[0].get("movieId")
            elif imdb_id and query:
                # Fallback to text query
                q_url = f"https://api.subsource.net/api/v1/movies/search?searchType=text&q={urllib.parse.quote(query)}"
                q_req = urllib.request.Request(q_url, headers=headers)
                with urllib.request.urlopen(q_req, timeout=15) as q_resp:
                    qmdata = json.loads(q_resp.read().decode("utf-8"))
                    qitems = qmdata.get("data", [])
                    if qitems:
                        movie_id = qitems[0].get("movieId")
    except Exception as e:
        return {"error": True, "provider": "subsource", "message": f"Search failed: {e}"}
        
    if not movie_id:
        return {"success": True, "provider": "subsource", "count": 0, "subtitles": []}
        
    # Step 2: Query subtitles
    sub_lang = lang.lower()
    if sub_lang in ["ar", "ara"]:
        sub_lang = "arabic"
        
    subs_url = f"https://api.subsource.net/api/v1/subtitles?movieId={movie_id}&language={sub_lang}"
    try:
        req = urllib.request.Request(subs_url, headers=headers)
        with urllib.request.urlopen(req, timeout=15) as resp:
            sdata = json.loads(resp.read().decode("utf-8"))
            results = []
            for item in sdata.get("data", []):
                sub_id = item.get("subtitleId")
                rel_info = item.get("releaseInfo", [])
                name = rel_info[0] if rel_info else f"Subtitle {sub_id}"
                results.append({
                    "provider": "subsource",
                    "id": str(sub_id),
                    "name": name,
                    "release_type": item.get("releaseType"),
                    "all_releases": rel_info,
                    "downloads": item.get("downloads", 0),
                    "commentary": item.get("commentary", ""),
                    "download_url": f"https://api.subsource.net/api/v1/subtitles/{sub_id}/download"
                })
            return {"success": True, "provider": "subsource", "count": len(results), "subtitles": results}
    except Exception as e:
        return {"error": True, "provider": "subsource", "message": f"Subtitles query failed: {e}"}

# ==========================================
# 3. Sub-Scene Scraper Integration
# ==========================================
def search_subscene(query, imdb_id=None, lang="arabic"):
    clean_query = query.strip()
    slug = re.sub(r'[^a-zA-Z0-9]+', '-', clean_query).strip('-').lower()
    url = f"https://sub-scene.com/subtitles/{slug}"
    req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64)"})
    
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            html = resp.read().decode("utf-8", errors="ignore")
            # Parse subtitle links
            pattern = r'<div class="name">\s*<a href="(/subtitle/\d+)">\s*<span class="language[^"]*">\s*([^<]+)\s*</span>\s*<span class="rel"[^>]*title="([^"]+)"'
            matches = re.findall(pattern, html, re.DOTALL)
            results = []
            for sub_link, sub_lang, rel_title in matches:
                if "arabic" in sub_lang.strip().lower() or lang.lower() in sub_lang.strip().lower():
                    results.append({
                        "provider": "subscene",
                        "id": sub_link,
                        "name": rel_title.strip(),
                        "language": sub_lang.strip(),
                        "page_url": f"https://sub-scene.com{sub_link}"
                    })
            return {"success": True, "provider": "subscene", "count": len(results), "subtitles": results}
    except Exception as e:
        return {"error": True, "provider": "subscene", "message": str(e)}

# ==========================================
# 4. Stremio OpenSubtitles v3 Pro Integration
# ==========================================
def search_stremio_opensubtitles(imdb_id, season=None, episode=None, lang="ar", identity=None):
    from subtitle_matching import search_stremio
    return search_stremio(imdb_id, lang, season, episode, identity)


def vtt_to_srt(vtt_text):
    """Converts WebVTT format to standard SubRip SRT."""
    lines = vtt_text.splitlines()
    srt_lines = []
    counter = 1
    i = 0
    while i < len(lines):
        line = lines[i].strip()
        if "-->" in line:
            ts = re.sub(r'(\d{2}:\d{2}:\d{2})\.(\d{3})', r'\1,\2', line)
            srt_lines.append(str(counter))
            srt_lines.append(ts)
            counter += 1
            i += 1
            while i < len(lines) and lines[i].strip():
                # Strip out HTML tags if any
                clean_text = re.sub(r'<[^>]+>', '', lines[i])
                srt_lines.append(clean_text)
                i += 1
            srt_lines.append("")
        i += 1
    return "\n".join(srt_lines)

def deduce_release_type(name, all_releases=None):
    """Deduces if a subtitle is BluRay, WEB, or DVD from text even if classified as Other."""
    text = (name or "").lower()
    if all_releases:
        text += " " + " ".join([str(r).lower() for r in all_releases])
        
    bluray_signals = ["bluray", "blu-ray", "bdrip", "brrip", "remux", "uhd", "sparks", "lost", "fgt", "framestor", "geckos", "ctrlhd"]
    web_signals = ["web-dl", "webrip", "web", "atvp", "amzn", "nf", "dsnp", "max", "hbo", "itunes", "pahe", "yts", "rarbg"]
    dvd_signals = ["dvdrip", "dvdscr", "dvd", "screener"]
    
    if any(s in text for s in bluray_signals):
        return "bluray"
    if any(s in text for s in web_signals):
        return "web"
    if any(s in text for s in dvd_signals):
        return "dvd"
    return "other"

# ==========================================
# Unified Search & Download
# ==========================================
def search_all_subtitles(query, imdb_id=None, lang="ar", release_type=None, **options):
    from subtitle_matching import search
    return search(query, imdb_id, lang, release_type, **options)


def download_subtitle_file(sub_item, output_dir, file_basename=None, archive_member=None):
    from subtitle_files import download
    return download(sub_item, output_dir, file_basename, archive_member)


def shift_subtitle_timestamps(sub_path, offset_seconds, output_path=None):
    """Shifts all timestamps in an SRT file by offset_seconds (+ for delay, - for advance)."""
    if not os.path.exists(sub_path):
        return {"error": True, "message": f"Subtitle file not found: {sub_path}"}
        
    try:
        with open(sub_path, "r", encoding="utf-8-sig", errors="ignore") as f:
            content = f.read()
    except Exception:
        with open(sub_path, "r", encoding="utf-8", errors="ignore") as f:
            content = f.read()
            
    def shift_match(match):
        h1, m1, s1, ms1, h2, m2, s2, ms2 = match.groups()
        ms_start = (int(h1)*3600 + int(m1)*60 + int(s1))*1000 + int(ms1)
        ms_end = (int(h2)*3600 + int(m2)*60 + int(s2))*1000 + int(ms2)
        
        diff_ms = int(round(offset_seconds * 1000))
        new_start = max(0, ms_start + diff_ms)
        new_end = max(new_start + 500, ms_end + diff_ms)
        
        def fmt(ms_val):
            nh = ms_val // 3600000
            nm = (ms_val % 3600000) // 60000
            ns = (ms_val % 60000) // 1000
            nms = ms_val % 1000
            return f"{nh:02d}:{nm:02d}:{ns:02d},{nms:03d}"
            
        return f"{fmt(new_start)} --> {fmt(new_end)}"

    pattern = r"(\d{2}):(\d{2}):(\d{2})[,.](\d{3})\s*-->\s*(\d{2}):(\d{2}):(\d{2})[,.](\d{3})"
    new_content = re.sub(pattern, shift_match, content)
    
    if not output_path:
        base, ext = os.path.splitext(sub_path)
        output_path = f"{base}.shifted{ext}"
        
    with open(output_path, "w", encoding="utf-8-sig") as out_f:
        out_f.write(new_content)
        
    return {
        "success": True,
        "output_file": output_path,
        "offset_applied": offset_seconds,
        "message": f"Shifted subtitle by {offset_seconds:+.3f}s successfully"
    }

def compare_embedded_vs_external_sub(video_path, sub_path, auto_fix=False):
    """
    Intelligently compares embedded video subtitle timestamps against an external downloaded subtitle file.
    Specifically designed for releases without Arabic audio/subtitles.
    Probes reference dialogue stream (English/Original), checks for offset and drift via cross-correlation histogram,
    and validates sync.
    """
    from collections import Counter
    import statistics

    if not os.path.exists(video_path):
        return {"error": True, "message": f"Video file not found: {video_path}"}
    if not os.path.exists(sub_path):
        return {"error": True, "message": f"Subtitle file not found: {sub_path}"}
        
    # 1. Probe all streams in video container
    try:
        cmd = ["ffprobe", "-v", "error", "-select_streams", "s", "-show_entries", "stream=index,codec_name:stream_tags=language,title", "-of", "json", video_path]
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
        sdata = json.loads(proc.stdout) if proc.returncode == 0 else {}
        streams = sdata.get("streams", [])
    except Exception as e:
        return {"error": True, "message": f"Failed to probe video streams: {e}"}

    # Check if Arabic subtitle already exists inside video
    for s in streams:
        lang = str(s.get("tags", {}).get("language", "")).lower()
        title = str(s.get("tags", {}).get("title", "")).lower()
        if lang in ["ara", "ar", "arabic"] or "arabic" in title or "عربي" in title:
            return {
                "has_embedded_arabic": True,
                "embedded_arabic_stream": s,
                "status": "EMBEDDED_ARABIC_PRESENT",
                "message": f"الفلم يحتوي مسبقاً على ترجمة عربية مدمجة رسمياً (المسار رقم #{s.get('index')}). لا حاجة لتحميل ترجمة خارجية إلا إذا رغبت بنسخة مترجم آخر."
            }

    # Find best reference stream (English or first stream)
    ref_stream = None
    for s in streams:
        lang = str(s.get("tags", {}).get("language", "")).lower()
        if lang in ["eng", "en", "english"]:
            ref_stream = s
            break
    if not ref_stream and streams:
        ref_stream = streams[0]
        
    if not ref_stream:
        # Fallback to duration comparison
        return verify_and_auto_sync(video_path, sub_path)

    # 2. Extract dialogue packet timestamps from early (min 3-7) and mid (min 30-34) sections
    intervals = "00:03:00%00:07:00,00:30:00%00:34:00"
    try:
        cmd2 = [
            "ffprobe", "-v", "error",
            "-select_streams", str(ref_stream["index"]),
            "-show_packets",
            "-read_intervals", intervals,
            "-show_entries", "packet=pts_time",
            "-of", "json",
            video_path
        ]
        proc2 = subprocess.run(cmd2, capture_output=True, text=True, timeout=25)
        pdata = json.loads(proc2.stdout) if proc2.returncode == 0 else {}
        packets = pdata.get("packets", [])
        pts_list = [float(p["pts_time"]) for p in packets if "pts_time" in p]
    except Exception as e:
        return {"error": True, "message": f"Failed to sample packets from stream #{ref_stream['index']}: {e}"}

    if not pts_list:
        return verify_and_auto_sync(video_path, sub_path)

    # 3. Parse external subtitle cues
    try:
        with open(sub_path, "r", encoding="utf-8-sig", errors="ignore") as f:
            sub_text = f.read()
    except Exception:
        with open(sub_path, "r", encoding="utf-8", errors="ignore") as f:
            sub_text = f.read()
            
    matches = re.findall(r"(\d{2}):(\d{2}):(\d{2})[,.](\d{3})\s*-->\s*(\d{2}):(\d{2}):(\d{2})[,.](\d{3})", sub_text)
    if not matches:
        return {"status": "unverified", "message": "Could not parse cue timestamps from external subtitle"}
        
    srt_starts = [int(h)*3600 + int(m)*60 + int(s) + int(ms)/1000.0 for h, m, s, ms, *_ in matches]

    # Split pts into early (<20 min) and mid (>=20 min)
    early_pts = [p for p in pts_list if p < 1200]
    mid_pts = [p for p in pts_list if p >= 1200]

    def find_peak_offset(p_list):
        if not p_list:
            return None, 0
        buckets = Counter()
        for p in p_list:
            for s in srt_starts:
                diff = p - s
                if -45.0 <= diff <= 45.0:
                    b = round(diff, 1)
                    buckets[b] += 1
        if not buckets:
            return None, 0
        peak, cnt = buckets.most_common(1)[0]
        return peak, cnt

    peak_early, cnt_early = find_peak_offset(early_pts)
    peak_mid, cnt_mid = find_peak_offset(mid_pts)

    if peak_early is None or cnt_early < 4:
        return {
            "status": "MISMATCH",
            "reference_stream": ref_stream,
            "message": "لم يتم العثور على أي تطابق زمني مع حوارات الفلم (غالباً نسخة فيلم مختلفة كلياً مثل Extended/Unrated)."
        }

    # If mid section has no dialogue or subtitles, default to early peak
    if peak_mid is None or cnt_mid < 4:
        drift = 0.0
        final_offset = peak_early
    else:
        drift = abs(peak_mid - peak_early)
        final_offset = peak_early

    result = {
        "reference_stream": {
            "index": ref_stream.get("index"),
            "codec": ref_stream.get("codec_name"),
            "language": ref_stream.get("tags", {}).get("language", "und")
        },
        "sampled_packets": len(pts_list),
        "early_correlation_hits": cnt_early,
        "offset_seconds": round(final_offset, 2),
        "drift_seconds": round(drift, 2)
    }

    # Evaluate verdict
    # Note: final_offset is (video_pts - srt_start).
    # If final_offset is -0.1s, SRT is ~0.1s ahead of video, perfectly matched.
    if abs(final_offset) <= 0.45 and drift <= 0.25:
        result["status"] = "PERFECT_MATCH"
        result["message"] = f"الترجمة متطابقة تماماً مع توقيت الفلم الداخلي (فرق {final_offset:+.2f} ثانية، بدون انزياح). لا تحتاج أي تعديل."
    elif drift > 0.35:
        result["status"] = "DRIFT_MISMATCH"
        result["message"] = f"يوجد انزياح تدريجي في التوقيت ({drift:.2f} ثانية بين بداية الفلم ومنتصفه) بسبب اختلاف معدل الإطارات (23.976fps vs 24/25fps)."
        if auto_fix:
            sync_res = sync_subtitle_with_autosubsync(video_path, sub_path)
            result["auto_sync"] = sync_res
    else:
        result["status"] = "CONSTANT_OFFSET"
        # Video is at video_pts, srt is at srt_start. Needed shift = +final_offset
        result["message"] = f"الترجمة متطابقة مع نسخة الفلم ولكن يوجد فارق توقيت ثابت قدره {final_offset:+.2f} ثانية (بسبب اختلاف شعارات الاستوديو)."
        if auto_fix:
            shift_res = shift_subtitle_timestamps(sub_path, final_offset)
            result["auto_shift"] = shift_res

    return result

# ==========================================
# AutoSubSync & Timing Verification
# ==========================================
def parse_sub_timestamps(sub_path):
    """Returns (first_start_sec, last_end_sec) from an srt or ass file."""
    try:
        with open(sub_path, "r", encoding="utf-8-sig", errors="ignore") as f:
            text = f.read()
        ts_matches = re.findall(r"(\d{2}):(\d{2}):(\d{2})[,.](\d{3})\s*-->\s*(\d{2}):(\d{2}):(\d{2})[,.](\d{3})", text)
        if ts_matches:
            def to_sec(h, m, s, ms):
                return int(h)*3600 + int(m)*60 + int(s) + int(ms)/1000.0
            first_start = to_sec(*ts_matches[0][:4])
            last_end = to_sec(*ts_matches[-1][4:])
            return first_start, last_end
    except Exception:
        pass
    return None, None

def verify_and_auto_sync(video_path, sub_path):
    """Checks timing against video file using ffprobe. If mismatch is detected, invokes AutoSubSync."""
    first_sub, last_sub = parse_sub_timestamps(sub_path)
    if last_sub is None:
        return {"status": "unverified", "message": "Could not parse subtitle timestamps"}
        
    try:
        cmd = ["ffprobe", "-v", "error", "-show_entries", "format=duration", "-of", "json", video_path]
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=15)
        if proc.returncode == 0:
            vdata = json.loads(proc.stdout)
            v_dur = float(vdata.get("format", {}).get("duration", 0))
            if v_dur > 0:
                # Subtitle ending beyond video or > 15m too early indicates mismatch
                if last_sub > v_dur + 5 or last_sub < v_dur - 900:
                    print(f"Timing mismatch detected (Sub end: {last_sub}s, Video: {v_dur}s). Invoking AutoSubSync...")
                    return sync_subtitle_with_autosubsync(video_path, sub_path)
                return {"status": "matched", "video_duration": v_dur, "sub_end": last_sub, "message": "Timing matches video duration"}
    except Exception as e:
        return {"status": "error", "message": str(e)}
    return {"status": "unverified"}

def sync_subtitle_with_autosubsync(video_path, subtitle_path, output_path=None, **options):
    from subtitle_timing import synchronize
    return synchronize(video_path, subtitle_path, output_path, **options)


def mux_subtitle_into_video(video_path, subtitle_path, output_path=None, sub_lang="ara", sub_title="Arabic"):
    """Losslessly embeds the subtitle into an MKV container using ffmpeg copy mode in seconds."""
    if not os.path.exists(video_path) or not os.path.exists(subtitle_path):
        return {"error": True, "message": "Video or subtitle file does not exist"}
        
    if not output_path:
        base, ext = os.path.splitext(video_path)
        output_path = f"{base}.muxed.mkv"
        
    cmd = [
        "ffmpeg", "-y",
        "-i", video_path,
        "-i", subtitle_path,
        "-c", "copy",
        "-c:s", "srt",
        f"-metadata:s:s:0", f"language={sub_lang}",
        f"-metadata:s:s:0", f"title={sub_title}",
        output_path
    ]
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=180)
        if proc.returncode == 0 and os.path.exists(output_path):
            return {"success": True, "output_file": output_path, "message": "Subtitle losslessly muxed into MKV successfully"}
        else:
            return {"error": True, "message": proc.stderr or proc.stdout}
    except Exception as e:
        return {"error": True, "message": str(e)}

if __name__ == "__main__":
    if len(sys.argv) < 2:
        print("Usage:")
        print("  python subtitle_manager.py search <query> [imdb_id] [lang] [release_type]")
        print("  python subtitle_manager.py download <subdl|subsource|subscene> <url_or_id> <out_dir> [base_name]")
        print("  python subtitle_manager.py compare <video_path> <subtitle_path> [--fix]")
        print("  python subtitle_manager.py shift <subtitle_path> <offset_seconds> [out_path]")
        print("  python subtitle_manager.py sync <video_path> <subtitle_path> [out_path]")
        print("  python subtitle_manager.py mux <video_path> <subtitle_path> [out_path]")
        sys.exit(1)
        
    action = sys.argv[1].lower()
    if action == "search":
        q = sys.argv[2]
        imdb = sys.argv[3] if len(sys.argv) > 3 and sys.argv[3] != "none" else None
        lng = sys.argv[4] if len(sys.argv) > 4 else "ar"
        rel = sys.argv[5] if len(sys.argv) > 5 else None
        res = search_all_subtitles(q, imdb_id=imdb, lang=lng, release_type=rel)
        print(json.dumps(res, indent=2, ensure_ascii=False))
        
    elif action == "compare" and len(sys.argv) >= 4:
        vpath = sys.argv[2]
        spath = sys.argv[3]
        fix = len(sys.argv) > 4 and sys.argv[4] in ["--fix", "-f", "true", "fix"]
        res = compare_embedded_vs_external_sub(vpath, spath, auto_fix=fix)
        print(json.dumps(res, indent=2, ensure_ascii=False))
        
    elif action == "shift" and len(sys.argv) >= 4:
        spath = sys.argv[2]
        offset = float(sys.argv[3])
        outp = sys.argv[4] if len(sys.argv) > 4 else None
        res = shift_subtitle_timestamps(spath, offset, outp)
        print(json.dumps(res, indent=2, ensure_ascii=False))
        
    elif action == "sync" and len(sys.argv) >= 4:
        vpath = sys.argv[2]
        spath = sys.argv[3]
        outp = sys.argv[4] if len(sys.argv) > 4 else None
        res = sync_subtitle_with_autosubsync(vpath, spath, outp)
        print(json.dumps(res, indent=2, ensure_ascii=False))
        
    elif action == "mux" and len(sys.argv) >= 4:
        vpath = sys.argv[2]
        spath = sys.argv[3]
        outp = sys.argv[4] if len(sys.argv) > 4 else None
        res = mux_subtitle_into_video(vpath, spath, outp)
        print(json.dumps(res, indent=2, ensure_ascii=False))
