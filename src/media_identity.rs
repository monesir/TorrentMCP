//! Catalog identities used before the agent chooses a work or searches releases.
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::OnceLock, time::Duration};
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_BODY: usize = 2 * 1024 * 1024;
const MAX_RESULTS: usize = 20;
const MAX_EPISODES: usize = 300;
static CLIENT: OnceLock<Result<reqwest::Client, reqwest::Error>> = OnceLock::new();

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Anime,
    Tv,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Provider {
    Kitsu,
    Tvmaze,
}

impl Provider {
    fn name(self) -> &'static str {
        match self {
            Self::Kitsu => "kitsu",
            Self::Tvmaze => "tvmaze",
        }
    }
    fn base(self) -> &'static str {
        match self {
            Self::Kitsu => "https://kitsu.io/api/edge",
            Self::Tvmaze => "https://api.tvmaze.com",
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Search {
        kind: Kind,
        query: String,
        #[serde(default = "default_limit")]
        limit: usize,
    },
    Details {
        provider: Provider,
        id: u64,
        season: Option<u16>,
    },
}

fn default_limit() -> usize {
    8
}
type ApiResult = Result<Value, &'static str>;

async fn fetch(
    provider: Provider,
    path: &str,
    query: &[(&str, &str)],
    cancel: &CancellationToken,
) -> ApiResult {
    let url = Url::parse_with_params(&format!("{}{path}", provider.base()), query)
        .map_err(|_| "invalid_request")?;
    let client = CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(7))
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    let permitted = matches!(
                        attempt.url().host_str(),
                        Some("kitsu.io" | "kitsu.app" | "api.tvmaze.com")
                    );
                    if permitted
                        && attempt.url().scheme() == "https"
                        && attempt.previous().len() < 3
                    {
                        attempt.follow()
                    } else {
                        attempt.stop()
                    }
                }))
                .user_agent("TorrentX/0.8.7 (public media catalog lookup)")
                .build()
        })
        .as_ref()
        .map_err(|_| "client_unavailable")?;
    let request = async {
        let mut reply = client
            .get(url)
            .header("Accept", "application/vnd.api+json, application/json")
            .send()
            .await
            .map_err(network_error)?;
        match reply.status().as_u16() {
            200 => {}
            404 => return Err("not_found"),
            403 => return Err("source_forbidden"),
            429 => return Err("source_rate_limited"),
            _ => return Err("source_http_error"),
        }
        if reply.content_length().is_some_and(|n| n > MAX_BODY as u64) {
            return Err("response_too_large");
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = reply.chunk().await.map_err(network_error)? {
            if bytes.len() + chunk.len() > MAX_BODY {
                return Err("response_too_large");
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| "invalid_source_response")
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("cancelled"),
        result = request => result,
    }
}

fn network_error(error: reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "source_timeout"
    } else {
        "source_unavailable"
    }
}

fn label(value: &Value) -> Option<String> {
    let value = value.as_str()?.trim();
    if value.is_empty() || value.chars().any(char::is_control) {
        return None;
    }
    Some(value.chars().take(240).collect())
}

fn date(value: &Value) -> Option<&str> {
    let raw = value.as_str()?;
    if raw.len() != 10
        || !raw.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        })
    {
        return None;
    }
    chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()?;
    Some(raw)
}

fn year(date: Option<&str>) -> Option<u16> {
    date?.get(..4)?.parse().ok()
}

fn aliases(title: &str, labels: impl Iterator<Item = String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::from([title.to_lowercase()]);
    labels
        .filter(|text| seen.insert(text.to_lowercase()))
        .take(32)
        .collect()
}

fn imdb_id(value: &Value) -> Option<&str> {
    let raw = value.as_str()?;
    let digits = raw.strip_prefix("tt")?;
    ((7..=12).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(raw)
}

fn kitsu_identity(data: &Value) -> Option<Value> {
    if data["type"] != "anime" {
        return None;
    }
    let id = data["id"]
        .as_str()?
        .parse::<u64>()
        .ok()
        .filter(|&id| id > 0)?;
    let attrs = data.get("attributes")?;
    let title_variants = attrs["titles"]
        .as_object()
        .into_iter()
        .flat_map(|titles| titles.values());
    let title = label(&attrs["canonicalTitle"])
        .or_else(|| label(&attrs["titles"]["en"]))
        .or_else(|| label(&attrs["titles"]["en_jp"]))
        .or_else(|| title_variants.clone().find_map(label))?;
    let start = date(&attrs["startDate"]);
    let short_titles = attrs["abbreviatedTitles"].as_array().into_iter().flatten();
    let alternatives = aliases(&title, title_variants.chain(short_titles).filter_map(label));
    Some(
        json!({"provider":"kitsu","id":id,"kind":"anime","title":title,"aliases":alternatives,
        "year":year(start),"first_aired":start,"format":label(&attrs["subtype"]),
        "episode_count":attrs["episodeCount"].as_u64(),"episode_count_scope":"kitsu_entry",
        "ids":{"kitsu":id},"source_url":format!("https://kitsu.io/api/edge/anime/{id}")}),
    )
}

fn tvmaze_identity(show: &Value) -> Option<Value> {
    let id = show["id"].as_u64().filter(|&id| id > 0)?;
    let title = label(&show["name"])?;
    let start = date(&show["premiered"]);
    Some(
        json!({"provider":"tvmaze","id":id,"kind":"tv","title":title,
        "year":year(start),"first_aired":start,"format":label(&show["type"]),
        "ids":{"tvmaze":id,"imdb":imdb_id(&show["externals"]["imdb"])},
        "source_url":format!("https://www.tvmaze.com/shows/{id}")}),
    )
}

fn search_results(provider: Provider, body: &Value, limit: usize) -> ApiResult {
    let entries = match provider {
        Provider::Kitsu => &body["data"],
        Provider::Tvmaze => body,
    }
    .as_array()
    .ok_or("invalid_source_response")?;
    let mut seen = std::collections::HashSet::new();
    let mut results = entries
        .iter()
        .filter_map(|entry| match provider {
            Provider::Kitsu => kitsu_identity(entry),
            Provider::Tvmaze => tvmaze_identity(&entry["show"]),
        })
        .filter(|entry| seen.insert(entry["id"].as_u64().unwrap()))
        .collect::<Vec<_>>();
    if !entries.is_empty() && results.is_empty() {
        return Err("invalid_source_response");
    }
    let limited = results.len() > limit
        || (matches!(provider, Provider::Kitsu) && body["links"]["next"].is_string());
    results.truncate(limit);
    Ok(json!({"candidates":results,"limited":limited}))
}

fn season_rows(body: Value) -> ApiResult {
    let data = body.as_array().ok_or("invalid_source_response")?;
    let mut seasons = Vec::new();
    for row in data {
        let (Some(id), Some(number)) = (
            row["id"].as_u64().filter(|&n| n > 0),
            row["number"].as_u64(),
        ) else {
            return Err("invalid_source_response");
        };
        seasons.push(
            json!({"id":id,"number":number,"episode_count":row["episodeOrder"].as_u64(),
            "episode_count_basis":"tvmaze_episode_order","first_aired":date(&row["premiereDate"])}),
        );
    }
    seasons.sort_by_key(|row| row["number"].as_u64());
    Ok(json!(seasons))
}

fn episode_rows(body: &Value, season: u16) -> ApiResult {
    let data = body.as_array().ok_or("invalid_source_response")?;
    if data
        .iter()
        .any(|row| row["season"].as_u64() != Some(u64::from(season)))
    {
        return Err("season_identity_mismatch");
    }
    let rows: Vec<_> = data
        .iter()
        .take(MAX_EPISODES)
        .map(|row| {
            json!({
                "number":row["number"].as_u64(),"title":label(&row["name"]),
                "type":label(&row["type"]),"air_date":date(&row["airdate"]),
        "air_timestamp":row["airstamp"].as_str().filter(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).is_ok()),
            })
        })
        .collect();
    Ok(
        json!({"numbering":"tvmaze_airing_order","episodes":rows,"total_listed":data.len(),"limited":data.len()>MAX_EPISODES}),
    )
}

pub(crate) async fn tvmaze_season_listing(
    id: u64,
    season: u16,
    cancel: &CancellationToken,
) -> ApiResult {
    let seasons = fetch(
        Provider::Tvmaze,
        &format!("/shows/{id}/seasons"),
        &[],
        cancel,
    )
    .await
    .and_then(season_rows)?;
    let listing = seasons.as_array().ok_or("invalid_source_response")?;
    season_listing(listing, season, cancel).await
}

async fn season_listing(listing: &[Value], number: u16, cancel: &CancellationToken) -> ApiResult {
    let mut matches = listing
        .iter()
        .filter(|row| row["number"].as_u64() == Some(u64::from(number)));
    let row = matches.next().ok_or("season_not_found")?;
    if matches.next().is_some() {
        return Err("season_ambiguous");
    }
    let id = row["id"].as_u64().ok_or("invalid_source_response")?;
    let path = format!("/seasons/{id}/episodes");
    fetch(Provider::Tvmaze, &path, &[], cancel)
        .await
        .and_then(|value| episode_rows(&value, number))
}

async fn tvmaze_details(id: u64, season: Option<u16>, cancel: &CancellationToken) -> ApiResult {
    let main = format!("/shows/{id}");
    let alternatives = format!("{main}/akas");
    let seasons = format!("{main}/seasons");
    let (show, aka, seasons) = tokio::join!(
        fetch(Provider::Tvmaze, &main, &[], cancel),
        fetch(Provider::Tvmaze, &alternatives, &[], cancel),
        fetch(Provider::Tvmaze, &seasons, &[], cancel),
    );
    let mut work = tvmaze_identity(&show?).ok_or("invalid_source_response")?;
    if work["id"].as_u64() != Some(id) {
        return Err("identity_mismatch");
    }
    let mut errors = Vec::new();
    match aka.and_then(|value| {
        let rows = value.as_array().ok_or("invalid_source_response")?;
        Ok(aliases(
            work["title"].as_str().unwrap(),
            rows.iter().filter_map(|row| label(&row["name"])),
        ))
    }) {
        Ok(names) => work["aliases"] = json!(names),
        Err(code) => errors.push(json!({"section":"aliases","code":code})),
    }
    match seasons.and_then(season_rows) {
        Ok(seasons) => work["seasons"] = seasons,
        Err(code) => errors.push(json!({"section":"seasons","code":code})),
    }
    if let Some(number) = season {
        if let Some(rows) = work["seasons"].as_array() {
            match season_listing(rows, number, cancel).await {
                Ok(episodes) => {
                    work["requested_season"] = json!({"number":number,"listing":episodes})
                }
                Err(code) => errors.push(json!({"section":"episodes","code":code})),
            }
        }
    }
    Ok(json!({"identity":work,"section_errors":errors}))
}

async fn run(
    request: Request,
    cancel: &CancellationToken,
) -> Result<Value, (Provider, &'static str)> {
    let (provider, result) = match request {
        Request::Search { kind, query, limit } => {
            let provider = match kind {
                Kind::Anime => Provider::Kitsu,
                Kind::Tv => Provider::Tvmaze,
            };
            let query = query.trim();
            if query.is_empty()
                || query.chars().count() > 160
                || query.chars().any(char::is_control)
                || !(1..=MAX_RESULTS).contains(&limit)
            {
                return Err((provider, "invalid_request"));
            }
            let limit_param = limit.to_string();
            let body = match provider {
                Provider::Kitsu => {
                    fetch(
                        provider,
                        "/anime",
                        &[("filter[text]", query), ("page[limit]", &limit_param)],
                        cancel,
                    )
                    .await
                }
                Provider::Tvmaze => fetch(provider, "/search/shows", &[("q", query)], cancel).await,
            };
            (
                provider,
                body.and_then(|body| search_results(provider, &body, limit)),
            )
        }
        Request::Details {
            provider,
            id,
            season,
        } => {
            if id == 0 || season.is_some_and(|n| n > 999) {
                return Err((provider, "invalid_request"));
            }
            let result = match provider {
                Provider::Kitsu if season.is_some() => Err("kitsu_requires_exact_anime_entry"),
                Provider::Kitsu => fetch(provider, &format!("/anime/{id}"), &[], cancel)
                    .await
                    .and_then(|body| {
                        let value =
                            kitsu_identity(&body["data"]).ok_or("invalid_source_response")?;
                        if value["id"].as_u64() != Some(id) {
                            return Err("identity_mismatch");
                        }
                        Ok(json!({"identity":value,"section_errors":[]}))
                    }),
                Provider::Tvmaze => tvmaze_details(id, season, cancel).await,
            };
            (provider, result)
        }
    };
    if cancel.is_cancelled() {
        return Err((provider, "cancelled"));
    }
    let mut result = result.map_err(|code| (provider, code))?;
    let partial = result["section_errors"]
        .as_array()
        .is_some_and(|rows| !rows.is_empty());
    result["schema_version"] = json!(1);
    result["state"] = json!(if partial { "partial" } else { "completed" });
    result["provider"] = json!(provider.name());
    result["selection_owner"] = json!("agent");
    result["numbering_note"] = json!(
        "Catalog identities and episode numbering may differ across providers, release groups and specials. Kitsu counts apply to the selected entry."
    );
    Ok(result)
}

pub(crate) async fn call(args: Value, cancel: CancellationToken) -> Value {
    let request = match serde_json::from_value(args) {
        Ok(value) => value,
        Err(error) => return crate::progressive_search::failure(error),
    };
    match Box::pin(run(request, &cancel)).await {
        Ok(result) => result,
        Err((provider, error)) => {
            json!({"schema_version":1,"state":"failed","provider":provider.name(),"error":error})
        }
    }
}

pub(crate) fn schema() -> Value {
    json!({"type":"object","properties":{
        "action":{"type":"string","enum":["search","details"]},
        "kind":{"type":"string","enum":["anime","tv"],"description":"search only. anime uses Kitsu and tv uses TVmaze."},
        "query":{"type":"string","minLength":1,"maxLength":160},
        "limit":{"type":"integer","minimum":1,"maximum":MAX_RESULTS,"default":default_limit()},
        "provider":{"type":"string","enum":["kitsu","tvmaze"],"description":"details only. Use the provider returned for the chosen candidate."},
        "id":{"type":"integer","minimum":1,"description":"The exact provider catalog ID, not an IMDb ID."},
        "season":{"type":"integer","minimum":0,"maximum":999,"description":"Optional TVmaze season number. For anime choose the exact Kitsu entry."}
    },"oneOf":[{"properties":{"action":{"const":"search"}},"required":["action","kind","query"]},
               {"properties":{"action":{"const":"details"}},"required":["action","provider","id"]}],
        "additionalProperties":false})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kitsu_keeps_alternate_titles_when_canonical_is_missing() {
        let entry = json!({"type":"anime","id":"17","attributes":{
            "canonicalTitle":" ", "titles":{"en":"Readable title","ja_jp":"作品"}
        }});
        let result = kitsu_identity(&entry).unwrap();
        assert_eq!(result["title"], "Readable title");
        assert_eq!(result["aliases"], json!(["作品"]));
    }

    #[test]
    fn catalog_dates_are_iso_shaped_and_seasons_are_ordered() {
        assert_eq!(date(&json!("2024-1-2")), None);
        assert_eq!(date(&json!("2024-02-29")), Some("2024-02-29"));
        let seasons = season_rows(json!([{"id":7,"number":2},{"id":4,"number":1}])).unwrap();
        assert_eq!(seasons[0]["number"], 1);
    }

    #[test]
    fn anime_parts_stay_separate_and_do_not_invent_a_season_or_imdb_id() {
        let body = json!({"data":[
            {"type":"anime","id":"51","attributes":{"canonicalTitle":"Work II","titles":{"en":"Work II","ja_jp":"作品"},"episodeCount":12,"startDate":"2023-07-03"}},
            {"type":"anime","id":"52","attributes":{"canonicalTitle":"Work II Part 2","episodeCount":12}},
            {"type":"anime","id":"53","attributes":{"canonicalTitle":"Work Special","episodeCount":1}}
        ]});
        let report = search_results(Provider::Kitsu, &body, 3).unwrap();
        assert_eq!(report["candidates"][0]["aliases"], json!(["作品"]));
        assert_eq!(report["candidates"][0]["year"], 2023);
        assert_eq!(
            report["candidates"][0]["episode_count_scope"],
            "kitsu_entry"
        );
        assert!(report["candidates"][0].get("season").is_none());
        assert!(report["candidates"][0]["ids"].get("imdb").is_none());
        assert_eq!(report["candidates"][1]["id"], 52);
        assert_eq!(report["candidates"][2]["id"], 53);
    }

    #[test]
    fn tv_remakes_keep_distinct_ids_and_unknown_special_numbers() {
        let body = json!([
            {"show":{"id":1,"name":"Same","premiered":"1980-01-01","externals":{"imdb":"tt0080274"}}},
            {"show":{"id":2,"name":"Same","premiered":"2024-02-27","externals":{"imdb":"tt2788316"}}}
        ]);
        let result = search_results(Provider::Tvmaze, &body, 2).unwrap();
        assert_eq!(result["candidates"][0]["ids"]["imdb"], "tt0080274");
        assert_eq!(result["candidates"][1]["ids"]["imdb"], "tt2788316");
        let episodes = json!([{"season":1,"number":null,"type":"insignificant_special"}]);
        assert_eq!(
            episode_rows(&episodes, 1).unwrap()["episodes"][0]["number"],
            Value::Null
        );
        assert_eq!(
            episode_rows(&episodes, 2).unwrap_err(),
            "season_identity_mismatch"
        );
    }

    #[tokio::test]
    async fn validates_input_and_cancelled_calls_do_not_fetch() {
        let request = json!({"action":"details","provider":"kitsu","id":1,"season":2});
        assert_eq!(
            call(request, CancellationToken::new()).await["error"],
            "kitsu_requires_exact_anime_entry"
        );
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert_eq!(
            call(
                json!({"action":"search","kind":"tv","query":"Test"}),
                cancel
            )
            .await["error"],
            "cancelled"
        );
    }
}
