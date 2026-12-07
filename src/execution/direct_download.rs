//! Execute only an agent-selected direct link or explicitly approved P2P torrent.
mod launch;

use super::{
    local_job::{self, Job},
    local_paths::safe_filename,
    provider_files::submission,
    status, torrentio_registry,
};
use serde_json::{Map, Value, json};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;
use url::Url;

const OPERATION: &str = "download";
const PROVIDERS: [&str; 7] = [
    "realdebrid",
    "alldebrid",
    "offcloud",
    "torbox",
    "premiumize",
    "debridlink",
    "easydebrid",
];

pub(super) fn planned_aria2_target(args: &Value) -> Result<PathBuf, &'static str> {
    let request = Request::parse(args)?;
    if request.client != "aria2" || request.directory.is_none() {
        return Err("on_completion requires client aria2 and a chosen output_dir");
    }
    let filename = match request.reference {
        Reference::Https(_) => request
            .filename
            .ok_or("on_completion requires an explicit filename")?,
        Reference::Cloud { .. } => {
            let Some([path]) = request.paths else {
                return Err("on_completion requires exactly one selected provider file");
            };
            let name = path.as_str()
                .and_then(|path| path.rsplit('/').next())
                .filter(|name| !name.is_empty())
                .ok_or("on_completion requires a selected provider filename")?;
            if request.filename.is_some_and(|requested| requested != name) {
                return Err("on_completion filename must match the selected provider basename");
            }
            name
        }
        _ => {
            return Err(
                "on_completion requires a direct HTTPS download or one selected file in an existing provider transfer",
            );
        }
    };
    let directory = request.directory();
    let name = launch::aria2_filename(&safe_filename(filename))
        .ok_or("on_completion requires a usable filename")?;
    Ok(directory.join(name))
}

pub(super) fn compact_provider_completion(args: &Value, receipt: &mut Value) {
    if args["reference"]["kind"] != "provider_transfer" || receipt["state"] != "submitted" {
        return;
    }
    let Some(path) = args["selection"]["paths"][0].as_str() else {
        return;
    };
    project_selected_provider_file(path, receipt);
}

pub(super) fn project_selected_provider_file(path: &str, receipt: &mut Value) {
    let Some(files) = receipt["files"].as_array() else {
        return;
    };
    let mut matches = files.iter().filter(|file| {
        file["path"].as_str().is_some_and(|candidate| {
            candidate.trim_start_matches('/') == path.trim_start_matches('/')
        })
    });
    let Some(file) = matches.next() else { return };
    if matches.next().is_some() || files.len() <= 1 {
        return;
    }
    let count = files.len();
    let selected = json!([file]);
    receipt["manifest_file_count"] = json!(count);
    receipt["files"] = selected;
    receipt["file_scope"] = json!("selected");
}

pub(super) async fn download(
    args: &Value,
    profile: Option<&Path>,
    cancel: CancellationToken,
) -> Value {
    let request = match Request::parse(args) {
        Ok(request) => request,
        Err(message) => return local_job::failure(OPERATION, "ValueError", message),
    };
    let profile = profile
        .map(Path::to_path_buf)
        .or_else(status::config_directory);
    let config = Config::load(profile.as_deref()).await;
    let service = match request.reference {
        Reference::Cloud { service, .. } => service,
        _ if request.service == "auto" => &config.service,
        _ => request.service,
    };
    let cloud = match request.reference {
        Reference::Cloud { id, .. } => Some(submission::Source::Existing(id)),
        Reference::Magnet(uri) if PROVIDERS.contains(&service) => {
            Some(submission::Source::Magnet(uri))
        }
        _ => None,
    };
    if cancel.is_cancelled() {
        return json!({"state":"cancelled"});
    }
    let job_profile = profile.clone();
    let job =
        match tokio::task::spawn_blocking(move || Job::start(OPERATION, job_profile.as_deref()))
            .await
        {
            Ok(Ok(job)) => job,
            Ok(Err(error)) => return error,
            Err(_) => {
                return local_job::failure(
                    OPERATION,
                    "OSError",
                    "Could not create the local execution record",
                );
            }
        };
    let mut result = if let Some(source) = cloud {
        Box::pin(request.execute_cloud(profile.as_deref(), &config, service, source, &cancel)).await
    } else {
        request
            .execute(profile.as_deref(), &config, service, &cancel)
            .await
    };
    if result["submissions"].as_array().is_some_and(|attempts| {
        attempts
            .iter()
            .any(|attempt| attempt["state"] == "submitted" && attempt["completion_proof_id"].is_null())
    }) {
        result["download_protection"] = json!({
            "verdict":"not_scanned",
            "policy":"not_enforced",
            "reason":"The downloader was given the request without a TorrentX pre-publication scan."
        });
    }
    tokio::task::spawn_blocking(move || job.finish(result))
        .await
        .unwrap_or_else(|_| {
            local_job::failure(
                OPERATION,
                "OSError",
                "Could not publish download acknowledgement",
            )
        })
}

pub(super) enum Reference<'a> {
    Https(&'a str),
    Magnet(&'a str),
    Torrentio(&'a str),
    Cloud { service: &'a str, id: &'a str },
}

pub(super) struct Request<'a> {
    pub(super) reference: Reference<'a>,
    pub(super) service: &'a str,
    pub(super) client: &'a str,
    directory: Option<&'a Path>,
    pub(super) filename: Option<&'a str>,
    pub(super) paths: Option<&'a [Value]>,
    pub(super) all_media: bool,
    pub(super) allow_provider_download: bool,
}

impl<'a> Request<'a> {
    pub(super) fn parse(value: &'a Value) -> Result<Self, &'static str> {
        let keys = [
            "reference",
            "selection",
            "download",
            "filename",
            "allow_provider_download",
            "schema_version",
            "operation",
        ];
        if !value.as_object().is_some_and(|map| {
            map.contains_key("reference") && map.keys().all(|key| keys.contains(&key.as_str()))
        }) {
            return Err("Missing or unknown operation fields");
        }
        let allow_provider_download = match value.get("allow_provider_download") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or("allow_provider_download must be boolean")?,
        };
        let reference = object(&value["reference"], &["kind", "uri", "id", "service"])
            .ok_or("Invalid reference fields")?;
        let mut transfer_service = None;
        let kind = match reference.get("kind").and_then(Value::as_str) {
            Some("torrentio_stream") => {
                let id = reference
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| {
                        reference.len() == 2
                            && id.len() == 32
                            && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    })
                    .ok_or("Invalid Torrentio stream ID")?;
                Reference::Torrentio(id)
            }
            Some("provider_transfer") => {
                let id = reference
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| {
                        !reference.contains_key("uri")
                            && (1..=128).contains(&id.len())
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    })
                    .ok_or("Invalid provider transfer ID")?;
                let service = label(reference.get("service"), "realdebrid", &PROVIDERS)
                    .ok_or("Unknown transfer provider")?;
                transfer_service = Some(service);
                Reference::Cloud { service, id }
            }
            Some(kind @ ("magnet" | "https")) => {
                let uri = reference
                    .get("uri")
                    .and_then(Value::as_str)
                    .filter(|uri| reference.len() == 2 && !uri.contains(['\r', '\n', '\0']))
                    .ok_or("Invalid reference URI")?;
                if kind == "https" {
                    validate_https(uri)?;
                    Reference::Https(uri)
                } else {
                    validate_magnet(uri)?;
                    Reference::Magnet(uri)
                }
            }
            _ => {
                return Err(
                    "reference.kind must be https, magnet, provider_transfer or torrentio_stream",
                );
            }
        };
        static EMPTY: std::sync::LazyLock<Map<String, Value>> = std::sync::LazyLock::new(Map::new);
        let selection = match value.get("selection") {
            Some(selection) => {
                object(selection, &["paths", "all_media"]).ok_or("Invalid selection fields")?
            }
            None => &*EMPTY,
        };
        let all_media = match selection.get("all_media") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or("selection.all_media must be boolean")?,
        };
        let paths = match selection.get("paths") {
            None => None,
            Some(value) => Some(
                value
                    .as_array()
                    .filter(|paths| {
                        !paths.is_empty()
                            && paths.iter().all(|item| {
                                item.as_str()
                                    .is_some_and(|s| !s.is_empty() && !s.contains('\0'))
                            })
                    })
                    .ok_or("selection.paths must contain explicit file paths")?,
            ),
        };
        if paths.is_some_and(|paths| {
            all_media
                || paths
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<HashSet<_>>()
                    .len()
                    != paths.len()
        }) {
            return Err("Conflicting or duplicate file selection");
        }
        let download = match value.get("download") {
            Some(download) => object(download, &["service", "client", "output_dir"])
                .ok_or("Invalid download fields")?,
            None => &*EMPTY,
        };
        let service = download
            .get("service")
            .map_or(Some("auto"), Value::as_str)
            .filter(|service| ["auto", "none"].contains(service) || PROVIDERS.contains(service))
            .ok_or("Unsupported download service/client")?;
        let client = label(
            download.get("client"),
            "auto",
            &["auto", "aria2", "qbittorrent", "idm", "fdm"],
        )
        .ok_or("Unsupported download service/client")?;
        if matches!(kind, Reference::Https(_) | Reference::Torrentio(_))
            && (!selection.is_empty() || !["auto", "none"].contains(&service))
        {
            return Err(
                "A direct link already identifies its file and does not use cloud selection/service",
            );
        }
        if transfer_service.is_some_and(|provider| service != "auto" && service != provider) {
            return Err("Provider transfer identity conflicts with download.service");
        }
        let directory = optional_path(download.get("output_dir"))
            .ok_or("Invalid output_dir")?
            .map(Path::new);
        let filename = optional_path(value.get("filename")).ok_or("Invalid filename")?;
        Ok(Self {
            reference: kind,
            service,
            client,
            directory,
            filename,
            paths: paths.map(Vec::as_slice),
            all_media,
            allow_provider_download,
        })
    }

    async fn execute(
        &self,
        profile: Option<&Path>,
        config: &Config,
        service: &str,
        cancel: &CancellationToken,
    ) -> Value {
        if cancel.is_cancelled() {
            return json!({"state":"cancelled"});
        }
        let (url, is_magnet, filename, torbox) = match self.reference {
            Reference::Https(url) => (url.to_owned(), false, self.filename.map(safe_filename), false),
            Reference::Magnet(uri) => {
                if service != "none" {
                    return local_job::failure(
                        OPERATION,
                        "ExecutionError",
                        "Unsupported download provider",
                    );
                }
                if self.paths.is_some() {
                    return json!({"state":"needs_selection",
                        "reason":"The desktop client adapter cannot enforce per-file selection; no download was submitted"});
                }
                if !self.all_media {
                    return json!({"state":"needs_selection",
                        "reason":"Explicit selection.all_media is required before submitting a whole P2P torrent"});
                }
                (uri.to_owned(), true, None, false)
            }
            Reference::Torrentio(token) => {
                let mut result = torrentio_registry::resolve(
                    token,
                    self.allow_provider_download,
                    cancel.clone(),
                    50,
                    profile,
                )
                .await;
                if result["state"] != "ready" {
                    let public = result.as_object_mut().unwrap();
                    public.remove("url");
                    public.remove("schema_version");
                    public.remove("operation");
                    return result;
                }
                let Some(url) = result["url"]
                    .as_str()
                    .filter(|url| validate_https(url).is_ok())
                else {
                    return local_job::failure(
                        OPERATION,
                        "ExecutionError",
                        "The provider returned no HTTPS download link",
                    );
                };
                (url.to_owned(), false, self.filename.map(safe_filename), result["stream"]["service"] == "torbox")
            }
            Reference::Cloud { .. } => unreachable!("cloud mutations use the provider adapter"),
        };
        let client = if self.client != "auto" {
            self.client
        } else if is_magnet {
            "qbittorrent"
        } else {
            &config.downloader
        };
        let directory = self.directory();
        let attempt = launch::send(
            &url,
            client,
            &directory,
            filename.as_deref(),
            config,
            is_magnet,
            torbox,
            cancel,
        )
        .await;
        if attempt["state"] == "cancelled" {
            return attempt;
        }
        json!({"state":if attempt["state"] == "submitted" {"submitted"} else {"failed"},
            "submissions":[attempt],"completion_confirmed":false,"monitoring":"submission_only",
            "evidence_source":"downloader_acknowledgement"})
    }

    fn directory(&self) -> PathBuf {
        let directory = self
            .directory
            .map(Path::to_path_buf)
            .unwrap_or_else(Config::downloads_folder);
        std::path::absolute(&directory).unwrap_or(directory)
    }

    async fn execute_cloud(
        &self,
        profile: Option<&Path>,
        config: &Config,
        service: &str,
        source: submission::Source<'_>,
        cancel: &CancellationToken,
    ) -> Value {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
        let choice = submission::Selection {
            paths: self.paths,
            all_media: self.all_media,
        };
        let submission::PreparedDownload { mut receipt, files } =
            submission::prepare(service, source, choice, profile, cancel).await;
        if files.is_empty() {
            return receipt;
        }
        let client = if self.client != "auto" {
            self.client
        } else {
            &config.downloader
        };
        let directory = self.directory();
        let total = files.len();
        let mut attempts = Vec::with_capacity(total);
        let mut stopped = None;
        for file in files {
            if cancel.is_cancelled() {
                stopped = Some("cancelled");
                break;
            }
            let filename = safe_filename(&file.name);
            let attempt = tokio::time::timeout_at(
                deadline,
                launch::send(
                    &file.url,
                    client,
                    &directory,
                    Some(&filename),
                    config,
                    false,
                    service == "torbox",
                    cancel,
                ),
            )
            .await;
            match attempt {
                Ok(value) if value["state"] != "cancelled" => attempts.push(value),
                Ok(_) => {
                    stopped = Some("cancelled");
                    break;
                }
                Err(_) => {
                    stopped = Some("executor_timeout");
                    receipt["side_effects_unknown"] = json!(true);
                    break;
                }
            }
        }
        let accepted = attempts
            .iter()
            .filter(|item| item["state"] == "submitted")
            .count();
        receipt["state"] = json!(if accepted == total {
            "submitted"
        } else if accepted > 0 {
            "partial"
        } else {
            stopped.unwrap_or("failed")
        });
        receipt["completion_confirmed"] = json!(false);
        receipt["monitoring"] = json!("submission_only");
        receipt["evidence_source"] = json!("downloader_acknowledgement");
        if let Some(reason) = stopped {
            receipt["submission_interrupted"] = json!(reason);
            receipt["remaining_submissions"] = json!(total - attempts.len());
        }
        receipt["submissions"] = json!(attempts);
        receipt
    }
}

fn object<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Map<String, Value>> {
    value
        .as_object()
        .filter(|obj| obj.keys().all(|key| keys.contains(&key.as_str())))
}

fn label<'a>(value: Option<&'a Value>, default: &'a str, allowed: &[&str]) -> Option<&'a str> {
    value
        .map_or(Some(default), Value::as_str)
        .filter(|value| allowed.contains(value))
}

fn optional_path(value: Option<&Value>) -> Option<Option<&str>> {
    match value {
        None | Some(Value::Null) => Some(None),
        Some(value) => value
            .as_str()
            .filter(|v| !v.trim().is_empty() && !v.contains(['\r', '\n', '\0']))
            .map(Some),
    }
}

pub(super) fn validate_https(uri: &str) -> Result<(), &'static str> {
    let error = "Expected an HTTPS URL without userinfo";
    let url = Url::parse(uri).map_err(|_| error)?;
    if !uri
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(error);
    }
    if url.host_str() == Some(torrentio_registry::HOST) && url.path().starts_with("/resolve/") {
        return Err("Use a Torrentio stream ID to authorize provider resolution explicitly");
    }
    Ok(())
}

fn validate_magnet(uri: &str) -> Result<(), &'static str> {
    let error = "Expected a v1 magnet URI";
    let parsed = Url::parse(uri).map_err(|_| error)?;
    let has_v1 = parsed.query_pairs().any(|(key, value)| {
        key == "xt"
            && value.strip_prefix("urn:btih:").is_some_and(|hash| {
                hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    || hash.len() == 32
                        && hash
                            .bytes()
                            .all(|b| b.is_ascii_alphabetic() || matches!(b, b'2'..=b'7'))
            })
    });
    if parsed.scheme() != "magnet" || !has_v1 {
        return Err(error);
    }
    Ok(())
}

struct Config {
    service: String,
    downloader: String,
    idm: Option<PathBuf>,
    fdm: Option<PathBuf>,
    profile: Option<PathBuf>,
}

impl Config {
    async fn load(profile: Option<&Path>) -> Self {
        let config = if let Some(profile) = profile {
            let debrid = profile.join("debrid.json");
            match read_config(&debrid).await {
                Ok(config) => config,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let mut legacy = read_config(&profile.join("realdebrid.json"))
                        .await
                        .unwrap_or(Value::Null);
                    if let Some(object) = legacy.as_object_mut() {
                        object.remove("default_service");
                    }
                    legacy
                }
                Err(_) => Value::Null,
            }
        } else {
            Value::Null
        };
        let default_fdm = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .map(|home| {
                home.join(r"AppData\Local\Programs\Softdeluxe\Free Download Manager\fdm.exe")
            });
        Self {
            service: config["default_service"]
                .as_str()
                .unwrap_or("realdebrid")
                .to_owned(),
            downloader: config["default_downloader"]
                .as_str()
                .unwrap_or_else(|| {
                    if config.get("default_downloader").is_some() {
                        "aria2"
                    } else {
                        "idm"
                    }
                })
                .to_owned(),
            profile: profile.map(Path::to_path_buf),
            idm: config["idm_path"].as_str().map(PathBuf::from),
            fdm: config
                .get("fdm_path")
                .map_or(default_fdm, |value| value.as_str().map(PathBuf::from)),
        }
    }

    fn downloads_folder() -> PathBuf {
        std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("~"))
            .join("Downloads")
    }
}

async fn read_config(path: &Path) -> std::io::Result<Value> {
    let mut bytes = Vec::new();
    tokio::fs::File::open(path)
        .await?
        .take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > 1024 * 1024 {
        return Err(std::io::Error::other(
            "Download configuration exceeds 1 MiB",
        ));
    }
    serde_json::from_slice(&bytes).map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_target_uses_only_one_explicit_provider_file() {
        let root = tempfile::tempdir().unwrap();
        let mut input = json!({
            "reference":{"kind":"provider_transfer","service":"torbox","id":"22"},
            "selection":{"paths":["/Season/E01 & E02.mkv"]},
            "download":{"client":"aria2","output_dir":root.path()}
        });
        assert_eq!(
            planned_aria2_target(&input).unwrap(),
            root.path().join("E01 _ E02.mkv")
        );
        for selection in [
            json!({"all_media":true}),
            json!({"paths":["Season/E01.mkv","Season/E02.mkv"]}),
            json!({"paths":["Season/"]}),
        ] {
            let mut invalid = input.clone();
            invalid["selection"] = selection;
            assert!(planned_aria2_target(&invalid).is_err());
        }
        input["filename"] = json!("E01 & E02.mkv");
        assert_eq!(planned_aria2_target(&input).unwrap(), root.path().join("E01 _ E02.mkv"));
        input["filename"] = json!("different.mkv");
        assert!(planned_aria2_target(&input).is_err());
        input.as_object_mut().unwrap().remove("filename");
        input["download"]["remote_host"] = json!("pc");
        assert!(planned_aria2_target(&input).is_err());
    }

    #[test]
    fn completion_receipt_keeps_only_the_selected_provider_file() {
        let expected =
            json!({"id":"600","path":"Season/600.mkv","size_bytes":1845926812u64,"selected":true});
        let mut files = (0..1200)
            .map(|id| {
                json!({"id":id.to_string(),"path":format!("Season/{id}.mkv"),
                            "size_bytes":42,"selected":false})
            })
            .collect::<Vec<_>>();
        files[600] = expected.clone();
        let full = json!({"state":"submitted","job_id":"fixture-job","transfer_id":"22","files":files,
                          "submissions":[{"state":"submitted","client":"aria2","target_path":"600.mkv"}]});
        let args = json!({"reference":{"kind":"provider_transfer"},"selection":{"paths":["/Season/600.mkv"]}});
        let mut projected = full.clone();
        compact_provider_completion(&args, &mut projected);
        assert_eq!(projected["files"], json!([expected]));
        assert_eq!(projected["manifest_file_count"], 1200);
        assert_eq!(projected["file_scope"], "selected");
        for key in ["job_id", "transfer_id", "state", "submissions"] {
            assert_eq!(projected[key], full[key]);
        }
        for path in ["/missing.mkv", "/Season/601.mkv"] {
            let mut original = full.clone();
            let mut input = args.clone();
            input["selection"]["paths"][0] = json!(path);
            if path.ends_with("601.mkv") {
                original["files"]
                    .as_array_mut()
                    .unwrap()
                    .push(full["files"][601].clone());
            }
            let mut unchanged = original.clone();
            compact_provider_completion(&input, &mut unchanged);
            assert_eq!(unchanged, original);
        }
        let before = full.to_string().len();
        let after = projected.to_string().len();
        assert!(after * 10 < before);
        println!("provider_completion_bytes_before={before} after={after}");
    }

    fn magnet() -> String {
        format!("magnet:?xt=urn:btih:{}", "a".repeat(40))
    }

    #[tokio::test]
    async fn requires_whole_p2p_consent_and_never_uses_partial_selection() {
        let profile = tempfile::tempdir().unwrap();
        std::fs::write(
            profile.path().join("debrid.json"),
            r#"{"default_service":"none"}"#,
        )
        .unwrap();
        let mut input = json!({"reference":{"kind":"magnet","uri":magnet()}});
        let outcome = download(&input, Some(profile.path()), CancellationToken::new()).await;
        assert_eq!(outcome["state"], "needs_selection");
        assert!(!outcome.to_string().contains("magnet:"));
        input["selection"] = json!({"paths":["S02/E01.mkv"]});
        let outcome = download(&input, Some(profile.path()), CancellationToken::new()).await;
        assert_eq!(
            outcome["reason"],
            "The desktop client adapter cannot enforce per-file selection; no download was submitted"
        );
        let saved = tokio::fs::read(
            profile
                .path()
                .join("torrentx-execution")
                .join(format!("{}.json", outcome["job_id"].as_str().unwrap())),
        )
        .await
        .unwrap();
        assert!(!String::from_utf8_lossy(&saved).contains("magnet:"));
    }

    #[tokio::test]
    async fn reads_opaque_stream_without_contacting_provider_unless_authorized() {
        let profile = tempfile::tempdir().unwrap();
        let store = profile.path().join("torrentx-streams");
        std::fs::create_dir(&store).unwrap();
        let token = "ab".repeat(16);
        let private = "https://torrentio.strem.fun/resolve/torbox/fake-private-key";
        let entry = json!({"expires_at":4_000_000_000_u64,"url":private,
            "stream":{"stream_id":token,"transport":"debrid","cache_status":"claimed_cached"}});
        std::fs::write(store.join(format!("{token}.json")), entry.to_string()).unwrap();
        let input = json!({"reference":{"kind":"torrentio_stream","id":token}});
        let result = download(&input, Some(profile.path()), CancellationToken::new()).await;
        assert_eq!(result["state"], "needs_provider_resolution");
        assert!(!result.to_string().contains("fake-private-key"));
        let rejected = json!({"reference":{"kind":"https","uri":private}});
        let result = download(&rejected, Some(profile.path()), CancellationToken::new()).await;
        assert_eq!(result["state"], "failed");
        assert_eq!(
            result["error"]["message"],
            "Use a Torrentio stream ID to authorize provider resolution explicitly"
        );
        assert!(!result.to_string().contains("fake-private-key"));
    }
}
