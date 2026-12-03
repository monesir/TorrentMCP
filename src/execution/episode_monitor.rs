//! Track agent-selected episodes and advance only after confirmed watch completion.
use super::{local_job, status, storage};
use clap::{Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{collections::BTreeSet, path::Path};
use tokio_util::sync::CancellationToken;

#[derive(Subcommand)]
pub enum MonitorCommand {
    /// Register a title and season the agent has already identified.
    Add {
        title: String,
        #[arg(long, default_value_t = 1)]
        season: u32,
        #[arg(long, default_value_t = 0)]
        current_episode: u32,
        #[arg(long, value_enum, default_value = "debrid")]
        source: SourcePolicy,
        #[arg(long)]
        tracker: Option<String>,
        #[arg(long, default_value = "4k web-dl")]
        quality: String,
        #[arg(long)]
        release_window: Option<String>,
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=50))]
        episodes_per_drop: u32,
    },
    /// List local tracking state and private tracker names.
    List,
    /// Refresh receipts and return the next episode plans for the agent.
    Check,
    /// Bind one episode to matching download and watcher receipts.
    Record {
        title: String,
        season: u32,
        episode: u32,
        download_job_id: String,
        watch_job_id: String,
        #[arg(long)]
        replace_failed: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum SourcePolicy {
    Debrid,
    Public,
    Private,
    #[value(alias = "private_tracker")]
    PrivateTracker,
}

impl SourcePolicy {
    fn as_str(self) -> &'static str {
        match self {
            Self::Debrid => "debrid",
            Self::Public => "public",
            Self::Private => "private",
            Self::PrivateTracker => "private_tracker",
        }
    }
}

#[derive(Deserialize, Serialize, PartialEq)]
struct Pending {
    episode: u32,
    download_job_id: String,
    watch_job_id: String,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Deserialize)]
struct Progress {
    #[serde(default = "one")]
    season: u32,
    #[serde(default)]
    last_downloaded_episode: u32,
    #[serde(default = "one")]
    episodes_per_drop: u32,
    #[serde(default)]
    pending_downloads: Vec<Pending>,
    #[serde(default)]
    completed_episodes: BTreeSet<u32>,
}

fn one() -> u32 {
    1
}

impl Progress {
    fn read(show: &Value) -> Result<Self, String> {
        let progress: Self = serde_json::from_value(show.clone())
            .map_err(|_| "Invalid episode progress; original preserved")?;
        if !(1..=50).contains(&progress.episodes_per_drop)
            || progress.last_downloaded_episode > u32::MAX - 51
        {
            return Err("Invalid episode range; original preserved".into());
        }
        Ok(progress)
    }

    fn range(&self) -> std::ops::Range<u32> {
        let first = self.last_downloaded_episode + 1;
        first..first + self.episodes_per_drop
    }

    fn save(self, show: &mut Value) {
        show["last_downloaded_episode"] = json!(self.last_downloaded_episode);
        show["next_expected_episode"] = json!(self.last_downloaded_episode + 1);
        show["pending_downloads"] = json!(self.pending_downloads);
        show["completed_episodes"] = json!(self.completed_episodes);
    }
}

pub fn execute(command: MonitorCommand) -> Result<Value, String> {
    let config = status::config_directory().ok_or("Could not resolve tracking configuration")?;
    execute_in(&config, command)
}

fn execute_in(directory: &Path, command: MonitorCommand) -> Result<Value, String> {
    let path = directory.join("tracked_series.json");
    let cancel = CancellationToken::new();
    let _guard = if matches!(command, MonitorCommand::List) {
        None
    } else {
        storage::acquire(&path.with_extension("lock"), &cancel)?
    };
    let mut config = load(&path)?;
    let shows = config["tracked_shows"]
        .as_array_mut()
        .expect("validated tracking array");
    let result = match command {
        MonitorCommand::List => {
            // A private RSS URL may contain the passkey itself.
            let trackers: Vec<_> = config["private_trackers"]
                .as_array()
                .expect("validated tracking array")
                .iter()
                .map(|entry| {
                    json!({"name":entry["name"],"client":"qbittorrent",
                    "seeding_required":true,"use_debrid":false})
                })
                .collect();
            return Ok(
                json!({"total_shows":config["tracked_shows"].as_array().unwrap().len(),
                "tracked_shows":config["tracked_shows"],"private_trackers":trackers}),
            );
        }
        MonitorCommand::Add {
            title,
            season,
            current_episode,
            source,
            tracker,
            quality,
            release_window,
            episodes_per_drop,
        } => {
            let title = title.trim();
            if title.is_empty() || current_episode > u32::MAX - 51 {
                return Err("Supply the agent-selected show title and a valid episode".into());
            }
            if let Some(existing) = find_show(shows, title, season)? {
                existing["source_type"] = json!(source.as_str());
                existing["tracker_name"] = json!(tracker);
                existing["quality"] = json!(quality);
                existing["episodes_per_drop"] = json!(episodes_per_drop);
                if let Some(window) = release_window {
                    existing["release_window"] = json!(window);
                }
                json!({"success":true,"message":format!("Updated existing show: {title} S{season}"),"show":existing})
            } else {
                let tracker = tracker.filter(|_| {
                    matches!(source, SourcePolicy::Private | SourcePolicy::PrivateTracker)
                });
                let entry = json!({"title":title,"season":season,"last_downloaded_episode":current_episode,
                    "next_expected_episode":current_episode+1,"episodes_per_drop":episodes_per_drop,
                    "quality":quality,"air_day":"Weekly","release_window":release_window.as_deref().unwrap_or("14:00 - 18:00"),
                    "source_type":source.as_str(),"tracker_name":tracker,"active":true,
                    "created_at":chrono::Local::now().format("%Y-%m-%d %H:%M").to_string()});
                shows.push(entry.clone());
                json!({"success":true,"message":format!("Successfully tracked: {title} S{season} ({quality})"),"show":entry})
            }
        }
        MonitorCommand::Check => {
            let mut results = Vec::new();
            for show in shows
                .iter_mut()
                .filter(|show| show["active"].as_bool().unwrap_or(true))
            {
                results.push(check_show(directory, show)?);
            }
            json!({"state":"completed","total_shows":results.len(),"results":results,
                "search_performed":false,"download_submitted":false})
        }
        MonitorCommand::Record {
            title,
            season,
            episode,
            download_job_id,
            watch_job_id,
            replace_failed,
        } => {
            let show = find_show(shows, title.trim(), season)?
                .ok_or("Choose exactly one registered show and season")?;
            let (result, changed) = record(
                directory,
                show,
                Pending {
                    episode,
                    download_job_id,
                    watch_job_id,
                    extra: Map::new(),
                },
                replace_failed,
            )?;
            if !changed {
                return Ok(result);
            }
            result
        }
    };
    local_job::write_record(&path, &Value::Object(config))
        .map_err(|_| "Could not save tracking records; original preserved")?;
    Ok(result)
}

fn load(path: &Path) -> Result<Map<String, Value>, String> {
    let mut config = local_job::read_record(path)
        .map_err(|_| "Invalid tracking configuration; original preserved")?
        .unwrap_or_else(|| {
            let download_dir = std::env::home_dir().map(|home| home.join("Downloads/Series"));
            json!({"download_dir":download_dir,"default_quality":"1080p","default_source":"debrid"})
                .as_object()
                .expect("tracking defaults are an object")
                .clone()
        });
    for name in ["tracked_shows", "private_trackers"] {
        if !config
            .entry(name)
            .or_insert_with(|| json!([]))
            .as_array()
            .is_some_and(|rows| rows.iter().all(Value::is_object))
        {
            return Err("Invalid tracking configuration; original preserved".into());
        }
    }
    Ok(config)
}

fn find_show<'a>(
    shows: &'a mut [Value],
    title: &str,
    season: u32,
) -> Result<Option<&'a mut Value>, String> {
    let title = title.to_lowercase();
    let mut matches = shows.iter_mut().filter(|show| {
        show["season"].as_u64() == Some(u64::from(season))
            && show["title"]
                .as_str()
                .is_some_and(|candidate| candidate.to_lowercase() == title)
    });
    let first = matches.next();
    if matches.next().is_some() {
        return Err("Choose exactly one registered show and season".into());
    }
    Ok(first)
}

fn job(directory: &Path, id: &str, operation: &str) -> Result<Map<String, Value>, String> {
    if id.len() != 32
        || !id
            .bytes()
            .all(|byte| matches!(byte,b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err("Supply an existing execution job ID".into());
    }
    local_job::read_record(
        &directory
            .join("torrentx-execution")
            .join(format!("{id}.json")),
    )?
    .filter(|record| record.get("operation").and_then(Value::as_str) == Some(operation))
    .and_then(|mut record| {
        record
            .remove("result")
            .and_then(|value| value.as_object().cloned())
    })
    .ok_or_else(|| "Execution record does not match the required operation".into())
}

fn retryable(state: &str) -> bool {
    matches!(
        state,
        "failed"
            | "needs_verification"
            | "partial"
            | "insufficient_space"
            | "sidecar_saved"
            | "watcher_unavailable"
    )
}

fn watcher_state(directory: &Path, entry: &Pending) -> (String, bool) {
    if let Ok(result) = job(directory, &entry.watch_job_id, "download_watch")
        && result.get("download_job_id").and_then(Value::as_str)
            == Some(entry.download_job_id.as_str())
    {
        let state = result
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("watcher_unavailable");
        let confirmed = state == "completed"
            && result.get("completion_confirmed").and_then(Value::as_bool) == Some(true);
        return (state.to_owned(), confirmed);
    }
    ("watcher_unavailable".into(), false)
}

fn record(
    directory: &Path,
    show: &mut Value,
    entry: Pending,
    replace_failed: bool,
) -> Result<(Value, bool), String> {
    let mut progress = Progress::read(show)?;
    if !progress.range().contains(&entry.episode)
        || progress.completed_episodes.contains(&entry.episode)
    {
        return Err("Episode is outside the currently requested release range".into());
    }
    let download = job(directory, &entry.download_job_id, "download")?;
    let watch = job(directory, &entry.watch_job_id, "download_watch")?;
    if !matches!(
        download.get("state").and_then(Value::as_str),
        Some("submitted" | "partial")
    ) || watch.get("download_job_id").and_then(Value::as_str) != Some(&entry.download_job_id)
    {
        return Err("Watcher must belong to the acknowledged selected download".into());
    }
    let summary = json!({"episode":entry.episode,"download_job_id":entry.download_job_id,
        "watch_job_id":entry.watch_job_id});
    if let Some(index) = progress
        .pending_downloads
        .iter()
        .position(|pending| pending.episode == entry.episode)
    {
        let previous = &progress.pending_downloads[index];
        if previous.download_job_id == entry.download_job_id
            && previous.watch_job_id == entry.watch_job_id
        {
            let mut result = summary;
            result["state"] = json!("already_recorded");
            return Ok((result, false));
        }
        if !replace_failed || !retryable(&watcher_state(directory, previous).0) {
            return Err("A pending download already exists; explicitly replace only a failed or unavailable watcher".into());
        }
        progress.pending_downloads.remove(index);
    }
    show["last_submitted_episode"] = json!(entry.episode);
    progress.pending_downloads.push(entry);
    show["pending_downloads"] = json!(progress.pending_downloads);
    let mut result = summary;
    result["state"] = json!("waiting_download");
    result["completion_confirmed"] = json!(false);
    Ok((result, true))
}

fn check_show(directory: &Path, show: &mut Value) -> Result<Value, String> {
    let mut progress = Progress::read(show)?;
    let mut watchers = Vec::new();
    let mut retries = Vec::new();
    progress.pending_downloads.retain(|entry| {
        let (state, confirmed) = watcher_state(directory, entry);
        if retryable(&state) {
            retries.push(entry.episode);
        }
        watchers.push(
            json!({"episode":entry.episode,"state":state,"completion_confirmed":confirmed,
            "download_job_id":entry.download_job_id,"watch_job_id":entry.watch_job_id}),
        );
        if confirmed {
            progress.completed_episodes.insert(entry.episode);
        }
        !confirmed
    });
    while progress.last_downloaded_episode < u32::MAX - 51
        && progress
            .completed_episodes
            .remove(&(progress.last_downloaded_episode + 1))
    {
        progress.last_downloaded_episode += 1;
    }
    progress
        .completed_episodes
        .retain(|episode| *episode > progress.last_downloaded_episode);
    let range = progress.range();
    let episodes: Vec<_> = range
        .clone()
        .filter(|e| {
            !progress.completed_episodes.contains(e)
                && !progress
                    .pending_downloads
                    .iter()
                    .any(|pending| pending.episode == *e)
        })
        .collect();
    let season = progress.season;
    let title = show["title"]
        .as_str()
        .ok_or("Invalid episode title; original preserved")?;
    let private = matches!(
        show["source_type"].as_str(),
        Some("private" | "private_tracker")
    );
    let state = if episodes.is_empty() && retries.is_empty() {
        "waiting_download"
    } else {
        "needs_agent_decision"
    };
    let result = json!({"state":state,"show":title,"season":season,"episodes":episodes,
        "query":format!("{title} S{season:02}E{:02}",range.start),
        "quality_request":show["quality"],"source_policy":{"private_tracker":private,
            "tracker_name":show["tracker_name"],"use_debrid":if private{json!(false)}else{json!("agent_selected")},
            "keep_seeding":private},"pending_downloads":progress.pending_downloads,
        "message":"The agent researches, searches and selects the release and exact files. Record the acknowledged download and its completion watcher; submission alone does not advance progress.",
        "watchers":watchers,"retryable_episodes":retries});
    progress.save(show);
    Ok(result)
}
