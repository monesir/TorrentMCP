//! Mutating cloud preparation is separate from the read-only catalog and inspection paths.
//! A returned transfer ID is retained even when later preparation fails.
use super::{
    DebridLinkStatus, ProviderResult, RD_REJECTED, RealDebridStatus, Service, Transfer, Transport,
    debrid_link_file, debrid_link_status, https_link, id_text, public_receipt, read_key,
    real_debrid_link, real_debrid_status, remaining, torbox_link, torbox_status, transfer_id,
    truthy,
};
use futures_util::{StreamExt, stream::FuturesOrdered};
use reqwest::{Method, multipart::Form};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio_util::sync::CancellationToken;

pub(in crate::execution) enum Source<'a> {
    Existing(&'a str),
    Magnet(&'a str),
}

#[derive(Clone, Copy)]
pub(in crate::execution) struct Selection<'a> {
    pub paths: Option<&'a [Value]>,
    pub all_media: bool,
}

pub(in crate::execution) struct PreparedDownload {
    pub receipt: Value,
    pub files: Vec<DownloadFile>,
}

pub(in crate::execution) struct DownloadFile {
    pub name: String,
    pub url: String,
    pub size_bytes: Option<u64>,
}

impl PreparedDownload {
    fn report(receipt: Value) -> Self {
        Self {
            receipt,
            files: Vec::new(),
        }
    }
}

pub(in crate::execution) async fn prepare(
    provider: &str,
    source: Source<'_>,
    selection: Selection<'_>,
    profile: Option<&Path>,
    cancel: &CancellationToken,
) -> PreparedDownload {
    let Some(service) = Service::from_name(provider) else {
        return PreparedDownload::report(super::provider_error(
            "ExecutionError",
            "Unsupported download provider",
        ));
    };
    if cancel.is_cancelled() {
        return PreparedDownload::report(json!({"state":"cancelled"}));
    }
    let key = match read_key(service, profile).await {
        Ok(key) => key,
        Err(message) => {
            return PreparedDownload::report(super::provider_error(
                super::provider_error_code(message),
                message,
            ));
        }
    };
    match Transport::new(service, service.base(), &key) {
        Ok(transport) => prepare_with(&transport, source, selection, profile, cancel).await,
        Err(message) => PreparedDownload::report(super::provider_error(
            super::provider_error_code(message),
            message,
        )),
    }
}

async fn prepare_with(
    transport: &Transport<'_>,
    source: Source<'_>,
    selection: Selection<'_>,
    profile: Option<&Path>,
    cancel: &CancellationToken,
) -> PreparedDownload {
    let service = transport.service;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let transfer = match source {
        Source::Existing(id) => id.to_owned(),
        Source::Magnet(magnet) => {
            if cancel.is_cancelled() {
                return PreparedDownload::report(json!({"state":"cancelled"}));
            }
            let result = tokio::select! {
                biased;
                result = tokio::time::timeout_at(deadline, add(transport, magnet, profile)) => result,
                _ = cancel.cancelled() => return PreparedDownload::report(json!({
                    "state":"cancelled","service":service.name(),"side_effects_unknown":true
                })),
            };
            match result {
                Ok(Ok(id)) => id,
                Ok(Err(message)) => {
                    return PreparedDownload::report(json!({
                        "state":"failed","service":service.name(),"side_effects_unknown":true,
                        "error":{"code":super::provider_error_code(message),"message":message}
                    }));
                }
                Err(_) => {
                    return PreparedDownload::report(json!({
                        "state":"executor_timeout","service":service.name(),"side_effects_unknown":true
                    }));
                }
            }
        }
    };
    tokio::select! {
        biased;
        result = tokio::time::timeout_at(deadline, prepare_owned(transport, &transfer, selection, profile)) => match result {
            Ok(Ok(result)) => result,
            Ok(Err(message)) => PreparedDownload::report(json!({"state":"failed","service":service.name(),
                "transfer_id":transfer,"error":{"code":"provider_operation_failed","message":message}})),
            Err(_) => PreparedDownload::report(json!({"state":"executor_timeout","service":service.name(),
                "transfer_id":transfer,"side_effects_unknown":service == Service::RealDebrid})),
        },
        _ = cancel.cancelled() => PreparedDownload::report(json!({"state":"cancelled","service":service.name(),
            "transfer_id":transfer,"side_effects_unknown":service == Service::RealDebrid})),
    }
}

async fn add(
    transport: &Transport<'_>,
    magnet: &str,
    profile: Option<&Path>,
) -> ProviderResult<String> {
    if transport.service == Service::EasyDebrid {
        return register_easy_debrid(magnet, profile).await;
    }
    let request = match transport.service {
        Service::Torbox => transport
            .build(Method::POST, "/torrents/createtorrent")
            .multipart(
                Form::new()
                    .text("magnet", magnet.to_owned())
                    .text("allow_zip", "false"),
            ),
        Service::DebridLink => transport.json_post("/seedbox/add", json!({"url":magnet})),
        Service::RealDebrid => transport
            .build(Method::POST, "/torrents/addMagnet")
            .form(&[("magnet", magnet)]),
        Service::AllDebrid => transport
            .build(Method::POST, "/v4/magnet/upload")
            .form(&[("magnets[]", magnet)]),
        Service::Premiumize => transport
            .build(Method::POST, "/transfer/create")
            .form(&[("src", magnet)]),
        Service::Offcloud => transport.json_post("/cloud", json!({"url":magnet})),
        Service::EasyDebrid => unreachable!("registered locally"),
    };
    let response = transport.request(request).await?;
    let id = match transport.service {
        Service::Torbox => &response["torrent_id"],
        Service::Offcloud => &response["requestId"],
        Service::AllDebrid => {
            let magnets = super::manifest(&response, "magnets")?;
            let [result] = magnets else {
                return Err("Provider rejected the magnet");
            };
            if truthy(&result["error"]) {
                return Err("Provider rejected the magnet");
            }
            &result["id"]
        }
        _ => &response["id"],
    };
    if transport.service == Service::RealDebrid && id.as_str().is_none() {
        return Err(RD_REJECTED);
    }
    id_text(id)
        .filter(|id| transfer_id(id))
        .ok_or("Provider returned no transfer identity")
}

async fn register_easy_debrid(magnet: &str, profile: Option<&Path>) -> ProviderResult<String> {
    use sha2::{Digest, Sha256};
    let profile = profile.ok_or("Unknown EasyDebrid source identity")?;
    let id = format!("{:x}", Sha256::digest(magnet.as_bytes()));
    let record = profile
        .join("torrentx-provider-transfers/easydebrid")
        .join(format!("{id}.json"));
    if tokio::fs::try_exists(&record)
        .await
        .map_err(|_| "Could not read the EasyDebrid source identity")?
    {
        let owned = remaining::owned_easy_source_in(profile, &id).await?;
        return (owned == magnet)
            .then_some(id)
            .ok_or("Unknown EasyDebrid source identity");
    }
    let contents = json!({"source":magnet});
    let saved = tokio::task::spawn_blocking(move || {
        super::super::local_job::write_record(&record, &contents)
    })
    .await;
    if !matches!(saved, Ok(Ok(()))) {
        return Err("Could not save the EasyDebrid source identity");
    }
    Ok(id)
}

async fn prepare_owned(
    transport: &Transport<'_>,
    id: &str,
    choice: Selection<'_>,
    profile: Option<&Path>,
) -> ProviderResult<PreparedDownload> {
    let service = transport.service;
    match service {
        Service::RealDebrid => return prepare_real_debrid(transport, id, choice).await,
        Service::DebridLink | Service::Torbox => {}
        _ => return prepare_remaining(transport, id, choice, profile).await,
    }
    let data = if service == Service::Torbox {
        torbox_status(transport, id).await?
    } else {
        debrid_link_status(transport, id).await?
    };
    let (state, ready, files, raw) = if service == Service::Torbox {
        let transfer = Transfer::decode(id, &data)?;
        (
            transfer.state.clone(),
            transfer.ready,
            transfer.files,
            &[][..],
        )
    } else {
        let transfer = DebridLinkStatus::decode(&data, id)?;
        (transfer.state, transfer.ready, transfer.files, transfer.raw)
    };
    let mut receipt = submission_receipt(service, id, &state, ready, &files);
    if !ready {
        return Ok(PreparedDownload::report(receipt));
    }
    let chosen = choose_media(&files, choice)?;
    if chosen.is_empty() {
        receipt["state"] = json!("needs_selection");
        return Ok(PreparedDownload::report(receipt));
    }
    let links = if service == Service::Torbox {
        torbox_download_files(transport, id, chosen).await?
    } else {
        chosen
            .into_iter()
            .map(|file| {
                let file_id = file["id"]
                    .as_str()
                    .ok_or("Provider returned invalid file identity")?;
                download_file(file, debrid_link_file(raw, file_id)?)
            })
            .collect::<ProviderResult<Vec<_>>>()?
    };
    Ok(PreparedDownload {
        receipt,
        files: links,
    })
}

async fn torbox_download_files(
    transport: &Transport<'_>,
    transfer: &str,
    files: Vec<&Value>,
) -> ProviderResult<Vec<DownloadFile>> {
    // Each link is bound to its requested file ID. Keep the user's selection
    // order even when the provider returns a later file first.
    const IN_FLIGHT: usize = 4;
    let mut links = Vec::with_capacity(files.len());
    let mut files = files.into_iter();
    let mut pending = FuturesOrdered::new();
    for file in files.by_ref().take(IN_FLIGHT) {
        pending.push_back(torbox_download_file(transport, transfer, file));
    }
    while let Some(link) = pending.next().await {
        links.push(link?);
        if let Some(file) = files.next() {
            pending.push_back(torbox_download_file(transport, transfer, file));
        }
    }
    Ok(links)
}

async fn torbox_download_file(
    transport: &Transport<'_>,
    transfer: &str,
    file: &Value,
) -> ProviderResult<DownloadFile> {
    let id = file["id"]
        .as_str()
        .ok_or("Provider returned invalid file identity")?;
    let link = torbox_link(transport, transfer, id).await?;
    download_file(file, &link)
}

async fn prepare_real_debrid(
    transport: &Transport<'_>,
    id: &str,
    choice: Selection<'_>,
) -> ProviderResult<PreparedDownload> {
    let info = real_debrid_status(transport, id).await?;
    let status = RealDebridStatus::decode(&info, id)?;
    let mut receipt = submission_receipt(
        Service::RealDebrid,
        id,
        status.state,
        status.ready,
        &status.files,
    );
    // Keep the original numeric ID type used by the Real-Debrid status contract.
    for (public, entry) in receipt["files"]
        .as_array_mut()
        .expect("provider files")
        .iter_mut()
        .zip(status.raw)
    {
        public["id"] = entry["id"].clone();
    }
    if status.state == "waiting_files_selection" {
        let chosen = choose_media(&status.files, choice)?;
        if chosen.is_empty() {
            receipt["state"] = json!("needs_selection");
            return Ok(PreparedDownload::report(receipt));
        }
        let ids = chosen
            .iter()
            .map(|file| {
                file["id"]
                    .as_str()
                    .filter(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()))
                    .ok_or("Provider returned invalid file identity")
            })
            .collect::<ProviderResult<Vec<_>>>()?
            .join(",");
        let request = transport
            .build(Method::POST, &format!("/torrents/selectFiles/{id}"))
            .form(&[("files", ids)]);
        if let Err(message) = transport.send(request, true).await {
            return Ok(PreparedDownload::report(
                json!({"state":"failed","service":"realdebrid","transfer_id":id,
                "side_effects_unknown":true,"error":{"code":"provider_operation_failed","message":message}}),
            ));
        }
        return Ok(PreparedDownload::report(receipt));
    }
    if !status.ready {
        return Ok(PreparedDownload::report(receipt));
    }
    let selected = status
        .files
        .iter()
        .filter(|file| file["selected"] == true)
        .collect::<Vec<_>>();
    let chosen = choose_media(selected.iter().copied(), choice)?;
    if chosen.is_empty() {
        receipt["state"] = json!("needs_selection");
        return Ok(PreparedDownload::report(receipt));
    }
    let mut files = Vec::with_capacity(chosen.len());
    for file in chosen {
        let file_id = file["id"]
            .as_str()
            .ok_or("Provider returned invalid file identity")?;
        let link = real_debrid_link(transport, &info, &selected, file_id).await?;
        files.push(download_file(file, &link)?);
    }
    Ok(PreparedDownload { receipt, files })
}

async fn prepare_remaining(
    transport: &Transport<'_>,
    id: &str,
    choice: Selection<'_>,
    profile: Option<&Path>,
) -> ProviderResult<PreparedDownload> {
    let service = transport.service;
    let easy_source = if service == Service::EasyDebrid {
        let profile = profile.ok_or("Unknown EasyDebrid source identity")?;
        Some(remaining::owned_easy_source_in(profile, id).await?)
    } else {
        None
    };
    let transfer = remaining::read_transfer(transport, id, easy_source.as_deref()).await?;
    let mut receipt = submission_receipt(
        service,
        id,
        &transfer.state,
        transfer.ready,
        &transfer.files,
    );
    if !transfer.ready {
        if service == Service::EasyDebrid {
            receipt["state"] = json!("cache_miss");
        }
        return Ok(PreparedDownload::report(receipt));
    }
    let chosen = choose_media(&transfer.files, choice)?;
    if chosen.is_empty() {
        receipt["state"] = json!("needs_selection");
        return Ok(PreparedDownload::report(receipt));
    }
    let links =
        remaining::selected_links(transport, &transfer, &chosen, easy_source.as_deref()).await?;
    let files = chosen
        .iter()
        .zip(&links)
        .map(|(file, link)| download_file(file, link))
        .collect::<ProviderResult<Vec<_>>>()?;
    Ok(PreparedDownload { receipt, files })
}

fn submission_receipt(
    service: Service,
    id: &str,
    state: &Value,
    ready: bool,
    files: &[Value],
) -> Value {
    let mut receipt = public_receipt(service, id, state, ready, files, false);
    receipt
        .as_object_mut()
        .expect("transfer receipt")
        .remove("cloud_download_started");
    receipt
}

fn download_file(file: &Value, link: &Value) -> ProviderResult<DownloadFile> {
    let path = file["path"]
        .as_str()
        .ok_or("Provider returned invalid file path")?;
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .ok_or("Provider returned invalid file path")?;
    Ok(DownloadFile {
        name: name.to_owned(),
        url: https_link(link)?.to_owned(),
        size_bytes: file["size_bytes"].as_u64(),
    })
}

fn choose_media<'a>(
    files: impl IntoIterator<Item = &'a Value>,
    selection: Selection<'_>,
) -> ProviderResult<Vec<&'a Value>> {
    let kind = |file: &Value| crate::torrent::media_kind(file["path"].as_str().unwrap_or_default());
    let mut media = files
        .into_iter()
        .filter(|file| matches!(kind(file), "video" | "audio") || (selection.paths.is_some()
            && matches!(file["path"].as_str().and_then(crate::books::Format::from_path),
                Some(crate::books::Format::Epub | crate::books::Format::Pdf))))
        .collect::<Vec<_>>();
    if let Some(paths) = selection.paths {
        let mut selected_paths = std::collections::HashSet::new();
        return paths
            .iter()
            .map(|value| {
                let error = "A selected file does not uniquely match the provider manifest";
                let path = value.as_str().ok_or(error)?.trim_start_matches('/');
                if !selected_paths.insert(path) {
                    return Err("Choose each provider file only once");
                }
                let mut matches = media.iter().copied().filter(|file| {
                    file["path"]
                        .as_str()
                        .is_some_and(|path_value| path_value.trim_start_matches('/') == path)
                });
                let matched = matches.next().ok_or(error)?;
                if matches.next().is_some() {
                    return Err(error);
                }
                Ok(matched)
            })
            .collect();
    }
    if media.iter().any(|file| kind(file) == "video") {
        media.retain(|file| kind(file) == "video");
    }
    if selection.all_media && media.is_empty() {
        return Err("No media files are present");
    }
    Ok(if selection.all_media || media.len() == 1 {
        media
    } else {
        Vec::new()
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::mock;
    use super::*;

    #[test]
    fn provider_download_accepts_audio_and_extended_video_formats() {
        let files = [json!({"path":"A/Film.MOV"}), json!({"path":"A/Commentary.opus"})];
        let explicit = [json!("A/Commentary.opus")];
        let chosen = choose_media(&files, Selection { paths:Some(&explicit), all_media:false }).unwrap();
        assert_eq!(chosen, [&files[1]]);
        let automatic = Selection { paths:None, all_media:false };
        assert_eq!(choose_media(&files, automatic).unwrap(), [&files[0]]);
        assert_eq!(choose_media(&files[1..], automatic).unwrap(), [&files[1]]);
    }

    #[test]
    fn provider_file_selection_rejects_duplicate_path_spelling() {
        let files = [json!({"path":"A/Film.mkv"})];
        let paths = [json!("A/Film.mkv"), json!("/A/Film.mkv")];
        assert!(choose_media(&files, Selection { paths:Some(&paths), all_media:false }).is_err());
    }

    #[test]
    fn provider_download_uses_only_the_basename_on_windows_style_manifests() {
        let link = json!("https://fixture.invalid/video");
        let file = download_file(&json!({"path":r"Folder\Film.mkv"}), &link).unwrap();
        assert_eq!(file.name, "Film.mkv");
        assert!(download_file(&json!({"path":r"Folder\"}), &link).is_err());
    }

    #[tokio::test]
    async fn torbox_file_links_overlap_and_preserve_the_selection_order() {
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
            task::JoinSet,
            time::{Instant, sleep},
        };

        let files = [
            json!({"id":"29","path":"Season/E02.mkv"}),
            json!({"id":"13","path":"Season/E01.mkv"}),
        ];
        let mut elapsed = Vec::new();
        for concurrent in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let mut responses = JoinSet::new();
                for _ in 0..2 {
                    let (connection, _) = listener.accept().await.unwrap();
                    responses.spawn(async move {
                        let mut stream = BufReader::new(connection);
                        let mut request = String::new();
                        stream.read_line(&mut request).await.unwrap();
                        loop {
                            let mut header = String::new();
                            assert_ne!(stream.read_line(&mut header).await.unwrap(), 0);
                            if header == "\r\n" {
                                break;
                            }
                        }
                        let id = ["29", "13"].into_iter().find(|id| {
                            request.starts_with(&format!("GET /torrents/requestdl?token=fixture-key&torrent_id=22&file_id={id}&redirect=false "))
                        }).expect("only the selected TorBox file IDs are valid");
                        let delay = if id == "29" { 160 } else { 100 };
                        sleep(Duration::from_millis(delay)).await;
                        let json = json!({"success":true,"data":format!("https://fixture.invalid/{id}")}).to_string();
                        stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}", json.len()).as_bytes()).await.unwrap();
                        id
                    });
                }
                let mut order = Vec::new();
                while let Some(result) = responses.join_next().await {
                    order.push(result.unwrap());
                }
                order
            });
            let transport = Transport::new(Service::Torbox, &base, "fixture-key").unwrap();
            let started = Instant::now();
            let links = if concurrent {
                torbox_download_files(&transport, "22", files.iter().collect())
                    .await
                    .unwrap()
            } else {
                let mut links = Vec::new();
                for file in &files {
                    let link = torbox_link(&transport, "22", file["id"].as_str().unwrap())
                        .await
                        .unwrap();
                    links.push(download_file(file, &link).unwrap());
                }
                links
            };
            elapsed.push(started.elapsed().as_millis());
            let order = server.await.unwrap();
            assert_eq!(
                order,
                if concurrent {
                    ["13", "29"]
                } else {
                    ["29", "13"]
                }
            );
            assert_eq!(
                (links[0].name.as_str(), links[0].url.as_str()),
                ("E02.mkv", "https://fixture.invalid/29")
            );
            assert_eq!(
                (links[1].name.as_str(), links[1].url.as_str()),
                ("E01.mkv", "https://fixture.invalid/13")
            );
        }
        println!(
            "torbox_selected_links_sequential_ms={} concurrent_ms={}",
            elapsed[0], elapsed[1]
        );
    }

    #[tokio::test]
    async fn torbox_adds_once_and_gets_only_the_selected_file_link() {
        let (base, server) = mock(vec![
            (200,json!({"success":true,"data":{"torrent_id":22}})),
            (200,json!({"success":true,"data":[{"id":22,"download_state":"cached","download_finished":true,
                "files":[{"id":1,"name":"Season/E01.mkv","size":1020},{"id":2,"name":"Season/E02.mkv","size":2330}]}]})),
            (200,json!({"success":true,"data":"https://fixture.invalid/secret-signed-url"})),
        ]).await;
        let transport = Transport::new(Service::Torbox, &base, "fixture-key").unwrap();
        let paths = [json!("/Season/E02.mkv")];
        let result = prepare_with(
            &transport,
            Source::Magnet("magnet:?xt=urn:btih:fixture"),
            Selection {
                paths: Some(&paths),
                all_media: false,
            },
            None,
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(result.receipt["transfer_id"], "22");
        assert_eq!(result.receipt["state"], "provider_ready");
        assert!(!result.receipt.to_string().contains("secret-signed-url"));
        assert_eq!(result.files.len(), 1);
        assert_eq!(result.files[0].name, "E02.mkv");
        assert_eq!(
            result.files[0].url,
            "https://fixture.invalid/secret-signed-url"
        );
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("POST /torrents/createtorrent "));
        assert!(requests[0].contains("name=\"magnet\""));
        assert!(requests[0].contains("name=\"allow_zip\""));
        assert!(requests[1].starts_with("GET /torrents/mylist?id=22&bypass_cache=true "));
        assert!(requests[2].starts_with(
            "GET /torrents/requestdl?token=fixture-key&torrent_id=22&file_id=2&redirect=false "
        ));
    }

    #[tokio::test]
    async fn debrid_link_resumes_exact_transfer_without_a_new_add_or_link_request() {
        let (base, server) = mock(vec![(200,json!({"success":true,"value":[{"id":"owned","downloadPercent":100,
            "files":[{"id":10,"name":"A/E01.mkv","size":10,"downloadPercent":100,"downloadUrl":"https://fixture.invalid/one"},
                     {"id":20,"name":"A/E02.mkv","size":20,"downloadPercent":100,"downloadUrl":"https://fixture.invalid/two"}]}]}))]).await;
        let transport = Transport::new(Service::DebridLink, &base, "fixture-key").unwrap();
        let paths = [json!("A/E02.mkv")];
        let result = prepare_with(
            &transport,
            Source::Existing("owned"),
            Selection {
                paths: Some(&paths),
                all_media: false,
            },
            None,
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(result.receipt["transfer_id"], "owned");
        assert_eq!(result.files.len(), 1);
        assert_eq!(result.files[0].url, "https://fixture.invalid/two");
        assert!(!result.receipt.to_string().contains("fixture.invalid"));
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("GET /seedbox/list?ids=owned "));
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn retains_transfer_identity_after_acknowledged_add_if_read_fails() {
        let (base, server) = mock(vec![
            (200, json!({"success":true,"value":{"id":"owned"}})),
            (502, json!({"error":"fixture-private-message"})),
        ])
        .await;
        let transport = Transport::new(Service::DebridLink, &base, "fixture-key").unwrap();
        let result = prepare_with(
            &transport,
            Source::Magnet("magnet:?xt=urn:btih:fixture"),
            Selection {
                paths: None,
                all_media: true,
            },
            None,
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(result.receipt["transfer_id"], "owned");
        assert_eq!(result.receipt["state"], "failed");
        assert_eq!(result.receipt["error"]["code"], "provider_operation_failed");
        assert!(result.files.is_empty());
        assert!(
            !result
                .receipt
                .to_string()
                .contains("fixture-private-message")
        );
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("POST /seedbox/add "));
        assert!(requests[1].starts_with("GET /seedbox/list?ids=owned "));
    }

    #[tokio::test]
    async fn real_debrid_selects_one_exact_file_and_waits_for_provider() {
        let (base, server) = mock(vec![
            (201, json!({"id":"chosen"})),
            (
                200,
                json!({"id":"chosen","status":"waiting_files_selection","files":[
                    {"id":11,"path":"/E01.mkv","bytes":201,"selected":0},
                    {"id":22,"path":"/E02.mkv","bytes":368,"selected":0}
                ]}),
            ),
            (204, json!({})),
        ])
        .await;
        let choice = [json!("E02.mkv")];
        let transport = Transport::new(Service::RealDebrid, &base, "fixture-key").unwrap();
        let result = prepare_with(
            &transport,
            Source::Magnet("magnet:?xt=urn:btih:fixture"),
            Selection {
                paths: Some(&choice),
                all_media: false,
            },
            None,
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(result.receipt["state"], "waiting_provider");
        assert_eq!(result.receipt["transfer_id"], "chosen");
        assert_eq!(result.receipt["files"][1]["id"], 22);
        assert!(result.files.is_empty());
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("POST /torrents/addMagnet "));
        assert!(requests[1].starts_with("GET /torrents/info/chosen "));
        assert!(requests[2].starts_with("POST /torrents/selectFiles/chosen "));
        assert!(requests[2].ends_with("files=22"));
    }

    #[tokio::test]
    async fn three_cloud_add_contracts_keep_pending_transfer_without_launching() {
        let examples = [
            (
                Service::AllDebrid,
                "/v4/magnet/upload",
                json!({"status":"success","data":{"magnets":[{"id":7}]}}),
                json!({"status":"success","data":{"magnets":{"id":7,"statusCode":1,"status":"Downloading"}}}),
                "7",
            ),
            (
                Service::Premiumize,
                "/transfer/create",
                json!({"status":"success","id":"chosen"}),
                json!({"status":"success","transfers":[{"id":"chosen","status":"downloading"}]}),
                "chosen",
            ),
            (
                Service::Offcloud,
                "/cloud?key=fixture-key",
                json!({"requestId":"chosen"}),
                json!({"status":{"status":"downloading"}}),
                "chosen",
            ),
        ];
        for (service, path, add, status, id) in examples {
            let (base, server) = mock(vec![(200, add), (200, status)]).await;
            let transport = Transport::new(service, &base, "fixture-key").unwrap();
            let result = prepare_with(
                &transport,
                Source::Magnet("magnet:?xt=urn:btih:fixture"),
                Selection {
                    paths: None,
                    all_media: true,
                },
                None,
                &CancellationToken::new(),
            )
            .await;
            assert_eq!(
                result.receipt["state"],
                "waiting_provider",
                "{}",
                service.name()
            );
            assert_eq!(result.receipt["transfer_id"], id);
            assert!(result.files.is_empty());
            let requests = server.await.unwrap();
            assert!(requests[0].starts_with(&format!("POST {path} ")));
            assert!(requests[0].contains("magnet"));
            assert_eq!(requests.len(), 2);
        }
    }

    #[tokio::test]
    async fn easy_debrid_registers_identity_and_generates_one_batch_of_selected_links() {
        let (base, server) = mock(vec![
            (200,json!({"result":[{"cached":true,"files":[
                {"name":"E01.mkv","folder":"Season","size":10},
                {"name":"E02.mkv","folder":"Season","size":20}
            ]}]})),
            (200,json!({"files":[
                {"filename":"E01.mkv","directory":["Season"],"size":10,"url":"https://cdn.invalid/one"},
                {"filename":"E02.mkv","directory":["Season"],"size":20,"url":"https://cdn.invalid/two"}
            ]})),
        ]).await;
        let profile = tempfile::tempdir().unwrap();
        let magnet = format!("magnet:?xt=urn:btih:{}", "a".repeat(40));
        let paths = [json!("Season/E02.mkv"), json!("Season/E01.mkv")];
        let transport = Transport::new(Service::EasyDebrid, &base, "fixture-key").unwrap();
        let result = prepare_with(
            &transport,
            Source::Magnet(&magnet),
            Selection {
                paths: Some(&paths),
                all_media: false,
            },
            Some(profile.path()),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(result.receipt["state"], "provider_ready");
        let id = result.receipt["transfer_id"].as_str().unwrap();
        assert_eq!(
            remaining::owned_easy_source_in(profile.path(), id)
                .await
                .unwrap(),
            magnet
        );
        assert_eq!(
            result
                .files
                .iter()
                .map(|file| file.name.as_str())
                .collect::<Vec<_>>(),
            ["E02.mkv", "E01.mkv"]
        );
        assert!(!result.receipt.to_string().contains("https://cdn.invalid"));
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("POST /link/lookupdetails "));
        assert!(requests[1].starts_with("POST /link/generate "));
        assert_eq!(requests.len(), 2);
    }

    #[test]
    fn choices_reject_ambiguous_or_nonmedia_paths_and_keep_order() {
        let manifest = [
            json!({"path":"A/E01.mkv"}),
            json!({"path":"A/E02.mkv"}),
            json!({"path":"A/Arabic.ass"}),
        ];
        let paths = [json!("A/E02.mkv"), json!("/A/E01.mkv")];
        let chosen = choose_media(
            &manifest,
            Selection {
                paths: Some(&paths),
                all_media: false,
            },
        )
        .unwrap();
        assert_eq!(chosen, [&manifest[1], &manifest[0]]);
        assert!(
            choose_media(
                &manifest,
                Selection {
                    paths: Some(&[json!("A/Arabic.ass")]),
                    all_media: false
                }
            )
            .is_err()
        );
        let ambiguous = [manifest[0].clone(), json!({"path":"/A/E01.mkv"})];
        assert!(
            choose_media(
                &ambiguous,
                Selection {
                    paths: Some(&[json!("A/E01.mkv")]),
                    all_media: false
                }
            )
            .is_err()
        );
        assert!(
            choose_media(
                &manifest,
                Selection {
                    paths: None,
                    all_media: false
                }
            )
            .unwrap()
            .is_empty()
        );
    }
}
