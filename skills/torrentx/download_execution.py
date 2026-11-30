"""Transport execution for an agent-selected reference, without search or probing.

Existing backend integrations are reused. Additional providers and full download
monitoring remain separate work; neither is implied by a submission acknowledgement.
"""
from concurrent.futures import ThreadPoolExecutor
from pathlib import PurePosixPath
from runtime_config import safe_filename
from debrid_providers import SERVICES, ProviderError, provider, public_transfer, require


class ExecutionError(RuntimeError):
    pass


def checked(response):
    if not isinstance(response, dict) or response.get("error"):
        raise ExecutionError("The provider rejected the request; check its credentials and availability")
    return response


def read_transfer(manager, identifier, service="realdebrid"):
    if service != "realdebrid":
        return public_transfer(provider(service, manager).status(identifier))
    info = checked(manager.api_request("torrents/info/" + identifier))
    status = info.get("status")
    if status in ("error", "magnet_error", "virus", "dead"):
        raise ExecutionError("The cloud transfer failed")
    return {"service": "realdebrid", "state": "provider_ready" if status == "downloaded" else "waiting_provider",
            "transfer_id": identifier, "provider_status": status,
            "files": [{"id": f["id"], "path": f["path"], "size_bytes": f.get("bytes"), "selected": bool(f.get("selected"))}
                      for f in info.get("files", [])], "_raw": info}


def selected_files(files, selection):
    media = [f for f in files if str(f.get("path", "")).lower().endswith((".mkv", ".mp4", ".avi", ".ts", ".m2ts", ".webm"))]
    paths = selection.get("paths")
    if paths:
        keys = [path.lstrip("/") for path in paths]
        requested = set(keys)
        matches = {}
        for file in media:
            key = file["path"].lstrip("/")
            if key in requested:
                matches[key] = None if key in matches else file
        chosen = []
        for key in keys:
            file = matches.get(key)
            if file is None:
                raise ExecutionError("A selected file does not uniquely match the provider manifest")
            chosen.append(file)
        return chosen
    if selection.get("all_media"):
        if not media:
            raise ExecutionError("No media files are present")
        return media
    if len(media) == 1:
        return media
    return []


def choose_client(manager, configured, kind):
    if configured != "auto":
        return configured
    if kind == "magnet":
        return "qbittorrent"
    config = manager.load_config()
    return config.get("default_downloader", "aria2")


def provider_failure(service, identifier, error):
    return {"state":"failed","service":service,"transfer_id":str(identifier),
            "error":{"code":"provider_operation_failed","message":str(error)}}


def submit(request, manager, job_id=None, *, ready_transfer=None, subtitle=None):
    reference = request["reference"]
    options = request.get("download", {})
    selection = request.get("selection", {})
    kind = reference["kind"]
    remote = options.get("remote_host")
    owned_torbox = remote and kind == "provider_transfer" and reference.get("service") == "torbox"
    adapter = None
    if ready_transfer is not None and (
        not remote or kind != "provider_transfer" or reference.get("service") != "torbox"
        or ready_transfer.get("service") != "torbox" or ready_transfer.get("state") != "provider_ready"
        or ready_transfer.get("transfer_id") != reference.get("id")
    ):
        raise ExecutionError("The ready TorBox receipt does not match the remote transfer")
    if remote:
        from remote_download import preflight, submit as remote_submit
        if owned_torbox and ready_transfer is None:
            identifier = reference["id"]

            def read_owned_transfer():
                configured = provider("torbox", manager)
                return configured, configured.status(identifier)

            # Both operations are read-only. Link preparation and submission
            # still require a successful SSH preflight.
            with ThreadPoolExecutor(max_workers=1) as checks:
                transfer_check = checks.submit(read_owned_transfer)
                check = preflight(options, job_id)
                if check["state"] != "remote_ready":
                    transfer_check.cancel()
                    return check
                try:
                    adapter, ready_transfer = transfer_check.result()
                except (ProviderError, ExecutionError) as error:
                    return provider_failure("torbox", identifier, error)
        elif kind != "https":
            # Check the host first when the next step could alter a provider
            # transfer. Direct HTTPS has no such step; submit checks the path.
            check = preflight(options, job_id)
            if check["state"] != "remote_ready":
                return check
    def deliver(files):
        if remote:
            return remote_submit(files, options, job_id, subtitle=subtitle)
        client = choose_client(manager, options.get("client", "auto"), "https")
        return launch(files, client, options.get("output_dir"), manager)

    service = options.get("service", "auto")
    if service == "auto":
        if kind == "magnet":
            service = "torbox" if remote else manager.load_config().get("default_service", "none")
        else:
            service = "none"
    if kind == "provider_transfer":
        service = reference.get("service", "realdebrid")
    if service not in ("none", *SERVICES):
        raise ExecutionError("Unsupported download provider")
    if service not in ("none", "realdebrid"):
        if adapter is None:
            adapter = provider(service, manager)
        identifier = adapter.add(reference["uri"]) if kind == "magnet" else reference["id"]
        require(identifier is not None and str(identifier), "Provider returned no transfer identity")
        try:
            # The detached coordinator just checked this same transfer. Resolve
            # links against that manifest instead of requesting it a second time.
            transfer = ready_transfer if ready_transfer is not None else adapter.status(str(identifier))
            public = public_transfer(transfer)
            if transfer["state"] != "provider_ready":
                return public
            chosen = selected_files(transfer["files"], selection)
            if not chosen:
                return {**public, "state":"needs_selection"}
            files = adapter.links(str(identifier), chosen)
            require(len(files) == len(chosen), "Provider returned incomplete file links")
            if remote:
                sizes = {PurePosixPath(file["path"]).name: file.get("size_bytes") for file in chosen}
                files = [{**file, "size_bytes": sizes.get(file.get("name"))} for file in files]
            return {**public, **deliver(files)}
        except (ProviderError, ExecutionError) as error:
            # An add may already have succeeded. Preserve its provider identity
            # so a transient status/link failure never forces a duplicate add.
            return provider_failure(service, identifier, error)
    if kind == "https":
        files = [{"url": reference["uri"], "name": request.get("filename")}]
    elif service == "none":
        if selection.get("paths"):
            return {"state": "needs_selection", "reason": "The desktop client adapter cannot enforce per-file selection; no download was submitted"}
        if not selection.get("all_media"):
            return {"state": "needs_selection", "reason": "Explicit selection.all_media is required before submitting a whole P2P torrent"}
        client = choose_client(manager, options.get("client", "auto"), "magnet")
        files = [{"url": reference["uri"], "name": None}]
        return launch(files, client, options.get("output_dir"), manager)
    else:
        if kind == "magnet":
            added = checked(manager.api_request("torrents/addMagnet", data={"magnet": reference["uri"]}, method="POST"))
            identifier = added.get("id")
            if not isinstance(identifier, str) or not identifier:
                raise ExecutionError("The provider returned no transfer identity")
        else:
            identifier = reference["id"]
        transfer = read_transfer(manager, identifier)
        info = transfer.pop("_raw")
        if info.get("status") == "waiting_files_selection":
            chosen = selected_files(transfer["files"], selection)
            if not chosen:
                return {**transfer, "state": "needs_selection"}
            checked(manager.api_request("torrents/selectFiles/" + identifier,
                                        data={"files": ",".join(str(f["id"]) for f in chosen)}, method="POST"))
            return {**transfer, "state": "waiting_provider"}
        if transfer["state"] != "provider_ready":
            return transfer
        selected = [f for f in info.get("files", []) if f.get("selected")]
        links = info.get("links", [])
        if len(links) != len(selected):
            raise ExecutionError("Provider file/link mapping is incomplete")
        chosen = selected_files(selected, selection)
        if not chosen:
            return {**transfer, "state": "needs_selection"}
        selected_by_id = {f["id"]: link for f, link in zip(selected, links)}
        files = []
        for file in chosen:
            resolved = checked(manager.api_request("unrestrict/link", data={"link": selected_by_id[file["id"]]}, method="POST"))
            if not isinstance(resolved.get("download"), str) or not resolved["download"].startswith("https://"):
                raise ExecutionError("The provider returned no HTTPS download link")
            files.append({"url": resolved["download"], "name": PurePosixPath(file["path"]).name,
                          "size_bytes": file.get("bytes")})
    return deliver(files)


def launch(files, client, output_dir, manager):
    submissions = []
    for file in files:
        name = safe_filename(file["name"]) if file.get("name") else None
        response = manager.send_to_downloader(file["url"], downloader=client, output_dir=output_dir, file_name=name)
        accepted = isinstance(response, dict) and response.get("success") is True
        submissions.append({"filename": name, "client": response.get("downloader", client) if isinstance(response, dict) else client,
                            "state": "submitted" if accepted else "failed"})
        if accepted and response.get("target_path"):
            from pathlib import Path
            submissions[-1]["target_path"] = str(Path(response["target_path"]).resolve())
        if accepted and type(response.get("process_id")) is int:
            submissions[-1]["process_id"] = response["process_id"]
            submissions[-1]["launch_method"] = response.get("launch_method")
    accepted = sum(s["state"] == "submitted" for s in submissions)
    return {"state": "submitted" if accepted == len(files) else "partial" if accepted else "failed",
            "submissions": submissions, "completion_confirmed": False, "monitoring": "submission_only",
            "evidence_source": "downloader_acknowledgement"}
