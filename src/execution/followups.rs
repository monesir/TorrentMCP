//! Named local follow-ups, serialized per entry and published atomically.
pub(crate) mod folder;
pub(crate) mod movie;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const STORE_LIMIT: u64 = 8 * 1024 * 1024;

struct Entry {
    path: PathBuf,
    _lock: File,
}

impl Entry {
    fn path(kind: &str, name: &str) -> Result<PathBuf, String> {
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return Err("name must use 1..64 lowercase ASCII letters, digits or dashes".into());
        }
        let directory = super::status::config_directory()
            .ok_or("Cannot locate the local configuration directory")?
            .join("torrentx-followups")
            .join(kind);
        Ok(directory.join(format!("followup-{name}.json")))
    }

    fn open(kind: &str, name: &str) -> Result<Self, String> {
        let path = Self::path(kind, name)?;
        let directory = path.parent().expect("follow-up path has a directory");
        fs::create_dir_all(directory).map_err(|_| "Cannot open follow-up storage")?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))
            .map_err(|_| "Cannot open the follow-up lock")?;
        lock.try_lock()
            .map_err(|_| "Follow-up is busy; retry the same request")?;
        Ok(Self { path, _lock: lock })
    }

    fn read<T: DeserializeOwned>(&self) -> Result<Option<T>, String> {
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("Cannot read the saved follow-up".into()),
        };
        let mut bytes = Vec::new();
        file.take(STORE_LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "Cannot read the saved follow-up")?;
        if bytes.len() as u64 > STORE_LIMIT {
            return Err("Saved follow-up exceeds 8 MiB".into());
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| "Saved follow-up is invalid".into())
    }

    fn save<T: Serialize>(&self, data: &T) -> Result<(), String> {
        let value = serde_json::to_value(data).map_err(|_| "Cannot encode the follow-up")?;
        if serde_json::to_vec(&value)
            .map_err(|_| "Cannot encode the follow-up")?
            .len() as u64
            > STORE_LIMIT
        {
            return Err("Follow-up exceeds the 8 MiB storage limit".into());
        }
        super::local_job::write_record(&self.path, &value)
            .map_err(|_| "Cannot save the follow-up".into())
    }

    fn stop(&self) -> Result<Value, String> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(json!({"state":"stopped","removed":true})),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Ok(json!({"state":"stopped","removed":false}))
            }
            Err(_) => Err("Cannot stop the follow-up".into()),
        }
    }
}

fn failure(message: String) -> Value {
    json!({"state":"failed","error":{"code":"followup_failed","message":message}})
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum FollowupKind {
    Folder,
    Movie,
}

impl FollowupKind {
    fn watch(self) -> (&'static str, Duration) {
        match self {
            Self::Folder => (
                "subtitle-folders",
                Duration::from_secs(folder::QUIET_PERIOD.as_secs()),
            ),
            Self::Movie => ("movies", Duration::from_secs(movie::INTERVAL_SECONDS)),
        }
    }

    fn output_fields(self) -> (&'static str, &'static str) {
        match self {
            Self::Folder => ("ready", "event_id"),
            Self::Movie => ("new_releases", "release_id"),
        }
    }
}

/// Poll an existing named watch for a terminal, service runner, or agent harness.
pub async fn run_followup(
    kind: FollowupKind,
    name: &str,
    once: bool,
    sources: &[Arc<dyn crate::SearchSource>],
    cancel: CancellationToken,
    mut output: impl FnMut(Value) -> std::io::Result<()>,
) -> Result<bool, String> {
    let (directory, interval) = kind.watch();
    let registration = Entry::path(directory, name)?;
    let (reports, identifier) = kind.output_fields();
    let mut previous = BTreeSet::new();
    let mut first = true;
    loop {
        if cancel.is_cancelled() {
            return Ok(true);
        }
        let registered = registration
            .try_exists()
            .map_err(|_| "Cannot read the watch registration")?;
        if !registered {
            return if first {
                Err("Start the named watch through MCP before running it".into())
            } else {
                Ok(true)
            };
        }
        first = false;
        let input = json!({"action":"check","name":name});
        let mut result = match kind {
            FollowupKind::Folder => folder::call(input, cancel.clone()).await,
            FollowupKind::Movie => movie::call(input, sources, cancel.clone()).await,
        };
        if cancel.is_cancelled() {
            return Ok(true);
        }
        let failed = result["state"] == "failed";
        if once || failed || keep_new_rows(&mut result, reports, identifier, &mut previous) {
            result["watch_name"] = json!(name);
            output(result)
                .map_err(|error| format!("Could not emit the follow-up result: {error}"))?;
        }
        if once {
            return Ok(!failed);
        }
        tokio::select! {
            _ = cancel.cancelled() => return Ok(true),
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

fn keep_new_rows(
    result: &mut Value,
    reports: &str,
    identifier: &str,
    previous: &mut BTreeSet<String>,
) -> bool {
    let Some(rows) = result[reports].as_array_mut() else {
        return false;
    };
    let current = rows
        .iter()
        .filter_map(|row| row[identifier].as_str().map(str::to_owned))
        .collect();
    rows.retain(|row| {
        row[identifier]
            .as_str()
            .is_some_and(|id| !previous.contains(id))
    });
    *previous = current;
    !rows.is_empty()
}

#[cfg(test)]
#[test]
fn repeated_results_only_emit_new_rows_until_they_clear() {
    let mut previous = BTreeSet::new();
    let result = |ids: &[&str]| json!({"ready":ids.iter().map(|id| json!({"event_id":id})).collect::<Vec<_>>()});
    let mut first = result(&["a", "b"]);
    assert!(keep_new_rows(
        &mut first,
        "ready",
        "event_id",
        &mut previous
    ));
    let mut followup = result(&["b", "c"]);
    assert!(keep_new_rows(
        &mut followup,
        "ready",
        "event_id",
        &mut previous
    ));
    assert_eq!(followup, result(&["c"]));
    assert!(!keep_new_rows(
        &mut result(&["b", "c"]),
        "ready",
        "event_id",
        &mut previous
    ));
}
