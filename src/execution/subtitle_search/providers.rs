use super::{Request, language_code};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use regex::Regex;
use reqwest::{Client, Url};
use serde_json::{Value, json};
use std::{path::Path, sync::LazyLock, time::Duration};
use tokio::io::AsyncReadExt;

const USER_AGENT: &str = "Mozilla/5.0";
const MAX_BODY: usize = 2 * 1024 * 1024;
const QUOTE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');
const STREMIO: &str = "stremio_opensubtitles";
const SUBSOURCE_HOST: &str = "api.subsource.net";
const SUBSCENE_ROOT: &str = "https://sub-scene.com";

static CLIENT: LazyLock<Option<Client>> = LazyLock::new(|| {
    Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let target = attempt.url();
            if attempt.previous().len() <= 5
                && target.scheme() == "https"
                && target.port_or_known_default() == Some(443)
                && target.username().is_empty()
                && target.password().is_none()
                && attempt.previous().first().and_then(Url::host_str) == target.host_str()
            {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .ok()
});

pub(in crate::execution) async fn configuration(profile: Option<&Path>) -> Value {
    let config = async {
        let path = profile?.join("subtitles.json");
        let file = tokio::fs::File::open(path).await.ok()?;
        let mut contents = Vec::new();
        file.take(1024 * 1024 + 1)
            .read_to_end(&mut contents)
            .await
            .ok()?;
        if contents.len() > 1024 * 1024 {
            return None;
        }
        serde_json::from_slice(&contents).ok()
    };
    config.await.unwrap_or(Value::Null)
}

pub(super) async fn find(
    provider: &str,
    config: &Value,
    request: &Request<'_>,
    identity: &Value,
) -> Value {
    if provider == STREMIO {
        return stremio(request, identity).await;
    }
    if provider != "subdl"
        && (request.episode.is_some() || language_code(request.language) != "ara")
    {
        return unavailable("This legacy adapter does not support exact episode/non-Arabic lookup");
    }
    let key = config["services"][provider]["api_key"]
        .as_str()
        .filter(|s| !s.is_empty() && !s.bytes().any(|b| b < 32));
    let result = match (provider, key) {
        ("subdl", Some(key)) => subdl(key, request, identity).await,
        ("subsource", Some(key)) => subsource(key, request).await,
        ("subscene", _) => subscene(request).await,
        _ => None,
    };
    result
        .map(|entries| completed(provider, entries))
        .unwrap_or_else(|| unavailable("Subtitle provider unavailable or not configured"))
}

fn unavailable(message: &str) -> Value {
    json!({"success":false,"message":message,"subtitles":[]})
}

fn completed(provider: &str, entries: Vec<Value>) -> Value {
    json!({"success":true,"provider":provider,"count":entries.len(),"subtitles":entries})
}

async fn get(url: Url, user_agent: &str, key: Option<&str>) -> Option<Vec<u8>> {
    let use_key = url.scheme() == "https" && url.host_str() == Some(SUBSOURCE_HOST);
    let mut request = CLIENT
        .as_ref()?
        .get(url)
        .header(reqwest::header::USER_AGENT, user_agent);
    if let Some(key) = key.filter(|_| use_key) {
        request = request.header("X-API-Key", key);
    }
    let mut response = request.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut contents = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if contents.len() + chunk.len() > MAX_BODY {
            return None;
        }
        contents.extend_from_slice(&chunk);
    }
    Some(contents)
}

async fn get_json(url: Url, user_agent: &str, key: Option<&str>) -> Option<Value> {
    let value: Value = serde_json::from_slice(&get(url, user_agent, key).await?).ok()?;
    value.is_object().then_some(value)
}

fn stremio_url(request: &Request<'_>, identity: &Value) -> Option<Url> {
    let imdb = request.imdb?;
    let mut path = match request.episode {
        Some((season, episode)) => format!("series/{imdb}:{season}:{episode}"),
        None => format!("movie/{imdb}"),
    };
    let fields = [
        (
            "videoHash",
            identity["opensubtitles_hash"].as_str().map(str::to_owned),
        ),
        (
            "videoSize",
            identity["size_bytes"].as_u64().map(|size| size.to_string()),
        ),
        ("filename", identity["filename"].as_str().map(str::to_owned)),
    ];
    let parameters = fields
        .into_iter()
        .filter_map(|(key, value)| {
            value.map(|v| format!("{key}={}", utf8_percent_encode(&v, QUOTE)))
        })
        .collect::<Vec<_>>();
    if !parameters.is_empty() {
        path.push('/');
        path.push_str(&parameters.join("&"));
    }
    Url::parse(&format!(
        "https://opensubtitles-v3.strem.io/subtitles/{path}.json"
    ))
    .ok()
}

async fn stremio(request: &Request<'_>, identity: &Value) -> Value {
    let Some(url) = stremio_url(request, identity) else {
        return unavailable("An exact IMDb ID is required for OpenSubtitles");
    };
    match get_json(url, "torrentx", None).await {
        Some(value) => completed(STREMIO, stremio_entries(&value, request.language, identity)),
        None => {
            json!({"success":false,"provider":STREMIO,"message":"OpenSubtitles lookup failed","subtitles":[]})
        }
    }
}

fn optional_text(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty())
}

fn id_text(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::String(text) => text.clone(),
        _ => value.to_string(),
    }
}

fn stremio_entries(data: &Value, language: &str, identity: &Value) -> Vec<Value> {
    let language = language_code(language);
    data["subtitles"].as_array().into_iter().flatten().take(2000).filter_map(|item| {
        let observed = language_code(item["lang"].as_str().unwrap_or_default());
        let url = item["url"].as_str().filter(|s| s.starts_with("https://"))?;
        if observed != language { return None; }
        let id = item.get("id").map(id_text).unwrap_or_default();
        let name = optional_text(&item["label"]).or_else(|| optional_text(&item["title"]))
            .or_else(|| (!id.is_empty()).then_some(id.as_str())).unwrap_or("OpenSubtitles");
        let hash_sent = optional_text(&identity["opensubtitles_hash"]).is_some();
        let confirmed = hash_sent && (item["moviehash_match"] == true || item["videoHash"] == identity["opensubtitles_hash"]);
        Some(json!({"provider":STREMIO,"id":id.chars().take(256).collect::<String>(),
            "name":name.chars().take(4096).collect::<String>(),"language":observed,"download_url":url,
            "match_evidence":{"hash_match":if confirmed {"provider_reported"} else {"unknown"},
                "hash_sent":hash_sent,"identity_source":identity["evidence_source"]},
            "timing_status":"unknown"}))
    }).collect()
}

fn subdl_url(key: &str, request: &Request<'_>, identity: &Value, title_fallback: bool) -> Url {
    let mut url = Url::parse("https://api.subdl.com/api/v1/subtitles").unwrap();
    let mut query = url.query_pairs_mut();
    query
        .append_pair("api_key", key)
        .append_pair("languages", request.language);
    if title_fallback {
        query.append_pair("film_name", request.query);
    } else {
        query.append_pair("releases", "1");
        if let Some((season, episode)) = request.episode {
            query
                .append_pair("type", "tv")
                .append_pair("season_number", &season.to_string())
                .append_pair("episode_number", &episode.to_string())
                .append_pair("full_season", "0");
        }
        if let Some(filename) = optional_text(&identity["filename"]) {
            query.append_pair("file_name", filename);
        }
        if let Some(imdb) = request.imdb {
            query.append_pair("imdb_id", imdb);
        } else {
            query.append_pair("film_name", request.query);
        }
    }
    drop(query);
    url
}

async fn subdl(key: &str, request: &Request<'_>, identity: &Value) -> Option<Vec<Value>> {
    let mut data = get_json(subdl_url(key, request, identity, false), USER_AGENT, None).await?;
    if data["subtitles"].as_array().is_none_or(Vec::is_empty)
        && request.imdb.is_some()
        && request.episode.is_none()
        && optional_text(&identity["filename"]).is_none()
    {
        data = get_json(subdl_url(key, request, identity, true), USER_AGENT, None).await?;
    }
    Some(subdl_entries(&data, request.episode.is_some()))
}

fn subdl_entries(data: &Value, episode_filter_sent: bool) -> Vec<Value> {
    data["subtitles"].as_array().into_iter().flatten().take(2000).filter_map(|item| {
        let entry = item.as_object()?;
        let url = optional_text(&item["url"]).unwrap_or_default();
        let url = if url.starts_with('/') { format!("https://dl.subdl.com{url}") } else { url.to_owned() };
        Some(json!({"provider":"subdl","id":item["subtitlePage"],
            "name":optional_text(&item["release_name"]).map_or(&item["name"], |_| &item["release_name"]),
            "author":entry.get("author").cloned().unwrap_or(json!("")),
            "language":optional_text(&item["lang"]).map_or(&item["language"], |_| &item["lang"]),
            "download_url":url,"hi":entry.get("hi").cloned().unwrap_or(json!(false)),
            "fps":item["fps"],"season":item["season"],"episode":item["episode"],
            "all_releases":entry.get("releases").cloned().unwrap_or(json!([])),
            "match_evidence":{"hash_match":"unknown","episode_filter_sent":episode_filter_sent}}))
    }).collect()
}

fn subsource_movie_url(query: &str, imdb: Option<&str>) -> Url {
    let mut url = Url::parse("https://api.subsource.net/api/v1/movies/search").unwrap();
    if let Some(imdb) = imdb {
        url.query_pairs_mut()
            .append_pair("searchType", "imdb")
            .append_pair("imdb", imdb);
    } else {
        url.query_pairs_mut()
            .append_pair("searchType", "text")
            .append_pair("q", query);
    }
    url
}

async fn subsource(key: &str, request: &Request<'_>) -> Option<Vec<Value>> {
    let mut data = get_json(
        subsource_movie_url(request.query, request.imdb),
        USER_AGENT,
        Some(key),
    )
    .await?;
    if data["data"].as_array().is_none_or(Vec::is_empty) && request.imdb.is_some() {
        data = get_json(
            subsource_movie_url(request.query, None),
            USER_AGENT,
            Some(key),
        )
        .await?;
    }
    let movie = &data["data"][0]["movieId"];
    if movie.is_null() || movie.as_u64() == Some(0) || movie.as_str() == Some("") {
        return Some(Vec::new());
    }
    let mut url = Url::parse("https://api.subsource.net/api/v1/subtitles").unwrap();
    url.query_pairs_mut()
        .append_pair("movieId", &id_text(movie))
        .append_pair("language", "arabic");
    let data = get_json(url, USER_AGENT, Some(key)).await?;
    Some(subsource_entries(&data))
}

fn subsource_entries(data: &Value) -> Vec<Value> {
    data["data"].as_array().into_iter().flatten().take(2000).filter_map(|item| {
        let entry = item.as_object()?;
        let id = id_text(&item["subtitleId"]);
        let name = item["releaseInfo"][0].as_str().map(str::to_owned).unwrap_or_else(|| format!("Subtitle {id}"));
        let safe_id = utf8_percent_encode(&id, QUOTE);
        let mut subtitle = json!({"provider":"subsource","id":id,"name":name,
            "release_type":item["releaseType"],"all_releases":entry.get("releaseInfo").cloned().unwrap_or(json!([])),
            "downloads":entry.get("downloads").cloned().unwrap_or(json!(0)),
            "commentary":entry.get("commentary").cloned().unwrap_or(json!("")),
            "download_url":format!("https://api.subsource.net/api/v1/subtitles/{safe_id}/download")});
        if let Some(observed_language) = optional_text(&item["language"]).or_else(|| optional_text(&item["lang"])) {
            subtitle["language"] = json!(observed_language);
        }
        Some(subtitle)
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_episode_requests_carry_selected_file_identity() {
        let input =
            json!({"query":"Show","imdb_id":"tt123","season":0,"episode":2,"language":"ar"});
        let request = Request::parse(&input).unwrap();
        let identity = json!({"filename":"Show.S00E02 & group.mkv","size_bytes":999,
            "opensubtitles_hash":"0123456789abcdef","evidence_source":"local_file"});
        assert_eq!(
            stremio_url(&request, &identity).unwrap().as_str(),
            "https://opensubtitles-v3.strem.io/subtitles/series/tt123:0:2/videoHash=0123456789abcdef&videoSize=999&filename=Show.S00E02%20%26%20group.mkv.json"
        );
        let url = subdl_url("fixture", &request, &identity, false);
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["season_number"], "0");
        assert_eq!(query["episode_number"], "2");
        assert_eq!(query["file_name"], "Show.S00E02 & group.mkv");
        assert_eq!(query["imdb_id"], "tt123");
        assert!(!query.contains_key("film_name"));
    }

    #[test]
    fn source_claims_are_distinct_from_hash_confirmation_and_timing() {
        let identity =
            json!({"opensubtitles_hash":"0123456789abcdef","evidence_source":"local_file"});
        let value = json!({"subtitles":[
            {"id":"1","lang":"jp","url":"https://example.invalid/one.ass"},
            {"id":"2","lang":"ja","url":"https://example.invalid/two.ass"},
            {"id":"3","lang":"jpn","url":"https://example.invalid/three.ass","moviehash_match":true},
            {"id":"4","lang":"jpn","url":"http://example.invalid/four.ass","moviehash_match":true}
        ]});
        let rows = stremio_entries(&value, "ja", &identity);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["match_evidence"]["hash_match"], "unknown");
        assert_eq!(rows[1]["match_evidence"]["hash_match"], "provider_reported");
        assert_eq!(rows[1]["timing_status"], "unknown");
        let scene = subscene_entries(
            r#"<div class="name"><a href="/subtitle/12"><span class="language">Arabic</span><span class="rel" title="Title BluRay">"#,
        );
        assert_eq!(scene[0]["page_url"], "https://sub-scene.com/subtitle/12");
        let source = subsource_entries(&json!({"data":[
            {"subtitleId":10,"language":"Arabic","releaseInfo":["Title WEB-DL"]},
            {"subtitleId":11,"releaseInfo":["Title BluRay"]}
        ]}));
        assert_eq!(source[0]["language"], "Arabic");
        assert!(source[1].get("language").is_none());
    }
}

async fn subscene(request: &Request<'_>) -> Option<Vec<Value>> {
    static NON_ALNUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9]+").unwrap());
    let raw = NON_ALNUM.replace_all(request.query.trim(), "-");
    let slug = raw.trim_matches('-').to_ascii_lowercase();
    let url = Url::parse(&format!("{SUBSCENE_ROOT}/subtitles/{slug}")).ok()?;
    let body = get(url, "Mozilla/5.0 (Windows NT 10.0; Win64; x64)", None).await?;
    Some(subscene_entries(&String::from_utf8_lossy(&body)))
}

fn subscene_entries(html: &str) -> Vec<Value> {
    static LINKS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"<div class="name">\s*<a href="(/subtitle/[0-9]+)">\s*<span class="language[^"]*">\s*([^<]+)\s*</span>\s*<span class="rel"[^>]*title="([^"]+)""#).unwrap()
    });
    LINKS
        .captures_iter(html)
        .take(2000)
        .filter_map(|item| {
            let language = item[2].trim();
            if !language.to_ascii_lowercase().contains("arabic") {
                return None;
            }
            let path = &item[1];
            Some(
                json!({"provider":"subscene","id":path,"name":item[3].trim(),
            "language":language,"page_url":format!("{SUBSCENE_ROOT}{path}")}),
            )
        })
        .collect()
}
