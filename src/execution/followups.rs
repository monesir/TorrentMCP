//! Named local follow-ups, serialized per entry and published atomically.
pub(crate) mod folder;
pub(crate) mod movie;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read},
    path::PathBuf,
};

const STORE_LIMIT: u64 = 8 * 1024 * 1024;

struct Entry {
    path: PathBuf,
    _lock: File,
}

impl Entry {
    fn open(kind: &str, name: &str) -> Result<Self, String> {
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
        fs::create_dir_all(&directory).map_err(|_| "Cannot open follow-up storage")?;
        let path = directory.join(format!("followup-{name}.json"));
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
