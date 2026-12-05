//! Read existing provider transfers. Credentials and signed links stay private.
mod remaining;
#[cfg(windows)]
pub(super) mod submission;

use super::status;
use crate::torrent::{
    coverage::{EpisodeFileFilter, EpisodeFileMatch},
    media_kind,
};
use reqwest::{
    Client, RequestBuilder, Url,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue},
};
use serde_json::{Map, Value, json};
use std::{collections::HashSet, path::Path, sync::OnceLock, time::Duration};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Service {
    Torbox,
    RealDebrid,
    DebridLink,
    AllDebrid,
    Premiumize,
    Offcloud,
    EasyDebrid,
}

impl Service {
    fn parse(value: &Value) -> Option<Self> {
        Self::from_name(value["service"].as_str()?)
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "torbox" => Some(Self::Torbox),
            "realdebrid" => Some(Self::RealDebrid),
            "debridlink" => Some(Self::DebridLink),
            "alldebrid" => Some(Self::AllDebrid),
            "premiumize" => Some(Self::Premiumize),
            "offcloud" => Some(Self::Offcloud),
            "easydebrid" => Some(Self::EasyDebrid),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Torbox => "torbox",
            Self::RealDebrid => "realdebrid",
            Self::DebridLink => "debridlink",
            Self::AllDebrid => "alldebrid",
            Self::Premiumize => "premiumize",
            Self::Offcloud => "offcloud",
            Self::EasyDebrid => "easydebrid",
        }
    }

    fn base(self) -> &'static str {
        match self {
            Self::Torbox => "https://api.torbox.app/v1/api",
            Self::RealDebrid => "https://api.real-debrid.com/rest/1.0",
            Self::DebridLink => "https://debrid-link.com/api/v2",
            Self::AllDebrid => "https://api.alldebrid.com",
            Self::Premiumize => "https://www.premiumize.me/api",
            Self::Offcloud => "https://offcloud.com/api",
            Self::EasyDebrid => "https://easydebrid.com/api/v1",
        }
    }
}

const MAX_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SEARCH_MANIFESTS: usize = 8;
const MAX_SEARCH_FILES: usize = 8;
const SEARCH_LIBRARY_TIMEOUT: Duration = Duration::from_secs(3);
const INVALID: &str = "Supply a supported service and an existing transfer identity";
type ProviderResult<T> = Result<T, &'static str>;

pub(super) async fn catalog(mut args: Value, cancel: CancellationToken) -> Value {
    let filter = args.as_object_mut().and_then(|fields| fields.remove("episode_filter"));
    let filter: Option<EpisodeFileFilter> = match filter.map(serde_json::from_value).transpose() {
        Ok(filter) => filter,
        Err(_) => return json!({"schema_version":1,"operation":"provider_files","state":"failed",
            "error":{"code":"ValueError","message":"episode_filter expects episode or equal episodes.start/end, with optional season"}}),
    };
    let mut result = process(args, false, cancel, None).await;
    if let Some(filter) = filter {
        filter_episodes(&mut result, filter);
    }
    result
}

fn filter_episodes(result: &mut Value, filter: EpisodeFileFilter) {
    let Some(files) = result.get_mut("files").and_then(Value::as_array_mut) else {
        return;
    };
    let total = files.len();
    let mut uncertain_videos = 0;
    files.retain(|file| {
        let Some(path) = file["path"].as_str() else { return false; };
        let kind = media_kind(path);
        if !matches!(kind, "video" | "subtitle") {
            return false;
        }
        match filter.classify(path) {
            EpisodeFileMatch::Exact | EpisodeFileMatch::Range => true,
            EpisodeFileMatch::Uncertain => {
                uncertain_videos += usize::from(kind == "video");
                false
            }
            EpisodeFileMatch::Other => false,
        }
    });
    result["episode_filter"] = json!({"episode":filter.episode,"season":filter.season,
        "evidence":"filename","manifest_file_count":total,"matching_files":files.len(),
        "uncertain_videos":uncertain_videos});
}

fn search_candidate_hash(row: &Value) -> Option<String> {
    if row["eligibility"] == "excluded" {
        return None;
    }
    crate::torbox_cache::reference_hash(&row["reference"])
}

pub(crate) fn has_owned_episode_candidates(report: &Value) -> bool {
    report["results"].as_array().is_some_and(|rows| {
        rows.iter().any(|row| search_candidate_hash(row).is_some())
    })
}

pub(crate) async fn read_owned_episode_snapshot(
    cancel: CancellationToken,
) -> Result<Vec<Value>, &'static str> {
    let lookup = async {
        let key = read_key(Service::Torbox, None).await?;
        let transport = Transport::new(Service::Torbox, Service::Torbox.base(), &key)?;
        torbox_library(&transport).await
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("cancelled"),
        result = tokio::time::timeout(SEARCH_LIBRARY_TIMEOUT, lookup) => match result {
            Ok(result) => result.map_err(provider_error_code),
            Err(_) => Err("executor_timeout"),
        },
    }
}

pub(crate) fn attach_owned_episode_files(
    report: &mut Value,
    filter: EpisodeFileFilter,
    library: Result<Vec<Value>, &'static str>,
) {
    let Some(rows) = report["results"].as_array_mut() else {
        return;
    };
    let candidates: Vec<_> = rows.iter_mut()
        .filter_map(|row| search_candidate_hash(row).map(|hash| (row, hash)))
        .take(MAX_SEARCH_MANIFESTS)
        .collect();
    if candidates.is_empty() {
        return;
    }
    let library = match library {
        Ok(library) => library,
        Err(code) => {
            report["owned_episode_files"] = json!({"state":"unavailable","reason":code});
            return;
        }
    };
    let checked = candidates.len();
    for (row, hash) in candidates {
        row["owned_episode_files"] = search_episode_files(&library, &hash, filter);
    }
    report["owned_episode_files"] = json!({"state":"checked","candidates_checked":checked});
}

fn search_episode_files(library: &[Value], hash: &str, filter: EpisodeFileFilter) -> Value {
    let mut matches = library.iter().filter(|row| {
        row["hash"].as_str().is_some_and(|value| value.eq_ignore_ascii_case(hash))
    });
    let Some(row) = matches.next() else {
        return json!({"state":"not_observed"});
    };
    let fallback = || json!({"state":"use_provider_files"});
    if matches.next().is_some() {
        return fallback();
    }
    let Some(id) = id_text(&row["id"]).filter(|id| transfer_id(id)) else {
        return fallback();
    };
    if library.iter().filter(|row| id_text(&row["id"]).as_deref() == Some(&id)).take(2).count() != 1 {
        return fallback();
    }
    let Some(status) = ready_torbox_manifest(&id, row) else {
        return fallback();
    };
    let mut evidence = json!({"files":status.files});
    filter_episodes(&mut evidence, filter);
    if evidence["files"].as_array().is_some_and(|files| files.len() > MAX_SEARCH_FILES) {
        return fallback();
    }
    evidence["state"] = json!("provider_ready");
    evidence["reference"] = json!({"kind":"provider_transfer","service":"torbox","id":id});
    evidence
}

pub(crate) fn validate_resolution(args: &Value) -> ProviderResult<()> {
    Request::parse(args, true).map(|_| ())
}

pub(crate) fn file_selector_schema() -> Value {
    json!({"type":"object","properties":{
        "service":{"type":"string","enum":["realdebrid","alldebrid","offcloud","torbox","premiumize","debridlink","easydebrid"]},
        "transfer_id":{"type":"string","pattern":"^[A-Za-z0-9_-]{1,128}$"},
        "file_id":{"type":"string","minLength":1,"maxLength":4096}},
        "required":["service","transfer_id","file_id"],"additionalProperties":false})
}

pub(super) async fn resolve(args: Value, cancel: CancellationToken, profile: Option<&Path>) -> Value {
    process(args, true, cancel, profile).await
}

pub(super) async fn refresh(directory: &Path, service: &str, transfer_id: &str) -> Value {
    let args = json!({"service":service,"transfer_id":transfer_id});
    let mut request = match Request::parse(&args, false) {
        Ok(request) => request,
        Err(message) => return provider_error("ValueError", message),
    };
    request.refresh = true;
    let result =
        tokio::time::timeout(Duration::from_secs(45), query(&request, Some(directory))).await;
    match result {
        Ok(Ok(mut value)) => {
            if let Some(receipt) = value.as_object_mut() {
                // Status historically returned a transfer state, without
                // the read-only catalog flags from provider_files.
                receipt.remove("links_generated");
                receipt.remove("cloud_download_started");
            }
            value
        }
        Ok(Err(message)) => provider_error(provider_error_code(message), message),
        Err(_) => provider_error("executor_timeout", "Provider status refresh timed out"),
    }
}

fn provider_error(code: &str, message: &str) -> Value {
    json!({"state":"failed","error":{"code":code,"message":message}})
}

fn provider_error_code(message: &str) -> &'static str {
    if matches!(message, RD_REJECTED | RD_FAILED) {
        "ExecutionError"
    } else {
        "ProviderError"
    }
}

async fn query(request: &Request<'_>, directory: Option<&Path>) -> ProviderResult<Value> {
    let key = read_key(request.service, directory).await?;
    let transport = Transport::new(request.service, request.service.base(), &key)?;
    request.run(&transport).await
}

async fn process(args: Value, resolve: bool, cancel: CancellationToken, profile: Option<&Path>) -> Value {
    let render = |value: Result<Value, (&str, &str)>| {
        let mut value = match value {
            Ok(value) => value,
            Err((code, message)) => {
                json!({"state":"failed","error":{"code":code,"message":message}})
            }
        };
        if !resolve {
            value["schema_version"] = json!(1);
            value["operation"] = json!("provider_files");
        }
        value
    };
    let request = match Request::parse(&args, resolve) {
        Ok(request) => request,
        Err(message) => return render(Err(("ValueError", message))),
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => json!({"schema_version":1,"state":"cancelled"}),
        result = tokio::time::timeout(Duration::from_secs(45),query(&request,profile)) => match result {
            Ok(Ok(value)) => render(Ok(value)),
            Ok(Err(message)) => render(Err((provider_error_code(message),message))),
            Err(_) => json!({"schema_version":1,"state":"executor_timeout","side_effects_unknown":false}),
        },
    }
}

struct Transport<'a> {
    service: Service,
    base: &'a str,
    key: &'a str,
    authorization: HeaderValue,
    client: &'static Client,
}

impl<'a> Transport<'a> {
    fn new(service: Service, base: &'a str, key: &'a str) -> ProviderResult<Self> {
        static CLIENT: OnceLock<ProviderResult<Client>> = OnceLock::new();
        let client = CLIENT
            .get_or_init(|| {
                Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(Duration::from_secs(5))
                    .timeout(Duration::from_secs(20))
                    .user_agent("torrentx/0.8.7")
                    .build()
                    .map_err(|_| "Provider network or JSON response failed")
            })
            .as_ref()
            .map_err(|&error| error)?;
        let mut authorization = HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|_| "Provider API key is not configured")?;
        authorization.set_sensitive(true);
        Ok(Self {
            service,
            base,
            key,
            authorization,
            client,
        })
    }

    fn get(&self, endpoint: &str) -> RequestBuilder {
        self.build(reqwest::Method::GET, endpoint)
    }

    fn build(&self, method: reqwest::Method, endpoint: &str) -> RequestBuilder {
        let builder = self
            .client
            .request(method, format!("{}{endpoint}", self.base));
        if self.service == Service::Offcloud {
            builder.query(&[("key", self.key)])
        } else {
            builder.header(AUTHORIZATION, self.authorization.clone())
        }
    }

    fn json_post(&self, endpoint: &str, body: Value) -> RequestBuilder {
        self.build(reqwest::Method::POST, endpoint)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
    }

    async fn request(&self, request: RequestBuilder) -> ProviderResult<Value> {
        self.send(request, false).await
    }

    async fn send(&self, request: RequestBuilder, allow_empty: bool) -> ProviderResult<Value> {
        let network_error = if self.service == Service::RealDebrid {
            RD_REJECTED
        } else {
            "Provider network or JSON response failed"
        };
        let mut response = request.send().await.map_err(|_| network_error)?;
        if !response.status().is_success() {
            return Err(if self.service == Service::RealDebrid {
                RD_REJECTED
            } else if response.status().as_u16() == 429 {
                "Provider rate limited the request"
            } else {
                "Provider HTTP request failed"
            });
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| network_error)? {
            if body.len().saturating_add(chunk.len()) as u64 > MAX_BYTES {
                return Err("Provider response exceeded size limit");
            }
            body.extend_from_slice(&chunk);
        }
        if allow_empty && body.is_empty() {
            return Ok(json!({}));
        }
        let value: Value = serde_json::from_slice(&body).map_err(|_| network_error)?;
        if self.service == Service::RealDebrid {
            if !value.is_object() || truthy(&value["error"]) {
                return Err(RD_REJECTED);
            }
            return Ok(value);
        }
        if truthy(&value["error"]) || truthy(&value["not_available"]) {
            return Err("Provider rejected the request");
        }
        match self.service {
            Service::Torbox | Service::DebridLink if value["success"] != true => {
                Err("Provider rejected the request")
            }
            Service::Torbox => Ok(value.get("data").cloned().unwrap_or(Value::Null)),
            Service::DebridLink => Ok(value.get("value").cloned().unwrap_or(Value::Null)),
            Service::AllDebrid | Service::Premiumize if value["status"] != "success" => {
                Err("Provider rejected the request")
            }
            Service::AllDebrid => Ok(value.get("data").cloned().unwrap_or(json!({}))),
            _ => Ok(value),
        }
    }
}

const RD_REJECTED: &str =
    "The provider rejected the request; check its credentials and availability";
const RD_FAILED: &str = "The cloud transfer failed";

async fn read_key(service: Service, directory: Option<&Path>) -> ProviderResult<String> {
    let invalid = if service == Service::RealDebrid {
        RD_REJECTED
    } else {
        "Provider API key is not configured"
    };
    let config = directory
        .map(Path::to_path_buf)
        .or_else(status::config_directory)
        .ok_or(invalid)?;
    let value = match read_config(config.join("debrid.json")).await {
        Ok(value) => value,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound && service == Service::RealDebrid =>
        {
            read_config(config.join("realdebrid.json"))
                .await
                .map_err(|_| invalid)?
        }
        Err(_) => return Err(invalid),
    };
    let key = &value["services"][service.name()]["api_key"];
    let key = if service == Service::RealDebrid && !truthy(key) {
        &value["api_key"]
    } else {
        key
    };
    key.as_str()
        .filter(|key| !key.trim().is_empty() && !key.contains(['\r', '\n']))
        .map(str::to_owned)
        .ok_or(invalid)
}

async fn read_config(path: std::path::PathBuf) -> std::io::Result<Value> {
    let file = tokio::fs::File::open(path).await?;
    let mut body = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut body).await?;
    if body.len() as u64 > MAX_BYTES {
        return Err(std::io::Error::other(
            "Local provider configuration exceeds its limit",
        ));
    }
    let body = body.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&body);
    serde_json::from_slice(body).map_err(std::io::Error::other)
}

struct Request<'a> {
    service: Service,
    transfer_id: Option<&'a str>,
    info_hash_v1: Option<&'a str>,
    file_id: Option<&'a str>,
    refresh: bool,
}

impl<'a> Request<'a> {
    fn parse(args: &'a Value, resolve: bool) -> ProviderResult<Self> {
        let service = Service::parse(args).ok_or(INVALID)?;
        let args = args.as_object().ok_or(INVALID)?;
        if args.keys().any(|key| {
            !matches!(key.as_str(), "service" | "transfer_id")
                && key != if resolve { "file_id" } else { "info_hash_v1" }
        }) {
            return Err(INVALID);
        }
        let transfer = specified(args, "transfer_id");
        let hash = specified(args, "info_hash_v1");
        if transfer.is_some() == hash.is_some() {
            return Err("Supply exactly one transfer_id or info_hash_v1");
        }
        let transfer_id = transfer
            .map(|value| {
                value
                    .as_str()
                    .filter(|id| transfer_id(id))
                    .ok_or("Invalid existing transfer ID")
            })
            .transpose()?;
        let info_hash_v1 = hash
            .map(|value| {
                value
                    .as_str()
                    .filter(|hash| {
                        hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
                    .ok_or("info_hash_v1 must be a hexadecimal v1 torrent identity")
            })
            .transpose()?;
        if info_hash_v1.is_some() && service != Service::Torbox {
            return Err(
                "Hash lookup currently supports the existing TorBox library; other providers require transfer_id",
            );
        }
        let file_id = if resolve {
            Some(
                args.get("file_id")
                    .and_then(Value::as_str)
                    .filter(|id| {
                        !id.is_empty() && id.chars().count() <= 4096 && !id.chars().any(|c| c < ' ')
                    })
                    .ok_or("Select the exact file_id returned by provider_files")?,
            )
        } else {
            None
        };
        Ok(Self {
            service,
            transfer_id,
            info_hash_v1,
            file_id,
            refresh: false,
        })
    }

    async fn run(&self, transport: &Transport<'_>) -> ProviderResult<Value> {
        match self.service {
            Service::Torbox => self.torbox(transport).await,
            Service::RealDebrid => {
                self.real_debrid(transport, self.transfer_id.expect("validated transfer"))
                    .await
            }
            Service::DebridLink => {
                self.debrid_link(transport, self.transfer_id.expect("validated transfer"))
                    .await
            }
            service => {
                debug_assert!(matches!(
                    service,
                    Service::AllDebrid
                        | Service::Premiumize
                        | Service::Offcloud
                        | Service::EasyDebrid
                ));
                remaining::read(
                    self,
                    transport,
                    self.transfer_id.expect("validated transfer"),
                )
                .await
            }
        }
    }

    async fn torbox(&self, transport: &Transport<'_>) -> ProviderResult<Value> {
        let id = if let Some(id) = self.transfer_id {
            id.to_owned()
        } else {
            let hash = self.info_hash_v1.expect("validated torrent hash");
            let library = torbox_library(transport).await?;
            let matches = library
                .iter()
                .filter(|item| {
                    item["hash"]
                        .as_str()
                        .is_some_and(|value| value.eq_ignore_ascii_case(hash))
                })
                .collect::<Vec<_>>();
            if matches.len() != 1 {
                let transfers = matches
                    .iter()
                    .map(|item| {
                        let id =
                            id_text(&item["id"]).ok_or("Invalid provider transfer identity")?;
                        Ok(json!({"transfer_id":id,"name":item["name"]}))
                    })
                    .collect::<ProviderResult<Vec<_>>>()?;
                return Ok(
                    json!({"service":"torbox","state":if matches.is_empty() {"not_in_library"} else {"needs_transfer_selection"},
                   "info_hash_v1":hash.to_ascii_lowercase(),"transfers":transfers,"files":[],
                   "cloud_download_started":false,"links_generated":false}),
                );
            }
            let row = matches[0];
            let id = id_text(&row["id"])
                .filter(|id| transfer_id(id))
                .ok_or("Invalid provider transfer identity")?;
            // A fresh account row can already contain the complete manifest.
            // Sparse, pending and malformed rows still use the detail lookup.
            if let Some(status) = ready_torbox_manifest(&id, row) {
                return Ok(status.public_catalog(&id));
            }
            id
        };
        let data = torbox_status(transport, &id).await?;
        let status = Transfer::decode_for_file(&id, &data, self.file_id)?;
        if let Some(expected) = self.info_hash_v1
            && !status.hash.as_str().is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
        {
            return Err("Provider transfer torrent identity changed");
        }
        let Some(file_id) = self.file_id else {
            return Ok(status.public_catalog(&id));
        };
        if !status.ready {
            return Ok(status.public(&id));
        }
        let file = status
            .files
            .iter()
            .find(|file| file["id"] == file_id)
            .ok_or("Selected provider file was not uniquely found")?;
        let link = torbox_link(transport, &id, file_id).await?;
        resolved_with_identity(self.service, &id, file, &link, status.hash)
    }

    async fn real_debrid(&self, transport: &Transport<'_>, id: &str) -> ProviderResult<Value> {
        let info = real_debrid_status(transport, id).await?;
        let RealDebridStatus {
            state,
            ready,
            raw,
            mut files,
        } = RealDebridStatus::decode(&info, id)?;
        if self.refresh {
            // Real-Debrid's status contract exposes the original JSON ID type.
            for (file, raw) in files.iter_mut().zip(raw) {
                file["id"] = raw["id"].clone();
            }
        }
        let public = || {
            public_receipt(
                self.service,
                id,
                state,
                ready,
                &files,
                self.file_id.is_none(),
            )
        };
        let Some(file_id) = self.file_id.filter(|_| ready) else {
            return Ok(public());
        };
        let file = exact_file(&files, file_id)?;
        let selected = files
            .iter()
            .filter(|file| file["selected"] == true)
            .collect::<Vec<_>>();
        let link = real_debrid_link(transport, &info, &selected, file_id).await?;
        resolved_with_identity(self.service, id, file, &link, &info["hash"])
    }

    async fn debrid_link(&self, transport: &Transport<'_>, id: &str) -> ProviderResult<Value> {
        let data = debrid_link_status(transport, id).await?;
        let transfer = DebridLinkStatus::decode(&data, id)?;
        let DebridLinkStatus {
            state,
            ready,
            raw,
            files,
        } = transfer;
        let Some(file_id) = self.file_id.filter(|_| ready) else {
            return Ok(public_receipt(
                self.service,
                id,
                &state,
                ready,
                &files,
                self.file_id.is_none(),
            ));
        };
        let file = exact_file(&files, file_id)?;
        let link = debrid_link_file(raw, file_id)?;
        resolved(self.service, id, file, link)
    }
}

async fn torbox_library(transport: &Transport<'_>) -> ProviderResult<Vec<Value>> {
    match transport.request(
        transport.get("/torrents/mylist").query(&[("bypass_cache", "true")]),
    ).await? {
        Value::Array(rows) => Ok(rows),
        _ => Err("Provider library is unavailable"),
    }
}

fn ready_torbox_manifest<'a>(id: &str, row: &'a Value) -> Option<Transfer<'a>> {
    if row["download_state"].as_str()?.is_empty() {
        return None;
    }
    let status = Transfer::decode(id, row).ok()?;
    (status.ready && !status.files.is_empty()).then_some(status)
}

async fn torbox_status(transport: &Transport<'_>, id: &str) -> ProviderResult<Value> {
    transport
        .request(
            transport
                .get("/torrents/mylist")
                .query(&[("id", id), ("bypass_cache", "true")]),
        )
        .await
}

async fn torbox_link(transport: &Transport<'_>, id: &str, file_id: &str) -> ProviderResult<Value> {
    transport
        .request(transport.get("/torrents/requestdl").query(&[
            ("token", transport.key),
            ("torrent_id", id),
            ("file_id", file_id),
            ("redirect", "false"),
        ]))
        .await
}

async fn real_debrid_status(transport: &Transport<'_>, id: &str) -> ProviderResult<Value> {
    transport
        .request(transport.get(&format!("/torrents/info/{id}")))
        .await
}

struct RealDebridStatus<'a> {
    state: &'a Value,
    ready: bool,
    raw: &'a [Value],
    files: Vec<Value>,
}

impl<'a> RealDebridStatus<'a> {
    fn decode(info: &'a Value, id: &str) -> ProviderResult<Self> {
        if id_text(&info["id"]).as_deref() != Some(id) {
            return Err("Provider transfer identity changed");
        }
        let state = &info["status"];
        if matches!(
            state.as_str(),
            Some("error" | "magnet_error" | "virus" | "dead")
        ) {
            return Err(RD_FAILED);
        }
        let raw = manifest(info, "files")?;
        let files = raw
            .iter()
            .map(|value| {
                public_file(
                    &value["id"],
                    &value["path"],
                    &value["bytes"],
                    truthy(&value["selected"]),
                )
            })
            .collect::<ProviderResult<Vec<_>>>()?;
        unique_ids(&files)?;
        Ok(Self {
            state,
            ready: state == "downloaded",
            raw,
            files,
        })
    }
}

async fn real_debrid_link(
    transport: &Transport<'_>,
    info: &Value,
    selected: &[&Value],
    file_id: &str,
) -> ProviderResult<Value> {
    let links = manifest(info, "links")?;
    if links.len() != selected.len() {
        return Err("Provider selected link manifest is inconsistent");
    }
    let position = selected
        .iter()
        .position(|file| file["id"] == file_id)
        .ok_or("File is not ready without changing cloud selection")?;
    let link = links[position]
        .as_str()
        .ok_or("Provider selected link manifest is inconsistent")?;
    let reply = transport
        .request(
            transport
                .build(reqwest::Method::POST, "/unrestrict/link")
                .form(&[("link", link)]),
        )
        .await?;
    Ok(reply["download"].clone())
}

async fn debrid_link_status(transport: &Transport<'_>, id: &str) -> ProviderResult<Value> {
    transport
        .request(transport.get("/seedbox/list").query(&[("ids", id)]))
        .await
}

struct DebridLinkStatus<'a> {
    state: Value,
    ready: bool,
    raw: &'a [Value],
    files: Vec<Value>,
}

impl<'a> DebridLinkStatus<'a> {
    fn decode(data: &'a Value, id: &str) -> ProviderResult<Self> {
        let list = data.as_array().ok_or("Provider manifest unavailable")?;
        let mut matches = list
            .iter()
            .filter(|value| id_text(&value["id"]).as_deref() == Some(id));
        let transfer = matches.next().ok_or("Provider transfer was not found")?;
        if matches.next().is_some() {
            return Err("Provider transfer was not found");
        }
        if truthy(&transfer["error"]) {
            return Err("Cloud transfer failed");
        }
        let percent = &transfer["downloadPercent"];
        let state = json!(if percent.is_null() {
            "None".to_owned()
        } else {
            id_text(percent).unwrap_or_else(|| percent.to_string())
        });
        let ready = percent.as_f64() == Some(100.0);
        let raw = manifest(transfer, "files")?;
        let files = raw
            .iter()
            .map(|file| public_file(&file["id"], &file["name"], &file["size"], true))
            .collect::<ProviderResult<Vec<_>>>()?;
        unique_ids(&files)?;
        Ok(Self {
            state,
            ready,
            raw,
            files,
        })
    }
}

fn debrid_link_file<'a>(raw: &'a [Value], file_id: &str) -> ProviderResult<&'a Value> {
    let selected = raw
        .iter()
        .find(|item| id_text(&item["id"]).as_deref() == Some(file_id))
        .ok_or("Selected provider file was not uniquely found")?;
    if selected["downloadPercent"].as_f64() != Some(100.0) {
        return Err("Provider returned no download link");
    }
    Ok(&selected["downloadUrl"])
}

fn manifest<'a>(value: &'a Value, field: &str) -> ProviderResult<&'a [Value]> {
    value.get(field).map_or(Ok(&[][..]), |entries| {
        let entries = entries.as_array().ok_or("Provider manifest unavailable")?;
        if entries.len() > 10000 {
            return Err("Provider manifest exceeds limit");
        }
        Ok(entries.as_slice())
    })
}

fn file_fields<'a>(id: &Value, path: &'a Value) -> ProviderResult<(String, &'a str)> {
    let id = id_text(id)
        .filter(|id| !id.is_empty())
        .ok_or("Provider returned no file identity")?;
    let path = path
        .as_str()
        .filter(|path| !path.is_empty() && !path.contains(['\0', '\r', '\n']))
        .ok_or("Invalid provider response")?;
    Ok((id, path))
}

fn public_file(id: &Value, path: &Value, size: &Value, selected: bool) -> ProviderResult<Value> {
    let (id, path) = file_fields(id, path)?;
    Ok(json!({"id":id,"path":path,"size_bytes":size,"selected":selected}))
}

fn unique_ids(files: &[Value]) -> ProviderResult<()> {
    let mut seen = HashSet::new();
    for file in files {
        if !seen.insert(file["id"].as_str()) {
            return Err("Provider returned duplicate file identities");
        }
    }
    Ok(())
}

fn exact_file<'a>(files: &'a [Value], id: &str) -> ProviderResult<&'a Value> {
    files
        .iter()
        .find(|file| file["id"] == id)
        .ok_or("Selected provider file was not uniquely found")
}

fn public_receipt(
    service: Service,
    id: &str,
    state: &Value,
    ready: bool,
    files: &[Value],
    catalog: bool,
) -> Value {
    let mut receipt = json!({"service":service.name(),"transfer_id":id,"state":if ready {"provider_ready"} else {"waiting_provider"},
        "provider_status":state,"files":files,"cloud_download_started":false});
    if service != Service::RealDebrid {
        receipt["provider_download_scope"] = json!("whole_torrent");
        receipt["capabilities"] = json!({"cloud_file_selection":false,"asynchronous_transfer":service != Service::EasyDebrid});
    }
    if catalog {
        receipt["links_generated"] = json!(false);
    }
    receipt
}

fn https_link(link: &Value) -> ProviderResult<&str> {
    let url = link.as_str().ok_or("Provider returned no download link")?;
    let parsed = Url::parse(url).map_err(|_| "Provider returned an invalid HTTPS link")?;
    if !url
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        || !parsed.has_host()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || url.contains(['\0', '\r', '\n'])
    {
        return Err("Provider returned an invalid HTTPS link");
    }
    Ok(url)
}

fn resolved(service: Service, id: &str, file: &Value, link: &Value) -> ProviderResult<Value> {
    let url = https_link(link)?;
    Ok(
        json!({"state":"ready","url":url,"cloud_download_started":false,
        "stream":{"service":service.name(),"transfer_id":id,"file_id":file["id"],
        "filename":file["path"],"size_bytes":file["size_bytes"],"evidence_source":"provider_manifest"}}),
    )
}

fn resolved_with_identity(
    service: Service, id: &str, file: &Value, link: &Value, hash: &Value,
) -> ProviderResult<Value> {
    let mut result = resolved(service, id, file, link)?;
    if let Some(hash) = hash.as_str().filter(|hash| {
        hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) {
        result["_info_hash_v1"] = json!(hash.to_ascii_lowercase());
    }
    Ok(result)
}

struct Transfer<'a> {
    state: &'a Value,
    hash: &'a Value,
    ready: bool,
    files: Vec<Value>,
}

impl<'a> Transfer<'a> {
    fn decode(id: &str, value: &'a Value) -> ProviderResult<Self> {
        Self::decode_for_file(id, value, None)
    }

    fn decode_for_file(
        id: &str,
        value: &'a Value,
        selected_file: Option<&str>,
    ) -> ProviderResult<Self> {
        let matches_id = |value: &Value| id_text(&value["id"]).as_deref() == Some(id);
        let value = if let Some(rows) = value.as_array() {
            let mut matches = rows.iter().filter(|row| matches_id(row));
            let row = matches.next().ok_or("Provider transfer was not found")?;
            if matches.next().is_some() {
                return Err("Provider transfer was not found");
            }
            row
        } else {
            value
        };
        if !value.is_object() || !matches_id(value) {
            return Err("Provider transfer identity changed");
        }
        let state = &value["download_state"];
        if matches!(state.as_str(), Some("error" | "missingFiles" | "unknown")) {
            return Err("Cloud transfer failed");
        }
        let ready = value["download_finished"] == true;
        let files = match value.get("files") {
            None | Some(Value::Null) if !ready => &[][..],
            Some(value) => value.as_array().ok_or("Provider manifest unavailable")?,
            None => return Err("Provider manifest unavailable"),
        };
        if files.len() > 10000 {
            return Err("Provider manifest exceeds limit");
        }
        let files = if let Some(selected) = selected_file.filter(|_| ready) {
            // Validate every row, including unrelated IDs, but materialize
            // only the requested file when generating an exact download link.
            let mut selected_entry = Vec::new();
            let mut seen = HashSet::with_capacity(files.len());
            let mut duplicates = false;
            for file in files {
                let (id, path) = file_fields(&file["id"], &file["name"])?;
                if id == selected {
                    selected_entry.push(json!({"id":id,"path":path,"size_bytes":file["size"],"selected":true}));
                }
                duplicates |= !seen.insert(id);
            }
            if duplicates {
                return Err("Provider returned duplicate file identities");
            }
            selected_entry
        } else {
            let public = files.iter()
                .map(|file| public_file(&file["id"], &file["name"], &file["size"], true))
                .collect::<ProviderResult<Vec<_>>>()?;
            unique_ids(&public)?;
            public
        };
        Ok(Self {
            state,
            hash: &value["hash"],
            ready,
            files,
        })
    }

    fn public(&self, id: &str) -> Value {
        public_receipt(
            Service::Torbox,
            id,
            self.state,
            self.ready,
            &self.files,
            false,
        )
    }

    fn public_catalog(&self, id: &str) -> Value {
        let mut receipt = self.public(id);
        receipt["links_generated"] = json!(false);
        receipt
    }
}

fn specified<'a>(value: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    value.get(key).filter(|value| !value.is_null())
}
fn transfer_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}
fn id_text(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) if value.is_i64() || value.is_u64() => Some(value.to_string()),
        _ => None,
    }
}
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::String(value) => !value.is_empty(),
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_large_provider_pack_without_dropping_matching_choices() {
        let mut files: Vec<_> = (1..=1200).map(|episode| {
            json!({"id":format!("file-{episode}"),"path":format!("Show/S02E{episode:03}.mkv"),"size_bytes":2000})
        }).collect();
        let alternate = json!({"id":"alternate","path":"Show/S02E995-E996.mkv","size_bytes":3000});
        let subtitle = json!({"id":"arabic","path":"Show/S02E995.ar.srt","size_bytes":300});
        files.extend([alternate.clone(),subtitle.clone(),
            json!({"id":"uncertain","path":"Show/untitled.mkv","size_bytes":4000}),
            json!({"id":"other-season","path":"Show/S03E995.mkv","size_bytes":4000})]);
        let expected = json!([files[994],alternate,subtitle]);
        let mut response = json!({"state":"provider_ready","transfer_id":"t","files":files});
        let before = response.to_string().len();
        filter_episodes(&mut response, EpisodeFileFilter {episode:995,season:Some(2)});
        assert_eq!(response["files"], expected);
        assert_eq!(response["state"], "provider_ready");
        assert_eq!(response["transfer_id"], "t");
        assert_eq!(response["episode_filter"]["manifest_file_count"], 1204);
        assert_eq!(response["episode_filter"]["matching_files"], 3);
        assert_eq!(response["episode_filter"]["uncertain_videos"], 1);
        let after = response.to_string().len();
        assert!(after * 10 < before);
        println!("provider_catalog_before_bytes={before} filtered_bytes={after}");
    }

    #[tokio::test]
    async fn invalid_catalog_episode_filter_fails_before_provider_configuration() {
        let result = catalog(json!({"service":"torbox","transfer_id":"42",
            "episode_filter":{"season":2,"episode":65536}}), CancellationToken::new()).await;
        assert_eq!(result["error"]["code"], "ValueError");
        assert_eq!(result["operation"], "provider_files");
    }

    #[tokio::test]
    async fn searches_one_read_only_snapshot_and_attaches_only_exact_candidate_evidence() {
        let hash = "1234567890abcdef1234567890abcdef12345678";
        let other_hash = "0000000090abcdef1234567890abcdef12345678";
        let mut library = json!([
            {"id":22,"hash":hash.to_uppercase(),"download_state":"cached","download_finished":true,
             "files":[{"id":1,"name":"Show/S02E01.mkv","size":100},
                      {"id":2,"name":"Show/S02E02.mkv","size":200,"url":"private"},
                      {"id":3,"name":"Show/unknown.mkv","size":300}]},
            {"id":24,"hash":other_hash,"name":"unrelated account item"}
        ]).as_array().unwrap().clone();
        let filter = EpisodeFileFilter { season: Some(2), episode: 2 };
        let (base, server) = mock(vec![(200,json!({"success":true,"data":library}))]).await;
        let transport = Transport::new(Service::Torbox, &base, "fixture-key").unwrap();
        let snapshot = torbox_library(&transport).await.unwrap();
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("GET /torrents/mylist?bypass_cache=true "));

        let evidence = search_episode_files(&snapshot, hash, filter);
        assert_eq!(evidence["state"], "provider_ready");
        assert_eq!(evidence["reference"], json!({"kind":"provider_transfer","service":"torbox","id":"22"}));
        assert_eq!(evidence["files"], json!([{"id":"2","path":"Show/S02E02.mkv","size_bytes":200,"selected":true}]));
        assert_eq!(evidence["episode_filter"]["uncertain_videos"], 1);
        assert!(!evidence.to_string().contains("private"));
        #[cfg(windows)]
        {
            use super::super::direct_download::{Reference, Request};
            let mut search = json!({"results":[{"eligibility":"eligible",
                "reference":{"kind":"magnet","uri":format!("magnet:?xt=urn:btih:{hash}"),"info_hash_v1":hash}
            }]});
            attach_owned_episode_files(&mut search, filter, Ok(snapshot.clone()));
            let owned = &search["results"][0]["owned_episode_files"];
            let arguments = json!({"reference":owned["reference"],
                "selection":{"paths":[owned["files"][0]["path"]]},
                "download":{"output_dir":r"C:\Videos"}
            });
            let direct = Request::parse(&arguments).expect("native download accepts the search receipt");
            assert!(matches!(direct.reference, Reference::Cloud { service: "torbox", id: "22" }));
            assert_eq!(direct.paths.unwrap()[0], "Show/S02E02.mkv");
            assert_eq!(direct.client, "auto");
        }
        assert_eq!(search_episode_files(&snapshot, other_hash, filter), json!({"state":"use_provider_files"}));
        assert_eq!(search_episode_files(&snapshot, "unknown", filter), json!({"state":"not_observed"}));

        library.push(library[0].clone());
        library[2]["id"] = json!(25);
        assert_eq!(search_episode_files(&library, hash, filter), json!({"state":"use_provider_files"}));
        library.pop();
        library[1]["id"] = json!(22);
        assert_eq!(search_episode_files(&library, hash, filter), json!({"state":"use_provider_files"}));
        library[1]["id"] = json!(24);
        library[0]["files"][1]["id"] = json!(1);
        assert_eq!(search_episode_files(&library, hash, filter), json!({"state":"use_provider_files"}));
    }

    #[tokio::test]
    async fn cancelled_episode_evidence_keeps_cache_and_search_rows_intact() {
        let mut report = json!({"results":[{"eligibility":"eligible",
            "reference":{"kind":"magnet","uri":"magnet:?xt=urn:btih:1234567890abcdef1234567890abcdef12345678"},
            "cache":{"service":"torbox","status":"cached"}}]});
        let rows = report["results"].clone();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let snapshot = read_owned_episode_snapshot(cancel).await;
        attach_owned_episode_files(&mut report, EpisodeFileFilter { season: Some(2), episode: 2 }, snapshot);
        assert_eq!(report["results"], rows);
        assert_eq!(report["owned_episode_files"], json!({"state":"unavailable","reason":"cancelled"}));
        report["results"][0]["eligibility"] = json!("excluded");
        assert!(!has_owned_episode_candidates(&report));
    }

    use tokio::{io::AsyncWriteExt, net::TcpListener};

    // Only used here. The production host cannot be set by tool arguments or config.
    pub(super) async fn mock(
        responses: Vec<(u16, Value)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (code, payload) in responses {
                let (mut stream, _) =
                    tokio::time::timeout(Duration::from_secs(8), listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0u8; 1024];
                while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                    let count = stream.read(&mut buffer).await.unwrap();
                    assert!(count > 0 && bytes.len() < 8192);
                    bytes.extend_from_slice(&buffer[..count]);
                }
                let end = bytes
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .unwrap()
                    + 4;
                let headers = String::from_utf8_lossy(&bytes[..end]);
                let body_size = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")?
                            .trim()
                            .parse::<usize>()
                            .ok()
                    })
                    .unwrap_or(0);
                if let Some(remaining) = (end + body_size).checked_sub(bytes.len()) {
                    let mut tail = vec![0; remaining];
                    stream.read_exact(&mut tail).await.unwrap();
                    bytes.extend(tail);
                }
                requests.push(String::from_utf8(bytes).unwrap());
                let body = payload.to_string();
                let extra = if code == 302 {
                    "Location: http://127.0.0.1:1/should-not-follow\r\n"
                } else {
                    ""
                };
                stream.write_all(format!("HTTP/1.1 {code} Test\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
            requests
        });
        (base, server)
    }

    fn ready() -> Value {
        json!({"id":19,"hash":"4444444444444444444444444444444444444444",
            "download_state":"cached","download_finished":true,
            "files":[{"id":2,"name":"Folder/Episode.mkv","size":6791,"downloadUrl":"https://example.invalid/private-data"}]})
    }

    fn envelope(value: Value) -> Value {
        json!({"success":true,"data":value})
    }

    #[test]
    fn exact_torbox_resolution_validates_every_file_without_materializing_the_pack() {
        let mut transfer = ready();
        transfer["files"] = json!((0..8000).map(|id| {
            json!({"id":id,"name":format!("Season/E{id:04}.mkv"),"size":6791})
        }).collect::<Vec<_>>());
        let mut timings = Vec::new();
        for exact in [false, true, true, false] {
            let started = std::time::Instant::now();
            let decoded = Transfer::decode_for_file("19", &transfer, exact.then_some("7977")).unwrap();
            let file = exact_file(&decoded.files, "7977").unwrap();
            timings.push((exact, decoded.files.len(), started.elapsed().as_micros()));
            assert_eq!(file, &json!({"id":"7977","path":"Season/E7977.mkv","size_bytes":6791,"selected":true}));
            assert_eq!(decoded.files.len(), if exact { 1 } else { 8000 });
        }
        let mut invalid = transfer.clone();
        invalid["files"][1]["id"] = json!("0");
        assert_eq!(Transfer::decode_for_file("19", &invalid, Some("7977")).err(),
                   Transfer::decode("19", &invalid).err());
        invalid["files"][1]["name"] = json!("bad\npath");
        assert_eq!(Transfer::decode_for_file("19", &invalid, Some("7977")).err(),
                   Transfer::decode("19", &invalid).err());
        transfer["download_finished"] = json!(false);
        let pending = Transfer::decode_for_file("19", &transfer, Some("7977")).unwrap();
        assert_eq!(pending.files.len(), 8000);
        println!("torbox_manifest_materialized_and_micros={timings:?}");
    }

    #[tokio::test]
    async fn exact_hash_catalog_reads_only_the_owned_manifest() {
        let mut sparse = ready();
        sparse.as_object_mut().unwrap().remove("files");
        let mut results = Vec::new();
        for (row, expected_count) in [(sparse, 2), (ready(), 1)] {
            let mut replies = vec![(200, envelope(json!([row])))];
            if expected_count == 2 {
                replies.push((200, envelope(ready())));
            }
            let (base, server) = mock(replies).await;
            let args = json!({"service":"torbox","info_hash_v1":"4".repeat(40)});
            let result = Request::parse(&args, false)
                .unwrap()
                .run(&Transport::new(Service::Torbox, &base, "fixture-token").unwrap())
                .await
                .unwrap();
            assert_eq!(result["transfer_id"], "19");
            assert_eq!(
                result["files"],
                json!([{"id":"2","path":"Folder/Episode.mkv","size_bytes":6791,"selected":true}])
            );
            assert_eq!(result["links_generated"], false);
            assert_eq!(result["cloud_download_started"], false);
            let requests = server.await.unwrap();
            assert_eq!(requests.len(), expected_count);
            assert!(requests[0].starts_with("GET /torrents/mylist?bypass_cache=true "));
            if expected_count == 2 {
                assert!(requests[1].starts_with("GET /torrents/mylist?id=19&bypass_cache=true "));
            }
            assert!(
                requests
                    .iter()
                    .all(|r| r.contains("\r\nauthorization: Bearer fixture-token\r\n"))
            );
            assert!(!result.to_string().contains("private-data"));
            results.push(result);
        }
        assert_eq!(results[0], results[1]);
    }

    #[tokio::test]
    async fn sparse_hash_lookup_rejects_detail_for_another_hash() {
        let row = json!({"id":19,"hash":"4".repeat(40)});
        let mut wrong = ready();
        wrong["hash"] = json!("5".repeat(40));
        let (base, server) = mock(vec![(200,envelope(json!([row]))),(200,envelope(wrong))]).await;
        let args = json!({"service":"torbox","info_hash_v1":"4".repeat(40)});
        let transport = Transport::new(Service::Torbox, &base, "fixture-token").unwrap();
        let result = Request::parse(&args, false).unwrap().run(&transport).await;
        assert_eq!(result.unwrap_err(), "Provider transfer torrent identity changed");
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn resolution_uses_one_selected_file_and_rejects_url_credentials() {
        for (value, expected) in [
            ("https://media.example.invalid/video?sig=test", true),
            ("https://user:pass@media.example.invalid/video", false),
        ] {
            let (base, server) = mock(vec![
                (200, envelope(ready())),
                (200, envelope(json!(value))),
            ])
            .await;
            let args = json!({"service":"torbox","transfer_id":"19","file_id":"2"});
            let result = Request::parse(&args, true)
                .unwrap()
                .run(&Transport::new(Service::Torbox, &base, "fixture-token").unwrap())
                .await;
            if expected {
                let result = result.unwrap();
                assert_eq!(result["url"], value);
                assert_eq!(result["stream"]["file_id"], "2");
                assert_eq!(result["_info_hash_v1"], "4".repeat(40));
                assert!(!result["stream"].to_string().contains("sig"));
            } else {
                assert_eq!(
                    result.unwrap_err(),
                    "Provider returned an invalid HTTPS link"
                );
            }
            let requests = server.await.unwrap();
            assert!(requests[1].starts_with("GET /torrents/requestdl?token=fixture-token&torrent_id=19&file_id=2&redirect=false "));
        }
    }

    #[tokio::test]
    async fn rejects_redirects_mismatched_identity_and_conflicting_requests() {
        let (base, server) = mock(vec![(302, json!({"error":"pretend-credential"}))]).await;
        let args = json!({"service":"torbox","transfer_id":"19"});
        assert_eq!(
            Request::parse(&args, false)
                .unwrap()
                .run(&Transport::new(Service::Torbox, &base, "fixture-token").unwrap())
                .await
                .unwrap_err(),
            "Provider HTTP request failed"
        );
        assert_eq!(server.await.unwrap().len(), 1);
        assert!(Transfer::decode("20", &ready()).is_err());
        assert!(Transfer::decode("19", &json!([ready(), ready()])).is_err());
        let mut wrong = ready();
        wrong["files"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"2","name":"different"}));
        assert!(Transfer::decode("19", &wrong).is_err());
        assert!(
            Request::parse(
                &json!({"service":"torbox","transfer_id":"19","info_hash_v1":"4".repeat(40)}),
                false
            )
            .is_err()
        );
        assert!(
            Request::parse(
                &json!({"service":"torbox","transfer_id":"19?credentials"}),
                false
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn real_debrid_links_follow_selection_order_without_changing_cloud_selection() {
        let data = json!({"id":"owned","status":"downloaded","files":[
            {"id":1,"path":"/one.mkv","bytes":100,"selected":0},
            {"id":2,"path":"/two.mkv","bytes":200,"selected":1},
            {"id":3,"path":"/three.mkv","bytes":300,"selected":1}],
            "links":["https://host.invalid/two","https://host.invalid/three"]});
        let (base, server) = mock(vec![
            (200, data.clone()),
            (
                200,
                json!({"download":"https://cdn.invalid/three?sig=private"}),
            ),
        ])
        .await;
        let args = json!({"service":"realdebrid","transfer_id":"owned","file_id":"3"});
        let result = Request::parse(&args, true)
            .unwrap()
            .run(&Transport::new(Service::RealDebrid, &base, "fixture").unwrap())
            .await
            .unwrap();
        assert_eq!(result["stream"]["file_id"], "3");
        assert!(!result["stream"].to_string().contains("private"));
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("GET /torrents/info/owned "));
        assert!(requests[1].starts_with("POST /unrestrict/link "));
        assert!(requests[1].ends_with("link=https%3A%2F%2Fhost.invalid%2Fthree"));

        let (base, server) = mock(vec![(200, data)]).await;
        let args = json!({"service":"realdebrid","transfer_id":"owned","file_id":"1"});
        let error = Request::parse(&args, true)
            .unwrap()
            .run(&Transport::new(Service::RealDebrid, &base, "fixture").unwrap())
            .await
            .unwrap_err();
        assert_eq!(error, "File is not ready without changing cloud selection");
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn debrid_link_accepts_only_the_owned_transfer_and_completed_file() {
        let data = json!({"success":true,"value":[{"id":"other","downloadPercent":100},
            {"id":"mine","downloadPercent":100,"files":[
                {"id":"partial","name":"first.mkv","size":10,"downloadPercent":20,"downloadUrl":"https://cdn.invalid/private"},
                {"id":"finished","name":"second.mkv","size":20,"downloadPercent":100,"downloadUrl":"https://cdn.invalid/owned"}]}]});
        let (base, server) =
            mock(vec![(200, data.clone()), (200, data.clone()), (200, data)]).await;
        let transport = Transport::new(Service::DebridLink, &base, "fixture").unwrap();
        let args = json!({"service":"debridlink","transfer_id":"mine"});
        let catalog = Request::parse(&args, false)
            .unwrap()
            .run(&transport)
            .await
            .unwrap();
        assert_eq!(catalog["files"].as_array().unwrap().len(), 2);
        assert_eq!(catalog["state"], "provider_ready");
        assert_eq!(catalog["provider_status"], "100");
        assert!(!catalog.to_string().contains("https"));
        let args = json!({"service":"debridlink","transfer_id":"mine","file_id":"partial"});
        assert_eq!(
            Request::parse(&args, true)
                .unwrap()
                .run(&transport)
                .await
                .unwrap_err(),
            "Provider returned no download link"
        );
        let args = json!({"service":"debridlink","transfer_id":"mine","file_id":"finished"});
        let result = Request::parse(&args, true)
            .unwrap()
            .run(&transport)
            .await
            .unwrap();
        assert_eq!(result["url"], "https://cdn.invalid/owned");
        assert_eq!(result["stream"]["size_bytes"], 20);
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 3);
        assert!(
            requests
                .iter()
                .all(|trace| trace.starts_with("GET /seedbox/list?ids=mine "))
        );
    }

    #[tokio::test]
    async fn real_debrid_refresh_keeps_original_id_types_and_public_shape() {
        let fixture = json!({"id":"owned","status":"downloaded",
            "files":[{"id":3,"path":"/one.mkv","bytes":182,"selected":1},
                     {"id":4,"path":"/two.mkv","bytes":247,"selected":0}],
            "links":["https://provider.invalid/private"]});
        let (base, server) = mock(vec![(200, fixture)]).await;
        let args = json!({"service":"realdebrid","transfer_id":"owned"});
        let mut request = Request::parse(&args, false).unwrap();
        request.refresh = true;
        let result = request
            .run(&Transport::new(Service::RealDebrid, &base, "fixture").unwrap())
            .await
            .unwrap();
        assert_eq!(result["files"][0]["id"], 3);
        assert_eq!(result["files"][1]["selected"], false);
        assert!(!result.to_string().contains("private"));
        assert_eq!(server.await.unwrap().len(), 1);
    }
}
