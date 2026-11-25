//! Mutating cloud preparation is separate from the read-only catalog and inspection paths.
//! A returned transfer ID is retained even when later preparation fails.
use super::{
    DebridLinkStatus, ProviderResult, Service, Transfer, Transport, debrid_link_file,
    debrid_link_status, https_link, id_text, public_receipt, read_key, torbox_link, torbox_status,
    transfer_id,
};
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
}

impl PreparedDownload {
    fn report(receipt: Value) -> Self {
        Self {
            receipt,
            files: Vec::new(),
        }
    }
}

pub(in crate::execution) fn supports(service: &str) -> bool {
    matches!(service, "torbox" | "debridlink")
}

pub(in crate::execution) async fn prepare(
    provider: &str,
    source: Source<'_>,
    selection: Selection<'_>,
    profile: Option<&Path>,
    cancel: &CancellationToken,
) -> PreparedDownload {
    let Some(service) = Service::from_name(provider).filter(|_| supports(provider)) else {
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
            return PreparedDownload::report(super::provider_error("ProviderError", message));
        }
    };
    match Transport::new(service, service.base(), &key) {
        Ok(transport) => prepare_with(&transport, source, selection, cancel).await,
        Err(message) => PreparedDownload::report(super::provider_error("ProviderError", message)),
    }
}

async fn prepare_with(
    transport: &Transport<'_>,
    source: Source<'_>,
    selection: Selection<'_>,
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
                result = tokio::time::timeout_at(deadline, add(transport, magnet)) => result,
                _ = cancel.cancelled() => return PreparedDownload::report(json!({
                    "state":"cancelled","service":service.name(),"side_effects_unknown":true
                })),
            };
            match result {
                Ok(Ok(id)) => id,
                Ok(Err(message)) => {
                    return PreparedDownload::report(json!({
                        "state":"failed","service":service.name(),"side_effects_unknown":true,
                        "error":{"code":"ProviderError","message":message}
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
        result = tokio::time::timeout_at(deadline, prepare_owned(transport, &transfer, selection)) => match result {
            Ok(Ok(result)) => result,
            Ok(Err(message)) => PreparedDownload::report(json!({"state":"failed","service":service.name(),
                "transfer_id":transfer,"error":{"code":"provider_operation_failed","message":message}})),
            Err(_) => PreparedDownload::report(json!({"state":"executor_timeout","service":service.name(),
                "transfer_id":transfer,"side_effects_unknown":false})),
        },
        _ = cancel.cancelled() => PreparedDownload::report(json!({"state":"cancelled","service":service.name(),
            "transfer_id":transfer,"side_effects_unknown":false})),
    }
}

async fn add(transport: &Transport<'_>, magnet: &str) -> ProviderResult<String> {
    let request = match transport.service {
        Service::Torbox => transport
            .build(Method::POST, "/torrents/createtorrent")
            .multipart(
                Form::new()
                    .text("magnet", magnet.to_owned())
                    .text("allow_zip", "false"),
            ),
        Service::DebridLink => transport.json_post("/seedbox/add", json!({"url":magnet})),
        _ => unreachable!("validated submission service"),
    };
    let response = transport.request(request).await?;
    let key = if transport.service == Service::Torbox {
        "torrent_id"
    } else {
        "id"
    };
    id_text(&response[key])
        .filter(|id| transfer_id(id))
        .ok_or("Provider returned no transfer identity")
}

async fn prepare_owned(
    transport: &Transport<'_>,
    id: &str,
    choice: Selection<'_>,
) -> ProviderResult<PreparedDownload> {
    let service = transport.service;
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
    let mut receipt = public_receipt(service, id, &state, ready, &files, false);
    receipt
        .as_object_mut()
        .expect("transfer receipt")
        .remove("cloud_download_started");
    if !ready {
        return Ok(PreparedDownload::report(receipt));
    }
    let chosen = choose_media(&files, choice)?;
    if chosen.is_empty() {
        receipt["state"] = json!("needs_selection");
        return Ok(PreparedDownload::report(receipt));
    }
    let mut links = Vec::with_capacity(chosen.len());
    for file in chosen {
        let file_id = file["id"]
            .as_str()
            .ok_or("Provider returned invalid file identity")?;
        let response;
        let link = if service == Service::Torbox {
            response = torbox_link(transport, id, file_id).await?;
            &response
        } else {
            debrid_link_file(raw, file_id)?
        };
        let path = file["path"]
            .as_str()
            .ok_or("Provider returned invalid file path")?;
        let name = path
            .rsplit('/')
            .next()
            .ok_or("Provider returned invalid file path")?;
        links.push(DownloadFile {
            name: name.to_owned(),
            url: https_link(link)?.to_owned(),
        });
    }
    Ok(PreparedDownload {
        receipt,
        files: links,
    })
}

fn choose_media<'a>(
    files: &'a [Value],
    selection: Selection<'_>,
) -> ProviderResult<Vec<&'a Value>> {
    const EXTENSIONS: [&str; 6] = [".mkv", ".mp4", ".avi", ".ts", ".m2ts", ".webm"];
    let media = files
        .iter()
        .filter(|file| {
            let path = file["path"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase();
            EXTENSIONS.iter().any(|suffix| path.ends_with(suffix))
        })
        .collect::<Vec<_>>();
    if let Some(paths) = selection.paths {
        return paths
            .iter()
            .map(|value| {
                let error = "A selected file does not uniquely match the provider manifest";
                let path = value.as_str().ok_or(error)?.trim_start_matches('/');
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
