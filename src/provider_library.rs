//! Discover existing account transfers. File selection remains a separate step.
use reqwest::{
    Client, RequestBuilder,
    header::{AUTHORIZATION, HeaderValue},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashSet, path::PathBuf, sync::OnceLock, time::Duration};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

const TORBOX_LIBRARY: &str = "https://api.torbox.app/v1/api/torrents/mylist";
const BODY_LIMIT: usize = 4 * 1024 * 1024;
const MAX_LIMIT: usize = 50;
const MAX_PAGES: usize = 4;
const MAX_OFFSET: usize = 100_000;
type Error = &'static str;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Service {
    Torbox,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    service: Service,
    query: Option<String>,
    info_hash_v1: Option<String>,
    #[serde(default)]
    ready_only: bool,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default = "default_pages")]
    max_pages: usize,
    #[serde(default)]
    refresh: bool,
}

fn default_limit() -> usize {
    20
}
fn default_pages() -> usize {
    3
}

impl Request {
    fn validate(&self) -> Result<(), Error> {
        if !(1..=MAX_LIMIT).contains(&self.limit)
            || !(1..=MAX_PAGES).contains(&self.max_pages)
            || self.offset > MAX_OFFSET
            || self
                .info_hash_v1
                .as_deref()
                .is_some_and(|value| !is_v1_hash(value))
            || self.query.as_ref().is_some_and(|query| {
                query.trim().is_empty()
                    || query.chars().count() > 160
                    || query.chars().any(char::is_control)
            })
        {
            return Err("invalid_library_filters");
        }
        Ok(())
    }
}

pub(crate) fn is_v1_hash(hash: &str) -> bool {
    hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) async fn authorization() -> Result<HeaderValue, Error> {
    authorization_in(None).await
}

pub(crate) async fn authorization_in(profile: Option<&std::path::Path>) -> Result<HeaderValue, Error> {
    let dir = profile.map(std::path::Path::to_path_buf)
        .or_else(|| std::env::var_os("TORRENTX_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".gemini/config"))))
        .ok_or("torbox_not_configured")?;
    let file = tokio::fs::File::open(dir.join("debrid.json"))
        .await
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                "torbox_not_configured"
            } else {
                "provider_config_unreadable"
            }
        })?;
    if !file
        .metadata()
        .await
        .is_ok_and(|metadata| metadata.is_file())
    {
        return Err("provider_config_unreadable");
    }
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| "provider_config_unreadable")?;
    if bytes.len() > 1024 * 1024 {
        return Err("provider_config_too_large");
    }
    let config: Value =
        serde_json::from_slice(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes))
            .map_err(|_| "provider_config_invalid")?;
    let key = config["services"]["torbox"]["api_key"]
        .as_str()
        .map(str::trim)
        .filter(|key| !key.is_empty() && !key.contains(char::is_whitespace) && key.len() <= 1024)
        .ok_or("torbox_not_configured")?;
    let mut header =
        HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| "provider_config_invalid")?;
    header.set_sensitive(true);
    Ok(header)
}

pub(crate) fn http_client() -> Result<&'static Client, Error> {
    static CLIENT: OnceLock<Result<Client, reqwest::Error>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(8))
                .user_agent("torrentx/0.8.7")
                .build()
        })
        .as_ref()
        .map_err(|_| "provider_http_unavailable")
}

async fn page(
    client: &Client,
    endpoint: &str,
    auth: &HeaderValue,
    offset: usize,
    limit: usize,
    refresh: bool,
) -> Result<Vec<Value>, Error> {
    let mut request = client
        .get(endpoint)
        .header(AUTHORIZATION, auth.clone())
        .query(&[("offset", offset), ("limit", limit)]);
    if refresh {
        request = request.query(&[("bypass_cache", "true")]);
    }
    match response_data(request).await? {
        Value::Array(rows) if rows.len() <= limit => Ok(rows),
        Value::Array(_) => Err("provider_page_limit_not_honored"),
        _ => Err("provider_response_invalid"),
    }
}

pub(crate) async fn response_data(request: RequestBuilder) -> Result<Value, Error> {
    let mut response = request.send().await.map_err(|error| {
        if error.is_timeout() {
            "provider_timeout"
        } else {
            "provider_unavailable"
        }
    })?;
    match response.status().as_u16() {
        200 => {}
        401 | 403 => return Err("provider_auth_rejected"),
        429 => return Err("provider_rate_limited"),
        _ => return Err("provider_http_error"),
    }
    if response
        .content_length()
        .is_some_and(|size| size > BODY_LIMIT as u64)
    {
        return Err("provider_response_too_large");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        if error.is_timeout() {
            "provider_timeout"
        } else {
            "provider_unavailable"
        }
    })? {
        if body.len() + chunk.len() > BODY_LIMIT {
            return Err("provider_response_too_large");
        }
        body.extend_from_slice(&chunk);
    }
    let mut value: Value =
        serde_json::from_slice(&body).map_err(|_| "provider_response_invalid")?;
    if value["success"] != true {
        return Err("provider_rejected");
    }
    value.as_object_mut()
        .and_then(|object| object.remove("data"))
        .ok_or("provider_response_invalid")
}

fn transfer_id(value: &Value) -> Option<String> {
    let id = value.as_u64().or_else(|| {
        value.as_str()
            .filter(|id| !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|id| id.parse().ok())
    })?;
    (id > 0).then(|| id.to_string())
}

fn public_name(raw: &Value) -> Option<String> {
    let name = raw.as_str()?.trim();
    if name.is_empty()
        || name.contains("://")
        || name.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("magnet:"))
        || name.chars().any(char::is_control)
    {
        return None;
    }
    Some(name.chars().take(300).collect())
}

fn readiness(row: &Value) -> &'static str {
    if matches!(
        row["download_state"].as_str(),
        Some("error" | "missingFiles")
    ) || row["download_present"] == false && row["download_finished"] == true
    {
        "unavailable"
    } else if row["download_finished"] == true {
        "ready"
    } else if row["download_finished"] == false {
        "waiting"
    } else {
        "unknown"
    }
}

fn public_transfer(row: &Value, id: String) -> Value {
    let hash = row["hash"]
        .as_str()
        .filter(|hash| is_v1_hash(hash))
        .map(str::to_ascii_lowercase);
    json!({
        "service":"torbox","transfer_id":id,"title":public_name(&row["name"]),
        "info_hash_v1":hash,"size_bytes":row["size"].as_u64(),
        "readiness":readiness(row),"file_count":row["files"].as_array().map(Vec::len),
        "evidence_source":"torbox_account_library",
    })
}

fn accepts(request: &Request, row: &Value, query: Option<&str>) -> bool {
    (!request.ready_only || readiness(row) == "ready")
        && request.info_hash_v1.as_ref().is_none_or(|hash| {
            row["hash"]
                .as_str()
                .is_some_and(|raw| raw.eq_ignore_ascii_case(hash))
        })
        && query.is_none_or(|query| {
            public_name(&row["name"]).is_some_and(|name| name.to_lowercase().contains(query))
        })
}

async fn scan(
    request: Request,
    client: &Client,
    endpoint: &str,
    auth: &HeaderValue,
) -> Result<Value, Error> {
    let Service::Torbox = request.service;
    let page_size = request.limit.max(20);
    let query = request
        .query
        .as_deref()
        .map(|query| query.trim().to_lowercase());
    let mut offset = request.offset;
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let mut page_count = 0;
    let mut malformed = 0;
    let mut reached_end = false;
    let mut error = None;
    for _ in 0..request.max_pages {
        if offset > MAX_OFFSET {
            break;
        }
        let page = match page(client, endpoint, auth, offset, page_size, request.refresh).await {
            Ok(page) => page,
            Err(code) if page_count > 0 => {
                error = Some(code);
                break;
            }
            Err(code) => return Err(code),
        };
        page_count += 1;
        let count = page.len();
        let start = offset;
        for row in &page {
            offset += 1;
            let Some(id) = transfer_id(&row["id"]) else {
                malformed += 1;
                continue;
            };
            if !accepts(&request, row, query.as_deref()) || !seen.insert(id.clone()) {
                continue;
            }
            rows.push(public_transfer(row, id));
            if rows.len() == request.limit {
                break;
            }
        }
        reached_end = count < page_size && offset - start == count;
        if reached_end || rows.len() == request.limit {
            break;
        }
    }
    Ok(json!({
        "schema_version":1,"state":if error.is_some() || malformed>0 {"partial"} else {"completed"},
        "service":"torbox","transfers":rows,"pages_read":page_count,"rows_scanned":offset-request.offset,
        "malformed_rows":malformed,"next_offset":(!reached_end && offset<=MAX_OFFSET).then_some(offset),
        "reached_end":reached_end,"offset_limit_reached":offset>MAX_OFFSET,"error":error,
        "cloud_download_started":false,"links_generated":false,"selection_owner":"agent",
        "note":"Account entries only. Continue with next_offset if present. An empty filtered page does not prove the transfer is absent. This list does not verify playback or public cache availability."
    }))
}

pub(crate) async fn call(args: Value, cancel: CancellationToken) -> Value {
    let fail = |code: Error| {
        json!({"schema_version":1,"state":"failed","service":"torbox","error":code,
                               "cloud_download_started":false,"links_generated":false})
    };
    let request: Request = match serde_json::from_value(args) {
        Ok(request) => request,
        Err(_) => return fail("invalid_library_request"),
    };
    if let Err(error) = request.validate() {
        return fail(error);
    }
    let run = async {
        let auth = authorization().await?;
        scan(request, http_client()?, TORBOX_LIBRARY, &auth).await
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled()=>fail("cancelled"),
        result=tokio::time::timeout(Duration::from_secs(35),run)=>match result {
            Ok(Ok(value))=>value,
            Ok(Err(code))=>fail(code),
            Err(_)=>fail("provider_timeout"),
        }
    }
}

pub(crate) fn schema() -> Value {
    json!({"type":"object","properties":{
        "service":{"type":"string","enum":["torbox"]},
        "query":{"type":"string","minLength":1,"maxLength":160,"description":"Case-insensitive substring in the account transfer name."},
        "info_hash_v1":{"type":"string","pattern":"^[0-9a-fA-F]{40}$","description":"Exact BitTorrent v1 info hash."},
        "ready_only":{"type":"boolean","default":false},
        "offset":{"type":"integer","minimum":0,"maximum":MAX_OFFSET,"default":0,"description":"Use the returned next_offset when continuing."},
        "limit":{"type":"integer","minimum":1,"maximum":MAX_LIMIT,"default":default_limit()},
        "max_pages":{"type":"integer","minimum":1,"maximum":MAX_PAGES,"default":default_pages()},
        "refresh":{"type":"boolean","default":false,"description":"Request fresh provider listing instead of its cached listing."}
    },"required":["service"],"additionalProperties":false})
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[tokio::test]
    async fn filtered_pagination_resumes_after_the_last_scanned_row_and_sends_only_get() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "http://{}/v1/api/torrents/mylist",
            listener.local_addr().unwrap()
        );
        let hash = "f".repeat(40);
        let owned_hash = hash.clone();
        let server = tokio::spawn(async move {
            for expected_offset in [0, 20, 21] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                while !raw.ends_with(b"\r\n\r\n") {
                    let b = stream.read_u8().await.unwrap();
                    raw.push(b);
                    assert!(raw.len() < 8192);
                }
                let input = String::from_utf8(raw).unwrap();
                assert!(input.starts_with(&format!(
                    "GET /v1/api/torrents/mylist?offset={expected_offset}&limit=20 "
                )));
                assert!(
                    input
                        .to_lowercase()
                        .contains("authorization: bearer fixture-token")
                );
                let body=match expected_offset {
                    0=>json!({"success":true,"data":(2..=21).map(|id|json!({"id":id,"name":"Sample","download_finished":false})).collect::<Vec<_>>()}),
                    20=>json!({"success":true,"data":[
                        {"id":21,"name":"Title Match","hash":owned_hash,"download_finished":true,"download_present":true,
                         "files":[{"url":"https://example.invalid/?token=hidden"}],"token":"hidden"},
                        {"id":22,"name":"Title Match","hash":owned_hash,"download_finished":true,"download_present":true}]}),
                    _=>json!({"success":true,"data":[{"id":22,"name":"Title Match","hash":owned_hash,"download_finished":true}]}),
                }.to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let make_request = |offset| {
            serde_json::from_value(json!({"service":"torbox","query":"title match",
            "info_hash_v1":hash.to_uppercase(),"ready_only":true,"limit":1,"offset":offset}))
            .unwrap()
        };
        let auth = HeaderValue::from_static("Bearer fixture-token");
        let first = scan(make_request(0), http_client().unwrap(), &endpoint, &auth)
            .await
            .unwrap();
        assert_eq!(first["pages_read"], 2);
        assert_eq!(first["next_offset"], 21);
        assert_eq!(first["transfers"][0]["transfer_id"], "21");
        assert_eq!(first["transfers"][0]["file_count"], 1);
        assert!(!first.to_string().contains("hidden"));
        let next = scan(make_request(21), http_client().unwrap(), &endpoint, &auth)
            .await
            .unwrap();
        assert_eq!(next["transfers"][0]["transfer_id"], "22");
        assert_eq!(next["reached_end"], true);
        assert_eq!(next["next_offset"], Value::Null);
        server.await.unwrap();
    }

    #[test]
    fn provider_ids_are_positive_and_canonical() {
        assert_eq!(transfer_id(&json!("00015")).as_deref(), Some("15"));
        assert_eq!(transfer_id(&json!(15)).as_deref(), Some("15"));
        assert_eq!(transfer_id(&json!("99999999999999999999")), None);
        assert_eq!(transfer_id(&json!(0)), None);
    }

    #[test]
    fn omits_magnet_uris_in_account_title_fields_regardless_of_case() {
        assert_eq!(public_name(&json!("MAGNET:?xt=fixture")), None);
        assert_eq!(public_name(&json!("Magnet Adventures")).as_deref(), Some("Magnet Adventures"));
    }

    #[test]
    fn cache_or_status_names_are_not_completion_evidence() {
        for status in ["cached", "completed", "uploading"] {
            assert_eq!(readiness(&json!({"download_state":status})), "unknown");
        }
        assert_eq!(
            readiness(&json!({"download_finished":true,"download_present":false})),
            "unavailable"
        );
        assert_eq!(
            readiness(&json!({"download_finished":false,"download_present":false})),
            "waiting"
        );
        assert_eq!(
            readiness(&json!({"download_finished":true,"download_state":"error"})),
            "unavailable"
        );
        assert!(public_name(&json!("https://example.invalid/download?token=hidden")).is_none());
    }
}
