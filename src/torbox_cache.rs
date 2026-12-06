//! Check provider cache for candidates the agent already found.
use crate::{
    TorrentReference,
    provider_library::{authorization, http_client, is_v1_hash, response_data},
    reference::{info_hash_in_url, parse_reference},
};
use reqwest::{Client, header::HeaderValue};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use tokio_util::sync::CancellationToken;

const ENDPOINT: &str = "https://api.torbox.app/v1/api/torrents/checkcached";
const MAX_CANDIDATES: usize = 80;
type Error = &'static str;
type Sizes = HashMap<String, Option<u64>>;

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CacheMode {
    Prefer,
    Only,
    Off,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CacheService {
    Torbox,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchCache {
    #[serde(rename = "service")]
    _service: CacheService,
    pub(crate) mode: CacheMode,
}

pub(crate) fn search_schema() -> Value {
    json!({"type":"object","properties":{
        "service":{"type":"string","enum":["torbox"]},
        "mode":{"type":"string","enum":["prefer","only","off"],
            "description":"Prefer puts TorBox cache hits first, only returns hits, off skips lookup. Omitted cache uses prefer when TorBox is configured."}
    },"required":["service","mode"],"additionalProperties":false})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    candidates: Vec<Candidate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    #[serde(alias = "result_index", alias = "search_result_index")]
    index: u32,
    reference: Option<Reference>,
    info_hash_v1: Option<String>,
    #[serde(rename = "title")]
    _title: Option<String>,
}

#[derive(Deserialize)]
struct Reference {
    kind: String,
    uri: String,
}

impl Candidate {
    fn hash(&self) -> Result<Option<String>, Error> {
        let supplied = |hash: &str| {
            is_v1_hash(hash).then(|| hash.to_ascii_lowercase())
                .ok_or("provide_one_valid_torrent_reference_or_hash")
        };
        match (&self.reference, &self.info_hash_v1) {
            (None, Some(hash)) => supplied(hash).map(Some),
            (Some(reference), documented_hash) => {
                let observed = reference.hash()?;
                if let Some(hash) = documented_hash
                    && observed.as_ref() != Some(&supplied(hash)?)
                {
                    return Err("cache_candidate_hash_mismatch");
                }
                Ok(observed)
            }
            _ => Err("provide_one_valid_torrent_reference_or_hash"),
        }
    }
}

impl Reference {
    fn hash(&self) -> Result<Option<String>, Error> {
        match parse_reference(&self.uri, "").map_err(|_| "invalid_torrent_reference")? {
            TorrentReference::Magnet { info_hash_v1, .. } if self.kind == "magnet" => Ok(info_hash_v1),
            TorrentReference::Http { .. } if self.kind == "http" => Ok(info_hash_in_url(&self.uri)),
            _ => Err("invalid_torrent_reference"),
        }
    }
}

pub(crate) fn reference_hash(reference: &Value) -> Option<String> {
    serde_json::from_value::<Reference>(reference.clone()).ok()?.hash().ok().flatten()
}

fn validate(request: &Request) -> Result<Vec<Option<String>>, Error> {
    if !(1..=MAX_CANDIDATES).contains(&request.candidates.len()) {
        return Err("invalid_cache_candidate_count");
    }
    let mut indices = HashSet::new();
    request
        .candidates
        .iter()
        .map(|candidate| {
            if !indices.insert(candidate.index) {
                return Err("duplicate_candidate_index");
            }
            candidate.hash()
        })
        .collect()
}

fn provider_sizes(
    data: Value,
    requested: &HashSet<&str>,
) -> Result<HashMap<String, Option<u64>>, Error> {
    let normalize_size = |v: &Value| {
        v.as_u64().or_else(|| {
            v.as_f64()
                .filter(|n| (0.0..=9_007_199_254_740_991.0).contains(n) && n.fract() == 0.0)
                .map(|n| n as u64)
        })
    };
    let mut matches = HashMap::new();
    let mut insert = |hash: &str, row: &Value| -> Result<(), Error> {
        let key = hash.to_ascii_lowercase();
        if !requested.contains(key.as_str())
            || !row.is_object()
            || matches.insert(key, normalize_size(&row["size"])).is_some()
        {
            return Err("provider_response_invalid");
        }
        Ok(())
    };
    match data {
        Value::Object(rows) => {
            for (hash, row) in rows {
                insert(&hash, &row)?;
            }
        }
        Value::Array(rows) => {
            for row in rows {
                insert(
                    row["hash"].as_str().ok_or("provider_response_invalid")?,
                    &row,
                )?;
            }
        }
        _ => return Err("provider_response_invalid"),
    }
    Ok(matches)
}

async fn get_sizes(
    client: &Client,
    endpoint: &str,
    auth: HeaderValue,
    hashes: &HashSet<&str>,
) -> Result<HashMap<String, Option<u64>>, Error> {
    let mut sorted: Vec<_> = hashes.iter().copied().collect();
    sorted.sort_unstable();
    let request = client
        .get(endpoint)
        .header(reqwest::header::AUTHORIZATION, auth)
        .query(&[
            ("hash", sorted.join(",").as_str()),
            ("format", "object"),
            ("list_files", "false"),
        ]);
    provider_sizes(response_data(request).await?, hashes)
}

fn report(
    request: &Request,
    hashes: &[Option<String>],
    matches: Result<HashMap<String, Option<u64>>, Error>,
) -> Value {
    let results: Vec<_> = request
        .candidates
        .iter()
        .zip(hashes)
        .map(|(candidate, hash)| {
            let (status, size) = match (hash, &matches) {
                (None, _) => ("not_checkable", None),
                (_, Err(_)) => ("unknown", None),
                (Some(hash), Ok(cached)) => match cached.get(hash) {
                    Some(size) => ("cached", *size),
                    None => ("not_cached", None),
                },
            };
            let mut row = json!({"index":candidate.index,"cache_status":status});
            if let Some(size) = size {
                row["size_bytes"] = json!(size);
            }
            row
        })
        .collect();
    let error = matches.err();
    json!({
        "schema_version":1,"state": if error.is_some() {"failed"}
            else if hashes.iter().any(Option::is_none) {"partial"} else {"completed"},
        "service":"torbox","evidence_source":"torbox_checkcached","results":results,
        "error":error,"cloud_download_started":false,"links_generated":false,
        "note":"Availability for submitted torrent candidates at check time. not_checkable means no known v1 hash. unknown means lookup failed. This does not indicate account membership or verified media quality."
    })
}

pub(crate) async fn enrich_search(
    report: &mut Value,
    option: Option<SearchCache>,
    cancel: CancellationToken,
) {
    let mode = option.map_or(CacheMode::Prefer, |value| value.mode);
    if mode == CacheMode::Off || cancel.is_cancelled() && option.is_none() {
        return;
    }
    let Some(results) = report["results"].as_array_mut() else {
        return;
    };
    let auth = if cancel.is_cancelled() {
        Err("cancelled")
    } else {
        authorization().await
    };
    if option.is_none() && matches!(auth, Err("torbox_not_configured")) {
        return;
    }
    let hashes: Vec<_> = results
        .iter()
        .take(MAX_CANDIDATES)
        .map(|row| reference_hash(&row["reference"]))
        .collect();
    let unique: HashSet<_> = hashes.iter().filter_map(Option::as_deref).collect();
    let check = async {
        if unique.is_empty() {
            return Ok(HashMap::new());
        }
        get_sizes(http_client()?, ENDPOINT, auth?, &unique).await
    };
    let sizes = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("cancelled"),
        value = check => value,
    };
    annotate_search(report, mode, &hashes, sizes);
}

fn annotate_search(
    report: &mut Value,
    mode: CacheMode,
    hashes: &[Option<String>],
    sizes: Result<Sizes, Error>,
) {
    let results = report["results"].as_array_mut().unwrap();
    let total = results.len();
    let mut hits = 0;
    let mut unavailable = 0;
    for (index, row) in results.iter_mut().enumerate() {
        let (status, bytes) = match (hashes.get(index), &sizes) {
            (None, _) => ("not_checked", None),
            (Some(None), _) => ("not_checkable", None),
            (Some(Some(_)), Err(_)) => ("unknown", None),
            (Some(Some(hash)), Ok(cached)) => match cached.get(hash) {
                Some(size) => ("cached", *size),
                None => ("not_cached", None),
            },
        };
        hits += usize::from(status == "cached");
        unavailable += usize::from(!matches!(status, "cached" | "not_cached"));
        row["cache"] = json!({"service":"torbox","status":status,"size_bytes":bytes});
    }
    if mode == CacheMode::Only {
        results.retain(|row| row["cache"]["status"] == "cached");
    } else {
        results.sort_by_key(|row| {
            let eligibility = match row["eligibility"].as_str() {
                Some("eligible") => 0,
                Some("excluded") => 2,
                _ => 1,
            };
            (eligibility, row["cache"]["status"] != "cached")
        });
    }
    let partial = unavailable > 0;
    let error = sizes.err();
    if mode == CacheMode::Only && partial {
        report["partial"] = json!(true);
    }
    report["cache"] = json!({
        "service":"torbox","mode":if mode == CacheMode::Only {"only"} else {"prefer"},
        "state":if error.is_some() {"failed"} else if partial {"partial"} else {"completed"},
        "candidates_before_cache":total,"checked":total-unavailable,"cached":hits,"unverified":unavailable,"error":error,
    });
}

pub(crate) async fn call(args: Value, cancel: CancellationToken) -> Value {
    let invalid = |error| {
        json!({"schema_version":1,"state":"failed","service":"torbox","error":error,
        "cloud_download_started":false,"links_generated":false})
    };
    let request: Request = match serde_json::from_value(args) {
        Ok(request) => request,
        Err(_) => return invalid("invalid_cache_request"),
    };
    let hashes = match validate(&request) {
        Ok(hashes) => hashes,
        Err(error) => return invalid(error),
    };
    let unique: HashSet<_> = hashes.iter().filter_map(Option::as_deref).collect();
    if unique.is_empty() {
        return report(&request, &hashes, Ok(HashMap::new()));
    }
    let check =
        async { get_sizes(http_client()?, ENDPOINT, authorization().await?, &unique).await };
    let matches = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("cancelled"),
        result = check => result,
    };
    report(&request, &hashes, matches)
}

pub(crate) async fn annotate_streams(
    registration: &mut Value,
    profile: Option<&std::path::Path>,
    cancel: CancellationToken,
) {
    let Some(rows) = registration["streams"].as_array_mut() else { return };
    if rows.is_empty() {
        return;
    }
    let mut hashes = HashSet::new();
    for hash in rows.iter().filter_map(|row| row["stream"]["info_hash_v1"].as_str()) {
        if hashes.len() == MAX_CANDIDATES {
            break;
        }
        hashes.insert(hash.to_owned());
    }
    let unique = hashes.iter().map(String::as_str).collect();
    let matches = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("cancelled"),
        result = async {
            let auth = crate::provider_library::authorization_in(profile).await?;
            get_sizes(http_client()?, ENDPOINT, auth, &unique).await
        } => result,
    };
    let mut checked = 0;
    for row in rows {
        let hash = row["stream"]["info_hash_v1"].as_str().unwrap_or_default();
        let status = if hashes.contains(hash) {
            match &matches {
                Ok(cached) => {
                    checked += 1;
                    if cached.contains_key(hash) { "cached" } else { "not_cached" }
                }
                Err(_) => "unknown",
            }
        } else {
            "not_checked"
        };
        row["stream"]["torbox_cache"] = json!({
            "status":status,"scope":"torrent","evidence_source":"torbox_checkcached"
        });
    }
    registration["metadata"]["torbox_cache_check"] = json!({
        "checked_streams":checked,"requested_hashes":hashes.len(),"error":matches.err()
    });
}

pub(crate) fn schema() -> Value {
    let index = json!({"type":"integer","minimum":0,"maximum":u32::MAX});
    json!({"type":"object","properties":{
        "candidates":{"type":"array","minItems":1,"maxItems":MAX_CANDIDATES,"items":{
            "type":"object","properties":{
                "index":index,"result_index":index,"search_result_index":index,
                "title":{"type":"string","description":"Optional copied release label."},
                "reference":{"type":"object","properties":{
                    "kind":{"type":"string","enum":["magnet","http"]},"uri":{"type":"string","maxLength":32768}
                },"required":["kind","uri"],"description":"Use the exact reference from search. The tool extracts a v1 hash without resolving or fetching the link."},
                "info_hash_v1":{"type":"string","pattern":"^[0-9a-fA-F]{40}$","description":"Known v1 hash. When both are supplied, the reference must identify the same torrent."}
            },"description":"Give one index per candidate, unique within the request.",
            "oneOf":[{"required":["index"]},{"required":["result_index"]},{"required":["search_result_index"]}],
            "anyOf":[{"required":["reference"]},{"required":["info_hash_v1"]}],"additionalProperties":false
        }}},"required":["candidates"],"additionalProperties":false})
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[tokio::test]
    async fn checks_unique_hashes_only_and_preserves_candidate_indices() {
        let request: Request = serde_json::from_value(json!({"candidates":[
            {"search_result_index":9,"title":"Copied release","info_hash_v1":"0".repeat(40),
             "reference":{"kind":"magnet","uri":"magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&tr=https://tracker.invalid/"}},
            {"index":3,"info_hash_v1":"1".repeat(40)},
            {"index":2,"info_hash_v1":"0".repeat(40)},
            {"index":8,"reference":{"kind":"http","uri":"https://example.invalid/unknown.torrent"}}
        ]})).unwrap();
        let hashes = validate(&request).unwrap();
        let unique: HashSet<_> = hashes.iter().filter_map(Option::as_deref).collect();
        assert_eq!(unique.len(), 2);
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let endpoint = format!(
            "http://{}/v1/api/torrents/checkcached",
            listener.local_addr().unwrap()
        );
        let upstream = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            while !req.ends_with(b"\r\n\r\n") {
                let mut chunk = [0; 512];
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                req.extend_from_slice(&chunk[..n]);
            }
            let req = String::from_utf8(req).unwrap();
            let path = req
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            assert!(req.starts_with("GET /v1/api/torrents/checkcached?"));
            assert!(
                req.to_ascii_lowercase()
                    .contains("authorization: bearer fixture")
            );
            let url = url::Url::parse(&format!("http://localhost{path}")).unwrap();
            let query: HashMap<_, _> = url.query_pairs().collect();
            assert_eq!(
                query["hash"],
                format!("{},{}", "0".repeat(40), "1".repeat(40))
            );
            assert_eq!(query["format"], "object");
            assert_eq!(query["list_files"], "false");
            let body = json!({"success":true,"data":{("0".repeat(40)):{"size":123456,"name":"not forwarded"}}}).to_string();
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let matches = get_sizes(
            http_client().unwrap(),
            &endpoint,
            HeaderValue::from_static("Bearer fixture"),
            &unique,
        )
        .await;
        upstream.await.unwrap();
        let result = report(&request, &hashes, matches);
        assert_eq!(result["state"], "partial");
        assert_eq!(
            result["results"],
            json!([
                {"index":9,"cache_status":"cached","size_bytes":123456},
                {"index":3,"cache_status":"not_cached"},
                {"index":2,"cache_status":"cached","size_bytes":123456},
                {"index":8,"cache_status":"not_checkable"}
            ])
        );
        assert!(!result.to_string().contains(&"0".repeat(40)));
        assert_eq!(
            report(&request, &hashes, Err("provider_auth_rejected"))["results"][0]["cache_status"],
            "unknown"
        );
        assert!(provider_sizes(json!({("0".repeat(40)):null}), &unique).is_err());
    }

    #[test]
    fn rejects_duplicate_indices_and_invalid_references() {
        let request = |candidates| {
            serde_json::from_value::<Request>(json!({"candidates":candidates})).unwrap()
        };
        let duplicates = request(
            json!([{"index":7,"info_hash_v1":"0".repeat(40)},{"index":7,"info_hash_v1":"1".repeat(40)}]),
        );
        assert_eq!(
            validate(&duplicates).unwrap_err(),
            "duplicate_candidate_index"
        );
        let bad = request(
            json!([{"index":7,"reference":{"kind":"magnet","uri":"https://example.invalid/download"}}]),
        );
        assert_eq!(validate(&bad).unwrap_err(), "invalid_torrent_reference");
    }

    #[test]
    fn accepts_copyable_search_candidates_and_rejects_conflicting_torrent_identities() {
        let digest = "abcdef0123456789abcdef0123456789abcdef01";
        let mut args = json!({"candidates":[{"result_index":7,"title":"Exact release",
            "reference":{"kind":"magnet","uri":format!("magnet:?xt=urn:btih:{digest}"),"info_hash_v1":digest},
            "info_hash_v1":digest.to_uppercase()}]});
        let parse = |args: &Value| serde_json::from_value::<Request>(args.clone()).unwrap();
        let request = parse(&args);
        assert_eq!(request.candidates[0].index, 7);
        assert_eq!(validate(&request).unwrap(), [Some(digest.to_owned())]);
        args["candidates"][0]["info_hash_v1"] = json!("1".repeat(40));
        assert_eq!(validate(&parse(&args)).unwrap_err(), "cache_candidate_hash_mismatch");
    }
}
#[test]
fn search_prefers_cache_within_eligibility_and_only_hides_unverified_rows() {
    let original = json!({"partial":false,"results":[
        {"title":"Eligible uncached","eligibility":"eligible"},
        {"title":"Eligible cached","eligibility":"eligible"},
        {"title":"Excluded cached","eligibility":"excluded"},
        {"title":"No hash","eligibility":"uncertain"},
        {"title":"Outside batch","eligibility":"uncertain"},
    ]});
    let inputs = [Some("a".into()), Some("b".into()), Some("c".into()), None];
    let hits = HashMap::from([("b".into(), Some(42)), ("c".into(), None)]);
    let mut preferred = original.clone();
    annotate_search(&mut preferred, CacheMode::Prefer, &inputs, Ok(hits.clone()));
    let rows = preferred["results"].as_array().unwrap();
    assert_eq!(rows[0]["title"], "Eligible cached");
    assert_eq!(rows[0]["cache"]["size_bytes"], 42);
    assert_eq!(rows[1]["title"], "Eligible uncached");
    assert_eq!(rows[2]["cache"]["status"], "not_checkable");
    assert_eq!(rows[3]["cache"]["status"], "not_checked");
    assert_eq!(rows[4]["title"], "Excluded cached");
    let mut only = original.clone();
    annotate_search(&mut only, CacheMode::Only, &inputs, Ok(hits));
    assert_eq!(only["results"].as_array().unwrap().len(), 2);
    assert_eq!(only["cache"]["checked"], 3);
    assert_eq!(only["partial"], true);
    let mut failed = original;
    annotate_search(
        &mut failed,
        CacheMode::Only,
        &inputs,
        Err("provider_rate_limited"),
    );
    assert_eq!(failed["results"], json!([]));
    assert_eq!(failed["cache"]["state"], "failed");
    assert_eq!(failed["cache"]["unverified"], 5);
}
