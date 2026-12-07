//! Durable proof for one named aria2 file, independent of the MCP process.
use super::local_job;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_SHARE_READ, GetFileInformationByHandle,
};

pub(super) fn record_path(profile: &Path, id: &str) -> Option<PathBuf> {
    (id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| profile.join("torrentx-aria2").join(format!("{id}.json")))
}

pub(super) fn read(path: &Path) -> Result<Option<Value>, String> {
    if fs::metadata(path).is_ok_and(|metadata| metadata.len() == 0) {
        return Ok(None);
    }
    let record = local_job::read_record(path)?;
    if record.as_ref().is_some_and(|record| record.is_empty()) {
        return Ok(None);
    }
    Ok(record.map(Value::Object))
}

pub(super) fn control_missing(path: &Path) -> bool {
    let Some(filename) = path.file_name() else {
        return false;
    };
    let mut control = filename.to_os_string();
    control.push(".aria2");
    fs::symlink_metadata(path.with_file_name(control))
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

pub(super) fn lock_read(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FileSnapshot {
    volume: u32,
    index: u64,
    bytes: u64,
    last_write: u64,
    created: u64,
}

impl FileSnapshot {
    pub(super) fn still_matches(&self, path: &Path) -> bool {
        lock_read(path).is_ok_and(|file| control_missing(path) && self.matches(&file, self.bytes))
    }

    pub(super) fn from_file(file: &File) -> io::Result<Self> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // File owns the handle for the duration of the Win32 call.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let combine = |high, low| (u64::from(high) << 32) | u64::from(low);
        Ok(Self {
            volume: info.dwVolumeSerialNumber,
            index: combine(info.nFileIndexHigh, info.nFileIndexLow),
            bytes: combine(info.nFileSizeHigh, info.nFileSizeLow),
            last_write: combine(
                info.ftLastWriteTime.dwHighDateTime,
                info.ftLastWriteTime.dwLowDateTime,
            ),
            created: combine(
                info.ftCreationTime.dwHighDateTime,
                info.ftCreationTime.dwLowDateTime,
            ),
        })
    }

    pub(super) fn matches(&self, file: &File, expected_size: u64) -> bool {
        self.bytes == expected_size && Self::from_file(file).is_ok_and(|actual| actual == *self)
    }
}

pub async fn run(
    profile: &Path,
    id: &str,
    target: &Path,
    program: &Path,
    args: &[OsString],
) -> Result<(), String> {
    let path = record_path(profile, id).ok_or("Invalid download proof identifier")?;
    if !profile.is_absolute() || !target.is_absolute() || !program.is_absolute() {
        return Err("Invalid download proof paths".into());
    }
    fs::create_dir_all(path.parent().expect("proof directory"))
        .map_err(|_| "Could not create the download proof directory")?;
    // Reserve this ID before starting side effects. A replay must never launch
    // a second aria2 child even if the receipt has already reached completion.
    drop(
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|_| "Download proof already exists or could not be created")?,
    );
    write(
        &path,
        &json!({ "state": "starting", "target_path": target }),
    )?;
    let parent = target.parent().ok_or("Missing aria2 destination")?;
    let stage = match crate::season_audit::path_within_root(parent).and_then(|_| {
        tempfile::Builder::new()
            .prefix(".torrentx-aria2-")
            .tempdir_in(parent)
            .map_err(|e| e.to_string())
    }) {
        Ok(stage) => stage,
        Err(_) => {
            return write(
                &path,
                &json!({"state":"launch_failed","target_path":target}),
            );
        }
    };
    let staged_file = stage.path().join("payload.part");
    if fs::symlink_metadata(target).is_ok() {
        return write(
            &path,
            &json!({"state":"launch_failed","target_path":target,"error":{"code":"destination_exists"}}),
        );
    }
    let child = Command::new(program)
        .args(args)
        .arg("--no-conf=true")
        .arg("--allow-overwrite=false")
        .arg("--dir")
        .arg(stage.path())
        .arg("--out")
        .arg("payload.part")
        .creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(_) => {
            return write(
                &path,
                &json!({"state":"launch_failed","target_path":target}),
            );
        }
    };
    let pid = child.id();
    // Publish the acknowledgement immediately, but still wait and publish
    // proof if a transient error prevents this first write.
    let _ = write(
        &path,
        &json!({"state":"running","target_path":target,"process_id":pid}),
    );
    let exit = child.wait().ok().and_then(|status| status.code());
    let final_record = if exit == Some(0) {
        if let Some(snapshot) = completed_snapshot(&staged_file) {
            let _ = write(
                &path,
                &json!({"state":"scanning","target_path":target,"process_id":pid}),
            );
            match super::download_protection::scan_download(&staged_file, target, snapshot.bytes)
                .await
            {
                Ok((protection, Some(snapshot))) => {
                    json!({"state":"completed","target_path":target,
                    "process_id":pid,"file":snapshot,"download_protection":protection})
                }
                Ok((protection, None)) => json!({"state":"protection_failed","target_path":target,
                    "process_id":pid,"download_protection":protection}),
                Err(_) => json!({"state":"protection_failed","target_path":target,
                    "process_id":pid,"download_protection":{"verdict":"inconclusive","policy":"held"}}),
            }
        } else {
            json!({"state":"verification_failed","target_path":target,"process_id":pid})
        }
    } else {
        json!({"state":"failed","target_path":target,"process_id":pid,"exit_code":exit})
    };
    write(&path, &final_record)
}

fn completed_snapshot(target: &Path) -> Option<FileSnapshot> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if control_missing(target)
            && let Ok(file) = lock_read(target)
            && file.metadata().is_ok_and(|metadata| metadata.is_file())
            && control_missing(target)
        {
            return FileSnapshot::from_file(&file).ok();
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn write(path: &Path, value: &Value) -> Result<(), String> {
    for attempt in 0..20 {
        match local_job::write_record(path, value) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied && attempt < 19 => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => return Err("Could not persist the aria2 proof".into()),
        }
    }
    unreachable!("last attempt returns")
}
