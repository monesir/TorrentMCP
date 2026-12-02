"""Versioned, single-operation JSON protocol. Agent decisions enter as data."""
import re
import uuid
from pathlib import Path
from urllib.parse import urlparse, parse_qs
from runtime_config import config_dir, read_json, write_json
from download_execution import ExecutionError
from debrid_providers import SERVICES, ProviderError

FIELDS = {
    "provider_files": ({"service", "transfer_id", "info_hash_v1"}, {"service"}),
    "monitor_manage": ({"action", "title", "season", "current_episode", "quality", "source_type",
                        "tracker_name", "episodes_per_drop", "air_day", "release_window",
                        "episode", "download_job_id", "watch_job_id", "replace_failed"}, {"action", "title", "season"}),
    "storage": ({"action", "directories", "relative_directory", "size_bytes", "temporary_bytes", "reservation_id"}, set()),
    "subtitle_deduplicate": ({"paths"}, {"paths"}),
    "media_mux": ({"video_path", "subtitles", "output_path", "working_directories", "timeout_seconds", "on_insufficient_space"}, {"video_path", "subtitles", "output_path"}),
    "download_watch": ({"download_job_id", "target_path", "expected_size_bytes", "expected_sha256", "timeout_seconds", "sync_jobs", "mux_request", "allow_unverified_mux"}, {"download_job_id", "target_path", "expected_size_bytes"}),
    "download": ({"reference", "selection", "download", "filename", "allow_provider_download"}, {"reference"}),
    "play": ({"media", "stream_id", "player", "subtitle_path", "subtitle_paths", "default_subtitle_path", "title", "allow_provider_download"}, set()),
    "subtitle_search": ({"query", "imdb_id", "language", "release_type", "season", "episode", "stream_id", "video_path", "video_identity", "providers"}, {"query"}),
    "subtitle_download": ({"subtitle", "output_dir", "basename", "archive_member"}, {"subtitle", "output_dir"}),
    "subtitle_sync": ({"video_path", "reference_subtitle_path", "reference_stream", "subtitle_path", "output_path", "tool", "timeout_seconds"}, {"subtitle_path"}),
    "subtitle_shift": ({"subtitle_path", "offset_seconds", "output_path"}, {"subtitle_path", "offset_seconds"}),
    "subtitle_repair_encoding": ({"subtitle_path", "output_path"}, {"subtitle_path"}),
    "status": ({"job_id", "wait_ms", "view"}, {"job_id"}),
}


def validate(request):
    if not isinstance(request, dict) or type(request.get("schema_version")) is not int or request["schema_version"] != 1:
        raise ValueError("schema_version must be 1")
    operation = request.get("operation")
    if not isinstance(operation, str) or operation not in FIELDS:
        raise ValueError("Choose one supported operation")
    allowed, required = FIELDS[operation]
    if set(request) - (allowed | {"schema_version", "operation"}) or not required <= set(request):
        raise ValueError("Missing or unknown operation fields")
    if "allow_provider_download" in request and type(request["allow_provider_download"]) is not bool:
        raise ValueError("allow_provider_download must be boolean")
    for key in required - {"reference", "subtitle", "offset_seconds", "paths", "subtitles", "expected_size_bytes", "season"}:
        if not isinstance(request[key], str) or not request[key].strip():
            raise ValueError(key + " must be a nonempty string")
    if operation == "monitor_manage":
        policies = {"quality", "source_type", "tracker_name", "episodes_per_drop", "air_day", "release_window"}
        recording = {"episode", "download_job_id"}
        fields = {"add": policies | {"current_episode"}, "update": policies,
                  "pause": set(), "resume": set(), "refresh": set(),
                  "record": recording | {"watch_job_id", "replace_failed"}}
        action = request["action"]
        if action not in fields or set(request) - (required | fields[action] | {"schema_version", "operation"}):
            raise ValueError("Fields must match the monitor action")
        if action == "record" and not recording <= set(request):
            raise ValueError("Recording requires an episode and its download job")
        for field in ("season", "current_episode", "episode", "episodes_per_drop"):
            if field in request:
                low, high = (1, 50) if field == "episodes_per_drop" else (0, 65535)
                if type(request[field]) is not int or not low <= request[field] <= high:
                    raise ValueError("Invalid " + field)
        for field in ("title", "quality", "tracker_name", "air_day", "release_window"):
            if field in request and (not isinstance(request[field], str) or not 1 <= len(request[field].strip()) <= 200
                                     or any(ord(c) < 32 for c in request[field])):
                raise ValueError("Invalid " + field)
        if request.get("source_type", "debrid") not in ("debrid", "public", "private", "private_tracker"):
            raise ValueError("Invalid episode source policy")
    elif operation == "provider_files":
        from provider_stream import validate as validate_provider
        validate_provider({key:value for key,value in request.items() if key not in ('schema_version','operation')})
    elif operation in ("storage", "subtitle_deduplicate", "media_mux", "download_watch"):
        import importlib
        module = importlib.import_module({"storage":"media_storage", "subtitle_deduplicate":"subtitle_duplicates", "media_mux":"media_mux", "download_watch":"download_watch"}[operation])
        module.validate(request)
    elif operation == "download":
        reference = request["reference"]
        if not isinstance(reference, dict) or set(reference) - {"kind", "uri", "id", "service"}:
            raise ValueError("Invalid reference fields")
        kind = reference.get("kind")
        if kind == "torrentio_stream":
            if set(reference) != {"kind", "id"} or not isinstance(reference["id"], str) or not re.fullmatch(r"[a-f0-9]{32}", reference["id"]):
                raise ValueError("Invalid Torrentio stream ID")
        elif kind == "provider_transfer":
            if set(reference) - {"kind", "id", "service"} or not {"kind", "id"} <= set(reference) or not isinstance(reference["id"], str) or not re.fullmatch(r"[A-Za-z0-9_-]{1,128}", reference["id"]):
                raise ValueError("Invalid provider transfer ID")
            if reference.get("service", "realdebrid") not in SERVICES:
                raise ValueError("Unknown transfer provider")
        elif kind in ("magnet", "https"):
            uri = reference.get("uri")
            if set(reference) != {"kind", "uri"} or not isinstance(uri, str) or any(c in uri for c in "\r\n\x00"):
                raise ValueError("Invalid reference URI")
            parsed = urlparse(uri)
            if kind == "https" and (parsed.scheme != "https" or not parsed.hostname or parsed.username or parsed.password):
                raise ValueError("Expected an HTTPS URL without userinfo")
            if kind == "magnet" and (parsed.scheme != "magnet" or not any(re.fullmatch(r"urn:btih:(?:[0-9a-fA-F]{40}|[A-Z2-7a-z]{32})", h) for h in parse_qs(parsed.query).get("xt", []))):
                raise ValueError("Expected a v1 magnet URI")
        else:
            raise ValueError("reference.kind must be https, magnet, provider_transfer or torrentio_stream")
        selection = request.get("selection", {})
        if not isinstance(selection, dict) or set(selection) - {"paths", "all_media"}:
            raise ValueError("Invalid selection fields")
        if "all_media" in selection and type(selection["all_media"]) is not bool:
            raise ValueError("selection.all_media must be boolean")
        if "paths" in selection and (not isinstance(selection["paths"], list) or not selection["paths"] or any(not isinstance(p, str) or not p or "\x00" in p for p in selection["paths"])):
            raise ValueError("selection.paths must contain explicit file paths")
        if selection.get("paths") and (selection.get("all_media") or len(set(selection["paths"])) != len(selection["paths"])):
            raise ValueError("Conflicting or duplicate file selection")
        options = request.get("download", {})
        if not isinstance(options, dict) or set(options) - {"service", "client", "output_dir", "remote_host", "remote_wait_ms", "remote_expected_sha256", "remote_subtitle_path"}:
            raise ValueError("Invalid download fields")
        if options.get("service", "auto") not in ("auto", "none", *SERVICES) or options.get("client", "auto") not in ("auto", "aria2", "qbittorrent", "idm", "fdm"):
            raise ValueError("Unsupported download service/client")
        if kind in ("https", "torrentio_stream") and (selection or options.get("service", "auto") not in ("auto", "none")):
            raise ValueError("A direct link already identifies its file and does not use cloud selection/service")
        if kind == "provider_transfer" and options.get("service", "auto") not in ("auto", reference.get("service", "realdebrid")):
            raise ValueError("Provider transfer identity conflicts with download.service")
        if "remote_host" in options:
            from remote_download import validate as validate_remote
            validate_remote(options["remote_host"], options.get("output_dir"))
            if options.get("client", "auto") != "auto":
                raise ValueError("Remote downloads automatically select aria2, curl or PowerShell")
            if kind == "magnet" and options.get("service") == "none":
                raise ValueError("Remote delivery of a magnet requires a local debrid provider")
        if "remote_wait_ms" in options:
            wait = options["remote_wait_ms"]
            if "remote_host" not in options or type(wait) is not int or not 0 <= wait <= 20_000:
                raise ValueError("remote_wait_ms requires remote_host and must be 0..20000")
        if "remote_expected_sha256" in options:
            digest = options["remote_expected_sha256"]
            if "remote_host" not in options or not isinstance(digest, str) or not re.fullmatch(r"[0-9a-fA-F]{64}", digest):
                raise ValueError("remote_expected_sha256 requires remote_host and 64 hexadecimal characters")
            if kind in ("provider_transfer", "magnet") and len(selection.get("paths", ())) != 1:
                raise ValueError("remote_expected_sha256 requires exactly one selected manifest path")
        if "remote_subtitle_path" in options:
            path = options["remote_subtitle_path"]
            if "remote_host" not in options or not isinstance(path, str) or not path or any(c in path for c in "\r\n\x00"):
                raise ValueError("remote_subtitle_path requires remote_host and a local subtitle path")
            if kind in ("provider_transfer", "magnet") and len(selection.get("paths", ())) != 1:
                raise ValueError("remote_subtitle_path requires exactly one selected manifest path")
        for key, value in (("output_dir", options.get("output_dir")), ("filename", request.get("filename"))):
            if value is not None and (not isinstance(value, str) or not value.strip() or any(c in value for c in "\r\n\x00")):
                raise ValueError("Invalid " + key)
    elif operation == "status":
        if not re.fullmatch(r"[a-f0-9]{32}", request["job_id"]):
            raise ValueError("Invalid job_id")
        wait = request.get("wait_ms", 0)
        if type(wait) is not int or not 0 <= wait <= 20_000:
            raise ValueError("wait_ms must be 0..20000")
        if request.get("view", "compact") not in ("compact", "full"):
            raise ValueError("view must be compact or full")
    elif operation == "play":
        if request.get("player", "auto") not in ("auto", "mpc", "mpv", "potplayer", "vlc"):
            raise ValueError("Invalid player")
        if ("media" in request) == ("stream_id" in request):
            raise ValueError("Supply exactly one of media or stream_id")
        if "stream_id" in request and (not isinstance(request["stream_id"], str) or not re.fullmatch(r"[a-f0-9]{32}", request["stream_id"])):
            raise ValueError("Invalid stream_id")
        from media_playback import validate as validate_playback
        validate_playback(request)
    elif operation == "subtitle_download":
        if not isinstance(request["subtitle"], dict) or request["subtitle"].get("provider") not in ("subdl", "subsource", "subscene", "stremio_opensubtitles"):
            raise ValueError("Supply one selected subtitle record from subtitle_search")
        if request.get("basename") is not None and (not isinstance(request["basename"], str) or not request["basename"].strip()):
            raise ValueError("Invalid basename")
        if "archive_member" in request and (not isinstance(request["archive_member"], str) or not request["archive_member"]):
            raise ValueError("Invalid archive_member")
    elif operation == "subtitle_sync":
        if request.get("output_path") is not None and (not isinstance(request["output_path"], str) or not request["output_path"].strip()):
            raise ValueError("Invalid output_path")
        from subtitle_timing import validate_fields
        validate_fields(request)
    elif operation == "subtitle_shift":
        from subtitle_timing import validate_shift
        validate_shift(request["subtitle_path"], request["offset_seconds"], request.get("output_path"))
    elif operation == "subtitle_repair_encoding":
        from subtitle_encoding import validate as validate_encoding
        validate_encoding(request["subtitle_path"], request.get("output_path"))
    elif operation == "subtitle_search":
        if not isinstance(request.get("language", "ar"), str) or not re.fullmatch(r"[a-z]{2,3}", request.get("language", "ar")):
            raise ValueError("language must be an explicit ISO language code")
        if request.get("imdb_id") is not None and (not isinstance(request["imdb_id"], str) or not re.fullmatch(r"tt\d+", request["imdb_id"])):
            raise ValueError("Invalid imdb_id")
        if request.get("release_type") is not None and not isinstance(request["release_type"], str):
            raise ValueError("Invalid release_type")
        from subtitle_matching import validate_fields
        validate_fields(request)
    return operation


def status(request):
    path = config_dir() / "torrentx-execution" / (request["job_id"] + ".json")
    if not path.is_file():
        raise ValueError("Unknown job_id")
    record = read_json(path)
    result = record["result"]
    path_filter = record.get("remote_selected_path") if request.get("view", "compact") == "compact" else None
    if result.get("remote_host") and result.get("state") in ("submitted", "submission_unknown", "downloading"):
        from remote_download import call
        wait = request.get("wait_ms", 0)
        fields = {"wait_ms": wait} if wait else None
        live = call(result["remote_host"], "status", request["job_id"], fields)
        merged = {**result, **live, "job_id": request["job_id"]}
        # The remote worker's completed receipt is durable. Persist it so
        # status after completion stays usable even when the host goes offline.
        # Transient status replies must never replace the submission receipt.
        if live.get("state") == "completed" and live.get("completion_confirmed") is True:
            try:
                write_json(path, {**record, "result": merged})
            except OSError:
                pass  # The live completion remains valid if local caching fails.
        return remote_download_reply(path_filter, merged)
    if (not result.get("remote_auto_wait") and result.get("state") in
            ("waiting_provider", "needs_selection", "provider_ready", "cache_miss") and result.get("transfer_id")):
        import debrid_manager as manager
        from download_execution import read_transfer
        result = read_transfer(manager, result["transfer_id"], result.get("service", "realdebrid"))
        result.pop("_raw", None)
    return remote_download_reply(path_filter, {**result, "job_id": request["job_id"]})


def remote_download_reply(path, result):
    """Project a remote result while keeping its complete saved record."""
    files = result.get("files")
    if (not result.get("remote_host") or result.get("state") not in ("submitted", "downloading", "completed")
            or not isinstance(path, str) or not isinstance(files, list) or len(files) <= 1):
        return result
    path = path.lstrip("/")
    matches = [row for row in files if isinstance(row, dict)
               and isinstance(row.get("path"), str) and row["path"].lstrip("/") == path]
    if len(matches) != 1:
        return result
    return {**result, "files": matches, "manifest_file_count": len(files), "file_scope": "selected"}


def execute(request, *, prior_sync_seconds=0):
    operation = request.get("operation") if isinstance(request, dict) else None
    record_path = None
    identifier = None
    remote_selected_path = None
    try:
        operation = validate(request)
        subtitle = None
        if operation == "download" and "remote_subtitle_path" in request.get("download", {}):
            from remote_download import prepare_subtitle
            subtitle = prepare_subtitle(request["download"]["remote_subtitle_path"])
        if operation not in ("provider_files", "status", "subtitle_search", "subtitle_deduplicate", "monitor_manage"):
            identifier = uuid.uuid4().hex
            record_path = config_dir() / "torrentx-execution" / (identifier + ".json")
            # Ensure the result store is writable before requesting an external action.
            write_json(record_path, {"operation": operation, "result": {"state": "executing"}})
        # Resolve only the exact stream the agent chose. Do not combine playback,
        # downloads, subtitle search or inspection into a hidden workflow.
        stream_id = request.get("stream_id") if operation == "play" else None
        if operation == "download" and request["reference"]["kind"] == "torrentio_stream":
            stream_id = request["reference"]["id"]
        resolved = None
        if stream_id:
            from torrentio import execute as resolve_stream
            resolved = resolve_stream({"schema_version": 1, "operation": "resolve_stream", "stream_id": stream_id,
                                       "allow_provider_download": request.get("allow_provider_download", False)})
            if resolved["state"] == "ready":
                request = {**request}
                if operation == "play":
                    request["media"] = resolved["url"]
                else:
                    request["reference"] = {"kind": "https", "uri": resolved["url"]}
        if operation == "download_watch":
            from download_watch import start
            result = start(request, identifier)
            if result["state"] == "already_scheduled":
                result["job_id"] = identifier
                write_json(record_path, {"operation":operation,"result":result})
            # Worker owns subsequent status writes. Do not overwrite its progress
            # with the parent's scheduled acknowledgement after it starts.
            return {"schema_version":1,"operation":operation,**result}
        if operation == "monitor_manage":
            from series_monitor import manage
            result = manage(request)
        elif operation == "provider_files":
            from provider_stream import catalog
            import debrid_manager as manager
            result = catalog({key:value for key,value in request.items() if key not in ('schema_version','operation')}, manager)
        elif operation == "storage":
            from media_storage import execute as storage
            result = storage(request)
        elif operation == "subtitle_deduplicate":
            from subtitle_duplicates import compare
            result = compare(request["paths"])
        elif operation == "media_mux":
            from media_mux import mux
            result = mux(request)
        elif resolved is not None and resolved["state"] != "ready":
            result = {k: v for k, v in resolved.items() if k not in ("schema_version", "operation", "url")}
        elif operation == "status":
            result = status(request)
        elif operation == "download":
            import debrid_manager as manager
            from download_execution import submit
            if request.get("download", {}).get("remote_host"):
                from remote_download import selected_manifest_path
                remote_selected_path = selected_manifest_path(request)
            result = submit(request, manager, identifier, subtitle=subtitle)
            if (request.get("download", {}).get("remote_host") and result.get("state") == "waiting_provider"
                    and result.get("service") == "torbox" and result.get("transfer_id")):
                from remote_download import schedule_wait
                result = schedule_wait(request, result, identifier, record_path, subtitle=subtitle)
                return {"schema_version": 1, "operation": operation, **result}
        elif operation == "play":
            import debrid_manager as manager
            options = {key:request[key] for key in ("subtitle_paths", "title", "default_subtitle_path") if key in request}
            raw = manager.stream_to_player(request["media"], request.get("subtitle_path"), request.get("player"), **options)
            result = {"state": "submitted" if raw.get("success") is True else "failed",
                      "player": raw.get("player"), "completion_confirmed": False}
            for key in ("process_id", "requested_player", "player_fallback_from", "player_fallback_reason", "evidence_source", "playback_confirmed",
                        "submitted_subtitle_paths", "subtitle_count", "media_kind", "playlist_file", "default_subtitle_path", "default_subtitle_confirmed"):
                if key in raw:result[key] = raw[key]
            if result['state']=='failed':
                result['error'] = raw['error'] if isinstance(raw.get('error'),dict) else {'code':'player_launch_failed','message':'Player did not acknowledge the launch'}
        elif operation == "subtitle_shift":
            from subtitle_timing import shift
            result = shift(request["subtitle_path"], request["offset_seconds"], request.get("output_path"))
        elif operation == "subtitle_repair_encoding":
            from subtitle_encoding import repair
            result = repair(request["subtitle_path"], request.get("output_path"))
        elif operation == "subtitle_sync":
            from subtitle_timing import synchronize
            options = {key:request[key] for key in ("reference_subtitle_path", "reference_stream", "tool", "timeout_seconds") if key in request}
            result = synchronize(request.get("video_path"), request["subtitle_path"], request.get("output_path"), prior_sync_seconds=prior_sync_seconds, **options)
            result.setdefault("state", "completed" if result.get("success") is True else "failed")
        else:
            import subtitle_manager as subtitles
            if operation == "subtitle_search":
                from subtitle_matching import video_identity
                identity = video_identity(request)
                result = subtitles.search_all_subtitles(request["query"], request.get("imdb_id"), request.get("language", "ar"), request.get("release_type"),
                                                       identity=identity, **{key:request[key] for key in ("season", "episode", "providers") if key in request})
                sources = result.get("sources", {})
                completed = sum(s.get("success") is True for s in sources.values())
                result["state"] = "completed" if sources and completed == len(sources) else "partial" if completed else "failed"
            elif operation == "subtitle_download":
                from runtime_config import safe_filename
                basename = safe_filename(request["basename"]) if request.get("basename") else None
                options = {"archive_member":request["archive_member"]} if "archive_member" in request else {}
                result = subtitles.download_subtitle_file(request["subtitle"], request["output_dir"], basename, **options)
                result.setdefault("state", "completed" if result.get("success") is True else "failed")
        if record_path is not None:
            # Persist only the result, never keys, raw prompts, or signed source URLs.
            result["job_id"] = identifier
            try:
                record = {"operation": operation, "result": result}
                if remote_selected_path is not None:
                    record["remote_selected_path"] = remote_selected_path
                write_json(record_path, record)
            except OSError:
                result["status_persistence_failed"] = True
        if operation == "download":
            result = remote_download_reply(remote_selected_path, result)
        return {"schema_version": 1, "operation": operation, **result}
    except Exception as error:
        # Network/parser/optional-dependency failures remain one JSON response.
        # Do not print third-party error bodies, which can contain credentials.
        message = str(error) if isinstance(error, (ValueError, ExecutionError, ProviderError, FileNotFoundError)) else type(error).__name__
        result = {"schema_version": 1, "operation": operation, "state": "failed", "error": {"code": type(error).__name__, "message": message}}
        if identifier is not None:
            result["job_id"] = identifier
            try:
                write_json(record_path, {"operation": operation, "result": result})
            except OSError:
                result["status_persistence_failed"] = True
        return result
