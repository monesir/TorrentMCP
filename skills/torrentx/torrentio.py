"""Torrentio stream discovery and explicit resolution; no title guessing or ranking.

Configure manifest_url locally in torrentio.json. Debrid tokens in that URL are
sent to Torrentio, as in Stremio. Public output uses short-lived opaque stream IDs.
"""
import json
import re
import sys
import time
import uuid
from decimal import Decimal, ROUND_FLOOR, ROUND_CEILING
from urllib.parse import quote, unquote, urljoin, urlparse
from runtime_config import config_dir, read_json, write_json

HOST = "torrentio.strem.fun"
DEFAULT_MANIFEST = "https://torrentio.strem.fun/manifest.json"
# Torrentio listing endpoints reject the default python-requests User-Agent.
LISTING_HEADERS = {"User-Agent": "Mozilla/5.0", "Accept": "application/json"}
SERVICES = {"realdebrid", "premiumize", "alldebrid", "debridlink", "easydebrid", "offcloud", "torbox", "putio", "highway"}
SUBTITLE_EXTENSIONS = {"srt", "ass", "ssa", "vtt"}


def sidecar_subtitles(raw, video_hash):
    """Convert Stremio's localhost links to torrent references, never fetch them."""
    results = []
    for item in raw[:256] if isinstance(raw, list) else []:
        if not isinstance(item, dict):
            continue
        hash, index, title = item.get("infoHash"), item.get("fileIndex"), item.get("title")
        if item.get("url"):
            try:
                parsed = urlparse(item["url"])
                if (parsed.scheme != "http" or parsed.hostname not in ("localhost", "127.0.0.1", "::1")
                        or parsed.port != 11470 or parsed.username or parsed.password or parsed.query or parsed.fragment):
                    continue
                parts = parsed.path.strip("/").split("/")
                if len(parts) != 3:
                    continue
                hash, index, title = parts[0], parts[1], unquote(parts[2])
            except (ValueError, TypeError):
                continue
        if isinstance(index, str) and index.isdecimal():
            index = int(index)
        if (not isinstance(hash, str) or hash.lower() != video_hash or type(index) is not int
                or not 0 <= index <= 1000000 or not isinstance(title, str) or not title
                or len(title) > 4096 or any(ord(c) < 32 for c in title)):
            continue
        extension = title.rsplit(".", 1)[-1].lower()
        if extension not in SUBTITLE_EXTENSIONS:
            continue
        language = item.get("lang")
        results.append({"file_id": index, "filename": title, "format": extension,
                        "language": language.lower() if isinstance(language, str) and re.fullmatch(r"[a-zA-Z]{2,3}", language) else None,
                        "language_evidence": "torrentio_filename_inference", "timing_status": "unknown",
                        "reference": {"kind": "magnet", "uri": "magnet:?xt=urn:btih:" + video_hash, "info_hash_v1": video_hash}})
    return results


class TorrentioError(RuntimeError):
    pass


def addon_url(value):
    if not isinstance(value, str) or len(value) > 16384 or any(ord(c) < 32 for c in value):
        raise ValueError("Invalid Torrentio URL")
    parsed = urlparse(value)
    if parsed.scheme != "https" or parsed.hostname != HOST or parsed.port not in (None, 443) or parsed.username or parsed.password or parsed.fragment or parsed.query:
        raise ValueError("Use the official HTTPS Torrentio manifest URL")
    return parsed


def request(session, url, json_response=False):
    # No redirects: an error can redirect to a small placeholder video rather than
    # the requested media. Do not download that video and report it as the release.
    try:
        headers = LISTING_HEADERS if json_response else None
        with session.get(url, headers=headers, timeout=(10, 30), allow_redirects=False, stream=True) as response:
            if not json_response:
                if response.status_code not in (301, 302, 303, 307, 308):
                    raise TorrentioError("Torrentio returned no direct stream redirect")
                return response.headers.get("Location")
            if response.status_code != 200:
                raise TorrentioError(f"Torrentio returned HTTP {response.status_code}")
            body = bytearray()
            for chunk in response.iter_content(65536):
                body.extend(chunk)
                if len(body) > 8 * 1024 * 1024:
                    raise TorrentioError("Torrentio response exceeds 8 MiB")
            return json.loads(body)
    except TorrentioError:
        raise
    except Exception:
        # requests errors and JSON bodies can contain the token-bearing URL.
        raise TorrentioError("Torrentio request failed; check connectivity and local configuration") from None


def stream_record(raw):
    if not isinstance(raw, dict):
        return None
    name, title = str(raw.get("name", ""))[:500], str(raw.get("title", ""))[:8192]
    hints = raw.get("behaviorHints") or {}
    if not isinstance(hints, dict):
        hints = {}
    public = {"name": name, "title": title, "evidence_source": "torrentio_claims",
              "cache_status": "unknown", "filename": str(hints["filename"])[:8192] if hints.get("filename") else None}
    public["size_scope"] = "stream_file_claim"
    size = hints.get("videoSize")
    if type(size) is int and 0 < size <= 2**64 - 1:
        public.update(size_bytes=size, size_evidence="torrentio_video_size_claim")
    else:
        # Torrentio displays binary sizes under GB/MB labels, rounded to two
        # decimals (including omitted trailing zeroes). Preserve an interval;
        # a value overlapping a filter boundary must remain uncertain.
        match = re.search(r"💾\s*([0-9]+(?:\.[0-9]{1,2})?)\s*(B|kB|MB|GB|TB)\b", title)
        if match:
            unit = 1024 ** ("B", "kB", "MB", "GB", "TB").index(match[2])
            value = Decimal(match[1]) * unit
            error = Decimal("0.005") * unit if unit > 1 else Decimal(0)
            low = max(0, int((value - error).to_integral_value(rounding=ROUND_FLOOR)))
            high = int((value + error).to_integral_value(rounding=ROUND_CEILING))
            if high <= 2**64 - 1:
                public.update(size_bytes_range={"min": low, "max": high}, size_evidence="torrentio_display_rounded_binary")
    seeders = re.search(r"👤\s*([0-9]+)\b", title)
    if seeders:
        public["seeders"] = int(seeders[1])
    url = raw.get("url")
    if url:
        parsed = addon_url(url)
        parts = parsed.path.split("/")
        # /resolve/service/key/hash/cachedEntry/fileIndex/filename
        if len(parts) < 8 or parts[1] != "resolve" or parts[2] not in SERVICES or not re.fullmatch(r"[a-fA-F0-9]{40}", parts[4]):
            return None
        hash, index = parts[4].lower(), parts[6]
        public.update(service=parts[2], transport="debrid", resolution_may_enqueue=True)
        public["cache_status"] = "claimed_cached" if re.match(r"^\[[^\]]+\+\]", name) else "unknown"
    else:
        hash, index = raw.get("infoHash"), raw.get("fileIdx")
        if not isinstance(hash, str) or not re.fullmatch(r"[a-fA-F0-9]{40}", hash):
            return None
        hash = hash.lower()
        public.update(transport="p2p", service=None, resolution_may_enqueue=False)
    if isinstance(index, str) and index.isdecimal():
        index = int(index)
    if index not in (None, "null", "undefined") and (type(index) is not int or not 0 <= index <= 1000000):
        return None
    public.update(info_hash_v1=hash, file_index=index if type(index) is int else None,
                  reference={"kind": "magnet", "uri": "magnet:?xt=urn:btih:" + hash, "info_hash_v1": hash})
    public["sidecar_subtitles"] = sidecar_subtitles(raw.get("subtitles"), hash)
    public["sidecar_subtitles_status"] = "reported" if public["sidecar_subtitles"] else "not_reported"
    identity = {"evidence_source": "torrentio_claims"}
    if public.get("filename"):
        identity["filename"] = public["filename"]
    if public.get("size_bytes"):
        identity["size_bytes"] = public["size_bytes"]
    if isinstance(hints.get("videoHash"), str) and re.fullmatch(r"[a-fA-F0-9]{16}", hints["videoHash"]):
        identity["opensubtitles_hash"] = hints["videoHash"].lower()
    public["video_identity"] = identity
    group = hints.get("bingeGroup")
    if isinstance(group, str) and 0 < len(group) <= 1024 and not any(ord(c) < 32 for c in group):
        public["binge_group"] = group
    return public, url


def streams(payload, session=None, register=True):
    if set(payload) - {"schema_version", "operation", "media_type", "id", "limit", "providers"}:
        raise ValueError("Unknown torrentio_streams fields")
    media_type, identifier = payload.get("media_type"), payload.get("id")
    if media_type not in ("movie", "series", "anime") or not isinstance(identifier, str):
        raise ValueError("Supply media_type and an exact IMDb or Kitsu id")
    imdb = r"tt\d+" if media_type == "movie" else r"tt\d+:\d+:\d+"
    if not re.fullmatch(rf"(?:{imdb}|kitsu:\d+(?::\d+)?)", identifier):
        raise ValueError("Use tt123 for a movie, tt123:season:episode for a series, or kitsu:123[:episode] for anime")
    limit = payload.get("limit", 30)
    if type(limit) is not int or not 1 <= limit <= 200:
        raise ValueError("limit must be 1..200")
    manifest = read_json(config_dir() / "torrentio.json").get("manifest_url")
    if not manifest:
        # Preserve the existing RD integration/configuration and extend the same
        # Torrentio mechanism to the user's explicitly selected default service.
        config = read_json(config_dir() / "debrid.json")
        if not config:
            key = read_json(config_dir() / "realdebrid.json").get("api_key")
            config = {"default_service": "realdebrid", "services": {"realdebrid": {"api_key": key}}}
        service = config.get("default_service", "none")
        key = config.get("services", {}).get(service, {}).get("api_key")
        manifest = f"https://{HOST}/{service}={quote(key, safe='')}/manifest.json" if service in SERVICES and key else DEFAULT_MANIFEST
    parsed = addon_url(manifest)
    if not parsed.path.endswith("/manifest.json"):
        raise ValueError("Configure a Torrentio manifest.json URL locally")
    if session is None:
        import requests
        session = requests.Session()
    base = manifest[:-len("manifest.json")]
    providers = payload.get("providers")
    if providers is not None:
        if not isinstance(providers, list) or not providers or len(providers) > 32 or any(not isinstance(p, str) or not re.fullmatch(r"[a-z0-9]{1,32}", p) for p in providers):
            raise ValueError("providers must contain explicit Torrentio source IDs")
        prefix = parsed.path[:-len("/manifest.json")].lstrip("/")
        settings = prefix.split("|") if prefix else []
        configured = next((unquote(s.split("=", 1)[1]).split(",") for s in settings if s.startswith("providers=")), None)
        if configured is not None and not set(providers) <= set(configured):
            raise ValueError("Requested providers exceed the sources enabled in your Torrentio manifest")
        settings = [s for s in settings if not s.startswith("providers=")]
        settings.append("providers=" + ",".join(dict.fromkeys(providers)))
        base = f"https://{HOST}/" + "|".join(settings) + "/"
    response = request(session, base + "stream/" + media_type + "/" + quote(identifier, safe=":") + ".json", True)
    values = response.get("streams")
    if not isinstance(values, list):
        raise TorrentioError("Torrentio returned no valid stream list")
    results, skipped = [], 0
    for raw in values:
        try:
            record = stream_record(raw)
        except (ValueError, TypeError):
            record = None
        if record is None:
            skipped += 1
            continue
        if register and len(results) == limit:
            continue
        public, url = record
        public.update(media_type=media_type, catalog_id=identifier)
        results.append(register_stream(public, url) if register else {"stream": public, "url": url})
        if not register and len(results) > 20000:
            raise TorrentioError("Torrentio candidate count exceeds 20000")
    return {"state": "failed" if values and not results else "completed", "media_type": media_type, "id": identifier, "streams": results,
            "returned": len(results), "total": len(values), "skipped": skipped,
            "limited": len(values) - skipped > len(results), "verified_streams": False}


def register_stream(public, url):
    public = {**public, "stream_id": uuid.uuid4().hex}
    if url is not None:
        addon_url(url)
    # These local records are credentials. IDs expire after one hour.
    write_json(config_dir() / "torrentx-streams" / (public["stream_id"] + ".json"),
               {"expires_at": int(time.time()) + 3600, "url": url, "stream": public})
    return public


def register_selected(payload):
    if set(payload) - {"schema_version", "operation", "streams", "metadata"}:
        raise ValueError("Unknown stream registration fields")
    selected, metadata = payload.get("streams"), payload.get("metadata")
    if not isinstance(selected, list) or len(selected) > 200 or not isinstance(metadata, dict) or set(metadata) - {"media_type", "id", "total", "skipped", "limited", "filter_summary"}:
        raise ValueError("Invalid selected streams or metadata")
    results = []
    for record in selected:
        if not isinstance(record, dict) or set(record) != {"stream", "url"} or not isinstance(record["stream"], dict):
            raise ValueError("Invalid selected stream")
        results.append(register_stream(record["stream"], record["url"]))
    return {"state": "completed", **metadata, "returned": len(results), "streams": results, "verified_streams": False}


def load_stream(token):
    """Read local discovery evidence without resolving or adding a cloud transfer."""
    if not isinstance(token, str) or not re.fullmatch(r"[a-f0-9]{32}", token):
        raise ValueError("Use one stream_id returned by torrentio_streams")
    record = read_json(config_dir() / "torrentx-streams" / (token + ".json"))
    if not record or record.get("expires_at", 0) < time.time():
        raise ValueError("Stream expired or unknown; call torrentio_streams again")
    return record


def resolve(payload, session=None):
    if set(payload) - {"schema_version", "operation", "stream_id", "allow_provider_download"}:
        raise ValueError("Unknown stream resolution fields")
    allowed = payload.get("allow_provider_download", False)
    if type(allowed) is not bool:
        raise ValueError("allow_provider_download must be boolean")
    record = load_stream(payload.get("stream_id"))
    stream = record["stream"]
    if stream["transport"] != "debrid":
        return {"state": "p2p_required", "stream": stream}
    if not allowed:
        return {"state": "needs_provider_resolution", "stream": stream,
                "reason": "Resolving can add a torrent to your provider account, even when claimed cached. Set allow_provider_download explicitly to permit this."}
    url = record["url"]
    addon_url(url)
    if session is None:
        import requests
        session = requests.Session()
    location = request(session, url)
    if not isinstance(location, str):
        raise TorrentioError("Torrentio returned no stream location")
    target = urlparse(urljoin(url, location))
    if target.hostname == HOST:
        state = "waiting_provider" if target.path.startswith("/videos/downloading_") else "failed"
        # Static failures/download placeholders are never inspected or played.
        return {"state": state, "stream": stream, "reason": "provider_not_ready"}
    if target.scheme != "https" or not target.hostname or target.username or target.password or target.fragment:
        raise TorrentioError("Provider returned no valid direct HTTPS media link")
    return {"state": "ready", "stream": stream, "url": target.geturl()}


def execute(payload, session=None):
    operation = payload.get("operation") if isinstance(payload, dict) else None
    try:
        if not isinstance(payload, dict) or type(payload.get("schema_version")) is not int or payload["schema_version"] != 1:
            raise ValueError("schema_version must be 1")
        if operation == "torrentio_streams":
            result = streams(payload, session)
        elif operation == "torrentio_candidates":
            result = streams(payload, session, register=False)
        elif operation == "register_streams":
            result = register_selected(payload)
        elif operation == "resolve_stream":
            result = resolve(payload, session)
        else:
            raise ValueError("Unknown Torrentio operation")
        return {"schema_version": 1, "operation": operation, **result}
    except Exception as error:
        return {"schema_version": 1, "operation": operation, "state": "failed",
                "error": {"code": type(error).__name__, "message": str(error) if isinstance(error, (ValueError, TorrentioError)) else "Local stream configuration or dependency failed"}}


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8")
    try:
        raw = sys.stdin.buffer.read(32 * 1024 * 1024 + 1)
        if len(raw) > 32 * 1024 * 1024:
            raise ValueError()
        output = execute(json.loads(raw.decode("utf-8-sig")))
    except (ValueError, UnicodeError):
        output = {"state": "failed", "error": {"code": "invalid_request"}}
    # Private IPC only: resolve_stream includes a signed URL, consumed by native
    # inspection or execution. Do not expose this helper as an MCP tool itself.
    print(json.dumps(output, ensure_ascii=False))
