//! Read the selected Torrentio catalog without resolving or enqueuing streams.
use super::{status, torrentio_registry as registry};
use crate::torrentio::SERVICES;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use regex::Regex;
use reqwest::Url;
use serde_json::{Value, json};
use std::{collections::HashMap, io::Read, path::Path, sync::LazyLock};
use tokio_util::sync::CancellationToken;

const OPERATION: &str = "torrentio_streams";
const MAX_BODY: usize = 8 * 1024 * 1024;
const REQUEST_FAILED: &str = "Torrentio request failed; check connectivity and local configuration";
const QUOTE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');
static MOVIE_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(?:tt[0-9]+|kitsu:[0-9]+(?::[0-9]+)?)\z").unwrap());
static SERIES_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A(?:tt[0-9]+:[0-9]+:[0-9]+|kitsu:[0-9]+(?::[0-9]+)?)\z").unwrap()
});
static CACHE_LABEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[[^\]]+\+\]").unwrap());
static SIZE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"💾\s*([0-9]+)(?:\.([0-9]{1,2}))?\s*(B|kB|MB|GB|TB)\b").unwrap());
static SEEDERS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"👤\s*([0-9]+)\b").unwrap());

pub(super) async fn discover_indexers(
    mut args: Value,
    profile: Option<&Path>,
    cancel: &CancellationToken,
) -> Value {
    let indexers = args.as_object_mut().expect("validated arguments").remove("indexers");
    let Some(indexers) = indexers else {
        unreachable!("combined discovery requires indexers");
    };
    let Some(names) = indexers.as_array().filter(|items| {
        (1..=2).contains(&items.len()) && items.iter().all(|item| {
            matches!(item.as_str(), Some("torrentio" | "torrentsdb"))
        }) && (items.len() == 1 || items[0] != items[1])
    }) else {
        return registry::response(OPERATION, Err(registry::invalid("Choose distinct indexers: torrentio, torrentsdb")));
    };
    let (Ok((media_type, id)), Ok(limit)) = (catalog_identity(&args), limit(&args)) else {
        return registry::response(OPERATION, Err(registry::invalid("Supply a valid catalog ID and limit")));
    };
    let selected = |name: &str| names.iter().any(|value| value == name);
    if !selected("torrentio") && !args["providers"].is_null() {
        return registry::response(OPERATION, Err(registry::invalid("providers only applies to Torrentio")));
    }
    let torrentsdb = async {
        if !selected("torrentsdb") {
            return None;
        }
        Some(discover_public_db(media_type, id, limit, cancel).await)
    };
    let torrentio = async {
        if !selected("torrentio") {
            return None;
        }
        Some(discover(args.clone(), true, profile, cancel).await)
    };
    let (torrentio, torrentsdb) = tokio::join!(torrentio, torrentsdb);
    if cancel.is_cancelled() {
        return json!({"state":"cancelled"});
    }
    merge_indexers(media_type, id, [("torrentio", torrentio), ("torrentsdb", torrentsdb)])
}

async fn discover_public_db(
    media_type: &str, id: &str, limit: usize, cancel: &CancellationToken,
) -> Value {
    let route = if media_type == "anime" { "series" } else { media_type };
    let mut url = Url::parse("https://torrentsdb.com/").expect("fixed indexer");
    url.set_path(&format!("/stream/{route}/{id}.json"));
    let plan = Discovery { url, media_type: media_type.into(), identifier: id.into(), limit };
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => return json!({"state":"cancelled"}),
        result = fetch(plan.url.clone()) => result,
    };
    match result {
        Ok((200, bytes)) => {
            let token = cancel.clone();
            tokio::task::spawn_blocking(move || {
                let mut body: Value = serde_json::from_slice(&bytes)
                    .map_err(|_| registry::network("Invalid TorrentsDB response"))?;
                if let Some(rows) = body["streams"].as_array_mut() {
                    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
                        // Public TorrentsDB only supplies P2P. Never register its resolver URLs.
                        if row.get("url").is_some_and(|url| !url.is_null() && url != "") {
                            row.remove("url");
                            row.remove("infoHash");
                        } else if !row.contains_key("fileIdx") && let Some(index) = row.remove("fileIndex") {
                            row.insert("fileIdx".into(), index);
                        }
                    }
                }
                plan.parse(body, true, &token)
            }).await.ok().and_then(Result::ok)
                .unwrap_or_else(|| json!({"state":"failed","error":{"code":"invalid_catalog"}}))
        }
        Ok((status, _)) => json!({"state":"failed","error":{"code":"indexer_http_error","http_status":status}}),
        Err(_) => json!({"state":"failed","error":{"code":"indexer_unavailable"}}),
    }
}

fn merge_indexers(
    media_type: &str,
    id: &str,
    inputs: [(&str, Option<Value>); 2],
) -> Value {
    let mut indexers = serde_json::Map::new();
    let mut observations = HashMap::<(String, u64), Vec<Value>>::new();
    let mut rows = Vec::new();
    let mut skipped = 0;
    let mut total = 0;
    let mut completed = 0;
    for (indexer, response) in inputs {
        let Some(mut response) = response else { continue };
        total += response["total"].as_u64().unwrap_or(0);
        skipped += response["skipped"].as_u64().unwrap_or(0);
        indexers.insert(indexer.into(), json!({
            "state":response["state"],"total":response["total"],"skipped":response["skipped"],
            "error":response["error"]
        }));
        if response["state"] != "completed" {
            continue;
        }
        completed += 1;
        let Value::Array(candidates) = response["streams"].take() else { continue };
        for (position, candidate) in candidates.into_iter().enumerate() {
            let stream = &candidate["stream"];
            let source = json!({"indexer":indexer,"transport":stream["transport"],
                "service":stream["service"],"cache_status":stream["cache_status"]});
            let key = exact_file(stream);
            if let Some(key) = key.as_ref() {
                let sources = observations.entry(key.clone()).or_default();
                if !sources.contains(&source) {
                    sources.push(source.clone());
                }
            }
            rows.push((position, candidate, key, source));
        }
    }
    // Keep distinct delivery methods for the same exact file. Collapse repeated
    // public listings only when their hash and file index both agree.
    let mut public_files = std::collections::HashSet::new();
    // Interleave the indexers' original ordering before the display limit.
    rows.sort_by_key(|row| row.0);
    let streams = rows.into_iter().filter_map(|(_, mut candidate, key, source)| {
        let stream = &mut candidate["stream"];
        if let Some(key) = key {
            if stream["transport"] == "p2p" && !public_files.insert(key.clone()) {
                return None;
            }
            stream["sources"] = json!(observations[&key]);
        } else {
            stream["sources"] = json!([source]);
        }
        Some(candidate)
    }).collect::<Vec<_>>();
    let partial = completed > 0 && completed < indexers.len();
    json!({"state":if completed > 0 {"completed"} else {"failed"},"partial":partial,
        "media_type":media_type,"id":id,"total":total,"skipped":skipped,"indexers":indexers,
        "merged_count":streams.len(),"streams":streams,
        "error":if completed == 0 {json!({"code":"all_indexers_failed"})} else {Value::Null}})
}

pub(super) fn combined_metadata(data: &Value, metadata: &mut Value) {
    if let Some(indexers) = data.get("indexers") {
        metadata["indexers"] = indexers.clone();
        metadata["partial"] = data["partial"].clone();
        metadata["merged_count"] = data["merged_count"].clone();
    }
}

fn exact_file(stream: &Value) -> Option<(String, u64)> {
    Some((stream["info_hash_v1"].as_str()?.to_owned(), stream["file_index"].as_u64()?))
}

pub(super) async fn discover(
    arguments: Value,
    filtered: bool,
    profile: Option<&Path>,
    cancel: &CancellationToken,
) -> Value {
    let profile = profile.map(Path::to_path_buf);
    let plan = tokio::task::spawn_blocking(move || {
        let profile = profile
            .or_else(status::config_directory)
            .ok_or_else(registry::io_error)?;
        Discovery::prepare(&arguments, &profile)
    });
    let plan = tokio::select! {
        biased;
        _ = cancel.cancelled() => return json!({"state":"cancelled"}),
        plan = plan => match plan {
            Ok(Ok(plan)) => plan,
            Ok(Err(error)) => return registry::response(OPERATION, Err(error)),
            Err(_) => return registry::response(OPERATION, Err(registry::io_error())),
        },
    };
    let reply = tokio::select! {
        biased;
        _ = cancel.cancelled() => return json!({"state":"cancelled"}),
        reply = fetch(plan.url.clone()) => reply,
    };
    let bytes = match reply {
        Ok((200, body)) => body,
        Ok((status, _)) => {
            return registry::response(
                OPERATION,
                Ok(json!({
                    "state":"failed","error":{"code":"TorrentioError","message":format!("Torrentio returned HTTP {status}")}
                })),
            );
        }
        Err(error) => return registry::response(OPERATION, Err(error)),
    };
    let signal = cancel.clone();
    let parsed = tokio::task::spawn_blocking(move || {
        let body = serde_json::from_slice(&bytes).map_err(|_| registry::network(REQUEST_FAILED))?;
        plan.parse(body, filtered, &signal)
    });
    tokio::select! {
        biased;
        _ = cancel.cancelled() => json!({"state":"cancelled"}),
        result = parsed => registry::response(OPERATION, result.unwrap_or_else(|_| Err(registry::io_error()))),
    }
}

pub(super) fn limit(arguments: &Value) -> registry::RegistryResult<usize> {
    match arguments.get("limit") {
        None => Ok(30),
        Some(value) => value
            .as_u64()
            .filter(|n| (1..=200).contains(n))
            .map(|n| n as usize)
            .ok_or(registry::invalid("limit must be 1..200")),
    }
}

pub(super) struct Discovery {
    url: Url,
    media_type: String,
    identifier: String,
    limit: usize,
}

impl Discovery {
    pub(super) fn prepare(args: &Value, profile: &Path) -> registry::RegistryResult<Self> {
        let fields = [
            "schema_version",
            "operation",
            "media_type",
            "id",
            "limit",
            "providers",
        ];
        if !args
            .as_object()
            .is_some_and(|obj| obj.keys().all(|key| fields.contains(&key.as_str())))
        {
            return Err(registry::invalid("Unknown torrentio_streams fields"));
        }
        let (media_type, identifier) = catalog_identity(args)?;
        let limit = limit(args)?;
        let url = discovery_url(
            &manifest(profile)?,
            media_type,
            identifier,
            &args["providers"],
        )?;
        Ok(Self {
            url,
            media_type: media_type.into(),
            identifier: identifier.into(),
            limit,
        })
    }

    pub(super) fn parse(
        &self,
        body: Value,
        filtered: bool,
        cancel: &CancellationToken,
    ) -> registry::RegistryResult<Value> {
        let values = body["streams"]
            .as_array()
            .ok_or(registry::network("Torrentio returned no valid stream list"))?;
        let mut records = Vec::new();
        let mut skipped = 0usize;
        for raw in values {
            if cancel.is_cancelled() {
                return Ok(json!({"state":"cancelled"}));
            }
            if let Some(mut record) = stream_record(raw) {
                if !filtered && records.len() == self.limit {
                    continue;
                }
                record["stream"]["media_type"] = json!(self.media_type);
                record["stream"]["catalog_id"] = json!(self.identifier);
                records.push(record);
                if records.len() > 20000 {
                    return Err(registry::network("Torrentio candidate count exceeds 20000"));
                }
            } else {
                skipped += 1;
            }
        }
        Ok(json!({
            "state": if !values.is_empty() && records.is_empty() {"failed"} else {"completed"},
            "media_type": self.media_type, "id": self.identifier, "returned": records.len(),
            "total": values.len(), "skipped": skipped, "limited": values.len() - skipped > records.len(),
            "streams": records, "verified_streams":false
        }))
    }
}

fn catalog_identity(args: &Value) -> registry::RegistryResult<(&str, &str)> {
    let kind = args["media_type"].as_str().filter(|kind| ["movie", "series", "anime"].contains(kind));
    let (Some(kind), Some(id)) = (kind, args["id"].as_str()) else {
        return Err(registry::invalid("Supply media_type and an exact IMDb or Kitsu id"));
    };
    let pattern = if kind == "movie" { &*MOVIE_ID } else { &*SERIES_ID };
    if !pattern.is_match(id) || id.len() > 1024 {
        return Err(registry::invalid("Use tt123 for a movie, tt123:season:episode for a series, or kitsu:123[:episode] for anime"));
    }
    Ok((kind, id))
}

fn read_config(path: &Path) -> registry::RegistryResult<Value> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(json!({})),
        Err(_) => return Err(registry::io_error()),
    };
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| registry::io_error())?;
    if bytes.len() > 1024 * 1024 {
        return Err(registry::io_error());
    }
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
        .map_err(|_| registry::io_error())
}

fn manifest(profile: &Path) -> registry::RegistryResult<String> {
    let config = read_config(&profile.join("torrentio.json"))?;
    match &config["manifest_url"] {
        Value::String(url) if !url.is_empty() => return Ok(url.clone()),
        Value::Null | Value::String(_) => {}
        _ => return Err(registry::invalid("Invalid Torrentio URL")),
    }
    let config = read_config(&profile.join("debrid.json"))?;
    let legacy;
    let (service, key) = if config.as_object().is_some_and(|object| object.is_empty()) {
        legacy = read_config(&profile.join("realdebrid.json"))?;
        ("realdebrid", legacy["api_key"].as_str())
    } else {
        let service = config["default_service"].as_str().unwrap_or("none");
        (service, config["services"][service]["api_key"].as_str())
    };
    let host = registry::HOST;
    if let Some(key) = key.filter(|value| !value.is_empty() && SERVICES.contains(&service)) {
        return Ok(format!(
            "https://{host}/{service}={}/manifest.json",
            utf8_percent_encode(key, QUOTE)
        ));
    }
    Ok(format!("https://{host}/manifest.json"))
}

fn discovery_url(
    manifest: &str,
    media_type: &str,
    id: &str,
    providers: &Value,
) -> registry::RegistryResult<Url> {
    let mut url = registry::addon_url(manifest)?;
    let prefix = url
        .path()
        .strip_suffix("/manifest.json")
        .ok_or(registry::invalid(
            "Configure a Torrentio manifest.json URL locally",
        ))?;
    let path = if providers.is_null() {
        format!("{prefix}/stream/{media_type}/{id}.json")
    } else {
        let error = registry::invalid("providers must contain explicit Torrentio source IDs");
        let values = providers
            .as_array()
            .filter(|items| !items.is_empty() && items.len() <= 32)
            .ok_or(error)?;
        let mut requested = Vec::new();
        for value in values {
            let source = value
                .as_str()
                .filter(|s| {
                    !s.is_empty()
                        && s.len() <= 32
                        && s.bytes()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                })
                .ok_or(error)?;
            if !requested.contains(&source) {
                requested.push(source);
            }
        }
        let mut settings = prefix
            .trim_start_matches('/')
            .split('|')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();
        if let Some(configured) = settings
            .iter()
            .find_map(|setting| setting.strip_prefix("providers="))
        {
            let configured = percent_decode_str(configured).decode_utf8_lossy();
            if requested
                .iter()
                .any(|source| !configured.split(',').any(|enabled| enabled == *source))
            {
                return Err(registry::invalid(
                    "Requested providers exceed the sources enabled in your Torrentio manifest",
                ));
            }
        }
        settings.retain(|setting| !setting.starts_with("providers="));
        let subset = format!("providers={}", requested.join(","));
        settings.push(&subset);
        format!("/{}/stream/{media_type}/{id}.json", settings.join("|"))
    };
    url.set_path(&path);
    Ok(url)
}

async fn fetch(url: Url) -> registry::RegistryResult<(u16, Vec<u8>)> {
    let mut reply = registry::client()?
        .get(url)
        .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|_| registry::network(REQUEST_FAILED))?;
    if reply.status().as_u16() != 200 {
        return Ok((reply.status().as_u16(), Vec::new()));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = reply
        .chunk()
        .await
        .map_err(|_| registry::network(REQUEST_FAILED))?
    {
        if bytes.len() + chunk.len() > MAX_BODY {
            return Err(registry::network("Torrentio response exceeds 8 MiB"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((200, bytes))
}

fn hex_hash(value: &Value, length: usize) -> Option<String> {
    value
        .as_str()
        .filter(|s| s.len() == length && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
}

fn file_index(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| {
            let s = value.as_str()?;
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let s = s.trim_start_matches('0');
            if s.is_empty() {
                Some(0)
            } else {
                s.parse().ok()
            }
        })
        .filter(|index| *index <= 1_000_000)
}

fn text_claim(value: Option<&Value>, cap: usize) -> String {
    match value {
        None => String::new(),
        Some(Value::String(s)) => s.chars().take(cap).collect(),
        Some(Value::Null) => "None".into(),
        Some(Value::Bool(value)) => if *value { "True" } else { "False" }.into(),
        Some(value) => value.to_string().chars().take(cap).collect(),
    }
}

fn stream_record(raw: &Value) -> Option<Value> {
    let raw = raw.as_object()?;
    let name = text_claim(raw.get("name"), 500);
    let title = text_claim(raw.get("title"), 8192);
    let hints = raw.get("behaviorHints").unwrap_or(&Value::Null);
    let claim_filename = hints
        .get("filename")
        .filter(|value| value.as_str().is_some_and(|s| !s.is_empty()));
    let filename = claim_filename.map(|value| text_claim(Some(value), 8192));
    let url = raw
        .get("url")
        .filter(|value| !value.is_null() && value.as_str() != Some(""));
    let (hash, index, service, transport) = if let Some(url) = url {
        let parsed = registry::addon_url(url.as_str()?).ok()?;
        let parts = parsed.path().split('/').collect::<Vec<_>>();
        if parts.len() < 8 || parts[1] != "resolve" || !SERVICES.contains(&parts[2]) {
            return None;
        }
        (
            hex_hash(&json!(parts[4]), 40)?,
            json!(parts[6]),
            Some(parts[2].to_owned()),
            "debrid",
        )
    } else {
        (
            hex_hash(raw.get("infoHash")?, 40)?,
            raw.get("fileIdx").cloned().unwrap_or(Value::Null),
            None,
            "p2p",
        )
    };
    let index = if index.is_null() || matches!(index.as_str(), Some("null" | "undefined")) {
        None
    } else {
        Some(file_index(&index)?)
    };
    let sidecar = sidecars(raw.get("subtitles").unwrap_or(&Value::Null), &hash);
    let mut stream = json!({
        "name":name, "title":title, "evidence_source":"torrentio_claims",
        "cache_status":if url.is_some() && CACHE_LABEL.is_match(&name) {"claimed_cached"} else {"unknown"},
        "filename":filename,"size_scope":"stream_file_claim","service":service,"transport":transport,
        "resolution_may_enqueue":url.is_some(),"info_hash_v1":hash,"file_index":index,
        "reference":magnet(&hash),"sidecar_subtitles":sidecar,
        "sidecar_subtitles_status":if sidecar.is_empty() {"not_reported"} else {"reported"}
    });
    let mut identity = json!({"evidence_source":"torrentio_claims"});
    if let Some(filename) = filename {
        identity["filename"] = json!(filename);
    }
    if let Some(size) = hints["videoSize"].as_u64().filter(|size| *size > 0) {
        stream["size_bytes"] = json!(size);
        stream["size_evidence"] = json!("torrentio_video_size_claim");
        identity["size_bytes"] = json!(size);
    } else if let Some((min, max)) = size_interval(&title) {
        stream["size_bytes_range"] = json!({"min":min,"max":max});
        stream["size_evidence"] = json!("torrentio_display_rounded_binary");
    }
    if let Some(seeders) = SEEDERS
        .captures(&title)
        .and_then(|m| m[1].parse::<u64>().ok())
    {
        stream["seeders"] = json!(seeders);
    }
    if let Some(hash) = hex_hash(&hints["videoHash"], 16) {
        identity["opensubtitles_hash"] = json!(hash);
    }
    stream["video_identity"] = identity;
    if let Some(group) = hints["bingeGroup"]
        .as_str()
        .filter(|s| !s.is_empty() && s.chars().count() <= 1024 && !s.bytes().any(|b| b < 32))
    {
        stream["binge_group"] = json!(group);
    }
    Some(json!({"stream":stream,"url":url}))
}

fn size_interval(title: &str) -> Option<(u64, u64)> {
    let fields = SIZE.captures(title)?;
    let whole = fields[1].parse::<u128>().ok()?;
    let fraction = match fields.get(2).map(|m| m.as_str()) {
        Some(value) if value.len() == 1 => value.parse::<u128>().ok()? * 10,
        Some(value) => value.parse().ok()?,
        None => 0,
    };
    let hundredths = whole.checked_mul(100)?.checked_add(fraction)?;
    let power = ["B", "kB", "MB", "GB", "TB"]
        .iter()
        .position(|unit| *unit == &fields[3])?;
    let (min, max) = if power == 0 {
        (hundredths / 100, hundredths.div_ceil(100))
    } else {
        let unit = 1024u128.pow(power as u32);
        let twice = hundredths.checked_mul(2)?;
        (
            twice.saturating_sub(1).checked_mul(unit)? / 200,
            twice.checked_add(1)?.checked_mul(unit)?.div_ceil(200),
        )
    };
    Some((min.try_into().ok()?, max.try_into().ok()?))
}

fn magnet(hash: &str) -> Value {
    json!({"kind":"magnet","uri":format!("magnet:?xt=urn:btih:{hash}"),"info_hash_v1":hash})
}

fn sidecars(raw: &Value, video_hash: &str) -> Vec<Value> {
    raw.as_array().into_iter().flatten().take(256).filter_map(|item| {
        let (hash, index, title) = match item.get("url") {
            Some(Value::String(url)) if !url.is_empty() => {
                if !url.starts_with("http://") || url.bytes().any(|b| b < 32) { return None; }
                let parsed = Url::parse(url).ok()?;
                if !matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) || parsed.port() != Some(11470)
                    || !parsed.username().is_empty() || parsed.password().is_some() || parsed.query().is_some() || parsed.fragment().is_some() {
                    return None;
                }
                let parts = parsed.path().trim_matches('/').split('/').collect::<Vec<_>>();
                if parts.len() != 3 { return None; }
                (parts[0].to_owned(), file_index(&json!(parts[1]))?, percent_decode_str(parts[2]).decode_utf8_lossy().into_owned())
            }
            None | Some(Value::Null | Value::String(_)) =>
                (item["infoHash"].as_str()?.to_owned(), file_index(&item["fileIndex"])?, item["title"].as_str()?.to_owned()),
            _ => return None,
        };
        if !hash.eq_ignore_ascii_case(video_hash) || title.is_empty() || title.chars().count() > 4096 || title.bytes().any(|byte| byte < 32) {
            return None;
        }
        let extension = title.rsplit('.').next()?.to_ascii_lowercase();
        if !["srt", "ass", "ssa", "vtt"].contains(&extension.as_str()) {
            return None;
        }
        let language = item["lang"].as_str().filter(|s| (2..=3).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphabetic()))
            .map(str::to_ascii_lowercase);
        Some(json!({"file_id":index,"filename":title,"format":extension,"language":language,
            "language_evidence":"torrentio_filename_inference","timing_status":"unknown","reference":magnet(video_hash)}))
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn combined_catalog_preserves_exact_provenance_and_separate_files() {
        let profile = tempfile::tempdir().unwrap();
        let plan = Discovery::prepare(&json!({"media_type":"movie","id":"tt123","limit":1}), profile.path()).unwrap();
        let hash = "a".repeat(40);
        let parse = |streams| plan.parse(json!({"streams":streams}), true, &CancellationToken::new()).unwrap();
        let first = parse(json!([
            {"title":"First","infoHash":hash,"fileIdx":0},
            {"title":"Pack without index","infoHash":hash}
        ]));
        let second = parse(json!([
            {"title":"Same file","infoHash":hash,"fileIdx":0},
            {"title":"Different file","infoHash":hash,"fileIdx":1},
            {"title":"Other unindexed listing","infoHash":hash}
        ]));
        let combined = merge_indexers("movie","tt123",[("torrentio",Some(first)),("torrentsdb",Some(second))]);
        let rows = combined["streams"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0]["stream"]["sources"][0]["indexer"], "torrentio");
        assert_eq!(rows[0]["stream"]["sources"][1]["indexer"], "torrentsdb");
        assert_eq!(rows[0]["stream"]["sources"][1]["cache_status"], "unknown");
        assert_eq!(rows[2]["stream"]["file_index"], 1);
        assert_eq!(rows[2]["stream"]["sources"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn an_indexer_error_preserves_the_other_catalog() {
        let combined = merge_indexers("movie","tt123",[
            ("torrentio",Some(json!({"state":"failed","error":{"code":"fixture"}}))),
            ("torrentsdb",Some(json!({"state":"completed","streams":[]})))
        ]);
        assert_eq!(combined["state"], "completed");
        assert_eq!(combined["partial"], true);
        assert_eq!(combined["indexers"]["torrentio"]["error"]["code"], "fixture");
    }

    #[test]
    fn matches_python_stream_records() {
        let cases: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/torrentio-discovery.json"
        ))
        .unwrap();
        for (index, pair) in cases.as_array().unwrap().iter().enumerate() {
            assert_eq!(
                stream_record(&pair["input"]).unwrap_or(Value::Null),
                pair["expected"],
                "fixture {index}"
            );
        }
    }

    #[test]
    fn keeps_manifest_settings_and_limits_sources_before_requesting() {
        let profile = tempfile::tempdir().unwrap();
        let args = json!({"media_type":"anime","id":"kitsu:123:1","providers":["nyaasi","nyaasi","animetosho"]});
        std::fs::write(profile.path().join("torrentio.json"), b"\xef\xbb\xbf{\"manifest_url\":\"https://torrentio.strem.fun/sort=qualitysize|providers=nyaasi%2Canimetosho|torbox=fixture%2Fkey%7C2/manifest.json\"}").unwrap();
        let plan = Discovery::prepare(&args, profile.path()).unwrap();
        assert_eq!(
            plan.url.path(),
            "/sort=qualitysize|torbox=fixture%2Fkey%7C2|providers=nyaasi,animetosho/stream/anime/kitsu:123:1.json"
        );
        let mut denied = args.clone();
        denied["providers"] = json!(["notenabled"]);
        let Err(error) = Discovery::prepare(&denied, profile.path()) else {
            panic!("sources must be scoped")
        };
        assert_eq!(
            error.1,
            "Requested providers exceed the sources enabled in your Torrentio manifest"
        );

        std::fs::remove_file(profile.path().join("torrentio.json")).unwrap();
        std::fs::write(
            profile.path().join("realdebrid.json"),
            br#"{"api_key":"fixture/|?&~"}"#,
        )
        .unwrap();
        let plan = Discovery::prepare(&json!({"media_type":"movie", "id":"tt123"}), profile.path())
            .unwrap();
        assert_eq!(
            plan.url.path(),
            "/realdebrid=fixture%2F%7C%3F%26~/stream/movie/tt123.json"
        );
        std::fs::write(
            profile.path().join("debrid.json"),
            br#"{"default_service":"torbox","services":{"torbox":{"api_key":"fixture-token"}}}"#,
        )
        .unwrap();
        let plan = Discovery::prepare(
            &json!({"media_type":"series", "id":"tt123:2:1"}),
            profile.path(),
        )
        .unwrap();
        assert_eq!(
            plan.url.path(),
            "/torbox=fixture-token/stream/series/tt123:2:1.json"
        );
    }

    #[test]
    fn keeps_failed_empty_and_limited_states() {
        let profile = tempfile::tempdir().unwrap();
        let plan = Discovery::prepare(
            &json!({"media_type":"movie","id":"tt123","limit":1}),
            profile.path(),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let invalid = plan.parse(json!({"streams":[{}]}), false, &cancel).unwrap();
        assert_eq!(invalid["state"], "failed");
        assert_eq!(invalid["skipped"], 1);
        let empty = plan.parse(json!({"streams":[]}), false, &cancel).unwrap();
        assert_eq!(empty["state"], "completed");
        let stream = json!({"infoHash":"a".repeat(40)});
        let body = json!({"streams":[stream,stream,{}]});
        let limited = plan.parse(body.clone(), false, &cancel).unwrap();
        assert_eq!(
            (limited["total"].as_u64(), limited["returned"].as_u64()),
            (Some(3), Some(1))
        );
        assert_eq!(limited["limited"], true);
        let unfiltered_candidates = plan.parse(body, true, &cancel).unwrap();
        assert_eq!(unfiltered_candidates["returned"], 2);
        assert_eq!(
            unfiltered_candidates["streams"][1]["stream"]["catalog_id"],
            "tt123"
        );
    }

    #[tokio::test]
    async fn http_reads_only_limited_catalog_and_never_follows_redirects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let body = br#"{"streams":[]}"#;
            for path in ["/ok", "/redirect", "/large"] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                }
                assert!(request.starts_with(format!("GET {path} HTTP/1.1\r\n").as_bytes()));
                let response = match path {
                    "/ok" => format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    ),
                    "/redirect" => format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{address}/must-not-fetch\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                    ),
                    _ => format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                        MAX_BODY + 1
                    ),
                };
                socket.write_all(response.as_bytes()).await.unwrap();
                if path == "/ok" {
                    socket.write_all(body).await.unwrap();
                } else if path == "/large" {
                    let _ = socket.write_all(&vec![b'x'; MAX_BODY + 1]).await;
                }
            }
        });
        let url = |path| Url::parse(&format!("http://{address}{path}")).unwrap();
        assert_eq!(
            fetch(url("/ok")).await.unwrap(),
            (200, br#"{"streams":[]}"#.to_vec())
        );
        assert_eq!(fetch(url("/redirect")).await.unwrap(), (302, Vec::new()));
        assert_eq!(
            fetch(url("/large")).await.unwrap_err().1,
            "Torrentio response exceeds 8 MiB"
        );
        server.await.unwrap();
    }
}
