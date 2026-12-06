//! Local credentials for a Torrentio stream and explicit resolver access.
use super::{local_job, status};
use data_encoding::HEXLOWER;
use reqwest::{Client, Url, header::LOCATION};
use serde_json::{Map, Value, json};
use std::{
    path::Path,
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

pub(super) const HOST: &str = "torrentio.strem.fun";
const MAX_RECORD_BYTES: u64 = 1024 * 1024;
const CONFIG_ERROR: &str = "Local stream configuration or dependency failed";
const UNAVAILABLE: &str = "Stream expired or unknown; call torrentio_streams again";
const VALID_ID: &str = "Use one stream_id returned by torrentio_streams";

pub(super) type RegistryResult<T> = Result<T, (&'static str, &'static str)>;

pub(super) fn invalid(message: &'static str) -> (&'static str, &'static str) {
    ("ValueError", message)
}

pub(super) fn io_error() -> (&'static str, &'static str) {
    ("OSError", CONFIG_ERROR)
}

pub(super) fn network(message: &'static str) -> (&'static str, &'static str) {
    ("TorrentioError", message)
}

pub(super) fn response(operation: &str, result: RegistryResult<Value>) -> Value {
    let mut value = match result {
        Ok(value) => value,
        Err((code, message)) => json!({"state":"failed","error":{"code":code,"message":message}}),
    };
    value["schema_version"] = json!(1);
    value["operation"] = json!(operation);
    value
}

pub(super) async fn register(
    payload: Value,
    cancel: CancellationToken,
    profile: Option<std::path::PathBuf>,
) -> Value {
    let operation = "torrentio_streams";
    let work = tokio::task::spawn_blocking(move || {
        let profile = profile
            .or_else(status::config_directory)
            .ok_or_else(io_error)?;
        register_in(&profile, &payload, &cancel)
    });
    match work.await {
        Ok(result) => response(operation, result),
        Err(_) => response(operation, Err(io_error())),
    }
}

fn register_in(
    profile: &Path,
    payload: &Value,
    cancel: &CancellationToken,
) -> RegistryResult<Value> {
    let selected = payload["streams"]
        .as_array()
        .filter(|rows| rows.len() <= 200)
        .ok_or(invalid("Invalid selected streams or metadata"))?;
    let metadata = payload["metadata"]
        .as_object()
        .filter(|metadata| {
            metadata.keys().all(|key| {
                [
                    "media_type",
                    "id",
                    "total",
                    "skipped",
                    "limited",
                    "filter_summary",
                    "indexers",
                    "partial",
                    "merged_count",
                    "torbox_cache_check",
                ]
                .contains(&key.as_str())
            })
        })
        .ok_or(invalid("Invalid selected streams or metadata"))?;

    // Validate the complete batch before writing any private records.
    let records = selected
        .iter()
        .map(|row| {
            let object = row
                .as_object()
                .filter(|object| object.len() == 2 && object.contains_key("url"))
                .ok_or(invalid("Invalid selected stream"))?;
            let mut stream = object
                .get("stream")
                .and_then(Value::as_object)
                .cloned()
                .ok_or(invalid("Invalid selected stream"))?;
            stream.remove("url");
            let url = &row["url"];
            match (stream.get("transport").and_then(Value::as_str), url) {
                (Some("p2p"), Value::Null) => {}
                (Some("debrid"), Value::String(value)) => {
                    addon_url(value)?;
                }
                _ => return Err(invalid("Invalid selected stream")),
            }
            Ok((stream, url))
        })
        .collect::<RegistryResult<Vec<_>>>()?;

    let dir = profile.join("torrentx-streams");
    let expires_at = now().as_secs().saturating_add(3600);
    let mut results = Vec::with_capacity(records.len());
    for (mut stream, url) in records {
        if cancel.is_cancelled() {
            return Ok(json!({"state":"cancelled"}));
        }
        let mut entropy = [0_u8; 16];
        getrandom::fill(&mut entropy).map_err(|_| io_error())?;
        let id = HEXLOWER.encode(&entropy);
        stream.insert("stream_id".into(), json!(id));
        let stream = Value::Object(stream);
        let record = json!({"expires_at":expires_at,"url":url,"stream":stream});
        let file = dir.join(format!("{id}.json"));
        local_job::write_record(&file, &record).map_err(|_| io_error())?;
        results.push(stream);
    }
    let mut output = metadata.clone();
    output.insert("state".into(), json!("completed"));
    output.insert("returned".into(), json!(results.len()));
    output.insert("streams".into(), json!(results));
    output.insert("verified_streams".into(), json!(false));
    Ok(Value::Object(output))
}

pub(super) async fn resolve(
    token: &str,
    allowed: bool,
    cancel: CancellationToken,
    seconds: u64,
    profile: Option<&Path>,
) -> Value {
    let operation = "resolve_stream";
    let work = async {
        let profile = profile
            .map(Path::to_path_buf)
            .or_else(status::config_directory)
            .ok_or_else(io_error)?;
        resolve_in(&profile, token, allowed).await
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => json!({"schema_version":1,"state":"cancelled","side_effects_unknown":allowed}),
        result = tokio::time::timeout(Duration::from_secs(seconds),work) => match result {
            Ok(result) => response(operation, result),
            Err(_) => json!({"schema_version":1,"state":"executor_timeout","side_effects_unknown":allowed}),
        }
    }
}

pub(super) async fn load_stream(
    profile: &Path,
    token: &str,
) -> RegistryResult<(Value, Map<String, Value>)> {
    if token.len() != 32
        || !token
            .bytes()
            .all(|byte| matches!(byte,b'0'..=b'9'|b'a'..=b'f'))
    {
        return Err(invalid(VALID_ID));
    }
    let path = profile
        .join("torrentx-streams")
        .join(format!("{token}.json"));
    let file = tokio::fs::File::open(path).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            invalid(UNAVAILABLE)
        } else {
            io_error()
        }
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| io_error())?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(invalid("Stream record exceeds its size limit"));
    }
    let body = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    let record: Value =
        serde_json::from_slice(body).map_err(|_| ("JSONDecodeError", CONFIG_ERROR))?;
    if record["expires_at"]
        .as_f64()
        .is_none_or(|when| when < now().as_secs_f64())
    {
        return Err(invalid(UNAVAILABLE));
    }
    let mut stream: Map<String, Value> = record["stream"]
        .as_object()
        .cloned()
        .ok_or(("KeyError", CONFIG_ERROR))?;
    if stream.get("stream_id").and_then(Value::as_str) != Some(token) {
        return Err(invalid(UNAVAILABLE));
    }
    stream.remove("url");
    Ok((record, stream))
}

async fn resolve_in(profile: &Path, token: &str, allowed: bool) -> RegistryResult<Value> {
    let (record, stream) = load_stream(profile, token).await?;
    if stream.get("transport").and_then(Value::as_str) != Some("debrid") {
        return Ok(json!({"state":"p2p_required","stream":stream}));
    }
    if !allowed {
        return Ok(json!({"state":"needs_provider_resolution","stream":stream,
            "reason":"Resolving can add a torrent to your provider account, even when claimed cached. Set allow_provider_download explicitly to permit this."}));
    }

    let link = record["url"]
        .as_str()
        .ok_or(invalid("Invalid Torrentio URL"))?;
    let origin = addon_url(link)?;
    if !origin.path().starts_with("/resolve/") {
        return Err(invalid("Invalid Torrentio resolver URL"));
    }
    let redirect = request_redirect(origin.clone()).await?;
    classify_redirect(&origin, &redirect, Value::Object(stream))
}

pub(super) fn addon_url(value: &str) -> RegistryResult<Url> {
    if value.len() > 16384 || value.bytes().any(|byte| byte < 32) {
        return Err(invalid("Invalid Torrentio URL"));
    }
    let error = invalid("Use the official HTTPS Torrentio manifest URL");
    let url = Url::parse(value).map_err(|_| error)?;
    if !value
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        || url.host_str() != Some(HOST)
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.query().is_some()
    {
        return Err(error);
    }
    Ok(url)
}

const REQUEST_FAILED: &str = "Torrentio request failed; check connectivity and local configuration";

pub(super) fn client() -> RegistryResult<&'static Client> {
    static CLIENT: OnceLock<RegistryResult<Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(40))
                .build()
                .map_err(|_| network(REQUEST_FAILED))
        })
        .as_ref()
        .map_err(|&error| error)
}

async fn request_redirect(origin: Url) -> RegistryResult<String> {
    let reply = client()?
        .get(origin)
        .send()
        .await
        .map_err(|_| network(REQUEST_FAILED))?;
    if !matches!(reply.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        return Err(network("Torrentio returned no direct stream redirect"));
    }
    reply
        .headers()
        .get(LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .ok_or_else(|| network("Torrentio returned no stream location"))
}

fn classify_redirect(origin: &Url, location: &str, stream: Value) -> RegistryResult<Value> {
    let invalid = network("Provider returned no valid direct HTTPS media link");
    if location.bytes().any(|byte| byte < 32) {
        return Err(invalid);
    }
    let target = origin.join(location).map_err(|_| invalid)?;
    if target.host_str() == Some(HOST) {
        let state = if target.path().starts_with("/videos/downloading_") {
            "waiting_provider"
        } else {
            "failed"
        };
        return Ok(json!({"state":state,"stream":stream,"reason":"provider_not_ready"}));
    }
    if target.scheme() != "https"
        || target.host_str().is_none()
        || !target.username().is_empty()
        || target.password().is_some()
        || target.fragment().is_some()
    {
        return Err(invalid);
    }
    Ok(json!({"state":"ready","stream":stream,"url":target.as_str()}))
}

fn now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_tokens_stay_compatible_and_cached_claims_never_authorize_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let payload = json!({"streams":[
            {"stream":{"transport":"debrid","cache_status":"claimed_cached"},
                "url":"https://torrentio.strem.fun/resolve/torbox/private/hash/null/1/file"},
            {"stream":{"transport":"p2p"},"url":null}],
            "metadata":{"total":2,"filter_summary":{"returned":2}}});
        let public = register_in(dir.path(), &payload, &CancellationToken::new()).unwrap();
        assert_eq!(public["returned"], 2);
        assert!(!public.to_string().contains("private"));
        let debrid = public["streams"][0]["stream_id"].as_str().unwrap();
        let p2p = public["streams"][1]["stream_id"].as_str().unwrap();
        assert!(debrid.len() == 32 && debrid != p2p);
        let blocked = resolve_in(dir.path(), debrid, false).await.unwrap();
        assert_eq!(blocked["state"], "needs_provider_resolution");
        assert!(!blocked.to_string().contains("private"));
        assert_eq!(
            resolve_in(dir.path(), p2p, true).await.unwrap()["state"],
            "p2p_required"
        );
        let record = dir
            .path()
            .join("torrentx-streams")
            .join(format!("{p2p}.json"));
        local_job::write_record(
            &record,
            &json!({"expires_at":0,"url":null,
            "stream":{"stream_id":p2p,"transport":"p2p"}}),
        )
        .unwrap();
        assert_eq!(
            resolve_in(dir.path(), p2p, true).await.unwrap_err(),
            invalid(UNAVAILABLE)
        );
        assert_eq!(
            resolve_in(dir.path(), "../profile", true)
                .await
                .unwrap_err(),
            invalid(VALID_ID)
        );
    }

    #[test]
    fn unsafe_registry_batch_is_rejected_before_any_write() {
        let dir = tempfile::tempdir().unwrap();
        let payload = json!({"streams":[
            {"stream":{"transport":"p2p"},"url":null},
            {"stream":{"transport":"debrid"},"url":"https://torrentio.strem.fun@invalid.test/resolve/private"}],
            "metadata":{}});
        assert!(register_in(dir.path(), &payload, &CancellationToken::new()).is_err());
        assert!(!dir.path().join("torrentx-streams").exists());
    }

    #[test]
    fn classify_placeholder_and_direct_links_without_leaking_resolver_credentials() {
        let origin =
            addon_url("https://torrentio.strem.fun/resolve/torbox/private/hash/null/1/file")
                .unwrap();
        let stream = json!({"stream_id":"fixed"});
        let pending =
            classify_redirect(&origin, "/videos/downloading_torbox.mp4", stream.clone()).unwrap();
        assert_eq!(pending["state"], "waiting_provider");
        assert!(pending.get("url").is_none());
        assert_eq!(
            classify_redirect(&origin, "/videos/error.mp4", stream.clone()).unwrap()["state"],
            "failed"
        );
        let ready = classify_redirect(
            &origin,
            "https://cdn.invalid/object?signature=private",
            stream.clone(),
        )
        .unwrap();
        assert_eq!(ready["url"], "https://cdn.invalid/object?signature=private");
        assert!(!ready["stream"].to_string().contains("private"));
        for unsafe_url in [
            "http://cdn.invalid/a",
            "https://u:p@cdn.invalid/a",
            "https://cdn.invalid/a#fragment",
        ] {
            assert!(classify_redirect(&origin, unsafe_url, stream.clone()).is_err());
        }
    }
}
