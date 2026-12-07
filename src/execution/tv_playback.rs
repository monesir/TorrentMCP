use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;
use url::Url;

use super::{provider_files, status, torrentio_registry};

const MAX_SUBTITLE: u64 = 512 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    url: String,
    token: String,
    ca_file: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    #[serde(rename = "play")]
    Play {
        device_id: String,
        title: String,
        provider_file: Option<Value>,
        stream_id: Option<String>,
        direct_url: Option<String>,
        #[serde(default)]
        start_ms: u64,
        #[serde(default)]
        subtitles: Vec<Subtitle>,
        #[serde(default)]
        wait_ms: u64,
    },
    Status {
        session_id: String,
        #[serde(default)]
        wait_ms: u64,
    },
    ListDevices,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Subtitle {
    id: String,
    language: String,
    format: String,
    url: Option<String>,
    path: Option<PathBuf>,
    #[serde(default)]
    default: bool,
}

fn failed(code: &str, message: &str) -> Value {
    super::failure(code, message)
}

fn https(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (url.scheme() == "https"
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

fn identifier(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn session_id_valid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

async fn read_bounded(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let file = tokio::fs::File::open(path).await.ok()?;
    if !file.metadata().await.ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).await.ok()?;
    ((bytes.len() as u64) <= limit).then_some(bytes)
}

impl Subtitle {
    async fn encode(self) -> Option<Value> {
        if !matches!(self.format.as_str(), "srt" | "vtt" | "ass")
            || self.id.is_empty()
            || self.id.len() > 64
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            || self.language.len() > 35
            || self.language.is_empty()
            || !self
                .language
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return None;
        }
        let mut subtitle = json!({"id":self.id,"language":self.language,"format":self.format,"default":self.default});
        match (self.url, self.path) {
            (Some(url), None) if url.len() <= 8192 && https(&url).is_some() => {
                subtitle["url"] = json!(url)
            }
            (None, Some(path))
                if path.is_absolute()
                    && path
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case(&self.format)) =>
            {
                #[cfg(windows)]
                if !matches!(path.components().next(), Some(std::path::Component::Prefix(prefix))
                    if matches!(prefix.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
                {
                    return None;
                }
                let bytes = read_bounded(&path, MAX_SUBTITLE).await?;
                if bytes.is_empty() || std::str::from_utf8(&bytes).is_err() {
                    return None;
                }
                subtitle["data"] = json!(data_encoding::BASE64.encode(&bytes));
            }
            _ => return None,
        }
        Some(subtitle)
    }
}

pub(super) async fn execute(
    args: Value,
    profile: Option<&Path>,
    cancel: CancellationToken,
) -> Value {
    let request = match serde_json::from_value::<Request>(args) {
        Ok(request) => request,
        Err(_) => {
            return failed(
                "invalid_request",
                "Choose play, status or list_devices with the corresponding fields",
            );
        }
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => failed("cancelled", "Check TV status before repeating any submission"),
        output = send(request, profile, cancel.clone()) => output,
    }
}

async fn send(request: Request, profile: Option<&Path>, cancel: CancellationToken) -> Value {
    let Some(profile) = profile
        .map(Path::to_path_buf)
        .or_else(status::config_directory)
    else {
        return failed(
            "tv_relay_config",
            "Configure tv-relay.json on the TorrentX host",
        );
    };
    let Some(config) = read_bounded(&profile.join("tv-relay.json"), 16 * 1024)
        .await
        .and_then(|bytes| {
            serde_json::from_slice::<Config>(
                bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes),
            )
            .ok()
        })
    else {
        return failed(
            "tv_relay_config",
            "Configure tv-relay.json on the TorrentX host",
        );
    };
    let Some(base) = https(&config.url).filter(|url| url.path() == "/" && url.query().is_none())
    else {
        return failed(
            "tv_relay_config",
            "Configure the HTTPS origin of the TV relay",
        );
    };
    if config.token.len() < 32
        || config.token.len() > 256
        || !config
            .token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    {
        return failed(
            "tv_relay_config",
            "Configure a valid TV relay controller token",
        );
    }
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(12));
    if let Some(path) = config.ca_file {
        let Some(certificates) = read_bounded(&path, 128 * 1024)
            .await
            .and_then(|bytes| reqwest::Certificate::from_pem_bundle(&bytes).ok())
            .filter(|certificates| !certificates.is_empty())
        else {
            return failed(
                "tv_relay_config",
                "TV relay CA file is unreadable or invalid",
            );
        };
        for certificate in certificates {
            builder = builder.add_root_certificate(certificate);
        }
    }
    let Ok(client) = builder.build() else {
        return failed(
            "tv_relay_config",
            "Could not initialize the TV relay connection",
        );
    };
    let (endpoint, payload, wait_ms) = match request {
        Request::ListDevices => ("v1/controller/devices".to_owned(), None, 0),
        Request::Status { session_id, wait_ms }
            if session_id_valid(&session_id) && wait_ms <= status::MAX_WAIT_MS => {
            (format!("v1/controller/sessions/{session_id}"), None, wait_ms)
        }
        Request::Status { .. } => {
            return failed(
                "invalid_request",
                "Supply the session ID returned by playback and wait_ms up to 20000",
            );
        }
        Request::Play {
            device_id,
            title,
            provider_file,
            stream_id,
            direct_url,
            start_ms,
            subtitles,
            wait_ms,
        } => {
            if !identifier(&device_id)
                || title.trim().is_empty()
                || title.len() > 200
                || subtitles.len() > 4
                || subtitles.iter().filter(|track| track.default).count() > 1
                || wait_ms > status::MAX_WAIT_MS
            {
                return failed(
                    "invalid_request",
                    "Supply a device ID, title and at most four subtitle tracks with one default",
                );
            }
            let mut tracks = Vec::new();
            for subtitle in subtitles {
                let Some(track) = subtitle.encode().await else {
                    return failed(
                        "invalid_subtitle",
                        "Use an HTTPS subtitle URL or a local UTF-8 SRT, VTT or ASS file up to 512 KiB",
                    );
                };
                tracks.push(track);
            }
            let direct = match (provider_file, stream_id, direct_url) {
                (Some(file), None, None) => provider_files::resolve(file, cancel, Some(&profile)).await,
                (None, Some(token), None) => {
                    torrentio_registry::resolve(&token, false, cancel, 45, Some(&profile)).await
                }
                (None, None, Some(url)) => json!({"state":"ready","url":url}),
                _ => {
                    return failed(
                        "invalid_request",
                        "Select exactly one ready provider file, Torrentio stream or direct URL",
                    );
                }
            };
            let Some(url) = direct["url"]
                .as_str()
                .filter(|url| url.len() <= 8192 && https(url).is_some())
                .filter(|_| direct["state"] == "ready")
            else {
                return failed(
                    "media_not_ready",
                    "No ready HTTPS video URL was returned by the selected source",
                );
            };
            (
                "v1/controller/sessions".to_owned(),
                Some(json!({
                    "device_id":device_id,"title":title,"media":{"source":"debrid_direct","url":url},
                    "start_ms":start_ms,"subtitles":tracks,
                })),
                wait_ms,
            )
        }
    };
    let receipt = relay_request(&client, &base, &config.token, &endpoint, payload).await;
    if wait_ms == 0 || !awaiting_playback(&receipt) {
        return receipt;
    }
    let Some(session) = receipt["session_id"].as_str() else { return receipt };
    let endpoint = format!("v1/controller/sessions/{session}");
    wait_for_playback(
        receipt, Duration::from_millis(wait_ms), &client, &base, &config.token, &endpoint,
    ).await
}

fn awaiting_playback(receipt: &Value) -> bool {
    receipt["playback_confirmed"] != true
        && matches!(receipt["state"].as_str(), Some("queued" | "accepted" | "buffering" | "paused"))
}

async fn wait_for_playback(
    mut receipt: Value,
    budget: Duration,
    client: &reqwest::Client,
    base: &Url,
    token: &str,
    endpoint: &str,
) -> Value {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        let next = tokio::time::timeout_at(deadline, async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            relay_request(client, base, token, endpoint, None).await
        }).await;
        match next {
            Ok(value) if value["session_id"] == receipt["session_id"] => {
                if !awaiting_playback(&value) {
                    return value;
                }
                receipt = value;
            }
            Ok(_) => {
                receipt["wait_outcome"] = json!("status_unavailable");
                return receipt;
            }
            Err(_) => {
                receipt["wait_outcome"] = json!("deadline");
                return receipt;
            }
        }
    }
}

async fn relay_request(
    client: &reqwest::Client,
    base: &Url,
    token: &str,
    endpoint: &str,
    payload: Option<Value>,
) -> Value {
    let submits = payload.is_some();
    let list_devices = endpoint == "v1/controller/devices";
    let endpoint = base.join(endpoint).expect("fixed endpoint");
    let builder = match payload {
        Some(payload) => client
            .post(endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload.to_string()),
        None => client.get(endpoint),
    };
    let Ok(mut response) = builder.bearer_auth(token).send().await else {
        return if submits {
            json!({"state":"submission_unknown"})
        } else {
            failed("relay_unavailable", "Could not reach the TV relay")
        };
    };
    if !response.status().is_success() {
        let status = response.status().as_u16();
        return if status >= 500 && submits {
            json!({"state":"submission_unknown"})
        } else {
            failed(
                "relay_rejected",
                match status {
                    401 | 403 => "TV relay authorization failed",
                    404 => "TV device or session was not found",
                    409 => "Another session is waiting for this TV",
                    _ => "TV relay rejected the request",
                },
            )
        };
    }
    let mut bytes = Vec::new();
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(_) if submits => return json!({"state":"submission_unknown"}),
            Err(_) => return failed("relay_unavailable", "Could not read TV relay status"),
        };
        if bytes.len() + chunk.len() > 32 * 1024 {
            return failed("relay_protocol", "TV relay returned an oversized response");
        }
        bytes.extend(chunk);
    }
    let Ok(result) = serde_json::from_slice::<Value>(&bytes) else {
        return if submits {
            json!({"state":"submission_unknown"})
        } else {
            failed("relay_protocol", "TV relay returned an invalid response")
        };
    };
    if list_devices {
        let Some(rows) = result["devices"].as_array() else {
            return failed("relay_protocol", "TV relay returned no device list");
        };
        let devices = rows
            .iter()
            .filter_map(|device| {
                Some(json!({"device_id":device["device_id"].as_str()?.to_owned(),
                "name":device["name"].as_str()?.to_owned(),"online":device["online"].as_bool()?}))
            })
            .collect::<Vec<_>>();
        return json!({"state":"completed","devices":devices});
    }
    let (Some(id), Some(state)) = (
        result["session_id"]
            .as_str()
            .filter(|id| session_id_valid(id)),
        result["state"].as_str(),
    ) else {
        return failed("relay_protocol", "TV relay returned no playback status");
    };
    if !matches!(
        state,
        "queued" | "accepted" | "buffering" | "playing" | "paused" | "ended" | "failed" | "expired"
    ) {
        return failed(
            "relay_protocol",
            "TV relay returned an unknown playback status",
        );
    }
    json!({"state":state,"session_id":id,"online":result["online"].as_bool(),
        "playback_confirmed":state == "playing" || result["playback_confirmed"] == true,
        "position_ms":result["position_ms"].as_u64(),
        "error_code":result["error_code"].as_str().filter(|code| code.len() <= 64
            && code.bytes().all(|byte| byte.is_ascii_lowercase() || byte == b'_'))})
}
