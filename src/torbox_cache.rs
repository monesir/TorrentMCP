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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    candidates: Vec<Candidate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    index: u32,
    reference: Option<Reference>,
    info_hash_v1: Option<String>,
}

#[derive(Deserialize)]
struct Reference {
    kind: String,
    uri: String,
}

impl Candidate {
    fn hash(&self) -> Result<Option<String>, Error> {
        match (&self.reference, &self.info_hash_v1) {
            (None, Some(hash)) if is_v1_hash(hash) => Ok(Some(hash.to_ascii_lowercase())),
            (Some(reference), None) => {
                match parse_reference(&reference.uri, "")
                    .map_err(|_| "invalid_torrent_reference")?
                {
                    TorrentReference::Magnet { info_hash_v1, .. } if reference.kind == "magnet" => {
                        Ok(info_hash_v1)
                    }
                    TorrentReference::Http { .. } if reference.kind == "http" => {
                        Ok(info_hash_in_url(&reference.uri))
                    }
                    _ => Err("invalid_torrent_reference"),
                }
            }
            _ => Err("provide_one_valid_torrent_reference_or_hash"),
        }
    }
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

pub(crate) fn schema() -> Value {
    json!({"type":"object","properties":{
        "candidates":{"type":"array","minItems":1,"maxItems":MAX_CANDIDATES,"items":{
            "type":"object","properties":{
                "index":{"type":"integer","minimum":0,"maximum":u32::MAX,"description":"Index of the chosen search result. Unique in this request."},
                "reference":{"type":"object","properties":{
                    "kind":{"type":"string","enum":["magnet","http"]},"uri":{"type":"string","maxLength":32768}
                },"required":["kind","uri"],"description":"Use the exact reference from search. The tool extracts a v1 hash without resolving or fetching the link."},
                "info_hash_v1":{"type":"string","pattern":"^[0-9a-fA-F]{40}$","description":"Known v1 hash, if the candidate has no reference."}
            },"required":["index"],"oneOf":[{"required":["reference"]},{"required":["info_hash_v1"]}],"additionalProperties":false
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
            {"index":9,"reference":{"kind":"magnet","uri":"magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&tr=https://tracker.invalid/"}},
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
}
