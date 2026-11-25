//! Windows storage planning and reservations shared with existing Python clients.
use super::{local_job, status};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Write},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumePathNameW,
};

const OPERATION: &str = "storage";
const MAX_BYTES: u64 = 16 * 1024_u64.pow(4);

enum Request {
    Plan {
        folders: Vec<PathBuf>,
        relative_parts: Vec<String>,
        needed: u64,
        reserve: bool,
    },
    Release {
        id: String,
    },
}

pub(super) async fn execute(arguments: Value, cancel: CancellationToken) -> Value {
    tokio::task::spawn_blocking(move || {
        if cancel.is_cancelled() {
            return json!({"schema_version":1,"state":"cancelled"});
        }
        let request = match arguments
            .as_object()
            .ok_or("Arguments must be an object".to_owned())
            .and_then(Request::parse)
        {
            Ok(request) => request,
            Err(message) => return local_job::failure(OPERATION, "ValueError", &message),
        };
        local_job::run(OPERATION, &cancel, || apply(request, &cancel))
    })
    .await
    .unwrap_or_else(|_| local_job::failure(OPERATION, "OSError", "Local storage worker failed"))
}

impl Request {
    fn parse(args: &Map<String, Value>) -> Result<Self, String> {
        if args.keys().any(|k| {
            !matches!(
                k.as_str(),
                "action"
                    | "directories"
                    | "relative_directory"
                    | "size_bytes"
                    | "temporary_bytes"
                    | "reservation_id"
            )
        }) {
            return Err("Missing or unknown operation fields".into());
        }
        let action = args.get("action").map_or(Some("plan"), Value::as_str);
        if action == Some("release") {
            if args
                .keys()
                .any(|key| !matches!(key.as_str(), "action" | "reservation_id"))
            {
                return Err("release takes only reservation_id".into());
            }
            let id = args
                .get("reservation_id")
                .and_then(Value::as_str)
                .filter(|id| {
                    id.len() == 32 && id.bytes().all(|c| matches!(c,b'0'..=b'9'|b'a'..=b'f'))
                })
                .ok_or("Invalid reservation_id")?;
            return Ok(Self::Release { id: id.into() });
        }
        if !matches!(action, Some("plan" | "reserve")) {
            return Err("storage.action must be plan, reserve or release".into());
        }
        if args
            .get("reservation_id")
            .is_some_and(|value| !value.is_null())
        {
            return Err("reservation_id is only for release".into());
        }
        let bytes = |name: &str| {
            args.get(name)
                .map_or(Some(0), Value::as_u64)
                .filter(|&value| value <= MAX_BYTES)
                .ok_or_else(|| format!("{name} must be a byte count up to 16 TiB"))
        };
        let size = bytes("size_bytes")?;
        let needed = size + bytes("temporary_bytes")?;
        if size == 0 {
            return Err("Supply the selected file size_bytes".into());
        }
        let relative = args
            .get("relative_directory")
            .map_or(Some("Movies"), Value::as_str)
            .ok_or("relative_directory must remain under a candidate directory")?;
        let relative_parts = relative
            .split(['\\', '/'])
            .map(|part| {
                // Windows treats some trailing spaces or dots as aliases. Validate
                // each path component before any directory creation.
                if part.is_empty()
                    || part.ends_with([' ', '.'])
                    || part.chars().any(|c| c < ' ' || "<>:\"|?*".contains(c))
                {
                    Err("relative_directory must remain under a candidate directory")
                } else {
                    Ok(part.to_owned())
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        let folders = match args.get("directories") {
            None | Some(Value::Null) => fixed_directories(),
            Some(value) => {
                let invalid = "directories must contain existing absolute directories";
                value
                    .as_array()
                    .filter(|paths| (1..=32).contains(&paths.len()))
                    .ok_or(invalid)?
                    .iter()
                    .map(|path| {
                        path.as_str()
                            .map(PathBuf::from)
                            .filter(|path| path.is_absolute() && path.is_dir())
                            .ok_or(invalid)
                    })
                    .collect::<Result<Vec<_>, _>>()?
            }
        };
        Ok(Self::Plan {
            folders,
            relative_parts,
            needed,
            reserve: action == Some("reserve"),
        })
    }
}

fn apply(request: Request, cancel: &CancellationToken) -> Result<Value, String> {
    let config =
        status::config_directory().ok_or("Could not resolve the local configuration directory")?;
    apply_in(request, &config, cancel)
}

pub(super) fn reserve_mux(
    config: &Path,
    folder: PathBuf,
    needed: u64,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    apply_in(
        Request::Plan {
            folders: vec![folder],
            relative_parts: vec![".torrentx-work".into()],
            needed,
            reserve: true,
        },
        config,
        cancel,
    )
}

pub(super) fn release_mux(config: &Path, id: String) -> Result<Value, String> {
    apply_in(Request::Release { id }, config, &CancellationToken::new())
}

fn apply_in(request: Request, config: &Path, cancel: &CancellationToken) -> Result<Value, String> {
    let ledger = config.join("torrentx-storage/reservations.json");
    let Some(_lock) = acquire(&ledger.with_extension("lock"), cancel)? else {
        return Ok(json!({"state":"cancelled"}));
    };
    let mut records = local_job::read_record(&ledger)?.unwrap_or_default();
    if let Request::Release { id } = &request {
        if cancel.is_cancelled() {
            return Ok(json!({"state":"cancelled"}));
        }
        let released = records.remove(id).is_some();
        local_job::write_record(&ledger, &Value::Object(records))
            .map_err(|_| "Could not update storage reservations")?;
        return Ok(json!({"state":"completed","released":released,"reservation_id":id}));
    }
    let Request::Plan {
        folders,
        relative_parts,
        needed,
        reserve,
    } = request
    else {
        unreachable!("release already handled")
    };
    plan(
        &ledger,
        records,
        folders,
        &relative_parts,
        needed,
        reserve,
        cancel,
    )
}

pub(super) fn acquire(path: &Path, cancel: &CancellationToken) -> Result<Option<File>, String> {
    fs::create_dir_all(path.parent().expect("ledger lock directory"))
        .map_err(|_| "Could not open storage reservation lock")?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|_| "Could not open storage reservation lock")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        match file.try_lock() {
            Ok(()) => {
                // Python's msvcrt launcher pre-fills an empty lock file.
                // Keep a nonempty file so Python can contend on byte zero.
                if file
                    .metadata()
                    .map_err(|_| "Could not read storage reservation lock")?
                    .len()
                    == 0
                {
                    file.write_all(&[0])
                        .map_err(|_| "Could not initialize storage reservation lock")?;
                }
                return Ok(Some(file));
            }
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50))
            }
            Err(TryLockError::WouldBlock) => {
                return Err("Execution record is busy; no operation performed".into());
            }
            Err(TryLockError::Error(_)) => {
                return Err("Could not acquire storage reservation lock".into());
            }
        }
    }
}

fn plan(
    ledger: &Path,
    mut records: Map<String, Value>,
    folders: Vec<PathBuf>,
    relative: &[String],
    needed: u64,
    reserve: bool,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let mut reserved_by_volume = HashMap::<String, u64>::new();
    for record in records.values() {
        let volume = record["volume"]
            .as_str()
            .ok_or("Invalid storage reservation volume")?;
        let bytes = record["reserved_bytes"]
            .as_u64()
            .ok_or("Invalid storage reservation size")?;
        let total = reserved_by_volume.entry(volume.to_owned()).or_default();
        *total = total.saturating_add(bytes);
    }
    let mut candidates = Vec::new();
    for folder in folders {
        if cancel.is_cancelled() {
            return Ok(json!({"state":"cancelled"}));
        }
        let Ok(parent) = fs::canonicalize(folder) else {
            continue;
        };
        let Ok((volume, free)) = volume_and_free(&parent) else {
            continue;
        };
        let available = free.saturating_sub(*reserved_by_volume.get(&volume).unwrap_or(&0));
        let directory = relative
            .iter()
            .fold(parent.clone(), |path, part| path.join(part));
        ensure_contained(&parent, &directory)?;
        candidates.push(Candidate {
            directory,
            volume,
            free,
            available,
        });
    }
    candidates.sort_by(|a, b| b.available.cmp(&a.available));
    let formatted = candidates
        .iter()
        .map(|c| c.receipt(needed))
        .collect::<Vec<_>>();
    let Some(chosen) = candidates.iter().find(|c| c.available >= needed) else {
        return Ok(
            json!({"state":"insufficient_space","candidates":formatted,"required_bytes":needed,"reserved":false}),
        );
    };
    let mut result = chosen.receipt(needed);
    result["state"] = json!("completed");
    result["reserved"] = json!(false);
    result["candidates"] = json!(formatted);
    result["reservation_policy"] =
        json!("Explicit release; no automatic expiry or completion inference");
    if reserve {
        if cancel.is_cancelled() {
            return Ok(json!({"state":"cancelled"}));
        }
        fs::create_dir_all(&chosen.directory)
            .map_err(|_| "Could not create reservation directory")?;
        let id = local_job::next_job_id();
        let mut record = chosen.receipt(needed);
        record["reserved_bytes"] = json!(needed);
        let created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        record["created_at"] = json!(created);
        records.insert(id.clone(), record);
        local_job::write_record(ledger, &Value::Object(records))
            .map_err(|_| "Could not save storage reservation")?;
        result["reserved"] = json!(true);
        result["reservation_id"] = json!(id);
    }
    Ok(result)
}

fn ensure_contained(parent: &Path, directory: &Path) -> Result<(), String> {
    for ancestor in directory.ancestors().take_while(|&path| path != parent) {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => {
                let resolved =
                    fs::canonicalize(ancestor).map_err(|_| "Could not resolve output directory")?;
                if !resolved.starts_with(parent) {
                    return Err("Output directory escapes its storage candidate".into());
                }
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err("Could not resolve output directory".into()),
        }
    }
    Ok(())
}

struct Candidate {
    directory: PathBuf,
    volume: String,
    free: u64,
    available: u64,
}

impl Candidate {
    fn receipt(&self, needed: u64) -> Value {
        json!({"directory":display_path(&self.directory),"volume":self.volume,"free_bytes":self.free,
            "available_bytes":self.available,"required_bytes":needed,"fits":self.available>=needed})
    }
}

pub(super) fn display_path(path: &Path) -> String {
    let path = path.to_string_lossy();
    if let Some(tail) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{tail}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned()
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn fixed_directories() -> Vec<PathBuf> {
    (b'A'..=b'Z')
        .map(|letter| PathBuf::from(format!("{}:\\", char::from(letter))))
        .filter(|path| {
            let input = wide(path);
            // GetDriveTypeW reads the nul-terminated string for this call only.
            unsafe { GetDriveTypeW(input.as_ptr()) == 3 }
        })
        .collect()
}

pub(super) fn volume_and_free(path: &Path) -> io::Result<(String, u64)> {
    let input = wide(Path::new(&display_path(path)));
    let mut volume = vec![0u16; 32768];
    let mut available = 0;
    // The path is nul-terminated and both outputs remain alive for the calls.
    // Only free bytes available to this user count towards reservations.
    let identified =
        unsafe { GetVolumePathNameW(input.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) };
    if identified == 0 {
        return Err(io::Error::last_os_error());
    }
    let success = unsafe {
        GetDiskFreeSpaceExW(
            input.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    let end = volume
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(volume.len());
    Ok((
        String::from_utf16_lossy(&volume[..end]).to_lowercase(),
        available,
    ))
}
