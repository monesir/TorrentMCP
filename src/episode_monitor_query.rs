//! Read-only MCP views over the progress shared by the existing episode monitors.
use chrono::{DateTime, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

const MAX_JSON_BYTES: u64 = 1024 * 1024;
const MAX_ROWS: usize = 50;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    title: Option<String>,
    season: Option<u16>,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_limit")]
    limit: usize,
    tvmaze_id: Option<u64>,
}

fn default_limit() -> usize {
    20
}
fn one() -> u32 {
    1
}
fn active() -> bool {
    true
}

#[derive(Default, Deserialize)]
struct Store {
    #[serde(default)]
    tracked_shows: Vec<Show>,
}

#[derive(Deserialize)]
struct Show {
    title: String,
    #[serde(default = "one")]
    season: u32,
    #[serde(default = "active")]
    active: bool,
    #[serde(default)]
    last_downloaded_episode: u32,
    #[serde(default = "one")]
    episodes_per_drop: u32,
    #[serde(default)]
    completed_episodes: BTreeSet<u32>,
    #[serde(default)]
    pending_downloads: Vec<Pending>,
    quality: Option<String>,
    source_type: Option<String>,
    tracker_name: Option<String>,
}

#[derive(Deserialize)]
struct Pending {
    episode: u32,
    download_job_id: String,
    watch_job_id: String,
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, &'static str> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("tracking_file_unreadable"),
    };
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err("tracking_file_unreadable");
    }
    let mut body = Vec::new();
    file.take(MAX_JSON_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|_| "tracking_file_unreadable")?;
    if body.len() > MAX_JSON_BYTES as usize {
        return Err("tracking_file_too_large");
    }
    serde_json::from_slice(body.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&body))
        .map(Some)
        .map_err(|_| "tracking_file_invalid")
}

fn config_directory() -> Option<PathBuf> {
    if let Some(directory) = std::env::var_os("TORRENTX_CONFIG_DIR") {
        return Some(directory.into());
    }
    std::env::home_dir().map(|home| home.join(".gemini/config"))
}

fn safe_label(label: &str) -> Option<&str> {
    (!label.trim().is_empty()
        && label.len() <= 600
        && !label.contains("://")
        && !label.chars().any(char::is_control))
    .then_some(label)
}

fn valid_job_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Show {
    fn source_policy(&self) -> Value {
        let source = self.source_type.as_deref().unwrap_or("debrid");
        let private = matches!(source, "private" | "private_tracker");
        let known = matches!(source, "debrid" | "public") || private;
        json!({
            "type":if known {source} else {"unknown"},
            "private_tracker":private,
            "tracker_name":self.tracker_name.as_deref().filter(|_|private).and_then(safe_label),
            "use_debrid":if private {json!(false)} else if known {json!("agent_selected")} else {Value::Null},
            "keep_seeding":private,
        })
    }

    fn summary(&self) -> Value {
        json!({"title":self.title,"season":self.season,"active":self.active,
            "last_downloaded_episode":self.last_downloaded_episode,"episodes_per_drop":self.episodes_per_drop,
            "pending_count":self.pending_downloads.len(),"completed_out_of_order":self.completed_episodes,
            "quality_request":self.quality.as_deref().and_then(safe_label),"source_policy":self.source_policy()})
    }
}

fn watcher_state(directory: &Path, pending: &Pending) -> (&'static str, bool) {
    if !valid_job_id(&pending.download_job_id) || !valid_job_id(&pending.watch_job_id) {
        return ("watcher_unavailable", false);
    }
    let path = directory
        .join("torrentx-execution")
        .join(format!("{}.json", pending.watch_job_id));
    let Ok(Some(record)) = read_json::<Value>(&path) else {
        return ("watcher_unavailable", false);
    };
    let result = &record["result"];
    if record["operation"] != "download_watch"
        || result["download_job_id"].as_str() != Some(pending.download_job_id.as_str())
    {
        return ("watcher_identity_mismatch", false);
    }
    match result["state"].as_str() {
        Some("completed") if result["completion_confirmed"] == true => ("completed", true),
        Some("completed") => ("completion_unconfirmed", false),
        Some(
            "failed"
            | "needs_verification"
            | "partial"
            | "insufficient_space"
            | "sidecar_saved"
            | "watcher_unavailable",
        ) => ("review_needed", false),
        Some("pending" | "waiting_download" | "running" | "submitted" | "waiting") => {
            ("waiting", false)
        }
        _ => ("completion_unconfirmed", false),
    }
}

fn next_check(
    directory: &Path,
    show: &Show,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    if !(1..=50).contains(&show.episodes_per_drop)
        || show.last_downloaded_episode > 999_999
        || show.pending_downloads.len() > 256
    {
        return Err("invalid_episode_progress");
    }
    let mut progress = show.last_downloaded_episode;
    let mut completed = show.completed_episodes.clone();
    let mut pending_numbers = BTreeSet::new();
    let mut watchers = Vec::new();
    let mut review = BTreeSet::new();
    for pending in &show.pending_downloads {
        if cancel.is_cancelled() {
            return Err("cancelled");
        }
        let (state, confirmed) = watcher_state(directory, pending);
        if confirmed {
            completed.insert(pending.episode);
        } else {
            pending_numbers.insert(pending.episode);
            if state != "waiting" {
                review.insert(pending.episode);
            }
        }
        watchers.push(
            json!({"episode":pending.episode,"state":state,"completion_confirmed":confirmed,
            "download_job_id":Some(pending.download_job_id.as_str()).filter(|id|valid_job_id(id)),
            "watch_job_id":Some(&pending.watch_job_id).filter(|id|valid_job_id(id))}),
        );
    }
    while completed.contains(&(progress + 1)) && !pending_numbers.contains(&(progress + 1)) {
        progress += 1;
    }
    let expected: Vec<_> = (progress + 1..=progress + show.episodes_per_drop)
        .filter(|number| !completed.contains(number) && !pending_numbers.contains(number))
        .collect();
    let suggested_query = expected
        .first()
        .map(|first| format!("{} S{:02}E{first:02}", show.title, show.season));
    let mut result = show.summary();
    result["observed_through_episode"] = json!(progress);
    result["episodes_to_check"] = json!(expected);
    result["suggested_query"] = json!(suggested_query);
    result["watchers_omitted"] = json!(watchers.len().saturating_sub(32));
    watchers.truncate(32);
    result["watchers"] = json!(watchers);
    result["review_episodes"] = json!(review);
    Ok(result)
}

fn prepare(
    directory: &Path,
    input: &Query,
    check: bool,
    cancel: &CancellationToken,
) -> Result<Value, &'static str> {
    if cancel.is_cancelled() {
        return Err("cancelled");
    }
    let store: Store = read_json(&directory.join("tracked_series.json"))?.unwrap_or_default();
    let matches: Vec<_> = store
        .tracked_shows
        .iter()
        .filter(|show| {
            (!check || show.active)
                && input
                    .title
                    .as_ref()
                    .is_none_or(|title| title.trim().to_lowercase() == show.title.to_lowercase())
                && input
                    .season
                    .is_none_or(|season| u32::from(season) == show.season)
        })
        .collect();
    if input.tvmaze_id.is_some() && matches.len() != 1 {
        return Err("choose_one_active_tracking_entry");
    }
    let mut rows = Vec::new();
    for show in matches.iter().skip(input.offset).take(input.limit) {
        if cancel.is_cancelled() {
            return Err("cancelled");
        }
        if safe_label(&show.title).is_none() {
            return Err("tracking_title_invalid");
        }
        rows.push(if check {
            next_check(directory, show, cancel)?
        } else {
            show.summary()
        });
    }
    let next = (input.offset + rows.len() < matches.len()).then_some(input.offset + rows.len());
    Ok(
        json!({"schema_version":1,"state":"completed","total_shows":matches.len(),"shows":rows,
        "next_offset":next,"selection_owner":"agent","release_search_performed":false,
        "download_submitted":false,"progress_saved":false,
        "airing":{"state":"not_checked"}}),
    )
}

fn air_state(episode: &Value, now: DateTime<Utc>) -> &'static str {
    if let Some(stamp) = episode["air_timestamp"]
        .as_str()
        .and_then(|stamp| DateTime::parse_from_rfc3339(stamp).ok())
    {
        return if stamp <= now {
            "listed_air_time_passed"
        } else {
            "scheduled"
        };
    }
    match episode["air_date"]
        .as_str()
        .and_then(|date| NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
    {
        Some(date) if date < now.date_naive() => "listed_air_time_passed",
        Some(date) if date > now.date_naive() => "scheduled",
        _ => "unknown_air_time",
    }
}

fn airing(listing: &Value, episodes: &Value, show: u64, season: u16, now: DateTime<Utc>) -> Value {
    let rows = listing["episodes"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let wanted = episodes.as_array().map(Vec::as_slice).unwrap_or_default();
    let mut result = Vec::new();
    for number in wanted.iter().filter_map(Value::as_u64) {
        let mut found = rows
            .iter()
            .filter(|row| row["number"].as_u64() == Some(number) && row["type"] == "regular");
        let mut status = match found.next() {
            Some(row) => air_state(row, now),
            None if listing["limited"] == true => "unknown_listing_limited",
            None => "not_listed",
        };
        if found.next().is_some() {
            status = "ambiguous_episode_number";
        }
        result.push(json!({"episode":number,"state":status}));
    }
    json!({"state":"checked","source":"tvmaze","source_url":format!("https://www.tvmaze.com/shows/{show}"),
        "show_id":show,"season":season,"checked_at_utc":now.to_rfc3339(),"episodes":result,
        "note":"A past scheduled air time is catalog evidence. Release availability was not checked."})
}

fn failure(code: impl ToString) -> Value {
    json!({"schema_version":1,"state":"failed","error":code.to_string()})
}

pub(crate) async fn call(args: Value, check: bool, cancel: CancellationToken) -> Value {
    let input: Query = match serde_json::from_value(args) {
        Ok(input) => input,
        Err(error) => return failure(error),
    };
    if !(1..=MAX_ROWS).contains(&input.limit)
        || input.offset > 1_000_000
        || input
            .title
            .as_deref()
            .is_some_and(|title| safe_label(title).is_none())
        || input.season.is_some_and(|season| season > 999)
        || input.tvmaze_id.is_some_and(|id| {
            !check
                || id == 0
                || input.title.is_none()
                || input.season.is_none()
                || input.offset != 0
        })
    {
        return failure("invalid_monitor_query");
    }
    let Some(directory) = config_directory() else {
        return failure("configuration_directory_unavailable");
    };
    let show_id = input.tvmaze_id;
    let season = input.season;
    let local_cancel = cancel.clone();
    let mut result = match tokio::task::spawn_blocking(move || {
        prepare(&directory, &input, check, &local_cancel)
    })
    .await
    {
        Ok(Ok(value)) => value,
        Ok(Err(code)) => return failure(code),
        Err(_) => return failure("monitor_worker_failed"),
    };
    if let (Some(show), Some(season)) = (show_id, season) {
        match crate::media_identity::tvmaze_season_listing(show, season, &cancel).await {
            Ok(value) => {
                result["airing"] = airing(
                    &value,
                    &result["shows"][0]["episodes_to_check"],
                    show,
                    season,
                    Utc::now(),
                )
            }
            Err("cancelled") => return failure("cancelled"),
            Err(code) => {
                result["state"] = json!("partial");
                result["airing"] =
                    json!({"state":"unavailable","source":"tvmaze","show_id":show,"error":code});
            }
        }
    }
    result
}

pub(crate) fn schema(check: bool) -> Value {
    let mut properties = json!({"title":{"type":"string","description":"Exact tracked title."},
        "season":{"type":"integer","minimum":0,"maximum":999}, "offset":{"type":"integer","minimum":0,"default":0},
        "limit":{"type":"integer","minimum":1,"maximum":MAX_ROWS,"default":default_limit()}});
    if check {
        properties["tvmaze_id"] = json!({"type":"integer","minimum":1,
            "description":"Optional agent-selected TVmaze show ID for an airing check. Requires exact tracked title and season and offset 0."});
    }
    json!({"type":"object","properties":properties,"additionalProperties":false})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_snapshot_advances_only_matching_receipts_and_never_exposes_secrets() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let download = "a".repeat(32);
        let watch = "b".repeat(32);
        let bad_watch = "c".repeat(32);
        let config = json!({"private_trackers":[{"rss_url":"https://invalid/?passkey=hidden"}],
            "tracked_shows":[{"title":"Story","season":2,"last_downloaded_episode":1,"episodes_per_drop":3,
                "source_type":"private","tracker_name":"Private tracker","passkey":"hidden",
                "pending_downloads":[{"episode":2,"download_job_id":download,"watch_job_id":watch},
                                     {"episode":4,"download_job_id":download,"watch_job_id":bad_watch}]},
                {"title":"Paused","active":false}]});
        let path = dir.join("tracked_series.json");
        std::fs::write(&path, config.to_string()).unwrap();
        let receipts = dir.join("torrentx-execution");
        std::fs::create_dir(&receipts).unwrap();
        for (id, source) in [(&watch, download.clone()), (&bad_watch, "d".repeat(32))] {
            std::fs::write(receipts.join(format!("{id}.json")),
                json!({"operation":"download_watch","result":{"download_job_id":source,"state":"completed","completion_confirmed":true}}).to_string()).unwrap();
        }
        let query: Query = serde_json::from_value(json!({})).unwrap();
        let list = prepare(dir, &query, false, &CancellationToken::new()).unwrap();
        assert_eq!(list["total_shows"], 2);
        assert!(!list.to_string().contains("hidden"));
        let report = prepare(dir, &query, true, &CancellationToken::new()).unwrap();
        assert_eq!(report["total_shows"], 1);
        assert_eq!(report["shows"][0]["observed_through_episode"], 2);
        assert_eq!(report["shows"][0]["episodes_to_check"], json!([3, 5]));
        assert_eq!(report["shows"][0]["review_episodes"], json!([4]));
        assert_eq!(report["shows"][0]["source_policy"]["use_debrid"], false);
        assert_eq!(std::fs::read_to_string(path).unwrap(), config.to_string());
    }

    #[test]
    fn schedule_reports_future_unknown_and_past_without_release_claims() {
        let now = DateTime::parse_from_rfc3339("2026-11-25T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let listing = json!({"episodes":[{"number":1,"type":"regular","air_timestamp":"2026-11-25T09:59:59Z"},
            {"number":2,"type":"regular","air_timestamp":"2026-11-25T10:00:01Z"},
            {"number":3,"type":"regular","air_date":"2026-11-25"},
            {"number":4,"type":"significant_special","air_date":"2025-01-01"}]});
        let output = airing(&listing, &json!([1, 2, 3, 4]), 99, 1, now);
        let state: Vec<_> = output["episodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["state"].as_str().unwrap())
            .collect();
        assert_eq!(
            state,
            [
                "listed_air_time_passed",
                "scheduled",
                "unknown_air_time",
                "not_listed"
            ]
        );
    }
}
