//! Read-only TorBox account access. URLs and credentials never enter public receipts.
use super::status;
use reqwest::{
    Client, RequestBuilder, Url,
    header::{AUTHORIZATION, HeaderValue},
};
use serde_json::{Map, Value, json};
use std::{collections::HashSet, sync::OnceLock, time::Duration};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

const BASE: &str = "https://api.torbox.app/v1/api";
const MAX_BYTES: u64 = 4 * 1024 * 1024;
const INVALID: &str = "Supply a supported service and an existing transfer identity";
type ProviderResult<T> = Result<T, &'static str>;

pub(super) fn matches(value: &Value) -> bool {
    value["service"] == "torbox"
}

pub(super) async fn catalog(args: Value, cancel: CancellationToken) -> Value {
    process(args, false, cancel).await
}

pub(super) async fn resolve(args: Value, cancel: CancellationToken) -> Value {
    process(args, true, cancel).await
}

async fn process(args: Value, resolve: bool, cancel: CancellationToken) -> Value {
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
    let work = async {
        let key = read_key().await?;
        let transport = Transport::new(BASE, &key)?;
        request.run(&transport).await
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => json!({"schema_version":1,"state":"cancelled"}),
        result = tokio::time::timeout(Duration::from_secs(45),work) => match result {
            Ok(Ok(value)) => render(Ok(value)),
            Ok(Err(message)) => render(Err(("ProviderError",message))),
            Err(_) => json!({"schema_version":1,"state":"executor_timeout","side_effects_unknown":false}),
        },
    }
}

struct Transport<'a> {
    base: &'a str,
    key: &'a str,
    authorization: HeaderValue,
    client: &'static Client,
}

impl<'a> Transport<'a> {
    fn new(base: &'a str, key: &'a str) -> ProviderResult<Self> {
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
            base,
            key,
            authorization,
            client,
        })
    }

    fn get(&self, endpoint: &str) -> RequestBuilder {
        self.client
            .get(format!("{}{endpoint}", self.base))
            .header(AUTHORIZATION, self.authorization.clone())
    }

    async fn request(&self, request: RequestBuilder) -> ProviderResult<Value> {
        let mut response = request
            .send()
            .await
            .map_err(|_| "Provider network or JSON response failed")?;
        if !response.status().is_success() {
            return Err(if response.status().as_u16() == 429 {
                "Provider rate limited the request"
            } else {
                "Provider HTTP request failed"
            });
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "Provider network or JSON response failed")?
        {
            if body.len().saturating_add(chunk.len()) as u64 > MAX_BYTES {
                return Err("Provider response exceeded size limit");
            }
            body.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&body)
            .map_err(|_| "Provider network or JSON response failed")?;
        if value["success"] != true || truthy(&value["error"]) || truthy(&value["not_available"]) {
            return Err("Provider rejected the request");
        }
        Ok(value.get("data").cloned().unwrap_or(Value::Null))
    }
}

async fn read_key() -> ProviderResult<String> {
    let invalid = "Provider API key is not configured";
    let config = status::config_directory().ok_or(invalid)?;
    let file = tokio::fs::File::open(config.join("debrid.json"))
        .await
        .map_err(|_| invalid)?;
    let mut body = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut body)
        .await
        .map_err(|_| invalid)?;
    if body.len() as u64 > MAX_BYTES {
        return Err(invalid);
    }
    let body = body.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&body);
    let value: Value = serde_json::from_slice(body).map_err(|_| invalid)?;
    value["services"]["torbox"]["api_key"]
        .as_str()
        .filter(|key| !key.trim().is_empty() && !key.contains(['\r', '\n']))
        .map(str::to_owned)
        .ok_or(invalid)
}

struct Request<'a> {
    transfer_id: Option<&'a str>,
    info_hash_v1: Option<&'a str>,
    file_id: Option<&'a str>,
}

impl<'a> Request<'a> {
    fn parse(args: &'a Value, resolve: bool) -> ProviderResult<Self> {
        let args = args.as_object().ok_or(INVALID)?;
        if args.get("service").and_then(Value::as_str) != Some("torbox")
            || args.keys().any(|key| {
                !matches!(key.as_str(), "service" | "transfer_id")
                    && key != if resolve { "file_id" } else { "info_hash_v1" }
            })
        {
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
            transfer_id,
            info_hash_v1,
            file_id,
        })
    }

    async fn run(&self, transport: &Transport<'_>) -> ProviderResult<Value> {
        let id = if let Some(id) = self.transfer_id {
            id.to_owned()
        } else {
            let hash = self.info_hash_v1.expect("validated torrent hash");
            let library = transport
                .request(
                    transport
                        .get("/torrents/mylist")
                        .query(&[("bypass_cache", "true")]),
                )
                .await?;
            let library = library
                .as_array()
                .ok_or("Provider library is unavailable")?;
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
            id_text(&matches[0]["id"])
                .filter(|id| transfer_id(id))
                .ok_or("Invalid provider transfer identity")?
        };
        let data = transport
            .request(
                transport
                    .get("/torrents/mylist")
                    .query(&[("id", id.as_str()), ("bypass_cache", "true")]),
            )
            .await?;
        let status = Transfer::decode(&id, &data)?;
        let Some(file_id) = self.file_id else {
            let mut receipt = status.public(&id);
            receipt["links_generated"] = json!(false);
            return Ok(receipt);
        };
        if !status.ready {
            return Ok(status.public(&id));
        }
        let file = status
            .files
            .iter()
            .find(|file| file["id"] == file_id)
            .ok_or("Selected provider file was not uniquely found")?;
        let link = transport
            .request(transport.get("/torrents/requestdl").query(&[
                ("token", transport.key),
                ("torrent_id", id.as_str()),
                ("file_id", file_id),
                ("redirect", "false"),
            ]))
            .await?;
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
        Ok(
            json!({"state":"ready","url":url,"cloud_download_started":false,
            "stream":{"service":"torbox","transfer_id":id,"file_id":file_id,
            "filename":file["path"],"size_bytes":file["size_bytes"],"evidence_source":"provider_manifest"}}),
        )
    }
}

struct Transfer<'a> {
    state: &'a Value,
    ready: bool,
    files: Vec<Value>,
}

impl<'a> Transfer<'a> {
    fn decode(id: &str, value: &'a Value) -> ProviderResult<Self> {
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
        let mut identities = HashSet::new();
        let files = files
            .iter()
            .map(|file| {
                let id = id_text(&file["id"])
                    .filter(|id| !id.is_empty())
                    .ok_or("Provider returned no file identity")?;
                if !identities.insert(id.clone()) {
                    return Err("Provider returned duplicate file identities");
                }
                let path = file["name"]
                    .as_str()
                    .filter(|path| !path.is_empty() && !path.contains(['\0', '\r', '\n']))
                    .ok_or("Invalid provider response")?;
                Ok(json!({"id":id,"path":path,"size_bytes":file["size"],"selected":true}))
            })
            .collect::<ProviderResult<_>>()?;
        Ok(Self {
            state,
            ready,
            files,
        })
    }

    fn public(&self, id: &str) -> Value {
        json!({"service":"torbox","transfer_id":id,"state":if self.ready {"provider_ready"} else {"waiting_provider"},
            "provider_status":self.state,"files":self.files,"provider_download_scope":"whole_torrent",
            "capabilities":{"cloud_file_selection":false,"asynchronous_transfer":true},"cloud_download_started":false})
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
    use tokio::{io::AsyncWriteExt, net::TcpListener};

    // Only used here. The production host cannot be set by tool arguments or config.
    async fn mock(responses: Vec<(u16, Value)>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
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
                while !bytes.ends_with(b"\r\n\r\n") {
                    let count = stream.read(&mut buffer).await.unwrap();
                    assert!(count > 0 && bytes.len() < 8192);
                    bytes.extend_from_slice(&buffer[..count]);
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

    #[tokio::test]
    async fn exact_hash_catalog_reads_only_the_owned_manifest() {
        let (base, server) = mock(vec![
            (200, envelope(json!([ready()]))),
            (200, envelope(ready())),
        ])
        .await;
        let args = json!({"service":"torbox","info_hash_v1":"4".repeat(40)});
        let result = Request::parse(&args, false)
            .unwrap()
            .run(&Transport::new(&base, "fixture-token").unwrap())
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
        assert!(requests[0].starts_with("GET /torrents/mylist?bypass_cache=true "));
        assert!(requests[1].starts_with("GET /torrents/mylist?id=19&bypass_cache=true "));
        assert!(
            requests
                .iter()
                .all(|r| r.contains("\r\nauthorization: Bearer fixture-token\r\n"))
        );
        assert!(!result.to_string().contains("private-data"));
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
                .run(&Transport::new(&base, "fixture-token").unwrap())
                .await;
            if expected {
                let result = result.unwrap();
                assert_eq!(result["url"], value);
                assert_eq!(result["stream"]["file_id"], "2");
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
                .run(&Transport::new(&base, "fixture-token").unwrap())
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
}
