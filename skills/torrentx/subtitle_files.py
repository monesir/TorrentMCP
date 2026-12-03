"""Download one chosen external subtitle, preserving its bytes and format."""
import io
from pathlib import Path
import re
from urllib.parse import unquote, urlparse
from urllib.request import Request, HTTPRedirectHandler, build_opener
import zipfile
from runtime_config import safe_filename

EXTENSIONS = {".srt", ".ass", ".ssa", ".vtt"}
LIMIT = 8 * 1024 * 1024


class SubtitleRedirects(HTTPRedirectHandler):
    def redirect_request(self, request, response, code, message, headers, target):
        parsed = urlparse(target)
        if parsed.scheme != "https" or not parsed.hostname or parsed.username or parsed.password:
            raise ValueError("Subtitle redirect is not HTTPS")
        redirected = super().redirect_request(request, response, code, message, headers, target)
        if redirected and parsed.hostname != urlparse(request.full_url).hostname:
            redirected.remove_header("X-api-key")
        return redirected


def fetch(url, headers):
    parsed = urlparse(url or "")
    if parsed.scheme != "https" or not parsed.hostname or parsed.username or parsed.password or parsed.fragment:
        raise ValueError("Choose an HTTPS subtitle download URL")
    # An API credential belongs only to that provider, including after redirects.
    headers = dict(headers)
    if parsed.hostname != "api.subsource.net":
        headers.pop("X-API-Key", None)
    with build_opener(SubtitleRedirects()).open(Request(url, headers=headers), timeout=20) as response:
        content = response.read(LIMIT + 1)
    if len(content) > LIMIT:
        raise ValueError("Subtitle response exceeds 8 MiB")
    if not content or content.lstrip().lower().startswith((b"<!doctype html", b"<html")):
        raise ValueError("Subtitle endpoint returned no subtitle content")
    return content


def download(record, output_dir, basename=None, archive_member=None):
    import subtitle_manager
    headers = {"User-Agent":"torrentx"}
    if record.get("provider") == "subsource":
        key = subtitle_manager.load_config().get("services", {}).get("subsource", {}).get("api_key")
        if key:
            if not isinstance(key, str) or any(ord(character) < 32 for character in key):
                raise ValueError("Invalid local subtitle credential")
            headers["X-API-Key"] = key
    url = record.get("download_url")
    if not url and record.get("provider") == "subscene":
        html = fetch(record.get("page_url"), headers).decode("utf-8", errors="replace")
        link = re.search(r'href="(/subtitles/download/[^\"]+)"', html)
        url = "https://sub-scene.com" + link[1] if link else None
    if not url:
        raise ValueError("Selected subtitle has no download URL")
    content = fetch(url, headers)
    filename = Path(unquote(urlparse(url).path)).name
    if content.startswith(b"PK\x03\x04"):
        with zipfile.ZipFile(io.BytesIO(content)) as archive:
            if len(archive.infolist()) > 1000:
                raise ValueError("Subtitle archive has too many members")
            entries = [entry for entry in archive.infolist() if not entry.is_dir() and Path(entry.filename).suffix.lower() in EXTENSIONS
                       and not entry.filename.startswith("__MACOSX")]
            if not entries:
                raise ValueError("Archive has no supported text subtitles")
            if archive_member is None and len(entries) != 1:
                return {"success":False,"state":"needs_selection","archive_members":[{"name":entry.filename,"size_bytes":entry.file_size} for entry in entries]}
            selected = [entry for entry in entries if archive_member is None or entry.filename == archive_member]
            if len(selected) != 1:
                raise ValueError("Choose exactly one returned archive_member")
            entry = selected[0]
            if not 0 < entry.file_size <= LIMIT:
                raise ValueError("Selected subtitle exceeds 8 MiB or is empty")
            content, filename = archive.read(entry), entry.filename
    elif archive_member is not None:
        raise ValueError("archive_member was supplied for a non-archive subtitle")
    extension = Path(filename).suffix.lower()
    if extension not in EXTENSIONS:
        # Some subtitle CDNs use extensionless IDs. Identify text format, never assume SRT.
        if content.lstrip(b"\xef\xbb\xbf \r\n").startswith(b"WEBVTT"):
            extension = ".vtt"
        elif b"[Script Info]" in content and b"[Events]" in content:
            extension = ".ass"
        elif re.search(rb"\d{1,3}:\d{2}:\d{2}[,.]\d{3}\s*-->", content):
            extension = ".srt"
        else:
            raise ValueError("Response is not a recognized text subtitle")
    directory = Path(output_dir)
    directory.mkdir(parents=True, exist_ok=True)
    name = safe_filename(basename) + extension if basename else safe_filename(Path(filename.replace("\\", "/")).name)
    if Path(name).suffix.lower() not in EXTENSIONS:
        name = "subtitle" + extension
    output = directory / name
    with output.open("xb") as target:
        target.write(content)
    from subtitle_encoding import diagnose
    return {"success":True,"state":"completed","files":[str(output)],"format":extension[1:],"bytes_written":len(content),"timing_status":"unknown",**diagnose(content)}
