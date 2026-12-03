"""Release-aware subtitle lookup. Matching evidence is not a timing guarantee."""
import json
from pathlib import Path
import re
import struct
from urllib.parse import quote, urlencode
from urllib.request import Request, urlopen

PROVIDERS = {"subdl", "subsource", "subscene", "stremio_opensubtitles"}
LANGUAGES = dict(pair.split(":") for pair in (
    "ar:ara en:eng ja:jpn fr:fre es:spa de:ger zh:chi ko:kor ru:rus fa:per "
    "pt:por tr:tur it:ita nl:dut sv:swe da:dan no:nor fi:fin pl:pol uk:ukr "
    "cs:cze ro:rum id:ind ms:may th:tha vi:vie hi:hin he:heb bn:ben ta:tam te:tel").split())
ALIASES = {"fra":"fre", "deu":"ger", "zho":"chi", "fas":"per", "nld":"dut", "ces":"cze", "ron":"rum", "msa":"may", "arabic":"ara", "english":"eng", "japanese":"jpn"}


def language_code(value):
    value = str(value or "").strip().lower()
    return ALIASES.get(value, LANGUAGES.get(value, value))


def release_source_claim(name, releases=None):
    text = str(name or "") + " " + " ".join(map(str, releases if isinstance(releases, list) else [releases or ""]))
    for source, pattern in (("bluray", r"blu[ ._-]?ray|b[dr]rip"), ("web", r"web(?:[ ._-]?(?:dl|rip))?"), ("dvd", r"dvd(?:rip)?")):
        if re.search(r"(?<![a-z0-9])(?:" + pattern + r")(?![a-z0-9])", text, re.I):
            return source
    return "unknown"


def validate_fields(request):
    if ("season" in request) != ("episode" in request):
        raise ValueError("Supply both season and episode for an exact episode lookup")
    if "season" in request and (type(request["season"]) is not int or not 0 <= request["season"] <= 10000
                                 or type(request["episode"]) is not int or not 1 <= request["episode"] <= 100000):
        raise ValueError("Invalid season/episode")
    if sum(key in request for key in ("stream_id", "video_path", "video_identity")) > 1:
        raise ValueError("Choose one video identity source: stream_id, video_path or video_identity")
    if "stream_id" in request and (not isinstance(request["stream_id"], str) or not re.fullmatch(r"[a-f0-9]{32}", request["stream_id"])):
        raise ValueError("Invalid stream_id")
    if "video_path" in request and (not isinstance(request["video_path"], str) or not Path(request["video_path"]).is_file()):
        raise ValueError("video_path must name an existing local video")
    if "video_identity" in request:
        identity = request["video_identity"]
        if not isinstance(identity, dict) or set(identity) - {"filename", "size_bytes", "opensubtitles_hash", "evidence_source"}:
            raise ValueError("Invalid video_identity")
        if "filename" in identity and (not isinstance(identity["filename"], str) or not identity["filename"] or len(identity["filename"]) > 4096 or any(ord(c) < 32 for c in identity["filename"])):
            raise ValueError("Invalid video filename")
        if "size_bytes" in identity and (type(identity["size_bytes"]) is not int or not 0 < identity["size_bytes"] <= 2**64 - 1):
            raise ValueError("Invalid video size_bytes")
        if "opensubtitles_hash" in identity and (not isinstance(identity["opensubtitles_hash"], str) or not re.fullmatch(r"[a-fA-F0-9]{16}", identity["opensubtitles_hash"])):
            raise ValueError("OpenSubtitles hash must be 16 hexadecimal characters; never use a torrent infohash")
    if "providers" in request and (not isinstance(request["providers"], list) or not request["providers"]
                                    or any(not isinstance(p, str) or p not in PROVIDERS for p in request["providers"])):
        raise ValueError("Choose explicit subtitle provider IDs")


def local_video_identity(path):
    """Official OpenSubtitles sum: size plus little-endian words at both 64 KiB ends."""
    path = Path(path)
    with path.open("rb") as source:
        size = source.seek(0, 2)
        identity = {"filename": path.name, "size_bytes": size, "evidence_source": "local_file"}
        if size < 128 * 1024:
            return identity
        source.seek(0)
        first = source.read(65536)
        source.seek(size - 65536)
        last = source.read(65536)
        if len(first) != 65536 or len(last) != 65536 or source.seek(0, 2) != size:
            raise ValueError("Video changed while computing its subtitle identity")
        total = size + sum(word[0] for word in struct.iter_unpack("<Q", first + last))
        identity["opensubtitles_hash"] = f"{total & ((1 << 64) - 1):016x}"
        return identity


def video_identity(request):
    if request.get("video_path"):
        return local_video_identity(request["video_path"])
    if request.get("stream_id"):
        from torrentio import load_stream
        stream = load_stream(request["stream_id"])["stream"]
        identifier = stream.get("catalog_id", "")
        if identifier.startswith("tt"):
            requested = request.get("imdb_id")
            expected = requested or identifier.split(":")[0]
            if "season" in request:
                expected += f":{request['season']}:{request['episode']}"
            if expected != identifier:
                raise ValueError("Subtitle work/episode identity differs from the selected Torrentio stream")
        return stream.get("video_identity", {"evidence_source": "torrentio_claims"})
    return {**request.get("video_identity", {}), "evidence_source": "caller_claims"}


def search_stremio(imdb_id, language="ar", season=None, episode=None, identity=None):
    if not imdb_id:
        return {"success": False, "message": "An exact IMDb ID is required for OpenSubtitles", "subtitles": []}
    identifier = imdb_id if season is None else f"{imdb_id}:{season}:{episode}"
    media_type = "movie" if season is None else "series"
    identity = identity or {}
    extra = {key: identity[field] for key, field in (("videoHash", "opensubtitles_hash"), ("videoSize", "size_bytes"), ("filename", "filename")) if identity.get(field) is not None}
    suffix = "/" + urlencode(extra, quote_via=quote) if extra else ""
    url = f"https://opensubtitles-v3.strem.io/subtitles/{media_type}/{identifier}{suffix}.json"
    try:
        with urlopen(Request(url, headers={"User-Agent": "torrentx"}), timeout=15) as response:
            body = response.read(2 * 1024 * 1024 + 1)
        if len(body) > 2 * 1024 * 1024:
            raise ValueError("Subtitle source response exceeds 2 MiB")
        data = json.loads(body)
        results = []
        for item in data.get("subtitles", [])[:2000]:
            if not isinstance(item, dict) or language_code(item.get("lang")) != language_code(language):
                continue
            if not isinstance(item.get("url"), str) or not item["url"].startswith("https://"):
                continue
            # Only a response field can confirm a hash match. Sending a hash is not confirmation.
            hash_match = bool(identity.get("opensubtitles_hash") and
                              (item.get("moviehash_match") is True or item.get("videoHash") == identity["opensubtitles_hash"]))
            results.append({"provider":"stremio_opensubtitles", "id":str(item.get("id", ""))[:256],
                            "name":str(item.get("label") or item.get("title") or item.get("id") or "OpenSubtitles")[:4096],
                            "language":language_code(item.get("lang")), "download_url":item["url"],
                            "match_evidence":{"hash_match":"provider_reported" if hash_match else "unknown",
                                              "hash_sent":bool(identity.get("opensubtitles_hash")), "identity_source":identity.get("evidence_source")},
                            "timing_status":"unknown"})
        return {"success":True,"provider":"stremio_opensubtitles","count":len(results),"subtitles":results}
    except Exception:
        return {"success":False,"provider":"stremio_opensubtitles","message":"OpenSubtitles lookup failed", "subtitles":[]}


def search(query, imdb_id=None, lang="ar", release_type=None, *, identity=None, season=None, episode=None, providers=None):
    import subtitle_manager as legacy
    sources = {}
    # Preserve the existing providers; unsupported legacy episode/language paths are explicit.
    for provider in providers or ("subdl", "subsource", "subscene", "stremio_opensubtitles"):
        if provider == "stremio_opensubtitles":
            result = search_stremio(imdb_id, lang, season, episode, identity)
        elif provider == "subdl":
            result = legacy.search_subdl(query, imdb_id, lang, season=season, episode=episode, filename=(identity or {}).get("filename"))
        elif season is not None or language_code(lang) != "ara":
            result = {"success":False,"message":"This legacy adapter does not support exact episode/non-Arabic lookup", "subtitles":[]}
        else:
            result = getattr(legacy, "search_" + provider)(query, imdb_id=imdb_id, lang="arabic")
        if result.get("error"):
            result = {"success":False,"message":"Subtitle provider unavailable or not configured","subtitles":[]}
        sources[provider] = result
    candidates = []
    for source in sources.values():
        for item in source.get("subtitles", []):
            if language_code(item.get("language")) != language_code(lang):
                continue
            item = {**item}
            item.pop("score", None)
            item.setdefault("match_evidence", {"hash_match":"unknown","identity_source":(identity or {}).get("evidence_source")})
            item["timing_status"] = "unknown"
            item["deduced_type"] = release_source_claim(item.get("name", ""), item.get("all_releases"))
            item["match_evidence"]["release_type_claim"] = item["deduced_type"]
            candidates.append(item)
    return {"query":query,"imdb_id":imdb_id,"season":season,"episode":episode,"language":lang,
            "release_type":release_type,"video_identity":identity or {},"sources":sources,
            "subtitles":candidates,"ranked_subtitles":candidates,"ordering":"provider_order_not_quality_or_sync_rank"}
