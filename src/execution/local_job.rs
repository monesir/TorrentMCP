#[cfg(windows)]
use serde_json::Map;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
#[cfg(windows)]
use std::{
    fs::File,
    io::{self, Read},
};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

pub(crate) fn run(
    operation: &str,
    cancel: &CancellationToken,
    action: impl FnOnce() -> Result<Value, String>,
) -> Value {
    if cancel.is_cancelled() {
        return json!({"schema_version":1,"state":"cancelled"});
    }
    let job = match Job::start(operation, super::status::config_directory().as_deref()) {
        Ok(job) => job,
        Err(error) => return error,
    };
    let result = action().unwrap_or_else(|message| failure(operation, "ValueError", &message));
    job.finish(result)
}

pub(crate) struct Job {
    operation: String,
    id: String,
    path: std::path::PathBuf,
}

impl Job {
    pub(crate) fn start(operation: &str, config: Option<&Path>) -> Result<Self, Value> {
        let Some(config) = config else {
            return Err(failure(
                operation,
                "OSError",
                "Could not resolve the local configuration directory",
            ));
        };
        let id = next_job_id();
        let path = config.join("torrentx-execution").join(format!("{id}.json"));
        let pending = json!({"operation":operation,"result":{"state":"executing"}});
        write_record(&path, &pending).map_err(|_| {
            failure(
                operation,
                "OSError",
                "Could not create the local execution record",
            )
        })?;
        Ok(Self {
            operation: operation.into(),
            id,
            path,
        })
    }

    pub(crate) fn finish(self, mut result: Value) -> Value {
        result["job_id"] = json!(self.id);
        if write_record(
            &self.path,
            &json!({"operation":self.operation,"result":result}),
        )
        .is_err()
        {
            result["status_persistence_failed"] = json!(true);
        }
        result["schema_version"] = json!(1);
        result["operation"] = json!(self.operation);
        result
    }
}

pub(crate) fn failure(operation: &str, code: &str, message: &str) -> Value {
    json!({"schema_version":1,"operation":operation,"state":"failed","error":{"code":code,"message":message}})
}

pub(super) fn next_job_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let mut digest = Sha256::new();
    digest.update(nanos.to_le_bytes());
    digest.update(std::process::id().to_le_bytes());
    digest.update(sequence.to_le_bytes());
    format!("{:x}", digest.finalize())[..32].to_owned()
}

pub(super) fn write_record(path: &Path, record: &Value) -> std::io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("missing record directory"))?;
    fs::create_dir_all(parent)?;
    let temporary = path.with_extension(format!("{}.tmp", next_job_id()));
    let bytes = serde_json::to_vec_pretty(record).map_err(std::io::Error::other)?;
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temporary, path)
}

#[cfg(windows)]
pub(super) fn read_record(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    let mut bytes = Vec::new();
    match File::open(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result
            .and_then(|file| file.take(LIMIT + 1).read_to_end(&mut bytes))
            .map_err(|_| "Could not read local execution data")?,
    };
    let raw = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    if bytes.len() as u64 > LIMIT {
        return Err("Local execution data exceeds 8 MiB".into());
    }
    serde_json::from_slice(raw)
        .map(Some)
        .map_err(|_| "Invalid local execution data".into())
}
