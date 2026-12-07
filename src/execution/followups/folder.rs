//! Report completed-looking local media arrivals for the agent's subtitle workflow.
use super::{Entry, failure};
use crate::{
    season_audit,
    torrent::{coverage::is_video_extra, media_kind},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tokio_util::sync::CancellationToken;

const MAX_ENTRIES: usize = 4096;
const MAX_ROWS: usize = 50;
pub(super) const QUIET_PERIOD: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Start { name: String, directory: PathBuf },
    Check { name: String },
    Acknowledge { name: String, event_id: String },
    Stop { name: String },
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
struct Stamp {
    size: u64,
    modified: SystemTime,
}

#[derive(Deserialize, Serialize)]
struct FileState {
    stamp: Stamp,
    acknowledged: bool,
    #[serde(default)]
    unchanged_since: Option<SystemTime>,
}

#[derive(Deserialize, Serialize)]
struct Watch {
    directory: PathBuf,
    files: BTreeMap<String, FileState>,
}

fn event_id(name: &str, file: &str, stamp: &Stamp) -> String {
    let input = serde_json::to_vec(&(name, file, stamp)).expect("serializable file identity");
    format!("{:x}", Sha256::digest(input))
}

fn snapshot(
    directory: &Path,
    cancel: &CancellationToken,
) -> Result<BTreeMap<String, Stamp>, String> {
    season_audit::path_within_root(directory)?;
    let mut files = BTreeMap::new();
    let entries = fs::read_dir(directory).map_err(|_| "Cannot read the watched directory")?;
    for (index, entry) in entries.enumerate() {
        if cancel.is_cancelled() {
            return Err("Folder scan cancelled".into());
        }
        if index >= MAX_ENTRIES {
            return Err("Watched directory exceeds 4096 entries".into());
        }
        let path = entry
            .map_err(|_| "Cannot read a watched directory entry")?
            .path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if media_kind(name) != "video" || is_video_extra(name) {
            continue;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err("Cannot read watched file metadata".into()),
        };
        if !metadata.is_file() || season_audit::is_link(&metadata) || metadata.len() == 0 {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        files.insert(
            name.to_owned(),
            Stamp {
                size: metadata.len(),
                modified,
            },
        );
    }
    Ok(files)
}

fn check(
    watch: &mut Watch,
    name: &str,
    current: BTreeMap<String, Stamp>,
    now: SystemTime,
) -> Value {
    let mut ready = Vec::new();
    let mut ready_count = 0;
    let mut settling = 0;
    let mut next = BTreeMap::new();
    for (file, stamp) in current {
        let unchanged = watch.files.get(&file).filter(|saved| saved.stamp == stamp);
        let acknowledged = unchanged.is_some_and(|saved| saved.acknowledged);
        let unchanged_since = unchanged
            .and_then(|state| state.unchanged_since)
            .filter(|since| *since <= now)
            .unwrap_or(now);
        if !acknowledged {
            if now
                .duration_since(unchanged_since)
                .is_ok_and(|age| age >= QUIET_PERIOD)
                && now
                    .duration_since(stamp.modified)
                    .is_ok_and(|age| age >= QUIET_PERIOD)
            {
                ready_count += 1;
                if ready.len() < MAX_ROWS {
                    ready.push(json!({"event_id":event_id(name,&file,&stamp),
                        "video_path":watch.directory.join(&file),"size_bytes":stamp.size}));
                }
            } else {
                settling += 1;
            }
        }
        next.insert(
            file,
            FileState {
                stamp,
                acknowledged,
                unchanged_since: Some(unchanged_since),
            },
        );
    }
    watch.files = next;
    json!({"state":"completed","directory":watch.directory,"ready":ready,
        "ready_count":ready_count,"settling_count":settling,"poll_interval_seconds":30,
        "evidence":"unchanged_size_and_mtime_for_30_seconds"})
}

fn run(input: Value, cancel: &CancellationToken) -> Result<Value, String> {
    let request: Request =
        serde_json::from_value(input).map_err(|_| "Invalid subtitle_folder_watch request")?;
    let name = match &request {
        Request::Start { name, .. }
        | Request::Check { name }
        | Request::Acknowledge { name, .. }
        | Request::Stop { name } => name,
    };
    let entry = Entry::open("subtitle-folders", name)?;
    match request {
        Request::Start { directory, .. } => {
            if !season_audit::valid_directory(&directory) {
                return Err("Choose an absolute local directory".into());
            }
            if let Some(existing) = entry.read::<Watch>()? {
                if existing.directory != directory {
                    return Err("Name is already in use for another folder".into());
                }
                return Ok(
                    json!({"state":"watching","directory":directory,"already_watching":true,
                    "poll_interval_seconds":30}),
                );
            }
            let files: BTreeMap<_, _> = snapshot(&directory, cancel)?
                .into_iter()
                .map(|(file, stamp)| {
                    (
                        file,
                        FileState {
                            stamp,
                            acknowledged: true,
                            unchanged_since: None,
                        },
                    )
                })
                .collect();
            let baseline = files.len();
            entry.save(&Watch {
                directory: directory.clone(),
                files,
            })?;
            Ok(
                json!({"state":"watching","directory":directory,"baseline_files":baseline,
                "poll_interval_seconds":30}),
            )
        }
        Request::Check { name } => {
            let mut watch = entry
                .read::<Watch>()?
                .ok_or("Start this folder watch first")?;
            let current = snapshot(&watch.directory, cancel)?;
            let result = check(&mut watch, &name, current, SystemTime::now());
            entry.save(&watch)?;
            Ok(result)
        }
        Request::Acknowledge { name, event_id: id } => {
            let mut watch = entry
                .read::<Watch>()?
                .ok_or("Start this folder watch first")?;
            let Some((_, state)) = watch
                .files
                .iter_mut()
                .find(|(file, state)| event_id(&name, file, &state.stamp) == id)
            else {
                return Err("Unknown or superseded event ID".into());
            };
            state.acknowledged = true;
            entry.save(&watch)?;
            Ok(json!({"state":"completed","acknowledged":id}))
        }
        Request::Stop { .. } => entry.stop(),
    }
}

pub(crate) async fn call(input: Value, cancel: CancellationToken) -> Value {
    tokio::task::spawn_blocking(move || {
        if cancel.is_cancelled() {
            return json!({"state":"cancelled"});
        }
        run(input, &cancel).unwrap_or_else(failure)
    })
    .await
    .unwrap_or_else(|_| failure("Folder watch worker failed".into()))
}

pub(crate) fn schema() -> Value {
    json!({"type":"object","properties":{
        "action":{"enum":["start","check","acknowledge","stop"]},
        "name":{"type":"string","pattern":"^[a-z0-9-]{1,64}$"},
        "directory":{"type":"string","description":"Existing absolute local folder for start only"},
        "event_id":{"type":"string","description":"Returned by check, required for acknowledge"}},
        "required":["name","action"],"additionalProperties":false})
}

#[cfg(test)]
#[test]
fn waits_for_stability_and_surfaces_a_changed_file_again() {
    let mut watch = Watch {
        directory: "/watch".into(),
        files: BTreeMap::new(),
    };
    let modified = SystemTime::UNIX_EPOCH;
    let now = modified + Duration::from_secs(61);
    let current = |size| BTreeMap::from([("episode.mkv".into(), Stamp { size, modified })]);
    assert_eq!(
        check(&mut watch, "shows", current(100), now)["ready_count"],
        0
    );
    assert_eq!(
        check(&mut watch, "shows", current(100), now)["ready_count"],
        0
    );
    let now = now + QUIET_PERIOD;
    assert_eq!(
        check(&mut watch, "shows", current(100), now)["ready_count"],
        1
    );
    watch.files.get_mut("episode.mkv").unwrap().acknowledged = true;
    assert_eq!(
        check(&mut watch, "shows", current(100), now)["ready_count"],
        0
    );
    assert_eq!(
        check(&mut watch, "shows", current(200), now)["settling_count"],
        1
    );
    assert_eq!(
        check(&mut watch, "shows", current(200), now + QUIET_PERIOD)["ready_count"],
        1
    );
}
